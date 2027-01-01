import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import React, { act, createElement } from 'react';
import { Window } from 'happy-dom';
import type { AgentContextValue, AgentSessionRuntime, SessionSocket } from './AgentContext.tsx';
import type { ChatModelSelection, ConversationCostStats, WsMessage } from '../types/api.ts';

// Mount the actual chat page in a DOM: this exercises the socket receiver,
// context provider, and final meter element rather than a helper snapshot.
const dom = new Window({ url: 'http://localhost/' });
for (const key of [
  'window', 'document', 'navigator', 'localStorage', 'HTMLElement', 'HTMLInputElement',
  'HTMLTextAreaElement', 'Node', 'Element', 'Event', 'MouseEvent', 'KeyboardEvent',
  'Text', 'MutationObserver', 'ResizeObserver', 'DOMRect', 'Range',
] as const) {
  Object.defineProperty(globalThis, key, {
    configurable: true, writable: true,
    value: key === 'window' ? dom : dom[key as keyof Window],
  });
}
Object.assign(globalThis, {
  React,
  IS_REACT_ACT_ENVIRONMENT: true,
  getComputedStyle: dom.getComputedStyle.bind(dom),
  requestAnimationFrame: dom.requestAnimationFrame.bind(dom),
  cancelAnimationFrame: dom.cancelAnimationFrame.bind(dom),
});
let modelPickerProperty: Promise<unknown> | undefined;
const costRequests: string[] = [];
const costReply = {
  cost: { daily_cost_usd: 1.42, monthly_cost_usd: 12.5 },
  budget: { tracking: true, daily_limit_usd: 10, monthly_limit_usd: 100, warn_at_percent: 80 },
  conversation: {
    cost_usd: 0.0042, input_tokens: 2_000, output_tokens: 300, cached_input_tokens: 500,
    cache_creation_input_tokens: 0, total_tokens: 2_300, unpriced_tokens: 0,
    request_count: 2, by_model: {}, cache_reported_input_tokens: 2_000,
  } as ConversationCostStats,
  period_models: {
    daily: [{ model: 'gemini-helium', cost_usd: 1.42 }],
    monthly: [{ model: 'gemini-helium', cost_usd: 6.5 }, { model: 'astra-1', cost_usd: 6 }],
  },
};
globalThis.fetch = async (input) => {
  const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
  let body: unknown;
  if (url.includes('/api/cost?')) {
    costRequests.push(url.slice(url.indexOf('/api/cost?')));
    body = costReply;
  }
  else if (url.includes('/api/config/catalog')) body = { providers: [] };
  else if (url.includes('/api/status')) body = { model: 'fixture-model' };
  else if (url.includes('/api/config/prop')) body = await (modelPickerProperty ?? { path: '', value: '<unset>' });
  else if (url.includes('/api/config/list')) body = { entries: [] };
  else if (url.endsWith('/api/sessions')) body = { sessions: [] };
  else return new Response('{"error":"not found"}', { status: 404 });
  return new Response(JSON.stringify(body), { headers: { 'content-type': 'application/json' } });
};

const { createRoot } = await import('react-dom/client');
const { MemoryRouter } = await import('react-router-dom');
const { AgentProvider, useAgent } = await import('./AgentContext.tsx');
const { AgentChatInner } = await import('../pages/AgentChat.tsx');
const { DraftContext } = await import('../hooks/useDraft.ts');

class MeterSocket implements SessionSocket {
  usage: (sessionId: string) => Promise<unknown> = async () => null;
  checkCodexUsage(sessionId: string): Promise<unknown> { return this.usage(sessionId); }
  onMessage: ((msg: WsMessage) => void) | null = null;
  onOpen: (() => void) | null = null;
  onClose: ((ev: CloseEvent) => void) | null = null;
  onError: ((ev: Event) => void) | null = null;
  connected = false;
  sentMessages = 0;
  connect(): void { this.connected = true; this.onOpen?.(); }
  disconnect(): void { this.connected = false; }
  selections: (ChatModelSelection | undefined)[] = [];
  sendMessage(_content: string, selection?: ChatModelSelection): void {
    this.sentMessages += 1;
    this.selections.push(selection);
  }
  sendApprovalResponse(): void {}
}

async function mountMeter(options: { conversationPerSocket?: boolean } = {}) {
  localStorage.clear();
  localStorage.setItem('zeroclaw_active_session.ops', 'meter-session');
  let socket = new MeterSocket();
  const sockets: MeterSocket[] = [];
  const runtime: AgentSessionRuntime = {
    createSocket: () => {
      socket = new MeterSocket();
      sockets.push(socket);
      return socket;
    },
    getMessages: async (sessionId) => ({ session_id: sessionId, session_persistence: true, messages: [] }),
    getState: async (sessionId) => ({ session_id: sessionId, state: 'idle' }),
    delete: async () => ({ deleted: true }),
    rename: async (sessionId, name) => ({ session_id: sessionId, name }),
    mintId: () => 'meter-session',
  };
  const drafts = new Map<string, string>();
  let current: AgentContextValue | undefined;
  function Probe() { current = useAgent(); return null; }
  const container = document.createElement('div');
  document.body.appendChild(container);
  const root = createRoot(container);
  await act(async () => {
    root.render(createElement(MemoryRouter, null,
      createElement(AgentProvider, {
        agentAlias: 'ops', sessionRuntime: runtime,
        children: createElement(React.Fragment, null,
          createElement(Probe),
          createElement(DraftContext.Provider, { value: {
            getDraft: (key: string) => drafts.get(key) ?? '',
            setDraft: (key: string, value: string) => { drafts.set(key, value); },
            clearDraft: (key: string) => { drafts.delete(key); },
          } }, createElement(AgentChatInner, { agentAlias: 'ops' }))),
      })));
  });
  if (!options.conversationPerSocket) {
    assert.ok(socket.onMessage, 'the real AgentProvider installs the receiving callback');
  }
  assert.ok(current?.hydrated, 'chat hydration completes before events are delivered');
  function button(label: string) {
    const el = [...container.querySelectorAll('button')].find((b) => b.textContent?.trim() === label);
    assert.ok(el, `button ${label} is rendered`);
    return el;
  }
  return {
    get socket() { return socket; },
    sockets,
    context: () => current,
    button,
    async openModels() {
      const trigger = container.querySelector<HTMLButtonElement>('button[data-model-picker]');
      assert.ok(trigger && !trigger.disabled, 'model picker is available');
      await act(async () => { trigger.click(); });
    },
    text: () => container.textContent ?? '',
    routeMode: () => container.querySelector('button[data-route-mode]')
      ?.getAttribute('data-route-mode') ?? 'hidden',
    async click(label: string) {
      await act(async () => { button(label).click(); });
    },
    async refreshModels() { await act(async () => { current?.refreshModels(); }); },
    async switchModel(model: string) { await act(async () => { await current?.switchModel(model); }); },
    async clearAllMessages() { await act(async () => { current?.clearAllMessages(); }); },
    async sendMessage(content: string) { await act(async () => { current?.sendMessage(content); }); },
    async receive(frame: WsMessage) {
      await act(async () => { socket.onMessage?.(frame); });
    },
    async receiveBatch(frames: WsMessage[]) {
      await act(async () => { for (const frame of frames) socket.onMessage?.(frame); });
    },
    async switchSession() {
      await act(async () => { assert.equal(current?.goToSession('next-meter-session'), true); });
    },
    meter(): string | null {
      // AgentChat's visible meter is the span containing the usage label.
      return [...container.querySelectorAll('span')]
        .map((span) => span.textContent ?? '')
        .find((text) => text.includes(' / ') && text.includes('[') && text.includes('%')) ?? null;
    },
    trimMarker(): string | null {
      // The bar draws its trim threshold as a CSS divider, not a text glyph.
      return container.querySelector('[data-context-bar-trim]')
        ?.getAttribute('data-context-bar-trim') ?? null;
    },
    async unmount() { await act(async () => { root.unmount(); }); container.remove(); },
  };
}

