import type {
  ActiveRouteMeta,
  ChatModelSelection,
  ApprovalDecision,
  ProviderUsageEntry,
  WsMessage,
} from '@/types/api';
import {
  AcpError,
  AcpWebSocketClient,
  type AcpFrame,
  type AcpNotification,
  type AcpInitializeResult,
  type AcpRequest,
  type AcpSessionNewResult,
  type AcpSessionPromptResult,
  type AcpSessionResumeResult,
  type JsonRpcId,
} from '@/lib/acp';
import {
  AUTH_EVENTS,
  getClockOffsetMs,
  isReauthPending,
} from '@/lib/auth';
import {
  bindSocketCodexCredential,
  routeSessionClose,
  WS_CLOSE_CONVERSATION_LIMIT,
  type WebSocketClientOptions,
} from '@/lib/ws';

const ACP_INVALID_PARAMS = -32602;
const ACP_SESSION_NOT_FOUND = -32000;
const ACP_PROTOCOL_VERSION = 1;
const ACP_SESSION_LIMIT_REACHED = -32001;
const ACP_FORBIDDEN = -32012;
const DEFAULT_RECONNECT_DELAY = 1_000;
const MAX_RECONNECT_DELAY = 30_000;

function record(value: unknown): Record<string, unknown> | null {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value as Record<string, unknown>
    : null;
}

function text(value: unknown): string {
  if (typeof value === 'string') return value;
  const item = record(value);
  if (!item) return '';
  if (typeof item.text === 'string') return item.text;
  if (typeof item.content === 'string') return item.content;
  if (Array.isArray(item.content)) return item.content.map(text).join('');
  return text(item.content);
}

function numberValue(value: unknown): number | undefined {
  return typeof value === 'number' ? value : undefined;
}

function stringValue(value: unknown): string | undefined {
  return typeof value === 'string' ? value : undefined;
}

function sessionIdOf(params: unknown): string | undefined {
  return stringValue(record(params)?.sessionId);
}

export function acpSessionUpdateToWsMessage(params: unknown): WsMessage | null {
  const update = record(record(params)?.update);
  if (!update) return null;
  switch (update.sessionUpdate) {
    case 'agent_message_chunk':
      return { type: 'chunk', content: text(update.content) };
    case 'agent_thought_chunk':
      return { type: 'thinking', content: text(update.content) };
    case 'tool_call':
      return {
        type: 'tool_call',
        id: stringValue(update.toolCallId),
        name: stringValue(update.name) ?? stringValue(update.title),
        args: update.rawInput,
      };
    case 'tool_call_update':
      return {
        type: 'tool_result',
        id: stringValue(update.toolCallId),
        name: stringValue(update.name) ?? stringValue(update.title) ?? 'unknown',
        output: stringValue(update.rawOutput) ?? stringValue(update.body) ?? text(update.content),
      };
    default:
      return null;
  }
}

export function acpNotificationToWsMessage(notification: AcpNotification): WsMessage | null {
  if (notification.method === 'session/update') {
    return acpSessionUpdateToWsMessage(notification.params);
  }
  const params = record(notification.params);
  if (!params) return null;
  if (notification.method === '_zeroclaw/session/model_selected') {
    return { type: 'model_selected', ...operatorRouteFields(params?._meta) };
  }
  if (notification.method === '_zeroclaw/session/title') {
    const sessionId = stringValue(params.sessionId);
    return sessionId ? { type: 'session_title', session_id: sessionId } : null;
  }
  if (notification.method === '_zeroclaw/session/message') {
    const content = stringValue(params.content);
    return content === undefined ? null : { type: 'session_message', content, timestamp: stringValue(params.timestamp) };
  }
  if (notification.method === '_zeroclaw/history_trimmed') {
    return {
      type: 'history_trimmed',
      dropped_messages: numberValue(params.droppedMessages),
      dropped_turns: numberValue(params.droppedTurns),
      kept_turns: numberValue(params.keptTurns),
      reason: stringValue(params.reason),
      token_budget: numberValue(params.tokenBudget),
      tokens_before: numberValue(params.tokensBefore),
      tokens_after: numberValue(params.tokensAfter),
      tokens_before_source: stringValue(params.tokensBeforeSource),
      tokens_after_source: stringValue(params.tokensAfterSource),
      unsatisfiable_floor: typeof params.unsatisfiableFloor === 'boolean'
        ? params.unsatisfiableFloor
        : undefined,
    };
  }
  if (notification.method === '_zeroclaw/safeguard_fallback') {
    const kind = params.fallbackKind;
    return {
      type: 'safeguard_fallback',
      requested_model: stringValue(params.requestedModel),
      served_model: stringValue(params.servedModel),
      fallback_kind: kind === 'server' || kind === 'client' || kind === 'client_server'
        ? kind
        : undefined,
    };
  }
  return null;
}

