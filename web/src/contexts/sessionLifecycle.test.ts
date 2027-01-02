import assert from 'node:assert/strict';
import test, { beforeEach, mock } from 'node:test';
import React, { createElement } from 'react';
import { Check } from 'lucide-react';
import {
  act,
  create,
  type ReactTestInstance,
  type ReactTestRenderer,
} from 'react-test-renderer';
import type {
  ApprovalDecision,
  SessionMessagesResponse,
  SessionStateResponse,
  WsMessage,
} from '../types/api.ts';
import type {
  AgentContextValue,
  AgentSessionRuntime,
  ChatMessage,
  SessionSocket,
} from './AgentContext.tsx';

class MemoryStorage implements Storage {
  private readonly values = new Map<string, string>();

  get length(): number { return this.values.size; }
  clear(): void { this.values.clear(); }
  getItem(key: string): string | null { return this.values.get(key) ?? null; }
  key(index: number): string | null { return [...this.values.keys()][index] ?? null; }
  removeItem(key: string): void { this.values.delete(key); }
  setItem(key: string, value: string): void { this.values.set(key, value); }
}

const storage = new MemoryStorage();
const fakeWindow = {
  location: { protocol: 'http:', host: 'localhost' },
  dispatchEvent: () => true,
  addEventListener: () => {},
  removeEventListener: () => {},
};
// Document listeners are kept so a test can dispatch a key press to them, and the
// focused element is tracked so the composer can be told it still holds focus.
type DocumentListener = (event: { key?: string; defaultPrevented?: boolean; isComposing?: boolean }) => void;
const documentListeners = new Map<string, Set<DocumentListener>>();
function dispatchDocumentEvent(type: string, event: Parameters<DocumentListener>[0]): void {
  for (const listener of [...(documentListeners.get(type) ?? [])]) listener(event);
}
const fakeDocument: { activeElement?: unknown } & Record<string, unknown> = {
  activeElement: null,
  addEventListener: (type: string, listener: DocumentListener) => {
    const listeners = documentListeners.get(type) ?? new Set<DocumentListener>();
    listeners.add(listener);
    documentListeners.set(type, listeners);
  },
  removeEventListener: (type: string, listener: DocumentListener) => {
    documentListeners.get(type)?.delete(listener);
  },
  createElement: () => ({
    style: {},
    focus: () => {},
    select: () => {},
    value: '',
  }),
  body: { appendChild: () => {}, removeChild: () => {} },
  execCommand: () => true,
};

Object.assign(globalThis, {
  React,
  localStorage: storage,
  window: fakeWindow,
  document: fakeDocument,
});
Object.defineProperty(globalThis, 'navigator', {
  configurable: true,
  value: { language: 'en-US', clipboard: { writeText: async () => {} } },
});
(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT: boolean })
  .IS_REACT_ACT_ENVIRONMENT = true;

// The composer textarea's node mock: counts focus() calls, and reports no
// client rects while `composerVisible` is false (a `display: none` pane).
let composerFocusCalls = 0;
let composerVisible = true;

let listedSessions: Array<Record<string, unknown>> = [];
type SessionsResponder = () => Promise<Array<Record<string, unknown>>>;
let sessionsResponder: SessionsResponder | null = null;
interface ConfigPutRequest {
  path: string;
  value: unknown;
  comment?: string;
}
let configPutCalls: ConfigPutRequest[] = [];
// Session ids the mocked gateway reports as already gone / failing on DELETE.
let missingSessions = new Set<string>();
let deleteFailures = new Set<string>();
let configPutHandler: ((request: ConfigPutRequest) => Promise<Response>) | null = null;
// Config entries the mocked `/api/config/list` returns; the model picker
// derives its choices from `providers.models.<family>.<alias>.model` paths.
let configListEntries: Array<{ path: string }> = [];
// The element whose node mock last received `focus()`. Read it through
// `focusedNode()` so TypeScript doesn't narrow it after a reset.
let lastFocused: { type: unknown; props: Record<string, unknown> } | null = null;
const focusedNode = () => lastFocused;
// Nodes a test treats as inside a mounted element: every node mock's
// `contains()` answers from this set, so it shows a containment check ran,
// not which element it ran on.
const containedNodes = new Set<unknown>();

// The `status` the abort route answers with; unset, it answers 404.
let abortReply: string | null = null;

// Every request URL, for tests that check what was (not) asked of the gateway.
const requestedUrls: string[] = [];

globalThis.fetch = async (input, init) => {
  const url = typeof input === 'string'
    ? input
    : input instanceof URL
      ? input.toString()
      : input.url;
  requestedUrls.push(`${init?.method ?? 'GET'} ${url.replace(/^.*?(\/api\/)/, '/api/')}`);
  let body: unknown;
  if (url.includes('/api/config/catalog')) body = { providers: [] };
  else if (url.includes('/api/status')) body = { model: 'test-model' };
  else if (url.includes('/api/config/prop') && init?.method === 'PUT') {
    const request = JSON.parse(String(init.body)) as ConfigPutRequest;
    configPutCalls.push(request);
    if (configPutHandler) return configPutHandler(request);
    body = { path: request.path, value: request.value };
  } else if (url.includes('/api/config/prop')) body = { path: '', value: '<unset>' };
  else if (url.includes('/api/config/list')) body = { entries: configListEntries };
  else if (/\/api\/sessions\/[^/]+\/abort$/.test(url) && init?.method === 'POST' && abortReply) {
    body = { status: abortReply };
  }
  else if (url.endsWith('/api/sessions')) {
    // `sessionsResponder` lets a test control when each listing resolves, so
    // out-of-order list responses can be reproduced deterministically.
    body = { sessions: sessionsResponder ? await sessionsResponder() : listedSessions };
  }
  else if (/\/api\/sessions\/[^/]+$/.test(url) && init?.method === 'DELETE') {
    // The gateway's real DELETE contract: a plain `{"error": ...}` body, not
    // the structured ConfigApiError envelope, on a missing row.
    const id = decodeURIComponent(url.slice(url.lastIndexOf('/') + 1));
    if (deleteFailures.has(id)) {
      return new Response('{"error":"backend failure"}', { status: 500 });
    }
    if (missingSessions.has(id)) {
      return new Response('{"error":"Session not found"}', { status: 404 });
    }
    body = { deleted: true, session_id: id };
  }
  else return new Response('{"error":"not found"}', { status: 404 });
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { 'content-type': 'application/json' },
  });
};

const { AgentProvider, useAgent, DETACHED_TURN_POLL_MS, STATE_CHECK_TIMEOUT_MS } = await import(
  './AgentContext.tsx'
);
const { deleteSession, HttpError, ApiError } = await import('../lib/api.ts');
const { DraftContext } = await import('../hooks/useDraft.ts');
const { AgentChatInner } = await import('../pages/AgentChat.tsx');
const { MemoryRouter } = await import('react-router-dom');
const { setOidcSession } = await import('../lib/auth.ts');
const { loadChatHistory, saveChatHistory } = await import('../lib/chatHistoryStorage.ts');

class Deferred<T> {
  readonly promise: Promise<T>;
  private resolvePromise!: (value: T) => void;
  private rejectPromise!: (reason: unknown) => void;

  constructor() {
    this.promise = new Promise<T>((resolve, reject) => {
      this.resolvePromise = resolve;
      this.rejectPromise = reject;
    });
  }

  resolve(value: T): void { this.resolvePromise(value); }
  reject(reason: unknown): void { this.rejectPromise(reason); }
}

class FakeSocket implements SessionSocket {
  onMessage: ((msg: WsMessage) => void) | null = null;
  onOpen: (() => void) | null = null;
  onClose: ((ev: CloseEvent) => void) | null = null;
  onError: ((ev: Event) => void) | null = null;
  closeSession?: () => Promise<void>;
  connectCalls = 0;
  disconnectCalls = 0;
  sent: string[] = [];
  approvalResponses: Array<{ requestId: string; decision: ApprovalDecision }> = [];
  private open = false;

  constructor(
    readonly agentAlias: string,
    readonly sessionId: string,
    readonly autoReconnect: boolean | undefined = undefined,
  ) {}

  connect(): void { this.connectCalls += 1; }
  disconnect(): void { this.disconnectCalls += 1; this.open = false; }
  get connected(): boolean { return this.open; }
  sendMessage(content: string): void {
    if (!this.open) throw new Error('closed');
    this.sent.push(content);
  }
  sendApprovalResponse(requestId: string, decision: ApprovalDecision): void {
    this.approvalResponses.push({ requestId, decision });
  }
  emitOpen(): void { this.open = true; this.onOpen?.(); }
  /** The close frame arrived, but its event hasn't been delivered yet. */
  beginClosing(): void { this.open = false; }
  emitClose(code = 1006): void {
    this.open = false;
    this.onClose?.({ code } as CloseEvent);
  }
  emitMessage(message: WsMessage): void { this.onMessage?.(message); }
}

type MessageFactory = () => Promise<SessionMessagesResponse>;
type StateFactory = () => Promise<SessionStateResponse>;
type DeleteFactory = () => Promise<{ deleted: boolean }>;

class FakeSessionRuntime implements AgentSessionRuntime {
  readonly sockets: FakeSocket[] = [];
  readonly deleteCalls: string[] = [];
  readonly renameCalls: Array<{ id: string; name: string }> = [];
  readonly messageCalls: string[] = [];
  readonly stateCalls: Array<{ id: string; signal: AbortSignal | undefined }> = [];
  readonly messagePlans = new Map<string, MessageFactory[]>();
  readonly statePlans = new Map<string, StateFactory[]>();
  readonly deletePlans = new Map<string, DeleteFactory[]>();
  readonly renameDeferred = new Map<string, Deferred<{ session_id: string; name: string }>>();
  mintedIds: string[] = [];

  createSocket({ agentAlias, sessionId, autoReconnect }: {
    agentAlias: string;
    sessionId: string;
    autoReconnect?: boolean;
  }): FakeSocket {
    const socket = new FakeSocket(agentAlias, sessionId, autoReconnect);
    this.sockets.push(socket);
    return socket;
  }

  getMessages(sessionId: string): Promise<SessionMessagesResponse> {
    this.messageCalls.push(sessionId);
    const plan = this.messagePlans.get(sessionId)?.shift();
    return plan ? plan() : Promise.resolve(messagesResponse(sessionId, true));
  }

  // Unplanned, a conversation has no turn running.
  getState(sessionId: string, signal?: AbortSignal): Promise<SessionStateResponse> {
    this.stateCalls.push({ id: sessionId, signal });
    const plan = this.statePlans.get(sessionId)?.shift();
    return plan ? plan() : Promise.resolve(sessionState(sessionId, 'idle'));
  }

  delete(sessionId: string): Promise<{ deleted: boolean }> {
    this.deleteCalls.push(sessionId);
    const plan = this.deletePlans.get(sessionId)?.shift();
    return plan ? plan() : Promise.resolve({ deleted: true });
  }

  rename(sessionId: string, name: string): Promise<{ session_id: string; name: string }> {
    this.renameCalls.push({ id: sessionId, name });
    return this.renameDeferred.get(sessionId)?.promise
      ?? Promise.resolve({ session_id: sessionId, name });
  }

  mintId(): string {
    const id = this.mintedIds.shift();
    if (!id) throw new Error('No deterministic session id queued');
    return id;
  }

  queueMessages(sessionId: string, plan: MessageFactory): void {
    const plans = this.messagePlans.get(sessionId) ?? [];
    plans.push(plan);
    this.messagePlans.set(sessionId, plans);
  }

  queueStates(sessionId: string, ...states: string[]): void {
    const plans = this.statePlans.get(sessionId) ?? [];
    for (const state of states) plans.push(() => Promise.resolve(sessionState(sessionId, state)));
    this.statePlans.set(sessionId, plans);
  }

  queueStatePlan(sessionId: string, plan: StateFactory): void {
    const plans = this.statePlans.get(sessionId) ?? [];
    plans.push(plan);
    this.statePlans.set(sessionId, plans);
  }

  queueDelete(sessionId: string, plan: DeleteFactory): void {
    const plans = this.deletePlans.get(sessionId) ?? [];
    plans.push(plan);
    this.deletePlans.set(sessionId, plans);
  }
}

function messagesResponse(
  sessionId: string,
  sessionPersistence: boolean,
  contents: string[] = [],
): SessionMessagesResponse {
  return {
    session_id: sessionId,
    session_persistence: sessionPersistence,
    messages: contents.map((content) => ({ role: 'user', content, created_at: null })),
  };
}

const fallbackOutcomes = ['no session persistence', 'failed history load'] as const;
type FallbackOutcome = (typeof fallbackOutcomes)[number];

function resolveFallbackHistory(
  hydration: Deferred<SessionMessagesResponse>,
  sessionId: string,
  outcome: FallbackOutcome,
): void {
  if (outcome === 'no session persistence') {
    hydration.resolve(messagesResponse(sessionId, false));
  } else {
    hydration.reject(new Error('history load failed'));
  }
}

function queueFallbackMessages(
  runtime: FakeSessionRuntime,
  sessionId: string,
  outcome: FallbackOutcome,
): void {
  runtime.queueMessages(sessionId, () =>
    outcome === 'no session persistence'
      ? Promise.resolve(messagesResponse(sessionId, false))
      : Promise.reject(new Error('history load failed')));
}

function expectedFallbackPersistence(outcome: FallbackOutcome): boolean | null {
  return outcome === 'no session persistence' ? false : null;
}

const assistantRows = (...contents: string[]): SessionMessagesResponse['messages'] =>
  contents.map((content) => ({ role: 'assistant', content, created_at: null }));

function messageShapes(messages: readonly ChatMessage[]) {
  return messages.map((message) => ({
    role: message.role,
    content: message.content,
    local: message.local === true,
    fromHistory: message.fromHistory === true,
    markdown: message.markdown === true,
    notice: message.notice === true,
    ephemeral: message.ephemeral === true,
    thinking: message.thinking ?? null,
    toolCall: message.toolCall ?? null,
  }));
}

function assertSameMessageIdentity(actual: ChatMessage | undefined, expected: ChatMessage): void {
  assert.ok(actual);
  assert.equal(actual.id, expected.id);
  assert.equal(actual.timestamp.getTime(), expected.timestamp.getTime());
}

function sessionState(sessionId: string, state: string, turnId?: string): SessionStateResponse {
  return turnId ? { session_id: sessionId, state, turn_id: turnId } : { session_id: sessionId, state };
}

interface MountedChat {
  renderer: ReactTestRenderer;
  context(): AgentContextValue;
  drafts: Map<string, string>;
}

async function mountChat(
  runtime: FakeSessionRuntime,
  includeChat = false,
  reservedSessionIds?: readonly string[],
): Promise<MountedChat> {
  let currentContext: AgentContextValue | null = null;
  const drafts = new Map<string, string>();
  const draftStore = {
    getDraft: (key: string) => drafts.get(key) ?? '',
    setDraft: (key: string, value: string) => { drafts.set(key, value); },
    clearDraft: (key: string) => { drafts.delete(key); },
  };

  function Probe() {
    currentContext = useAgent();
    return null;
  }

  let renderer!: ReactTestRenderer;
  await act(async () => {
    renderer = create(
      createElement(
        MemoryRouter,
        null,
        createElement(
          AgentProvider,
          {
            agentAlias: 'ops',
            sessionRuntime: runtime,
            reservedSessionIds,
            children: createElement(
              React.Fragment,
              null,
              createElement(Probe),
              includeChat
                ? createElement(
                  DraftContext.Provider,
                  { value: draftStore },
                  createElement(AgentChatInner, { agentAlias: 'ops' }),
                )
                : null,
            ),
          },
        ),
      ),
      {
        createNodeMock: (element) => element.type === 'textarea'
          ? {
            style: {},
            focus: () => { composerFocusCalls += 1; },
            scrollHeight: 24,
            getClientRects: () => (composerVisible ? [{}] : []),
          }
          : {
            focus: () => { lastFocused = element as typeof lastFocused; },
            scrollIntoView: () => {},
            contains: (node: unknown) => containedNodes.has(node),
            querySelector: () => null,
          },
      },
    );
    await Promise.resolve();
  });

  return {
    renderer,
    context: () => {
      if (!currentContext) throw new Error('Probe did not render');
      return currentContext;
    },
    drafts,
  };
}

async function settle(): Promise<void> {
  await act(async () => {
    await Promise.resolve();
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
  });
}

function nodeText(node: ReactTestInstance): string {
  return node.children
    .map((child) => typeof child === 'string' ? child : nodeText(child))
    .join('');
}

function textarea(renderer: ReactTestRenderer): ReactTestInstance {
  return renderer.root.findByType('textarea');
}

async function typeInComposer(renderer: ReactTestRenderer, value: string): Promise<void> {
  await act(async () => {
    textarea(renderer).props.onChange({
      target: { value, style: {}, scrollHeight: 24 },
    });
  });
}

async function openSocket(runtime: FakeSessionRuntime, index: number): Promise<void> {
  await act(async () => { runtime.sockets[index]!.emitOpen(); });
}

async function goToSession(mounted: MountedChat, sessionId: string): Promise<boolean> {
  let accepted = false;
  await act(async () => {
    accepted = mounted.context().goToSession(sessionId);
  });
  return accepted;
}

async function mountWithDeferredBHistory(
  runtime: FakeSessionRuntime,
  bHydration: Deferred<SessionMessagesResponse>,
): Promise<MountedChat> {
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('B', () => bHydration.promise);
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();
  assert.equal(await goToSession(mounted, 'B'), true);
  await settle();
  await openSocket(runtime, 1);
  return mounted;
}

async function unmount(renderer: ReactTestRenderer): Promise<void> {
  await act(async () => { renderer.unmount(); });
}

beforeEach(() => {
  storage.clear();
  requestedUrls.length = 0;
  configPutCalls = [];
  missingSessions = new Set();
  deleteFailures = new Set();
  configPutHandler = null;
  configListEntries = [];
  lastFocused = null;
  documentListeners.clear();
  delete fakeDocument.activeElement;
  containedNodes.clear();
  sessionsResponder = null;
  abortReply = null;
  storage.setItem('zeroclaw_active_session.ops', 'A');
  listedSessions = [
    {
      session_id: 'A', session_key: 'gw_A', name: 'First', message_count: 0,
      last_activity: '2026-08-05T00:00:00Z', created_at: '2026-08-05T00:00:00Z',
      agent_alias: 'ops', channel_id: null,
    },
    {
      session_id: 'B', session_key: 'gw_B', name: 'Second', message_count: 0,
      last_activity: '2026-08-04T00:00:00Z', created_at: '2026-08-04T00:00:00Z',
      agent_alias: 'ops', channel_id: null,
    },
  ];
});

for (const scenario of ['unknown', 'disabled'] as const) {
  test(`picker and /new fail closed when persistence is ${scenario}`, async () => {
    const runtime = new FakeSessionRuntime();
    runtime.queueMessages('A', scenario === 'unknown'
      ? () => Promise.reject(new Error('hydration failed'))
      : () => Promise.resolve(messagesResponse('A', false)));
    const mounted = await mountChat(runtime, true);
    await openSocket(runtime, 0);
    await settle();

    assert.equal(mounted.context().hydrated, true);
    assert.equal(mounted.context().sessionPersistence, scenario === 'unknown' ? null : false);

    const trigger = mounted.renderer.root.findAllByType('button')
      .find((button) => button.props.title === 'Conversations');
    assert.ok(trigger);
    await act(async () => { trigger.props.onClick(); });
    await settle();

    const buttons = mounted.renderer.root.findAllByType('button');
    assert.equal(buttons.some((button) => nodeText(button).includes('New conversation')), false);
    // Unknown storage must not be reported as confirmed-disabled storage.
    const notice = mounted.renderer.root.findAllByType('p').map(nodeText).join(' | ');
    assert.equal(notice.includes('does not store conversations'), scenario === 'disabled');
    assert.equal(notice.includes('session storage is confirmed'), scenario === 'unknown');
    const second = buttons.find((button) => nodeText(button).includes('Second'));
    assert.equal(second?.props.disabled, true);

    await typeInComposer(mounted.renderer, '/new');
    const send = mounted.renderer.root.findAllByType('button')
      .find((button) => button.props['aria-label'] === 'Send');
    assert.ok(send);
    await act(async () => { send.props.onClick(); });

    assert.equal(mounted.context().sessionId, 'A');
    assert.equal(storage.getItem('zeroclaw_active_session.ops'), 'A');
    assert.equal(runtime.sockets.length, 1);
    assert.ok(mounted.context().messages.some((message) =>
      message.content.includes('session storage is confirmed')));
    await unmount(mounted.renderer);
  });
}

test('picker labels prefer a name, then a generated title, then the id', async () => {
  listedSessions = [
    {
      session_id: 'A', session_key: 'gw_A', message_count: 2,
      last_activity: '2026-08-05T00:00:00Z', created_at: '2026-08-05T00:00:00Z',
      agent_alias: 'ops', channel_id: null,
    },
    {
      session_id: 'B', session_key: 'gw_B', title: 'Postgres migration', message_count: 4,
      last_activity: '2026-08-04T00:00:00Z', created_at: '2026-08-04T00:00:00Z',
      agent_alias: 'ops', channel_id: null,
    },
    {
      session_id: 'C', session_key: 'gw_C', name: 'Billing DB', title: 'Database work',
      message_count: 6, last_activity: '2026-08-03T00:00:00Z',
      created_at: '2026-08-03T00:00:00Z', agent_alias: 'ops', channel_id: null,
    },
  ];
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();

  const trigger = () => mounted.renderer.root.findAllByType('button')
    .find((button) => button.props.title === 'Conversations');
  assert.equal(nodeText(trigger()!), 'Conversation A');

  // The gateway stores a title for the active conversation and says so on its
  // socket: the header label follows without the menu being opened.
  const listings = () => requestedUrls.filter((url) => url === 'GET /api/sessions').length;
  const before = listings();
  listedSessions = listedSessions.map((s) =>
    s.session_id === 'A' ? { ...s, title: 'Rust lifetimes' } : s);
  await act(async () => {
    runtime.sockets[0]!.emitMessage({ type: 'session_title', session_id: 'A' });
  });
  await settle();
  assert.equal(listings(), before + 1);
  assert.equal(nodeText(trigger()!), 'Rust lifetimes');

  await act(async () => { trigger()!.props.onClick(); });
  await settle();
  const rows = mounted.renderer.root.findAllByType('button').map(nodeText);
  assert.ok(rows.some((text) => text.startsWith('Postgres migration4 messages')), rows.join(' | '));
  assert.ok(rows.some((text) => text.startsWith('Billing DB6 messages')), rows.join(' | '));
  assert.equal(rows.some((text) => text.includes('Database work')), false, rows.join(' | '));

  // Renaming a titled conversation starts from its title.
  const rename = mounted.renderer.root.findAllByType('button')
    .find((button) => button.props['aria-label'] === 'Rename: Postgres migration');
  assert.ok(rename);
  await act(async () => { rename.props.onClick(); });
  const editor = mounted.renderer.root.findAllByType('input')
    .find((input) => input.props['aria-label'] === 'Rename');
  assert.equal(editor?.props.value, 'Postgres migration');
  await unmount(mounted.renderer);
});