function done(overrides: Partial<WsMessage> = {}): WsMessage {
  return {
    type: 'done', full_response: 'fixture answer', last_input_tokens: 180_000,
    input_tokens: 180_000, max_context_tokens: 160_000, model_context_window: 200_000,
    ...overrides,
  };
}
function trim(overrides: Partial<WsMessage> = {}): WsMessage {
  return {
    type: 'history_trimmed', dropped_messages: 4, dropped_turns: 1, kept_turns: 1,
    reason: 'context token budget exceeded', token_budget: 200_000,
    tokens_before: 180_000, tokens_after: 90_000, tokens_after_source: 'calibrated',
    unsatisfiable_floor: true, ...overrides,
  };
}
function assertCount(text: string | null, count: number, denominator = 200_000) {
  assert.ok(text, 'the actual chat meter is present');
  assert.ok(text.includes(`${count.toLocaleString().padStart(7)} / ${denominator.toLocaleString().padStart(7)}`), text);
}

// One mounted page receives each sequence so stale state and final-frame
// overwrites are observable at the user's actual meter.
test('actual web meter retains a real terminal trim and canonical limits', async () => {
  const mounted = await mountMeter();
  try {
    await mounted.receive(done());
    assertCount(mounted.meter(), 180_000);
    const before = mounted.meter();
    await mounted.receive(trim({ dropped_messages: 0 }));
    assert.equal(mounted.meter(), before, 'a zero-drop floor notice must not change the meter');
    await mounted.receive(trim({ tokens_after: undefined }));
    assert.equal(mounted.meter(), before, 'message-only trimming has no count');

    await mounted.receive(trim());
    assertCount(mounted.meter(), 90_000);
    assert.ok(mounted.trimMarker(), 'the emergency event threshold cannot erase the canonical trim marker');
    const after = mounted.meter();
    await mounted.receive(done({ context_input_tokens: 90_000, context_input_tokens_source: 'calibrated' }));
    assert.equal(mounted.meter(), after, 'done cannot restore the old measured prompt');

    await mounted.receive(done({ last_input_tokens: 70_000 }));
    assertCount(mounted.meter(), 70_000);
    await mounted.receive(done({ last_input_tokens: null }));
    assertCount(mounted.meter(), 0);
    await mounted.receive(done({ last_input_tokens: undefined, input_tokens: 42_000 }));
    assertCount(mounted.meter(), 42_000);
    await mounted.receive(done({ last_input_tokens: undefined, input_tokens: undefined }));
    assertCount(mounted.meter(), 42_000);
    await mounted.receive(done({ last_input_tokens: null, context_input_tokens: 6_000 }));
    assertCount(mounted.meter(), 6_000);

    // With no configured capacity, disabled/unknown budgets remain hidden.
    for (const max_context_tokens of [0, undefined]) {
      await mounted.receive(done({ max_context_tokens, model_context_window: undefined }));
      assert.equal(mounted.meter(), null);
      await mounted.receive(trim());
      assert.equal(mounted.meter(), null, 'a trim must not invent a configured denominator');
    }
    // Known capacity remains visible when proactive trimming is disabled.
    await mounted.receive(done({ max_context_tokens: 0 }));
    await mounted.receive(trim());
    assertCount(mounted.meter(), 90_000);
    assert.equal(mounted.trimMarker(), null, 'disabled trimming has no threshold marker');
  } finally { await mounted.unmount(); }
});

test('actual web meter does not restore pre-trim usage on done', async () => {
  const mounted = await mountMeter();
  try {
    await mounted.receive(done());
    await mounted.receive(trim({ token_budget: 160_000, unsatisfiable_floor: undefined }));
    assertCount(mounted.meter(), 90_000);
    await mounted.receive(done({ context_input_tokens: 90_000, context_input_tokens_source: 'calibrated' }));
    assertCount(mounted.meter(), 90_000);
  } finally { await mounted.unmount(); }
});

test('actual web meter labels derived counts and clears provenance with measured or absent usage', async () => {
  const mounted = await mountMeter();
  try {
    await mounted.receive(done());
    const measured = mounted.meter();
    assert.ok(measured && !measured.includes('~'), measured ?? 'missing meter');
    for (const source of ['calibrated', 'estimate']) {
      await mounted.receive(trim({ tokens_after_source: source }));
      const derived = mounted.meter();
      assert.ok(derived, 'derived meter is present');
      assert.ok(derived.includes('~ 90,000 / 200,000'), derived);
      assert.ok(derived.includes('~45%'), derived);
      assert.equal(derived.length, measured.length, 'source marker reuses the measured separator cells');
      await mounted.receive(trim({ dropped_messages: 0, tokens_after_source: 'provider' }));
      assert.equal(mounted.meter(), derived);
      await mounted.receive(trim({ tokens_after: undefined, tokens_after_source: 'provider' }));
      assert.equal(mounted.meter(), derived);
      await mounted.receive(done({ context_input_tokens: 90_000, context_input_tokens_source: source }));
      assert.equal(mounted.meter(), derived, 'done preserves both derived count and source');
      await mounted.receive(done({ last_input_tokens: 90_000 }));
      assert.ok(!mounted.meter()?.includes('~'), 'same count with measured provenance clears the marker');
    }
    await mounted.receiveBatch([done(), trim()]);
    assert.ok(mounted.meter()?.includes('~45%'), 'batched frames retain count and source together');
    await mounted.receive(done({ last_input_tokens: null }));
    assertCount(mounted.meter(), 0);
    assert.ok(!mounted.meter()?.includes('~'), 'absent usage clears provenance');
    await mounted.receive(trim());
    await mounted.switchSession();
    assertCount(mounted.meter(), 0);
    assert.ok(!mounted.meter()?.includes('~'), 'session reset clears provenance with count');
  } finally { await mounted.unmount(); }
});

