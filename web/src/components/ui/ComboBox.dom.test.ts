import assert from "node:assert/strict";
import test, { type TestContext } from "node:test";
import { act, createElement, useState } from "react";
import { Window, type HTMLElement as HappyElement } from "happy-dom";
import { createJiti } from "jiti";

const dom = new Window({ url: "http://localhost/" });
for (const key of [
  "window", "document", "navigator", "HTMLElement", "HTMLInputElement",
  "HTMLButtonElement", "Node", "Element", "Event", "MouseEvent",
  "KeyboardEvent", "Text",
] as const) {
  Object.defineProperty(globalThis, key, {
    configurable: true, writable: true,
    value: key === "window" ? dom : dom[key as keyof Window],
  });
}
Object.assign(globalThis, { IS_REACT_ACT_ENVIRONMENT: true });
const { createRoot } = await import("react-dom/client");
const jiti = createJiti(import.meta.url, {
  fsCache: false,
  jsx: { runtime: "automatic" },
  alias: { "@": new URL("../../", import.meta.url).pathname },
});
const { ComboBox } = await jiti.import<typeof import("./ComboBox.tsx")>("./ComboBox.tsx");

async function mount(t: TestContext, openOnFocus = true, options = ["alpha", "beta"]) {
  const container = dom.document.createElement("div");
  dom.document.body.appendChild(container);
  const outside = dom.document.createElement("button");
  outside.textContent = "Outside";
  container.appendChild(outside);
  const host = dom.document.createElement("form");
  container.appendChild(host);
  const root = createRoot(host as unknown as HTMLElement);
  t.after(async () => {
    await act(async () => root.unmount());
    container.remove();
  });

  const changes: string[] = [];
  let replaceValue!: (next: string) => void;
  function Fixture() {
    const [value, setValue] = useState("alpha");
    replaceValue = setValue;
    return createElement(ComboBox, {
      value, options, openOnFocus,
      onChange: (next) => { changes.push(next); setValue(next); },
    });
  }
  await act(async () => root.render(createElement(Fixture)));
  const input = host.querySelector("input")!;
  assert.ok(input);

  // happy-dom dispatches a click but not the browser's focus default action
  // between mousedown and click. Reproduce that action for mouse selection.
  async function click(element: HappyElement) {
    const down = new dom.MouseEvent("mousedown", { bubbles: true, cancelable: true });
    await act(async () => {
      const shouldFocus = element.dispatchEvent(down);
      if (shouldFocus) {
        const target = element.closest("[tabindex], button, input");
        if (target instanceof dom.HTMLElement) target.focus();
        else input.blur();
      }
    });
    await act(async () => {
      element.dispatchEvent(new dom.MouseEvent("mouseup", { bubbles: true }));
      element.click();
    });
    return down.defaultPrevented;
  }
  function option(value: string) {
    const element = [...host.querySelectorAll('[role="option"]')].find(
      (entry) => entry.textContent?.trim() === value,
    );
    assert.ok(element instanceof dom.HTMLElement, `option ${value} visible`);
    return element;
  }
  function caret() {
    const element = host.querySelector('button[aria-label]');
    assert.ok(element instanceof dom.HTMLElement);
    return element;
  }
  function assertOpen(open: boolean) {
    assert.equal(input.getAttribute("aria-expanded"), String(open));
    assert.equal(Boolean(host.querySelector('[role="listbox"]')), open);
  }
  async function key(key: string, isComposing = false, keyCode = 0) {
    const event = new dom.KeyboardEvent("keydown", {
      key, bubbles: true, cancelable: true, isComposing, keyCode,
    });
    await act(async () => { dom.document.activeElement?.dispatchEvent(event); });
    return event.defaultPrevented;
  }

  async function type(value: string) {
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(dom.HTMLInputElement.prototype, "value")!.set!;
      setter.call(input, value);
      input.dispatchEvent(new dom.Event("input", { bubbles: true }));
    });
  }

  const replace = (next: string) => act(async () => replaceValue(next));
  const listbox = () => host.querySelector<HappyElement>('[role="listbox"]')!;
  return { input, outside, changes, click, option, caret, assertOpen, key, type, replace, listbox };
}

test("click-to-open ComboBox closes after mouse selection, keeps input focus and can reopen", async (t) => {
  const box = await mount(t);
  await box.click(box.input);
  box.assertOpen(true);
  assert.equal(await box.click(box.option("beta")), true);
  assert.equal(box.input.value, "beta");
  assert.deepEqual(box.changes, ["beta"]);
  assert.equal(dom.document.activeElement, box.input);
  box.assertOpen(false);

  // Clicking an already-focused field is an intentional request to open it.
  await box.click(box.input);
  box.assertOpen(true);
  // Choosing an already-selected option must also close the list.
  await box.click(box.option("beta"));
  box.assertOpen(false);
  await box.click(box.input);
  await box.click(box.outside);
  box.assertOpen(false);
});

test("keyboard selection closes the list and leaves focus available for further input", async (t) => {
  const box = await mount(t);
  await box.click(box.input);
  await box.key("ArrowDown");
  await box.key("Enter");
  assert.equal(box.input.value, "beta");
  assert.deepEqual(box.changes, ["beta"]);
  assert.equal(dom.document.activeElement, box.input);
  box.assertOpen(false);
  await box.key("ArrowDown");
  box.assertOpen(true);
  assert.equal(box.input.getAttribute("aria-activedescendant"), box.option("beta").id);
  await box.key("Escape");
  box.assertOpen(false);
});