test('selecting the active picker row closes the menu', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();

  const trigger = mounted.renderer.root.findAllByType('button')
    .find((button) => button.props.title === 'Conversations');
  assert.ok(trigger);
  await act(async () => { trigger.props.onClick(); });
  await settle();
  assert.equal(
    mounted.renderer.root.findAllByType('button')
      .find((button) => button.props.title === 'Conversations')?.props['aria-expanded'],
    true,
  );

  const activeRow = mounted.renderer.root.findAllByType('button')
    .find((button) => button.props.title !== 'Conversations' && nodeText(button).includes('First'));
  assert.ok(activeRow);
  await act(async () => { activeRow.props.onClick(); });

  assert.equal(mounted.context().sessionId, 'A');
  assert.equal(
    mounted.renderer.root.findAllByType('button')
      .find((button) => button.props.title === 'Conversations')?.props['aria-expanded'],
    false,
  );
  await unmount(mounted.renderer);
});

test('a conversation another pane owns can be neither opened nor deleted here', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  // A sibling pane of the same agent is live on conversation B.
  const mounted = await mountChat(runtime, true, ['B']);
  await openSocket(runtime, 0);
  await settle();

  assert.deepEqual([...mounted.context().reservedSessionIds], ['B']);

  const trigger = mounted.renderer.root.findAllByType('button')
    .find((button) => button.props.title === 'Conversations');
  assert.ok(trigger);
  await act(async () => { trigger.props.onClick(); });
  await settle();

  const buttons = () => mounted.renderer.root.findAllByType('button');
  const reservedRow = buttons()
    .find((button) => button.props.title === 'Open in another tab' && nodeText(button).includes('Second'));
  assert.ok(reservedRow, 'the sibling-owned row must render');
  assert.equal(reservedRow.props.disabled, true);

  // Clicking it anyway must not move this pane onto the sibling's conversation:
  // two sockets on one gateway session diverge and can abort each other.
  await act(async () => { reservedRow.props.onClick(); });
  await settle();
  assert.equal(mounted.context().sessionId, 'A');
  assert.equal(runtime.sockets.length, 1);

  const reservedDelete = buttons()
    .find((button) => button.props['aria-label'] === 'Delete conversation: Second');
  assert.ok(reservedDelete, 'the sibling-owned row must still offer a delete affordance');
  assert.equal(reservedDelete.props.disabled, true);
  await act(async () => { reservedDelete.props.onClick(); });
  await settle();
  assert.deepEqual(runtime.deleteCalls, []);

  // A conversation no sibling holds stays fully operable from this pane.
  const freeRow = buttons()
    .find((button) => button.props.title !== 'Conversations' && nodeText(button).includes('First'));
  assert.ok(freeRow);
  assert.equal(freeRow.props.disabled, false);
  const freeDelete = buttons()
    .find((button) => button.props['aria-label'] === 'Delete conversation: First');
  assert.equal(freeDelete?.props.disabled, false);

  await unmount(mounted.renderer);
});

test('switch resets capability, hydrates the target, and ignores the old socket', async () => {
  const runtime = new FakeSessionRuntime();
  const bHydration = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true, ['from A'])));
  runtime.queueMessages('B', () => bHydration.promise);
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();

  assert.equal(await goToSession(mounted, 'B'), true);
  await settle();
  assert.equal(mounted.context().sessionId, 'B');
  assert.deepEqual(mounted.context().messages, []);
  assert.equal(mounted.context().hydrated, false);
  assert.equal(mounted.context().sessionPersistence, null);
  assert.equal(mounted.context().connected, false);
  assert.equal(runtime.sockets[0]?.disconnectCalls, 1);
  assert.equal(runtime.sockets[1]?.sessionId, 'B');

  await openSocket(runtime, 1);
  await act(async () => {
    runtime.sockets[0]!.emitMessage({ type: 'message', content: 'late A' });
    runtime.sockets[0]!.emitOpen();
    bHydration.resolve(messagesResponse('B', true, ['from B']));
  });
  await settle();

  assert.equal(mounted.context().sessionId, 'B');
  assert.equal(mounted.context().sessionPersistence, true);
  assert.equal(mounted.context().hydrated, true);
  assert.equal(mounted.context().connected, true);
  assert.deepEqual(mounted.context().messages.map((message) => message.content), ['from B']);
  await unmount(mounted.renderer);
});

for (const snapshotIncludesPush of [false, true]) {
  test(
    `an API push during history hydration keeps both the push and stored history `
    + `(${snapshotIncludesPush ? 'persisted' : 'not yet persisted'})`,
    async () => {
      const runtime = new FakeSessionRuntime();
      const bHydration = new Deferred<SessionMessagesResponse>();
      const mounted = await mountWithDeferredBHistory(runtime, bHydration);
      await act(async () => {
        runtime.sockets[1]!.emitMessage({
          type: 'message',
          session_id: 'B',
          content: 'pushed while loading',
        });
      });
      assert.equal(mounted.context().hydrated, false);
      assert.deepEqual(messageShapes(mounted.context().messages), [
        {
          role: 'agent',
          content: 'pushed while loading',
          local: false,
          fromHistory: false,
          markdown: true,
          notice: false,
          ephemeral: false,
          thinking: null,
          toolCall: null,
        },
      ]);
      const pushedMessage = mounted.context().messages[0];
      assert.ok(pushedMessage);

      await act(async () => {
        bHydration.resolve({
          session_id: 'B',
          session_persistence: true,
          messages: assistantRows(
            'from B',
            ...(snapshotIncludesPush ? ['pushed while loading'] : []),
          ),
        });
      });
      await settle();

      assert.equal(mounted.context().hydrated, true);
      assert.deepEqual(
        messageShapes(mounted.context().messages),
        [
          {
            role: 'agent',
            content: 'from B',
            local: false,
            fromHistory: true,
            markdown: true,
            notice: false,
            ephemeral: false,
            thinking: null,
            toolCall: null,
          },
          {
            role: 'agent',
            content: 'pushed while loading',
            local: false,
            fromHistory: snapshotIncludesPush,
            markdown: true,
            notice: false,
            ephemeral: false,
            thinking: null,
            toolCall: null,
          },
        ],
        snapshotIncludesPush ? 'the persisted push is not duplicated' : 'the early push is preserved',
      );
      if (!snapshotIncludesPush) {
        assertSameMessageIdentity(mounted.context().messages[1], pushedMessage);
      }
      await unmount(mounted.renderer);
    },
  );
}

test('an API push matching a cached message is not hidden by the cached baseline', async () => {
  const runtime = new FakeSessionRuntime();
  const bHydration = new Deferred<SessionMessagesResponse>();
  saveChatHistory('B', [
    { id: 'b-old', role: 'agent', content: 'repeat', timestamp: '2026-10-18T00:00:00Z' },
  ]);
  const mounted = await mountWithDeferredBHistory(runtime, bHydration);
  await act(async () => {
    runtime.sockets[1]!.emitMessage({ type: 'message', session_id: 'B', content: 'repeat' });
  });
  const pushedMessage = mounted.context().messages[0];
  assert.ok(pushedMessage);
  await act(async () => {
    bHydration.resolve({
      session_id: 'B',
      session_persistence: true,
      messages: assistantRows('repeat'),
    });
  });
  await settle();

  assert.deepEqual(messageShapes(mounted.context().messages), [
    {
      role: 'agent',
      content: 'repeat',
      local: false,
      fromHistory: true,
      markdown: true,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
    {
      role: 'agent',
      content: 'repeat',
      local: false,
      fromHistory: false,
      markdown: true,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
  ]);
  assertSameMessageIdentity(mounted.context().messages[1], pushedMessage);
  await unmount(mounted.renderer);
});

test('an API push during hydration merges through the ACP detail path', async () => {
  const runtime = new FakeSessionRuntime();
  Object.defineProperty(runtime, 'getState', { value: undefined });
  const bHydration = new Deferred<SessionMessagesResponse>();
  const mounted = await mountWithDeferredBHistory(runtime, bHydration);
  await act(async () => {
    runtime.sockets[1]!.emitMessage({
      type: 'message',
      session_id: 'B',
      content: 'pushed while loading',
    });
  });
  const pushedMessage = mounted.context().messages[0];
  assert.ok(pushedMessage);
  await act(async () => {
    bHydration.resolve({
      session_id: 'B',
      session_persistence: true,
      messages: assistantRows('from B'),
    });
  });
  await settle();

  assert.equal(mounted.context().hydrated, true);
  assert.deepEqual(messageShapes(mounted.context().messages), [
    {
      role: 'agent',
      content: 'from B',
      local: false,
      fromHistory: true,
      markdown: true,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
    {
      role: 'agent',
      content: 'pushed while loading',
      local: false,
      fromHistory: false,
      markdown: true,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
  ]);
  assertSameMessageIdentity(mounted.context().messages[1], pushedMessage);
  await unmount(mounted.renderer);
});

test('an API push during hydration keeps a cached uncommitted prompt', async () => {
  const runtime = new FakeSessionRuntime();
  const bHydration = new Deferred<SessionMessagesResponse>();
  saveChatHistory('B', [
    {
      id: 'pending',
      role: 'user',
      content: 'pending prompt',
      local: true,
      timestamp: '2026-10-18T00:00:00Z',
    },
  ]);
  const mounted = await mountWithDeferredBHistory(runtime, bHydration);
  await act(async () => {
    runtime.sockets[1]!.emitMessage({
      type: 'message',
      session_id: 'B',
      content: 'pushed while loading',
    });
  });
  const pushedMessage = mounted.context().messages[0];
  assert.ok(pushedMessage);
  await act(async () => {
    bHydration.resolve({
      session_id: 'B',
      session_persistence: true,
      messages: assistantRows('from B'),
    });
  });
  await settle();

  assert.deepEqual(messageShapes(mounted.context().messages), [
    {
      role: 'agent',
      content: 'from B',
      local: false,
      fromHistory: true,
      markdown: true,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
    {
      role: 'user',
      content: 'pending prompt',
      local: true,
      fromHistory: true,
      markdown: false,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
    {
      role: 'agent',
      content: 'pushed while loading',
      local: false,
      fromHistory: false,
      markdown: true,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
  ]);
  assert.equal(mounted.context().messages[1]?.id, 'pending');
  assertSameMessageIdentity(mounted.context().messages[2], pushedMessage);
  await unmount(mounted.renderer);
});

for (const acp of [false, true]) {
  test(`a tool result during hydration updates the existing card in place (${acp ? 'ACP' : 'gateway'})`, async () => {
    const runtime = new FakeSessionRuntime();
    if (acp) Object.defineProperty(runtime, 'getState', { value: undefined });
    const hydration = new Deferred<SessionMessagesResponse>();
    runtime.queueMessages('A', () => hydration.promise);
    const timestamp = '2026-10-18T00:00:00Z';
    storage.setItem('zeroclaw_chat_history_v1:A', JSON.stringify({ messages: [
      { id: 'u1', role: 'user', content: 'earlier', timestamp },
      {
        id: 'card',
        role: 'agent',
        content: 'Ran shell',
        timestamp,
        toolCall: { id: 'call-1', name: 'shell', args: { command: 'pwd' } },
      },
      { id: 'a1', role: 'agent', content: 'answer', timestamp },
    ] }));
    const mounted = await mountChat(runtime);
    await settle();
    await openSocket(runtime, 0);
    await act(async () => {
      runtime.sockets[0]!.emitMessage({
        type: 'tool_result',
        id: 'call-1',
        name: 'shell',
        output: '/workspace',
      });
    });
    await act(async () => {
      hydration.resolve({
        session_id: 'A',
        session_persistence: true,
        messages: [
          { role: 'user', content: 'earlier', created_at: null },
          { role: 'assistant', content: 'answer', created_at: null },
        ],
      });
    });
    await settle();

    assert.equal(mounted.context().hydrated, true);
    const messages = mounted.context().messages;
    assert.deepEqual(messages.map((message) => message.toolCall?.id ?? message.content), [
      'earlier', 'call-1', 'answer',
    ]);
    assert.equal(messages[1]?.id, 'card');
    assert.equal(messages[1]?.toolCall?.output, '/workspace');
    await unmount(mounted.renderer);
  });
}

test('a tool result during hydration keeps a cached prompt before the updated card', async () => {
  const runtime = new FakeSessionRuntime();
  const hydration = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => hydration.promise);
  const timestamp = '2026-10-18T00:00:00Z';
  storage.setItem('zeroclaw_chat_history_v1:A', JSON.stringify({ messages: [
    { id: 'prompt', role: 'user', content: 'pending prompt', local: true, timestamp },
    {
      id: 'card',
      role: 'agent',
      content: 'Ran shell',
      timestamp,
      toolCall: { id: 'call-1', name: 'shell', args: { command: 'pwd' } },
    },
  ] }));
  const mounted = await mountChat(runtime);
  await settle();
  await openSocket(runtime, 0);
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'tool_result',
      id: 'call-1',
      name: 'shell',
      output: '/workspace',
    });
  });
  await act(async () => {
    hydration.resolve({
      session_id: 'A',
      session_persistence: true,
      messages: [],
    });
  });
  await settle();

  assert.equal(mounted.context().hydrated, true);
  const messages = mounted.context().messages;
  assert.deepEqual(messages.map((message) => message.toolCall?.id ?? message.content), [
    'pending prompt', 'call-1',
  ]);
  assert.equal(messages[1]?.id, 'card');
  assert.equal(messages[1]?.toolCall?.output, '/workspace');
  assert.deepEqual(messageShapes(messages), [
    {
      role: 'user',
      content: 'pending prompt',
      local: true,
      fromHistory: true,
      markdown: false,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
    {
      role: 'agent',
      content: 'Ran shell',
      local: false,
      fromHistory: true,
      markdown: false,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: { id: 'call-1', name: 'shell', args: { command: 'pwd' }, output: '/workspace' },
    },
  ]);
  await unmount(mounted.renderer);
});

test('a tool result and late push during hydration keep the updated card before the push', async () => {
  const runtime = new FakeSessionRuntime();
  const hydration = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => hydration.promise);
  const timestamp = '2026-10-18T00:00:00Z';
  storage.setItem('zeroclaw_chat_history_v1:A', JSON.stringify({ messages: [
    { id: 'prompt', role: 'user', content: 'pending prompt', local: true, timestamp },
    {
      id: 'card',
      role: 'agent',
      content: 'Ran shell',
      timestamp,
      toolCall: { id: 'call-1', name: 'shell', args: { command: 'pwd' } },
    },
  ] }));
  const mounted = await mountChat(runtime);
  await settle();
  await openSocket(runtime, 0);
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'tool_result',
      id: 'call-1',
      name: 'shell',
      output: '/workspace',
    });
  });
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'message',
      session_id: 'A',
      content: 'pushed while loading',
    });
  });
  const pushedMessage = mounted.context().messages.find(
    (message) => message.content === 'pushed while loading',
  );
  assert.ok(pushedMessage);
  await act(async () => {
    hydration.resolve({
      session_id: 'A',
      session_persistence: true,
      messages: [],
    });
  });
  await settle();

  assert.equal(mounted.context().hydrated, true);
  const messages = mounted.context().messages;
  assert.deepEqual(messages.map((message) => message.toolCall?.id ?? message.content), [
    'pending prompt', 'call-1', 'pushed while loading',
  ]);
  assert.equal(messages[1]?.id, 'card');
  assert.equal(messages[1]?.toolCall?.output, '/workspace');
  assertSameMessageIdentity(messages[2], pushedMessage);
  await unmount(mounted.renderer);
});

for (const outcome of fallbackOutcomes) {
  test(`cached history survives an early push on fallback (${outcome})`, async () => {
    const runtime = new FakeSessionRuntime();
    const bHydration = new Deferred<SessionMessagesResponse>();
    const timestamp = '2026-10-18T00:00:00Z';
    saveChatHistory('B', [
      { id: 'u1', role: 'user', content: 'cached prompt', timestamp },
      { id: 'a1', role: 'agent', content: 'cached answer', timestamp },
    ]);
    const mounted = await mountWithDeferredBHistory(runtime, bHydration);
    await act(async () => {
      runtime.sockets[1]!.emitMessage({
        type: 'message',
        session_id: 'B',
        content: 'pushed while loading',
      });
    });
    await act(async () => {
      resolveFallbackHistory(bHydration, 'B', outcome);
    });
    await settle();

    assert.equal(mounted.context().hydrated, true);
    assert.equal(mounted.context().sessionPersistence, expectedFallbackPersistence(outcome));
    assert.deepEqual(messageShapes(mounted.context().messages), [
      {
        role: 'user',
        content: 'cached prompt',
        local: false,
        fromHistory: true,
        markdown: false,
        notice: false,
        ephemeral: false,
        thinking: null,
        toolCall: null,
      },
      {
        role: 'agent',
        content: 'cached answer',
        local: false,
        fromHistory: true,
        markdown: false,
        notice: false,
        ephemeral: false,
        thinking: null,
        toolCall: null,
      },
      {
        role: 'agent',
        content: 'pushed while loading',
        local: false,
        fromHistory: false,
        markdown: true,
        notice: false,
        ephemeral: false,
        thinking: null,
        toolCall: null,
      },
    ]);
    await unmount(mounted.renderer);
  });
}

for (const outcome of fallbackOutcomes) {
  test(`an ACP reconnect during fallback keeps cached history around an early push (${outcome})`, async () => {
    const runtime = new FakeSessionRuntime();
    Object.defineProperty(runtime, 'getState', { value: undefined });
    const firstHydration = new Deferred<SessionMessagesResponse>();
    const reconnectHydration = new Deferred<SessionMessagesResponse>();
    const timestamp = '2026-10-18T00:00:00Z';
    saveChatHistory('B', [
      { id: 'u1', role: 'user', content: 'cached prompt', timestamp },
      { id: 'a1', role: 'agent', content: 'cached answer', timestamp },
    ]);
    const mounted = await mountWithDeferredBHistory(runtime, firstHydration);
    runtime.queueMessages('B', () => reconnectHydration.promise);
    await act(async () => {
      runtime.sockets[1]!.emitMessage({
        type: 'message',
        session_id: 'B',
        content: 'pushed while loading',
      });
    });
    const pushedMessage = mounted.context().messages[0];
    assert.ok(pushedMessage);
    await act(async () => {
      runtime.sockets[1]!.emitMessage({ type: 'turn_reset' });
      runtime.sockets[1]!.emitOpen();
    });
    await settle();
    assert.equal(runtime.messageCalls.filter((id) => id === 'B').length, 2);
    await act(async () => {
      resolveFallbackHistory(reconnectHydration, 'B', outcome);
    });
    await settle();

    assert.equal(mounted.context().hydrated, true);
    assert.equal(mounted.context().sessionPersistence, expectedFallbackPersistence(outcome));
    assert.deepEqual(messageShapes(mounted.context().messages), [
      {
        role: 'user',
        content: 'cached prompt',
        local: false,
        fromHistory: true,
        markdown: false,
        notice: false,
        ephemeral: false,
        thinking: null,
        toolCall: null,
      },
      {
        role: 'agent',
        content: 'cached answer',
        local: false,
        fromHistory: true,
        markdown: false,
        notice: false,
        ephemeral: false,
        thinking: null,
        toolCall: null,
      },
      {
        role: 'agent',
        content: 'pushed while loading',
        local: false,
        fromHistory: false,
        markdown: true,
        notice: false,
        ephemeral: false,
        thinking: null,
        toolCall: null,
      },
    ]);
    assertSameMessageIdentity(mounted.context().messages[2], pushedMessage);
    await unmount(mounted.renderer);
  });
}

for (const snapshotIncludesPush of [false, true]) {
  test(
    `an ACP reconnect during history load keeps an early push when the reload succeeds `
    + `(${snapshotIncludesPush ? 'persisted' : 'not yet persisted'})`,
    async () => {
      const runtime = new FakeSessionRuntime();
      Object.defineProperty(runtime, 'getState', { value: undefined });
      const firstHydration = new Deferred<SessionMessagesResponse>();
      const reconnectHydration = new Deferred<SessionMessagesResponse>();
      const mounted = await mountWithDeferredBHistory(runtime, firstHydration);
      runtime.queueMessages('B', () => reconnectHydration.promise);
      await act(async () => {
        runtime.sockets[1]!.emitMessage({
          type: 'message',
          session_id: 'B',
          content: 'pushed while loading',
        });
      });
      const pushedMessage = mounted.context().messages[0];
      assert.ok(pushedMessage);
      await act(async () => {
        runtime.sockets[1]!.emitMessage({ type: 'turn_reset' });
        runtime.sockets[1]!.emitOpen();
      });
      await settle();
      await act(async () => {
        reconnectHydration.resolve({
          session_id: 'B',
          session_persistence: true,
          messages: assistantRows(
            'stored answer',
            ...(snapshotIncludesPush ? ['pushed while loading'] : []),
          ),
        });
      });
      await settle();

      assert.equal(mounted.context().hydrated, true);
      assert.deepEqual(messageShapes(mounted.context().messages), [
        {
          role: 'agent',
          content: 'stored answer',
          local: false,
          fromHistory: true,
          markdown: true,
          notice: false,
          ephemeral: false,
          thinking: null,
          toolCall: null,
        },
        {
          role: 'agent',
          content: 'pushed while loading',
          local: false,
          fromHistory: snapshotIncludesPush,
          markdown: true,
          notice: false,
          ephemeral: false,
          thinking: null,
          toolCall: null,
        },
      ]);
      if (!snapshotIncludesPush) {
        assertSameMessageIdentity(mounted.context().messages[1], pushedMessage);
      }
      await unmount(mounted.renderer);
    },
  );
}

