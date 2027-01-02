import assert from "node:assert/strict";
import test, { afterEach, beforeEach, type TestContext } from "node:test";
import React, { createElement } from "react";
import { act, create, type ReactTestRenderer } from "react-test-renderer";
import type { SopRunSummary } from "../lib/sops.ts";

// The SOP runs page's own socket under dashboard sign-in: it stops on the
// session close codes and while a re-auth is pending, reconnects once when the
// session is usable again, and still reconnects after a gateway reload.

class FakeWebSocket {
  static readonly OPEN = 1;
  static instances: FakeWebSocket[] = [];
  readyState = 0;
  onopen: (() => void) | null = null;
  onclose: ((ev: { code: number }) => void) | null = null;
  onmessage: ((ev: { data: string }) => void) | null = null;
  onerror: (() => void) | null = null;

  constructor(readonly url: string) {
    FakeWebSocket.instances.push(this);
  }

  send(): void {}

  serverSend(frame: unknown): void {
    this.onmessage?.({ data: JSON.stringify(frame) });
  }

  close(): void {
    this.serverClose(1000);
  }

  serverClose(code: number): void {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.onclose?.({ code });
  }
}

const location = { protocol: "https:", host: "zc.example", hostname: "zc.example", port: "", pathname: "/runs", search: "" };
const fakeWindow = Object.assign(new EventTarget(), {
  location,
  setTimeout: (fn: () => void, ms: number) => setTimeout(fn, ms),
  clearTimeout: (id: ReturnType<typeof setTimeout>) => clearTimeout(id),
});
Object.assign(globalThis, { window: fakeWindow, location, WebSocket: FakeWebSocket, React });
(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT =
  true;

const auth = await import("../lib/auth.ts");
const { default: Runs } = await import("./Runs.tsx");
const { MemoryRouter } = await import("react-router-dom");

// Runs retries ordinary closes after 2 s. Mock the page timers so retry and
// no-retry assertions advance deterministically without real-time sleeps.
const enableTimers = (context: TestContext): void => {
  context.mock.timers.enable({ apis: ["setTimeout"] });
};
const pastRetry = async (context: TestContext): Promise<void> => {
  await act(async () => {
    context.mock.timers.tick(2000);
  });
};
const sockets = () => FakeWebSocket.instances.length;
const last = () => {
  const socket = FakeWebSocket.instances[FakeWebSocket.instances.length - 1];
  assert.ok(socket);
  return socket;
};

function countEvents() {
  const counts = { sessionEnded: 0, accessLost: 0, reauth: 0 };
  const offs = (Object.keys(counts) as (keyof typeof counts)[]).map((name) => {
    const handler = () => {
      counts[name] += 1;
    };
    fakeWindow.addEventListener(auth.AUTH_EVENTS[name], handler);
    return () => fakeWindow.removeEventListener(auth.AUTH_EVENTS[name], handler);
  });
  return Object.assign(counts, { stop: () => offs.forEach((off) => off()) });
}

let renderer: ReactTestRenderer | null = null;
async function mountRuns(): Promise<void> {
  await act(async () => {
    renderer = create(createElement(MemoryRouter, null, createElement(Runs)));
  });
  assert.equal(sockets(), 1);
}

async function resume(): Promise<void> {
  await act(async () => {
    fakeWindow.dispatchEvent(new Event(auth.AUTH_EVENTS.resumed));
  });
}

beforeEach(() => {
  FakeWebSocket.instances = [];
  auth.setOidcSession({
    kind: "oidc",
    provider: "oidc.corp",
    principal_id: "principal-a",
    display_name: "Ada",
    admin: true,
    expires_at: 4_102_444_800,
    csrf_token: "csrf-1",
    features: { chat: true, operator_pages: true },
  });
});

afterEach(async () => {
  await act(async () => {
    renderer?.unmount();
  });
  renderer = null;
  auth.setOidcSession(null);
});

test("session expiry (4401): no timed retry, one reconnect after re-auth", async (context) => {
  enableTimers(context);
  await mountRuns();
  const events = countEvents();
  await act(async () => last().serverClose(4401));
  await pastRetry(context);
  assert.equal(sockets(), 1);
  assert.equal(events.sessionEnded, 1);
  await resume();
  assert.equal(sockets(), 2);
  await pastRetry(context);
  assert.equal(sockets(), 2);
  events.stop();
});

test("admin removed (4403): no timed retry, one reconnect once access is back", async (context) => {
  enableTimers(context);
  await mountRuns();
  const events = countEvents();
  await act(async () => last().serverClose(4403));
  await pastRetry(context);
  assert.equal(sockets(), 1);
  assert.equal(events.accessLost, 1);
  await resume();
  assert.equal(sockets(), 2);
  events.stop();
});

test("while a re-auth is pending, refused upgrades are not retried", async (context) => {
  enableTimers(context);
  await mountRuns();
  auth.markReauthPending(true);
  await act(async () => last().serverClose(1006));
  await pastRetry(context);
  assert.equal(sockets(), 1);
  await resume();
  assert.equal(sockets(), 2);
});

test("a gateway reload (1001) reconnects on the timer", async (context) => {
  enableTimers(context);
  await mountRuns();
  const events = countEvents();
  await act(async () => last().serverClose(1001));
  await pastRetry(context);
  assert.equal(sockets(), 2);
  assert.equal(events.sessionEnded + events.accessLost + events.reauth, 0);
  events.stop();
});

test("a resume while connected opens no second socket", async () => {
  await mountRuns();
  await resume();
  assert.equal(sockets(), 1);
});

const running: SopRunSummary = {
  run_id: "fixture-run",
  sop_name: "fixture-sop",
  status: "running",
  current_step: 1,
  total_steps: 2,
  started_at: "2026-01-01T00:00:00Z",
  completed_at: null,
  trigger_source: "manual",
  active: true,
};

for (const httpStatus of [202, 503]) {
  test(`a late stop HTTP ${httpStatus} leaves a cancelled run out of the active list`, async (context) => {
    let finishStop!: (response: Response) => void;
    const pendingStop = new Promise<Response>((resolve) => { finishStop = resolve; });
    const fetch = context.mock.method(globalThis, "fetch", async () => pendingStop);
    await mountRuns();
    assert.ok(renderer);
    const { root } = renderer;
    await act(async () => last().serverSend({ type: "snapshot", runs: [running] }));
    const stop = root.findByType("button");
    await act(async () => stop.props.onClick());
    assert.equal(fetch.mock.callCount(), 1);

    const cancelled = { ...running, status: "cancelled", active: false };
    await act(async () => last().serverSend({ type: "run", run: cancelled }));
    const status = () => root.findByType("tbody").findAllByType("td")[1];
    assert.equal(status()?.findByType("span").children[0], "cancelled");

    const requested = { ...running, status: "cancel_requested" };
    const response = httpStatus === 202
      ? { run: requested, run_id: running.run_id, sop_name: running.sop_name, status: requested.status, already_terminal: false }
      : { error: "fixture stop error" };
    await act(async () => finishStop(Response.json(response, { status: httpStatus })));

    assert.equal(status()?.findByType("span").children[0], "cancelled");
    assert.equal(root.findAllByType("button").length, 0);
    assert.equal(root.findAllByType("span").some((span) => span.children.includes("Failed to stop run. Retry.")), false);
    await act(async () => root.findByType("input").props.onChange({ target: { checked: true } }));
    assert.equal(root.findAllByType("tbody").length, 0);
  });
}