type OperatorRouteFields = Pick<WsMessage, 'codex_usage_available' | 'active_route' | 'agent_default_provider'>;

function isNullableString(value: unknown): value is string | null {
  return value === null || typeof value === 'string';
}

/** A route with any missing or mistyped field is dropped whole. */
function activeRouteMeta(value: unknown): ActiveRouteMeta | null {
  const route = record(value);
  if (!route) return null;
  const { primaryProviderRef, primaryModel, promptRouted } = route;
  if (!isNullableString(primaryProviderRef) || !isNullableString(primaryModel)
    || typeof promptRouted !== 'boolean') return null;
  return {
    primary_provider_ref: primaryProviderRef,
    primary_model: primaryModel,
    prompt_routed: promptRouted,
  };
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === 'number' && Number.isFinite(value);
}

/** One malformed entry drops the whole list, so totals are never partial. */
function usageByProviderMeta(value: unknown): ProviderUsageEntry[] | null {
  if (!Array.isArray(value)) return null;
  const entries: ProviderUsageEntry[] = [];
  for (const item of value) {
    const entry = record(item);
    if (!entry) return null;
    const { providerRef, model, inputTokens, outputTokens, cachedInputTokens, costUsd } = entry;
    if (typeof providerRef !== 'string' || typeof model !== 'string'
      || !isFiniteNumber(inputTokens) || !isFiniteNumber(outputTokens)
      || !isFiniteNumber(cachedInputTokens) || !isFiniteNumber(costUsd)) return null;
    entries.push({
      provider_ref: providerRef,
      model,
      input_tokens: inputTokens,
      output_tokens: outputTokens,
      cached_input_tokens: cachedInputTokens,
      cost_usd: costUsd,
    });
  }
  return entries;
}

/** Operator-only: the server omits these for everyone else, so leave them unset. */
function operatorRouteFields(meta: unknown): OperatorRouteFields {
  const zeroclaw = record(record(meta)?.zeroclaw);
  const fields: OperatorRouteFields = {};
  const available = zeroclaw?.codexUsageAvailable;
  if (typeof available === 'boolean') fields.codex_usage_available = available;
  const route = activeRouteMeta(zeroclaw?.activeRoute);
  if (route) {
    fields.active_route = route;
    const provider = stringValue(record(zeroclaw?.activeRoute)?.agentDefaultProvider);
    if (provider) fields.agent_default_provider = provider;
  }
  return fields;
}

export function acpPromptResultToWsMessage(result: AcpSessionPromptResult): WsMessage {
  const meta = record(record(result._meta)?.zeroclaw) ?? {};
  const message: WsMessage = {
    type: 'done',
    content: result.content,
    full_response: result.content,
    input_tokens: numberValue(meta.inputTokens),
    output_tokens: numberValue(meta.outputTokens),
    max_context_tokens: numberValue(meta.maxContextTokens),
    model_context_window: typeof meta.modelContextWindow === 'number'
      ? meta.modelContextWindow
      : null,
    context_input_tokens: numberValue(meta.contextInputTokens),
    context_input_tokens_source: stringValue(meta.contextInputTokensSource),
    ...operatorRouteFields(result._meta),
  };
  if (typeof meta.provider === 'string') message.provider = meta.provider;
  if (typeof meta.providerRef === 'string') message.provider_ref = meta.providerRef;
  if (typeof meta.model === 'string') message.model = meta.model;
  if (Object.prototype.hasOwnProperty.call(meta, 'lastInputTokens')) {
    message.last_input_tokens = typeof meta.lastInputTokens === 'number'
      ? meta.lastInputTokens
      : null;
  }
  if (Object.prototype.hasOwnProperty.call(meta, 'lastServingProviderRef')) {
    message.last_serving_provider_ref = stringValue(meta.lastServingProviderRef) ?? null;
  }
  if (Object.prototype.hasOwnProperty.call(meta, 'lastServingModel')) {
    message.last_serving_model = stringValue(meta.lastServingModel) ?? null;
  }
  const usage = usageByProviderMeta(meta.usageByProvider);
  if (usage) message.usage_by_provider = usage;
  return message;
}