// Recorded from websocket_terminal_trim_survives_done_without_changing_usage_or_next_turn.
// Override with a fresh capture to prove both ends on the same revision.
const capturedFrames = process.env.ZEROCLAW_CONTEXT_METER_TEST_FRAMES_PATH
  ?? new URL('./fixtures/context-meter-ws-frames.json', import.meta.url);
test('real gateway terminal frames reach the actual web meter unchanged', async () => {
  const frames = JSON.parse(await readFile(capturedFrames, 'utf8')) as WsMessage[];
  const terminal = [...frames].reverse().find((frame) => frame.type === 'done');
  const lastTrim = [...frames].reverse().find((frame) => frame.type === 'history_trimmed');
  assert.ok(terminal && lastTrim && typeof lastTrim.tokens_after === 'number');
  assert.notEqual(terminal.last_input_tokens, lastTrim.tokens_after);
  const mounted = await mountMeter();
  try {
    // The first completed turn provides the canonical route snapshot. The
    // captured trim/done sequence then updates the same mounted chat page.
    await mounted.receive(done({ ...terminal, context_input_tokens: undefined, context_input_tokens_source: undefined }));
    for (const frame of frames) await mounted.receive(frame);
    assertCount(mounted.meter(), lastTrim.tokens_after, terminal.model_context_window ?? terminal.max_context_tokens);
    assert.equal(terminal.context_input_tokens, lastTrim.tokens_after);
    assert.equal(terminal.context_input_tokens_source, lastTrim.tokens_after_source);
    const denominator = terminal.model_context_window ?? terminal.max_context_tokens;
    assert.ok(denominator);
    const approximatePercent = `~${(100 * lastTrim.tokens_after / denominator).toFixed(0)}%`;
    assert.ok(mounted.meter()?.includes(approximatePercent), 'captured calibrated count remains approximate');
  } finally { await mounted.unmount(); }
});

test.after(async () => { await dom.happyDOM.close(); });

function usageFrame(percent: number) {
  return {
    status: 'ok', route: 'openai.fixture-override', checked_at: '2027-01-15T08:00:00Z',
    five_hour: { used_percent: percent, resets_at: null }, weekly: null,
  };
}

test('Codex usage displays the server-selected route before the first message', async () => {
  const chat = await mountMeter();
  try {
    let checks = 0;
    chat.socket.usage = async (sessionId) => {
      assert.equal(sessionId, 'meter-session');
      checks += 1;
      return { ...usageFrame(37), route: 'openai.fixture' };
    };
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true,
    });
    assert.equal(checks, 0, 'route selection alone never checks quota');
    costRequests.length = 0;
    await chat.click('Usage');
    await settle();
    assert.deepEqual(costRequests, ['/api/cost?conversation=meter-session']);
    assert.match(chat.text(), /This conversation · all routes/);
    assert.match(chat.text(), /Input tokens2,000Output tokens300Cached input tokens500Cache hit \(reported input\)25%/);
    assert.doesNotMatch(chat.text(), /Today, all activity/);
    assert.match(chat.text(), /Chat route: openai\.fixture/);
    assert.match(chat.text(), /37% used/);
    assert.equal(checks, 1);
    const panel = document.getElementById(chat.button('Usage').getAttribute('aria-controls')!);
    assert.equal(panel?.querySelectorAll('button').length, 1, 'one shared refresh control');
    assert.equal(panel?.querySelector('button'), chat.button('Refresh'));
    assert.match(chat.button('Refresh').title, /Codex subscription/);
    await chat.click('Refresh');
    await settle();
    assert.equal(costRequests.length, 2);
    assert.equal(checks, 2, 'one click refreshes both local totals and idle quota');
    await chat.click('Usage');
    assert.equal(checks, 2, 'closing must not send a check');
    await chat.click('Usage');
    assert.equal(checks, 3, 'one fresh check per explicit open');
    assert.equal(chat.socket.sentMessages, 0, 'checking usage does not send a message');
  } finally {
    await chat.unmount();
  }
});

test('Codex usage hides unless the active route supports native Codex checks', async () => {
  const chat = await mountMeter();
  try {
    assert.doesNotMatch(chat.routeMode(), /codex/, 'hidden before session_start');
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
    });
    assert.doesNotMatch(chat.routeMode(), /codex/, 'hidden when flag is absent');
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: false,
    });
    assert.doesNotMatch(chat.routeMode(), /codex/, 'hidden on non-Codex route');
    await chat.refreshModels();
    assert.doesNotMatch(chat.routeMode(), /codex/, 'stays hidden after model refresh');

    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true,
    });
    assert.match(chat.routeMode(), /codex/, 'shown on native Codex route');

    await chat.receive({ ...done(), codex_usage_available: false });
    assert.doesNotMatch(chat.routeMode(), /codex/, 'hides after in-turn switch off Codex');

    await chat.receive({ ...done(), codex_usage_available: true });
    assert.match(chat.routeMode(), /codex/, 'shows after in-turn switch onto Codex');

    await chat.receive(done());
    assert.match(chat.routeMode(), /codex/, 'done omitting flag preserves current state');

    const staleClose = chat.socket.onClose;
    await chat.switchSession();
    assert.doesNotMatch(chat.routeMode(), /codex/, 'hides until the new session reports availability');

    await chat.receive({
      type: 'session_start', session_id: 'next-meter-session', message_count: 0,
      codex_usage_available: true,
    });
    assert.match(chat.routeMode(), /codex/, 'shows after new session confirms Codex route');

    await act(async () => { staleClose?.(new CloseEvent('close')); });
    assert.match(chat.routeMode(), /codex/, 'stale socket close must not clobber active socket');

    await act(async () => { chat.socket.onClose?.(new CloseEvent('close')); });
    assert.doesNotMatch(chat.routeMode(), /codex/, 'active socket close resets availability');
  } finally {
    await chat.unmount();
  }
});

test('Codex usage resets on direct socket replacement in switchModel and clearAllMessages', async () => {
  const chat = await mountMeter();
  try {
    const initialSocket = chat.socket;
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true,
    });
    assert.match(chat.routeMode(), /codex/, 'shown on initial Codex socket');

    await chat.switchModel('anthropic.other');
    assert.notEqual(chat.socket, initialSocket, 'switchModel replaces the socket directly');
    assert.doesNotMatch(chat.routeMode(), /codex/, 'switchModel hides stale availability immediately');
    assert.equal(chat.context()?.codexUsageAvailable, false);

    // Confirm on the replacement socket so the model-switch watchdog is cleared.
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true,
    });
    assert.match(chat.routeMode(), /codex/, 'shown again after replacement session_start');

    const switchedSocket = chat.socket;
    await chat.clearAllMessages();
    assert.notEqual(chat.socket, switchedSocket, 'clearAllMessages replaces the socket directly');
    assert.doesNotMatch(chat.routeMode(), /codex/, 'clearAllMessages hides stale availability immediately');
    assert.equal(chat.context()?.codexUsageAvailable, false);
  } finally {
    await chat.unmount();
  }
});