test('an ACP reconnect during history load keeps an early cron result when the reload succeeds', async () => {
  const runtime = new FakeSessionRuntime();
  Object.defineProperty(runtime, 'getState', { value: undefined });
  const firstHydration = new Deferred<SessionMessagesResponse>();
  const reconnectHydration = new Deferred<SessionMessagesResponse>();
  const mounted = await mountWithDeferredBHistory(runtime, firstHydration);
  runtime.queueMessages('B', () => reconnectHydration.promise);
  await act(async () => {
    runtime.sockets[1]!.emitMessage({
      type: 'cron_result',
      job_id: 'job-1',
      success: true,
      output: 'cron output while loading',
      timestamp: '2026-10-18T00:00:05Z',
    });
  });
  const cronMessage = mounted.context().messages[0];
  assert.ok(cronMessage);
  await act(async () => {
    runtime.sockets[1]!.emitMessage({ type: 'turn_reset' });
    runtime.sockets[1]!.emitOpen();
  });
  await settle();
  await act(async () => {
    reconnectHydration.resolve({
      session_id: 'B',
      session_persistence: true,
      messages: assistantRows('stored answer'),
    });
  });
  await settle();

  assert.equal(mounted.context().hydrated, true);
  assert.deepEqual(mounted.context().messages.map((message) => message.content), [
    'stored answer',
    'cron output while loading',
  ]);
  const restoredCron = mounted.context().messages[1];
  assertSameMessageIdentity(restoredCron, cronMessage);
  assert.equal(restoredCron?.timestamp.toISOString(), '2026-10-18T00:00:05.000Z');
  await unmount(mounted.renderer);
});

for (const outcome of fallbackOutcomes) {
  test(`an early tool result during a cached fallback updates the cached card (${outcome})`, async () => {
    const runtime = new FakeSessionRuntime();
    const hydration = new Deferred<SessionMessagesResponse>();
    const timestamp = '2026-10-18T00:00:00Z';
    saveChatHistory('B', [
      { id: 'u1', role: 'user', content: 'earlier', timestamp },
      {
        id: 'card',
        role: 'agent',
        content: 'Ran shell',
        timestamp,
        toolCall: { id: 'call-1', name: 'shell', args: { command: 'pwd' } },
      },
    ]);
    const mounted = await mountWithDeferredBHistory(runtime, hydration);
    await act(async () => {
      runtime.sockets[1]!.emitMessage({
        type: 'tool_result',
        id: 'call-1',
        name: 'shell',
        output: '/workspace',
      });
    });
    await act(async () => {
      resolveFallbackHistory(hydration, 'B', outcome);
    });
    await settle();

    assert.equal(mounted.context().hydrated, true);
    assert.deepEqual(messageShapes(mounted.context().messages), [
      {
        role: 'user',
        content: 'earlier',
        local: false,
        fromHistory: true,
        markdown: false,
        notice: false,
        ephemeral: false,
        thinking: null,
        toolCall: null,
      },
      {
        role: 'agent',
        content: 'Ran shell',
        local: false,
        fromHistory: true,
        markdown: false,
        notice: false,
        ephemeral: false,
        thinking: null,
        toolCall: { id: 'call-1', name: 'shell', args: { command: 'pwd' }, output: '/workspace' },
      },
    ]);
    await unmount(mounted.renderer);
  });
}

test('an early tool result during history hydration updates the cached card on success', async () => {
  const runtime = new FakeSessionRuntime();
  const hydration = new Deferred<SessionMessagesResponse>();
  const timestamp = '2026-10-18T00:00:00Z';
  saveChatHistory('B', [
    { id: 'u1', role: 'user', content: 'earlier', timestamp },
    {
      id: 'card',
      role: 'agent',
      content: 'Ran shell',
      timestamp,
      toolCall: { id: 'call-1', name: 'shell', args: { command: 'pwd' } },
    },
  ]);
  const mounted = await mountWithDeferredBHistory(runtime, hydration);
  await act(async () => {
    runtime.sockets[1]!.emitMessage({
      type: 'tool_result',
      id: 'call-1',
      name: 'shell',
      output: '/workspace',
    });
  });
  await act(async () => {
    hydration.resolve({
      session_id: 'B',
      session_persistence: true,
      messages: assistantRows('stored answer'),
    });
  });
  await settle();

  assert.equal(mounted.context().hydrated, true);
  const messages = mounted.context().messages;
  assert.deepEqual(messages.map((message) => message.toolCall?.id ?? message.content), [
    'call-1', 'stored answer',
  ]);
  assert.equal(messages[0]?.id, 'card');
  assert.equal(messages[0]?.toolCall?.output, '/workspace');
  assert.equal(messages.some((message) => message.content.startsWith('Tool result:')), false);
  await unmount(mounted.renderer);
});

for (const outcome of fallbackOutcomes) {
  test(`an early push before a tool result keeps cached card order on fallback (${outcome})`, async () => {
    const runtime = new FakeSessionRuntime();
    const hydration = new Deferred<SessionMessagesResponse>();
    const timestamp = '2026-10-18T00:00:00Z';
    saveChatHistory('B', [
      { id: 'u1', role: 'user', content: 'earlier', timestamp },
      {
        id: 'card',
        role: 'agent',
        content: 'Ran shell',
        timestamp,
        toolCall: { id: 'call-1', name: 'shell', args: { command: 'pwd' } },
      },
    ]);
    const mounted = await mountWithDeferredBHistory(runtime, hydration);
    await act(async () => {
      runtime.sockets[1]!.emitMessage({
        type: 'message',
        session_id: 'B',
        content: 'pushed while loading',
      });
    });
    await act(async () => {
      runtime.sockets[1]!.emitMessage({
        type: 'tool_result',
        id: 'call-1',
        name: 'shell',
        output: '/workspace',
      });
    });
    await act(async () => {
      resolveFallbackHistory(hydration, 'B', outcome);
    });
    await settle();

    const messages = mounted.context().messages;
    assert.deepEqual(messages.map((message) => message.toolCall?.id ?? message.content), [
      'earlier', 'call-1', 'pushed while loading',
    ]);
    assert.equal(messages[1]?.id, 'card');
    assert.equal(messages[1]?.toolCall?.output, '/workspace');
    await unmount(mounted.renderer);
  });
}

test('an early tool result only updates a cached card with its own id', async () => {
  const runtime = new FakeSessionRuntime();
  const hydration = new Deferred<SessionMessagesResponse>();
  const timestamp = '2026-10-18T00:00:00Z';
  saveChatHistory('B', [
    { id: 'u1', role: 'user', content: 'earlier', timestamp },
    {
      id: 'card',
      role: 'agent',
      content: 'Ran shell',
      timestamp,
      toolCall: { id: 'call-1', name: 'shell', args: { command: 'pwd' } },
    },
  ]);
  const mounted = await mountWithDeferredBHistory(runtime, hydration);
  await act(async () => {
    runtime.sockets[1]!.emitMessage({
      type: 'tool_result',
      id: 'call-2',
      name: 'shell',
      output: '/other',
    });
  });
  await act(async () => { resolveFallbackHistory(hydration, 'B', 'no session persistence'); });
  await settle();

  const messages = mounted.context().messages;
  assert.equal(messages.length, 3);
  assert.equal(messages[1]?.id, 'card');
  assert.equal(messages[1]?.toolCall?.output, undefined);
  assert.equal(messages[2]?.toolCall?.name, 'shell');
  assert.equal(messages[2]?.toolCall?.output, '/other');
  assert.match(messages[2]!.content, /\/other/);
  await unmount(mounted.renderer);
});

test('a reused tool result id updates the current pending card, not an older completed one', async () => {
  const runtime = new FakeSessionRuntime();
  const hydration = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => hydration.promise);
  const timestamp = '2026-10-18T00:00:00Z';
  saveChatHistory('A', [
    {
      id: 'old-card',
      role: 'agent',
      content: 'Ran shell',
      timestamp,
      toolCall: { id: 'call-1', name: 'shell', args: { command: 'ls' }, output: '/old' },
    },
  ]);
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'tool_call', id: 'call-1', name: 'shell', args: { command: 'pwd' },
    });
  });
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'tool_result', id: 'call-1', name: 'shell', output: '/new',
    });
  });
  await settle();

  const messages = mounted.context().messages;
  assert.equal(messages.length, 2);
  assert.equal(messages[0]?.id, 'old-card');
  assert.equal(messages[0]?.toolCall?.output, '/old');
  assert.equal(messages[1]?.toolCall?.id, 'call-1');
  assert.equal(messages[1]?.toolCall?.output, '/new');

  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'tool_result', id: 'call-1', name: 'shell', output: '/newer',
    });
  });
  await settle();
  const repeated = mounted.context().messages;
  assert.equal(repeated.length, 2);
  assert.equal(repeated[0]?.toolCall?.output, '/old');
  assert.equal(repeated[1]?.toolCall?.output, '/newer');
  await unmount(mounted.renderer);
});

test('an empty-string tool result id still matches its pending card', async () => {
  const runtime = new FakeSessionRuntime();
  const hydration = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => hydration.promise);
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'tool_call', id: 'call-1', name: 'shell', args: { command: 'ls' },
    });
  });
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'tool_call', id: '', name: 'shell', args: { command: 'pwd' },
    });
  });
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'tool_result', id: '', name: 'shell', output: '/empty',
    });
  });
  await settle();

  const messages = mounted.context().messages;
  assert.equal(messages.length, 2);
  assert.equal(messages[0]?.toolCall?.id, 'call-1');
  assert.equal(messages[0]?.toolCall?.output, undefined);
  assert.equal(messages[1]?.toolCall?.id, '');
  assert.equal(messages[1]?.toolCall?.output, '/empty');
  await unmount(mounted.renderer);
});

test('a reused tool result id updates the pending cached card, not an older completed one', async () => {
  const runtime = new FakeSessionRuntime();
  const hydration = new Deferred<SessionMessagesResponse>();
  const timestamp = '2026-10-18T00:00:00Z';
  saveChatHistory('B', [
    {
      id: 'old-card',
      role: 'agent',
      content: 'Ran shell',
      timestamp,
      toolCall: { id: 'call-1', name: 'shell', args: { command: 'ls' }, output: '/old' },
    },
    {
      id: 'new-card',
      role: 'agent',
      content: 'Ran shell',
      timestamp,
      toolCall: { id: 'call-1', name: 'shell', args: { command: 'pwd' } },
    },
  ]);
  const mounted = await mountWithDeferredBHistory(runtime, hydration);
  await act(async () => {
    runtime.sockets[1]!.emitMessage({
      type: 'tool_result', id: 'call-1', name: 'shell', output: '/new',
    });
  });
  await act(async () => {
    resolveFallbackHistory(hydration, 'B', 'no session persistence');
  });
  await settle();

  const messages = mounted.context().messages;
  assert.equal(messages.length, 2);
  assert.equal(messages[0]?.id, 'old-card');
  assert.equal(messages[0]?.toolCall?.output, '/old');
  assert.equal(messages[1]?.id, 'new-card');
  assert.equal(messages[1]?.toolCall?.output, '/new');
  await unmount(mounted.renderer);
});

test('a repeated tool result updates its cached card once', async () => {
  const runtime = new FakeSessionRuntime();
  const hydration = new Deferred<SessionMessagesResponse>();
  const timestamp = '2026-10-18T00:00:00Z';
  saveChatHistory('B', [
    { id: 'u1', role: 'user', content: 'earlier', timestamp },
    {
      id: 'card',
      role: 'agent',
      content: 'Ran shell',
      timestamp,
      toolCall: { id: 'call-1', name: 'shell', args: { command: 'pwd' } },
    },
  ]);
  const mounted = await mountWithDeferredBHistory(runtime, hydration);
  await act(async () => {
    runtime.sockets[1]!.emitMessage({
      type: 'tool_result', id: 'call-1', name: 'shell', output: '/first',
    });
  });
  await act(async () => {
    runtime.sockets[1]!.emitMessage({
      type: 'tool_result', id: 'call-1', name: 'shell', output: '/second',
    });
  });
  await act(async () => { resolveFallbackHistory(hydration, 'B', 'no session persistence'); });
  await settle();

  const messages = mounted.context().messages;
  assert.equal(messages.length, 2);
  assert.equal(messages[1]?.id, 'card');
  assert.equal(messages[1]?.toolCall?.output, '/second');
  await unmount(mounted.renderer);
});

test('a cached uncommitted prompt and an early push survive an ACP reconnect reload', async () => {
  const runtime = new FakeSessionRuntime();
  Object.defineProperty(runtime, 'getState', { value: undefined });
  const firstHydration = new Deferred<SessionMessagesResponse>();
  const reconnectHydration = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => firstHydration.promise);
  runtime.queueMessages('A', () => reconnectHydration.promise);
  const timestamp = '2026-10-18T00:00:00Z';
  saveChatHistory('A', [
    { id: 'pending', role: 'user', content: 'pending prompt', local: true, timestamp },
  ]);
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'message',
      session_id: 'A',
      content: 'pushed while loading',
    });
  });
  const promptMessage = mounted.context().messages[0];
  const pushedMessage = mounted.context().messages[1];
  assert.ok(promptMessage);
  assert.ok(pushedMessage);
  await act(async () => {
    runtime.sockets[0]!.emitMessage({ type: 'turn_reset' });
    runtime.sockets[0]!.emitOpen();
  });
  await settle();
  await act(async () => {
    reconnectHydration.resolve({
      session_id: 'A',
      session_persistence: true,
      messages: assistantRows('stored answer'),
    });
  });
  await settle();

  assert.equal(mounted.context().hydrated, true);
  assert.deepEqual(messageShapes(mounted.context().messages), [
    {
      role: 'agent',
      content: 'stored answer',
      local: false,
      fromHistory: true,
      markdown: true,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
    {
      role: 'user',
      content: 'pending prompt',
      local: true,
      fromHistory: true,
      markdown: false,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
    {
      role: 'agent',
      content: 'pushed while loading',
      local: false,
      fromHistory: false,
      markdown: true,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
  ]);
  assertSameMessageIdentity(mounted.context().messages[1], promptMessage);
  assertSameMessageIdentity(mounted.context().messages[2], pushedMessage);
  await unmount(mounted.renderer);
});

test('a delete during hydration is not resurrected by the failed-load retry', async () => {
  const runtime = new FakeSessionRuntime();
  const firstHydration = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => firstHydration.promise);
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', false)));
  saveChatHistory('A', [
    {
      id: 'local-old',
      role: 'agent',
      content: 'old local',
      timestamp: '2026-10-18T00:00:00Z',
    },
  ]);
  const mounted = await mountChat(runtime);
  await settle();
  await openSocket(runtime, 0);
  await act(async () => { mounted.context().deleteMessage('local-old'); });
  await act(async () => { runtime.sockets[0]!.emitMessage(sessionStart(0)); });
  await act(async () => { firstHydration.reject(new Error('history failed')); });
  await settle();

  assert.equal(mounted.context().hydrated, true);
  assert.deepEqual(mounted.context().messages, []);
  assert.deepEqual(runtime.messageCalls, ['A', 'A']);
  await unmount(mounted.renderer);
});

test('a replay failure committed before a push stays before that push', async () => {
  const runtime = new FakeSessionRuntime();
  Object.defineProperty(runtime, 'getState', { value: undefined });
  const replayHydration = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', async () => answered('earlier', 'old answer'));
  runtime.queueMessages('A', () => replayHydration.promise);
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();
  const socket = runtime.sockets[0]!;
  await act(async () => {
    socket.emitMessage({
      type: 'error', code: 'PROVIDER_ERROR', message: 'Upstream interrupted', replayed_completion: true,
    });
  });
  await settle();
  await act(async () => {
    socket.emitMessage({ type: 'session_message', content: 'pushed after failure' });
  });
  await act(async () => {
    replayHydration.resolve(answered('earlier', 'old answer'));
  });
  await settle();

  const messages = mounted.context().messages;
  assert.equal(messages.length, 4);
  assert.deepEqual(messages.map((message) => message.role), ['user', 'agent', 'agent', 'agent']);
  assert.deepEqual(messages.map((message) => message.content).slice(0, 2), ['earlier', 'old answer']);
  assert.match(messages[2]!.content, /Upstream interrupted/);
  assert.equal(messages[2]!.ephemeral, true);
  assert.equal(messages[3]!.content, 'pushed after failure');
  assert.notEqual(messages[3]!.fromHistory, true);
  await unmount(mounted.renderer);
});

test('a fenced replay hydration keeps replay details for the next load', async () => {
  const runtime = new FakeSessionRuntime();
  Object.defineProperty(runtime, 'getState', { value: undefined });
  runtime.queueMessages('A', async () => answered('earlier', 'old answer'));
  const replayHydration = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => replayHydration.promise);
  const nextHydration = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => nextHydration.promise);
  const mounted = await mountChat(runtime);
  try {
    await openSocket(runtime, 0);
    await settle();
    const socket = runtime.sockets[0]!;
    await act(async () => {
      socket.emitMessage({ type: 'thinking', content: 'replayed reasoning' });
      socket.emitMessage({ type: 'tool_call', id: 'replayed-call', name: 'shell', args: { command: 'pwd' } });
      socket.emitMessage({ type: 'chunk', content: 'same answer' });
      socket.emitMessage({ type: 'done', full_response: 'same answer', replayed_completion: true });
    });
    await settle();
    const oldAnswer = mounted.context().messages.find((message) => message.content === 'old answer');
    assert.ok(oldAnswer);
    await act(async () => { mounted.context().deleteMessage(oldAnswer.id); });
    await act(async () => { replayHydration.resolve(answered('earlier', 'same answer')); });
    await settle();

    await act(async () => {
      socket.emitMessage({ type: 'turn_reset' });
      socket.emitOpen();
    });
    await settle();
    await act(async () => { nextHydration.resolve(answered('earlier', 'same answer')); });
    await settle();

    const messages = mounted.context().messages;
    assert.deepEqual(messages.map((message) => message.toolCall?.id ?? message.content), [
      'earlier', 'replayed-call', 'same answer',
    ]);
    assert.equal(messages[2]?.thinking, 'replayed reasoning');
  } finally {
    await unmount(mounted.renderer);
  }
});

for (const outcome of fallbackOutcomes) {
  test(`a reconnect keeps more than 100 live messages on fallback (${outcome})`, async () => {
    const runtime = new FakeSessionRuntime();
    const contents = Array.from({ length: 120 }, (_, index) => `message ${index + 1}`);
    runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true, contents)));
    const mounted = await mountChat(runtime);
    await openSocket(runtime, 0);
    await settle();
    assert.equal(mounted.context().messages.length, 120);
    const liveMessages = mounted.context().messages;
    const liveShapes = messageShapes(liveMessages);
    assert.deepEqual(loadChatHistory('A').map((message) => message.content), contents.slice(-100));

    await act(async () => {
      runtime.sockets[0]!.emitMessage({ type: 'thinking', content: 'working' });
    });
    queueFallbackMessages(runtime, 'A', outcome);
    await act(async () => { runtime.sockets[0]!.emitClose(1006); });
    await openSocket(runtime, 0);
    await settle();

    assert.equal(mounted.context().hydrated, true);
    assert.equal(mounted.context().sessionPersistence, expectedFallbackPersistence(outcome));
    const messages = mounted.context().messages;
    assert.equal(messages.length, liveMessages.length);
    assert.deepEqual(messageShapes(messages), liveShapes);
    messages.forEach((message, index) => {
      assertSameMessageIdentity(message, liveMessages[index]!);
    });
    await unmount(mounted.renderer);
  });
}