export function acpPermissionToWsMessage(request: AcpRequest, serverNowMs: number) {
  const params = record(request.params);
  const toolCall = record(params?.toolCall) ?? {};
  const expiresAt = numberValue(record(record(params?._meta)?.zeroclaw)?.expiresAtUnixMs);
  const rawOptions = Array.isArray(params?.options) ? params.options : [];
  const options = rawOptions.map(record).filter((option) => option !== null).map((option) => ({
    optionId: stringValue(option.optionId) ?? '',
    name: stringValue(option.name),
    kind: stringValue(option.kind),
  })).filter((option) => option.optionId);
  const requestId = String(request.id);
  return {
    type: 'approval_request' as const,
    request_id: requestId,
    tool: stringValue(toolCall.name) ?? stringValue(toolCall.title) ?? 'unknown',
    arguments_summary: stringValue(toolCall.argumentsSummary)
      ?? (text(toolCall.content) || JSON.stringify(toolCall.rawInput ?? {})),
    timeout_secs: expiresAt === undefined ? undefined : Math.max(0, (expiresAt - serverNowMs) / 1000),
    approval_options: options,
    allow_always: params?.allow_always !== false && options.some((option) => option.optionId === 'allow-always'),
  };
}

interface PendingPermission {
  id: JsonRpcId;
  approval: boolean;
}

export class AcpChatSocket {
  onMessage: ((msg: WsMessage) => void) | null = null;
  onOpen: (() => void) | null = null;
  onClose: ((ev: CloseEvent) => void) | null = null;
  onError: ((ev: Event) => void) | null = null;

  private client: AcpWebSocketClient | null = null;
  private ready = false;
  private intentionallyClosed = false;
  private haltedForAuth = false;
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  private currentDelay: number;
  private generation = 0;
  private activePrompt = false;
  private interruptedPrompt = false;
  private cursor: { turnId: string; afterSeq: number } | null = null;
  private codexUsage: { finish: (value: unknown) => void } | null = null;
  private codexCredentialCurrent: (() => boolean) | null = null;
  private readonly permissions = new Map<string, PendingPermission>();
  private readonly agentAlias: string;
  private readonly sessionId: string;
  private readonly reconnectDelay: number;
  private readonly maxReconnectDelay: number;
  private readonly autoReconnect: boolean;

  constructor(options: WebSocketClientOptions) {
    this.agentAlias = options.agentAlias;
    this.sessionId = options.sessionId;
    this.reconnectDelay = options.reconnectDelay ?? DEFAULT_RECONNECT_DELAY;
    this.maxReconnectDelay = options.maxReconnectDelay ?? MAX_RECONNECT_DELAY;
    this.autoReconnect = options.autoReconnect ?? true;
    this.currentDelay = this.reconnectDelay;
  }