test('Codex usage follows aborted, error, and idle status frames', async () => {
  const chat = await mountMeter();
  try {
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: false,
    });
    for (const type of ['aborted', 'error', 'codex_usage_status'] as const) {
      await chat.receive({ type, codex_usage_available: true });
      assert.match(chat.routeMode(), /codex/, `${type} selects Codex`);
      await chat.receive({ type });
      assert.match(chat.routeMode(), /codex/, `${type} without the flag keeps state`);
      await chat.receive({ type, codex_usage_available: false });
      assert.doesNotMatch(chat.routeMode(), /codex/, `${type} drops Codex`);
    }
  } finally {
    await chat.unmount();
  }
});

test('perSocket chat ignores codex_usage_available on done frames', async () => {
  const { setOidcSession } = await import('../lib/auth.ts');
  let chat: Awaited<ReturnType<typeof mountMeter>> | undefined;
  try {
    setOidcSession({
      kind: 'oidc', provider: 'oidc.fixture', principal_id: 'core-admin', display_name: 'Core Admin',
      admin: true, expires_at: 2_000_000_000, csrf_token: 'synthetic',
      features: { chat: true, operator_pages: true, core_sessions: true },
    });
    chat = await mountMeter({ conversationPerSocket: true });
    assert.equal(chat.context()?.conversationPerSocket, true);
    await chat.sendMessage('start conversation');
    assert.ok(chat.socket.onMessage, 'sending on perSocket creates and wires a socket');
    await chat.receive({
      type: 'session_start', session_id: 'ephemeral-session', message_count: 0,
      codex_usage_available: true,
    });
    assert.equal(chat.context()?.codexUsageAvailable, false);
    assert.equal(chat.routeMode(), 'hidden', 'per-socket chats have no usage trigger');

    await chat.receive({ ...done(), codex_usage_available: true });
    assert.equal(chat.context()?.codexUsageAvailable, false, 'perSocket ignores done flag');
    assert.doesNotMatch(chat.routeMode(), /codex/);
  } finally {
    await chat?.unmount();
    setOidcSession(null);
  }
});

test('Codex usage displays only reported windows, without hiding real zero or unknown values', async () => {
  const chat = await mountMeter();
  try {
    const weekly = { used_percent: 2, resets_at: '2027-01-15T12:00:00Z' };
    chat.socket.usage = async () => ({ ...usageFrame(37), five_hour: null, weekly });
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true,
    });
    await chat.click('Usage');
    assert.match(chat.text(), /Weekly window2% usedResets /);
    assert.doesNotMatch(chat.text(), /5-hour window|Not reported/);

    chat.socket.usage = async () => ({
      ...usageFrame(0), weekly: { used_percent: null, resets_at: null },
    });
    await chat.click('Refresh');
    assert.match(chat.text(), /5-hour window0% used/);
    assert.match(chat.text(), /Weekly windowUnknown/);
  } finally {
    await chat.unmount();
  }
});

test('Codex usage waits for a running turn without reporting a route error or auto-fetching', async () => {
  const chat = await mountMeter();
  try {
    let checks = 0;
    chat.socket.usage = async () => { checks += 1; return usageFrame(12); };
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true,
    });
    await chat.receive({ type: 'chunk', content: 'working' });
    costRequests.length = 0;
    await chat.click('Usage');
    await settle();
    assert.match(chat.text(), /Cached input tokens500Cache hit \(reported input\)25%/);
    await chat.click('Refresh');
    await settle();
    assert.equal(costRequests.length, 2, 'local stats remain refreshable during a turn');
    assert.equal(chat.button('Refresh').disabled, false);
    assert.equal(checks, 0, 'the shared refresh reads only the ledger during a turn');
    assert.match(chat.text(), /Quota can be refreshed when this turn finishes\./);
    assert.doesNotMatch(chat.text(), /route could not be verified/);
    await chat.receive(done());
    assert.equal(chat.button('Refresh').disabled, false);
    assert.doesNotMatch(chat.text(), /Quota can be refreshed when this turn finishes/);
    assert.equal(checks, 0);
    await chat.click('Refresh');
    assert.equal(checks, 1);
    assert.match(chat.text(), /12% used/);
  } finally {
    await chat.unmount();
  }
});

test('Loading the model picker label does not clear usage for the same socket', async () => {
  let loaded!: (property: unknown) => void;
  modelPickerProperty = new Promise((resolve) => { loaded = resolve; });
  const chat = await mountMeter();
  try {
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true,
    });
    assert.doesNotMatch(chat.text(), /openai\.picker-label/);
    chat.socket.usage = async () => usageFrame(37);
    await chat.click('Usage');
    assert.match(chat.text(), /37% used/);
    await act(async () => { loaded({ path: '', value: 'openai.picker-label' }); });
    assert.match(chat.text(), /openai\.picker-label/);
    assert.match(chat.text(), /37% used/);
    assert.match(chat.text(), /Chat route: openai\.fixture-override/);
  } finally {
    modelPickerProperty = undefined;
    await chat.unmount();
  }
});

test('Codex usage clears on session change and an ambiguous model refresh; late replies stay hidden', async () => {
  const chat = await mountMeter();
  try {
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true,
    });
    chat.socket.usage = async (sessionId) => {
      assert.equal(sessionId, 'meter-session');
      return usageFrame(42);
    };
    await chat.click('Usage');
    assert.match(chat.text(), /Chat route: openai\.fixture-override/);
    assert.match(chat.text(), /42% used/);
    await chat.refreshModels();
    assert.doesNotMatch(chat.text(), /42% used/);

    let deliver!: (usage: unknown) => void;
    chat.socket.usage = (sessionId) => {
      assert.equal(sessionId, 'meter-session');
      return new Promise((resolve) => { deliver = resolve; });
    };
    await chat.click('Refresh');
    await chat.switchSession();
    await act(async () => { deliver(usageFrame(87)); });
    assert.doesNotMatch(chat.text(), /87% used/);
    await chat.receive({
      type: 'session_start', session_id: 'next-meter-session', message_count: 0,
      codex_usage_available: true,
    });

    chat.socket.usage = async (sessionId) => {
      assert.equal(sessionId, 'next-meter-session');
      return usageFrame(3);
    };
    await chat.click('Usage');
    assert.match(chat.text(), /3% used/);
  } finally {
    await chat.unmount();
  }
});