test("the caret closes even if keyboard navigation moved focus to an option", async (t) => {
  const box = await mount(t);
  // The caret opens from an unfocused field.
  await box.click(box.caret());
  box.assertOpen(true);
  await act(async () => box.option("alpha").focus());
  await box.click(box.caret());
  assert.equal(dom.document.activeElement, box.input);
  box.assertOpen(false);
});

test("free-text ComboBox without openOnFocus still closes after selection", async (t) => {
  const box = await mount(t, false);
  await box.click(box.input);
  box.assertOpen(false);
  await box.click(box.caret());
  await box.click(box.option("beta"));
  assert.equal(box.input.value, "beta");
  box.assertOpen(false);
});

test("leaving the field by keyboard dismisses the list without changing the value", async (t) => {
  const box = await mount(t);
  await box.click(box.input);
  await act(async () => box.outside.focus());
  box.assertOpen(false);
  assert.equal(dom.document.activeElement, box.outside);
  assert.deepEqual(box.changes, []);
});

test("suggestions use arrow navigation and do not add tab stops", async (t) => {
  const box = await mount(t);
  await box.click(box.input);
  assert.equal(box.listbox().getAttribute("tabindex"), "-1");
  assert.equal(box.option("alpha").tabIndex, -1);
  assert.equal(box.option("beta").tabIndex, -1);
  assert.equal(await box.key("Tab"), false);
  box.assertOpen(false);
});

for (const value of ["beta", "bet", "not-listed"]) {
  test(`Enter preserves the typed value "${value}" without explicit navigation`, async (t) => {
    const box = await mount(t);
    await box.click(box.input);
    await box.type(value);
    box.assertOpen(true);
    assert.equal(await box.key("Enter"), true);
    assert.equal(box.input.value, value);
    assert.deepEqual(box.changes, [value]);
    box.assertOpen(false);
  });
}

test("ArrowDown and Enter can still accept a filtered suggestion", async (t) => {
  const box = await mount(t);
  await box.click(box.input);
  await box.type("bet");
  await box.key("ArrowDown");
  await box.key("Enter");
  assert.deepEqual(box.changes, ["bet", "beta"]);
  box.assertOpen(false);
});

test("expanding the list on an exact match does not select a different option", async (t) => {
  const box = await mount(t);
  await box.click(box.input);
  await box.type("bet");
  await box.type("beta");
  assert.equal(box.input.getAttribute("aria-activedescendant"), box.option("beta").id);
  await act(async () => {
    box.option("alpha").dispatchEvent(new dom.MouseEvent("mousemove", { bubbles: true }));
  });
  await box.key("Enter");
  assert.deepEqual(box.changes, ["bet", "beta"]);
  assert.equal(box.input.hasAttribute("aria-activedescendant"), false);
});

test("IME confirmation does not accept a suggestion or close the list", async (t) => {
  const box = await mount(t);
  await box.click(box.input);
  await box.type("bet");
  assert.equal(await box.key("Enter", true), false);
  box.assertOpen(true);
  assert.equal(await box.key("Enter", true, 13), true);
  box.assertOpen(true);
  assert.equal(await box.key("Enter", true, 229), false);
  assert.equal(await box.key("Enter", false, 229), false);
  box.assertOpen(true);
  assert.deepEqual(box.changes, ["bet"]);
});

test("duplicate suggestions do not trap arrow navigation", async (t) => {
  const box = await mount(t, true, ["alpha", "beta", "beta", "gamma"]);
  await box.click(box.input);
  assert.equal(box.listbox().querySelectorAll('[role="option"]').length, 3);
  await box.key("ArrowDown");
  await box.key("ArrowDown");
  await box.key("Enter");
  assert.deepEqual(box.changes, ["gamma"]);
  box.assertOpen(false);
});

test("closed and repeated Enter never submit the surrounding form", async (t) => {
  const box = await mount(t);
  await box.click(box.input);
  await box.type("beta");
  await box.key("Escape");
  assert.equal(await box.key("Enter"), true);
  assert.equal(await box.key("Enter"), true);
  assert.deepEqual(box.changes, ["beta"]);
  box.assertOpen(false);
});

for (const arrow of ["ArrowDown", "ArrowUp"]) {
  test(`${arrow} opens the closed list and navigates the filtered results`, async (t) => {
    const box = await mount(t, false);
    await box.click(box.input);
    await box.type("bet");
    await box.key("Escape");
    await box.key(arrow);
    box.assertOpen(true);
    assert.equal(box.input.getAttribute("aria-activedescendant"), box.option("beta").id);
    assert.equal(await box.key("Enter"), true);
    assert.deepEqual(box.changes, ["bet", "beta"]);
    box.assertOpen(false);
    assert.equal(await box.key("Enter"), true);
  });
}

test("a parent value change invalidates an earlier keyboard choice", async (t) => {
  const box = await mount(t);
  await box.click(box.input);
  await box.key("ArrowDown");
  await box.replace("be");
  await box.key("Enter");
  assert.equal(box.input.value, "be");
  assert.deepEqual(box.changes, []);
});

test("pressing list padding or the empty row keeps typing and Escape on the input", async (t) => {
  const box = await mount(t);
  await box.click(box.input);
  assert.equal(await box.click(box.listbox()), true);
  assert.ok(dom.document.activeElement === box.input);
  await box.type("no matches");
  assert.equal(await box.click(box.listbox().querySelector<HappyElement>("li")!), true);
  assert.ok(dom.document.activeElement === box.input);
  assert.equal(await box.key("Escape"), true);
  box.assertOpen(false);
  assert.deepEqual(box.changes, ["no matches"]);
});