test('a cron result during history hydration is kept alongside stored history', async () => {
  const content = 'Backup complete';
  const runtime = new FakeSessionRuntime();
  const bHydration = new Deferred<SessionMessagesResponse>();
  const mounted = await mountWithDeferredBHistory(runtime, bHydration);
  await act(async () => {
    runtime.sockets[1]!.emitMessage({
      type: 'cron_result',
      job_id: 'job-1',
      success: true,
      output: content,
      timestamp: '2026-10-18T00:00:05Z',
    });
  });
  assert.equal(mounted.context().hydrated, false);
  assert.deepEqual(messageShapes(mounted.context().messages), [
    {
      role: 'agent',
      content,
      local: false,
      fromHistory: false,
      markdown: true,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
  ]);
  const cronMessage = mounted.context().messages[0];
  assert.ok(cronMessage);
  assert.ok(cronMessage.id.length > 0);
  assert.equal(cronMessage.origin, 'cron_result');
  assert.equal(cronMessage.timestamp.toISOString(), '2026-10-18T00:00:05.000Z');
  await act(async () => {
    bHydration.resolve({
      session_id: 'B',
      session_persistence: true,
      messages: [{
        role: 'assistant',
        content,
        created_at: '2026-10-18T00:00:00Z',
      }],
    });
  });
  await settle();

  assert.equal(mounted.context().hydrated, true);
  const [historyMessage, remappedCronMessage] = mounted.context().messages;
  assert.ok(historyMessage);
  assert.ok(remappedCronMessage);
  assert.notEqual(historyMessage.id, cronMessage.id);
  assert.equal(historyMessage.origin, undefined);
  assert.equal(historyMessage.timestamp.toISOString(), '2026-10-18T00:00:00.000Z');
  assertSameMessageIdentity(remappedCronMessage, cronMessage);
  assert.equal(remappedCronMessage.origin, 'cron_result');
  assert.equal(remappedCronMessage.timestamp.toISOString(), '2026-10-18T00:00:05.000Z');
  assert.deepEqual(messageShapes(mounted.context().messages), [
    {
      role: 'agent',
      content,
      local: false,
      fromHistory: true,
      markdown: true,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
    {
      role: 'agent',
      content,
      local: false,
      fromHistory: false,
      markdown: true,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
  ]);
  await unmount(mounted.renderer);
});

test('a delete during hydration fences off fetched history even with an API push', async () => {
  const runtime = new FakeSessionRuntime();
  const hydration = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => hydration.promise);
  saveChatHistory('A', [
    { id: 'local-old', role: 'agent', content: 'old local', timestamp: '2026-10-18T00:00:00Z' },
  ]);
  const mounted = await mountChat(runtime);
  await settle();
  await openSocket(runtime, 0);
  await act(async () => { mounted.context().deleteMessage('local-old'); });
  await act(async () => {
    runtime.sockets[0]!.emitMessage({ type: 'message', content: 'pushed while loading' });
  });
  const pushedMessage = mounted.context().messages[0];
  assert.ok(pushedMessage);
  await act(async () => {
    hydration.resolve({
      session_id: 'A',
      session_persistence: true,
      messages: assistantRows('stale server history'),
    });
  });
  await settle();

  assert.equal(mounted.context().hydrated, true);
  assert.deepEqual(messageShapes(mounted.context().messages), [
    {
      role: 'agent',
      content: 'pushed while loading',
      local: false,
      fromHistory: false,
      markdown: true,
      notice: false,
      ephemeral: false,
      thinking: null,
      toolCall: null,
    },
  ]);
  assertSameMessageIdentity(mounted.context().messages[0], pushedMessage);
  await unmount(mounted.renderer);
});

for (const outcome of fallbackOutcomes) {
  test(`a delete during hydration fences off the cached fallback (${outcome})`, async () => {
    const runtime = new FakeSessionRuntime();
    const hydration = new Deferred<SessionMessagesResponse>();
    runtime.queueMessages('A', () => hydration.promise);
    saveChatHistory('A', [
      { id: 'local-old', role: 'agent', content: 'old local', timestamp: '2026-10-18T00:00:00Z' },
    ]);
    const mounted = await mountChat(runtime);
    await settle();
    await openSocket(runtime, 0);
    await act(async () => { mounted.context().deleteMessage('local-old'); });
    await act(async () => {
      resolveFallbackHistory(hydration, 'A', outcome);
    });
    await settle();

    assert.equal(mounted.context().hydrated, true);
    assert.equal(mounted.context().sessionPersistence, expectedFallbackPersistence(outcome));
    assert.deepEqual(messageShapes(mounted.context().messages), []);
    await unmount(mounted.renderer);
  });
}

test('a deferred model PUT rebuilds the latest selected session socket', async () => {
  const runtime = new FakeSessionRuntime();
  const configPut = new Deferred<Response>();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('B', () => Promise.resolve(messagesResponse('B', true)));
  configPutHandler = () => configPut.promise;
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();

  let pendingSwitch!: Promise<void>;
  await act(async () => {
    pendingSwitch = mounted.context().switchModel('kilo.new-model');
    await Promise.resolve();
  });
  assert.deepEqual(configPutCalls, [{
    path: 'agents.ops.model_provider',
    value: 'kilo.new-model',
  }]);
  assert.equal(mounted.context().modelLoading, true);

  assert.equal(await goToSession(mounted, 'B'), true);
  await settle();
  assert.equal(runtime.sockets[1]?.sessionId, 'B');
  await openSocket(runtime, 1);
  await settle();
  // This socket was constructed before the config write committed, so merely
  // opening it must not claim the model switch succeeded.
  assert.equal(mounted.context().modelLoading, true);

  await act(async () => {
    configPut.resolve(new Response(JSON.stringify({
      path: 'agents.ops.model_provider',
      value: 'kilo.new-model',
    }), {
      status: 200,
      headers: { 'content-type': 'application/json' },
    }));
    await pendingSwitch;
  });
  await settle();

  assert.deepEqual(runtime.sockets.map((socket) => socket.sessionId), ['A', 'B', 'B']);
  assert.ok(runtime.sockets[1]!.disconnectCalls > 0);
  assert.equal(runtime.sockets[2]!.connectCalls, 1);
  assert.equal(mounted.context().sessionId, 'B');
  assert.equal(mounted.context().modelLoading, true);

  await openSocket(runtime, 2);
  assert.equal(mounted.context().modelLoading, false);
  await unmount(mounted.renderer);
});

test('manual rename is the only name write when the first message is sent', async () => {
  const runtime = new FakeSessionRuntime();
  const rename = new Deferred<{ session_id: string; name: string }>();
  runtime.renameDeferred.set('A', rename);
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();

  const pendingRename = mounted.context().renameConversation('A', 'Release planning');
  await act(async () => { mounted.context().sendMessage('Draft the rollout'); });
  assert.deepEqual(runtime.renameCalls, [{ id: 'A', name: 'Release planning' }]);
  assert.deepEqual(runtime.sockets[0]?.sent, ['Draft the rollout']);

  await act(async () => {
    rename.resolve({ session_id: 'A', name: 'Release planning' });
    await pendingRename;
  });
  assert.equal(runtime.renameCalls.length, 1);
  await unmount(mounted.renderer);
});

test('a listing that lands after an active delete cannot resurrect the deleted row', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.mintedIds.push('C');
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('C', () => Promise.resolve(messagesResponse('C', true)));
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();

  const buttons = () => mounted.renderer.root.findAllByType('button');
  const trigger = buttons().find((button) => button.props.title === 'Conversations');
  assert.ok(trigger);
  await act(async () => { trigger.props.onClick(); });
  await settle();

  // Hold the listing open so it settles only after the delete has moved the
  // pane onto a new conversation. Both loads an active delete issues (the
  // trailing reload, and the one the sessionId change fires) observe this
  // post-delete server state, in which A no longer exists.
  const pending: Array<Deferred<Array<Record<string, unknown>>>> = [];
  sessionsResponder = () => {
    const deferred = new Deferred<Array<Record<string, unknown>>>();
    pending.push(deferred);
    return deferred.promise;
  };
  const afterDelete = listedSessions.filter((s) => s.session_id !== 'A');

  const deleteA = buttons().find((button) => button.props['aria-label'] === 'Delete conversation: First');
  assert.ok(deleteA);
  await act(async () => { deleteA.props.onClick(); });
  const confirm = buttons().find((button) => nodeText(button) === 'Delete');
  assert.ok(confirm);
  await act(async () => { void confirm.props.onClick(); });
  await settle();

  assert.equal(mounted.context().sessionId, 'C');
  assert.ok(pending.length >= 1, 'the delete must trigger a list refresh');

  await act(async () => {
    for (const deferred of pending) deferred.resolve(afterDelete);
    await Promise.resolve();
  });
  await settle();

  const rendered = buttons().map((button) => nodeText(button)).join('|');
  assert.equal(
    rendered.includes('First'),
    false,
    `the deleted conversation must not return under its old name: ${rendered}`,
  );
  assert.equal(
    rendered.includes('Conversation A'),
    false,
    `the deleted conversation must not be re-synthesized as the active row: ${rendered}`,
  );
  // The surviving conversation and the freshly minted active one are both shown.
  assert.ok(rendered.includes('Second'), `surviving conversation missing: ${rendered}`);
  assert.ok(rendered.includes('Conversation C'), `new active conversation missing: ${rendered}`);
  assert.equal(runtime.deleteCalls.filter((id) => id === 'A').length, 1);

  await unmount(mounted.renderer);
});

test('delete preserves inactive state and moves an active session exactly once', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.mintedIds.push('C');
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const cHydration = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('C', () => cHydration.promise);
  storage.setItem('zeroclaw_chat_history_v1:B', '{"messages":[]}');
  storage.setItem('zeroclaw_chat_history_v1:A', '{"messages":[]}');
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();

  await act(async () => { await mounted.context().removeSession('B'); });
  assert.equal(mounted.context().sessionId, 'A');
  assert.equal(runtime.sockets.length, 1);
  assert.equal(storage.getItem('zeroclaw_chat_history_v1:B'), null);

  await act(async () => { await mounted.context().removeSession('A'); });
  await settle();
  assert.equal(mounted.context().sessionId, 'C');
  assert.equal(mounted.context().hydrated, false);
  assert.equal(mounted.context().sessionPersistence, null);
  assert.equal(storage.getItem('zeroclaw_chat_history_v1:A'), null);
  assert.equal(runtime.sockets[1]?.sessionId, 'C');
  await unmount(mounted.renderer);
});

test('the gateway\'s plain 404 on DELETE surfaces as a status-bearing HttpError', async () => {
  missingSessions.add('gone');
  await assert.rejects(deleteSession('gone'), (err: unknown) => (
    err instanceof HttpError
    && !(err instanceof ApiError)
    && err.status === 404
    && err.message === 'API 404: {"error":"Session not found"}'
  ));
  assert.deepEqual(await deleteSession('present'), { deleted: true, session_id: 'present' });
});

test('deleting an active row the gateway no longer has is treated as deleted', async () => {
  // The picker lists the active conversation even when GET /api/sessions
  // lacks it (another client deleted it, or no turn is stored yet). Deleting
  // that row goes through the real wrapper and hits the real 404 contract.
  const runtime = new FakeSessionRuntime();
  runtime.mintedIds.push('C');
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('C', () => Promise.resolve(messagesResponse('C', true)));
  runtime.queueDelete('A', () => deleteSession('A'));
  missingSessions.add('A');
  storage.setItem('zeroclaw_chat_history_v1:A', '{"messages":[]}');
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();

  await act(async () => { await mounted.context().removeSession('A'); });
  await settle();
  assert.deepEqual(runtime.deleteCalls, ['A']);
  assert.equal(mounted.context().sessionId, 'C');
  assert.equal(storage.getItem('zeroclaw_chat_history_v1:A'), null);
  assert.equal(runtime.sockets[1]?.sessionId, 'C');
  await unmount(mounted.renderer);
});

test('a non-404 delete failure keeps the active row and its cache', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.mintedIds.push('C');
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueDelete('A', () => deleteSession('A'));
  deleteFailures.add('A');
  storage.setItem('zeroclaw_chat_history_v1:A', '{"messages":[]}');
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();

  await act(async () => {
    await assert.rejects(mounted.context().removeSession('A'), (err: unknown) => (
      err instanceof HttpError && err.status === 500
    ));
  });
  assert.equal(mounted.context().sessionId, 'A');
  assert.equal(storage.getItem('zeroclaw_chat_history_v1:A'), '{"messages":[]}');
  assert.equal(runtime.sockets.length, 1);
  await unmount(mounted.renderer);
});

test('a listing fetched before an active delete cannot resurrect the deleted row', async () => {
  // The picker refresh started by reopening the menu is still in flight when
  // the operator deletes the active row. The post-delete refresh must not
  // coalesce onto that pre-delete GET and report its rows as the newest.
  const runtime = new FakeSessionRuntime();
  runtime.mintedIds.push('C');
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('C', () => Promise.resolve(messagesResponse('C', true)));
  runtime.queueDelete('A', () => deleteSession('A'));
  const preDelete = new Deferred<Array<Record<string, unknown>>>();
  let listingCalls = 0;
  sessionsResponder = () => {
    listingCalls += 1;
    // 1: the mount-time load, resolved at once so rows A/B are on screen.
    // 2: the refresh started by reopening the picker, held open across the
    //    delete (the pre-delete snapshot). Later: the gateway's post-delete
    //    state.
    if (listingCalls === 1) return Promise.resolve(listedSessions);
    if (listingCalls === 2) return preDelete.promise;
    return Promise.resolve(listedSessions.filter((s) => s.session_id !== 'A'));
  };
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();
  // Reopening the picker starts the refresh that is still in flight during
  // the delete, while the rows from the mount-time load remain clickable.
  const trigger = mounted.renderer.root.findAllByType('button')
    .find((button) => button.props.title === 'Conversations');
  assert.ok(trigger);
  await act(async () => { trigger.props.onClick(); });
  await settle();

  const deleteButton = mounted.renderer.root.findAllByType('button')
    .find((button) => button.props['aria-label'] === 'Delete conversation: First');
  assert.ok(deleteButton, 'active row A ("First") should expose a delete action');
  await act(async () => { deleteButton.props.onClick(); });
  const confirm = mounted.renderer.root.findAllByType('button')
    .find((button) => nodeText(button) === 'Delete');
  assert.ok(confirm);
  await act(async () => { await confirm.props.onClick(); });
  await settle();
  assert.equal(mounted.context().sessionId, 'C');
  assert.deepEqual(runtime.deleteCalls, ['A']);

  // Now the pre-delete listing lands, carrying the deleted row. The menu is
  // still open from the delete, so no new refresh starts: whatever the rows
  // show here is what the operator sees.
  await act(async () => { preDelete.resolve(listedSessions); });
  await settle();
  const rows = mounted.renderer.root.findAllByType('button')
    .map(nodeText)
    .filter((text) => /^(First|Second|Conversation C)/.test(text));
  assert.equal(rows.some((text) => text.startsWith('First')), false,
    `deleted row resurrected: ${rows.join(' | ')}`);
  assert.ok(rows.some((text) => text.startsWith('Second')));
  assert.ok(rows.some((text) => text.startsWith('Conversation C')));
  assert.ok(listingCalls >= 3, `post-delete refresh must issue a fresh listing request (calls: ${listingCalls})`);
  await unmount(mounted.renderer);
});

test('a late active delete cannot replace a newer selected session', async () => {
  const runtime = new FakeSessionRuntime();
  const deleteA = new Deferred<{ deleted: boolean }>();
  runtime.queueDelete('A', () => deleteA.promise);
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('B', () => Promise.resolve(messagesResponse('B', true, ['B survives'])));
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();

  const pendingDelete = mounted.context().removeSession('A');
  assert.equal(await goToSession(mounted, 'B'), true);
  await settle();
  await openSocket(runtime, 1);
  await settle();
  await act(async () => {
    deleteA.resolve({ deleted: true });
    await pendingDelete;
  });
  await settle();

  assert.equal(mounted.context().sessionId, 'B');
  assert.deepEqual(mounted.context().messages.map((message) => message.content), ['B survives']);
  assert.deepEqual(runtime.sockets.map((socket) => socket.sessionId), ['A', 'B']);
  await unmount(mounted.renderer);
});

test('a deferred inactive delete replaces the target if it becomes active', async () => {
  const runtime = new FakeSessionRuntime();
  const deleteB = new Deferred<{ deleted: boolean }>();
  const bHydration = new Deferred<SessionMessagesResponse>();
  const cHydration = new Deferred<SessionMessagesResponse>();
  runtime.mintedIds.push('C');
  runtime.queueDelete('B', () => deleteB.promise);
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('B', () => bHydration.promise);
  runtime.queueMessages('C', () => cHydration.promise);
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();

  const pendingDelete = mounted.context().removeSession('B');
  assert.equal(await goToSession(mounted, 'B'), true);
  await settle();
  assert.equal(mounted.context().sessionId, 'B');
  assert.equal(mounted.context().sessionPersistence, null);

  await act(async () => {
    deleteB.resolve({ deleted: true });
    await pendingDelete;
  });
  await settle();

  assert.equal(mounted.context().sessionId, 'C');
  assert.equal(mounted.context().sessionPersistence, null);
  assert.equal(storage.getItem('zeroclaw_active_session.ops'), 'C');
  assert.deepEqual(runtime.sockets.map((socket) => socket.sessionId), ['A', 'B', 'C']);
  await unmount(mounted.renderer);
});

test('a deferred delete replaces its target after an A to B to A round trip', async () => {
  const runtime = new FakeSessionRuntime();
  const deleteA = new Deferred<{ deleted: boolean }>();
  const secondAHydration = new Deferred<SessionMessagesResponse>();
  const cHydration = new Deferred<SessionMessagesResponse>();
  runtime.mintedIds.push('C');
  runtime.queueDelete('A', () => deleteA.promise);
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('B', () => Promise.resolve(messagesResponse('B', true)));
  runtime.queueMessages('A', () => secondAHydration.promise);
  runtime.queueMessages('C', () => cHydration.promise);
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();

  const pendingDelete = mounted.context().removeSession('A');
  assert.equal(await goToSession(mounted, 'B'), true);
  await settle();
  assert.equal(mounted.context().sessionPersistence, true);
  assert.equal(await goToSession(mounted, 'A'), true);
  await settle();
  assert.equal(mounted.context().sessionId, 'A');
  assert.equal(mounted.context().sessionPersistence, null);

  await act(async () => {
    deleteA.resolve({ deleted: true });
    await pendingDelete;
  });
  await settle();

  assert.equal(mounted.context().sessionId, 'C');
  assert.equal(mounted.context().sessionPersistence, null);
  assert.equal(storage.getItem('zeroclaw_active_session.ops'), 'C');
  assert.deepEqual(runtime.sockets.map((socket) => socket.sessionId), ['A', 'B', 'A', 'C']);
  await unmount(mounted.renderer);
});

test('composer drafts follow agent and session without crossing conversations', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('B', () => Promise.resolve(messagesResponse('B', true)));
  runtime.queueMessages('B', () => Promise.resolve(messagesResponse('B', true)));
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();

  await typeInComposer(mounted.renderer, 'draft-A');
  assert.equal(mounted.drafts.get('agent-chat.ops.A'), 'draft-A');

  assert.equal(await goToSession(mounted, 'B'), true);
  await settle();
  await openSocket(runtime, 1);
  await settle();
  assert.equal(textarea(mounted.renderer).props.value, '');
  await typeInComposer(mounted.renderer, 'draft-B');

  assert.equal(await goToSession(mounted, 'A'), true);
  await settle();
  await openSocket(runtime, 2);
  await settle();
  assert.equal(textarea(mounted.renderer).props.value, 'draft-A');

  assert.equal(await goToSession(mounted, 'B'), true);
  await settle();
  await openSocket(runtime, 3);
  await settle();
  assert.equal(textarea(mounted.renderer).props.value, 'draft-B');
  await unmount(mounted.renderer);
});

test('the composer takes focus back when a turn ends, unless hidden or focus moved', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();

  async function runTurn(reply: string): Promise<number> {
    await act(async () => { mounted.context().sendMessage(`ask ${reply}`); });
    assert.equal(textarea(mounted.renderer).props.disabled, true, 'locked during the turn');
    const before = composerFocusCalls;
    await act(async () => {
      runtime.sockets[0]!.emitMessage({ type: 'done', full_response: reply });
    });
    assert.equal(textarea(mounted.renderer).props.disabled, false, 'unlocked after the turn');
    return composerFocusCalls - before;
  }

  assert.equal(await runTurn('first'), 1, 'focus returns to the composer');

  fakeDocument.activeElement = { tagName: 'BUTTON' };
  try {
    assert.equal(await runTurn('second'), 0, 'focus the user moved elsewhere is kept');
  } finally {
    fakeDocument.activeElement = null;
  }

  composerVisible = false;
  try {
    assert.equal(await runTurn('third'), 0, 'a hidden pane does not take focus');
  } finally {
    composerVisible = true;
  }

  assert.equal(await runTurn('fourth'), 1);
  await unmount(mounted.renderer);
});

test('a per-socket conversation closed mid-turn gives the enabled composer its focus back', async () => {
  await withSession(scopedSession, async () => {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountChat(runtime, true);
    const socket = await startConversation(mounted, runtime, 'hello', 'core-1');
    assert.equal(textarea(mounted.renderer).props.disabled, true, 'locked during the turn');
    const before = composerFocusCalls;

    await act(async () => { socket.emitClose(1006); });
    await settle();

    assert.equal(mounted.context().connected, false);
    assert.equal(mounted.context().startsConversationOnSend, true);
    assert.equal(textarea(mounted.renderer).props.disabled, false, 'usable without a socket');
    assert.equal(composerFocusCalls - before, 1, 'focus returns without reconnecting');
    assert.equal(runtime.sockets.length, 1, 'no new socket was opened for the focus');
    assert.equal(socket.connectCalls, 1);
    await unmount(mounted.renderer);
  });
});

test('a late close from the previous session socket cannot clear the active approval', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('B', () => Promise.resolve(messagesResponse('B', true)));
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();

  // A parks an approval, then the operator switches to B. The switch resets
  // A's transcript state, so A's approval is already gone before B is current.
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'approval_request', request_id: 'req-A', tool: 'shell', timeout_secs: 120,
    });
  });
  assert.equal(mounted.context().pendingApproval?.requestId, 'req-A');
  assert.equal(await goToSession(mounted, 'B'), true);
  await settle();
  assert.equal(mounted.context().pendingApproval, null);
  assert.equal(runtime.sockets[0]?.disconnectCalls, 1);

  await openSocket(runtime, 1);
  await act(async () => {
    runtime.sockets[1]!.emitMessage({
      type: 'approval_request', request_id: 'req-B', tool: 'shell', timeout_secs: 120,
    });
  });
  assert.equal(mounted.context().pendingApproval?.requestId, 'req-B');

  // The browser delivers A's close asynchronously, after B is current and has
  // its own approval parked. A owns nothing live any more; B's banner stays.
  await act(async () => { runtime.sockets[0]!.emitClose(1000); });
  assert.equal(mounted.context().pendingApproval?.requestId, 'req-B');

  // B's own close still drops B's approval: the gateway auto-denies the parked
  // request when the socket that carried it goes away.
  await act(async () => { runtime.sockets[1]!.emitClose(1006); });
  assert.equal(mounted.context().pendingApproval, null);
  await unmount(mounted.renderer);
});

test('session switch disconnects both the effect-owned and replacement sockets', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('B', () => Promise.resolve(messagesResponse('B', true)));
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();

  await act(async () => { mounted.context().clearAllMessages(); });
  await settle();
  assert.deepEqual(runtime.sockets.map((socket) => socket.sessionId), ['A', 'A']);

  assert.equal(await goToSession(mounted, 'B'), true);
  await settle();
  assert.ok(runtime.sockets[0]!.disconnectCalls > 0);
  assert.ok(runtime.sockets[1]!.disconnectCalls > 0);
  assert.equal(runtime.sockets[2]?.sessionId, 'B');

  await openSocket(runtime, 2);
  await act(async () => {
    runtime.sockets[1]!.emitOpen();
    runtime.sockets[1]!.emitMessage({ type: 'message', content: 'stale replacement' });
  });
  assert.equal(mounted.context().messages.some((message) =>
    message.content === 'stale replacement'), false);
  await unmount(mounted.renderer);
});

// A signed-in account without the operator dashboard (scoped dashboard chat).
const scopedSession = {
  kind: 'oidc' as const,
  provider: 'oidc.corp',
  principal_id: 'principal-a',
  display_name: 'Ada',
  admin: false,
  expires_at: 4_102_444_800,
  csrf_token: 'csrf-1',
  features: { chat: true, operator_pages: false },
};

function chatControls(renderer: ReactTestRenderer) {
  const buttons = renderer.root.findAllByType('button');
  return {
    attach: buttons.some((button) => button.props['aria-label'] === 'Attach image'),
    workspaceLink: renderer.root.findAll((node) =>
      typeof node.props.to === 'string' && node.props.to.endsWith('/workspace')).length > 0,
    modelReadOnly: renderer.root.findAll((node) =>
      node.type === 'span' && node.props['data-model-readonly'] !== undefined),
  };
}

async function openPicker(renderer: ReactTestRenderer): Promise<void> {
  const trigger = renderer.root.findAllByType('button')
    .find((button) => button.props.title === 'Conversations');
  assert.ok(trigger);
  await act(async () => { trigger.props.onClick(); });
  await settle();
}

test('a paired browser keeps model switching, upload and the workspace link', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();
  const controls = chatControls(mounted.renderer);
  assert.equal(controls.attach, true);
  assert.equal(controls.workspaceLink, true);
  assert.equal(controls.modelReadOnly.length, 0);
  await unmount(mounted.renderer);
});