test('Codex usage clears on same-tab credential changes and hides on loss of operator access', async () => {
  const { setToken, setOidcSession } = await import('../lib/auth.ts');
  const chat = await mountMeter();
  try {
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true,
    });
    await act(async () => { setToken('synthetic-pairing-one'); });
    chat.socket.usage = async () => usageFrame(29);
    await chat.click('Usage');
    assert.match(chat.text(), /29% used/);
    await act(async () => { setToken('synthetic-pairing-two'); });
    assert.doesNotMatch(chat.text(), /29% used/);

    let deliver!: (usage: unknown) => void;
    chat.socket.usage = () => new Promise((resolve) => { deliver = resolve; });
    await chat.click('Refresh');
    await act(async () => {
      setOidcSession({
        kind: 'oidc', provider: 'oidc.fixture', principal_id: 'scoped', display_name: 'Scoped',
        admin: false, expires_at: 2_000_000_000, csrf_token: 'synthetic',
        features: { chat: true, operator_pages: false },
      });
      deliver(usageFrame(73));
    });
    assert.equal(chat.routeMode(), 'hidden', 'non-operators have no usage trigger');
    assert.doesNotMatch(chat.text(), /Codex|73% used/);
  } finally {
    await chat.unmount();
    setOidcSession(null);
  }
});

/** Lets a mocked fetch and its JSON body resolve and render. */
async function settle() {
  await act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });
}

test('metered route fetches this conversation once on open and shows the estimate', async () => {
  const chat = await mountMeter();
  try {
    let checks = 0;
    chat.socket.usage = async () => { checks++; return usageFrame(99); };
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: false,
    });
    costRequests.length = 0;
    assert.equal(chat.routeMode(), 'metered', 'operators get the trigger on metered routes');
    assert.equal(costRequests.length, 0, 'nothing is fetched while closed');
    await chat.click('Usage');
    await settle();
    assert.deepEqual(costRequests, ['/api/cost?conversation=meter-session']);
    assert.match(chat.text(), /Estimated spend/);
    assert.match(chat.text(), /Today, all activity\$1\.42 of \$10\.00gemini-helium: \$1\.42Resets/);
    assert.match(chat.text(), /This month, all activity\$12\.50 of \$100\.00gemini-helium: \$6\.50 · astra-1: \$6\.00Resets/);
    assert.equal(document.querySelectorAll('[role="progressbar"][aria-label$="all activity"]').length, 2);
    assert.match(chat.text(), /Input tokens2,000Output tokens300Cached input tokens500Cache hit \(reported input\)25%Cache reporting coverage100%Est\. spend\$0\.0042/);
    assert.match(chat.text(), /Estimated local spend — not provider billing balance\./);
    await chat.click('Refresh');
    await settle();
    assert.equal(costRequests.length, 2);
    assert.equal(checks, 0, 'a metered refresh never calls Codex');
  } finally {
    await chat.unmount();
  }
});

test('saved Codex usage is dropped when an idle chat moves to another Codex route', async () => {
  const chat = await mountMeter();
  try {
    const route = (ref: string) => (
      { primary_provider_ref: ref, primary_model: null, prompt_routed: false }
    );
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true, active_route: route('openai.a'),
    });
    let checks = 0;
    chat.socket.usage = async () => { checks++; return usageFrame(42); };
    await chat.click('Usage');
    const status: WsMessage = {
      type: 'codex_usage_status', codex_usage_available: true, active_route: route('openai.a'),
    };
    await chat.receive(status);
    assert.match(chat.text(), /42% used/, 'an unchanged route keeps the result');
    await chat.receive({ ...status, active_route: route('openai.b') });
    assert.match(chat.text(), /Primary route: openai\.b/);
    assert.equal(checks, 1, 'a route change only clears, never checks the new account');
    assert.doesNotMatch(chat.text(), /42% used/);
  } finally {
    await chat.unmount();
  }
});

test('the estimate warns when the ledger skipped damaged records', async () => {
  const chat = await mountMeter();
  const cost: Record<string, unknown> = costReply.cost;
  try {
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: false,
    });
    await chat.click('Usage');
    await settle();
    for (const [value, warns] of [
      [undefined, false], [0, false], ['3', false], [1.5, false], [3, true],
    ] as const) {
      cost.rejected_records = value;
      await chat.click('Refresh');
      await settle();
      assert.equal(/Damaged ledger records skipped: /.test(chat.text()), warns, String(value));
    }
    assert.match(chat.text(), /Damaged ledger records skipped: 3\. Totals may be low\./);
  } finally {
    delete cost.rejected_records;
    await chat.unmount();
  }
});

test('fallback route cost is for one provider and model on the last turn, not the whole conversation', async () => {
  const chat = await mountMeter();
  try {
    let checks = 0;
    chat.socket.usage = async () => { checks += 1; return usageFrame(12); };
    const start = (sessionId: string): WsMessage => ({
      type: 'session_start', session_id: sessionId, message_count: 0,
      codex_usage_available: true,
      active_route: { primary_provider_ref: 'openai.astra', primary_model: null, prompt_routed: false },
    });
    const fallback: WsMessage = {
      ...done(), provider: 'openai.astra',
      last_serving_provider_ref: 'gemini.helium', last_serving_model: 'gemini-helium',
    };
    await chat.receive(start('meter-session'));
    const entry = { input_tokens: 20, output_tokens: 10, cached_input_tokens: 2 };
    await chat.receive({ ...fallback, usage_by_provider: [
      { ...entry, provider_ref: 'openai.astra', model: 'gemini-helium', cost_usd: 0.01 },
      { ...entry, provider_ref: 'gemini.helium', model: 'other', cost_usd: 0.02 },
      { ...entry, provider_ref: 'gemini.helium', model: 'gemini-helium', cost_usd: 0.0031 },
    ] });
    costRequests.length = 0;
    await chat.click('Usage');
    assert.equal(checks, 1, 'check the confirmed Codex subscription, not the fallback');
    assert.match(chat.text(), /Primary route: openai\.astra/);
    assert.match(chat.text(), /served by gemini\.helium · gemini-helium/);
    await settle();
    assert.match(chat.text(), /Last turn, fallback route only: \$0\.0031/);
    assert.match(chat.text(), /This conversation · all routes.*Est\. spend\$0\.0042/);
    assert.match(chat.text(), /Today, all activity\$1\.42/);
    assert.doesNotMatch(chat.text(), /Estimated fallback spend/);
    assert.equal(costRequests.length, 1);
    const { setToken } = await import('../lib/auth.ts');
    await act(async () => { setToken('synthetic-other-operator'); });
    assert.doesNotMatch(chat.text(), /Last turn, fallback route only|Cache hit \(reported input\)25%|12% used/);
    assert.equal(chat.context()?.liveConversationUsage.turnCount, 0);
    await chat.receive(fallback);
    assert.doesNotMatch(chat.text(), /Last turn, fallback route only/);
    assert.equal(checks, 1);

    await chat.switchModel('anthropic.other');
    assert.equal(chat.context()?.activeRoute.lastServingProviderRef, null);
    assert.doesNotMatch(chat.text(), /served by gemini\.helium|Last turn, fallback route only/);

    await chat.receive(start('meter-session'));
    await chat.receive(fallback);
    assert.equal(chat.context()?.activeRoute.lastServingProviderRef, 'gemini.helium');
    await chat.switchSession();
    assert.equal(chat.context()?.activeRoute.lastServingProviderRef, null);
    assert.doesNotMatch(chat.text(), /served by gemini\.helium|Last turn, fallback route only/);
  } finally {
    await chat.unmount();
  }
});

