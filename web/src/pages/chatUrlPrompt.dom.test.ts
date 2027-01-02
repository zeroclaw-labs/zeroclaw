import assert from 'node:assert/strict';
import test from 'node:test';
import React, { act, createElement } from 'react';
import { Window } from 'happy-dom';
import type { AgentSessionRuntime, SessionSocket } from '../contexts/AgentContext.tsx';
import type { OidcSession } from '../lib/auth.ts';
import type { WsMessage } from '../types/api.ts';

const prefix = '/gateway';
const dom = new Window({ url: `https://zc.example${prefix}/agent/ops` });
for (const key of [
  'window', 'document', 'navigator', 'localStorage', 'sessionStorage', 'HTMLElement', 'HTMLInputElement',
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
// No layout here: report elements as rendered so the voice controls count as
// on screen, as they are in a browser.
Object.defineProperty(dom.Element.prototype, 'getClientRects', {
  configurable: true, value: () => [{}],
});

let capture: FakeRecognition | undefined;
class FakeRecognition {
  static available = async () => 'available';
  lang = ''; continuous = false; interimResults = false; processLocally = false;
  onresult: ((event: unknown) => void) | null = null;
  onerror: ((event: { error: string }) => void) | null = null;
  onend: (() => void) | null = null;
  onspeechstart: (() => void) | null = null;
  onspeechend: (() => void) | null = null;
  constructor() { capture = this; }
  start() {}
  stop() { this.onend?.(); }
  abort() {}
}
Object.assign(dom, {
  __ZEROCLAW_BASE__: prefix,
  isSecureContext: true,
  SpeechRecognition: FakeRecognition,
  speechSynthesis: Object.assign(new EventTarget(), { getVoices: () => [], cancel() {}, speak() {} }),
});

interface RouteGateway {
  stored: boolean;
  scoped: boolean;
  loadMessages?: (id: string) => Promise<void> | undefined;
  writes: Array<{ path: string; method: string }>;
  sockets: RoutedChatSocket[];
}

let gateway: RouteGateway | undefined;
const previousOps = 'previous-ops';
const scopedSession: OidcSession = {
  kind: 'oidc', provider: 'oidc.test', principal_id: 'fixture-principal', display_name: 'Fixture',
  admin: false, expires_at: 4_102_444_800, csrf_token: 'fixture-csrf',
  features: { chat: true, operator_pages: false, core_sessions: true },
};

globalThis.fetch = async (input, init) => {
  const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
  const path = new URL(url, dom.location.href).pathname;
  const method = init?.method ?? 'GET';
  const fixture = gateway;
  if (method !== 'GET') fixture?.writes.push({ path, method });
  const sessionRequest = /\/api\/sessions\/([^/]+)\/(state|messages)$/.exec(path);
  let body: unknown;
  if (url.includes('voice_silence_timeout_secs')) body = { path: 'gateway.voice_silence_timeout_secs', value: '15' };
  else if (url.includes('/api/devices/me/voice')) body = {
    device_id: 'test-device',
    preferences: { dictation: true, reading: false, automatic: false, language: 'en-US', recognition: 'local', voice: '', rate: 1 },
  };
  else if (url.includes('/api/config/catalog')) body = { providers: [] };
  else if (url.includes('/api/status')) body = { model: 'fixture-model' };
  else if (url.includes('/api/config/prop')) body = { path: '', value: '<unset>' };
  else if (url.includes('/api/config/list')) body = { entries: [] };
  else if (fixture && sessionRequest) {
    const id = sessionRequest[1]!;
    if (sessionRequest[2] === 'state') body = { session_id: id, state: 'idle' };
    else {
      await fixture.loadMessages?.(id);
      body = { session_id: id, session_persistence: fixture.stored, messages: id === previousOps ? [
        { role: 'user', content: 'Earlier question', created_at: null },
        { role: 'assistant', content: 'Earlier answer', created_at: null },
      ] : [] };
    }
  } else if (url.endsWith('/api/sessions')) body = { sessions: fixture?.stored ? [{
    session_id: previousOps, session_key: `gw_${previousOps}`, name: 'Earlier conversation',
    message_count: 2, agent_alias: 'ops', channel_id: null,
  }] : [] };
  else if (url.endsWith('/api/agents/available')) body = { agents: [{ alias: 'ops', enabled: true }] };
  else if (url.endsWith('/api/auth/methods')) body = { oidc: [], pairing_required: false };
  else if (url.endsWith('/health')) body = { require_pairing: false };
  else return new Response('{"error":"not found"}', { status: 404 });
  return new Response(JSON.stringify(body), { headers: { 'content-type': 'application/json' } });
};


const { createRoot } = await import('react-dom/client');
const { BrowserRouter, MemoryRouter, useNavigate, useLocation } = await import('react-router-dom');
const { AgentProvider, useAgent } = await import('../contexts/AgentContext.tsx');
const { AgentChatInner } = await import('./AgentChat.tsx');
const { Router } = await import('../router/router.tsx');
const { STORAGE_KEY } = await import('./chatWorkspace.state.ts');
const { DraftContext } = await import('../hooks/useDraft.ts');
const { AuthProvider } = await import('../hooks/useAuth.ts');
const { setOidcSession } = await import('../lib/auth.ts');
const { ConfigDraftProvider } = await import('../lib/draftStore.tsx');
const { t } = await import('../lib/i18n.ts');

class ChatSocket implements SessionSocket {
  onMessage: ((msg: WsMessage) => void) | null = null;
  onOpen: (() => void) | null = null;
  onClose: ((ev: CloseEvent) => void) | null = null;
  onError: ((ev: Event) => void) | null = null;
  connected = false;
  sent: string[] = [];
  connect(): void { this.connected = true; this.onOpen?.(); }
  disconnect(): void { this.connected = false; }
  sendMessage(content: string): void { this.sent.push(content); }
  sendApprovalResponse(): void {}
}

/** Exercise the real browser socket client while recording every session it opens. */
class RoutedChatSocket {
  static readonly OPEN = 1;
  readonly sent: Array<{ type: string; content: string }> = [];
  readyState = 0;
  onopen?: () => void;
  onmessage?: (event: { data: string }) => void;
  readonly alias: string | null;
  readonly session: string | null;

  constructor(url: string) {
    const { searchParams } = new URL(url);
    this.alias = searchParams.get('agent');
    this.session = searchParams.get('session_id');
    gateway?.sockets.push(this);
    queueMicrotask(() => {
      if (this.readyState !== 0) return;
      this.readyState = RoutedChatSocket.OPEN;
      this.onopen?.();
    });
  }

  send(data: string) { this.sent.push(JSON.parse(data)); }
  close() { this.readyState = 3; }
  emit(data: WsMessage) { this.onmessage?.({ data: JSON.stringify(data) }); }
}

Object.assign(globalThis, { WebSocket: RoutedChatSocket });

/** Let pending promises and the renders they cause finish. */
async function settle() {
  for (let i = 0; i < 20; i++) await act(async () => { await Promise.resolve(); });
}

/** Dictate `words`, then stay silent past the configured timeout. */
async function dictateThenPause(context: test.TestContext, pane: ParentNode, words: string) {
  const mic = pane.querySelector<HTMLButtonElement>(`button[aria-label="${t('voice.microphone')}"]`);
  assert.ok(mic, 'dictation is offered');
  capture = undefined;
  context.mock.timers.enable({ apis: ['setTimeout'] });
  try {
    await act(async () => { mic.click(); });
    await settle();
    const recognition = capture as FakeRecognition | undefined;
    assert.ok(recognition, 'the microphone starts the recognizer');
    await act(async () => {
      recognition.onresult?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: words } }] });
      recognition.onspeechend?.();
    });
    await act(async () => { context.mock.timers.tick(15_000); });
    await settle();
  } finally {
    context.mock.timers.reset();
  }
}