test('a scoped account chats without model switching, upload or the workspace link', async () => {
  setOidcSession(scopedSession);
  try {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountChat(runtime, true);
    await settle();

    const controls = chatControls(mounted.renderer);
    assert.equal(controls.attach, false);
    assert.equal(controls.workspaceLink, false);
    assert.equal(controls.modelReadOnly.length, 1);
    assert.ok(nodeText(controls.modelReadOnly[0]!).includes('test-model'));
    // Model info comes from the agent's status only, with no config reads.
    assert.deepEqual(mounted.context().availableModels, []);

    await typeInComposer(mounted.renderer, '/model other');
    const send = mounted.renderer.root.findAllByType('button')
      .find((button) => button.props['aria-label'] === 'Send');
    assert.ok(send);
    await act(async () => { send.props.onClick(); });
    assert.ok(mounted.context().messages.some((message) =>
      message.content === 'Not available for your account'));
    assert.equal(configPutCalls.length, 0);
    await unmount(mounted.renderer);
  } finally {
    setOidcSession(null);
  }
});

test('a paired browser still keeps terminal sessions out of the picker', async () => {
  listedSessions = [
    {
      session_id: 'R1', session_key: 'rpc_R1', name: 'Terminal chat', message_count: 2,
      last_activity: '2026-10-19T00:00:00Z', created_at: '2026-10-19T00:00:00Z',
      agent_alias: 'ops', channel_id: null,
    },
  ];
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();
  await openPicker(mounted.renderer);
  const labels = mounted.renderer.root.findAllByType('button').map(nodeText);
  assert.equal(labels.some((label) => label.includes('Terminal chat')), false);
  await unmount(mounted.renderer);
});

test('CAPABILITY_MISSING refuses the request but keeps the running turn', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();
  await act(async () => { mounted.context().sendMessage('hello'); });
  assert.equal(mounted.context().typing, true);

  await act(async () => {
    const socket = runtime.sockets[0]!;
    socket.emitMessage({ type: 'thinking', content: 'Checking' });
    socket.emitMessage({ type: 'chunk', content: 'In progress' });
    socket.emitMessage({
      type: 'approval_request', request_id: 'pending', tool: 'shell', timeout_secs: 120,
    });
    socket.emitMessage({
      type: 'error', code: 'CAPABILITY_MISSING', message: 'Steering is not available here',
    } as WsMessage);
  });
  assert.equal(mounted.context().typing, true);
  assert.equal(mounted.context().streamingThinking, 'Checking');
  assert.equal(mounted.context().streamingContent, 'In progress');
  assert.equal(mounted.context().pendingApproval?.requestId, 'pending');
  assert.ok(mounted.context().messages.some((message) =>
    message.content.includes('Steering is not available here')));

  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'error', code: 'AGENT_ERROR', message: 'The turn failed',
    } as WsMessage);
  });
  assert.equal(mounted.context().typing, false);
  await unmount(mounted.renderer);
});

test('approval refusal uses the web catalogue and keeps the turn running', async () => {
  const { t, tLocale } = await import('../lib/i18n.ts');
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();
  await act(async () => { mounted.context().sendMessage('hello'); });
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'error', code: 'APPROVAL_ACTION_UNAVAILABLE', message: 'untranslated server text',
    } as WsMessage);
  });
  const message = t('agent.approval_action_unavailable');
  assert.notEqual(message, 'agent.approval_action_unavailable');
  assert.notEqual(tLocale('agent.approval_action_unavailable', 'fr'), 'agent.approval_action_unavailable');
  assert.ok(mounted.context().messages.some((item) => item.content.includes(message)));
  assert.ok(nodeText(mounted.renderer.root).includes(message));
  assert.equal(mounted.context().typing, true);
  await unmount(mounted.renderer);
});

test('a refused steering message keeps the running turn', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();
  await act(async () => { mounted.context().sendMessage('hello'); });
  assert.equal(mounted.context().typing, true);

  // The gateway refuses the mid-turn steering message but the turn keeps
  // streaming, so the refusal must not unlock the composer mid-turn.
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'error', code: 'STEERING_QUEUE_FULL', message: 'Steering queue is full for the running turn',
    } as WsMessage);
  });
  assert.equal(mounted.context().typing, true);
  assert.ok(mounted.context().messages.some((message) =>
    message.content.includes('Steering queue is full for the running turn')));

  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'error', code: 'STEERING_CLOSED', message: 'Running turn is no longer accepting steering messages',
    } as WsMessage);
  });
  assert.equal(mounted.context().typing, true);
  assert.ok(mounted.context().messages.some((message) =>
    message.content.includes('Running turn is no longer accepting steering messages')));

  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'error', code: 'AGENT_ERROR', message: 'The turn failed',
    } as WsMessage);
  });
  assert.equal(mounted.context().typing, false);
  await unmount(mounted.renderer);
});


function seedLocalTranscript(sessionId: string): void {
  saveChatHistory(sessionId, [
    { id: 'm1', role: 'user', content: 'an earlier question', timestamp: '2026-10-18T00:00:00Z', local: true },
    { id: 'm2', role: 'agent', content: 'an earlier answer', timestamp: '2026-10-18T00:00:01Z' },
  ]);
}

test('a paired browser falls back to its local transcript when the gateway has none', async () => {
  seedLocalTranscript('A');
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.reject(new Error('Session not found')));
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();
  assert.ok(mounted.context().messages.some((m) => m.content === 'an earlier answer'));
  await unmount(mounted.renderer);
});

test('a socket closed mid-turn stops the turn and reloads the transcript when it reopens', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();
  await act(async () => { mounted.context().sendMessage('hello'); });
  assert.equal(mounted.context().typing, true);

  // The session ends mid-turn (4401); the turn finishes on the server.
  const answer = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => answer.promise);
  const callsBefore = runtime.messageCalls.length;
  await act(async () => { runtime.sockets[0]!.emitClose(4401); });
  assert.equal(mounted.context().typing, false);
  // A session close code is the auth layer's to explain, not a config error.
  assert.equal(mounted.context().error, null);

  // The client reconnects (after re-auth) and the transcript catches up.
  const focusBefore = composerFocusCalls;
  await openSocket(runtime, 0);
  await settle();
  assert.equal(runtime.messageCalls.length, callsBefore + 1);
  assert.equal(textarea(mounted.renderer).props.disabled, true);
  assert.equal(composerFocusCalls, focusBefore, 'reconnect waits for the transcript before refocusing');

  await act(async () => { answer.resolve(answered('hello', 'finished while away')); });
  assert.ok(mounted.context().messages.some((m) => m.content === 'finished while away'));
  assert.equal(textarea(mounted.renderer).props.disabled, false);
  assert.equal(composerFocusCalls - focusBefore, 1, 'focus returns once the answer arrives');
  await unmount(mounted.renderer);
});

test('a socket closed while idle reconnects without reloading the transcript', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();
  const callsBefore = runtime.messageCalls.length;
  await act(async () => { runtime.sockets[0]!.emitClose(1001); });
  await openSocket(runtime, 0);
  await settle();
  assert.equal(runtime.messageCalls.length, callsBefore);
  await unmount(mounted.renderer);
});

/** Lets promise chains finish without timers. The suite's `settle()` waits on
 * a real `setTimeout`, which never fires while timers are mocked. */
async function flushPromises(): Promise<void> {
  await act(async () => {
    for (let i = 0; i < 50; i += 1) await Promise.resolve();
  });
}

/** One poll interval of a detached-turn watch, with timers mocked. */
async function advancePoll(): Promise<void> {
  await act(async () => { mock.timers.tick(DETACHED_TURN_POLL_MS); });
  await flushPromises();
}

const answered = (...contents: string[]): SessionMessagesResponse => ({
  session_id: 'A',
  session_persistence: true,
  messages: contents.map((content, i) => ({
    role: i % 2 === 0 ? 'user' : 'assistant',
    content,
    created_at: null,
  })),
});

const stateCallsFor = (runtime: FakeSessionRuntime, id: string) =>
  runtime.stateCalls.filter((call) => call.id === id).length;

test('a failed ACP replay restores the saved prompt and partial reply while keeping the error', async () => {
  const runtime = new FakeSessionRuntime();
  Object.defineProperty(runtime, 'getState', { value: undefined });
  runtime.queueMessages('A', async () => answered('earlier', 'old answer'));
  runtime.queueMessages('A', async () => answered('earlier', 'old answer', 'resumed prompt', 'partial reply'));
  const mounted = await mountChat(runtime);
  try {
    await openSocket(runtime, 0);
    await settle();
    const socket = runtime.sockets[0]!;
    await act(async () => {
      socket.emitMessage({ type: 'thinking', content: 'replayed reasoning' });
      socket.emitMessage({ type: 'chunk', content: 'partial reply' });
      socket.emitMessage({
        type: 'error', code: 'PROVIDER_ERROR', message: 'Upstream interrupted', replayed_completion: true,
      });
    });
    await settle();
    const { messages, typing } = mounted.context();
    assert.equal(typing, false);
    assert.deepEqual(messages.slice(0, -1).map((m) => m.content), [
      'earlier', 'old answer', 'resumed prompt', 'partial reply',
    ]);
    assert.equal(messages[3]?.thinking, 'replayed reasoning');
    assert.match(messages[4]!.content, /Upstream interrupted/);
  } finally {
    await unmount(mounted.renderer);
  }
});

test('an idle ACP attachment catches a reply committed after the first history read exactly once', async () => {
  const runtime = new FakeSessionRuntime();
  Object.defineProperty(runtime, 'getState', { value: undefined });
  runtime.queueMessages('A', async () => answered('earlier', 'old answer'));
  const mounted = await mountChat(runtime);
  try {
    await settle();
    const contents = () => mounted.context().messages.map((message) => message.content);
    assert.deepEqual(contents(), ['earlier', 'old answer']);
    runtime.queueMessages('A', async () => answered('earlier', 'old answer', 'last prompt', 'saved reply'));
    await act(async () => {
      const socket = runtime.sockets[0]!;
      socket.emitMessage({ type: 'turn_reset' });
      socket.emitOpen();
      socket.emitMessage({ type: 'session_start', session_id: 'A', message_count: 2 });
    });
    await settle();
    assert.deepEqual(runtime.messageCalls, ['A', 'A']);
    assert.deepEqual(contents(), ['earlier', 'old answer', 'last prompt', 'saved reply']);
    assert.equal(mounted.context().hydrated, true);
  } finally {
    await unmount(mounted.renderer);
  }
});

for (const historyIncludesReply of [false, true]) {
  test(`an ACP replay uses saved history when the initial load ${historyIncludesReply ? 'already included' : 'missed'} its reply`, async () => {
    const runtime = new FakeSessionRuntime();
    Object.defineProperty(runtime, 'getState', { value: undefined });
    const timestamp = '2026-08-05T00:00:00Z';
    storage.setItem('zeroclaw_chat_history_v1:A', JSON.stringify({ messages: [
      { id: 'old-prompt', role: 'user', content: 'earlier', timestamp },
      {
        id: 'old-tool', role: 'agent', content: 'read a file', timestamp,
        toolCall: { id: 'old-call', name: 'file_read', output: 'old output' },
      },
      { id: 'old-answer', role: 'agent', content: 'same answer', thinking: 'earlier reasoning', timestamp },
    ] }));
    const committed = answered('earlier', 'same answer', 'resumed prompt', 'same answer');
    const initial = historyIncludesReply ? committed : answered('earlier', 'same answer');
    runtime.queueMessages('A', () => Promise.resolve(initial));
    const replayHistory = new Deferred<SessionMessagesResponse>();
    runtime.queueMessages('A', () => replayHistory.promise);
    const mounted = await mountChat(runtime, true);
    try {
      await openSocket(runtime, 0);
      await settle();
      const socket = runtime.sockets[0]!;
      await act(async () => {
        socket.emitMessage({ type: 'thinking', content: 'replayed reasoning' });
        socket.emitMessage({ type: 'tool_call', id: 'replayed-call', name: 'shell', args: { command: 'pwd' } });
        socket.emitMessage({ type: 'tool_result', id: 'replayed-call', name: 'shell', output: '/workspace' });
        socket.emitMessage({ type: 'chunk', content: 'same answer' });
        socket.emitMessage({ type: 'done', full_response: 'same answer', replayed_completion: true });
      });
      assert.deepEqual(
        mounted.context().messages.filter((message) => !message.toolCall).map((message) => message.content),
        initial.messages.map((row) => row.content),
      );
      assert.equal(mounted.context().hydrated, false);
      await act(async () => { replayHistory.resolve(committed); });
      await settle();
      const messages = mounted.context().messages;
      assert.deepEqual(messages.map((message) => message.toolCall?.id ?? message.content), [
        'earlier', 'old-call', 'same answer', 'resumed prompt', 'replayed-call', 'same answer',
      ]);
      assert.deepEqual(messages.filter((message) => message.thinking).map((message) => message.thinking), [
        'earlier reasoning', 'replayed reasoning',
      ]);
      assert.equal(messages[4]?.toolCall?.output, '/workspace');
      assert.equal(mounted.context().hydrated, true);
      assert.equal(mounted.context().typing, false);
      assert.deepEqual(runtime.messageCalls, ['A', 'A']);
    } finally {
      await unmount(mounted.renderer);
    }
  });
}

test('an ACP replay keeps its tool details when a push arrives during the reload', async () => {
  const runtime = new FakeSessionRuntime();
  Object.defineProperty(runtime, 'getState', { value: undefined });
  const timestamp = '2026-08-05T00:00:00Z';
  storage.setItem('zeroclaw_chat_history_v1:A', JSON.stringify({ messages: [
    { id: 'old-prompt', role: 'user', content: 'earlier', timestamp },
    {
      id: 'old-tool', role: 'agent', content: 'read a file', timestamp,
      toolCall: { id: 'old-call', name: 'file_read', output: 'old output' },
    },
    { id: 'old-answer', role: 'agent', content: 'same answer', thinking: 'earlier reasoning', timestamp },
  ] }));
  runtime.queueMessages('A', () => Promise.resolve(answered('earlier', 'same answer')));
  const replayHistory = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => replayHistory.promise);
  const mounted = await mountChat(runtime, true);
  try {
    await openSocket(runtime, 0);
    await settle();
    const socket = runtime.sockets[0]!;
    await act(async () => {
      socket.emitMessage({ type: 'thinking', content: 'replayed reasoning' });
      socket.emitMessage({ type: 'tool_call', id: 'replayed-call', name: 'shell', args: { command: 'pwd' } });
      socket.emitMessage({ type: 'tool_result', id: 'replayed-call', name: 'shell', output: '/workspace' });
      socket.emitMessage({ type: 'chunk', content: 'same answer' });
      socket.emitMessage({ type: 'done', full_response: 'same answer', replayed_completion: true });
    });
    await settle();
    assert.deepEqual(runtime.messageCalls, ['A', 'A']);
    await act(async () => {
      socket.emitMessage({ type: 'session_message', content: 'pushed while replaying' });
    });
    const pushedMessage = mounted.context().messages[mounted.context().messages.length - 1];
    assert.ok(pushedMessage);
    assert.equal(mounted.context().hydrated, false);
    await act(async () => {
      replayHistory.resolve(answered('earlier', 'same answer', 'resumed prompt', 'same answer'));
    });
    await settle();
    const messages = mounted.context().messages;
    assert.deepEqual(messages.map((message) => message.toolCall?.id ?? message.content), [
      'earlier', 'old-call', 'same answer', 'resumed prompt', 'replayed-call', 'same answer',
      'pushed while replaying',
    ]);
    assert.deepEqual(messages.filter((message) => message.thinking).map((message) => message.thinking), [
      'earlier reasoning', 'replayed reasoning',
    ]);
    assert.equal(messages[4]?.toolCall?.output, '/workspace');
    assertSameMessageIdentity(messages[6], pushedMessage);
    assert.equal(mounted.context().hydrated, true);
    assert.equal(mounted.context().typing, false);
  } finally {
    await unmount(mounted.renderer);
  }
});

test('a socket that reopens while its turn still runs shows the turn and loads the answer once it ends', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();
  await act(async () => { mounted.context().sendMessage('hello'); });

  // The socket drops mid-turn and the gateway keeps running the turn. It
  // stores a turn only when the turn ends, so the reload on reopen has no
  // answer yet, and the state route still reports the turn running.
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueStates('A', 'running', 'running', 'idle');
  const answer = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => answer.promise);
  await act(async () => { runtime.sockets[0]!.emitClose(1006); });
  assert.equal(mounted.context().typing, false);

  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const messageCallsBefore = runtime.messageCalls.length;
    const focusBefore = composerFocusCalls;
    await openSocket(runtime, 0);
    await flushPromises();
    assert.equal(mounted.context().hydrated, true);
    assert.equal(mounted.context().typing, true, 'the page shows the turn as running');
    assert.equal(
      mounted.context().messages.filter((m) => m.content === 'hello').length,
      1,
      'the prompt shows once while the turn runs',
    );
    assert.ok(!mounted.context().messages.some((m) => m.content === 'finished while away'));
    assert.equal(runtime.messageCalls.length, messageCallsBefore + 1);

    await advancePoll();
    assert.equal(mounted.context().typing, true, 'still running');
    assert.equal(runtime.messageCalls.length, messageCallsBefore + 1);

    await advancePoll();
    assert.equal(mounted.context().typing, false);
    assert.equal(runtime.messageCalls.length, messageCallsBefore + 2);
    assert.equal(textarea(mounted.renderer).props.disabled, true);
    assert.equal(composerFocusCalls, focusBefore, 'focus waits while the finished turn loads');

    await act(async () => { answer.resolve(answered('hello', 'finished while away')); });
    assert.ok(
      mounted.context().messages.some((m) => m.content === 'finished while away'),
      'the answer appears without a page reload',
    );
    assert.equal(textarea(mounted.renderer).props.disabled, false);
    assert.equal(composerFocusCalls - focusBefore, 1, 'focus returns once the answer arrives');
    // The prompt shows once, and the page never sent it again: the gateway
    // ran it once, so no tool action can repeat from this page.
    assert.equal(
      mounted.context().messages.filter((m) => m.content === 'hello').length,
      1,
    );
    assert.deepEqual(runtime.sockets.flatMap((socket) => socket.sent), ['hello']);

    // The watch ended with the turn.
    const stateCalls = runtime.stateCalls.length;
    await advancePoll();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, stateCalls);
    assert.equal(runtime.messageCalls.length, messageCallsBefore + 2);
  } finally {
    mock.timers.reset();
  }
  await unmount(mounted.renderer);
});

test('a page that loads while its turn runs shows the turn and loads the outcome once it ends', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve(answered('earlier', 'reply')));
  // A turn that ends in an error is stored too, before the state leaves `running`.
  runtime.queueStates('A', 'running', 'error');
  runtime.queueMessages('A', () => Promise.resolve(answered('earlier', 'reply', 'long task')));

  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime, true);
    await flushPromises();
    assert.equal(mounted.context().typing, true);
    await openSocket(runtime, 0);
    await flushPromises();
    assert.equal(mounted.context().typing, true, 'a socket opening does not end the watch');
    assert.equal(
      textarea(mounted.renderer).props.disabled,
      true,
      'the chat page offers no composer into the running turn',
    );

    await advancePoll();
    assert.equal(mounted.context().typing, false);
    assert.equal(runtime.messageCalls.length, 2);
    assert.ok(mounted.context().messages.some((m) => m.content === 'long task'));
    await flushPromises();
    assert.equal(textarea(mounted.renderer).props.disabled, false);
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('Stop uses HTTP while the ACP socket cannot send and uses the socket once connected', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime);
  try {
    await openSocket(runtime, 0);
    await settle();
    abortReply = 'aborted';
    const abort = mock.fn(async () => {});
    const socket = Object.assign(runtime.sockets[0]!, { abortSession: abort });
    await act(async () => { mounted.context().sendMessage('hello'); });
    socket.beginClosing();
    await act(async () => { await mounted.context().abortSession(); });
    assert.equal(abort.mock.callCount(), 0);
    assert.ok(requestedUrls.includes('POST /api/sessions/A/abort'));
    await openSocket(runtime, 0);
    await act(async () => { await mounted.context().abortSession(); });
    assert.equal(abort.mock.callCount(), 1);
    assert.equal(requestedUrls.filter((url) => url.endsWith('/abort')).length, 1);
  } finally {
    await unmount(mounted.renderer);
  }
});

