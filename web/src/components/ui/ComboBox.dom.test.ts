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

async function mount(t: TestContext, openOnFocus = true) {
  const container = dom.document.createElement("div");
  dom.document.body.appendChild(container);
  const outside = dom.document.createElement("button");
  outside.textContent = "Outside";
  container.appendChild(outside);
  const host = dom.document.createElement("div");
  container.appendChild(host);
  const root = createRoot(host as unknown as HTMLElement);
  t.after(async () => {
    await act(async () => root.unmount());
    container.remove();
  });

  const changes: string[] = [];
  function Fixture() {
    const [value, setValue] = useState("alpha");
    return createElement(ComboBox, {
      value, options: ["alpha", "beta"], openOnFocus,
      onChange: (next) => { changes.push(next); setValue(next); },
    });
  }
  await act(async () => root.render(createElement(Fixture)));
  const input = host.querySelector("input")!;
  assert.ok(input);

  // happy-dom dispatches a click but not the browser's focus default action
  // between mousedown and click. Reproduce that action for mouse selection.
  async function click(element: HappyElement) {
    await act(async () => {
      const shouldFocus = element.dispatchEvent(new dom.MouseEvent("mousedown", {
        bubbles: true, cancelable: true,
      }));
      if (shouldFocus) element.focus();
      element.dispatchEvent(new dom.MouseEvent("mouseup", { bubbles: true }));
      element.click();
    });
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
  async function key(key: string) {
    await act(async () => input.dispatchEvent(new dom.KeyboardEvent("keydown", {
      key, bubbles: true, cancelable: true,
    })));
  }

  return { input, outside, changes, click, option, caret, assertOpen, key };
}

test("click-to-open ComboBox closes after mouse selection, keeps input focus and can reopen", async (t) => {
  const box = await mount(t);
  await box.click(box.input);
  box.assertOpen(true);
  await box.click(box.option("beta"));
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