async function mountFiles(context: test.TestContext, files: Record<string, object>) {
  const original = globalThis.fetch;
  const root = `${prefix}/api/agents/ops/workspace`;
  const reads: string[] = [];
  context.mock.method(globalThis, 'fetch', async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = new URL(input instanceof Request ? input.url : String(input), dom.location.href);
    if (url.pathname === `${root}/list`) {
      return Response.json({ path: '', entries: Object.keys(files).map(name => ({ kind: 'file', name })) });
    }
    if (url.pathname === `${root}/read`) {
      const path = url.searchParams.get('path')!;
      reads.push(path);
      return Response.json({ path, ...await files[path] });
    }
    if (url.pathname === `${root}/path` && init?.method === 'DELETE') {
      const { path } = JSON.parse(String(init.body));
      delete files[path];
      return Response.json({ removed: path });
    }
    if (url.pathname === `${root}/move` && init?.method === 'POST') {
      const { from, to } = JSON.parse(String(init.body));
      files[to] = files[from]!;
      delete files[from];
      return Response.json({ from, to });
    }
    return original(input, init);
  });
  const page = await mountChatRoute('/agent/ops/workspace');
  const select = async (name: string) => {
    const entry = Array.from(document.querySelectorAll<HTMLButtonElement>('main li button'))
      .find(button => button.textContent?.trim() === name);
    assert.ok(entry);
    await act(async () => { entry.click(); });
    await settle();
  };
  const mutate = async (name: string, renameTo?: string) => {
    const row = Array.from(document.querySelectorAll('main li')).find(li => li.querySelector('span')?.textContent === name);
    const label = renameTo ? t('workspace.rename_move_title') : t('common.delete');
    const action = row?.querySelector<HTMLButtonElement>(`button[title="${label}"]`);
    assert.ok(action);
    await act(async () => { action.click(); });
    if (renameTo) {
      const input = document.querySelector<HTMLInputElement>('[role="dialog"] input');
      assert.ok(input);
      await act(async () => {
        Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!.set!.call(input, renameTo);
        input.dispatchEvent(new Event('input', { bubbles: true }));
      });
    }
    const buttons = document.querySelectorAll<HTMLButtonElement>('[role="dialog"] button');
    const confirm = buttons[buttons.length - 1];
    assert.ok(confirm);
    await act(async () => { confirm.click(); });
    await settle();
  };
  return { page, reads, select, mutate };
}

