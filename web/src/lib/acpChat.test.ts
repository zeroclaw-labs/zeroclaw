import assert from 'node:assert/strict';
import test from 'node:test';
import { Window } from 'happy-dom';
import type { WsMessage } from '@/types/api';

const domWindow = new Window({ url: 'http://localhost' });
Object.assign(globalThis, {
  window: domWindow,
  localStorage: domWindow.localStorage,
  Event: domWindow.Event,
  CustomEvent: domWindow.CustomEvent,
});

const {
  AcpChatSocket,
  acpNotificationToWsMessage,
  acpPermissionToWsMessage,
  acpPromptResultToWsMessage,
  acpSessionUpdateToWsMessage,
} = await import('./acpChat.ts');

test('ACP content and tool updates feed the existing chat reducer', () => {
  assert.deepEqual(acpSessionUpdateToWsMessage({
    update: {
      sessionUpdate: 'agent_message_chunk',
      content: { type: 'text', text: 'hello' },
    },
  }), { type: 'chunk', content: 'hello' });
  assert.deepEqual(acpSessionUpdateToWsMessage({
    update: {
      sessionUpdate: 'agent_thought_chunk',
      content: { type: 'text', text: 'reasoning' },
    },
  }), { type: 'thinking', content: 'reasoning' });
  assert.deepEqual(acpSessionUpdateToWsMessage({
    update: {
      sessionUpdate: 'tool_call',
      toolCallId: 'call-1',
      name: 'shell',
      rawInput: { command: 'pwd' },
    },
  }), {
    type: 'tool_call', id: 'call-1', name: 'shell', args: { command: 'pwd' },
  });
  assert.deepEqual(acpSessionUpdateToWsMessage({
    update: {
      sessionUpdate: 'tool_call_update',
      toolCallId: 'call-1',
      name: 'shell',
      rawOutput: '/workspace',
    },
  }), {
    type: 'tool_result', id: 'call-1', name: 'shell', output: '/workspace',
  });
});

test('ACP title notifications refresh the picker without carrying title text', () => {
  assert.deepEqual(acpNotificationToWsMessage({
    jsonrpc: '2.0',
    method: '_zeroclaw/session/title',
    params: { sessionId: 'new-chat' },
  }), { type: 'session_title', session_id: 'new-chat' });
});

test('ACP custom notifications preserve trim and safeguard display fields', () => {
  assert.deepEqual(acpNotificationToWsMessage({
    jsonrpc: '2.0',
    method: '_zeroclaw/history_trimmed',
    params: {
      droppedMessages: 4,
      droppedTurns: 2,
      keptTurns: 3,
      reason: 'token_budget',
      tokenBudget: 8000,
      tokensBefore: 9000,
      tokensAfter: 7000,
      tokensAfterSource: 'calibrated',
      unsatisfiableFloor: false,
    },
  }), {
    type: 'history_trimmed',
    dropped_messages: 4,
    dropped_turns: 2,
    kept_turns: 3,
    reason: 'token_budget',
    token_budget: 8000,
    tokens_before: 9000,
    tokens_after: 7000,
    tokens_before_source: undefined,
    tokens_after_source: 'calibrated',
    unsatisfiable_floor: false,
  });
  assert.deepEqual(acpNotificationToWsMessage({
    jsonrpc: '2.0',
    method: '_zeroclaw/safeguard_fallback',
    params: {
      fallbackKind: 'client_server',
      requestedModel: 'requested',
      servedModel: 'served',
    },
  }), {
    type: 'safeguard_fallback',
    fallback_kind: 'client_server',
    requested_model: 'requested',
    served_model: 'served',
  });
});

test('ACP terminal metadata maps to context and usage without losing null usage', () => {
  assert.deepEqual(acpPromptResultToWsMessage({
    content: 'done',
    stopReason: 'end_turn',
    _meta: {
      zeroclaw: {
        inputTokens: 10,
        outputTokens: 4,
        maxContextTokens: 7000,
        modelContextWindow: 8000,
        lastInputTokens: null,
        contextInputTokens: 6500,
        contextInputTokensSource: 'calibrated',
      },
    },
  }), {
    type: 'done',
    content: 'done',
    full_response: 'done',
    input_tokens: 10,
    output_tokens: 4,
    max_context_tokens: 7000,
    model_context_window: 8000,
    context_input_tokens: 6500,
    context_input_tokens_source: 'calibrated',
    last_input_tokens: null,
  });
});