test('Stop aborts a detached turn the page is watching', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStates('A', 'running', 'idle');
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    assert.equal(mounted.context().typing, true);
    await act(async () => { await mounted.context().abortSession(); });
    assert.ok(requestedUrls.includes('POST /api/sessions/A/abort'));
    await advancePoll();
    assert.equal(mounted.context().typing, false);
    assert.equal(runtime.messageCalls.length, 2, 'the stored outcome is loaded');
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

// A state write that fails leaves `running` stored for a turn the gateway no
// longer runs. Its abort route says so, and Stop must not stay a no-op.
for (const [label, reloadTurn, locksAgain] of [
  ['the same stale turn', 'turn-1', false],
  ['a new turn', 'turn-2', true],
] as const) {
  test(`Stop on a turn the gateway is not running ends the watch; a reload showing ${label} ${locksAgain ? 'locks again' : 'stays unlocked'}`, async () => {
    const runtime = new FakeSessionRuntime();
    abortReply = 'no_active_response';
    // On load, the first poll, two polls after Stop, then the reload's check.
    for (const turn of ['turn-1', 'turn-1', 'turn-1', 'turn-1', reloadTurn]) {
      runtime.queueStatePlan('A', () => Promise.resolve(sessionState('A', 'running', turn)));
    }
    mock.timers.enable({ apis: ['setTimeout'] });
    try {
      const mounted = await mountChat(runtime, true);
      await flushPromises();
      assert.equal(mounted.context().typing, true);
      await openSocket(runtime, 0);
      await flushPromises();
      await advancePoll();
      assert.equal(mounted.context().typing, true, 'a stale running state keeps the watch on its own');
      assert.equal(runtime.messageCalls.length, 1);

      await act(async () => { await mounted.context().abortSession(); });
      await flushPromises();
      assert.ok(requestedUrls.includes('POST /api/sessions/A/abort'));
      assert.equal(mounted.context().typing, true, 'one answer is not proof: the turn may just have ended');
      assert.equal(runtime.messageCalls.length, 1);
      await advancePoll();
      await flushPromises();
      assert.equal(mounted.context().typing, true, 'one check after the refusal is not enough');
      await advancePoll();
      await flushPromises();
      assert.equal(runtime.messageCalls.length, 2, 'the second check ends the watch and reloads');
      assert.equal(mounted.context().typing, locksAgain);
      await flushPromises();
      assert.equal(textarea(mounted.renderer).props.disabled, locksAgain);
      if (!locksAgain) {
        const checks = runtime.stateCalls.length;
        await advancePoll();
        assert.equal(runtime.stateCalls.length, checks, 'nothing is watched any more');
      }
      await unmount(mounted.renderer);
    } finally {
      mock.timers.reset();
    }
  });
}

test('Stop in the moment a turn ends, before its idle write, still loads the answer', async () => {
  const runtime = new FakeSessionRuntime();
  abortReply = 'no_active_response';
  runtime.queueStatePlan('A', () => Promise.resolve(sessionState('A', 'running', 'turn-1')));
  runtime.queueStatePlan('A', () => Promise.resolve(sessionState('A', 'idle')));
  runtime.queueMessages('A', () => Promise.resolve(answered('earlier', 'reply')));
  runtime.queueMessages('A', () => Promise.resolve(answered('earlier', 'reply', 'just finished')));
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    await act(async () => { await mounted.context().abortSession(); });
    await advancePoll();
    await flushPromises();
    assert.equal(mounted.context().typing, false);
    assert.ok(mounted.context().messages.some((m) => m.content === 'just finished'));
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

/** Mounts a page watching a detached turn and presses Stop, which the gateway
 * refuses with `no_active_response`. */
async function refusedStop(runtime: FakeSessionRuntime): Promise<MountedChat> {
  abortReply = 'no_active_response';
  const mounted = await mountChat(runtime);
  await flushPromises();
  assert.equal(mounted.context().typing, true);
  await act(async () => { await mounted.context().abortSession(); });
  return mounted;
}

test('a state check already out when Stop is refused cannot confirm it', async () => {
  const runtime = new FakeSessionRuntime();
  const outCheck = new Deferred<SessionStateResponse>();
  runtime.queueStatePlan('A', () => Promise.resolve(sessionState('A', 'running', 'turn-1')));
  runtime.queueStatePlan('A', () => outCheck.promise);
  for (const turn of ['turn-1', 'turn-1']) {
    runtime.queueStatePlan('A', () => Promise.resolve(sessionState('A', 'running', turn)));
  }
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    abortReply = 'no_active_response';
    const mounted = await mountChat(runtime);
    await flushPromises();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 2, 'a check is out');
    await act(async () => { await mounted.context().abortSession(); });
    await act(async () => { outCheck.resolve(sessionState('A', 'running', 'turn-1')); });
    await flushPromises();
    await advancePoll();
    assert.equal(mounted.context().typing, true, 'only one check started after the refusal');
    assert.equal(runtime.messageCalls.length, 1);
    await advancePoll();
    await flushPromises();
    assert.equal(mounted.context().typing, false);
    assert.equal(runtime.messageCalls.length, 2);
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('a refused Stop followed by another running turn keeps watching it', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStatePlan('A', () => Promise.resolve(sessionState('A', 'running', 'turn-1')));
  for (const turn of ['turn-2', 'turn-2', 'turn-2']) {
    runtime.queueStatePlan('A', () => Promise.resolve(sessionState('A', 'running', turn)));
  }
  runtime.queueStates('A', 'idle');
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await refusedStop(runtime);
    for (let i = 0; i < 3; i += 1) await advancePoll();
    assert.equal(mounted.context().typing, true, 'the new turn is not disowned');
    assert.equal(runtime.messageCalls.length, 1);
    await advancePoll();
    await flushPromises();
    assert.equal(mounted.context().typing, false);
    assert.equal(runtime.messageCalls.length, 2, 'its end loads the answer');
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('a refused Stop on a turn without an id never disowns it', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStates('A', 'running', 'running', 'running', 'running', 'idle');
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await refusedStop(runtime);
    for (let i = 0; i < 3; i += 1) await advancePoll();
    assert.equal(mounted.context().typing, true);
    await advancePoll();
    await flushPromises();
    assert.equal(mounted.context().typing, false);
    assert.equal(runtime.messageCalls.length, 2);
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('a socket closing while the first state check is out still watches the running turn', async () => {
  const runtime = new FakeSessionRuntime();
  const firstCheck = new Deferred<SessionStateResponse>();
  runtime.queueStatePlan('A', () => firstCheck.promise);
  runtime.queueStates('A', 'idle');
  runtime.queueMessages('A', () => Promise.resolve(answered('earlier', 'reply')));
  runtime.queueMessages('A', () => Promise.resolve(answered('earlier', 'reply', 'done while away')));
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await openSocket(runtime, 0);
    await act(async () => { runtime.sockets[0]!.emitClose(1006); });
    await act(async () => { firstCheck.resolve(sessionState('A', 'running', 'turn-1')); });
    await flushPromises();
    assert.equal(mounted.context().typing, true, 'the turn is shown running');
    await advancePoll();
    await flushPromises();
    assert.equal(mounted.context().typing, false);
    assert.ok(mounted.context().messages.some((m) => m.content === 'done while away'));
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('Stop that the gateway accepts keeps watching until the turn leaves running', async () => {
  const runtime = new FakeSessionRuntime();
  abortReply = 'aborted';
  runtime.queueStates('A', 'running', 'idle');
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    await act(async () => { await mounted.context().abortSession(); });
    assert.equal(mounted.context().typing, true, 'the turn is still stopping');
    assert.equal(runtime.messageCalls.length, 1);
    await advancePoll();
    assert.equal(mounted.context().typing, false);
    assert.equal(runtime.messageCalls.length, 2);
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('switching conversation stops watching a detached turn without aborting it', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStates('A', 'running');
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    assert.equal(mounted.context().typing, true);

    assert.equal(await goToSession(mounted, 'B'), true);
    await flushPromises();
    assert.equal(mounted.context().typing, false);
    assert.ok(
      !requestedUrls.some((url) => url.includes('/abort')),
      'the turn keeps running on the gateway',
    );

    const callsForA = stateCallsFor(runtime, 'A');
    await advancePoll();
    await advancePoll();
    assert.equal(stateCallsFor(runtime, 'A'), callsForA, 'no more questions about A');
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('a socket closing during the watch stops it, and the reopen asks again', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStates('A', 'running');
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    await openSocket(runtime, 0);
    await flushPromises();
    assert.equal(mounted.context().typing, true);

    await act(async () => { runtime.sockets[0]!.emitClose(4401); });
    assert.equal(mounted.context().typing, false);
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 1, 'no polling while the socket is closed');

    await openSocket(runtime, 0);
    await flushPromises();
    assert.equal(runtime.messageCalls.length, 2);
    assert.equal(runtime.stateCalls.length, 2, 'the reload asks again');
    assert.equal(mounted.context().typing, false);
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('a state route that answers 404 keeps the single transcript load', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStatePlan('A', () => Promise.reject(
    new HttpError(404, '{"error":"Session persistence is disabled"}'),
  ));
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    assert.equal(mounted.context().typing, false);
    await advancePoll();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 1);
    assert.equal(runtime.messageCalls.length, 1);
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('a gateway that stores no transcripts keeps its single load', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', false)));
  // Asked before the load reveals that nothing is stored: the route answers 404.
  runtime.queueStatePlan('A', () => Promise.reject(
    new HttpError(404, '{"error":"Session persistence is disabled"}'),
  ));
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    assert.equal(runtime.stateCalls.length, 1);
    assert.equal(mounted.context().typing, false);
    await advancePoll();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 1);
    assert.equal(runtime.messageCalls.length, 1);
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('a turn that ends while the transcript loads still gets its answer loaded', async () => {
  const runtime = new FakeSessionRuntime();
  // The gateway as it orders things: the turn ends, and is stored, just after
  // this snapshot is read. Asked before the read, the state route still says
  // `running`; asked after it, it would already say `idle`.
  let turnEnded = false;
  runtime.queueMessages('A', () => {
    turnEnded = true;
    return Promise.resolve(answered('long task'));
  });
  runtime.queueStatePlan('A', () => Promise.resolve(sessionState('A', turnEnded ? 'idle' : 'running')));
  runtime.queueMessages('A', () => Promise.resolve(answered('long task', 'stored answer')));
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    assert.equal(mounted.context().typing, true);
    assert.ok(!mounted.context().messages.some((m) => m.content === 'stored answer'));
    await advancePoll();
    assert.equal(mounted.context().typing, false);
    assert.equal(runtime.messageCalls.length, 2);
    assert.ok(
      mounted.context().messages.some((m) => m.content === 'stored answer'),
      'the answer stored between the two reads is loaded',
    );
    const stateCalls = runtime.stateCalls.length;
    await advancePoll();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, stateCalls, 'one extra load, no loop');
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

for (const [when, end] of [
  ['clearing the conversation', (ctx: ReturnType<typeof useAgent>) => { ctx.clearAllMessages(); }],
  ['a model switch', (ctx: ReturnType<typeof useAgent>) => { void ctx.switchModel('kilo.new-model'); }],
] as const) {
  test(`${when} while the first state check is out starts no watch`, async () => {
    const runtime = new FakeSessionRuntime();
    const lateCheck = new Deferred<SessionStateResponse>();
    runtime.queueStatePlan('A', () => lateCheck.promise);
    mock.timers.enable({ apis: ['setTimeout'] });
    try {
      const mounted = await mountChat(runtime);
      await openSocket(runtime, 0);
      await flushPromises();
      assert.equal(runtime.stateCalls.length, 1, 'the first check is out');
      await act(async () => { end(mounted.context()); });
      await flushPromises();
      assert.equal(runtime.stateCalls[0]!.signal?.aborted, true, 'the check is cancelled');
      await act(async () => { lateCheck.resolve(sessionState('A', 'running')); });
      await flushPromises();
      assert.equal(mounted.context().typing, false, 'a late `running` is ignored');
      await advancePoll();
      await advancePoll();
      assert.equal(runtime.stateCalls.length, 1, 'no polling after it');
      await unmount(mounted.renderer);
    } finally {
      mock.timers.reset();
    }
  });
}

test('clearing the conversation while its transcript loads starts no watch', async () => {
  const runtime = new FakeSessionRuntime();
  const lateLoad = new Deferred<SessionMessagesResponse>();
  runtime.queueStates('A', 'running');
  runtime.queueMessages('A', () => lateLoad.promise);
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    assert.equal(runtime.stateCalls.length, 1);
    assert.equal(runtime.messageCalls.length, 1, 'the check said running; the load is out');
    await act(async () => { mounted.context().clearAllMessages(); });
    await act(async () => { lateLoad.resolve(answered('earlier', 'reply')); });
    await flushPromises();
    assert.equal(mounted.context().typing, false);
    assert.equal(mounted.context().hydrated, true);
    assert.deepEqual(messageShapes(mounted.context().messages), []);
    await advancePoll();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 1, 'no watch after the clear');
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('a failed state check during the watch ends it with one reload', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStates('A', 'running');
  runtime.queueStatePlan('A', () => Promise.reject(new Error('network')));
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    assert.equal(mounted.context().typing, true);
    await advancePoll();
    assert.equal(mounted.context().typing, false);
    assert.equal(runtime.messageCalls.length, 2);
    const stateCalls = runtime.stateCalls.length;
    await advancePoll();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, stateCalls, 'it does not retry in a loop');
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('clearing the conversation stops watching its detached turn', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStates('A', 'running');
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    assert.equal(mounted.context().typing, true);
    await act(async () => { mounted.context().clearAllMessages(); });
    await flushPromises();
    assert.equal(mounted.context().typing, false);
    await advancePoll();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 1);
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('a model switch stops watching a detached turn', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStates('A', 'running');
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await openSocket(runtime, 0);
    await flushPromises();
    assert.equal(mounted.context().typing, true);
    await act(async () => { await mounted.context().switchModel('kilo.new-model'); });
    await flushPromises();
    assert.equal(mounted.context().typing, false);
    await advancePoll();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 1);
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('a socket closing while a state check is out ends the watch without a reload', async () => {
  const runtime = new FakeSessionRuntime();
  const lateCheck = new Deferred<SessionStateResponse>();
  runtime.queueStates('A', 'running');
  runtime.queueStatePlan('A', () => lateCheck.promise);
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await openSocket(runtime, 0);
    await flushPromises();
    assert.equal(mounted.context().typing, true);
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 2, 'a check is out');
    await act(async () => { runtime.sockets[0]!.emitClose(1006); });
    await act(async () => { lateCheck.resolve(sessionState('A', 'idle')); });
    await flushPromises();
    assert.equal(runtime.messageCalls.length, 1, 'the reopen reloads, not the stale check');
    assert.equal(mounted.context().typing, false);
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('a state check that never answers lets hydration finish by its deadline', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStatePlan('A', () => new Promise<SessionStateResponse>(() => {}));
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    assert.equal(mounted.context().hydrated, false, 'the first check is still out');
    await act(async () => { mock.timers.tick(STATE_CHECK_TIMEOUT_MS); });
    await flushPromises();
    assert.equal(runtime.stateCalls[0]!.signal?.aborted, true, 'the stuck request is cancelled');
    assert.equal(mounted.context().hydrated, true);
    assert.equal(mounted.context().typing, false);
    await advancePoll();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 1, 'no watch starts');
    assert.equal(runtime.messageCalls.length, 1, 'the single load stays');
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('a state check that never answers during the watch ends it with one reload', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStates('A', 'running');
  runtime.queueStatePlan('A', () => new Promise<SessionStateResponse>(() => {}));
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    assert.equal(mounted.context().typing, true);
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 2, 'a check is out');
    assert.equal(mounted.context().typing, true);
    await act(async () => { mock.timers.tick(STATE_CHECK_TIMEOUT_MS - DETACHED_TURN_POLL_MS); });
    await flushPromises();
    assert.equal(mounted.context().typing, true, 'not before its deadline');
    await act(async () => { mock.timers.tick(DETACHED_TURN_POLL_MS); });
    await flushPromises();
    assert.equal(runtime.stateCalls[1]!.signal?.aborted, true, 'the stuck request is cancelled');
    assert.equal(mounted.context().typing, false);
    assert.equal(runtime.messageCalls.length, 2);
    // The reload asks once more, as every load does, and hears `idle`.
    const stateCalls = runtime.stateCalls.length;
    await advancePoll();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, stateCalls, 'it does not retry in a loop');
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('switching conversation cancels a state check that is out', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStates('A', 'running');
  runtime.queueStatePlan('A', () => new Promise<SessionStateResponse>(() => {}));
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 2, 'a check is out');
    assert.equal(await goToSession(mounted, 'B'), true);
    await flushPromises();
    assert.equal(runtime.stateCalls[1]!.signal?.aborted, true);
    assert.equal(mounted.context().typing, false);
    assert.ok(!requestedUrls.some((url) => url.includes('/abort')));
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('unmounting the page cancels the watch', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueStates('A', 'running');
  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    const mounted = await mountChat(runtime);
    await flushPromises();
    assert.equal(mounted.context().typing, true);
    await unmount(mounted.renderer);
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 1);
  } finally {
    mock.timers.reset();
  }
});

test('a turn streaming on the page\'s own socket is not watched', async () => {
  const runtime = new FakeSessionRuntime();
  const firstLoad = new Deferred<SessionMessagesResponse>();
  runtime.queueMessages('A', () => firstLoad.promise);
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  // The first load asks before its live turn starts; the retry asks during
  // it, and the state route reports the page's own turn as running.
  runtime.queueStates('A', 'idle', 'running');
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  // The socket opens the conversation while the first load is still out, so
  // that load's failure triggers a second one, during the live turn below.
  await act(async () => { runtime.sockets[0]!.emitMessage(sessionStart(0)); });
  await act(async () => { mounted.context().sendMessage('live'); });
  assert.equal(mounted.context().typing, true);

  mock.timers.enable({ apis: ['setTimeout'] });
  try {
    await act(async () => { firstLoad.reject(new Error('offline')); });
    await flushPromises();
    assert.equal(runtime.messageCalls.length, 2);
    assert.equal(runtime.stateCalls.length, 2);
    await act(async () => {
      runtime.sockets[0]!.emitMessage({ type: 'done', full_response: 'live answer' } as WsMessage);
    });
    assert.equal(mounted.context().typing, false);
    await advancePoll();
    await advancePoll();
    assert.equal(runtime.stateCalls.length, 2, 'the live turn needs no watch');
    assert.equal(runtime.messageCalls.length, 2, 'and no reload after it');
    await unmount(mounted.renderer);
  } finally {
    mock.timers.reset();
  }
});

test('F5 while a detached turn is still running keeps the prompt the browser already showed', async () => {
  // First page load: conversation A is empty on the server.
  const runtime1 = new FakeSessionRuntime();
  runtime1.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const first = await mountChat(runtime1, false);
  await openSocket(runtime1, 0);
  await settle();

  await act(async () => { first.context().sendMessage('long task'); });
  await act(async () => {
    runtime1.sockets[0]!.emitMessage({ type: 'chunk', content: 'partial' });
  });
  assert.ok(
    first.context().messages.some((m) => m.content === 'long task' && m.local === true),
    'the optimistic prompt is on screen before F5',
  );
  await settle();

  // F5: the React tree dies, localStorage survives, nothing is sent to the server.
  await unmount(first.renderer);
  assert.ok(
    storage.getItem('zeroclaw_chat_history_v1:A')?.includes('long task'),
    'the mirror effect saved the prompt before the reload',
  );

  // Second page load: the gateway is still running the turn, so its transcript
  // has not committed the prompt yet (ws.rs persists only when the turn ends).
  const runtime2 = new FakeSessionRuntime();
  runtime2.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const second = await mountChat(runtime2, false);
  await openSocket(runtime2, 0);
  await settle();

  assert.equal(second.context().hydrated, true);
  assert.ok(
    second.context().messages.some((m) => m.content === 'long task'),
    'hydration must not drop a locally-sent prompt the server has not committed yet',
  );
  assert.ok(
    storage.getItem('zeroclaw_chat_history_v1:A')?.includes('long task'),
    'the browser copy must not be overwritten by the stale snapshot',
  );
  await unmount(second.renderer);
});

test('F5 after the detached turn committed shows the prompt once, with its answer', async () => {
  const runtime1 = new FakeSessionRuntime();
  runtime1.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const first = await mountChat(runtime1, false);
  await openSocket(runtime1, 0);
  await settle();
  await act(async () => { first.context().sendMessage('long task'); });
  await settle();
  await unmount(first.renderer);

  const runtime2 = new FakeSessionRuntime();
  runtime2.queueMessages('A', () => Promise.resolve({
    session_id: 'A',
    session_persistence: true,
    messages: [
      {
        role: 'user',
        content: '[CURRENT DATE & TIME: 2026-10-01 10:00:00 UTC]\n\nlong task',
        created_at: null,
      },
      { role: 'assistant', content: 'finished', created_at: null },
    ],
  }));
  const second = await mountChat(runtime2, false);
  await openSocket(runtime2, 0);
  await settle();

  const contents = second.context().messages.map((m) => m.content);
  assert.equal(
    contents.filter((c) => c.endsWith('long task')).length,
    1,
    `the committed prompt must appear once: ${JSON.stringify(contents)}`,
  );
  // `Array.prototype.at` is ES2022; web/tsconfig.app.json:6 has lib ES2020.
  assert.equal(contents[contents.length - 1], 'finished');
  await unmount(second.renderer);
});

test('a chat rebuilt from the stored transcript shows the typed prompt and stored times', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve({
    session_id: 'A',
    session_persistence: true,
    messages: [
      {
        role: 'user',
        content: '[CURRENT DATE & TIME: 2026-10-01 10:00:00 UTC]\n\nfirst prompt',
        created_at: '2001-01-01T00:00:07+00:00',
      },
      { role: 'assistant', content: 'first reply', created_at: '2001-01-01T00:00:09+00:00' },
      // A backend without per-row times still gets a synthetic time.
      { role: 'user', content: 'second prompt', created_at: null },
      // A datetime the user typed at the start survives the prefix strip.
      {
        role: 'user',
        content: '[CURRENT DATE & TIME: 2026-10-01 10:01:00 UTC]\n\n[2026-01-01 00:00:00 UTC] kept',
        created_at: null,
      },
      // An agent reply quoting the envelope is shown as is.
      { role: 'assistant', content: '[CURRENT DATE & TIME: quoted]\n\nreply', created_at: null },
    ],
  }));
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();

  const [first, reply, synthetic] = mounted.context().messages.map((m) => m.timestamp.getTime());
  assert.deepEqual(
    [first, reply],
    [Date.parse('2001-01-01T00:00:07Z'), Date.parse('2001-01-01T00:00:09Z')],
    'hydrated bubbles must take the rows\' created_at',
  );
  assert.ok((synthetic ?? 0) > (reply ?? 0), 'a row without created_at keeps a synthetic time');

  const rendered = nodeText(mounted.renderer.root);
  assert.ok(rendered.includes('first prompt'), rendered);
  assert.ok(rendered.includes('[2026-01-01 00:00:00 UTC] kept'), rendered);
  assert.ok(!rendered.includes('2026-10-01 10:0'), `the runtime's date prefix must not be displayed: ${rendered}`);
  assert.ok(rendered.includes('[CURRENT DATE & TIME: quoted]'), rendered);
  await unmount(mounted.renderer);
});

test('an uncommitted prompt does not follow the operator into another conversation', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('B', () => Promise.resolve(messagesResponse('B', true, ['from B'])));
  // The turn in A is still running when the operator comes back: same snapshot.
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const mounted = await mountChat(runtime, false);
  await openSocket(runtime, 0);
  await settle();
  await act(async () => { mounted.context().sendMessage('long task'); });
  await settle();
  assert.ok(storage.getItem('zeroclaw_chat_history_v1:A')?.includes('long task'));

  assert.equal(await goToSession(mounted, 'B'), true);
  await openSocket(runtime, 1);
  await settle();

  assert.equal(mounted.context().sessionId, 'B');
  assert.deepEqual(mounted.context().messages.map((m) => m.content), ['from B']);
  assert.equal(
    storage.getItem('zeroclaw_chat_history_v1:B')?.includes('long task') ?? false,
    false,
    'conversation B must not inherit the prompt of conversation A',
  );

  // Back in A the turn is still uncommitted, so its prompt is still ours.
  assert.equal(await goToSession(mounted, 'A'), true);
  await openSocket(runtime, 2);
  await settle();
  assert.equal(mounted.context().sessionId, 'A');
  assert.ok(
    mounted.context().messages.some((m) => m.content === 'long task'),
    'returning to A must not drop its uncommitted prompt',
  );
  assert.ok(
    storage.getItem('zeroclaw_chat_history_v1:A')?.includes('long task'),
    'the browser copy of A must survive the round trip',
  );
  assert.equal(
    mounted.context().messages.some((m) => m.content === 'from B'),
    false,
    'A must not inherit the transcript of B',
  );
  await unmount(mounted.renderer);
});

test('returning to a conversation whose turn committed meanwhile shows the prompt once', async () => {
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  runtime.queueMessages('B', () => Promise.resolve(messagesResponse('B', true, ['from B'])));
  runtime.queueMessages('A', () => Promise.resolve({
    session_id: 'A',
    session_persistence: true,
    messages: [
      {
        role: 'user',
        content: '[CURRENT DATE & TIME: 2026-10-01 10:00:00 UTC]\n\nlong task',
        created_at: null,
      },
      { role: 'assistant', content: 'finished', created_at: null },
    ],
  }));
  const mounted = await mountChat(runtime, false);
  await openSocket(runtime, 0);
  await settle();
  await act(async () => { mounted.context().sendMessage('long task'); });
  await settle();

  assert.equal(await goToSession(mounted, 'B'), true);
  await openSocket(runtime, 1);
  await settle();
  assert.equal(await goToSession(mounted, 'A'), true);
  await openSocket(runtime, 2);
  await settle();

  const contents = mounted.context().messages.map((m) => m.content);
  assert.equal(
    contents.filter((c) => c.endsWith('long task')).length,
    1,
    `the committed prompt must appear once: ${JSON.stringify(contents)}`,
  );
  assert.equal(contents[contents.length - 1], 'finished');
  await unmount(mounted.renderer);
});

test('reloading twice while the same detached turn is still running keeps the prompt each time', async () => {
  const runtime1 = new FakeSessionRuntime();
  runtime1.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const first = await mountChat(runtime1, false);
  await openSocket(runtime1, 0);
  await settle();
  await act(async () => { first.context().sendMessage('long task'); });
  await settle();
  await unmount(first.renderer);

  // Two reloads in a row; the gateway has committed nothing in between.
  for (const reload of [1, 2]) {
    const runtime = new FakeSessionRuntime();
    runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
    const mounted = await mountChat(runtime, false);
    await openSocket(runtime, 0);
    await settle();

    const kept = mounted.context().messages.filter((m) => m.content === 'long task');
    assert.equal(kept.length, 1, `reload ${reload}: the prompt must appear once`);
    assert.equal(kept[0]!.local, true, `reload ${reload}: it must still count as locally composed`);
    assert.ok(
      storage.getItem('zeroclaw_chat_history_v1:A')?.includes('long task'),
      `reload ${reload}: the browser copy must survive`,
    );
    await unmount(mounted.renderer);
  }
});

test('a second prompt queued behind a running turn does not displace the first one on the next reload', async () => {
  const runtime1 = new FakeSessionRuntime();
  runtime1.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const first = await mountChat(runtime1, false);
  await openSocket(runtime1, 0);
  await settle();
  await act(async () => { first.context().sendMessage('first'); });
  await settle();
  await unmount(first.renderer);

  // After the reload the composer is usable, so a follow-up can be sent while the
  // first turn is still running; the gateway queues it behind that turn.
  const runtime2 = new FakeSessionRuntime();
  runtime2.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const second = await mountChat(runtime2, false);
  await openSocket(runtime2, 0);
  await settle();
  await act(async () => { second.context().sendMessage('second'); });
  await settle();
  await unmount(second.renderer);

  // Neither prompt is committed yet when the page is reloaded again.
  const runtime3 = new FakeSessionRuntime();
  runtime3.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const third = await mountChat(runtime3, false);
  await openSocket(runtime3, 0);
  await settle();

  assert.deepEqual(third.context().messages.map((m) => m.content), ['first', 'second']);
  assert.ok(
    storage.getItem('zeroclaw_chat_history_v1:A')?.includes('first'),
    'the browser copy must keep the first prompt too',
  );
  await unmount(third.renderer);
});

test('known limit: a conversation deleted elsewhere keeps its last exchange in this browser', async () => {
  // The gateway answers 200 with no messages both for a turn it has not committed
  // yet and for a session that no longer exists, so the client cannot tell them
  // apart (`GET /state` can, but this path does not consult it). Only the last
  // exchange comes back, never the whole cached chat. Pinned so it is not changed
  // by accident.
  const runtime1 = new FakeSessionRuntime();
  runtime1.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const first = await mountChat(runtime1, false);
  await openSocket(runtime1, 0);
  await settle();
  await act(async () => { first.context().sendMessage('one'); });
  await settle();
  await act(async () => {
    runtime1.sockets[0]!.emitMessage({ type: 'done', full_response: 'answer one' });
  });
  await settle();
  await act(async () => { first.context().sendMessage('two'); });
  await settle();
  await act(async () => {
    runtime1.sockets[0]!.emitMessage({ type: 'done', full_response: 'answer two' });
  });
  await settle();
  assert.deepEqual(
    first.context().messages.map((m) => m.content),
    ['one', 'answer one', 'two', 'answer two'],
  );
  await unmount(first.renderer);

  const runtime2 = new FakeSessionRuntime();
  runtime2.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  const second = await mountChat(runtime2, false);
  await openSocket(runtime2, 0);
  await settle();
  assert.deepEqual(second.context().messages.map((m) => m.content), ['two', 'answer two']);
  await unmount(second.renderer);
});

test('a busy operator tab offers Retry without a configuration error or transcript entry', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime, true);
  await settle();
  const socket = runtime.sockets[0]!;
  const before = mounted.context().messages;
  await act(async () => {
    socket.emitClose(1000);
    socket.emitMessage({ type: 'session_busy' });
  });
  assert.equal(mounted.context().error, null);
  assert.deepEqual(mounted.context().messages, before);
  assert.equal(mounted.context().conversationLimited, false);
  const page = mounted.renderer.root;
  assert.match(nodeText(page), /This conversation is open in another tab/);
  const retry = page.findAllByType('button').find((b) => nodeText(b) === 'Retry');
  assert.ok(retry);
  const connects = socket.connectCalls;
  await act(async () => { retry.props.onClick(); });
  assert.equal(socket.connectCalls, connects + 1);
  assert.doesNotMatch(nodeText(page), /This conversation is open in another tab/);
  await openSocket(runtime, 0);
  assert.equal(mounted.context().connected, true);
  await unmount(mounted.renderer);
});

test('at the conversation limit the chat says so, without a config error, and Retry reconnects', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();
  const socket = runtime.sockets[0]!;
  await act(async () => {
    socket.emitMessage({
      type: 'error', code: 'CONVERSATION_LIMIT', message: 'All your conversations are busy',
    } as WsMessage);
    socket.emitClose(4409);
  });
  assert.equal(mounted.context().conversationLimited, true);
  assert.equal(mounted.context().error, null);
  assert.ok(mounted.context().messages.some((m) => m.content.includes('All your conversations are busy')));
  const line = mounted.renderer.root.findAll((node) =>
    node.type === 'div' && node.props['data-conversation-limit'] !== undefined);
  assert.equal(line.length, 1);

  const connectsBefore = socket.connectCalls;
  const retry = line[0]!.findAllByType('button').find((b) => nodeText(b) === 'Retry');
  assert.ok(retry);
  await act(async () => { retry.props.onClick(); });
  assert.equal(socket.connectCalls, connectsBefore + 1);
  await openSocket(runtime, 0);
  assert.equal(mounted.context().conversationLimited, false);
  await unmount(mounted.renderer);
});

test('a conversation closed under the socket (4410) shows the frame, not a config error', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime);
  await openSocket(runtime, 0);
  await settle();
  await act(async () => {
    runtime.sockets[0]!.emitMessage({
      type: 'error', code: 'CONVERSATION_CLOSED', message: 'This conversation was closed',
    } as WsMessage);
    runtime.sockets[0]!.emitClose(4410);
  });
  assert.equal(mounted.context().error, null);
  assert.equal(mounted.context().conversationLimited, false);
  assert.ok(mounted.context().messages.some((m) => m.content.includes('This conversation was closed')));
  await unmount(mounted.renderer);
});

function sessionStart(messageCount: number): WsMessage {
  return {
    type: 'session_start',
    session_id: 'A',
    resumed: messageCount > 0,
    message_count: messageCount,
  } as WsMessage;
}

const notFound = () => Promise.reject(new HttpError(404, '{"error":"Session not found"}'));

async function startSocket(runtime: FakeSessionRuntime, messageCount: number): Promise<void> {
  await openSocket(runtime, 0);
  await act(async () => { runtime.sockets[0]!.emitMessage(sessionStart(messageCount)); });
  await settle();
}

async function assertConversationControls(mounted: MountedChat, runtime: FakeSessionRuntime): Promise<void> {
  assert.equal(mounted.context().sessionPersistence, true);
  await act(async () => { await mounted.context().renameConversation('A', 'Renamed'); });
  assert.deepEqual(runtime.renameCalls, [{ id: 'A', name: 'Renamed' }]);
  runtime.mintedIds = ['C'];
  let started = false;
  await act(async () => { started = mounted.context().startNewSession(); });
  assert.equal(started, true);
  assert.equal(mounted.context().sessionId, 'C');
}

test('a transcript that failed to load loads again when the socket opens its conversation', async () => {
  {
    const runtime = new FakeSessionRuntime();
    runtime.queueMessages('A', notFound);
    const mounted = await mountChat(runtime);
    await settle();
    assert.equal(mounted.context().sessionPersistence, null);

    await startSocket(runtime, 0);
    assert.deepEqual(runtime.messageCalls, ['A', 'A']);
    await assertConversationControls(mounted, runtime);
    await unmount(mounted.renderer);
  }
});

test('a transcript request that failed while the socket opened its conversation is retried', async () => {
  {
    const runtime = new FakeSessionRuntime();
    const first = new Deferred<SessionMessagesResponse>();
    runtime.queueMessages('A', () => first.promise);
    const mounted = await mountChat(runtime);
    await startSocket(runtime, 0);
    // The request was sent before the conversation existed, and answers after.
    await act(async () => { first.reject(new HttpError(404, '{"error":"Session not found"}')); });
    await settle();
    assert.deepEqual(runtime.messageCalls, ['A', 'A']);
    await assertConversationControls(mounted, runtime);
    await unmount(mounted.renderer);
  }
});

const earlier = ['an earlier question', 'an earlier answer'];

async function mountWithHistory(runtime: FakeSessionRuntime): Promise<MountedChat> {
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true, earlier)));
  const mounted = await mountChat(runtime);
  await startSocket(runtime, earlier.length);
  assert.ok(mounted.context().messages.some((m) => m.content === 'an earlier answer'));
  return mounted;
}