test('Files ignores late reads, refuses invalid payloads and clears a deleted selection', async context => {
  const text = { is_text: true, encoding: 'utf8', content: 'note', size: 4 };
  let finish!: (value: object) => void;
  const files = {
    'late.txt': new Promise<object>(resolve => { finish = resolve; }),
    'valid.txt': text,
    'invalid.txt': { ...text, content: { data: 'not a string' } },
    'mismatch.txt': { ...text, path: 'unrelated.txt' },
  };
  const { page, select, mutate } = await mountFiles(context, files);
  try {
    await select('late.txt');
    await select('valid.txt');
    await act(async () => { finish({ ...text, content: 'late' }); });
    await settle();
    assert.equal(document.querySelector('main pre')?.textContent, 'note');
    for (const name of ['invalid.txt', 'mismatch.txt']) {
      await select(name);
      assert.equal(document.querySelector('main [role="alert"]')?.textContent, t('workspace.invalid_file'));
      assert.equal(document.querySelector('main pre, main a[download]'), null);
    }
    await select('valid.txt');
    await mutate('valid.txt', 'renamed.txt');
    assert.equal(document.querySelector('main pre')?.textContent, 'note');
    assert.ok(document.querySelector('main')?.textContent?.includes('renamed.txt'));
    await mutate('renamed.txt');
    assert.equal(document.querySelector('main pre, main a[download], main [role="alert"]'), null);
  } finally { await page.unmount(); }
});

async function pressEnter(field: HTMLTextAreaElement) {
  await act(async () => {
    field.dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }));
  });
  await settle();
}

// Each mount gets conversations of its own, so a hold one test leaves behind
// cannot reach the next.
let mounts = 0;

async function mountChat(prompt: string | null, hydration?: Promise<void>) {
  const conversation = `link-session-${++mounts}`;
  localStorage.clear();
  localStorage.setItem('zeroclaw_active_session.ops', conversation);
  const socket = new ChatSocket();
  const runtime: AgentSessionRuntime = {
    createSocket: () => socket,
    getMessages: async (sessionId) => {
      await hydration;
      return { session_id: sessionId, session_persistence: true, messages: [] };
    },
    getState: async (sessionId) => ({ session_id: sessionId, state: 'idle' }),
    delete: async () => ({ deleted: true }),
    rename: async (sessionId, name) => ({ session_id: sessionId, name }),
    mintId: () => `${conversation}-new`,
  };
  let urlRequest = prompt === null ? undefined : { fresh: false, prompt, finish: () => { urlRequest = undefined; } };
  // Drafts outlive the chat pane, as the app's draft store does.
  const drafts = new Map<string, string>();
  let agent: ReturnType<typeof useAgent> | undefined;
  function Probe() { agent = useAgent(); return null; }
  const container = document.createElement('div');
  document.body.appendChild(container);
  const root = createRoot(container);
  const render = (showChat: boolean) => root.render(createElement(React.StrictMode, null,
    createElement(MemoryRouter, null,
      createElement(DraftContext.Provider, { value: {
        getDraft: (key: string) => drafts.get(key) ?? '',
        setDraft: (key: string, value: string) => { drafts.set(key, value); },
        clearDraft: (key: string) => { drafts.delete(key); },
      } }, showChat ? createElement(AgentProvider, {
        agentAlias: 'ops', sessionRuntime: runtime,
        children: createElement(React.Fragment, null,
          createElement(Probe),
          createElement(AgentChatInner, { agentAlias: 'ops', urlRequest })),
      }) : null))));
  await act(async () => { render(true); });
  await settle();
  const box = () => {
    const field = container.querySelector('textarea');
    assert.ok(field, 'the chat renders its message box');
    return field as unknown as HTMLTextAreaElement;
  };
  return {
    conversation,
    socket,
    box,
    /** Write this conversation's stored draft directly, as a late write would. */
    writeStoredDraft(text: string) {
      const key = [...drafts.keys()].find((k) => k.endsWith(`.${conversation}`)) ?? `agent-chat.ops.${conversation}`;
      drafts.set(key, text);
    },
    text: () => container.textContent ?? '',
    dictateThenPause(context: test.TestContext, words: string) {
      return dictateThenPause(context, container as unknown as HTMLElement, words);
    },
    /** Replace the box's text as typing does, through React's change handler. */
    async type(value: string) {
      const field = box();
      const setValue = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(field), 'value')!.set!;
      await act(async () => {
        setValue.call(field, value);
        field.dispatchEvent(new Event('input', { bubbles: true }) as unknown as Event);
      });
      await settle();
    },
    /** The agent finishes the turn, so the box can be typed in again. */
    async finishTurn() {
      await act(async () => { socket.onMessage?.({ type: 'done', full_response: 'fixture answer' } as WsMessage); });
      await settle();
    },
    pressEnter: () => pressEnter(box()),
    async goTo(sessionId: string) {
      await act(async () => { assert.equal(agent?.goToSession(sessionId), true); });
      await settle();
    },
    /** Leave the chat and come back to it, as moving to another dashboard page does. */
    async leaveAndReturn() {
      await act(async () => { render(false); });
      await act(async () => { render(true); });
      await settle();
    },
    async unmount() { await act(async () => { root.unmount(); }); container.remove(); },
  };
}

