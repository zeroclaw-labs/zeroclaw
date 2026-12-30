import assert from "node:assert/strict";
import test, { afterEach } from "node:test";
import React, { createElement } from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";

// The page frame is user-visible layout: the Runs page must use the same
// padded page container as its sibling pages (/sops, RunDetail). A missing
// padding utility ships silently because no test exercises the rendered root.

class FakeWebSocket {
  static readonly OPEN = 1;
  readyState = 0;
  onopen: (() => void) | null = null;
  onclose: ((ev: { code: number }) => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;

  constructor(readonly url: string) {}

  send(): void {}

  close(): void {
    this.readyState = 3;
  }
}

const location = {
  protocol: "https:",
  host: "zc.example",
  hostname: "zc.example",
  port: "",
  pathname: "/runs",
  search: "",
};
const fakeWindow = Object.assign(new EventTarget(), {
  location,
  setTimeout: (fn: () => void, ms: number) => setTimeout(fn, ms),
  clearTimeout: (id: ReturnType<typeof setTimeout>) => clearTimeout(id),
});
Object.assign(globalThis, {
  window: fakeWindow,
  location,
  WebSocket: FakeWebSocket,
  React,
});
(
  globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT: boolean }
).IS_REACT_ACT_ENVIRONMENT = true;

const { default: Runs } = await import("./Runs.tsx");
const { MemoryRouter } = await import("react-router-dom");

let renderer: ReactTestRenderer | null = null;

afterEach(async () => {
  await act(async () => {
    renderer?.unmount();
  });
  renderer = null;
});

test("the Runs page frames its content with the standard padded page container", async () => {
  await act(async () => {
    renderer = create(createElement(MemoryRouter, null, createElement(Runs)));
  });
  assert.ok(renderer);
  const tree = renderer.toJSON();
  assert.ok(tree && !Array.isArray(tree), "the page renders one root element");
  assert.equal(tree.type, "div");
  const classes = String(
    (tree.props as { className?: string }).className ?? "",
  ).split(/\s+/);
  assert.ok(
    classes.includes("p-6"),
    `page root must pad its content like sibling pages: ${classes.join(" ")}`,
  );
  assert.ok(
    classes.includes("space-y-6"),
    `page root must use the standard section spacing: ${classes.join(" ")}`,
  );
});
