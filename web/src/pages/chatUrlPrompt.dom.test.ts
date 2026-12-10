import assert from 'node:assert/strict';
import test from 'node:test';
import React, { act, createElement } from 'react';
import { Window } from 'happy-dom';
import type { AgentSessionRuntime, SessionSocket } from '../contexts/AgentContext.tsx';
import type { WsMessage } from '../types/api.ts';

// Mount the real chat page with a prompt from the page URL and a fake speech
// recognizer: the prompt fills the box, and neither the page nor dictation's
// silence timeout sends it. Only the operator's Enter does.
const dom = new Window({ url: 'https://zc.example/agent/ops' });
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
  isSecureContext: true,
  SpeechRecognition: FakeRecognition,
  speechSynthesis: Object.assign(new EventTarget(), { getVoices: () => [], cancel() {}, speak() {} }),
});

globalThis.fetch = async (input) => {
  const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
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
  else if (url.endsWith('/api/sessions')) body = { sessions: [] };
  else return new Response('{"error":"not found"}', { status: 404 });
  return new Response(JSON.stringify(body), { headers: { 'content-type': 'application/json' } });
};


const { createRoot } = await import('react-dom/client');
const { MemoryRouter } = await import('react-router-dom');
const { AgentProvider, useAgent } = await import('../contexts/AgentContext.tsx');
const { AgentChatInner } = await import('./AgentChat.tsx');
const { DraftContext } = await import('../hooks/useDraft.ts');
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

/** Let pending promises and the renders they cause finish. */
async function settle() {
  for (let i = 0; i < 20; i++) await act(async () => { await Promise.resolve(); });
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
  // The workspace hands the prompt over once; StrictMode below runs the
  // pane's effects twice, so a second take must get nothing.
  let taken = false;
  const takeUrlPrompt = prompt === null ? undefined : () => {
    if (taken) return null;
    taken = true;
    return prompt;
  };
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
          createElement(AgentChatInner, { agentAlias: 'ops', takeUrlPrompt })),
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
    /** Dictate `words`, then stay silent past the configured timeout. */
    async dictateThenPause(context: test.TestContext, words: string) {
      const mic = container.querySelector(`button[aria-label="${t('voice.microphone')}"]`);
      assert.ok(mic, 'dictation is offered');
      context.mock.timers.enable({ apis: ['setTimeout'] });
      try {
        await act(async () => { (mic as unknown as HTMLButtonElement).click(); });
        await settle();
        assert.ok(capture, 'the microphone starts the recognizer');
        await act(async () => {
          capture!.onresult?.({ resultIndex: 0, results: [{ isFinal: true, 0: { transcript: words } }] });
          capture!.onspeechend?.();
        });
        await act(async () => { context.mock.timers.tick(15_000); });
        await settle();
      } finally {
        context.mock.timers.reset();
      }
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
    async pressEnter() {
      await act(async () => {
        box().dispatchEvent(new KeyboardEvent('keydown', { key: 'Enter', bubbles: true }) as unknown as Event);
      });
      await settle();
    },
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