test('dictation after a silence sends the box when no link put text in it', async (context) => {
  // The control case: without a prompt from the URL the same steps send, so
  // the next tests' silence is the hold and not a harness that cannot send.
  const chat = await mountChat(null);
  try {
    await chat.dictateThenPause(context, 'said aloud');
    assert.deepEqual(chat.socket.sent, ['said aloud']);
  } finally { await chat.unmount(); }
});

test('a prompt from the URL fills the box once and waits for Enter, even through dictation', async (context) => {
  const chat = await mountChat('from the link');
  try {
    assert.equal(chat.box().value, 'from the link');
    assert.deepEqual(chat.socket.sent, [], 'opening the link sends nothing');

    await chat.dictateThenPause(context, 'and my words');
    assert.equal(chat.box().value, 'from the link and my words');
    assert.deepEqual(chat.socket.sent, [], "dictation's silence timeout does not send the link's prompt");

    await chat.pressEnter();
    assert.deepEqual(chat.socket.sent, ['from the link and my words']);
    assert.equal(chat.box().value, '');

    // Once sent, the hold is released: the same words typed again are the
    // operator's own, and dictation sends them as usual.
    await chat.finishTurn();
    await chat.type('from the link');
    await chat.dictateThenPause(context, 'again');
    assert.deepEqual(chat.socket.sent, ['from the link and my words', 'from the link again']);
  } finally { await chat.unmount(); }
});

test("the hold stays with the link's prompt when the chat is left and opened again", async (context) => {
  const chat = await mountChat('from the link');
  try {
    await chat.leaveAndReturn();
    assert.equal(chat.box().value, 'from the link', 'the draft comes back');
    await chat.dictateThenPause(context, 'and my words');
    assert.equal(chat.box().value, 'from the link and my words', 'dictation ran');
    assert.deepEqual(chat.socket.sent, []);
  } finally { await chat.unmount(); }
});

test("once the operator empties the link's box, dictation sends as usual", async (context) => {
  const chat = await mountChat('from the link');
  try {
    await chat.type('');
    await chat.dictateThenPause(context, 'fresh words');
    assert.deepEqual(chat.socket.sent, ['fresh words']);
  } finally { await chat.unmount(); }
});

test("emptying another conversation's box leaves the link's prompt held", async (context) => {
  const chat = await mountChat('from the link');
  try {
    await chat.goTo(`${chat.conversation}-other`);
    assert.equal(chat.box().value, '');
    await chat.type('something');
    await chat.type('');
    await chat.goTo(chat.conversation);
    assert.equal(chat.box().value, 'from the link');
    await chat.dictateThenPause(context, 'and my words');
    assert.equal(chat.box().value, 'from the link and my words', 'dictation ran');
    assert.deepEqual(chat.socket.sent, []);
  } finally { await chat.unmount(); }
});