test('ACP prompt results carry Codex usage availability only as a boolean', () => {
  const done = (zeroclaw: Record<string, unknown>) => acpPromptResultToWsMessage({
    content: 'done', stopReason: 'end_turn', _meta: { zeroclaw },
  });
  assert.equal(done({ codexUsageAvailable: true }).codex_usage_available, true);
  assert.equal(done({ codexUsageAvailable: false }).codex_usage_available, false);
  assert.equal('codex_usage_available' in done({}), false);
  assert.equal('codex_usage_available' in done({ codexUsageAvailable: 'true' }), false);
});

test('ACP prompt results carry the active route only when well formed', () => {
  const done = (zeroclaw: Record<string, unknown>) => acpPromptResultToWsMessage({
    content: 'done', stopReason: 'end_turn', _meta: { zeroclaw },
  });
  const route = {
    primaryProviderRef: 'openai.codex', primaryModel: 'codex-test', promptRouted: false,
  };
  assert.deepEqual(done({ activeRoute: route }).active_route, {
    primary_provider_ref: 'openai.codex', primary_model: 'codex-test', prompt_routed: false,
  });
  assert.deepEqual(
    done({ activeRoute: { primaryProviderRef: null, primaryModel: null, promptRouted: true } })
      .active_route,
    { primary_provider_ref: null, primary_model: null, prompt_routed: true },
  );
  assert.equal('active_route' in done({}), false);
  for (const activeRoute of [
    null,
    'openai.codex',
    [],
    {},
    { ...route, primaryProviderRef: 7 },
    { ...route, primaryModel: undefined },
    { ...route, promptRouted: 'false' },
  ]) {
    assert.equal('active_route' in done({ activeRoute }), false, JSON.stringify(activeRoute));
  }
});

const promptDone = (zeroclaw: Record<string, unknown>) => acpPromptResultToWsMessage({
  content: 'done', stopReason: 'end_turn', _meta: { zeroclaw },
});

const usageEntry = {
  providerRef: 'openai.codex', model: 'codex-test',
  inputTokens: 120, outputTokens: 30, cachedInputTokens: 80, costUsd: 0,
};

test('ACP prompt results carry turn serving identity and per-provider usage', () => {
  const done = promptDone({
    provider: 'openai.codex',
    providerRef: 'gemini.helium',
    model: 'gemini-helium',
    lastServingProviderRef: 'gemini.helium',
    lastServingModel: 'gemini-helium',
    usageByProvider: [
      usageEntry,
      {
        providerRef: 'gemini.helium', model: 'gemini-helium',
        inputTokens: 10, outputTokens: 5, cachedInputTokens: 0, costUsd: 0.25,
      },
    ],
  });
  assert.equal(done.provider, 'openai.codex');
  assert.equal(done.provider_ref, 'gemini.helium');
  assert.equal(done.model, 'gemini-helium');
  assert.equal(done.last_serving_provider_ref, 'gemini.helium');
  assert.equal(done.last_serving_model, 'gemini-helium');
  assert.deepEqual(done.usage_by_provider, [
    {
      provider_ref: 'openai.codex', model: 'codex-test',
      input_tokens: 120, output_tokens: 30, cached_input_tokens: 80, cost_usd: 0,
    },
    {
      provider_ref: 'gemini.helium', model: 'gemini-helium',
      input_tokens: 10, output_tokens: 5, cached_input_tokens: 0, cost_usd: 0.25,
    },
  ]);
});

test('ACP prompt results keep a null serving route distinct from an omitted one', () => {
  for (const value of [null, 7]) {
    const done = promptDone({ lastServingProviderRef: value, lastServingModel: value });
    assert.equal(done.last_serving_provider_ref, null);
    assert.equal(done.last_serving_model, null);
  }
  const omitted = promptDone({});
  assert.equal('last_serving_provider_ref' in omitted, false);
  assert.equal('last_serving_model' in omitted, false);
});