test('a prompt-routed turn on the same provider shows the serving model neutrally', async () => {
  const chat = await mountMeter();
  try {
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: false,
      active_route: { primary_provider_ref: 'openai.astra', primary_model: null, prompt_routed: true },
    });
    await chat.receive({
      ...done(), provider: 'openai.astra',
      last_serving_provider_ref: 'openai.astra', last_serving_model: 'astra-mini',
    });
    await chat.click('Usage');
    await settle();
    const served = [...document.querySelectorAll('p')]
      .find((p) => p.textContent?.includes('served by openai.astra · astra-mini'));
    assert.ok(served, 'the concrete serving model is shown');
    assert.doesNotMatch(served.getAttribute('class') ?? '', /text-status-warning/);
    assert.doesNotMatch(chat.text(), /Estimated fallback spend/);
  } finally {
    await chat.unmount();
  }
});

test('an open usage popover does not fetch spend during a model switch or socket drop', async () => {
  const chat = await mountMeter();
  const start = (codex: boolean): WsMessage => ({
    type: 'session_start', session_id: 'meter-session', message_count: 0,
    codex_usage_available: codex,
    active_route: { primary_provider_ref: 'openai.astra', primary_model: null, prompt_routed: false },
  });
  // Holds the config write so the switch stays in flight.
  async function switchHeld(check: () => void) {
    let commit!: (property: unknown) => void;
    modelPickerProperty = new Promise((resolve) => { commit = resolve; });
    let pending: Promise<void> | undefined;
    await act(async () => { pending = chat.context()?.switchModel('openai.other'); });
    assert.equal(chat.context()?.modelLoading, true);
    await settle();
    check();
    await act(async () => { commit({ path: '', value: '<unset>' }); await pending; });
    modelPickerProperty = undefined;
    assert.equal(chat.context()?.modelLoading, false);
    await settle();
    // The replacement socket is open but has not reported its route yet.
    check();
  }
  function assertNoMetered() {
    assert.equal(chat.button('Refresh').disabled, true);
    assert.deepEqual(costRequests, []);
    assert.doesNotMatch(chat.text(), /Estimated spend/);
  }
  try {
    let checks = 0;
    const lookup = async () => { checks++; return usageFrame(19); };
    await chat.receive(start(true));
    chat.socket.usage = lookup;
    await chat.click('Usage');
    assert.equal(checks, 1);
    costRequests.length = 0;

    await switchHeld(assertNoMetered);
    chat.socket.usage = lookup;
    await chat.receive(start(true));
    await settle();
    assert.match(chat.text(), /Codex subscription usage/);
    assert.equal(chat.button('Refresh').disabled, false);
    assert.doesNotMatch(chat.text(), /19% used/);
    assert.equal(checks, 1);
    assert.equal(costRequests.length, 1);
    costRequests.length = 0;

    await act(async () => { chat.socket.onClose?.(new CloseEvent('close')); });
    await settle();
    assertNoMetered();
    await act(async () => { chat.socket.onOpen?.(); });
    await settle();
    assertNoMetered();
    await chat.receive(start(true));
    await settle();
    assert.match(chat.text(), /Codex subscription usage/);
    assert.equal(chat.button('Refresh').disabled, false);
    assert.equal(checks, 1, 'reconnecting never checks quota');
    assert.equal(costRequests.length, 1);

    // Local totals already cover all routes in this same conversation.
    await chat.receive(start(false));
    await settle();
    assert.equal(costRequests.length, 1);
    costRequests.length = 0;
    await switchHeld(() => assert.deepEqual(costRequests, []));
    await chat.receive(start(false));
    await settle();
    assert.equal(costRequests.length, 1);
  } finally {
    modelPickerProperty = undefined;
    await chat.unmount();
  }
});

test('routeReady recovers after failed switches, older daemons, and closed-during-switch reopens', async () => {
  const chat = await mountMeter();
  const legacyStart = (codex: boolean): WsMessage => ({
    type: 'session_start', session_id: 'meter-session', message_count: 0,
    codex_usage_available: codex,
  });
  try {
    // 1. Older daemon omitting active_route recovers cleanly after reconnect.
    await chat.receive(legacyStart(false));
    await chat.click('Usage');
    await settle();
    assert.match(chat.text(), /Estimated spend/);
    await act(async () => { chat.socket.onClose?.(new CloseEvent('close')); });
    await settle();
    assert.doesNotMatch(chat.text(), /Estimated spend/);
    await act(async () => { chat.socket.onOpen?.(); });
    await settle();
    assert.doesNotMatch(chat.text(), /Estimated spend/);
    await chat.receive(legacyStart(false));
    await settle();
    assert.match(chat.text(), /Estimated spend/);

    // 2. Failed switchModel without replacing the socket does not wedge on Loading.
    let failSwitch!: (reason?: unknown) => void;
    modelPickerProperty = new Promise((_resolve, reject) => { failSwitch = reject; });
    let pending: Promise<void> | undefined;
    await act(async () => { pending = chat.context()?.switchModel('openai.broken'); });
    assert.equal(chat.context()?.modelLoading, true);
    await act(async () => {
      failSwitch(new Error('switch failed'));
      await pending?.catch(() => {});
    });
    modelPickerProperty = undefined;
    await settle();
    assert.equal(chat.context()?.modelLoading, false);
    assert.match(chat.text(), /Estimated spend/);

    // 3. Reopening before session_start must not queue a later provider call.
    await chat.click('Usage'); // close
    costRequests.length = 0;
    await act(async () => { await chat.context()?.switchModel('openai.next'); });
    await act(async () => { chat.socket.onOpen?.(); });
    await settle();
    await chat.click('Usage'); // reopen while connected: true, switching: false, routeReady: false
    await settle();
    assert.deepEqual(costRequests, []);
    assert.doesNotMatch(chat.text(), /Estimated spend/);
    let checks = 0;
    chat.socket.usage = async () => { checks++; return usageFrame(51); };
    await chat.receive(legacyStart(true));
    await settle();
    assert.match(chat.text(), /Codex subscription usage/);
    assert.equal(chat.button('Refresh').disabled, false);
    assert.equal(checks, 0);
    assert.deepEqual(costRequests, ['/api/cost?conversation=meter-session']);
  } finally {
    modelPickerProperty = undefined;
    await chat.unmount();
  }
});