test("rewriting the link's text makes it the operator's, and dictation sends as usual", async (context) => {
  const chat = await mountChat('from the link');
  try {
    await chat.type('my own question');
    await chat.dictateThenPause(context, 'said aloud');
    assert.deepEqual(chat.socket.sent, ['my own question said aloud']);
  } finally { await chat.unmount(); }
});

test("the link's text is held again when it comes back into the box", async (context) => {
  const chat = await mountChat('from the link');
  try {
    // Deleted, then restored as an undo would.
    await chat.type('');
    await chat.type('from the link');
    await chat.dictateThenPause(context, 'and my words');
    assert.equal(chat.box().value, 'from the link and my words', 'dictation ran');
    assert.deepEqual(chat.socket.sent, []);

    // Deleted, then written back to the stored draft by something late, such
    // as an image upload that finishes after the operator left the chat.
    await chat.type('');
    await chat.leaveAndReturn();
    chat.writeStoredDraft('from the link [IMAGE:photo.png]');
    await chat.leaveAndReturn();
    assert.equal(chat.box().value, 'from the link [IMAGE:photo.png]');
    await chat.dictateThenPause(context, 'more');
    assert.equal(chat.box().value, 'from the link [IMAGE:photo.png] more', 'dictation ran');
    assert.deepEqual(chat.socket.sent, []);
  } finally { await chat.unmount(); }
});

test("a send by dictation after the box was cleared does not release the link's text", async (context) => {
  const chat = await mountChat('from the link');
  try {
    await chat.type('');
    await chat.dictateThenPause(context, 'fresh words');
    assert.deepEqual(chat.socket.sent, ['fresh words'], 'dictation sends a box without the link text');
    await chat.finishTurn();

    // The link's text comes back later, as a late upload would write it.
    await chat.leaveAndReturn();
    chat.writeStoredDraft('from the link [IMAGE:photo.png]');
    await chat.leaveAndReturn();
    await chat.dictateThenPause(context, 'more');
    assert.equal(chat.box().value, 'from the link [IMAGE:photo.png] more', 'dictation ran');
    assert.deepEqual(chat.socket.sent, ['fresh words']);
  } finally { await chat.unmount(); }
});

test("text added to a several-line prompt keeps it held", async (context) => {
  const chat = await mountChat('line one\nline two');
  try {
    await chat.type('line one\nline two!');
    await chat.dictateThenPause(context, 'and more');
    assert.equal(chat.box().value, 'line one\nline two! and more', 'dictation ran');
    assert.deepEqual(chat.socket.sent, []);
  } finally { await chat.unmount(); }
});

test("deleting only the space around a link's prompt keeps it held", async (context) => {
  const chat = await mountChat(' meeting notes');
  try {
    await chat.type('meeting notes');
    await chat.dictateThenPause(context, 'for Monday');
    assert.equal(chat.box().value, 'meeting notes for Monday', 'dictation ran');
    assert.deepEqual(chat.socket.sent, []);
  } finally { await chat.unmount(); }
});

test('the caret waits for the conversation, and does not take focus the operator moved', async () => {
  let loaded!: () => void;
  const chat = await mountChat('from the link', new Promise<void>((resolve) => { loaded = resolve; }));
  const elsewhere = document.createElement('input');
  document.body.appendChild(elsewhere);
  // Count attempts to focus the box instead of letting one run: in this test
  // DOM, a focus move from that field into the mounted box never returns.
  let boxFocusCalls = 0;
  chat.box().focus = () => { boxFocusCalls++; };
  try {
    assert.equal(chat.box().value, 'from the link');
    assert.equal(chat.box().disabled, true, 'the box is disabled until the conversation loads');
    elsewhere.focus();
    loaded();
    await settle();
    assert.equal(chat.box().disabled, false);
    assert.equal(boxFocusCalls, 0, 'the box does not take focus the operator moved elsewhere');
    assert.equal(document.activeElement, elsewhere);
  } finally { elsewhere.remove(); await chat.unmount(); }
});

test('a prompt that is a command shows the command hint, as typed text does', async () => {
  const chat = await mountChat('/hel');
  try {
    assert.equal(chat.box().value, '/hel');
    assert.ok(chat.text().includes(t('agent.cmd_hint_title')), 'the command popover is open');
    assert.deepEqual(chat.socket.sent, []);
  } finally { await chat.unmount(); }
});

test('with nothing else focused, the caret goes to the end of the prompt', async () => {
  (document.activeElement as HTMLElement | null)?.blur?.();
  const chat = await mountChat('from the link');
  try {
    assert.equal(document.activeElement, chat.box());
    assert.equal(chat.box().selectionStart, 'from the link'.length);
  } finally { await chat.unmount(); }
});