function assertStartedOver(mounted: MountedChat): void {
  const messages = mounted.context().messages;
  assert.equal(messages.some((m) => earlier.includes(m.content)), false);
  const notices = messages.filter((m) => m.notice);
  assert.equal(notices.length, 1);
  assert.ok(notices[0]!.content.includes('started over'));
  assert.equal(notices[0]!.ephemeral, true);
  assert.equal(mounted.context().error, null);
}

test('an idle reload that ended the conversation drops the old transcript on reconnect', async () => {
  {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountWithHistory(runtime);
    await act(async () => { runtime.sockets[0]!.emitClose(1001); });
    await startSocket(runtime, 0);
    assertStartedOver(mounted);
    await unmount(mounted.renderer);
  }
});

const startedOverNotices = (mounted: MountedChat) =>
  mounted.context().messages.filter((m) => m.notice && m.content.includes('started over'));

for (const [label, beforeReload] of [
  ['while the reload asks for the turn state', false],
  ['before the reload starts', true],
] as const) {
  test(`a reopen during a first turn whose session_start arrives ${label} shows the turn, not a started-over notice`, async () => {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountChat(runtime);
    await startSocket(runtime, 0);
    await act(async () => { mounted.context().sendMessage('hello'); });

    // The gateway stores a turn only when it ends, so during a conversation's
    // first turn it reports no stored messages, yet the turn is running.
    const check = new Deferred<SessionStateResponse>();
    runtime.queueStatePlan('A', () => check.promise);
    runtime.queueStates('A', 'idle');
    runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
    runtime.queueMessages('A', () => Promise.resolve(answered('hello', 'the answer')));
    await act(async () => { runtime.sockets[0]!.emitClose(1006); });

    mock.timers.enable({ apis: ['setTimeout'] });
    try {
      if (beforeReload) {
        // The frame arrives before the reload the reopen asked for has begun.
        await act(async () => {
          runtime.sockets[0]!.emitOpen();
          runtime.sockets[0]!.emitMessage(sessionStart(0));
        });
      } else {
        await openSocket(runtime, 0);
        await act(async () => { runtime.sockets[0]!.emitMessage(sessionStart(0)); });
      }
      assert.equal(startedOverNotices(mounted).length, 0, 'no notice before the state check answers');

      await act(async () => { check.resolve(sessionState('A', 'running', 'turn-1')); });
      await flushPromises();
      assert.equal(startedOverNotices(mounted).length, 0);
      assert.equal(mounted.context().typing, true, 'the page shows the turn as running');
      assert.equal(
        mounted.context().messages.filter((m) => m.content === 'hello').length,
        1,
        'the prompt stays while the turn runs',
      );

      await advancePoll();
      assert.equal(mounted.context().typing, false);
      assert.ok(mounted.context().messages.some((m) => m.content === 'the answer'));
      assert.equal(startedOverNotices(mounted).length, 0);
    } finally {
      mock.timers.reset();
    }
    await unmount(mounted.renderer);
  });
}

test('a first turn that ends while the reopen asks for its state loads the answer without a notice', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime);
  await startSocket(runtime, 0);
  await act(async () => { mounted.context().sendMessage('hello'); });
  const check = new Deferred<SessionStateResponse>();
  runtime.queueStatePlan('A', () => check.promise);
  // By the time the check answers, the turn has ended and the gateway has stored it.
  runtime.queueMessages('A', () => Promise.resolve(answered('hello', 'the answer')));
  await act(async () => { runtime.sockets[0]!.emitClose(1006); });

  await openSocket(runtime, 0);
  await act(async () => { runtime.sockets[0]!.emitMessage(sessionStart(0)); });
  await act(async () => { check.resolve(sessionState('A', 'idle')); });
  await flushPromises();
  assert.equal(startedOverNotices(mounted).length, 0);
  assert.ok(mounted.context().messages.some((m) => m.content === 'the answer'));
  assert.equal(mounted.context().messages.filter((m) => m.content === 'hello').length, 1);
  await unmount(mounted.renderer);
});

test('a reopen whose reload finds no running turn and nothing stored still shows the started-over notice', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountWithHistory(runtime);
  await act(async () => { mounted.context().sendMessage('hello'); });
  const check = new Deferred<SessionStateResponse>();
  runtime.queueStatePlan('A', () => check.promise);
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true)));
  await act(async () => { runtime.sockets[0]!.emitClose(1006); });

  await openSocket(runtime, 0);
  await act(async () => { runtime.sockets[0]!.emitMessage(sessionStart(0)); });
  assert.ok(
    mounted.context().messages.some((m) => m.content === 'an earlier answer'),
    'the transcript stays until the state check answers',
  );

  await act(async () => { check.resolve(sessionState('A', 'idle')); });
  await flushPromises();
  assertStartedOver(mounted);
  assert.equal(mounted.context().typing, false);
  await unmount(mounted.renderer);
});

test('a started-over notice deferred to a load that fails is not shown by a later reload', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountWithHistory(runtime);
  await act(async () => { mounted.context().sendMessage('hello'); });
  // The reopen's load fails; nothing retries it, since the socket's
  // `session_start` arrived before that load began.
  runtime.queueMessages('A', () => Promise.reject(new Error('network')));
  await act(async () => { runtime.sockets[0]!.emitClose(1006); });
  await act(async () => {
    runtime.sockets[0]!.emitOpen();
    runtime.sockets[0]!.emitMessage(sessionStart(0));
  });
  await flushPromises();
  assert.equal(startedOverNotices(mounted).length, 0);
  assert.ok(mounted.context().messages.some((m) => m.content === 'an earlier answer'));

  // A later reopen whose socket reports nothing new: no notice from the old frame.
  await act(async () => { mounted.context().sendMessage('again'); });
  await act(async () => { runtime.sockets[0]!.emitClose(1006); });
  await openSocket(runtime, 0);
  await flushPromises();
  assert.equal(startedOverNotices(mounted).length, 0);
  await unmount(mounted.renderer);
});

test('a started-over notice deferred to a load that fails is decided by its retry', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountWithHistory(runtime);
  const check = new Deferred<SessionStateResponse>();
  await act(async () => { mounted.context().sendMessage('hello'); });
  runtime.queueStatePlan('A', () => check.promise);
  runtime.queueMessages('A', () => Promise.reject(new Error('network')));
  await act(async () => { runtime.sockets[0]!.emitClose(1006); });

  await openSocket(runtime, 0);
  // Arrives while the reload's check is out, so the failed load retries.
  await act(async () => { runtime.sockets[0]!.emitMessage(sessionStart(0)); });
  await act(async () => { check.resolve(sessionState('A', 'idle')); });
  await flushPromises();
  // The retry finds no running turn and nothing stored: the gateway started over.
  assert.deepEqual(runtime.messageCalls, ['A', 'A', 'A'], 'mount, reload, retry');
  assertStartedOver(mounted);
  await unmount(mounted.renderer);
});

test('a session_start reporting no messages after a failed load waits for the retry', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountWithHistory(runtime);
  await act(async () => { mounted.context().sendMessage('hello'); });
  runtime.queueMessages('A', () => Promise.reject(new Error('network')));
  await act(async () => { runtime.sockets[0]!.emitClose(1006); });
  await openSocket(runtime, 0);
  await flushPromises();
  assert.ok(mounted.context().messages.some((m) => m.content === 'an earlier answer'));

  // A first turn is running on the gateway: nothing is stored yet. The
  // frame's retry asks for the turn state; until it answers, the transcript
  // stays and no notice shows.
  const retryCheck = new Deferred<SessionStateResponse>();
  runtime.queueStatePlan('A', () => retryCheck.promise);
  await act(async () => { runtime.sockets[0]!.emitMessage(sessionStart(0)); });
  assert.equal(startedOverNotices(mounted).length, 0, 'no notice while the retry asks');
  assert.ok(mounted.context().messages.some((m) => m.content === 'an earlier answer'));

  await act(async () => { retryCheck.resolve(sessionState('A', 'running')); });
  await flushPromises();
  assert.equal(startedOverNotices(mounted).length, 0);
  assert.equal(mounted.context().typing, true);
  await unmount(mounted.renderer);
});

test('a reload in the middle of a turn that ended the conversation keeps only the notice', async () => {
  {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountWithHistory(runtime);
    await act(async () => { mounted.context().sendMessage('one more'); });
    const reload = new Deferred<SessionMessagesResponse>();
    runtime.queueMessages('A', () => reload.promise);
    await act(async () => { runtime.sockets[0]!.emitClose(1001); });
    // The reopen reloads the transcript; the conversation is new before that answers.
    await startSocket(runtime, 0);
    assertStartedOver(mounted);
    await act(async () => { reload.resolve(messagesResponse('A', true, earlier)); });
    await settle();
    assertStartedOver(mounted);
    assert.equal(mounted.context().messages.some((m) => m.content === 'one more'), false);
    assert.equal(mounted.context().sessionPersistence, true);
    await unmount(mounted.renderer);
  }
});

test('a reconnect that resumes the conversation keeps its transcript and loads nothing again', async () => {
  {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountWithHistory(runtime);
    await act(async () => { runtime.sockets[0]!.emitClose(1001); });
    await startSocket(runtime, earlier.length);
    assert.deepEqual(mounted.context().messages.map((m) => m.content), earlier);
    assert.deepEqual(runtime.messageCalls, ['A']);
    await unmount(mounted.renderer);
  }
});

test('a gateway that stores no conversations keeps the local transcript on reconnect', async () => {
  seedLocalTranscript('A');
  const runtime = new FakeSessionRuntime();
  runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', false)));
  const mounted = await mountChat(runtime);
  await startSocket(runtime, 0);
  await act(async () => { runtime.sockets[0]!.emitClose(1006); });
  await startSocket(runtime, 0);
  assert.ok(mounted.context().messages.some((m) => m.content === 'an earlier answer'));
  assert.equal(mounted.context().messages.some((m) => m.notice), false);
  assert.deepEqual(runtime.messageCalls, ['A']);
  await unmount(mounted.renderer);
});

// ---------------------------------------------------------------------------
// One conversation per chat socket (a signed-in account chatting through the
// core): no socket until a message, no history, nothing to resume.
// ---------------------------------------------------------------------------

const coreAdminSession = {
  ...scopedSession,
  admin: true,
  features: { chat: true, operator_pages: true, core_sessions: true },
};

async function withSession<T>(session: typeof scopedSession, run: () => Promise<T>): Promise<T> {
  setOidcSession(session);
  try {
    return await run();
  } finally {
    setOidcSession(null);
  }
}

function conversationStart(id: string): WsMessage {
  return { type: 'session_start', session_id: id, resumed: false, message_count: 0 } as WsMessage;
}

/** Send the first message, open its socket and let the conversation start. */
async function startConversation(
  mounted: MountedChat,
  runtime: FakeSessionRuntime,
  content: string,
  conversationId: string,
): Promise<FakeSocket> {
  const before = runtime.sockets.length;
  await act(async () => { mounted.context().sendMessage(content); });
  assert.equal(runtime.sockets.length, before + 1);
  const socket = runtime.sockets[before]!;
  await act(async () => { socket.emitOpen(); });
  await act(async () => { socket.emitMessage(conversationStart(conversationId)); });
  return socket;
}

async function answer(socket: FakeSocket, text: string): Promise<void> {
  await act(async () => {
    socket.emitMessage({ type: 'done', full_response: text } as WsMessage);
  });
}

const endedNotice = (mounted: MountedChat) =>
  mounted.context().messages.filter((m) => m.notice && m.content.includes('This conversation has ended'));

test('a lost turn result leaves the scoped conversation available', async () => {
  await withSession(scopedSession, async () => {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountChat(runtime, true);
    const socket = await startConversation(mounted, runtime, 'hello', 'chat-1');
    await act(async () => {
      socket.emitMessage({ type: 'error', code: 'TURN_RESULT_LOST', message: 'upstream text' } as WsMessage);
    });
    assert.ok(mounted.context().messages.some((msg) =>
      msg.content.includes('You can continue this conversation.')));
    await act(async () => { mounted.context().sendMessage('follow up'); });
    assert.equal(runtime.sockets.length, 1);
    assert.deepEqual(runtime.messageCalls, []);
    await unmount(mounted.renderer);
  });
});

