import assert from "node:assert/strict";
import test, { afterEach, type TestContext } from "node:test";
import React, { createElement } from "react";
import { act, create, type ReactTestInstance, type ReactTestRenderer } from "react-test-renderer";
import type { OidcSession } from "../lib/auth.ts";

// The agent pages for a signed-in account without the operator dashboard: the
// agents list comes from /api/agents/available, and the chat route refuses an
// agent the account may not use before any socket opens.

// The chat a successful retry opens connects through this; no real socket.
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

  sent: string[] = [];
  send(data: string): void { this.sent.push(data); }

  close(): void {
    if (this.readyState === 3) return;
    this.readyState = 3;
    this.onclose?.({ code: 1000 });
  }
}

const fakeWindow = Object.assign(new EventTarget(), {
  location: { protocol: "https:", host: "zc.example", hostname: "zc.example", port: "", pathname: "/", search: "" },
  setTimeout: (fn: () => void, ms: number) => setTimeout(fn, ms),
  clearTimeout: (id: ReturnType<typeof setTimeout>) => clearTimeout(id),
});
// The chat's outside-click and Escape handlers listen on the document.
Object.assign(globalThis, { window: fakeWindow, document: new EventTarget(), WebSocket: FakeWebSocket, React });
(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT =
  true;

const storage = new Map<string, string>();
Object.defineProperty(globalThis, "localStorage", {
  configurable: true,
  value: {
    getItem: (key: string) => storage.get(key) ?? null,
    setItem: (key: string, value: string) => storage.set(key, value),
    removeItem: (key: string) => storage.delete(key),
  },
});

const requested: string[] = [];
let agentsBody: unknown = { agents: [] };
let agentsStatus = 200;
globalThis.fetch = async (input) => {
  const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
  requested.push(url);
  if (url.endsWith("/api/agents/available")) {
    return new Response(JSON.stringify(agentsBody), {
      status: agentsStatus,
      headers: { "Content-Type": "application/json" },
    });
  }
  return new Response(JSON.stringify({ error: "no", reason: "operator_required" }), { status: 403 });
};

const { setOidcSession } = await import("../lib/auth.ts");
const { t } = await import("../lib/i18n.ts");
const { default: AgentsList } = await import("./AgentsList.tsx");
const { default: AgentChat } = await import("./AgentChat.tsx");
const { default: ChatWorkspace } = await import("./ChatWorkspace.tsx");
const { STORAGE_KEY } = await import("./chatWorkspace.state.ts");
const { MemoryRouter, Route, Routes } = await import("react-router-dom");

const scoped: OidcSession = {
  kind: "oidc",
  provider: "oidc.corp",
  principal_id: "principal-a",
  display_name: "Ada",
  admin: false,
  expires_at: 4_102_444_800,
  csrf_token: "csrf-1",
  features: { chat: true, operator_pages: false },
};

const settle = () =>
  act(async () => {
    await new Promise<void>((resolve) => setTimeout(resolve, 10));
  });

function text(node: ReactTestInstance): string {
  return node.children.map((c) => (typeof c === "string" ? c : text(c))).join("");
}

const marked = (r: ReactTestRenderer, attr: string) =>
  r.root.findAll((n) => typeof n.type === "string" && n.props[attr] !== undefined);
const availableRequests = () => requested.filter((u) => u.endsWith("/api/agents/available"));

let renderer: ReactTestRenderer | null = null;
async function render(path: string, element: React.ReactElement, routePath: string) {
  await act(async () => {
    renderer = create(
      createElement(
        MemoryRouter,
        { initialEntries: [path] },
        createElement(Routes, null, createElement(Route, { path: routePath, element })),
      ),
    );
  });
  await settle();
  assert.ok(renderer);
  return renderer;
}

afterEach(async () => {
  await act(async () => {
    renderer?.unmount();
  });
  renderer = null;
  setOidcSession(null);
  storage.clear();
  requested.length = 0;
  agentsStatus = 200;
  FakeWebSocket.instances.length = 0;
});

test("the agents page lists only the agents this account may use", async () => {
  setOidcSession(scoped);
  agentsBody = {
    agents: [
      { alias: "support", enabled: true },
      { alias: "triage", enabled: false },
    ],
  };
  const r = await render("/agents", createElement(AgentsList), "/agents");
  const rows = r.root.findAll(
    (n) => typeof n.type === "string" && n.props["data-available-agent"] !== undefined,
  );
  assert.deepEqual(
    rows.map((n) => n.props["data-available-agent"]),
    ["support", "triage"],
  );
  // Enabled agents open the chat; a disabled one is listed without a link.
  const links = r.root.findAll((n) => typeof n.props.to === "string");
  assert.deepEqual(
    [...new Set(links.map((n) => n.props.to))],
    ["/agent/support"],
  );
  const page = text(r.root);
  assert.equal(page.includes("New agent"), false);
  // No config, cost or memory reads.
  assert.deepEqual(requested.map((u) => u.replace(/^.*\/api\//, "/api/")), [
    "/api/agents/available",
  ]);
});

test("an account with no agents is told so", async () => {
  setOidcSession(scoped);
  agentsBody = { agents: [] };
  const r = await render("/agents", createElement(AgentsList), "/agents");
  assert.ok(text(r.root).includes("No agents are available to your account."));
});

test("the chat route refuses an agent the account may not use, without opening a socket", async () => {
  setOidcSession(scoped);
  agentsBody = { agents: [{ alias: "support", enabled: true }] };
  const r = await render("/agent/secret", createElement(AgentChat), "/agent/:alias");
  const notice = r.root.findAll(
    (n) => typeof n.type === "string" && n.props["data-not-available"] === "not-available",
  );
  assert.equal(notice.length, 1);
  // A list that loaded is an answer: no load error or Retry.
  assert.equal(marked(r, "data-agents-load-error").length, 0);
  assert.deepEqual(requested.map((u) => u.replace(/^.*\/api\//, "/api/")), [
    "/api/agents/available",
  ]);
});

test("a disabled agent is refused the same way", async () => {
  setOidcSession(scoped);
  agentsBody = { agents: [{ alias: "triage", enabled: false }] };
  const r = await render("/agent/triage", createElement(AgentChat), "/agent/:alias");
  assert.equal(
    r.root.findAll((n) => typeof n.type === "string" && n.props["data-not-available"] !== undefined)
      .length,
    1,
  );
});

test("a failed agent list shows a load error with Retry, not the refusal", async () => {
  setOidcSession(scoped);
  agentsStatus = 503;
  agentsBody = { error: "temporarily unavailable" };
  const r = await render("/agent/support", createElement(AgentChat), "/agent/:alias");
  assert.equal(marked(r, "data-not-available").length, 0);
  const notices = marked(r, "data-agents-load-error");
  assert.equal(notices.length, 1);
  const [notice] = notices;
  assert.ok(notice);
  assert.equal(marked(r, "data-agents-retry").length, 1);
  assert.ok(text(notice).includes("Retry"));
});

test("Retry asks again and opens the chat once the list loads", async () => {
  setOidcSession(scoped);
  agentsStatus = 503;
  agentsBody = { error: "temporarily unavailable" };
  const r = await render("/agent/support", createElement(AgentChat), "/agent/:alias");
  assert.equal(marked(r, "data-agents-load-error").length, 1);
  assert.equal(r.root.findAllByType(ChatWorkspace).length, 0);

  agentsStatus = 200;
  agentsBody = { agents: [{ alias: "support", enabled: true }] };
  const [retry] = marked(r, "data-agents-retry");
  assert.ok(retry);
  await act(async () => {
    retry.props.onClick();
  });
  await settle();

  assert.equal(availableRequests().length, 2);
  assert.equal(marked(r, "data-agents-load-error").length, 0);
  assert.equal(marked(r, "data-not-available").length, 0);
  assert.equal(r.root.findAllByType(ChatWorkspace).length, 1);
});

test("a failed agents page load shows the error with Retry, not an empty list", async () => {
  setOidcSession(scoped);
  agentsStatus = 503;
  agentsBody = { error: "temporarily unavailable" };
  const r = await render("/agents", createElement(AgentsList), "/agents");
  assert.equal(text(r.root).includes("No agents are available to your account."), false);
  assert.equal(marked(r, "data-agents-load-error").length, 1);

  agentsStatus = 200;
  agentsBody = { agents: [{ alias: "support", enabled: true }] };
  const [retry] = marked(r, "data-agents-retry");
  assert.ok(retry);
  await act(async () => {
    retry.props.onClick();
  });
  await settle();

  assert.equal(availableRequests().length, 2);
  assert.equal(marked(r, "data-agents-load-error").length, 0);
  assert.deepEqual(
    marked(r, "data-available-agent").map((n) => n.props["data-available-agent"]),
    ["support"],
  );
});

function agentKeys(...keys: string[]) {
  return Response.json({ path: "agents", keys });
}

function agentProperties(prefix: string) {
  return Response.json({ entries: [{ path: `${prefix}.enabled`, value: "true", populated: true }] });
}

function loadFailure() {
  return Response.json({ error: "agent configuration unavailable" }, { status: 503 });
}

function stubOperatorFetch(
  context: TestContext,
  loadKeys: () => Response,
  loadProperties: (prefix: string) => Response | Promise<Response> = agentProperties,
  patch: (body: unknown) => Response = () => Response.json({ saved: true, results: [] }),
) {
  const fixtureFetch: typeof fetch = async (input, init) => {
    const url = new URL(String(input), "https://zc.example");
    switch (url.pathname) {
      case "/api/config/map-keys":
        return url.searchParams.get("path") === "agents" ? loadKeys() : Response.json({ keys: [] });
      case "/api/config/list": {
        const prefix = url.searchParams.get("prefix") ?? "";
        return prefix.startsWith("agents.") ? loadProperties(prefix) : Response.json({ entries: [] });
      }
      case "/api/config":
        assert.equal(init?.method, "PATCH");
        return patch(JSON.parse(String(init?.body)));
      case "/api/sessions":
      case "/api/memory":
        return Response.json([]);
      case "/api/cost":
        return Response.json({});
      default:
        throw new Error(`Unexpected operator fixture request ${url.pathname}`);
    }
  };
  context.mock.method(globalThis, "fetch", fixtureFetch);
}

const renderOperatorAgents = () => render("/agents", createElement(AgentsList), "/agents");

const retryButtons = (r: ReactTestRenderer) =>
  r.root.findAll((n) => n.type === "button" && text(n) === t("common.retry"));

const agentRows = (r: ReactTestRenderer) =>
  r.root.findAll((n) => n.type === "button" && n.props["aria-haspopup"] === "dialog");

const agentRowLabels = (r: ReactTestRenderer) => agentRows(r).map((row) => row.props["aria-label"]);

test("an operator load failure offers Retry and hides the empty state", async (context) => {
  stubOperatorFetch(context, loadFailure);
  const r = await renderOperatorAgents();

  assert.match(text(r.root), /agent configuration unavailable/);
  assert.ok(!text(r.root).includes(t("agents_list.empty_title")), "the empty state is hidden");
  assert.ok(!text(r.root).includes(t("agents_list.start_quickstart")));
  assert.equal(retryButtons(r).length, 1);
});

test("operator Retry loads the list again and clears the error", async (context) => {
  const loadKeys = context.mock.fn(loadFailure);
  loadKeys.mock.mockImplementationOnce(() => agentKeys("ops"), 1);
  stubOperatorFetch(context, loadKeys);
  const r = await renderOperatorAgents();

  const [retry] = retryButtons(r);
  assert.ok(retry, "the load error offers Retry");
  await click(retry);

  assert.equal(loadKeys.mock.callCount(), 2);
  assert.doesNotMatch(text(r.root), /agent configuration unavailable/);
  assert.equal(retryButtons(r).length, 0);
  assert.deepEqual(agentRowLabels(r), ["Open ops detail"]);
});

test("a successful empty operator list shows the Quickstart empty state", async (context) => {
  stubOperatorFetch(context, () => agentKeys());
  const r = await renderOperatorAgents();

  assert.ok(text(r.root).includes(t("agents_list.empty_title")));
  assert.ok(text(r.root).includes(t("agents_list.start_quickstart")));
  assert.equal(r.root.findAllByProps({ role: "alert" }).length, 0);
  assert.equal(retryButtons(r).length, 0);
  assert.equal(agentRows(r).length, 0);
});

for (const status of [200, 503]) {
  test(`an older operator refresh returning ${status} cannot replace a newer result`, async (context) => {
    const loadKeys = context.mock.fn(loadFailure);
    const oldPrefix = `agents.stale-${status}`;
    loadKeys.mock.mockImplementationOnce(() => agentKeys(`stale-${status}`), 1);
    loadKeys.mock.mockImplementationOnce(() => agentKeys("ops"), 2);
    let finishOldRequest!: (response: Response) => void;
    const oldResponse = new Promise<Response>((resolve) => { finishOldRequest = resolve; });
    let oldRequestStarted = false;
    stubOperatorFetch(context, loadKeys, (prefix) => {
      if (prefix !== oldPrefix) return agentProperties(prefix);
      oldRequestStarted = true;
      return oldResponse;
    });
    const r = await renderOperatorAgents();
    const [retry] = retryButtons(r);
    assert.ok(retry, "the load error offers Retry");
    const refresh: () => void | Promise<void> = retry.props.onClick;
    try {
      // Hold the first retry in the per-agent lookup. Invoke the same handler
      // again while that lookup is pending, after map-keys has settled.
      await act(async () => { void refresh(); });
      assert.ok(oldRequestStarted);
      await act(async () => { await refresh(); });
      assert.deepEqual(agentRowLabels(r), ["Open ops detail"]);
    } finally {
      await act(async () => {
        finishOldRequest(status === 200 ? agentProperties(oldPrefix) : loadFailure());
      });
    }
    await settle();

    assert.equal(loadKeys.mock.callCount(), 3);
    assert.deepEqual(agentRowLabels(r), ["Open ops detail"]);
    assert.doesNotMatch(text(r.root), /agent configuration unavailable/);
    assert.equal(retryButtons(r).length, 0);
  });
}

test("an operator can recover from a toggle error without losing the loaded list", async (context) => {
  const patch = context.mock.fn((body: unknown) => {
    assert.deepEqual(body, [{ op: "replace", path: "/agents/ops/enabled", value: false }]);
    return Response.json({ saved: true, results: [] });
  });
  patch.mock.mockImplementationOnce(
    () => Response.json({ error: "could not update agent" }, { status: 500 }),
  );
  stubOperatorFetch(context, () => agentKeys("ops"), agentProperties, patch);
  const r = await renderOperatorAgents();

  const [row] = agentRows(r);
  assert.ok(row);
  await click(row);
  const toggle = () => r.root.find((n) => n.type === "button" && n.props["aria-pressed"] !== undefined);
  await click(toggle());

  assert.match(text(r.root), /could not update agent/);
  assert.equal(agentRows(r).length, 1);
  assert.equal(retryButtons(r).length, 0);
  assert.equal(toggle().props["aria-pressed"], true);
  await click(toggle());

  assert.equal(patch.mock.callCount(), 2);
  assert.equal(toggle().props["aria-pressed"], false);
  assert.doesNotMatch(text(r.root), /could not update agent/);
});


test("the first scoped voice submission starts a conversation and preserves operator-only uploads", async () => {
  setOidcSession(scoped);
  agentsBody = { agents: [{ alias: "support", enabled: true }] };
  const { default: Voice } = await import("../components/BrowserVoiceControls.tsx");
  const r = await render("/agent/support", createElement(AgentChat), "/agent/:alias");
  assert.equal(FakeWebSocket.instances.length, 0);
  assert.equal(r.root.findAll((n) => n.type === "input" && n.props.type === "file").length, 0);
  await act(async () => { r.root.findByType(Voice).props.onTranscript("Synthetic voice request"); });
  await act(async () => { r.root.findByType(Voice).props.onSilence(); });
  await settle();
  assert.equal(FakeWebSocket.instances.length, 1);
  const socket = FakeWebSocket.instances[0]!;
  await act(async () => {
    socket.readyState = FakeWebSocket.OPEN;
    socket.onopen?.();
    socket.onmessage?.({ data: JSON.stringify({ type: "session_start", session_id: "synthetic-session" }) });
  });
  assert.deepEqual(socket.sent.map((data) => JSON.parse(data)).filter((frame) => frame.type === "message"), [
    { type: "message", content: "Synthetic voice request", attachments: [] },
  ]);
});

const chatAliases = ["apricot", "birch", "cedar"];

function seedSplit(active: string, pair: [string, string]) {
  setOidcSession(scoped);
  agentsBody = { agents: chatAliases.map((alias) => ({ alias, enabled: true })) };
  storage.set(STORAGE_KEY, JSON.stringify({
    version: 2,
    tabs: chatAliases.map((alias) => ({ key: alias, alias, sessionId: `session-${alias}` })),
    activeKey: active,
    layout: "split",
    splitKeys: pair,
  }));
}

function renderChat(alias: string) {
  return render(`/agent/${alias}`, createElement(AgentChat), "/agent/:alias");
}

function chatTab(r: ReactTestRenderer, alias: string) {
  return r.root.find((n) => n.type === "button" && n.props.id === `chat-tab-${alias}`);
}

async function click(button: ReactTestInstance) {
  await act(async () => { button.props.onClick(); });
}

function assertVisibleChats(r: ReactTestRenderer, ...aliases: string[]) {
  const panels = r.root.findAll((n) => n.type === "div" && n.props.role === "tabpanel");
  assert.deepEqual(
    panels.filter((n) => n.props["aria-hidden"] === false).map((n) => n.props.id),
    aliases.map((alias) => `chat-panel-${alias}`),
  );
}

test("selecting a hidden chat replaces the focused left pane and keeps the right pane", async () => {
  seedSplit("apricot", ["apricot", "birch"]);
  const r = await renderChat("apricot");
  assertVisibleChats(r, "apricot", "birch");

  await click(chatTab(r, "cedar"));
  assert.equal(chatTab(r, "cedar").props["aria-selected"], true);
  assertVisibleChats(r, "cedar", "birch");

  await click(chatTab(r, "birch"));
  assert.equal(chatTab(r, "birch").props["aria-selected"], true);
  assertVisibleChats(r, "cedar", "birch");
});

test("selecting a hidden chat replaces the focused right pane and keeps the left pane", async () => {
  seedSplit("birch", ["apricot", "birch"]);
  const r = await renderChat("birch");
  assertVisibleChats(r, "apricot", "birch");

  await click(chatTab(r, "cedar"));
  assert.equal(chatTab(r, "cedar").props["aria-selected"], true);
  assertVisibleChats(r, "apricot", "cedar");
});

test("switching from split to tabs and back preserves both chats in order", async () => {
  seedSplit("cedar", ["birch", "cedar"]);
  const r = await renderChat("cedar");
  assertVisibleChats(r, "birch", "cedar");

  await click(r.root.find((n) => n.type === "button" && n.props["aria-label"] === "Tabs view"));
  assertVisibleChats(r, "cedar");

  await click(r.root.find((n) => n.type === "button" && n.props["aria-label"] === "Split view"));
  assertVisibleChats(r, "birch", "cedar");
});

test("opening the selected chat again restores the updated split pair", async () => {
  seedSplit("birch", ["apricot", "birch"]);
  const r = await renderChat("birch");
  await click(chatTab(r, "cedar"));
  assertVisibleChats(r, "apricot", "cedar");
  await act(async () => { r.unmount(); });

  const restored = await renderChat("cedar");
  assert.equal(chatTab(restored, "cedar").props["aria-selected"], true);
  assertVisibleChats(restored, "apricot", "cedar");
});

const { default: AgentAvatar } = await import('../components/AgentAvatar.tsx');
const png = btoa('\x89PNG\r\n\x1a\n');
const pngResponse = () => Response.json({ size: 8, encoding: 'base64', content: png });
const icon = (alias: string, path?: string) => createElement(AgentAvatar, { alias, path, className: 'h-5' });

test('an operator avatar comes from the agent workspace and falls back on decode failure', async (ctx) => {
  const calls: string[] = [];
  ctx.mock.method(globalThis, 'fetch', async (url: string) => {
    calls.push(url);
    return url.includes('/config/prop') ? Response.json({ value: 'icons/a b.png' }) : pngResponse();
  });
  await act(async () => { renderer = create(icon('ops')); });
  const root = renderer!.root;
  assert.deepEqual(calls, ['/api/config/prop?path=agents.ops.avatar', '/api/agents/ops/workspace/read?path=icons%2Fa%20b.png']);
  const image = root.findByType('img');
  assert.equal(image.props.src, `data:image/png;base64,${png}`);
  assert.equal(image.props.alt, '');
  await act(async () => { image.props.onError(); });
  assert.equal(root.findAllByType('img').length, 0);
  assert.equal(root.findAllByType('svg').length, 1);
});

test('chat-only accounts never fetch avatars or their config', async () => {
  setOidcSession(scoped);
  await act(async () => { renderer = create(icon('support')); });
  await act(async () => { renderer!.update(icon('support', 'image.png')); });
  assert.deepEqual(requested, []);
  assert.equal(renderer!.root.findAllByType('img').length, 0);
});

test('the dashboard never requests external or escaping paths and rejects non-raster and large content', async (ctx) => {
  const replies = [
    () => Response.json({ encoding: 'base64', size: 6, content: btoa('<svg/>') }),
    () => Response.json({ encoding: 'base64', size: 262145, content: png }),
    () => Response.json({ error: 'missing' }, { status: 404 }),
  ];
  const calls: string[] = [];
  ctx.mock.method(globalThis, 'fetch', async (url: string) => {
    calls.push(url);
    return replies.shift()!();
  });
  await act(async () => { renderer = create(icon('ops', '')); });
  for (const path of ['https://example.com/x.png', '/outside.png', '../outside.jpg', 'logo.svg', 'a\\b.png', '<unset>']) {
    await act(async () => { renderer!.update(icon('ops', path)); });
  }
  assert.equal(calls.length, 0);
  for (const path of ['fake.png', 'large.png', 'missing.png']) {
    await act(async () => { renderer!.update(icon('ops', path)); });
    assert.equal(renderer!.root.findAllByType('img').length, 0);
  }
  assert.equal(calls.length, 3);
});

test('an older avatar response cannot replace a new alias or survive a permission change', async (ctx) => {
  let resolveOld!: (value: Response) => void;
  const old = new Promise<Response>(resolve => { resolveOld = resolve; });
  ctx.mock.method(globalThis, 'fetch', async (url: string) => url.includes('/ops/') ? old : pngResponse());
  await act(async () => { renderer = create(icon('ops', 'a.png')); });
  await act(async () => { renderer!.update(icon('support', 'b.png')); });
  await act(async () => { resolveOld(Response.json({ error: 'missing' }, { status: 404 })); });
  assert.equal(renderer!.root.findByType('img').props.src, `data:image/png;base64,${png}`);
  await act(async () => { setOidcSession(scoped); });
  assert.equal(renderer!.root.findAllByType('img').length, 0);
});

test('Discard all ignores a pending avatar upload without blocking a later selection', async (ctx) => {
  const { default: AgentAvatarField } = await import('../components/sections/AgentAvatarField.tsx');
  const { ConfigDraftProvider, useConfigDraft } = await import('../lib/draftStore.tsx');
  const id = 'agents.ops.avatar';
  let draft!: ReturnType<typeof useConfigDraft>;
  function Field() {
    draft = useConfigDraft();
    const entry = draft.drafts[id];
    return createElement(AgentAvatarField, {
      id, value: entry && !entry.invalidNumber ? entry.input : 'existing.png',
      onChange: value => draft.setDraft(id, value, value),
    });
  }

  // Delay the HTTP response, not thumbnail creation. Discarding other edits
  // leaves the saved avatar path unchanged while the request is in flight.
  const blob = new Blob([Uint8Array.from(atob(png), c => c.charCodeAt(0))]);
  const file = new File([blob], 'test.png', { type: 'image/png' });
  const bitmap = Object.getOwnPropertyDescriptor(globalThis, 'createImageBitmap');
  const canvas = { getContext: () => ({ drawImage() {} }), toBlob: (done: (b: Blob) => void) => done(blob) };
  Object.assign(document, { createElement: () => canvas });
  Object.assign(globalThis, { createImageBitmap: async () => ({ width: 1, height: 1, close() {} }) });
  ctx.after(() => {
    Reflect.deleteProperty(document, 'createElement');
    if (bitmap) Object.defineProperty(globalThis, 'createImageBitmap', bitmap);
    else Reflect.deleteProperty(globalThis, 'createImageBitmap');
  });
  const uploads: Array<(r: Response) => void> = [];
  ctx.mock.method(globalThis, 'fetch', (url: string) => {
    assert.equal(url, '/api/upload?agent=ops');
    return new Promise<Response>(resolve => uploads.push(resolve));
  });
  await act(async () => { renderer = create(createElement(ConfigDraftProvider, null, createElement(Field))); });
  const picker = () => renderer!.root.findByProps({ type: 'file' });
  const choose = () => act(async () => { picker().props.onChange({ target: { files: [file] } }); });
  const path = `webui_uploads/webui_${'a'.repeat(32)}.png`;
  await act(async () => draft.setDraft('agents.ops.name', 'edit'));
  await choose();
  assert.equal(uploads.length, 1);
  assert.equal(picker().props.disabled, true);
  await act(async () => draft.discardAll());
  await act(async () => uploads[0]!(Response.json({ path })));
  assert.deepEqual(draft.drafts, {});
  assert.equal(picker().props.disabled, false);
  await choose();
  assert.equal(uploads.length, 2);
  await act(async () => uploads[1]!(Response.json({ path })));
  assert.deepEqual(draft.drafts, { [id]: { input: path, value: path } });
});