async function mountChatRoute(path: string, options: Partial<Pick<RouteGateway, 'stored' | 'scoped' | 'loadMessages'>> = {}) {
  const fixture: RouteGateway = { stored: true, scoped: false, writes: [], sockets: [], ...options };
  gateway = fixture;
  localStorage.clear();
  localStorage.setItem(STORAGE_KEY, JSON.stringify({
    version: 2,
    tabs: [{ key: 'ops-pane', alias: 'ops', sessionId: previousOps }],
    activeKey: 'ops-pane',
    layout: 'tabs',
    splitKeys: ['ops-pane', null],
  }));
  localStorage.setItem('zeroclaw_active_session.ops', previousOps);
  setOidcSession(fixture.scoped ? scopedSession : null);
  dom.history.replaceState(null, '', `${prefix}${path}`);
  const drafts = new Map([[`agent-chat.ops.${previousOps}`, 'Earlier draft']]);
  const draftStore = {
    getDraft: (key: string) => drafts.get(key) ?? '',
    setDraft: (key: string, value: string) => { drafts.set(key, value); },
    clearDraft: (key: string) => { drafts.delete(key); },
  };
  const container = document.createElement('div');
  document.body.appendChild(container);
  const host = container as unknown as HTMLElement;
  const root = createRoot(container);
  let navigate: ReturnType<typeof useNavigate> | undefined;
  let location: ReturnType<typeof useLocation> | undefined;
  function LocationProbe() {
    navigate = useNavigate();
    location = useLocation();
    return null;
  }
  const render = (open: boolean) => root.render(open ? createElement(React.StrictMode, null,
    createElement(BrowserRouter, { basename: prefix },
      createElement(LocationProbe),
      createElement(AuthProvider, { children: createElement(ConfigDraftProvider, {
        children: createElement(DraftContext.Provider, { value: draftStore }, createElement(Router)),
      }) }),
    )) : null);
  const activePane = () => {
    const pane = host.querySelector<HTMLElement>('[role="tabpanel"][aria-hidden="false"]');
    assert.ok(pane, 'the chat route opens a pane');
    return pane;
  };
  const box = () => {
    const field = activePane().querySelector('textarea');
    assert.ok(field);
    return field;
  };
  await act(async () => { render(true); });
  await settle();
  return {
    sockets: fixture.sockets,
    writes: fixture.writes,
    deferMessages(load: RouteGateway['loadMessages']) { fixture.loadMessages = load; },
    drafts,
    activePane,
    box,
    tabs: () => Array.from(host.querySelectorAll<HTMLButtonElement>('[role="tab"]')),
    socket(alias = 'ops') {
      const socket = fixture.sockets.find((entry) => entry.alias === alias && entry.readyState === RoutedChatSocket.OPEN);
      assert.ok(socket, `${alias} has an open socket`);
      return socket;
    },
    assertAddress(path: string) {
      assert.equal(dom.location.pathname + dom.location.search + dom.location.hash, `${prefix}${path}`);
      assert.equal(location?.pathname + (location?.search ?? '') + (location?.hash ?? ''), path);
    },
    async go(to: string) {
      assert.ok(navigate);
      await act(async () => { void navigate!(to); });
      await settle();
    },
    async reload() {
      await act(async () => { render(false); });
      drafts.clear();
      await act(async () => { render(true); });
      await settle();
    },
    async unmount() {
      await act(async () => { root.unmount(); });
      container.remove();
      setOidcSession(null);
      gateway = undefined;
    },
  };
}