for (const [label, session] of [['a scoped account', scopedSession], ['an administrator on the core path', coreAdminSession]] as const) {
  test(`${label}: no socket, history or conversation list until the first message`, async () => {
    await withSession(session, async () => {
      const runtime = new FakeSessionRuntime();
      const mounted = await mountChat(runtime, true);
      await settle();
      assert.equal(runtime.sockets.length, 0);
      assert.deepEqual(runtime.messageCalls, []);
      assert.equal(requestedUrls.some((u) => u.includes('/api/sessions')), false);
      assert.equal(
        mounted.renderer.root.findAllByType('button').some((b) => b.props.title === 'Conversations'),
        false,
      );
      // The composer is usable: the first message starts the conversation.
      assert.equal(mounted.context().startsConversationOnSend, true);
      assert.equal(textarea(mounted.renderer).props.disabled, false);
      // Said up front: the conversation ends with the page.
      const note = mounted.renderer.root.findAll((node) =>
        node.type === 'p' && node.props['data-conversation-scope-note'] !== undefined);
      assert.equal(note.length, 1);
      assert.ok(nodeText(note[0]!).includes('This conversation ends when you leave or reload this page, or sign out.'));
      await unmount(mounted.renderer);
    });
  });
}

test('the first message opens one socket, which never reconnects, and goes out once the conversation exists', async () => {
  await withSession(scopedSession, async () => {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountChat(runtime);
    await act(async () => { mounted.context().sendMessage('hello'); });
    // Shown at once; nothing sent before the gateway says the conversation exists.
    assert.ok(mounted.context().messages.some((m) => m.content === 'hello' && m.local));
    assert.equal(runtime.sockets.length, 1);
    const socket = runtime.sockets[0]!;
    assert.equal(socket.autoReconnect, false);
    assert.equal(mounted.context().startsConversationOnSend, false);
    await act(async () => { socket.emitOpen(); });
    assert.deepEqual(socket.sent, []);
    await act(async () => { socket.emitMessage(conversationStart('core-1')); });
    assert.deepEqual(socket.sent, ['hello']);
    assert.equal(mounted.context().typing, true);

    // Stop aborts the conversation by the gateway's id, not the page's.
    await act(async () => { await mounted.context().abortSession(); });
    assert.ok(requestedUrls.includes('POST /api/sessions/core-1/abort'));
    assert.deepEqual(runtime.messageCalls, []);
    await unmount(mounted.renderer);
  });
});

for (const [label, session] of [['a scoped account', scopedSession], ['an administrator on the core path', coreAdminSession]] as const) {
  test(`${label}: transport open cannot send ahead of the pending first message`, async () => {
    await withSession(session, async () => {
      const runtime = new FakeSessionRuntime();
      const mounted = await mountChat(runtime, true);
      const sendButton = () => {
        const button = mounted.renderer.root.findAllByType('button')
          .find((item) => item.props['aria-label'] === 'Send');
        assert.ok(button);
        return button;
      };
      await typeInComposer(mounted.renderer, 'first');
      await act(async () => { sendButton().props.onClick(); });
      const socket = runtime.sockets[0]!;
      // The transport is open, but the initial application frame is delayed.
      await act(async () => { socket.emitOpen(); });
      // Even a draft update and submit handler invoked while disabled must
      // preserve the unsent text instead of sending it ahead or clearing it.
      await typeInComposer(mounted.renderer, 'second draft');
      const disabled = textarea(mounted.renderer).props.disabled;
      const sendDisabled = sendButton().props.disabled;
      await act(async () => { sendButton().props.onClick(); });
      assert.deepEqual({
        disabled,
        sendDisabled,
        sent: socket.sent,
        input: textarea(mounted.renderer).props.value,
        draft: mounted.drafts.get('agent-chat.ops.A'),
      }, {
        disabled: true,
        sendDisabled: true,
        sent: [],
        input: 'second draft',
        draft: 'second draft',
      });
      // Context callers cannot bypass the same pending-message boundary.
      await act(async () => { mounted.context().sendMessage('overtake'); });
      assert.deepEqual(socket.sent, []);
      assert.equal(mounted.context().messages.some((m) => m.content === 'overtake'), false);

      await act(async () => { socket.emitMessage(conversationStart('core-1')); });
      assert.deepEqual(socket.sent, ['first']);
      assert.equal(mounted.context().typing, true);
      assert.equal(textarea(mounted.renderer).props.value, 'second draft');
      await answer(socket, 'first answer');
      assert.equal(sendButton().props.disabled, false);
      await act(async () => { sendButton().props.onClick(); });
      assert.deepEqual(socket.sent, ['first', 'second draft']);
      assert.deepEqual(mounted.context().messages.filter((m) => m.local).map((m) => m.content), ['first', 'second draft']);
      await unmount(mounted.renderer);
    });
  });
}

test('a legacy socket still accepts a hydrated composer message on transport open', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  assert.equal(textarea(mounted.renderer).props.disabled, false);
  await typeInComposer(mounted.renderer, 'legacy first');
  const send = mounted.renderer.root.findAllByType('button')
    .find((button) => button.props['aria-label'] === 'Send');
  assert.ok(send);
  await act(async () => { send.props.onClick(); });
  assert.deepEqual(runtime.sockets[0]!.sent, ['legacy first']);
  await unmount(mounted.renderer);
});

for (const code of [1001, 4410, 4401, 4403, 1006]) {
  test(`a close (${code}) ends the conversation: the transcript stays with a notice, and nothing reconnects`, async () => {
    await withSession(scopedSession, async () => {
      const runtime = new FakeSessionRuntime();
      const mounted = await mountChat(runtime, true);
      const socket = await startConversation(mounted, runtime, 'hello', 'core-1');
      await answer(socket, 'hi there');
      if (code === 4410) {
        await act(async () => {
          socket.emitMessage({
            type: 'error', code: 'CONVERSATION_CLOSED', message: 'This conversation was closed',
          } as WsMessage);
        });
      }
      await act(async () => { socket.emitClose(code); });
      await settle();

      const contents = mounted.context().messages.map((m) => m.content);
      assert.ok(contents.includes('hello'));
      assert.ok(contents.includes('hi there'));
      assert.equal(endedNotice(mounted).length, 1);
      const lastMessage = mounted.context().messages[mounted.context().messages.length - 1];
      assert.equal(lastMessage?.content.includes('This conversation has ended'), true);
      assert.equal(mounted.context().error, null);
      assert.equal(mounted.context().startsConversationOnSend, true);
      assert.equal(runtime.sockets.length, 1);
      assert.equal(socket.connectCalls, 1);
      assert.equal(textarea(mounted.renderer).props.disabled, false);
      await unmount(mounted.renderer);
    });
  });
}

test('after a conversation ends, the next message starts a new one on a new socket', async () => {
  await withSession(scopedSession, async () => {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountChat(runtime);
    const first = await startConversation(mounted, runtime, 'hello', 'core-1');
    await answer(first, 'hi there');
    await act(async () => { first.emitClose(1001); });

    const second = await startConversation(mounted, runtime, 'again', 'core-2');
    assert.deepEqual(second.sent, ['again']);
    assert.deepEqual(first.sent, ['hello']);
    // The ended conversation stays above, marked, with the new one after it.
    const contents = mounted.context().messages.map((m) => m.content);
    const notice = contents.findIndex((c) => c.includes('This conversation has ended'));
    assert.ok(notice > contents.indexOf('hi there'));
    assert.ok(contents.indexOf('again') > notice);
    await act(async () => { await mounted.context().abortSession(); });
    assert.ok(requestedUrls.includes('POST /api/sessions/core-2/abort'));
    await unmount(mounted.renderer);
  });
});

test('a conversation refused at the limit keeps its message, and Retry sends it', async () => {
  await withSession(scopedSession, async () => {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountChat(runtime, true);
    await act(async () => { mounted.context().sendMessage('hello'); });
    const socket = runtime.sockets[0]!;
    await act(async () => {
      socket.emitOpen();
      socket.emitMessage({
        type: 'error',
        code: 'CONVERSATION_LIMIT',
        message: 'This sign-in already has 4 conversations open; close one to start another',
      } as WsMessage);
      socket.emitClose(4409);
    });
    assert.equal(mounted.context().conversationLimited, true);
    assert.deepEqual(socket.sent, []);
    assert.equal(endedNotice(mounted).length, 0);
    // The limit line says it once; no chat bubble repeats it.
    assert.equal(mounted.context().messages.some((m) => m.content.startsWith('[Error]')), false);
    const line = mounted.renderer.root.findAll((node) =>
      node.type === 'div' && node.props['data-conversation-limit'] !== undefined);
    assert.equal(line.length, 1);
    assert.ok(nodeText(line[0]!).includes('All your conversations are open in other tabs or panes.'));

    const retry = line[0]!.findAllByType('button').find((b) => nodeText(b) === 'Retry');
    assert.ok(retry);
    await act(async () => { retry.props.onClick(); });
    assert.equal(socket.connectCalls, 2);
    await act(async () => { socket.emitOpen(); });
    assert.equal(textarea(mounted.renderer).props.disabled, true);
    await act(async () => { mounted.context().sendMessage('overtake retry'); });
    assert.deepEqual(socket.sent, []);
    await act(async () => { socket.emitMessage(conversationStart('core-1')); });
    assert.deepEqual(socket.sent, ['hello']);
    assert.equal(mounted.context().conversationLimited, false);
    await unmount(mounted.renderer);
  });
});

for (const code of [1006, 1001, 4410]) {
  test(`a close (${code}) before the conversation starts gives the message back to the composer`, async () => {
    await withSession(scopedSession, async () => {
      const runtime = new FakeSessionRuntime();
      const mounted = await mountChat(runtime, true);
      await typeInComposer(mounted.renderer, 'hello');
      const send = mounted.renderer.root.findAllByType('button')
        .find((button) => button.props['aria-label'] === 'Send');
      assert.ok(send);
      await act(async () => { send.props.onClick(); });
      assert.equal(textarea(mounted.renderer).props.value, '');
      const socket = runtime.sockets[0]!;
      await act(async () => { socket.emitOpen(); });
      await act(async () => { socket.emitClose(code); });
      await settle();

      // Never sent, so not shown as sent: it is back in the composer.
      assert.deepEqual(socket.sent, []);
      assert.equal(mounted.context().messages.some((m) => m.content === 'hello'), false);
      assert.equal(endedNotice(mounted).length, 0);
      assert.equal(textarea(mounted.renderer).props.value, 'hello');
      assert.equal(mounted.context().error, 'Failed to send message. Please try again.');
      assert.equal(mounted.context().startsConversationOnSend, true);
      assert.equal(socket.connectCalls, 1);

      // Sending it again starts a conversation on a new socket.
      const again = mounted.renderer.root.findAllByType('button')
        .find((button) => button.props['aria-label'] === 'Send');
      assert.ok(again);
      await act(async () => { again.props.onClick(); });
      assert.equal(runtime.sockets.length, 2);
      const second = runtime.sockets[1]!;
      await act(async () => { second.emitOpen(); });
      await act(async () => { second.emitMessage(conversationStart('core-1')); });
      assert.deepEqual(second.sent, ['hello']);
      assert.equal(mounted.context().error, null);
      await unmount(mounted.renderer);
    });
  });
}

test('a socket already closing when its conversation start is handled gives the message back', async () => {
  await withSession(scopedSession, async () => {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountChat(runtime, true);
    await typeInComposer(mounted.renderer, 'hello');
    const send = mounted.renderer.root.findAllByType('button')
      .find((button) => button.props['aria-label'] === 'Send');
    assert.ok(send);
    await act(async () => { send.props.onClick(); });
    const socket = runtime.sockets[0]!;
    await act(async () => { socket.emitOpen(); });
    // The gateway's close is already in behind the queued start, so the
    // start's send throws, and the close is delivered after it.
    await act(async () => {
      socket.beginClosing();
      socket.emitMessage(conversationStart('core-1'));
    });
    assert.deepEqual(socket.sent, []);
    assert.equal(mounted.context().typing, false);
    await act(async () => { socket.emitClose(1006); });
    await settle();

    // Never sent, so not shown as sent: it is back in the composer.
    assert.equal(mounted.context().messages.some((m) => m.content === 'hello'), false);
    assert.equal(endedNotice(mounted).length, 0);
    assert.equal(textarea(mounted.renderer).props.value, 'hello');
    assert.equal(mounted.context().error, 'Failed to send message. Please try again.');
    assert.equal(mounted.context().startsConversationOnSend, true);
    await unmount(mounted.renderer);
  });
});

test('a new conversation closes this one, clears the page, and deletes nothing', async () => {
  await withSession(scopedSession, async () => {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountChat(runtime);
    const socket = await startConversation(mounted, runtime, 'hello', 'core-1');
    await answer(socket, 'hi there');
    let started = false;
    await act(async () => { started = mounted.context().startNewSession(); });
    await settle();
    assert.equal(started, true);
    assert.deepEqual(mounted.context().messages, []);
    assert.equal(socket.disconnectCalls > 0, true);
    assert.equal(runtime.sockets.length, 1);
    assert.equal(mounted.context().startsConversationOnSend, true);
    assert.deepEqual(runtime.deleteCalls, []);
    assert.equal(requestedUrls.some((u) => u.startsWith('DELETE')), false);
    // The next message starts the next conversation.
    const next = await startConversation(mounted, runtime, 'fresh', 'core-2');
    assert.notEqual(next.sessionId, socket.sessionId);
    assert.notEqual(socket.sessionId, mounted.context().sessionId);
    assert.equal(runtime.sockets.length, 2);
    await unmount(mounted.renderer);
  });
});

test('scoped ACP Clear waits for the active conversation to close before discarding it', async () => {
  await withSession(scopedSession, async () => {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountChat(runtime);
    const socket = await startConversation(mounted, runtime, 'running work', 'acp-1');
    const close = new Deferred<void>();
    let closeCalls = 0;
    socket.closeSession = () => {
      closeCalls += 1;
      return close.promise;
    };
    try {
      await act(async () => { mounted.context().clearAllMessages(); });
      await act(async () => {
        mounted.context().clearAllMessages();
        mounted.context().sendMessage('too early');
      });
      assert.equal(closeCalls, 1);
      assert.equal(socket.disconnectCalls, 0);
      assert.deepEqual(socket.sent, ['running work']);
      assert.equal(mounted.context().startsConversationOnSend, false);
      assert.equal(mounted.context().messages[0]?.content, 'running work');

      await act(async () => { close.resolve(); });
      await settle();
      assert.ok(socket.disconnectCalls > 0);
      assert.deepEqual(mounted.context().messages, []);
      assert.deepEqual(runtime.deleteCalls, []);
      const next = await startConversation(mounted, runtime, 'fresh', 'acp-2');
      assert.notEqual(next.sessionId, socket.sessionId);
    } finally {
      await unmount(mounted.renderer);
    }
  });
});

test('a scoped chat never shows or keeps a local transcript copy', async () => {
  seedLocalTranscript('A');
  await withSession(scopedSession, async () => {
    const runtime = new FakeSessionRuntime();
    const mounted = await mountChat(runtime);
    await settle();
    assert.equal(mounted.context().messages.some((m) => m.content === 'an earlier answer'), false);
    storage.clear();
    const socket = await startConversation(mounted, runtime, 'hello', 'core-1');
    await answer(socket, 'hi there');
    await settle();
    assert.ok(mounted.context().messages.some((m) => m.content === 'hi there'));
    assert.deepEqual(loadChatHistory('A'), []);
    await unmount(mounted.renderer);
  });
});

// The live Thinking box's `open` prop: controlled by the stream by default,
// handed to the reader (`undefined`) when "Keep thinking collapsed" is on.
const thinkingBoxCases = [
  { keepCollapsed: false, label: 'follows the stream', whileThinking: true, afterChunk: false },
  { keepCollapsed: true, label: 'is left to the reader', whileThinking: undefined, afterChunk: undefined },
];
for (const { keepCollapsed, label, whileThinking, afterChunk } of thinkingBoxCases) {
  test(`live Thinking box ${label} (keep collapsed ${keepCollapsed ? 'on' : 'off'})`, async () => {
    const runtime = new FakeSessionRuntime();
    runtime.queueMessages('A', () => Promise.resolve(messagesResponse('A', true, ['earlier'])));
    const mounted = await mountChat(runtime, true);
    await openSocket(runtime, 0);
    await settle();

    const toggle = () => mounted.renderer.root.findAllByType('button')
      .find((button) => nodeText(button).includes('Keep thinking collapsed'));
    assert.equal(toggle()?.props['aria-pressed'], false);
    assert.equal(toggle()!.findAllByType(Check).length, 0);
    if (keepCollapsed) {
      await act(async () => { toggle()!.props.onClick(); });
      assert.equal(toggle()?.props['aria-pressed'], true);
      assert.equal(storage.getItem('zeroclaw_keep_thinking_collapsed'), '1');
      // The non-colour cue for the pressed state.
      assert.equal(toggle()!.findAllByType(Check).length, 1);
    }

    const liveOpen = () => {
      const boxes = mounted.renderer.root.findAllByType('details');
      assert.equal(boxes.length, 1);
      return boxes[0]!.props.open;
    };
    await act(async () => {
      runtime.sockets[0]!.emitMessage({ type: 'thinking', content: 'weighing it up' });
    });
    assert.equal(liveOpen(), whileThinking);
    await act(async () => {
      runtime.sockets[0]!.emitMessage({ type: 'chunk', content: 'The answer' });
    });
    assert.equal(liveOpen(), afterChunk);
    await unmount(mounted.renderer);
  });
}

// The model button is the header button with `aria-expanded` and no title
// (the conversation picker's trigger has one).
function isModelButton(props: Record<string, unknown>): boolean {
  return 'aria-expanded' in props && props.title === undefined;
}

function modelButtonIn(renderer: ReactTestRenderer): ReactTestInstance | undefined {
  return renderer.root.findAllByType('button').find((button) => isModelButton(button.props));
}

test('Escape closes the model menu and returns focus to its button', async () => {
  configListEntries = [
    { path: 'providers.models.openai.fast.model' },
    { path: 'providers.models.openai.smart.model' },
  ];
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();

  const modelButton = () => modelButtonIn(mounted.renderer);
  assert.ok(modelButton());
  assert.equal(modelButton()!.props['aria-expanded'], false);

  await act(async () => { modelButton()!.props.onClick(); });
  assert.equal(modelButton()!.props['aria-expanded'], true);
  const menuId = modelButton()!.props['aria-controls'];
  assert.equal(typeof menuId, 'string');
  const menus = () => mounted.renderer.root.findAllByProps({ id: menuId });
  assert.equal(menus().length, 1);

  // Another key, an Escape another handler already took, or one that ends an
  // IME composition leaves the menu open.
  for (const event of [
    { key: 'Tab' },
    { key: 'Escape', defaultPrevented: true },
    { key: 'Escape', isComposing: true },
  ]) {
    await act(async () => { dispatchDocumentEvent('keydown', event); });
    assert.equal(menus().length, 1);
  }

  lastFocused = null;
  await act(async () => { dispatchDocumentEvent('keydown', { key: 'Escape' }); });
  assert.equal(menus().length, 0);
  assert.equal(modelButton()!.props['aria-expanded'], false);
  assert.equal(modelButton()!.props['aria-controls'], undefined);
  // Focus was nowhere, so it went back to the model button.
  assert.equal(focusedNode()?.type, 'button');
  assert.ok(isModelButton(focusedNode()?.props ?? {}));

  // With focus elsewhere (the composer, say), Escape still closes the menu
  // but leaves focus where it is.
  await act(async () => { modelButton()!.props.onClick(); });
  assert.equal(modelButton()!.props['aria-expanded'], true);
  fakeDocument.activeElement = { type: 'textarea' };
  lastFocused = null;
  await act(async () => { dispatchDocumentEvent('keydown', { key: 'Escape' }); });
  assert.equal(modelButton()!.props['aria-expanded'], false);
  assert.ok(focusedNode() === null, 'Escape moved focus away from the composer');

  // With focus on a menu item, Escape returns it to the model button.
  await act(async () => { modelButton()!.props.onClick(); });
  const menuItem = { type: 'button' };
  containedNodes.add(menuItem);
  fakeDocument.activeElement = menuItem;
  lastFocused = null;
  await act(async () => { dispatchDocumentEvent('keydown', { key: 'Escape' }); });
  assert.equal(modelButton()!.props['aria-expanded'], false);
  assert.ok(isModelButton(focusedNode()?.props ?? {}), 'focus did not return to the model button');
  await unmount(mounted.renderer);
});

test('Escape in the composer closes the command hint, not the model menu', async () => {
  configListEntries = [
    { path: 'providers.models.openai.fast.model' },
    { path: 'providers.models.openai.smart.model' },
  ];
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();

  const modelButton = () => modelButtonIn(mounted.renderer);
  await act(async () => { modelButton()!.props.onClick(); });
  assert.equal(modelButton()!.props['aria-expanded'], true);

  // The command hint's rows are the buttons that apply a command on mousedown.
  const hintRows = () => mounted.renderer.root.findAll((node) =>
    node.type === 'button' && typeof node.props.onMouseDown === 'function');
  await typeInComposer(mounted.renderer, '/');
  assert.ok(hintRows().length > 0, 'the command hint did not open');

  // The browser runs the textarea's React handler first, then document
  // listeners with whatever it did to the event.
  let prevented = false;
  await act(async () => {
    textarea(mounted.renderer).props.onKeyDown({
      key: 'Escape',
      shiftKey: false,
      nativeEvent: { isComposing: false },
      preventDefault: () => { prevented = true; },
    });
    dispatchDocumentEvent('keydown', { key: 'Escape', defaultPrevented: prevented });
  });
  assert.equal(prevented, true);
  assert.equal(hintRows().length, 0);
  assert.equal(modelButton()!.props['aria-expanded'], true);
  await unmount(mounted.renderer);
});

// The live bubble renders the stream verbatim with `whitespace-pre-wrap`, and
// a model can stream blank lines — or nothing but blank lines — around a tool
// call. None of that may reach the bubble.
test('whitespace streamed around a tool call never renders as blank lines', async () => {
  const runtime = new FakeSessionRuntime();
  const mounted = await mountChat(runtime, true);
  await openSocket(runtime, 0);
  await settle();

  const streamedParagraphs = () => mounted.renderer.root
    .findAllByType('p')
    .filter((paragraph) => String(paragraph.props.className ?? '').includes('whitespace-pre-wrap'))
    .map(nodeText);

  await act(async () => {
    runtime.sockets[0]!.emitMessage({ type: 'chunk', content: '\n\n' });
  });
  assert.deepEqual(streamedParagraphs(), []);

  await act(async () => {
    runtime.sockets[0]!.emitMessage({ type: 'tool_call', id: 'call-1', name: 'web_search', args: { query: 'x' } } as WsMessage);
    runtime.sockets[0]!.emitMessage({ type: 'chunk', content: '\n\n' });
  });
  assert.deepEqual(streamedParagraphs(), []);

  await act(async () => {
    runtime.sockets[0]!.emitMessage({ type: 'chunk', content: 'Latest is 1.2.3.' });
  });
  assert.deepEqual(streamedParagraphs(), ['Latest is 1.2.3.']);
  await unmount(mounted.renderer);
});