test('opening is one quota check even under a slow reply; a closed panel drops it', async () => {
  const chat = await mountMeter();
  try {
    let checks = 0;
    let deliver!: (usage: unknown) => void;
    chat.socket.usage = () => {
      checks++;
      return new Promise((resolve) => { deliver = resolve; });
    };
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true,
    });
    await chat.click('Usage');
    await settle();
    assert.match(chat.text(), /Checking…/);
    assert.equal(chat.button('Refresh').disabled, true);
    assert.match(chat.text(), /Cached input tokens500/);
    const reads = costRequests.length;
    await chat.click('Refresh');
    assert.equal(costRequests.length, reads);
    assert.equal(checks, 1);
    await chat.click('Usage');
    chat.socket.usage = async () => usageFrame(23);
    await chat.click('Usage');
    await act(async () => { deliver(usageFrame(88)); });
    assert.match(chat.text(), /23% used/);
    assert.doesNotMatch(chat.text(), /88% used/);
  } finally {
    await chat.unmount();
  }
});

test('a pending ledger read blocks duplicate refreshes; a failed read does not hide quota or prevent retry', async () => {
  const chat = await mountMeter();
  const original = globalThis.fetch;
  try {
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true,
    });
    let checks = 0;
    chat.socket.usage = async () => usageFrame(++checks);
    let reply!: (response: Response) => void;
    const pending = new Promise<Response>((resolve) => { reply = resolve; });
    globalThis.fetch = (input, init) => String(input).includes('/api/cost?')
      ? pending : original(input, init);
    await chat.click('Usage');
    assert.match(chat.text(), /1% used/);
    assert.equal(chat.button('Refresh').disabled, true);
    await chat.click('Refresh');
    assert.equal(checks, 1);
    await act(async () => { reply(new Response('{}', { status: 500 })); });
    await settle();
    assert.match(chat.text(), /Could not load recorded usage/);
    assert.match(chat.text(), /1% used/);
    assert.equal(chat.button('Refresh').disabled, false);
    globalThis.fetch = original;
    await chat.click('Refresh');
    await settle();
    assert.equal(checks, 2);
    assert.match(chat.text(), /2% used/);
    assert.match(chat.text(), /Cached input tokens500/);
    assert.doesNotMatch(chat.text(), /Could not load recorded usage/);
  } finally {
    globalThis.fetch = original;
    await chat.unmount();
  }
});

test('unavailable quota leaves local numbers intact, and switching onto Codex requires a click', async () => {
  const chat = await mountMeter();
  try {
    let checks = 0;
    chat.socket.usage = async () => { checks++; return { status: 'unavailable', reason: 'token_expired' }; };
    await chat.receive({ type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: false });
    await chat.click('Usage');
    await chat.receive({ type: 'codex_usage_status', codex_usage_available: true });
    assert.equal(checks, 0);
    await chat.click('Refresh');
    await settle();
    assert.equal(checks, 1);
    assert.match(chat.text(), /sign-in has expired/);
    assert.match(chat.text(), /Cached input tokens500Cache hit \(reported input\)25%/);
    assert.doesNotMatch(chat.text(), /0% used/);
  } finally {
    await chat.unmount();
  }
});

test('no recorded usage is not zero; a later completed turn can supply a page-only total', async () => {
  const chat = await mountMeter();
  const saved = costReply.conversation;
  try {
    costReply.conversation = { ...saved, request_count: 0 };
    await chat.receive({
      type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: true,
    });
    await chat.click('Usage');
    await settle();
    assert.match(chat.text(), /No usage recorded/);
    assert.doesNotMatch(chat.text(), /Cache hit|Est\. spend/);
    await chat.receive(done({ usage_by_provider: [
      { provider_ref: 'openai.fixture', model: 'one', cost_usd: 0,
        input_tokens: 20, output_tokens: 4, cached_input_tokens: 0 },
    ] }));
    assert.match(chat.text(), /Cached input tokensUnknownCache hit \(reported input\)Unknown/);
    await chat.receive(done({ usage_by_provider: [
      { provider_ref: 'openai.fixture', model: 'one', cost_usd: 0,
        input_tokens: 20, output_tokens: 4, cached_input_tokens: 8 },
    ] }));
    assert.match(chat.text(), /Only usage observed on this page/);
    assert.match(chat.text(), /Cached input tokens8Cache hit \(reported input\)UnknownCache reporting coverageUnknown/);
    assert.doesNotMatch(chat.text(), /Est\. spend/);
  } finally {
    costReply.conversation = saved;
    await chat.unmount();
  }
});

test('usage separates cache coverage and partial reasoning without adding to output', async () => {
  const chat = await mountMeter();
  const saved = costReply.conversation;
  try {
    costReply.conversation = { ...saved, cache_reported_input_tokens: 1_000,
      reasoning_tokens: 45, reasoning_request_count: 1 };
    await chat.receive({ type: 'session_start', session_id: 'meter-session', message_count: 0,
      codex_usage_available: false });
    await chat.click('Usage');
    await settle();
    assert.match(chat.text(), /Output tokens300Cached input tokens500/);
    assert.match(chat.text(), /Cache hit \(reported input\)50%Cache reporting coverage50%/);
    const note = document.querySelector('dl dt small');
    assert.equal(note?.textContent, 'Reported by 1 of 2 requests');
    assert.equal(note?.parentElement?.firstChild?.textContent, 'Reasoning tokens');
    assert.equal(note?.parentElement?.nextElementSibling?.textContent, '45');
    costReply.conversation = { ...saved, cached_input_tokens: 0, cache_reported_input_tokens: 0 };
    await chat.click('Refresh');
    await settle();
    assert.match(chat.text(), /Cached input tokensUnknownCache hit \(reported input\)UnknownCache reporting coverage0%/);
    assert.doesNotMatch(chat.text(), /Reasoning tokens/);
    for (const cached of [0, 500]) {
      costReply.conversation = { ...saved, cached_input_tokens: cached };
      delete costReply.conversation.cache_reported_input_tokens;
      await chat.click('Refresh');
      await settle();
      assert.match(chat.text(), /Cache hit \(reported input\)UnknownCache reporting coverageUnknown/);
      assert.ok(chat.text().includes(`Cached input tokens${cached || 'Unknown'}`));
    }
    costReply.conversation = { ...saved, cached_input_tokens: 0, cache_reported_input_tokens: 1_000 };
    await chat.click('Refresh');
    await settle();
    assert.match(chat.text(), /Cached input tokens0Cache hit \(reported input\)0%Cache reporting coverage50%/);
    costReply.conversation = { ...saved, cached_input_tokens: 0, reasoning_tokens: 0, reasoning_request_count: 2 };
    await chat.click('Refresh');
    await settle();
    assert.match(chat.text(), /Cached input tokens0Cache hit \(reported input\)0%Cache reporting coverage100%Reasoning tokens0/);
    assert.equal(document.querySelector('dl dt small'), null);
  } finally {
    costReply.conversation = saved;
    await chat.unmount();
  }
});