test('ACP prompt results drop the whole usage list when any part is malformed', () => {
  const { model: _model, ...missingModel } = usageEntry;
  for (const usageByProvider of [
    undefined,
    null,
    'openai.codex',
    usageEntry,
    [null],
    [[]],
    [missingModel],
    [{ ...usageEntry, providerRef: 7 }],
    [{ ...usageEntry, inputTokens: '120' }],
    [{ ...usageEntry, outputTokens: Number.NaN }],
    [{ ...usageEntry, cachedInputTokens: Number.POSITIVE_INFINITY }],
    [{ ...usageEntry, costUsd: null }],
    [usageEntry, { ...usageEntry, costUsd: Number.NEGATIVE_INFINITY }, usageEntry],
  ]) {
    const done = promptDone({ model: 'codex-test', inputTokens: 120, usageByProvider });
    assert.equal('usage_by_provider' in done, false, String(JSON.stringify(usageByProvider)));
    assert.equal(done.model, 'codex-test');
    assert.equal(done.input_tokens, 120);
  }
});

test('ACP prompt results omit mistyped turn identity fields', () => {
  for (const value of [null, 7, {}, ['openai.codex']]) {
    const done = promptDone({ provider: value, providerRef: value, model: value });
    assert.equal('provider' in done, false);
    assert.equal('provider_ref' in done, false);
    assert.equal('model' in done, false);
  }
});

test('permission requests count down to the server deadline across replay', () => {
  const issued = 1_800_000_000_000;
  const request = {
    jsonrpc: '2.0' as const,
    id: 'permission-1',
    method: 'session/request_permission',
    params: { _meta: { zeroclaw: { expiresAtUnixMs: issued + 3_600_000 } } },
  };
  assert.equal(acpPermissionToWsMessage(request, issued).timeout_secs, 3600);
  assert.equal(acpPermissionToWsMessage(request, issued + 300_000).timeout_secs, 3300);
  assert.equal(acpPermissionToWsMessage(request, issued + 4_000_000).timeout_secs, 0);
});

test('only an offered and permitted ACP option enables persistent approval', () => {
  const permission = (ids: string[], allow_always?: boolean) => acpPermissionToWsMessage({
    jsonrpc: '2.0',
    id: 'approval',
    method: 'session/request_permission',
    params: { options: ids.map((optionId) => ({ optionId })), allow_always },
  }, Date.now());
  assert.equal(permission(['allow-once', 'reject-once']).allow_always, false);
  assert.equal(permission(['allow-once', 'allow-always']).allow_always, true);
  assert.equal(permission(['allow-once', 'allow-always'], false).allow_always, false);
});

