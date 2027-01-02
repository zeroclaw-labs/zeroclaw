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
const { Select } = await jiti.import<typeof import("./Select.tsx")>("./Select.tsx");

async function mount(t: TestContext) {
  const container = dom.document.createElement("div");
  dom.document.body.appendChild(container);
  const before = dom.document.createElement("button");
  before.textContent = "Before";
  const host = dom.document.createElement("div");
  const save = dom.document.createElement("button");
  save.textContent = "Save";
  container.append(before, host, save);
  const root = createRoot(host as unknown as HTMLElement);
  t.after(async () => {
    await act(async () => root.unmount());
    container.remove();
  });

  const changes: string[] = [];
  function Fixture() {
    const [value, setValue] = useState("en-US");
    return createElement(Select, {
      id: "browser-voice-language",
      "aria-label": "Language",
      value,
      options: [
        { value: "en-US", label: "en-US" },
        { value: "en-GB", label: "en-GB" },
      ],
      onChange: (next) => { changes.push(next); setValue(next); },
    });
  }
  await act(async () => root.render(createElement(Fixture)));
  const trigger = host.querySelector<HappyElement>("[role=combobox]")!;
  assert.ok(trigger);
  const options = () => [...host.querySelectorAll<HappyElement>("[role=option]")];
  const listbox = () => host.querySelector<HappyElement>("[role=listbox]");
  function assertOpen(open: boolean) {
    assert.equal(trigger.getAttribute("aria-expanded"), String(open));
    assert.equal(Boolean(listbox()), open);
  }
  async function key(key: string, shiftKey = false) {
    let allowed = false;
    await act(async () => {
      allowed = trigger.dispatchEvent(new dom.KeyboardEvent("keydown", {
        key, shiftKey, bubbles: true, cancelable: true,
      }));
      // happy-dom doesn't implement default keyboard Tab navigation. The
      // options' tab order is checked separately; move the real DOM focus.
      if (key === "Tab" && allowed) (shiftKey ? before : save).focus();
    });
    return allowed;
  }
  // Reproduce the browser's primary-mouse focus default between events.
  async function click(element: HappyElement) {
    await act(async () => {
      const shouldFocus = element.dispatchEvent(new dom.MouseEvent("mousedown", {
        button: 0, bubbles: true, cancelable: true,
      }));
      if (shouldFocus) element.focus();
      element.dispatchEvent(new dom.MouseEvent("mouseup", { bubbles: true }));
      element.click();
    });
  }
  return { trigger, before, save, changes, options, listbox, assertOpen, key, click };
}

test("locked Select options are not tab stops; Tab or Shift+Tab closes without committing", async (t) => {
  const box = await mount(t);
  await box.click(box.trigger);
  box.assertOpen(true);
  assert.ok(box.options().length === 2);
  assert.equal(box.listbox()!.tabIndex, -1);
  assert.deepEqual(box.options().map((o) => o.tabIndex), [-1, -1]);
  await box.key("ArrowDown");
  const active = box.options()[1];
  assert.ok(active);
  assert.equal(box.trigger.getAttribute("aria-activedescendant"), active.id);
  assert.equal(await box.key("Tab"), true, "allow native Tab");
  assert.ok(dom.document.activeElement === box.save, "focus on save");
  box.assertOpen(false);
  assert.equal(box.trigger.getAttribute("aria-activedescendant"), null);
  assert.deepEqual(box.changes, []);

  await box.click(box.trigger);
  assert.equal(await box.key("Tab", true), true, "allow native Shift+Tab");
  assert.ok(dom.document.activeElement === box.before, "focus on before");
  box.assertOpen(false);
  assert.deepEqual(box.changes, []);
});

test("Select closes when focus leaves without a key or pointer event", async (t) => {
  const box = await mount(t);
  await box.click(box.trigger);
  await act(async () => box.save.focus());
  box.assertOpen(false);
  assert.ok(dom.document.activeElement === box.save, "focus on save");
  assert.deepEqual(box.changes, []);
});

test("Select keeps keyboard navigation, Escape and pointer selection", async (t) => {
  const box = await mount(t);
  await box.click(box.trigger);
  await box.key("ArrowDown");
  await box.key("Escape");
  box.assertOpen(false);
  assert.deepEqual(box.changes, []);
  assert.ok(dom.document.activeElement === box.trigger, "focus on trigger");

  await box.key("ArrowUp");
  box.assertOpen(true);
  await box.key("ArrowUp");
  await box.key("Enter");
  box.assertOpen(false);
  assert.deepEqual(box.changes, ["en-GB"]);
  assert.equal(box.trigger.textContent?.trim(), "en-GB");
  assert.ok(dom.document.activeElement === box.trigger, "focus on trigger");

  await box.click(box.trigger);
  const list = box.listbox()!;
  await act(async () => {
    const mouseDown = new dom.MouseEvent("mousedown", {
      button: 0, bubbles: true, cancelable: true,
    });
    if (list.dispatchEvent(mouseDown)) list.focus();
  });
  assert.ok(dom.document.activeElement === box.trigger, "popup padding keeps focus");
  box.assertOpen(true);
  const first = box.options()[0];
  assert.ok(first);
  await box.click(first);
  box.assertOpen(false);
  assert.deepEqual(box.changes, ["en-GB", "en-US"]);
  assert.ok(dom.document.activeElement === box.trigger, "focus on trigger");

  await box.click(box.trigger);
  await box.click(box.save);
  box.assertOpen(false);
  assert.ok(dom.document.activeElement === box.save, "focus on save");
  assert.deepEqual(box.changes, ["en-GB", "en-US"]);
});