for (const name of ['Usage', 'models']) {
  test('the ' + name + ' panel follows the space left below its header on resize', async () => {
    const chat = await mountMeter();
    try {
      await chat.receive({ type: 'session_start', session_id: 'meter-session', message_count: 0,
        codex_usage_available: false });
      if (name === 'models') await chat.openModels();
      else await chat.click('Usage');
      await settle();
      const trigger = name === 'models' ? document.querySelector('button[data-model-picker]')! : chat.button('Usage');
      const panel = document.getElementById(trigger.getAttribute('aria-controls')!);
      assert.ok(panel);
      const viewport = window.visualViewport;
      const bottom = viewport ? viewport.offsetTop + viewport.height : window.innerHeight;
      panel.getBoundingClientRect = () => new DOMRect(0, bottom - 240, 280, 320);
      window.dispatchEvent(new Event('resize'));
      assert.equal(panel.style.getPropertyValue('--chat-panel-room'), '234px');
      panel.getBoundingClientRect = () => new DOMRect(0, bottom - 400, 280, 320);
      window.dispatchEvent(new Event('resize'));
      assert.equal(panel.style.getPropertyValue('--chat-panel-room'), '394px');
    } finally {
      await chat.unmount();
    }
  });
}

test('web model choices keep a reply and approval alive and require confirmation to change the default', async () => {
  const original = globalThis.fetch;
  let saved = 'custom.first';
  const patches: unknown[] = [];
  globalThis.fetch = async (input, init) => {
    const url = String(input);
    if (url.includes('/api/config/resolve-alias-source')) {
      return Response.json({ values: ['custom.first', 'custom.second', 'custom.third'] });
    }
    if (url.includes('/api/config/prop')) {
      assert.equal(init?.method ?? 'GET', 'GET');
      return Response.json({ path: 'agents.ops.model_provider', value: saved });
    }
    if (url.endsWith('/api/config') && init?.method === 'PATCH') {
      const ops = JSON.parse(String(init.body));
      patches.push(ops);
      if (ops[0].value !== saved) return Response.json({ error: 'conflict' }, { status: 409 });
      saved = ops[1].value;
      return Response.json({ saved: true, results: [] });
    }
    return original(input, init);
  };
  const chat = await mountMeter();
  try {
    const socket = chat.socket;
    const start: WsMessage = {
      type: 'session_start', agent_default_provider: saved, session_id: 'meter-session',
      active_route: { primary_provider_ref: saved, primary_model: 'first-model', prompt_routed: false },
    };
    await chat.receive(start);
    await chat.sendMessage('first');
    assert.deepEqual(socket.selections, [{ scope: 'agent' }]);
    await chat.receive({ type: 'chunk', content: 'In flight' });
    await chat.receive({ type: 'approval_request', request_id: 'approve-1', tool: 'file_write', arguments_summary: 'example' });
    await chat.openModels();
    await chat.click('custom.second');
    await chat.click('Use for this conversation');
    assert.equal(chat.context()?.conversationModel, 'custom.second');
    assert.match(chat.text(), /Next · custom.second/);
    assert.equal(patches.length, 0);

    await chat.openModels();
    await chat.click('custom.third');
    await chat.click('Set as agent default');
    assert.match(chat.text(), /Change the default for ops/);
    assert.match(chat.text(), /custom.first → custom.third/);
    assert.equal(patches.length, 0);
    await chat.click('Save');
    assert.deepEqual(patches, [[
      { op: 'test', path: 'agents.ops.model_provider', value: 'custom.first' },
      { op: 'replace', path: 'agents.ops.model_provider', value: 'custom.third' },
    ]]);
    assert.equal(chat.context()?.agentDefault, 'custom.third');
    assert.equal(chat.context()?.currentModel, 'custom.second');
    assert.equal(chat.context()?.streamingContent, 'In flight');
    assert.equal(chat.context()?.pendingApproval?.requestId, 'approve-1');
    assert.equal(chat.socket, socket);
    await chat.receive(done({ last_serving_provider_ref: 'custom.first', last_serving_model: 'first-model' }));
    await chat.sendMessage('second');
    assert.deepEqual(socket.selections[socket.selections.length - 1], { scope: 'conversation', provider: 'custom.second' });
    const route = { primary_provider_ref: 'custom.second', primary_model: 'second-model', prompt_routed: false };
    await chat.receive({ type: 'model_selected', active_route: route, agent_default_provider: saved });
    assert.equal(chat.context()?.activeRoute.primaryModel, 'second-model');
    await chat.receive(done({ active_route: route, last_serving_provider_ref: saved, last_serving_model: 'fallback-model' }));
    await chat.openModels();
    assert.match(chat.text(), /Last reply · fallback-model/);
    await chat.click('Restore agent default');
    await chat.sendMessage('third');
    assert.equal(chat.context()?.currentModel, 'custom.third');
    assert.deepEqual(socket.selections[socket.selections.length - 1], { scope: 'agent' });
    assert.equal(patches.length, 1);
    assert.equal(chat.sockets.length, 1);
  } finally {
    globalThis.fetch = original;
    await chat.unmount();
  }
});

test('a lost save response reads the current default without losing the conversation pin', async () => {
  const original = globalThis.fetch;
  let saved = 'custom.first';
  let hold = false;
  let finishRead: (() => void) | undefined;
  globalThis.fetch = async (input, init) => {
    const url = String(input);
    if (url.includes('/api/config/resolve-alias-source')) {
      return Response.json({ values: ['custom.first', 'custom.next'] });
    }
    if (url.includes('/api/config/prop')) {
      const value = saved;
      if (hold) await new Promise<void>((resolve) => { finishRead = resolve; });
      return Response.json({ path: 'agents.ops.model_provider', value });
    }
    if (url.endsWith('/api/config') && init?.method === 'PATCH') {
      saved = 'custom.next';
      hold = false;
      throw new Error('response lost');
    }
    return original(input, init);
  };
  const chat = await mountMeter();
  try {
    await chat.receive({ type: 'session_start', session_id: 'meter-session', agent_default_provider: saved });
    await act(async () => { assert.ok(chat.context()?.chooseConversationModel('custom.first')); });
    hold = true;
    await chat.refreshModels();
    assert.ok(finishRead, 'old property read still in flight');
    await act(async () => { await assert.rejects(chat.context()!.switchModel('custom.next', 'custom.first')); });
    assert.equal(chat.context()?.agentDefault, 'custom.next');
    await act(async () => { finishRead?.(); });
    assert.equal(chat.context()?.agentDefault, 'custom.next');
    assert.equal(chat.context()?.conversationModel, 'custom.first');
    assert.equal(chat.sockets.length, 1);
  } finally {
    finishRead?.();
    globalThis.fetch = original;
    await chat.unmount();
  }
});