test('ACP reconnect requests the turn cursor and keeps a single tool card', async (t) => {
  const sockets: TestSocket[] = [];
  class TestSocket {
    static CONNECTING = 0;
    static OPEN = 1;
    readyState = TestSocket.CONNECTING;
    onopen?: () => void;
    onclose?: (event: { code: number }) => void;
    onmessage?: (event: { data: string }) => void;
    readonly sent: Array<{ id: string | number; method: string; params: unknown }> = [];

    constructor(readonly url: string) { sockets.push(this); }
    open() {
      this.readyState = TestSocket.OPEN;
      this.onopen?.();
    }
    close() {
      this.readyState = 3;
      this.onclose?.({ code: 1006 });
    }
    send(json: string) { this.sent.push(JSON.parse(json)); }
    receive(frame: object) { this.onmessage?.({ data: JSON.stringify({ jsonrpc: '2.0', ...frame }) }); }
    reply(method: string, result: object) {
      const request = this.sent.find((frame) => frame.method === method);
      assert.ok(request, method);
      this.receive({ id: request.id, result });
      return request.params;
    }
  }
  const original = Object.getOwnPropertyDescriptor(globalThis, 'WebSocket');
  Object.defineProperty(globalThis, 'WebSocket', { configurable: true, value: TestSocket });
  t.after(() => {
    if (original) Object.defineProperty(globalThis, 'WebSocket', original);
    else Reflect.deleteProperty(globalThis, 'WebSocket');
  });

  const chat = new AcpChatSocket({ agentAlias: 'test', sessionId: 'conversation', autoReconnect: false });
  const updates: WsMessage[] = [];
  chat.onMessage = (message) => updates.push(message);
  t.after(() => chat.disconnect());

  async function connect(turnId: string) {
    chat.connect();
    const socket = sockets[sockets.length - 1];
    assert.ok(socket);
    assert.equal(new URL(socket.url).searchParams.get('resumeSession'), 'conversation');
    socket.open();
    socket.reply('initialize', { protocolVersion: 1 });
    await Promise.resolve();
    socket.reply('session/resume', { messageCount: 1 });
    await Promise.resolve();
    const cursor = socket.reply('_zeroclaw/session/reattach', { inFlight: true, turnId });
    await Promise.resolve();
    return { socket, cursor };
  }

  const first = await connect('turn-one');
  await t.test('forbidden steering refuses the follow-up without ending the active turn', async () => {
    chat.sendMessage('follow up', { scope: 'conversation', provider: 'openai.next' });
    const steer = first.socket.sent[first.socket.sent.length - 1]!;
    assert.deepEqual(steer.params, { sessionId: 'conversation', content: 'follow up' });
    assert.equal(steer.method, '_zeroclaw/session/steer');
    first.socket.receive({
      id: steer.id, error: { code: -32012, message: 'Scoped chat does not support steering' },
    });
    await Promise.resolve();
    assert.equal(updates[updates.length - 1]?.code, 'CAPABILITY_MISSING');
  });
  const toolCall = {
    method: 'session/update',
    params: {
      sessionId: 'conversation',
      update: { sessionUpdate: 'tool_call', toolCallId: 'tool', title: 'test' },
      _meta: { zeroclawTurn: { sessionId: 'conversation', turnId: 'turn-one', seq: 3 } },
    },
  };
  first.socket.receive(toolCall);
  first.socket.close();

  const second = await connect('turn-one');
  assert.deepEqual(second.cursor, {
    sessionId: 'conversation', turnId: 'turn-one', afterSeq: 3, activeOnly: false, acceptPartial: true,
  });
  second.socket.receive(toolCall);
  second.socket.receive({
    ...toolCall,
    params: {
      ...toolCall.params,
      update: { ...toolCall.params.update, sessionUpdate: 'tool_call_update', body: 'done' },
      _meta: { zeroclawTurn: { sessionId: 'conversation', turnId: 'turn-one', seq: 4 } },
    },
  });
  assert.deepEqual(updates.filter((message) => message.type.startsWith('tool_')).map((message) => message.type),
    ['tool_call', 'tool_result']);

  assert.equal(updates.filter((message) => message.type === 'turn_reset').length, 0);
  second.socket.close();
  const third = await connect('turn-two');
  assert.equal(updates.filter((message) => message.type === 'turn_reset').length, 1);
  third.socket.receive({
    ...toolCall,
    params: {
      ...toolCall.params,
      _meta: { zeroclawTurn: { sessionId: 'conversation', turnId: 'turn-two', seq: 1 } },
    },
  });
  assert.equal(updates.filter((message) => message.type === 'tool_call').length, 2);

  for (const [seq, persisted] of [[2, true], [3, false]] as const) {
    third.socket.receive({
      method: '_zeroclaw/turn_complete',
      params: {
        sessionId: 'conversation',
        result: {
          content: 'answer',
          stopReason: 'end_turn',
          _meta: { zeroclaw: { transcriptPersisted: persisted } },
        },
        _meta: { zeroclawTurn: { sessionId: 'conversation', turnId: 'turn-two', seq } },
      },
    });
    assert.equal(updates[updates.length - 1]?.replayed_completion, persisted);
  }

  third.socket.receive({
    method: '_zeroclaw/turn_complete',
    params: {
      sessionId: 'conversation',
      error: { code: -32603, message: 'Upstream interrupted' },
      _meta: { zeroclawTurn: { sessionId: 'conversation', turnId: 'turn-two', seq: 4 } },
    },
  });
  assert.deepEqual(updates[updates.length - 1], {
    type: 'error', code: 'PROVIDER_ERROR', message: 'Upstream interrupted', replayed_completion: true,
  });

  let closed = false;
  const close = chat.closeSession().then(() => { closed = true; });
  assert.equal(closed, false);
  assert.deepEqual(third.socket.reply('session/close', {}), { sessionId: 'conversation' });
  await close;
  assert.equal(closed, true);
  const closeAgain = chat.closeSession();
  const retry = third.socket.sent[third.socket.sent.length - 1];
  assert.equal(retry?.method, 'session/close');
  third.socket.receive({ id: retry.id, error: { code: -32000, message: 'Session not found' } });
  await closeAgain;

  await t.test('fresh idle reattachment requests a transcript refresh before opening', async (t) => {
    const fresh = new AcpChatSocket({ agentAlias: 'test', sessionId: 'conversation', autoReconnect: false });
    t.after(() => fresh.disconnect());
    const events: string[] = [];
    fresh.onMessage = (message) => events.push(message.type);
    fresh.onOpen = () => events.push('open');
    fresh.connect();
    const socket = sockets[sockets.length - 1]!;
    socket.open();
    socket.reply('initialize', { protocolVersion: 1 });
    await Promise.resolve();
    socket.reply('session/resume', { messageCount: 2 });
    await Promise.resolve();
    socket.reply('_zeroclaw/session/reattach', { inFlight: false, replayed: 0 });
    await Promise.resolve();
    assert.deepEqual(events, ['turn_reset', 'open', 'session_start']);
  });

  await t.test('busy adoption restores the picker without inventing a serving route', async (t) => {
    for (const inFlight of [true, false]) {
      const resumed = new AcpChatSocket({ agentAlias: 'test', sessionId: 'pinned', autoReconnect: false });
      t.after(() => resumed.disconnect());
      const events: WsMessage[] = [];
      resumed.onMessage = (message) => events.push(message);
      resumed.connect();
      const socket = sockets[sockets.length - 1]!;
      socket.open();
      socket.reply('initialize', { protocolVersion: 1 });
      await Promise.resolve();
      socket.reply('session/resume', { _meta: { zeroclaw: { agentDefaultProvider: 'custom.live' } } });
      await Promise.resolve();
      socket.reply('_zeroclaw/session/reattach', { inFlight });
      await Promise.resolve();
      const start = events.find((event) => event.type === 'session_start');
      assert.equal(start?.agent_default_provider, 'custom.live');
      assert.equal(start?.active_route, undefined);
      if (inFlight) {
        socket.receive({
          method: '_zeroclaw/turn_complete',
          params: { sessionId: 'pinned', error: { message: 'missing', data: { code: 'MODEL_SELECTION_REJECTED' } } },
        });
        assert.equal(events[events.length - 1]?.code, 'MODEL_SELECTION_REJECTED');
        assert.equal(events[events.length - 1]?.replayed_completion, false);
      }
      const selection = { scope: 'conversation' as const, provider: 'custom.other' };
      resumed.sendMessage('continue', selection);
      assert.deepEqual(socket.reply('session/prompt', { content: 'resumed', stopReason: 'end_turn' }), {
        sessionId: 'pinned', prompt: 'continue', _meta: { zeroclaw: { modelSelection: selection } },
      });
      await Promise.resolve();
    }
  });

  await t.test('Codex usage availability reaches session_start and replayed completion', async (t) => {
    async function open(method: 'session/new' | 'session/resume', zeroclaw?: Record<string, unknown>) {
      const usage = new AcpChatSocket({ agentAlias: 'test', sessionId: 'flagged', autoReconnect: false });
      t.after(() => usage.disconnect());
      const events: WsMessage[] = [];
      usage.onMessage = (message) => events.push(message);
      usage.connect();
      const socket = sockets[sockets.length - 1]!;
      socket.open();
      socket.reply('initialize', { protocolVersion: 1 });
      await Promise.resolve();
      const meta = zeroclaw ? { _meta: { zeroclaw } } : {};
      if (method === 'session/resume') {
        socket.reply('session/resume', { messageCount: 1, ...meta });
        await Promise.resolve();
        socket.reply('_zeroclaw/session/reattach', { inFlight: false });
      } else {
        const resume = socket.sent.find((frame) => frame.method === 'session/resume')!;
        socket.receive({ id: resume.id, error: { code: -32000, message: 'Session not found' } });
        await Promise.resolve();
        socket.reply('session/new', { sessionId: 'flagged', ...meta });
      }
      await Promise.resolve();
      const start = events.find((message) => message.type === 'session_start');
      assert.ok(start, method);
      return { socket, events, start };
    }

    for (const method of ['session/new', 'session/resume'] as const) {
      for (const flag of [true, false]) {
        const { start } = await open(method, { codexUsageAvailable: flag });
        assert.equal(start.codex_usage_available, flag, method);
      }
      assert.equal('codex_usage_available' in (await open(method)).start, false, method);
    }

    const { socket, events } = await open('session/resume');
    socket.receive({
      method: '_zeroclaw/turn_complete',
      params: {
        sessionId: 'flagged',
        result: {
          content: 'answer',
          stopReason: 'end_turn',
          _meta: { zeroclaw: { codexUsageAvailable: true } },
        },
      },
    });
    assert.equal(events[events.length - 1]?.type, 'done');
    assert.equal(events[events.length - 1]?.codex_usage_available, true);
  });

  await t.test('failed turns carry only well-formed operator route fields', async (t) => {
    const usage = new AcpChatSocket({ agentAlias: 'test', sessionId: 'failed', autoReconnect: false });
    t.after(() => usage.disconnect());
    const events: WsMessage[] = [];
    usage.onMessage = (message) => events.push(message);
    usage.connect();
    const socket = sockets[sockets.length - 1]!;
    socket.open();
    socket.reply('initialize', { protocolVersion: 1 });
    await Promise.resolve();
    socket.reply('session/resume', { messageCount: 1 });
    await Promise.resolve();
    socket.reply('_zeroclaw/session/reattach', { inFlight: false });
    await Promise.resolve();

    const activeRoute = {
      primaryProviderRef: 'openai.codex', primaryModel: 'codex-test', promptRouted: false,
    };
    const mapped = {
      primary_provider_ref: 'openai.codex', primary_model: 'codex-test', prompt_routed: false,
    };
    const cases = [
      { flag: true, route: activeRoute, expectedRoute: mapped },
      { flag: false, route: { ...activeRoute, promptRouted: 'no' }, expectedRoute: undefined },
      { flag: 'true', route: { primaryProviderRef: 'openai.codex' }, expectedRoute: undefined },
      { flag: undefined, route: undefined, expectedRoute: undefined },
    ];

    for (const { flag, route, expectedRoute } of cases) {
      const zeroclaw = {
        ...(flag === undefined ? {} : { codexUsageAvailable: flag }),
        ...(route === undefined ? {} : { activeRoute: route }),
      };
      const error = {
        code: -32603,
        message: 'turn failed',
        ...(Object.keys(zeroclaw).length === 0 ? {} : { data: { _meta: { zeroclaw } } }),
      };
      const expected = typeof flag === 'boolean' ? flag : undefined;
      const check = (message: WsMessage) => {
        assert.equal(message.type, 'error');
        assert.equal(message.codex_usage_available, expected);
        assert.equal('codex_usage_available' in message, expected !== undefined);
        assert.deepEqual(message.active_route, expectedRoute);
        assert.equal('active_route' in message, expectedRoute !== undefined);
      };

      usage.sendMessage('fail');
      const prompts = socket.sent.filter((frame) => frame.method === 'session/prompt');
      socket.receive({ id: prompts[prompts.length - 1]!.id, error });
      await new Promise((resolve) => setImmediate(resolve));
      check(events[events.length - 1]!);

      socket.receive({ method: '_zeroclaw/turn_complete', params: { sessionId: 'failed', error } });
      const replayed = events[events.length - 1]!;
      assert.equal(replayed.replayed_completion, true);
      check(replayed);
    }
  });

  await t.test('the active route reaches session_start and replayed completion', async (t) => {
    const activeRoute = {
      agentDefaultProvider: 'openai.primary',
      primaryProviderRef: 'openai.codex', primaryModel: 'codex-test', promptRouted: false,
    };
    const mapped = {
      primary_provider_ref: 'openai.codex', primary_model: 'codex-test', prompt_routed: false,
    };
    for (const method of ['session/new', 'session/resume'] as const) {
      const route = new AcpChatSocket({ agentAlias: 'test', sessionId: 'routed', autoReconnect: false });
      t.after(() => route.disconnect());
      const events: WsMessage[] = [];
      route.onMessage = (message) => events.push(message);
      route.connect();
      const socket = sockets[sockets.length - 1]!;
      socket.open();
      socket.reply('initialize', { protocolVersion: 1 });
      await Promise.resolve();
      const meta = { _meta: { zeroclaw: { activeRoute } } };
      if (method === 'session/resume') {
        socket.reply('session/resume', { messageCount: 1, ...meta });
        await Promise.resolve();
        socket.reply('_zeroclaw/session/reattach', { inFlight: false });
      } else {
        const resume = socket.sent.find((frame) => frame.method === 'session/resume')!;
        socket.receive({ id: resume.id, error: { code: -32000, message: 'Session not found' } });
        await Promise.resolve();
        socket.reply('session/new', { sessionId: 'routed', ...meta });
      }
      await Promise.resolve();
      const start = events.find((m) => m.type === 'session_start');
      assert.deepEqual(start?.active_route, mapped, method);
      assert.equal(start?.agent_default_provider, 'openai.primary');
      const choice = { scope: 'conversation' as const, provider: 'openai.codex' };
      route.sendMessage('use this profile', choice);
      socket.receive({ method: '_zeroclaw/session/model_selected', params: { sessionId: 'routed', ...meta } });
      assert.deepEqual(events[events.length - 1], { type: 'model_selected', active_route: mapped, agent_default_provider: 'openai.primary' });
      const request = socket.reply('session/prompt', { content: 'answer', stopReason: 'end_turn', ...meta });
      assert.deepEqual(request, {
        sessionId: 'routed', prompt: 'use this profile', _meta: { zeroclaw: { modelSelection: choice } },
      });
      await Promise.resolve();

      socket.receive({
        method: '_zeroclaw/turn_complete',
        params: {
          sessionId: 'routed',
          result: { content: 'answer', stopReason: 'end_turn', ...meta },
        },
      });
      assert.equal(events[events.length - 1]?.type, 'done');
      assert.deepEqual(events[events.length - 1]?.active_route, mapped, method);
    }
  });

  await t.test('only a live owner pauses reconnect until manual retry of the same session', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const sessionId = 'shared-tab';
    const tab = new AcpChatSocket({ agentAlias: 'test', sessionId, reconnectDelay: 1 });
    t.after(() => tab.disconnect());
    const events: WsMessage[] = [];
    tab.onMessage = (message) => events.push(message);
    async function resume() {
      const socket = sockets[sockets.length - 1]!;
      socket.open();
      socket.reply('initialize', { protocolVersion: 1 });
      await Promise.resolve();
      const request = socket.sent.find((frame) => frame.method === 'session/resume')!;
      assert.deepEqual(request.params, { sessionId });
      return { socket, id: request.id };
    }

    tab.connect();
    const first = await resume();
    const error = { code: -32602, message: 'Session already active' };
    first.socket.receive({ id: first.id, error });
    await Promise.resolve();
    t.mock.timers.tick(1);
    assert.notEqual(sockets[sockets.length - 1], first.socket, 'a transient claim can retry');

    const second = await resume();
    const count = sockets.length;
    second.socket.receive({
      id: second.id, error: { ...error, data: { code: 'SESSION_ALREADY_ACTIVE' } },
    });
    await Promise.resolve();
    t.mock.timers.tick(60_000);
    assert.equal(sockets.length, count);
    assert.equal(second.socket.readyState, 3);
    assert.deepEqual(second.socket.sent.map((frame) => frame.method), ['initialize', 'session/resume']);
    assert.deepEqual(events[events.length - 1], { type: 'session_busy' });

    tab.connect();
    const retry = await resume();
    retry.socket.reply('session/resume', { messageCount: 1 });
    await Promise.resolve();
    retry.socket.reply('_zeroclaw/session/reattach', { inFlight: false });
    await Promise.resolve();
    assert.equal(tab.connected, true);
    assert.equal(events[events.length - 1]?.session_id, sessionId);
  });

  await t.test('a tombstoned session stops automatic reconnect without creating a replacement', async (t) => {
    t.mock.timers.enable({ apis: ['setTimeout'] });
    const sessionId = 'a42d7981-8398-4b5c-a866-3bb27044afd7';
    const staleChat = new AcpChatSocket({ agentAlias: 'test', sessionId, reconnectDelay: 1 });
    t.after(() => staleChat.disconnect());
    const errors: WsMessage[] = [];
    staleChat.onMessage = (message) => {
      if (message.type === 'error') errors.push(message);
    };
    staleChat.connect();
    const originalSocket = sockets[sockets.length - 1];
    assert.ok(originalSocket);
    originalSocket.open();
    originalSocket.reply('initialize', { protocolVersion: 1 });
    await Promise.resolve();
    assert.deepEqual(originalSocket.reply('session/resume', {}), { sessionId });
    await Promise.resolve();
    originalSocket.reply('_zeroclaw/session/reattach', { inFlight: false });
    await Promise.resolve();
    assert.equal(staleChat.connected, true);

    originalSocket.close();
    t.mock.timers.tick(1);
    const socket = sockets[sockets.length - 1];
    assert.ok(socket);
    assert.notEqual(socket, originalSocket);
    const count = sockets.length;
    socket.open();
    socket.reply('initialize', { protocolVersion: 1 });
    await Promise.resolve();
    const resume = socket.sent.find((frame) => frame.method === 'session/resume');
    assert.ok(resume);
    assert.deepEqual(resume.params, { sessionId });
    const message = `Session cannot be restored: ${sessionId}`;
    socket.receive({ id: resume.id, error: { code: -32012, message } });
    await Promise.resolve();
    t.mock.timers.tick(100);
    assert.deepEqual(socket.sent.map((frame) => frame.method), ['initialize', 'session/resume']);
    assert.equal(socket.readyState, 3);
    assert.equal(sockets.length, count);
    assert.equal(staleChat.connected, false);
    assert.deepEqual(errors, [{ type: 'error', code: 'AGENT_INIT_FAILED', message }]);
  });

  await t.test('Codex usage requests the live ACP session, drops superseded replies, and binds socket credentials', async (t) => {
    const auth = await import('./auth.ts');
    t.after(() => {
      auth.clearToken();
      auth.setOidcSession(null);
    });

    auth.setToken('synthetic-device');
    const paired = new AcpChatSocket({ agentAlias: 'test', sessionId: 'usage-chat', autoReconnect: false });
    t.after(() => paired.disconnect());
    const pairedEvents: WsMessage[] = [];
    paired.onMessage = (message) => pairedEvents.push(message);
    paired.connect();
    const socket = sockets[sockets.length - 1]!;
    socket.open();
    socket.reply('initialize', { protocolVersion: 1 });
    await Promise.resolve();
    socket.reply('session/resume', { messageCount: 0 });
    await Promise.resolve();
    socket.reply('_zeroclaw/session/reattach', { inFlight: false });
    await Promise.resolve();
    pairedEvents.length = 0;

    assert.equal(await paired.checkCodexUsage('other-chat'), null);
    assert.equal(socket.sent.filter((f) => f.method === '_zeroclaw/session/codex_usage').length, 0);

    const firstCheck = paired.checkCodexUsage('usage-chat');
    const secondCheck = paired.checkCodexUsage('usage-chat');
    assert.equal(await firstCheck, null);
    const usageCalls = socket.sent.filter((f) => f.method === '_zeroclaw/session/codex_usage');
    assert.equal(usageCalls.length, 2);
    assert.deepEqual(usageCalls[0]!.params, { sessionId: 'usage-chat' });
    assert.deepEqual(usageCalls[1]!.params, { sessionId: 'usage-chat' });

    socket.receive({ id: usageCalls[0]!.id, result: { status: 'ok', route: 'openai.codex' } });
    const reply = { status: 'unavailable', reason: 'route_unavailable' };
    socket.receive({ id: usageCalls[1]!.id, result: reply });
    assert.deepEqual(await secondCheck, reply);
    assert.deepEqual(pairedEvents, []);

    const staleTokenCheck = paired.checkCodexUsage('usage-chat');
    const tokenCall = socket.sent[socket.sent.length - 1]!;
    auth.setToken('synthetic-new-device');
    socket.receive({ id: tokenCall.id, result: { status: 'ok', route: 'openai.codex' } });
    assert.equal(await staleTokenCheck, null);
    assert.equal(await paired.checkCodexUsage('usage-chat'), null);
    paired.disconnect();

    auth.clearToken();
    const adminSession = {
      kind: 'oidc' as const,
      provider: 'oidc.corp',
      principal_id: 'oidc:corp:admin',
      display_name: 'Ada',
      admin: true,
      expires_at: 2_000_000_000,
      csrf_token: 'csrf-1',
      features: { chat: true, operator_pages: true },
    };
    auth.setOidcSession(adminSession);
    const signedIn = new AcpChatSocket({ agentAlias: 'test', sessionId: 'admin-chat', autoReconnect: false });
    t.after(() => signedIn.disconnect());
    signedIn.connect();
    const adminSocket = sockets[sockets.length - 1]!;
    adminSocket.open();
    adminSocket.reply('initialize', { protocolVersion: 1 });
    await Promise.resolve();
    adminSocket.reply('session/resume', { messageCount: 0 });
    await Promise.resolve();
    adminSocket.reply('_zeroclaw/session/reattach', { inFlight: false });
    await Promise.resolve();

    const oldAdmin = signedIn.checkCodexUsage('admin-chat');
    const adminCall = adminSocket.sent[adminSocket.sent.length - 1]!;
    auth.setOidcSession({ ...adminSession, admin: false, features: { chat: true, operator_pages: false } });
    adminSocket.receive({ id: adminCall.id, result: { status: 'ok', route: 'openai.codex' } });
    assert.equal(await oldAdmin, null);
    assert.equal(await signedIn.checkCodexUsage('admin-chat'), null);
  });
});