  connect(): void {
    this.intentionallyClosed = false;
    this.haltedForAuth = false;
    this.clearReconnectTimer();
    window.addEventListener(AUTH_EVENTS.resumed, this.handleAuthResumed);
    const generation = ++this.generation;
    this.ready = false;
    this.activePrompt = false;
    this.permissions.clear();
    this.codexUsage?.finish(null);
    this.codexCredentialCurrent = bindSocketCodexCredential();

    let client: AcpWebSocketClient;
    client = new AcpWebSocketClient({
      onOpen: () => {
        if (this.generation !== generation) return;
        this.currentDelay = this.reconnectDelay;
        void this.openSession(client, generation);
      },
      onClose: (event) => {
        if (this.generation !== generation) return;
        this.codexUsage?.finish(null);
        this.interruptedPrompt ||= this.activePrompt;
        this.ready = false;
        this.permissions.clear();
        this.onClose?.(event);
        if (this.intentionallyClosed) return;
        if (event.code === WS_CLOSE_CONVERSATION_LIMIT) {
          this.onMessage?.({ type: 'error', code: 'CONVERSATION_LIMIT', message: event.reason });
          return;
        }
        if (routeSessionClose(event.code)) {
          this.haltedForAuth = true;
          return;
        }
        this.scheduleReconnect();
      },
      onError: (event) => {
        if (this.generation === generation) {
          this.codexUsage?.finish(null);
          this.onError?.(event);
        }
      },
      onFrame: (frame) => {
        if (this.generation === generation && !('method' in frame)) {
          this.recordTurnFrame(frame);
        }
      },
      onNotification: (notification) => {
        if (this.generation !== generation || !this.matchesSession(notification.params)
          || !this.recordTurnFrame(notification)) return;
        if (notification.method === '_zeroclaw/turn_complete') {
          this.activePrompt = false;
          const params = record(notification.params);
          if (params?.error) {
            const data = record(record(params.error)?.data);
            const rejected = data?.code === 'MODEL_SELECTION_REJECTED';
            this.onMessage?.({
              type: 'error',
              code: rejected ? 'MODEL_SELECTION_REJECTED' : 'PROVIDER_ERROR',
              message: stringValue(record(params.error)?.message),
              replayed_completion: !rejected,
              ...operatorRouteFields(data?._meta),
            });
          } else if (params?.result) {
            const result = params.result as AcpSessionPromptResult;
            if (result.stopReason === 'cancelled') this.onMessage?.({ type: 'aborted' });
            const meta = record(record(result._meta)?.zeroclaw);
            this.onMessage?.({
              ...acpPromptResultToWsMessage(result),
              replayed_completion: meta?.transcriptPersisted === true,
            });
          }
          return;
        }
        if (notification.method === '_zeroclaw/replay_gap') {
          client.disconnect();
          return;
        }
        const message = acpNotificationToWsMessage(notification);
        if (message) this.onMessage?.(message);
      },
      onRequest: (request) => {
        if (this.generation !== generation) return;
        // Unanswered permissions must be offered again, even behind the cursor.
        if (this.matchesSession(request.params)) this.recordTurnFrame(request);
        this.handleRequest(client, request);
      },
    });
    this.client = client;
    client.connect(this.agentAlias, this.sessionId);
  }

  disconnect(): void {
    this.intentionallyClosed = true;
    this.codexUsage?.finish(null);
    this.codexCredentialCurrent = null;
    this.haltedForAuth = false;
    this.clearReconnectTimer();
    window.removeEventListener(AUTH_EVENTS.resumed, this.handleAuthResumed);
    this.generation += 1;
    this.ready = false;
    this.permissions.clear();
    this.client?.disconnect();
    this.client = null;
  }

  get connected(): boolean {
    return this.ready && Boolean(this.client?.connected);
  }

  sendMessage(content: string, selection?: ChatModelSelection): void {
    const client = this.client;
    if (!client || !this.connected) {
      throw new Error('ACP session is not ready');
    }
    const generation = this.generation;
    if (this.activePrompt) {
      void client.request('_zeroclaw/session/steer', {
        sessionId: this.sessionId,
        content,
      }).catch((error: unknown) => {
        if (this.generation !== generation) return;
        const data = error instanceof AcpError ? record(error.data) : null;
        // A scoped socket can follow the turn even when it cannot steer it.
        const fallback = error instanceof AcpError && error.code === ACP_FORBIDDEN
          ? 'CAPABILITY_MISSING'
          : 'STEERING_FAILED';
        this.onMessage?.({
          type: 'error',
          code: stringValue(data?.code) ?? fallback,
          message: error instanceof Error ? error.message : String(error),
        });
      });
      return;
    }
    this.codexUsage?.finish(null);
    this.activePrompt = true;
    void client.request<AcpSessionPromptResult>('session/prompt', {
      sessionId: this.sessionId,
      prompt: content,
      ...(selection ? { _meta: { zeroclaw: { modelSelection: selection } } } : {}),
    }, 0).then((result) => {
      if (this.generation !== generation) return;
      this.activePrompt = false;
      if (result.stopReason === 'cancelled') this.onMessage?.({ type: 'aborted' });
      this.onMessage?.(acpPromptResultToWsMessage(result));
    }).catch((error: unknown) => {
      if (this.generation !== generation) return;
      this.activePrompt = false;
      if (!client.connected) return;
      const code = error instanceof AcpError && record(error.data)?.code === 'MODEL_SELECTION_REJECTED'
        ? 'MODEL_SELECTION_REJECTED'
        : error instanceof AcpError && error.code === ACP_SESSION_LIMIT_REACHED
          ? 'CONVERSATION_LIMIT'
          : 'PROVIDER_ERROR';
      this.onMessage?.({
        type: 'error',
        code,
        message: error instanceof Error ? error.message : String(error),
        ...operatorRouteFields(error instanceof AcpError ? record(error.data)?._meta : undefined),
      });
    });
  }