test('a fresh link reuses the mounted pane and puts q in the fresh draft once it switches', async () => {
  const chat = await mountChatRoute('/agent/ops');
  try {
    const pane = chat.activePane();
    const previousSocket = chat.socket();
    assert.match(pane.textContent ?? '', /Earlier answer/);
    await act(async () => { previousSocket.emit({ type: 'chunk', content: 'Still running' }); });
    assert.equal(chat.box().disabled, true);

    let finishHydration!: () => void;
    const hydration = new Promise<void>((resolve) => { finishHydration = resolve; });
    chat.deferMessages((id) => id === previousOps ? undefined : hydration);
    const historyLength = dom.history.length;
    await chat.go('/agent/ops/new?keep=one&q=hello&keep=two#notes');
    chat.assertAddress('/agent/ops?keep=one&keep=two#notes');
    assert.equal(dom.history.length, historyLength + 1, 'cleanup replaces the link entry');
    assert.equal(chat.activePane(), pane);
    assert.deepEqual(chat.tabs().map((tab) => tab.id), ['chat-tab-ops-pane']);
    const fresh = chat.socket();
    assert.notEqual(fresh.session, previousOps);
    assert.equal(chat.drafts.get(`agent-chat.ops.${previousOps}`), 'Earlier draft');
    assert.equal(chat.drafts.get(`agent-chat.ops.${fresh.session}`), 'hello');
    assert.equal(chat.box().value, 'hello');
    assert.equal(chat.box().disabled, true);
    assert.deepEqual(chat.writes, [], 'the old turn is not aborted and no history is mutated');
    assert.deepEqual(chat.sockets.flatMap((socket) => socket.sent), []);

    finishHydration();
    await settle();
    assert.equal(chat.box().disabled, false);
    assert.equal(document.activeElement, chat.box());
    assert.equal(chat.box().selectionStart, 'hello'.length);
    assert.doesNotMatch(pane.textContent ?? '', /Earlier answer/);
    const picker = pane.querySelector<HTMLButtonElement>(`button[title="${t('agent.sessions')}"]`);
    assert.ok(picker);
    await act(async () => { picker.click(); });
    await settle();
    assert.match(pane.querySelector('[role="group"]')?.textContent ?? '', /Earlier conversation/);

    await chat.reload();
    chat.assertAddress('/agent/ops?keep=one&keep=two#notes');
    assert.equal(chat.socket().session, fresh.session, 'reload resumes the fresh conversation');
    assert.equal(chat.box().value, '', 'reload does not reapply the in-memory URL draft');
  } finally { await chat.unmount(); }
});

test('a direct fresh link waits for storage capability and holds q through dictation until Enter', async (context) => {
  let answerCapability!: () => void;
  const capability = new Promise<void>((resolve) => { answerCapability = resolve; });
  const chat = await mountChatRoute('/agent/ops/new?q=hello', {
    loadMessages: (id) => id === previousOps ? capability : undefined,
  });
  try {
    chat.assertAddress('/agent/ops/new?q=hello');
    assert.equal(chat.socket().session, previousOps);
    assert.equal(chat.box().value, 'Earlier draft');
    answerCapability();
    await settle();

    const socket = chat.socket();
    assert.notEqual(socket.session, previousOps);
    assert.equal(chat.sockets.filter((entry) => entry.session === socket.session).length, 1);
    assert.equal(new Set(chat.sockets.map((entry) => entry.session)).size, 2);
    chat.assertAddress('/agent/ops');
    assert.equal(chat.box().value, 'hello');
    assert.deepEqual(socket.sent, []);
    await dictateThenPause(context, chat.activePane(), 'and my words');
    assert.equal(chat.box().value, 'hello and my words');
    assert.deepEqual(socket.sent, []);
    await pressEnter(chat.box());
    assert.deepEqual(socket.sent, [{ type: 'message', content: 'hello and my words' }]);
  } finally { await chat.unmount(); }
});

test('a direct link without q opens one empty conversation', async () => {
  const chat = await mountChatRoute('/agent/ops/new?keep=1#notes');
  try {
    const socket = chat.socket();
    assert.notEqual(socket.session, previousOps);
    assert.equal(new Set(chat.sockets.map((entry) => entry.session)).size, 2);
    chat.assertAddress('/agent/ops?keep=1#notes');
    assert.equal(chat.box().value, '');
    assert.doesNotMatch(chat.activePane().textContent ?? '', /Earlier answer/);
    assert.deepEqual(socket.sent, []);
  } finally { await chat.unmount(); }
});

test('an in-app fresh link to another alias opens its pane and keeps the previous pane alive', async () => {
  const chat = await mountChatRoute('/agent/ops');
  try {
    const ops = chat.socket();
    await chat.go('/agent/triage/new?q=hello#notes');
    chat.assertAddress('/agent/triage#notes');
    assert.equal(chat.tabs().length, 2);
    assert.equal(chat.socket(), ops);
    assert.equal(new Set(chat.sockets.filter((entry) => entry.alias === 'triage').map((entry) => entry.session)).size, 2);
    assert.equal(chat.box().value, 'hello');

    const opsTab = chat.tabs().find((tab) => tab.id === 'chat-tab-ops-pane');
    assert.ok(opsTab);
    await act(async () => { opsTab.click(); });
    await settle();
    chat.assertAddress('/agent/ops');
    assert.equal(chat.socket(), ops);

    await chat.go('/agent/ops/new?q=back');
    chat.assertAddress('/agent/ops');
    assert.equal(chat.tabs().length, 2);
    assert.equal(chat.activePane().id, 'chat-panel-ops-pane');
    assert.equal(chat.box().value, 'back');
  } finally { await chat.unmount(); }
});

