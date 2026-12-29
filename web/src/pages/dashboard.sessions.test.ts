import assert from "node:assert/strict";
import test from "node:test";
import React, { createElement } from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";
import { MemoryRouter } from "react-router-dom";

const location = new URL("https://zc.example/?tab=sessions");
Object.assign(globalThis, {
  React,
  location,
  IS_REACT_ACT_ENVIRONMENT: true,
  window: Object.assign(new EventTarget(), {
    location,
    setInterval: (fn: () => void, ms: number) => setInterval(fn, ms),
    clearInterval: (id: ReturnType<typeof setInterval>) => clearInterval(id),
  }),
  document: Object.assign(new EventTarget(), { hidden: false, documentElement: { style: {} } }),
});
const { default: Dashboard } = await import("./Dashboard.tsx");
const { t } = await import("../lib/i18n.ts");

function list(id: string, count = 2) {
  return Response.json({
    sessions: [{
      session_id: id,
      session_key: `gw_${id}`,
      message_count: count,
      last_activity: "2026-01-01T10:00:00Z",
    }],
  });
}

// Drive the real SSE reader and the Sessions tab. The pending fetch deliberately
// ignores cancellation so a late response reaches the component.
test("Sessions refreshes on gateway events and visible polls, ignoring superseded lists", async (context) => {
  context.mock.timers.enable({ apis: ["setInterval"] });
  const tick = () => act(async () => { context.mock.timers.tick(15_000); });
  let stream!: ReadableStreamDefaultController<Uint8Array>;
  let resolvePending!: (response: Response) => void;
  let finishDelete!: (response: Response) => void;
  let loads = 0;
  let holdNext = true;
  context.mock.method(globalThis, "fetch", async (input: string, init?: RequestInit) => {
    switch (new URL(input, location).pathname) {
      case "/api/events":
        return new Response(new ReadableStream({ start(c) { stream = c; } }));
      case "/api/sessions":
        loads++;
        if (holdNext) {
          holdNext = false;
          return new Promise<Response>((resolve) => { resolvePending = resolve; });
        }
        return list(`turn-${loads}`);
      case "/api/sessions/gw_turn-3":
        assert.equal(init?.method, "DELETE");
        return new Promise<Response>((resolve) => { finishDelete = resolve; });
      case "/api/cost": return Response.json({ cost: {} });
      case "/api/config/map-keys": return Response.json({ keys: [] });
      case "/api/quickstart/state": return Response.json({ agents: [] });
      default: return Response.json({});
    }
  });

  let view!: ReactTestRenderer;
  context.after(async () => {
    await act(async () => view.unmount());
  });
  const mount = () => act(async () => {
    view = create(
      createElement(MemoryRouter, { initialEntries: ["/?tab=sessions"] }, createElement(Dashboard)),
    );
  });
  await mount();
  const emit = async (type: string, source?: string, channel?: string) => {
    await act(async () => {
      stream.enqueue(new TextEncoder().encode(`data: ${JSON.stringify({ type, source, channel })}\n\n`));
    });
  };
  const hasRow = (id: string) =>
    view.root.findAllByType("span").some((node) => node.children.includes(id));

  assert.equal(loads, 1);
  await emit("tool_call");
  await emit("agent_end", "observability", "wss");
  assert.equal(loads, 1);
  await emit("agent_end");
  assert.equal(loads, 2);
  assert.ok(hasRow("turn-2"));
  await act(async () => resolvePending(list("stale")));
  assert.ok(hasRow("turn-2"));

  await emit("agent_end");
  assert.ok(hasRow("turn-3"));
  await act(async () => view.root.findByProps({ title: t("dashboard.delete_session") }).props.onClick());
  const dialog = view.root.findByProps({ role: "dialog" });
  const confirm = dialog.findAllByType("button").find((button) =>
    button.children.includes(t("common.delete")),
  );
  assert.ok(confirm);
  await act(async () => confirm.props.onClick());

  // A poll starts before DELETE commits and another turn supersedes it.
  // Neither pre-delete response may restore the deleted session.
  holdNext = true;
  await tick();
  const finishPoll = resolvePending;
  holdNext = true;
  await emit("agent_end");
  assert.equal(loads, 5);
  await act(async () => finishDelete(Response.json({ deleted: true })));
  assert.ok(!hasRow("turn-3"));
  assert.equal(loads, 6);
  assert.ok(hasRow("turn-6"));
  await act(async () => finishPoll(list("turn-3")));
  await act(async () => resolvePending(list("turn-3")));
  assert.ok(!hasRow("turn-3"));
  assert.ok(hasRow("turn-6"));

  // A refresh after a failed read must also clear the old error.
  holdNext = true;
  await emit("agent_end");
  await act(async () => resolvePending(new Response(null, { status: 500 })));
  const hasError = () => view.root.findAllByType("div").some((node) =>
    node.children.some((text) => typeof text === "string" && text.includes("API 500")),
  );
  assert.ok(hasError());
  await emit("session_update");
  assert.ok(hasRow("turn-8"));

  // A failed background poll must not replace the list with an error.
  holdNext = true;
  await tick();
  await act(async () => resolvePending(new Response(null, { status: 500 })));
  assert.ok(hasRow("turn-8"));

  // Channel telemetry can precede persistence. There need not be a second
  // event after the row is saved, or any event for a separate CLI process.
  await emit("agent_end", "observability", "telegram");
  assert.equal(loads, 9);
  holdNext = true;
  await tick();
  assert.equal(loads, 10);
  await tick();
  assert.equal(loads, 10, "a slow list read should not be restarted");
  await act(async () => resolvePending(list("channel", 4)));
  assert.ok(hasRow("channel"));
  assert.ok(hasRow("4"));

  Object.assign(document, { hidden: true });
  await tick();
  assert.equal(loads, 10);
  Object.assign(document, { hidden: false });
  await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
  assert.ok(hasRow("turn-11"));

  // The next poll can also recover an initial list failure without an event.
  await act(async () => view.unmount());
  holdNext = true;
  await mount();
  await act(async () => resolvePending(new Response(null, { status: 500 })));
  assert.ok(hasError());
  await tick();
  assert.ok(!hasError());
  assert.ok(hasRow("turn-13"));
});
