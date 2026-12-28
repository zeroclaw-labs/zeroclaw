import assert from "node:assert/strict";
import test, { afterEach, beforeEach } from "node:test";
import React, { createElement } from "react";
import { act, create, type ReactTestInstance, type ReactTestRenderer } from "react-test-renderer";

// The Live Logs page when the first page of a filter fails. Polling waits for
// that page, so the page asks for it again on the poll interval and the list
// fills in without a manual refresh. A refresh that fails after the list was
// loaded is left to the ordinary poll.

const location = { protocol: "https:", host: "zc.example", hostname: "zc.example", port: "", pathname: "/logs", search: "" };
const fakeWindow = Object.assign(new EventTarget(), {
  location,
  setTimeout: (fn: () => void, ms: number) => setTimeout(fn, ms),
  clearTimeout: (id: ReturnType<typeof setTimeout>) => clearTimeout(id),
  setInterval: (fn: () => void, ms: number) => setInterval(fn, ms),
  clearInterval: (id: ReturnType<typeof setInterval>) => clearInterval(id),
});
const fakeDocument = Object.assign(new EventTarget(), {
  hidden: false,
  activeElement: null,
  documentElement: { style: {} },
});
Object.assign(globalThis, { window: fakeWindow, document: fakeDocument, location, React });
(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT =
  true;

const DAEMON = "2026-01-01T00:00:00.000Z";
const ROW = "Current system event";

function json(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status, headers: { "Content-Type": "application/json" } });
}
function page(events: unknown[], cursor: number | null) {
  return {
    events,
    next_cursor: null,
    next_cursor_line_offset: cursor,
    at_end: false,
    persistence_enabled: true,
    daemon_started_at: DAEMON,
    attribution_keys: [],
  };
}
const EVENT = {
  id: "sys-new",
  "@timestamp": "2026-01-02T00:00:05.000Z",
  severity_number: 9,
  severity_text: "INFO",
  event: { category: "system", action: "probe" },
  zeroclaw: {},
  message: ROW,
};

// A first page carries no `since_ts`, or the daemon start; a poll asks for
// events newer than the newest row.
const isPoll = (p: URLSearchParams) => p.has("since_ts") && p.get("since_ts") !== DAEMON;

type Handler = (params: URLSearchParams) => Response;
let handler: Handler = () => json(200, page([], null));
let requests: string[] = [];
const count = (which: "load" | "poll") =>
  requests.filter((query) => isPoll(new URLSearchParams(query)) === (which === "poll")).length;

globalThis.fetch = async (input) => {
  const raw = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
  const url = new URL(raw, "https://zc.example");
  if (url.pathname !== "/api/logs") return json(404, { error: "not found" });
  requests.push(url.search);
  return handler(url.searchParams);
};

const auth = await import("../lib/auth.ts");
const { t } = await import("../lib/i18n.ts");
const { default: Logs } = await import("./Logs.tsx");

let renderer: ReactTestRenderer | null = null;

async function wait(ms: number): Promise<void> {
  await act(async () => {
    await new Promise<void>((resolve) => setTimeout(resolve, ms));
  });
}
async function mount(): Promise<ReactTestInstance> {
  await act(async () => {
    renderer = create(createElement(Logs));
  });
  await wait(60);
  assert.ok(renderer);
  return renderer.root;
}
function text(node: ReactTestInstance | string): string {
  return typeof node === "string" ? node : node.children.map(text).join("");
}

beforeEach(() => {
  requests = [];
  auth.setOidcSession({
    kind: "oidc",
    provider: "oidc.corp",
    principal_id: "principal-operator",
    display_name: "Operator",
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

test("a first page that failed is asked for again on the poll interval", async () => {
  let calls = 0;
  handler = () => {
    calls += 1;
    return calls === 1 ? json(500, { error: "boom" }) : json(200, page([EVENT], 100));
  };
  const root = await mount();
  assert.ok(text(root).includes("API 500"), "the failed load is reported");
  await wait(1000);
  assert.equal(requests.length, 1, "no second request before the poll interval has passed");
  await wait(2600); // past the 3 s poll interval
  assert.ok(text(root).includes(ROW), "the list fills in without a manual refresh");
  assert.equal(text(root).includes("API 500"), false, "the error from the failed load is cleared");
});

test("a refresh that fails after the list was loaded is left to the ordinary poll", async () => {
  let failLoads = false;
  handler = (p) => {
    if (isPoll(p)) return json(200, page([], null));
    return failLoads ? json(500, { error: "boom" }) : json(200, page([EVENT], 100));
  };
  const root = await mount();
  assert.ok(text(root).includes(ROW), "the first page is shown");
  failLoads = true;
  const refresh = root.findAllByType("button").find((b) => text(b).includes(t("common.refresh")));
  assert.ok(refresh, "the Refresh button is rendered");
  await act(async () => {
    refresh.props.onClick();
  });
  await wait(100);
  assert.ok(text(root).includes("API 500"), "the failed refresh is reported");
  const loadsAfterRefresh = count("load");
  const pollsAfterRefresh = count("poll");
  await wait(3600); // past the 3 s poll interval
  assert.equal(count("load"), loadsAfterRefresh, "the refresh is not repeated");
  assert.ok(count("poll") > pollsAfterRefresh, "the ordinary poll keeps running");
  assert.ok(text(root).includes(ROW), "the loaded rows stay");
});