  /** Ask this chat's server-side ACP Agent, not a caller-supplied route. */
  checkCodexUsage(expectedSessionId: string): Promise<unknown> {
    const client = this.client;
    const credentialCurrent = this.codexCredentialCurrent;
    if (expectedSessionId !== this.sessionId || !this.connected || !client ||
        this.activePrompt || !credentialCurrent?.()) {
      return Promise.resolve(null);
    }
    this.codexUsage?.finish(null);
    const generation = this.generation;
    return new Promise((resolve) => {
      const current = {
        finish: (value: unknown) => {
          if (this.codexUsage !== current) return;
          this.codexUsage = null;
          resolve(value);
        },
      };
      this.codexUsage = current;
      void client.request('_zeroclaw/session/codex_usage', {
        sessionId: this.sessionId,
      }, 12_000).then((reply) => {
        current.finish(
          this.generation === generation && !this.activePrompt && credentialCurrent()
            ? reply
            : null,
        );
      }).catch(() => {
        current.finish(null);
      });
    });
  }

  sendApprovalResponse(requestId: string, decision: ApprovalDecision): void {
    const pending = this.permissions.get(requestId);
    const client = this.client;
    if (!pending || !client?.connected) return;
    this.permissions.delete(requestId);
    if (!pending.approval && decision === 'deny') {
      client.respond(pending.id, { outcome: { outcome: 'cancelled' } });
      return;
    }
    const optionId = pending.approval
      ? decision === 'approve'
        ? 'allow-once'
        : decision === 'always'
          ? 'allow-always'
          : 'reject-once'
      : decision.startsWith('choice:')
        ? decision.slice('choice:'.length)
        : 'reject-once';
    client.respond(pending.id, {
      outcome: { outcome: 'selected', optionId },
    });
  }

  async abortSession(): Promise<void> {
    const client = this.client;
    if (!this.ready || !client?.connected) throw new Error('ACP session is not ready');
    await client.request('session/cancel', { sessionId: this.sessionId });
  }

  async closeSession(): Promise<void> {
    const client = this.client;
    if (!client?.connected) throw new Error('ACP session is not connected');
    try {
      await client.request('session/close', { sessionId: this.sessionId });
    } catch (error) {
      if (!(error instanceof AcpError) || error.code !== ACP_SESSION_NOT_FOUND) throw error;
    }
  }

