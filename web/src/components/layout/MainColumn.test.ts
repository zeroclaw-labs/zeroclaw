import assert from "node:assert/strict";
import test from "node:test";
import { Window } from "happy-dom";
import React, { Fragment, createElement } from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";

// The notice's text comes from the i18n module, which reads `window` when it loads.
const fakeWindow = Object.assign(new EventTarget(), {
  location: {
    protocol: "https:",
    host: "zc.example",
    hostname: "zc.example",
    port: "",
    pathname: "/",
    search: "",
  },
});
// The jiti CLI compiles JSX with the classic runtime, which needs React in scope.
Object.assign(globalThis, { window: fakeWindow, React });
(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT =
  true;

const { MainColumn } = await import("./MainColumn.tsx");

type Host = { type: string; props: Record<string, unknown>; children: Host[] | null };

/** The host elements the column renders: what the browser lays out. */
async function column(viaRelay: boolean): Promise<Host | Host[] | null> {
  let tree: ReactTestRenderer | undefined;
  await act(async () => {
    tree = create(
      createElement(MainColumn, {
        viaRelay,
        children: createElement(
          Fragment,
          null,
          createElement("header", { "data-probe": "header" }),
          createElement("main", { "data-probe": "main" }),
        ),
      }),
    );
  });
  assert.ok(tree);
  return tree.toJSON() as Host | Host[] | null;
}

function windowHeightColumn(rendered: Host | Host[] | null): Host {
  // One element at the top, and it is the column: nothing above it pushes the page past the window.
  assert.ok(rendered && !Array.isArray(rendered), "the column renders one top-level element");
  assert.equal(rendered.type, "div");
  const classes = String(rendered.props.className ?? "").split(/\s+/);
  assert.ok(classes.includes("h-full"), `column classes: ${rendered.props.className}`);
  return rendered;
}

test("through a relay the notice is the first row of the window-height column, above the header", async () => {
  const rows = windowHeightColumn(await column(true)).children ?? [];
  assert.equal(rows[0]?.type, "p");
  assert.equal(rows[0]?.props["data-relay-notice"], "");
  assert.deepEqual(
    rows.slice(1).map((row) => row.props["data-probe"]),
    ["header", "main"],
  );
});

test("a direct connection gets the same column with no notice", async () => {
  const rows = windowHeightColumn(await column(false)).children ?? [];
  assert.deepEqual(
    rows.map((row) => row.props["data-probe"]),
    ["header", "main"],
  );
});

test("chat survives fold and rotation readings without losing keyboard sizing", async (t) => {
  const previousDocument = Object.getOwnPropertyDescriptor(globalThis, "document");
  const dom = new Window();
  const el = dom.document.createElement("div");
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const viewport = Object.assign(new EventTarget(), { scale: 1, height: 315, offsetTop: 30 });
  const pane = dom.document.createElement("div");
  pane.setAttribute("data-chat-pane", "");
  const field = dom.document.createElement("textarea");
  el.appendChild(pane);
  const footer = dom.document.createElement("div");
  const status = dom.document.createElement("div");
  status.setAttribute("data-chat-status", "");
  pane.appendChild(footer);
  footer.append(field, status);
  let paneHeight = 180;
  Object.defineProperties(pane, {
    scrollHeight: { value: 300 }, clientHeight: { get: () => paneHeight },
    scrollTop: { value: 0, writable: true },
  });
  Object.defineProperty(pane, "getBoundingClientRect", { value: () => ({ bottom: 280 }) });
  let fieldBottom = 300;
  let fieldHeight = 160;
  const footerHeight = 39;
  Object.defineProperty(footer, "getBoundingClientRect", { value: () => ({ bottom: fieldBottom + footerHeight }) });
  Object.defineProperty(field, "getBoundingClientRect", { value: () => ({ top: fieldBottom - fieldHeight, bottom: fieldBottom }) });
  const page = Object.assign(new EventTarget(), { activeElement: null as typeof field | null });
  const win = Object.assign(new EventTarget(), {
    location: fakeWindow.location, innerHeight: 669, scrollY: 0, visualViewport: viewport,
    setTimeout, clearTimeout,
  });
  Object.assign(globalThis, { window: win, document: page });
  const render = (chat: boolean) => createElement(MainColumn, { viaRelay: false, chat, children: null });
  let tree: ReactTestRenderer | undefined;
  try {
    await act(async () => {
      tree = create(render(true), { createNodeMock: () => el });
    });
    assert.ok(tree);
    assert.equal(el.style.maxHeight, "315px");
    assert.equal(el.style.top, "30px");
    assert.equal(pane.scrollTop, 0, "an unfocused pane is not moved");
    page.activeElement = field;
    page.dispatchEvent(new Event("focusin"));
    assert.equal(pane.scrollTop, 20, "reveal the composer in its overflowing pane");
    pane.scrollTop = 0;
    win.scrollY = 24;
    win.dispatchEvent(new Event("scroll"));
    assert.equal(el.style.position, "fixed");
    assert.equal(el.style.top, "30px", "use layout viewport coordinates");
    viewport.dispatchEvent(new Event("scroll"));
    t.mock.timers.tick(500);
    assert.equal(pane.scrollTop, 0, "scrolling up with focus does not snap back");
    // Stacking the two panes changes their height but not the viewport height.
    paneHeight = 170;
    win.dispatchEvent(new Event("resize"));
    assert.equal(pane.scrollTop, 20, "stacked pane reveals its focused field");
    pane.scrollTop = 0;
    t.mock.timers.tick(500);
    assert.equal(pane.scrollTop, 0, "settling does not undo a manual scroll");
    paneHeight = 180;
    win.dispatchEvent(new Event("resize"));
    assert.equal(pane.scrollTop, 0, "growing only the pane leaves it alone");
    win.scrollY = 0;
    win.innerHeight = viewport.height = 280;
    viewport.offsetTop = 0;
    win.dispatchEvent(new Event("resize"));
    assert.equal(el.style.cssText, "");
    assert.equal(pane.scrollTop, 20, "reveal after a layout viewport shrink too");
    pane.scrollTop = 0;
    win.innerHeight = viewport.height = 669;
    win.dispatchEvent(new Event("orientationchange"));
    assert.equal(pane.scrollTop, 0, "growing a pane leaves it alone");
    viewport.scale = 2;
    page.dispatchEvent(new Event("focusin"));
    assert.equal(pane.scrollTop, 0, "leave zoomed views alone");
    viewport.scale = 1;
    fieldBottom = 250;
    page.dispatchEvent(new Event("focusin"));
    assert.equal(pane.scrollTop, 0, "leave a visible composer alone");
    fieldHeight = 78;
    page.dispatchEvent(new Event("focusin"));
    assert.equal(pane.scrollTop, 9, "reveal a clipped status row when the editor still fits");
    pane.scrollTop = 0;
    fieldHeight = 160;
    fieldBottom = 300;
    Object.assign(viewport, { height: 315, offsetTop: 30 });
    viewport.dispatchEvent(new Event("resize"));
    for (const bad of [{ height: 0 }, { scale: 2 }]) {
      Object.assign(viewport, bad);
      viewport.dispatchEvent(new Event("scroll"));
      assert.equal(el.style.cssText, "");
      pane.scrollTop = 0;
      Object.assign(viewport, { height: 315, scale: 1 });
      viewport.dispatchEvent(new Event("scroll"));
      assert.equal(pane.scrollTop, 20, "restore a focused field after an invalid or zoom reading");
      pane.scrollTop = 0;
      viewport.dispatchEvent(new Event("scroll"));
      assert.equal(pane.scrollTop, 0, "do not undo a later manual scroll");
    }
    page.activeElement = null;
    for (const [height, offsetTop] of [[0, 0], [668, 82], [300, -5], [NaN, 0]] as const) {
      Object.assign(viewport, { height, offsetTop });
      viewport.dispatchEvent(new Event("resize"));
      assert.equal(el.style.cssText, "", `invalid viewport ${height} at ${offsetTop}`);
    }
    Object.assign(viewport, { height: 668.5, offsetTop: 0 });
    viewport.dispatchEvent(new Event("resize"));
    assert.equal(el.style.cssText, "", "fractional full height does not pin the column");
    Object.assign(viewport, { height: 587.5, offsetTop: 82 });
    viewport.dispatchEvent(new Event("scroll"));
    assert.equal(el.style.top, "81.5px", "rounding doesn't push the composer below the viewport");
    // A plausible but stale reading can also settle silently after rotation.
    Object.assign(viewport, { height: 587, offsetTop: 82 });
    win.dispatchEvent(new Event("resize"));
    assert.equal(el.style.top, "82px");
    Object.assign(viewport, { height: 669, offsetTop: 0 });
    t.mock.timers.tick(500);
    assert.equal(el.style.cssText, "");
    Object.assign(viewport, { height: 315, offsetTop: 30, scale: 2 });
    viewport.dispatchEvent(new Event("scroll"));
    assert.equal(el.style.cssText, "");
    viewport.scale = 1;
    win.dispatchEvent(new Event("pageshow"));
    assert.equal(el.style.maxHeight, "315px");
    await act(async () => tree?.update(render(false)));
    viewport.dispatchEvent(new Event("resize"));
    page.dispatchEvent(new Event("visibilitychange"));
    win.dispatchEvent(new Event("resize"));
    t.mock.timers.tick(500);
    assert.equal(el.style.cssText, "", "leaving chat releases the column and pending work");
  } finally {
    await act(async () => tree?.unmount());
    Object.assign(globalThis, { window: fakeWindow });
    if (previousDocument) Object.defineProperty(globalThis, "document", previousDocument);
    else Reflect.deleteProperty(globalThis, "document");
    await dom.happyDOM.close();
  }
});