test('a gateway without stored conversations keeps the socket and prepends q to the current draft', async () => {
  const chat = await mountChatRoute('/agent/ops', { stored: false });
  try {
    const socket = chat.socket();
    await chat.go('/agent/ops/new?q=hello&keep=1#notes');
    chat.assertAddress('/agent/ops?keep=1#notes');
    assert.equal(chat.socket(), socket);
    assert.equal(chat.box().value, 'hello\nEarlier draft');
    assert.deepEqual(socket.sent, []);
  } finally { await chat.unmount(); }
});

test('Files links only the selected bytes and revokes each download on replacement or leave', async context => {
  const pdf = '%PDF-1.4\nstartxref\n20\n%%EOF';
  const files: Record<string, object> = {
    'report.pdf': { is_text: true, encoding: 'utf8', content: pdf, size: pdf.length },
    'page.html': { is_text: true, encoding: 'utf8', content: '<b>text</b>', size: 11 },
    'binary.pdf': { is_text: false, encoding: 'base64', content: btoa(pdf), size: pdf.length },
    'wrong.pdf': { is_text: true, encoding: 'utf8', content: pdf, size: 1 },
  };
  const revoked = context.mock.method(URL, 'revokeObjectURL');
  const { page, reads, select, mutate } = await mountFiles(context, files);
  const save = () => document.querySelector<HTMLAnchorElement>('main a[download]');
  const open = () => document.querySelector<HTMLAnchorElement>('main a[target="_blank"]');
  try {
    await select('report.pdf');
    const link = open();
    assert.ok(link);
    assert.match(link.href, /^blob:/);
    assert.equal(link.rel, 'noopener noreferrer');
    assert.equal(save()?.href, link.href);
    assert.equal(save()?.download, 'report.pdf');
    await select('page.html');
    assert.ok(revoked.mock.calls.some(call => call.arguments[0] === link.href));
    assert.equal(open(), null);
    assert.equal(save()?.download, 'page.html');
    assert.equal(document.querySelector('main pre')?.textContent, '<b>text</b>');
    await select('wrong.pdf');
    assert.equal(open(), null);
    assert.equal(save(), null);
    assert.equal(document.querySelector('main pre'), null);
    assert.equal(document.querySelector('main [role="alert"]')?.textContent, t('workspace.invalid_file'));
    await select('binary.pdf');
    const binary = open()?.href;
    assert.ok(binary);
    await mutate('binary.pdf', 'binary.dat');
    assert.equal(open(), null);
    assert.equal(save()?.download, 'binary.dat');
    assert.ok(revoked.mock.calls.some(call => call.arguments[0] === binary));
    const opaque = save()?.href;
    await mutate('binary.dat');
    assert.equal(save(), null);
    assert.ok(revoked.mock.calls.some(call => call.arguments[0] === opaque));
    await select('report.pdf');
    const last = save()?.href;
    assert.ok(last);
    await page.go('/agent/docs/workspace');
    assert.ok(revoked.mock.calls.some(call => call.arguments[0] === last));
    assert.equal(save(), null);
    assert.deepEqual(reads, ['report.pdf', 'page.html', 'wrong.pdf', 'binary.pdf', 'report.pdf']);
    assert.deepEqual(page.writes, []);
  } finally { await page.unmount(); }
});

test('a scoped per-socket conversation survives a fresh link with q', async () => {
  const chat = await mountChatRoute('/agent/ops', { stored: false, scoped: true });
  try {
    await pressEnter(chat.box());
    const socket = chat.socket();
    await act(async () => {
      socket.emit({ type: 'session_start', session_id: 'scoped-conversation' });
      socket.emit({ type: 'done', full_response: 'Response on this socket' });
    });
    await settle();
    await chat.go('/agent/ops/new?q=hello');
    chat.assertAddress('/agent/ops');
    assert.equal(chat.socket(), socket);
    assert.deepEqual(socket.sent, [{ type: 'message', content: 'Earlier draft' }]);
    assert.match(chat.activePane().textContent ?? '', /Response on this socket/);
    assert.equal(chat.box().value, 'hello');
  } finally { await chat.unmount(); }
});

test('ordinary q opens the current conversation and fills its draft', async () => {
  const chat = await mountChatRoute('/agent/ops?q=hello&keep=1#notes');
  try {
    const socket = chat.socket();
    assert.equal(socket.session, previousOps);
    assert.equal(chat.box().value, 'hello\nEarlier draft');
    assert.deepEqual(socket.sent, []);
    assert.equal(dom.location.pathname + dom.location.search + dom.location.hash, `${prefix}/agent/ops?keep=1#notes`);
  } finally { await chat.unmount(); }
});