  private async openSession(client: AcpWebSocketClient, generation: number): Promise<void> {
    try {
      const initialized = await client.request<AcpInitializeResult>('initialize', {
        protocolVersion: ACP_PROTOCOL_VERSION,
        clientCapabilities: { elicitation: { form: false } },
      });
      if (initialized.protocolVersion !== ACP_PROTOCOL_VERSION) {
        throw new Error(`Expected ACP protocol version ${ACP_PROTOCOL_VERSION}`);
      }
      let messageCount = 0;
      let resumedExisting = false;
      let operatorRoute: OperatorRouteFields;
      try {
        const resumed = await client.request<AcpSessionResumeResult>(
          'session/resume',
          { sessionId: this.sessionId },
        );
        messageCount = resumed.messageCount ?? 0;
        operatorRoute = operatorRouteFields(resumed._meta);
        // On live adoption the agent can be busy. The gateway advertises the
        // default independently, without claiming it served the current turn.
        const adoptedDefault = stringValue(record(record(resumed._meta)?.zeroclaw)?.agentDefaultProvider);
        if (adoptedDefault) operatorRoute.agent_default_provider = adoptedDefault;
        resumedExisting = true;
      } catch (error) {
        if (!(error instanceof AcpError) || error.code !== ACP_SESSION_NOT_FOUND) throw error;
        const created = await client.request<AcpSessionNewResult>('session/new', {
          agentAlias: this.agentAlias,
          interactionSurface: 'webchat',
          _meta: { zeroclaw: { sessionId: this.sessionId } },
        });
        if (created.sessionId !== this.sessionId) {
          throw new Error('ACP server did not preserve the requested WebChat session id');
        }
        operatorRoute = operatorRouteFields(created._meta);
      }
      if (this.generation !== generation) return;
      if (resumedExisting) {
        const attachment = await client.request<{ inFlight: boolean; turnId?: string }>('_zeroclaw/session/reattach', {
          sessionId: this.sessionId,
          afterSeq: 0,
          ...this.cursor,
          activeOnly: !this.interruptedPrompt,
          acceptPartial: true,
        });
        if (this.generation !== generation) return;
        // History may have loaded before a turn finished. An idle attachment
        // has no replay to deliver that answer, so refresh history on open.
        if (!attachment.turnId || (this.cursor && this.cursor.turnId !== attachment.turnId)) {
          this.cursor = null;
          this.onMessage?.({ type: 'turn_reset' });
        }
        this.activePrompt = attachment.inFlight;
      } else if (this.interruptedPrompt) {
        this.cursor = null;
        this.onMessage?.({ type: 'turn_reset' });
      }
      this.interruptedPrompt = false;
      this.ready = true;
      this.onOpen?.();
      this.onMessage?.({
        type: 'session_start',
        session_id: this.sessionId,
        resumed: messageCount > 0,
        message_count: messageCount,
        ...operatorRoute,
      });
    } catch (error) {
      if (this.generation !== generation) return;
      if (error instanceof AcpError && error.code === ACP_SESSION_LIMIT_REACHED) {
        this.onMessage?.({ type: 'error', code: 'CONVERSATION_LIMIT', message: error.message });
        this.generation += 1;
        this.intentionallyClosed = true;
        this.client?.disconnect();
        this.onClose?.({ code: WS_CLOSE_CONVERSATION_LIMIT } as CloseEvent);
        return;
      }
      const data = error instanceof AcpError ? record(error.data) : null;
      if (error instanceof AcpError && error.code === ACP_INVALID_PARAMS
        && data?.code === 'SESSION_ALREADY_ACTIVE') {
        // Close this generation before showing Retry. A late close from this
        // socket must not schedule another attempt or report a network error.
        this.disconnect();
        this.onClose?.({ code: 1000 } as CloseEvent);
        this.onMessage?.({ type: 'session_busy' });
        return;
      }
      this.onMessage?.({
        type: 'error',
        code: stringValue(data?.code) ?? 'AGENT_INIT_FAILED',
        message: error instanceof Error ? error.message : String(error),
      });
      if (error instanceof AcpError && error.code === ACP_FORBIDDEN) {
        this.intentionallyClosed = true;
      }
      this.client?.disconnect();
    }
  }

  private recordTurnFrame(frame: AcpFrame): boolean {
    const body = 'method' in frame ? frame.params : frame.result;
    const turn = record(record(record(body)?._meta)?.zeroclawTurn);
    if (!turn) return true;
    if (turn.sessionId !== this.sessionId) return false;
    const turnId = stringValue(turn.turnId);
    const seq = numberValue(turn.seq);
    if (!turnId || seq === undefined || !Number.isSafeInteger(seq) || seq < 1) return false;
    if (this.cursor?.turnId === turnId && seq <= this.cursor.afterSeq) return false;
    this.cursor = { turnId, afterSeq: seq };
    return true;
  }

  private matchesSession(params: unknown): boolean {
    const sessionId = sessionIdOf(params);
    return sessionId === undefined || sessionId === this.sessionId;
  }

  private handleRequest(client: AcpWebSocketClient, request: AcpRequest): void {
    if (request.method !== 'session/request_permission' || !this.matchesSession(request.params)) {
      client.respondError(request.id, {
        code: -32601,
        message: `Unsupported ACP request: ${request.method}`,
      });
      return;
    }
    const message = acpPermissionToWsMessage(request, Date.now() + getClockOffsetMs());
    const approval = message.approval_options.some((option) => option.optionId === 'allow-once');
    this.permissions.set(message.request_id, { id: request.id, approval });
    this.onMessage?.(message);
  }

  private readonly handleAuthResumed = (): void => {
    if (!this.haltedForAuth || this.intentionallyClosed || !this.autoReconnect) return;
    this.currentDelay = this.reconnectDelay;
    this.connect();
  };

  private scheduleReconnect(): void {
    if (this.intentionallyClosed || !this.autoReconnect || isReauthPending()) return;
    this.reconnectTimer = setTimeout(() => {
      this.currentDelay = Math.min(this.currentDelay * 2, this.maxReconnectDelay);
      this.connect();
    }, this.currentDelay);
  }

  private clearReconnectTimer(): void {
    if (this.reconnectTimer !== null) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
  }
}
