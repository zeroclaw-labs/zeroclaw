import { createContext, useContext, useEffect, useRef, useState, useCallback } from 'react';
import type {
  ApprovalDecision,
  PendingApproval,
  SessionMessagesResponse,
  SessionStateResponse,
  WsMessage,
} from '@/types/api';
import {
  WebSocketClient,
  WS_CLOSE_ACCESS_LOST,
  WS_CLOSE_CONVERSATION_CLOSED,
  WS_CLOSE_CONVERSATION_LIMIT,
  WS_CLOSE_SESSION_ENDED,
} from '@/lib/ws';
import { AcpChatSocket } from '@/lib/acpChat';
import { getActiveSessionId, newSessionId, setActiveSessionId } from '@/lib/chatSessions';
import { AUTH_EVENTS, getOidcSession, getToken, subscribeOidcSession } from '@/lib/auth';
import { navAccessFor } from '@/lib/navAccess';
import { generateUUID } from '@/lib/uuid';
import { t } from '@/lib/i18n';
import {
  ApiError,
  HttpError,
  getProp,
  putProp,
  resolveAliasSource,
  listProps,
  getStatus,
  getSessionMessages,
  getSessionState,
  abortSession,
  deleteSession,
  renameSession,
} from '@/lib/api';
import { primeModelProviderCatalog, modelProviderDisplayName } from '@/lib/modelProviders';
import { resolveAvailableModels } from './modelPicker.logic';
import type { ToolCallInfo } from '@/components/ToolCallCard';
import { resolveToolResultIndex } from '@/lib/toolCardMatch';
import {
  classifyCompletion,
  errorEndsTurn,
  initialTurnStreamState,
  reduceTurnFrame,
  type CompletionOutcome,
  type TurnStreamFrame,
  type TurnStreamState,
} from '@/contexts/turnStream.logic';
import { buildHistoryTrimmedNotice } from '@/contexts/historyTrimNotices.logic';
import {
  appendLateHydrationMessages,
  mergeHydrationBaselineUpdates,
  normalizeServerUserContent,
  uncommittedLocalTail,
} from '@/contexts/chatHydration.logic';
import {
  EMPTY_CONTEXT_LIMITS,
  EMPTY_CONTEXT_INPUT,
  applyHistoryTrimToDisplayedBudget,
  contextLimitsFromDoneFrame,
  contextInputFromDoneFrame,
} from '@/contexts/contextLimits.logic';
import {
  EMPTY_ACTIVE_ROUTE,
  EMPTY_LIVE_USAGE,
  servingRouteCost,
  type ActiveRouteState,
  type LiveConversationUsage,
} from '@/lib/routeUsage.logic';
import {
  loadChatHistory,
  mapServerMessagesToPersisted,
  persistedToUiMessages,
  removeChatHistory,
  saveChatHistory,
  uiMessagesToPersisted,
} from '@/lib/chatHistoryStorage';

export interface ChatMessage {
  /** Materialized from persisted history; not a newly completed live reply. */
  fromHistory?: boolean;
  id: string;
  role: 'user' | 'agent';
  content: string;
  thinking?: string;
  markdown?: boolean;
  toolCall?: ToolCallInfo;
  timestamp: Date;
  /** True for messages composed locally in the web UI (verbatim user input).
   *  Such content never carries a server prefix, so the bubble must NOT run
   *  the server-prefix stripping on it — otherwise a user message
   *  that happens to start with a bracketed datetime would be clipped. Only
   *  server-sourced messages (live stream + hydrated history) can be prefixed. */
  local?: boolean;
  /**
   * Locally-generated info/system message produced by web slash-command
   * handlers (`/help`, `/model`, unknown-command notices). Excluded from
   * persistence so command output does not pollute localStorage and reappear
   * as fake assistant replies on reload.
   */
  ephemeral?: boolean;
  /** User-visible lifecycle notice, rendered distinctly from agent output. */
  notice?: boolean;
  /** Client-only provenance for a live event that has no persisted row in this
   *  conversation (for example a broadcast `cron_result`). Hydration keeps it
   *  distinct from server history instead of deduplicating it by content. */
  origin?: 'cron_result';
}

type ReplayedCompletion = { sessionId: string; content: string; thinking?: string; failure?: ChatMessage };

function transcriptText(message: ChatMessage): string {
  if (message.role === 'agent') return message.content.trim();
  return message.local ? message.content : normalizeServerUserContent(message.content);
}

/** Resolve a result id to its newest pending card first, then its newest
 *  completed card with the same id for repeated updates. */
function toolCardIndexByResultId(messages: readonly ChatMessage[], resultId: string): number {
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const toolCall = messages[i]!.toolCall;
    if (toolCall?.id === resultId && toolCall.output === undefined) return i;
  }
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    if (messages[i]!.toolCall?.id === resultId) return i;
  }
  return -1;
}

function preserveAcpChatDetails(
  saved: ChatMessage[],
  displayed: ChatMessage[],
  replay?: ReplayedCompletion,
): ChatMessage[] {
  const messages: ChatMessage[] = [];
  let nextSaved = 0;
  let cards: ChatMessage[] = [];
  for (const message of displayed) {
    if (message.ephemeral) continue;
    if (message.toolCall) {
      cards.push(message);
      continue;
    }
    const row = saved[nextSaved];
    if (row?.role !== message.role || transcriptText(row) !== transcriptText(message)) break;
    messages.push(...cards, message.thinking ? { ...row, thinking: message.thinking } : row);
    cards = [];
    nextSaved += 1;
  }
  messages.push(...saved.slice(nextSaved));
  if (!replay) return messages;

  // Frames from the attached turn append cards after the currently displayed
  // text, even when the first HTTP snapshot already included the reply.
  const replayCards: ChatMessage[] = [];
  for (const message of displayed) {
    if (message.ephemeral) continue;
    if (message.toolCall) replayCards.push(message);
    else replayCards.length = 0;
  }
  const reply = messages[messages.length - 1];
  if (replay.content && reply?.role === 'agent' && reply.content.trim() === replay.content) {
    messages.splice(messages.length - 1, 1, ...replayCards, {
      ...reply,
      thinking: replay.thinking ?? reply.thinking,
    });
  } else {
    messages.push(...replayCards);
    if (!replay.content && replay.thinking) {
      messages.push({
        id: generateUUID(),
        role: 'agent',
        content: '',
        thinking: replay.thinking,
        timestamp: new Date(),
      });
    }
  }
  return messages;
}

export interface AgentContextValue {
  messages: ChatMessage[];
  sendMessage: (content: string) => void;
  /** Ready to send; a per-socket conversation first waits for `session_start`. */
  connected: boolean;
  /** The gateway refused this conversation at the account's conversation limit;
   * the socket stays closed until `retryConnection`. */
  conversationLimited: boolean;
  sessionOpenElsewhere: boolean;
  retryConnection: () => void;
  /** Each socket is a conversation of its own (see `conversationPerSocket`):
   * no history to load, no conversation list, nothing to resume. */
  conversationPerSocket: boolean;
  /** No conversation is open: the next message starts one on a new socket. */
  startsConversationOnSend: boolean;
  /** A message whose socket closed before its conversation started, so it
   * never left the page: the composer takes it back (`takeUnsentMessage`). */
  unsentMessage: string | null;
  takeUnsentMessage: () => void;
  error: string | null;
  typing: boolean;
  streamingContent: string;
  streamingThinking: string;
  currentModel: string | null;
  availableModels: string[];
  switchModel: (model: string) => Promise<void>;
  checkCodexUsage: () => Promise<unknown>;
  codexUsageAvailable: boolean;
  /** True once the current socket has reported its route (even on older daemons). */
  routeReady: boolean;
  /** The operator chat's primary route and what served its last turn. */
  activeRoute: ActiveRouteState;
  /** Usage this page has seen on the conversation's `done` frames. */
  liveConversationUsage: LiveConversationUsage;
  /** An explicit model refresh can change credentials even at the same alias. */
  modelInfoVersion: number;
  modelLoading: boolean;
  /** Re-fetch model list from server. Useful after user edits config externally. */
  refreshModels: () => void;
  deleteMessage: (id: string) => void;
  clearAllMessages: () => void;
  /** Conversation currently on screen for this agent. */
  sessionId: string;
  /**
   * True once the active conversation's transcript has loaded. Appends and
   * in-place updates that arrive while the fetch is pending are merged with the
   * fetched history; transcript replacements/removals (delete, clear,
   * started-over) fence the fetch off. The composer waits on it.
   */
  hydrated: boolean;
  /**
   * Whether the gateway stores conversations; null before the first answer.
   * False means only the live socket holds context, so there is nothing to
   * switch back to and session management is withheld.
   */
  sessionPersistence: boolean | null;
  /** Conversations another pane is showing; not selectable or deletable here. */
  reservedSessionIds: readonly string[];
  /** Begin an additional conversation, optionally detaching from an active turn. */
  startNewSession: (options?: { keepRunningTurn?: boolean }) => boolean;
  /** Resume a stored conversation; its transcript is rehydrated. */
  goToSession: (sessionId: string) => boolean;
  /** Delete a stored conversation, moving off it when it is the active one. */
  removeSession: (sessionId: string) => Promise<void>;
  /** Persist the operator's explicit conversation name. */
  renameConversation: (sessionId: string, name: string) => Promise<void>;
  /**
   * Bumped when the gateway reports that the active conversation's stored
   * metadata changed (a generated title), so session lists read it again.
   */
  sessionListVersion: number;
  /**
   * Append a locally-generated info/system message to the transcript without
   * sending anything to the gateway. Used by web slash-command handlers
   * (`/help`, `/model`, unknown-command notices) to surface feedback inline.
   */
  addLocalMessage: (content: string) => void;
  abortSession: () => Promise<void>;
  /**
   * Pending supervised-mode tool-approval prompt, or null. Populated when the
   * gateway emits an `approval_request` frame; cleared once the user responds
   * or a fresh `approval_request` arrives.
   */
  pendingApproval: PendingApproval | null;
  respondToApproval: (decision: ApprovalDecision) => void;
  // Context window tracking (from "done" WS frames).
  contextMaxTokens: number | null;
  contextModelWindow: number | null;
  contextInputTokens: number | null;
  contextInputTokensSource: string | null;
}

const AgentContext = createContext<AgentContextValue | null>(null);

export function useAgent() {
  const ctx = useContext(AgentContext);
  if (!ctx) throw new Error('useAgent must be used within AgentProvider');
  return ctx;
}

const MODEL_SWITCH_TIMEOUT_MS = 10_000;

function friendlyAgentError(message?: string): string {
  const raw = message?.trim() || t('agent.unknown_error');
  const localConnectFailure = raw.match(
    /model_provider=(\w+)\s+model=([^\s]+).*?url \((https?:\/\/[^)]+)\).*?(?:Connection refused|tcp connect error)/i,
  );
  if (localConnectFailure) {
    const provider = localConnectFailure[1] ?? '';
    const model = localConnectFailure[2] ?? 'the selected model';
    const url = localConnectFailure[3] ?? 'the configured endpoint';
    const displayProvider = modelProviderDisplayName(provider);
    return `${displayProvider} is unreachable at ${url}. Start the local provider service, confirm it serves ${model}, then try again.`;
  }
  return raw;
}

/**
 * Whether this browser may keep and show its own copy of transcripts. An
 * account without the operator dashboard chats through the core, which keeps
 * its conversations only while its sign-in lasts and shows them to it alone:
 * a local copy would outlive them, and another account on this browser could
 * read it. The server is that account's only history.
 */
function keepsLocalTranscripts(): boolean {
  return navAccessFor(getOidcSession()).operatorPages && !conversationPerSocket();
}

/**
 * Whether each chat socket is one conversation. A signed-in session whose chat
 * goes through the core (every account without the operator dashboard) gets a
 * new, empty conversation from each socket, and it ends when the socket
 * closes: the core keeps nothing this page can load, list or reopen.
 */
function conversationPerSocket(): boolean {
  const session = getOidcSession();
  return session !== null
    && (session.features.core_sessions === true || !navAccessFor(session).operatorPages);
}

export interface AgentProviderProps {
  /** Configured agent alias this provider is bound to. The WebSocket
   * connection, session ID, and chat history are all scoped to this alias. */
  agentAlias: string;
  /**
   * Conversation to open. Omit to resume the alias's last one. The workspace
   * passes it per pane so the same agent can be open twice on two different
   * conversations, which the per-alias pointer alone cannot express.
   */
  initialSessionId?: string;
  /**
   * Conversations already claimed by other panes. Those must not be opened or
   * deleted from here: two sockets on one gateway session produce two Agents
   * whose histories diverge, and abort/clear address a session by id, so the
   * panes would cancel and wipe each other's turns.
   */
  reservedSessionIds?: readonly string[];
  /** Called when this pane moves to another conversation, so the owner can
   * remember where the pane is. */
  onSessionChange?: (sessionId: string) => void;
  children: React.ReactNode;
  /** Narrow session boundary used by the headless lifecycle regression suite. */
  sessionRuntime?: AgentSessionRuntime;
}

export interface SessionSocket {
  onMessage: ((msg: WsMessage) => void) | null;
  onOpen: (() => void) | null;
  onClose: ((ev: CloseEvent) => void) | null;
  onError: ((ev: Event) => void) | null;
  connect(): void;
  disconnect(): void;
  readonly connected: boolean;
  sendMessage(content: string): void;
  checkCodexUsage?(expectedSessionId: string): Promise<unknown>;
  sendApprovalResponse(requestId: string, decision: ApprovalDecision): void;
  abortSession?(): Promise<void>;
  closeSession?(): Promise<void>;
}

export interface AgentSessionRuntime {
  createSocket(options: {
    agentAlias: string;
    sessionId: string;
    autoReconnect?: boolean;
  }): SessionSocket;
  getMessages(sessionId: string): Promise<SessionMessagesResponse>;
  /** Poll detached turns for transports that cannot reattach and replay. */
  getState?(sessionId: string, signal?: AbortSignal): Promise<SessionStateResponse>;
  delete(sessionId: string): Promise<{ deleted: boolean }>;
  rename(sessionId: string, name: string): Promise<{ session_id: string; name: string }>;
  mintId(): string;
}

const sharedSessionRuntime = {
  getMessages: getSessionMessages,
  delete: deleteSession,
  rename: renameSession,
  mintId: newSessionId,
};

const legacySessionRuntime: AgentSessionRuntime = {
  ...sharedSessionRuntime,
  createSocket: (options) => new WebSocketClient(options),
  getState: getSessionState,
};

const acpSessionRuntime: AgentSessionRuntime = {
  ...sharedSessionRuntime,
  createSocket: (options) => new AcpChatSocket(options),
};

function dashboardSessionRuntime(): AgentSessionRuntime {
  const transport = document.querySelector?.('meta[name="zeroclaw-chat-transport"]')?.getAttribute('content');
  return transport === 'acp' ? acpSessionRuntime : legacySessionRuntime;
}

/** How often a page that shows a turn running on the gateway, but not on its
 * own socket, asks whether that turn has ended. */
export const DETACHED_TURN_POLL_MS = 2_000;

/** How long one such check may take. A check without an answer by then reads
 * as "not running", like a failed one, so a stuck request cannot keep the page
 * waiting on it. */
export const STATE_CHECK_TIMEOUT_MS = 10_000;

/** Resolves after `ms`, or as soon as `signal` aborts. */
function delay(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    if (signal.aborted) {
      resolve();
      return;
    }
    const done = () => {
      clearTimeout(timer);
      signal.removeEventListener('abort', done);
      resolve();
    };
    const timer = setTimeout(done, ms);
    signal.addEventListener('abort', done, { once: true });
  });
}

/** Shared empty array so panes with no siblings keep a stable context value. */
const NO_RESERVED_SESSIONS: readonly string[] = [];

export function AgentProvider({
  agentAlias,
  initialSessionId,
  reservedSessionIds,
  onSessionChange,
  children,
  sessionRuntime = dashboardSessionRuntime(),
}: AgentProviderProps) {
  // The conversation this provider is showing. State, not a ref: switching it
  // is what re-runs hydration and rebuilds the socket, which is how one agent
  // serves several independent conversations.
  const [sessionId, setSessionId] = useState(
    () => initialSessionId ?? getActiveSessionId(agentAlias),
  );
  const [messages, setMessages] = useState<ChatMessage[]>(() => {
    if (!keepsLocalTranscripts()) return [];
    const persisted = loadChatHistory(sessionId);
    return persisted.length > 0 ? persistedToUiMessages(persisted) : [];
  });
  const [hydratedTranscript, setHydratedTranscript] = useState<{
    sessionId: string;
    version: number;
  } | null>(null);
  // Whether the gateway stores transcripts, as reported by the hydration fetch.
  // Null until the first answer. When false there is no server-side record of a
  // conversation, so switching away from one strands it — the picker uses this
  // to withhold the controls that would do that.
  const [sessionPersistence, setSessionPersistence] = useState<boolean | null>(null);
  const [connected, setConnected] = useState(false);
  const [connectionBlock, setConnectionBlock] = useState<'limit' | 'active' | null>(null);
  // Fixed for the provider's life: a re-auth as another account reloads.
  const [perSocket] = useState(conversationPerSocket);
  // With one conversation per socket, none is open until a message starts
  // one. Each start gets a fresh ID so ACP cannot resume the previous chat.
  const [startsConversationOnSend, setStartsConversationOnSend] = useState(perSocket);
  const [scopedSessionId, setScopedSessionId] = useState<string | null>(null);
  // The gateway's id for the open conversation (from `session_start`): what
  // the stop button aborts. The page's own `sessionId` names nothing there.
  const conversationIdRef = useRef<string | null>(null);
  const closingScopedSocketRef = useRef<SessionSocket | null>(null);
  // A message that starts a conversation, shown at once and sent once the
  // conversation exists, so a refusal at the limit can't lose it.
  const pendingSendRef = useRef<string | null>(null);
  const [unsentMessage, setUnsentMessage] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [typing, setTyping] = useState(false);
  const [streamingContent, setStreamingContent] = useState('');
  const [streamingThinking, setStreamingThinking] = useState('');
  const [currentModel, setCurrentModel] = useState<string | null>(null);
  const [availableModels, setAvailableModels] = useState<string[]>([]);
  const [codexUsageAvailable, setCodexUsageAvailable] = useState(false);
  const [routeReady, setRouteReady] = useState(false);
  const [activeRoute, setActiveRoute] = useState(EMPTY_ACTIVE_ROUTE);
  const [liveConversationUsage, setLiveConversationUsage] = useState(EMPTY_LIVE_USAGE);
  const [modelLoading, setModelLoading] = useState(false);
  const [modelInfoVersion, setModelInfoVersion] = useState(0);
  const [sessionListVersion, setSessionListVersion] = useState(0);
  // Bumped to reload the transcript after a socket that closed mid-turn opens
  // again: the turn may have finished on the server while no socket listened.
  const [transcriptVersion, setTranscriptVersion] = useState(0);
  // A switch or reload makes the old transcript unavailable in the same
  // render. The composer and storage mirror must wait for the new load.
  const hydrated = hydratedTranscript?.sessionId === sessionId
    && hydratedTranscript.version === transcriptVersion;
  const resyncOnOpenRef = useRef(false);
  const replayedCompletionRef = useRef<ReplayedCompletion | null>(null);
  // Set while the page shows a turn that runs on the gateway but streams to
  // no socket of this page (its socket closed mid-turn, or the page loaded
  // while it ran). Aborting it ends the watch without a reload: the next
  // hydration, a conversation switch or clear, a model switch, unmount and
  // the close of the socket do that (the reopen reloads and asks again).
  const detachedTurnWatchRef = useRef<AbortController | null>(null);
  // The turn the current watch shows, so Stop can tell which turn the gateway
  // disowned. Set only while `detachedTurnWatchRef` holds the same watch.
  const watchedTurnRef = useRef<{ watch: AbortController; sid: string; turnId: string } | null>(null);
  // The watched turn Stop got `no_active_response` for. The gateway also says
  // that in the moment between a turn's end and its `idle` write, so this is
  // only a suspicion until two checks that both started after the refusal
  // still read the same turn running. Only the in-process route can refuse
  // here: the core's abort, which also says it for a turn it will not stop,
  // serves scoped accounts only, and their pages are `perSocket` and never
  // watch a turn.
  const stopRefusedRef = useRef<
    { watch: AbortController; turnId: string; confirmations: number } | null
  >(null);
  // Turns whose stored state still read `running` after the gateway said it
  // was not running them (a state write that failed): per conversation, that
  // turn id. A later load does not lock the composer on that turn again; a
  // turn with another id still does. Dropped once the conversation reads
  // anything else.
  const disownedTurnsRef = useRef(new Map<string, string>());
  // Set while a hydration may still start such a watch: from its first state
  // check until it has loaded the transcript. A clear or model switch in that
  // window aborts it, so a late `running` answer cannot start a watch the
  // page no longer wants. Kept apart from `detachedTurnWatchRef` because a
  // conversation switch leaves only a watched turn running.
  const pendingTurnCheckRef = useRef<AbortController | null>(null);
  // What the current reload's first state check has said: `pending` until it
  // answers. During a conversation's first turn the gateway has stored
  // nothing yet, so a `session_start` reporting no stored messages means the
  // conversation started over only when no turn is running there.
  const reloadTurnCheckRef = useRef<
    { watch: AbortController; state: 'pending' | 'running' | 'idle' } | null
  >(null);
  // Set from a reopen until its reload has started that check: a
  // `session_start` can arrive before the reload has begun.
  const reloadDueRef = useRef(false);
  // Conversation whose started-over notice waits for the reload to settle.
  // A `session_start` reporting no stored messages while the reload's state
  // check is out, or while a failed load waits for its retry, defers the
  // decision; that load applies it once the gateway's answer is known.
  const pendingStartedOverRef = useRef<string | null>(null);
  // The last definite answer on whether the gateway stores transcripts.
  // `sessionPersistence` is null again while each reload is in flight, and a
  // `session_start` arriving then still needs to know.
  const serverKeepsTranscriptsRef = useRef<boolean | null>(null);
  // `session_start` frames seen, so a transcript request can tell whether a
  // socket opened its conversation while the request was out.
  const sessionStartsRef = useRef(0);
  // Conversation whose transcript failed to load; its next `session_start`
  // loads it again.
  const hydrationFailedRef = useRef<string | null>(null);
  const [pendingApproval, setPendingApproval] = useState<PendingApproval | null>(null);
  // Context window tracking (from "done" WS frames).
  const [contextLimits, setContextLimits] = useState(EMPTY_CONTEXT_LIMITS);
  // Count and provenance move together, including batched socket frames.
  const [contextInput, setContextInput] = useState(EMPTY_CONTEXT_INPUT);

  const wsRef = useRef<SessionSocket | null>(null);
  // Canonical per-turn stream state. Every production transition that mutates
  // it goes through reduceTurnFrame, which is exercised directly by the
  // frame-sequence regression suite.
  const turnStreamStateRef = useRef<TurnStreamState>(initialTurnStreamState());
  const pendingModelSwitchRef = useRef<string | null>(null);
  // A session navigation can open another socket while the config PUT is in
  // flight. Only an open that happens after the write committed proves the
  // live Agent was constructed with the requested model.
  const modelSwitchConfigCommittedRef = useRef(false);
  const modelSwitchSocketRef = useRef<SessionSocket | null>(null);
  const switchTimeoutRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const wsVersionRef = useRef(0);
  // Socket generation that delivered the live `approval_request`, or null.
  // A parked approval dies with the socket that carried it (the gateway
  // auto-denies the request_id when that socket closes), so only that socket's
  // close may clear the banner; a stale close must not wipe an approval a
  // newer socket owns. See the onClose handler in attachSocketCallbacks.
  const approvalSocketVersionRef = useRef<number | null>(null);
  const localMessageMutationVersionRef = useRef(0);
  // Bumped by transcript replacements/removals that must still fence an
  // in-flight hydration fetch; appends and in-place updates merge with it.
  const hydrationFenceVersionRef = useRef(0);
  // Rebuild callbacks intentionally retain the dependency shape already on
  // master. These mirrors still make their async work use the latest session
  // and injected runtime after a conversation switch.
  const activeSessionIdRef = useRef(sessionId);
  const sessionPersistenceRef = useRef(sessionPersistence);
  const typingRef = useRef(typing);
  const sessionRuntimeRef = useRef(sessionRuntime);
  const messagesRef = useRef(messages);
  activeSessionIdRef.current = sessionId;
  sessionPersistenceRef.current = sessionPersistence;
  typingRef.current = typing;
  messagesRef.current = messages;
  sessionRuntimeRef.current = sessionRuntime;

  // Prime the model-provider catalog once so error formatting can resolve
  // display names from the backend registry rather than a local shadow list.
  useEffect(() => {
    void primeModelProviderCatalog();
  }, []);

  // The server holds nothing for this page's conversation, yet the transcript
  // shows messages: the server started it over (it was closed to make room for
  // another, or a restart ended it). Those messages are no longer its context,
  // so they must not look like it.
  const showStartedOver = useCallback(() => {
    localMessageMutationVersionRef.current += 1;
    hydrationFenceVersionRef.current += 1;
    if (keepsLocalTranscripts()) saveChatHistory(activeSessionIdRef.current, []);
    setMessages([
      {
        id: generateUUID(),
        role: 'agent',
        content: t('agent.conversation_started_over'),
        timestamp: new Date(),
        ephemeral: true,
        notice: true,
      },
    ]);
    setContextInput(EMPTY_CONTEXT_INPUT);
  }, []);

  // A `session_start` reporting no stored messages cannot tell, on its own,
  // between a conversation the gateway started over and its first turn still
  // running (nothing is stored until a turn ends). While the reload is
  // mid-flight its load makes that call; defer the decision here. Never
  // defer for a check that already saw a running turn: that conversation is
  // known to exist and its watch shows the turn.
  const deferStartedOverDecision = (
    sid: string | null,
    reloadDue = false,
  ): 'deferred' | 'running' | 'now' => {
    // A check that already confirmed a running turn: the conversation is
    // known to exist, its watch shows the turn. No notice.
    if (reloadTurnCheckRef.current?.state === 'running') return 'running';
    if (
      sid !== null
      && (
        reloadDue
        || reloadTurnCheckRef.current?.state === 'pending'
        || hydrationFailedRef.current === sid
      )
    ) {
      pendingStartedOverRef.current = sid;
      return 'deferred';
    }
    // No reload in flight: nothing will answer later, decide now.
    return 'now';
  };

  // Apply a deferred notice decision once the load has settled. Whether the
  // conversation exists is judged from what the load itself saw, so a stale
  // flag can never invent a notice. True means the notice was shown.
  const runStartedOverDecision = (
    sid: string | null,
    sawStore: boolean,
    sawMessages: boolean,
  ): boolean => {
    const fire = pendingStartedOverRef.current === sid;
    pendingStartedOverRef.current = null;
    if (
      fire
      && sid !== null
      && sid === activeSessionIdRef.current
      && sawStore
      && !sawMessages
      && !typingRef.current
      && messagesRef.current.some((m) => !m.ephemeral)
    ) {
      showStartedOver();
      return true;
    }
    return false;
  };

  // Hydrate chat from server (preferred) or localStorage fallback. Re-runs on
  // every session switch, which is what rehydrates the transcript of the
  // conversation the operator just selected.
  useEffect(() => {
    const sid = sessionId;
    const replay = replayedCompletionRef.current?.sessionId === sid
      ? replayedCompletionRef.current
      : undefined;
    const hydrationStartedAtFenceVersion = hydrationFenceVersionRef.current;
    const hydrationStartedAtMutationVersion = localMessageMutationVersionRef.current;
    const sessionStartsAtRequest = sessionStartsRef.current;
    let cancelled = false;
    // This conversation's browser copy, read before the mirror effect can
    // overwrite it: the mirror stays idle until this load finishes. Unlike
    // `messages`, which a session switch has just emptied, it still holds a
    // prompt the gateway has not committed yet.
    const browserCopy = persistedToUiMessages(loadChatHistory(sid));

    // Nothing to load: the conversation lives only as long as its socket.
    if (perSocket) {
      setSessionPersistence(false);
      setHydratedTranscript({ sessionId: sid, version: transcriptVersion });
      return;
    }

    const hydrationBaselineById = new Map<string, ChatMessage>();
    for (const message of messagesRef.current) hydrationBaselineById.set(message.id, message);
    for (const message of browserCopy) {
      if (!hydrationBaselineById.has(message.id)) hydrationBaselineById.set(message.id, message);
    }
    const hydrationBaselineMessages = [...hydrationBaselineById.values()];
    const splitBaselineChanges = (previous: ChatMessage[]) => {
      const updated: ChatMessage[] = [];
      const late = previous.filter((message) => {
        const baseline = hydrationBaselineById.get(message.id);
        if (baseline === undefined) return true;
        if (baseline !== message) updated.push(message);
        return false;
      });
      return { late, updated };
    };
    // On-screen messages that did not come from stored history (early pushes,
    // cron results, notices) may not be in a newly fetched snapshot.
    const preservedLiveMessages = (previous: ChatMessage[]) =>
      previous.filter((message) => {
        const baseline = hydrationBaselineById.get(message.id);
        return baseline !== undefined
          && baseline === message
          && message.fromHistory !== true;
      });
    const mergeIntoHydration = (
      base: ChatMessage[],
      pending: ChatMessage[],
      updated: ChatMessage[],
      lateBaseline: ChatMessage[] = hydrationBaselineMessages,
    ): ChatMessage[] => {
      const baselineIds = new Set(hydrationBaselineMessages.map((message) => message.id));
      const anchorBase = [
        ...base,
        ...pending.filter(
          (message) => message.fromHistory === true && baselineIds.has(message.id),
        ),
      ];
      const withLate = appendLateHydrationMessages(
        base,
        lateBaseline,
        pending,
      );
      return mergeHydrationBaselineUpdates(
        withLate,
        hydrationBaselineMessages,
        updated,
        anchorBase,
      );
    };
    const restoreCachedTranscript = (previous: ChatMessage[]): ChatMessage[] => {
      if (!keepsLocalTranscripts()) return previous;
      const persisted = loadChatHistory(sid);
      if (persisted.length === 0) return previous;
      const cached: ChatMessage[] = persistedToUiMessages(persisted);
      if (previous.length === 0) return cached;
      // A reconnect keeps the live transcript, which can exceed the bounded
      // cache. Only a transcript that does not contain the cached rows needs
      // them restored around its early pushes.
      const previousIds = new Set(previous.map((message) => message.id));
      if (
        previous.length >= cached.length
        && cached.every((message) => previousIds.has(message.id))
      ) {
        return previous;
      }
      return appendLateHydrationMessages(cached, hydrationBaselineMessages, previous);
    };

    // Session management is a capability, not an optimistic default. Every
    // hydration starts unknown and only an affirmative gateway response opens
    // the transition actions.
    setSessionPersistence(null);
    setHydratedTranscript(null);
    hydrationFailedRef.current = null;
    if (pendingStartedOverRef.current !== sid) pendingStartedOverRef.current = null;
    const watch = new AbortController();
    // Whether the gateway is still running this conversation's turn. Any
    // failure, including the 404 of a gateway without session persistence,
    // reads as no: the page then keeps its single transcript load. So does a
    // check without an answer by its deadline, or one the watch ends: each
    // check is cancelled and stops being awaited, whatever its request does.
    let runningTurnId = '';
    const getState = sessionRuntime.getState?.bind(sessionRuntime);
    const turnStillRunning = async (): Promise<boolean> => {
      if (!getState || watch.signal.aborted) return false;
      // Only a check that starts after Stop's refusal may confirm it: one
      // already out may carry an answer the gateway gave before the turn ended.
      const refusedAtStart = stopRefusedRef.current;
      const check = new AbortController();
      const end = () => check.abort();
      const deadline = setTimeout(end, STATE_CHECK_TIMEOUT_MS);
      watch.signal.addEventListener('abort', end);
      try {
        const ended = new Promise<never>((_, reject) => {
          check.signal.addEventListener('abort', () => reject(new Error('state check ended')));
        });
        const res = await Promise.race([getState(sid, check.signal), ended]);
        const turnId = res.state === 'running' ? res.turn_id ?? '' : null;
        const disowned = disownedTurnsRef.current.get(sid);
        if (disowned !== undefined && disowned !== turnId) disownedTurnsRef.current.delete(sid);
        if (turnId === null) return false;
        if (disowned === turnId) return false;
        if (
          refusedAtStart
          && refusedAtStart === stopRefusedRef.current
          && refusedAtStart.watch === watch
        ) {
          if (refusedAtStart.turnId !== turnId) {
            // Another turn runs now: the refusal was about the one that ended.
            stopRefusedRef.current = null;
          } else if (++refusedAtStart.confirmations >= 2) {
            // Still `running`, twice, after the gateway said it runs no turn
            // here: the stored state is stale. End the watch like a finished turn.
            stopRefusedRef.current = null;
            disownedTurnsRef.current.set(sid, turnId);
            return false;
          }
        }
        runningTurnId = turnId;
        if (watchedTurnRef.current?.watch === watch) {
          watchedTurnRef.current = { watch, sid, turnId };
        }
        return true;
      } catch {
        return false;
      } finally {
        clearTimeout(deadline);
        watch.signal.removeEventListener('abort', end);
      }
    };

    (async () => {
      let watching = false;
      pendingTurnCheckRef.current = watch;
      reloadTurnCheckRef.current = { watch, state: 'pending' };
      reloadDueRef.current = false;
      try {
        // Ask before loading the transcript. The gateway stores a turn before
        // it leaves `running`, so a turn that ends after this answer is either
        // in the transcript or caught by the watch; asked afterwards, a turn
        // ending between the two reads would leave its answer unloaded.
        const runningBeforeLoad = await turnStillRunning();
        if (cancelled) return;
        reloadTurnCheckRef.current = { watch, state: runningBeforeLoad ? 'running' : 'idle' };
        // A running turn means the gateway still has the conversation: a
        // notice deferred before the check answered was about a live turn.
        if (runningBeforeLoad) pendingStartedOverRef.current = null;
        const res = await sessionRuntime.getMessages(sid);
        if (cancelled) return;
        serverKeepsTranscriptsRef.current = res.session_persistence;
        setSessionPersistence(res.session_persistence);
        const fenceChanged = hydrationFenceVersionRef.current !== hydrationStartedAtFenceVersion;
        if (res.session_persistence) {
          if (!fenceChanged) {
            const completedReplay = replayedCompletionRef.current === replay ? replay : undefined;
            if (completedReplay) replayedCompletionRef.current = null;
            const snapshotUsers = res.messages
              .filter((row) => row.role === 'user')
              .map((row) => row.content);
            const hydrated = persistedToUiMessages(mapServerMessagesToPersisted(res.messages));
            const tail = uncommittedLocalTail(snapshotUsers, browserCopy);
            const replayFailure = completedReplay?.failure;
            if (localMessageMutationVersionRef.current === hydrationStartedAtMutationVersion) {
              // The gateway commits a turn's prompt only when the turn ends, so a
              // reload or a round trip to another conversation mid-turn fetches a
              // snapshot that predates the prompt this browser already showed.
              // Keep that uncommitted tail instead of replacing it. A live push
              // or notice already on screen before this reload started is not in
              // the fetched snapshot either, so keep it too.
              setMessages((previous) => {
                const live = preservedLiveMessages(previous);
                if (live.length === 0) {
                  return [
                    ...(getState ? hydrated : preserveAcpChatDetails(hydrated, previous, completedReplay)),
                    ...tail,
                    ...(replayFailure ? [replayFailure] : []),
                  ];
                }
                const tailIds = new Set(tail.map((message) => message.id));
                const liveIds = new Set(live.map((message) => message.id));
                const selectedIds = new Set([...tailIds, ...liveIds]);
                const previousIds = new Set(previous.map((message) => message.id));
                const pending = [
                  ...tail.filter((message) => !previousIds.has(message.id)),
                  ...previous.filter((message) => selectedIds.has(message.id)),
                ];
                const base: ChatMessage[] = getState
                  ? hydrated
                  : preserveAcpChatDetails(hydrated, previous, completedReplay);
                const lateBaseline = hydrationBaselineMessages.filter(
                  (message) => !liveIds.has(message.id),
                );
                return [
                  ...mergeIntoHydration(base, pending, [], lateBaseline),
                  ...(
                    replayFailure && !previousIds.has(replayFailure.id) ? [replayFailure] : []
                  ),
                ];
              });
            } else {
              // A pushed session message or cron result can arrive while this
              // fetch is pending. Keep it instead of discarding the fetched
              // history; clear/delete retain the old fence above.
              setMessages((previous) => {
                const tailIds = new Set(tail.map((message) => message.id));
                const { late, updated } = splitBaselineChanges(previous);
                const live = preservedLiveMessages(previous);
                const updatedIds = new Set(updated.map((message) => message.id));
                const selectedIds = new Set([
                  ...tailIds,
                  ...late.map((message) => message.id),
                  ...live.map((message) => message.id),
                ]);
                const previousIds = new Set(previous.map((message) => message.id));
                const pending = [
                  ...tail.filter((message) => !previousIds.has(message.id)),
                  ...previous.filter(
                    (message) => selectedIds.has(message.id) && !updatedIds.has(message.id),
                  ),
                ];
                const liveIds = new Set(live.map((message) => message.id));
                const lateBaseline = hydrationBaselineMessages.filter(
                  (message) => !liveIds.has(message.id),
                );
                const base: ChatMessage[] = getState
                  ? hydrated
                  : preserveAcpChatDetails(hydrated, hydrationBaselineMessages, completedReplay);
                return [
                  ...mergeIntoHydration(base, pending, updated, lateBaseline),
                  ...(
                    replayFailure && !previousIds.has(replayFailure.id) ? [replayFailure] : []
                  ),
                ];
              });
            }
          }
          // A turn running on the gateway may not be in this snapshot, and its
          // answer will not reach this page's socket. Show it as running before
          // the composer unlocks, instead of offering to send into it, unless
          // a clear or model switch has ended the watch since.
          if (runningBeforeLoad && !watch.signal.aborted && !typingRef.current) {
            watching = true;
            detachedTurnWatchRef.current = watch;
            watchedTurnRef.current = { watch, sid, turnId: runningTurnId };
            typingRef.current = true;
            setTyping(true);
          }
        } else if (!fenceChanged) {
          setMessages(restoreCachedTranscript);
        }
        // The notice a `session_start` deferred is judged here, from what
        // this load itself saw: a store still empty at the end of a check
        // that found no running turn means the gateway did start over; a
        // turn that ended during the check is stored by now and loads, no
        // notice.
        runStartedOverDecision(
          sid,
          res.session_persistence === true,
          res.messages.length > 0,
        );
      } catch {
        if (!cancelled) {
          hydrationFailedRef.current = sid;
          setSessionPersistence(null);
          const fenceChanged = hydrationFenceVersionRef.current !== hydrationStartedAtFenceVersion;
          if (!fenceChanged) setMessages(restoreCachedTranscript);
          // A conversation the socket creates isn't on the server until the
          // socket opens it. If that happened while this request was out, the
          // refusal may predate it: ask again.
          if (sessionStartsRef.current !== sessionStartsAtRequest) {
            // That retry decides a notice deferred to this load.
            setTranscriptVersion((v) => v + 1);
          } else {
            // Nothing retries now, so nothing would decide: drop the deferred
            // notice rather than let a later load fire it without a fresh
            // `session_start`. The next `session_start` decides again.
            pendingStartedOverRef.current = null;
          }
        }
      } finally {
        if (pendingTurnCheckRef.current === watch) pendingTurnCheckRef.current = null;
        if (reloadTurnCheckRef.current?.watch === watch) reloadTurnCheckRef.current = null;
        if (!cancelled) setHydratedTranscript({ sessionId: sid, version: transcriptVersion });
      }

      if (!watching) return;
      // Ask until the turn leaves `running`. The watch ends without a reload
      // when it is aborted: by the next hydration, a conversation switch or
      // clear, unmount, or a close of the socket (whose reopen reloads).
      do {
        await delay(DETACHED_TURN_POLL_MS, watch.signal);
        // A check once the watch has ended answers no, without a request.
      } while (await turnStillRunning());
      // Aborted while the last check was out: whatever it said is not ours.
      if (watch.signal.aborted) return;
      // The gateway leaves `running` only after it has stored the turn, so
      // this load has the answer.
      detachedTurnWatchRef.current = null;
      typingRef.current = false;
      setTyping(false);
      setTranscriptVersion((v) => v + 1);
    })();

    return () => {
      cancelled = true;
      watch.abort();
      // Every path that re-runs this effect mid-watch has already ended the
      // watch; should one not have, its lock must not outlive it.
      if (detachedTurnWatchRef.current === watch) {
        detachedTurnWatchRef.current = null;
        typingRef.current = false;
        setTyping(false);
      }
      if (watchedTurnRef.current?.watch === watch) watchedTurnRef.current = null;
      if (stopRefusedRef.current?.watch === watch) stopRefusedRef.current = null;
    };
  }, [sessionId, sessionRuntime, transcriptVersion, perSocket, showStartedOver]);

  // Mirror transcript to localStorage (bounded); server remains source of truth when persistence is on
  useEffect(() => {
    if (!hydrated || !keepsLocalTranscripts()) return;
    saveChatHistory(sessionId, uiMessagesToPersisted(messages));
  }, [messages, hydrated, sessionId]);

  // Auto-clear a pending approval when its timeout elapses on the backend.
  // The gateway auto-denies after `timeout_secs`; without this effect the
  // banner would linger indefinitely if the user just walked away. Add a
  // small grace buffer so the user is not penalised for last-second clicks.
  useEffect(() => {
    if (!pendingApproval) return;
    const elapsed = Date.now() - pendingApproval.receivedAt;
    const remainingMs = pendingApproval.timeoutSecs * 1000 - elapsed + 500;
    if (remainingMs <= 0) {
      setPendingApproval(null);
      return;
    }
    const id = setTimeout(() => {
      setPendingApproval((current) =>
        current && current.requestId === pendingApproval.requestId ? null : current,
      );
    }, remainingMs);
    return () => clearTimeout(id);
  }, [pendingApproval]);

  const foldTurnStream = useCallback((frame: TurnStreamFrame) => {
    const result = reduceTurnFrame(turnStreamStateRef.current, frame);
    turnStreamStateRef.current = result.state;
    return result;
  }, []);

  // The initial history read may already include the completed turn. Use
  // saved text exactly once and keep details delivered only on the socket.
  const refreshReplayedTurn = useCallback((outcome: CompletionOutcome | null, failure?: ChatMessage) => {
    replayedCompletionRef.current = {
      sessionId: activeSessionIdRef.current,
      content: outcome?.kind === 'commit' ? outcome.content : '',
      thinking: outcome?.kind === 'commit' ? outcome.thinking : undefined,
      failure,
    };
    setTranscriptVersion((version) => version + 1);
  }, []);

  // An account change must also discard figures retained outside the popover.
  useEffect(() => {
    let token = getToken();
    let account = getOidcSession();
    const clear = () => {
      const nextToken = getToken();
      const next = getOidcSession();
      if (token === nextToken && account?.principal_id === next?.principal_id
        && account?.provider === next?.provider && account?.admin === next?.admin
        && account?.features.operator_pages === next?.features.operator_pages) return;
      token = nextToken;
      account = next;
      setLiveConversationUsage(EMPTY_LIVE_USAGE);
      setActiveRoute((current) => ({ ...current, lastServingCostUsd: null }));
    };
    const unsubscribe = subscribeOidcSession(clear);
    window.addEventListener(AUTH_EVENTS.credentialsChanged, clear);
    window.addEventListener('storage', clear);
    return () => {
      unsubscribe();
      window.removeEventListener(AUTH_EVENTS.credentialsChanged, clear);
      window.removeEventListener('storage', clear);
    };
  }, []);

  // A new primary makes the last turn's serving route say nothing about it.
  const applyPrimaryRoute = useCallback((route: WsMessage['active_route']) => {
    if (!route) return;
    setActiveRoute((current) => {
      const same = current.primaryProviderRef === route.primary_provider_ref
        && current.primaryModel === route.primary_model;
      return {
        ...(same ? current : EMPTY_ACTIVE_ROUTE),
        primaryProviderRef: route.primary_provider_ref,
        primaryModel: route.primary_model,
        promptRouted: route.prompt_routed,
      };
    });
  }, []);

  // Centralised WebSocket message handler — reused across initial connect and reconnects.
  const handleWsMessage = useCallback((msg: WsMessage) => {
    switch (msg.type) {
      case 'session_start': {
        if (perSocket) {
          conversationIdRef.current = msg.session_id ?? null;
          setConnected(true);
          const pending = pendingSendRef.current;
          if (pending !== null) {
            try {
              wsRef.current?.sendMessage(pending);
            } catch {
              // The socket started closing before this start was handled, so
              // the message never went out. It stays pending: the close that
              // follows gives it back to the composer, with its notice.
              break;
            }
            pendingSendRef.current = null;
            setTyping(true);
            foldTurnStream({ type: 'turn_start' });
          }
          break;
        }
        sessionStartsRef.current += 1;
        setCodexUsageAvailable(msg.codex_usage_available === true);
        applyPrimaryRoute(msg.active_route);
        setRouteReady(true);
        // The server holds nothing for this socket's conversation, yet the
        // transcript shows messages: the server started it over (it was
        // closed to make room for another, or a restart ended it). Those
        // messages are no longer its context, so they must not look like it.
        if (
          serverKeepsTranscriptsRef.current === true
          && msg.message_count === 0
          && !typingRef.current
          && messagesRef.current.some((m) => !m.ephemeral)
        ) {
          // A reload whose state check is still out, or a failed load about
          // to retry, decides once the gateway's answer is known. A check
          // that already saw a running turn confirms the conversation.
          if (
            deferStartedOverDecision(activeSessionIdRef.current, reloadDueRef.current)
            === 'now'
          ) {
            showStartedOver();
          }
        }
        // A transcript that failed to load, typically because the
        // conversation didn't exist until this socket opened it, loads now.
        if (hydrationFailedRef.current === activeSessionIdRef.current) {
          setTranscriptVersion((v) => v + 1);
        }
        break;
      }

      case 'connected':
        break;

      case 'codex_usage_status':
        // A config change moved this idle chat's route onto or off Codex.
        if (!perSocket) applyPrimaryRoute(msg.active_route);
        if (!perSocket && typeof msg.codex_usage_available === 'boolean') {
          setCodexUsageAvailable(msg.codex_usage_available);
        }
        if (!perSocket && (msg.active_route || typeof msg.codex_usage_available === 'boolean')) {
          setRouteReady(true);
        }
        break;

      case 'thinking': {
        setTyping(true);
        const { state } = foldTurnStream({ type: 'thinking', content: msg.content });
        setStreamingThinking(state.pendingThinking);
        break;
      }

      case 'chunk': {
        setTyping(true);
        const { state } = foldTurnStream({ type: 'chunk', content: msg.content });
        setStreamingContent(state.pendingContent);
        break;
      }

      case 'chunk_reset':
        // Server signals that the authoritative done message follows.
        // Snapshot thinking before clearing display state.
        foldTurnStream({ type: 'chunk_reset' });
        setStreamingContent('');
        setStreamingThinking('');
        break;

      case 'session_message': {
        if (!msg.content) break;
        localMessageMutationVersionRef.current += 1;
        setMessages((previous) => [...previous, {
          id: generateUUID(),
          role: 'agent',
          content: msg.content ?? '',
          timestamp: msg.timestamp ? new Date(msg.timestamp) : new Date(),
          markdown: true,
        }]);
        break;
      }

      case 'turn_reset':
        foldTurnStream({ type: 'reset' });
        setStreamingContent('');
        setStreamingThinking('');
        setTyping(false);
        resyncOnOpenRef.current = true;
        break;

      case 'message':
      case 'done': {
        const { completion: outcome } = foldTurnStream({
          type: msg.type,
          full_response: msg.full_response,
          content: msg.content,
        });
        if (msg.replayed_completion && !perSocket) {
          refreshReplayedTurn(outcome);
        } else if (outcome?.kind === 'commit') {
          // `commit` includes reasoning-only turns: empty content but present
          // thinking, so the turn renders instead of vanishing silently.
          localMessageMutationVersionRef.current += 1;
          setMessages((prev) => [
            ...prev,
            {
              id: generateUUID(),
              role: 'agent',
              content: outcome.content,
              thinking: outcome.thinking,
              markdown: true,
              timestamp: new Date(),
            },
          ]);
        } else if (outcome?.kind === 'diagnostic') {
          // Clean completion with nothing at all — surface a one-off notice so
          // the turn does not disappear. Mirrors zerocode's zc-turn-no-output
          // fallback. `skip` (empty + tool calls ran) renders nothing.
          localMessageMutationVersionRef.current += 1;
          setMessages((prev) => [
            ...prev,
            {
              id: generateUUID(),
              role: 'agent',
              content: t('agent.turn_no_output'),
              timestamp: new Date(),
              ephemeral: true,
            },
          ]);
        }
        // Extract context window info from "done" frame (sent by gateway).
        if (msg.type === 'done') {
          setContextLimits(contextLimitsFromDoneFrame(msg));
          setContextInput((current) => contextInputFromDoneFrame(current, msg));
          if (!perSocket && typeof msg.codex_usage_available === 'boolean') {
            setCodexUsageAvailable(msg.codex_usage_available);
          }
          if (!perSocket) {
            applyPrimaryRoute(msg.active_route);
            const servingRef = msg.last_serving_provider_ref ?? msg.provider_ref ?? null;
            const servingModel = msg.last_serving_model ?? msg.model ?? null;
            setActiveRoute((current) => ({
              ...current,
              // Without `active_route`, the turn-start ref is the primary.
              ...(!msg.active_route && msg.provider && msg.provider !== current.primaryProviderRef
                ? { primaryProviderRef: msg.provider, primaryModel: null, promptRouted: false }
                : {}),
              lastServingProviderRef: servingRef,
              lastServingModel: servingModel,
              lastServingCostUsd: servingRouteCost(
                msg.usage_by_provider, msg.last_serving_provider_ref ?? null, msg.last_serving_model ?? null,
              ),
            }));
            const entries = msg.usage_by_provider ?? [];
            if (entries.length > 0) {
              setLiveConversationUsage((current) => entries.reduce(
                (total, entry) => ({
                  ...total,
                  inputTokens: total.inputTokens + entry.input_tokens,
                  outputTokens: total.outputTokens + entry.output_tokens,
                  cachedInputTokens: total.cachedInputTokens + entry.cached_input_tokens,
                  costUsd: total.costUsd + entry.cost_usd,
                }),
                { ...current, turnCount: current.turnCount + 1 },
              ));
            }
          }
        }
        setStreamingContent('');
        setStreamingThinking('');
        setTyping(false);
        break;
      }

      case 'tool_call': {
        const { state } = foldTurnStream({
          type: 'tool_call',
          hasName: Boolean(msg.name),
        });
        // Defense in depth: the chat WebSocket shares a broadcast
        // bus with observability telemetry, whose `tool_call` frames have a
        // different shape (`tool`/`duration_ms`/`success`) and carry no `name`.
        // Such a frame would otherwise produce a permanent "unknown" tool card
        // with a spinner that never resolves (no matching `tool_result`). The
        // backend already filters these out, but ignore them here too so a
        // malformed telemetry frame can never render a stuck card.
        if (!msg.name) {
          break;
        }
        const toolName = msg.name;
        const toolArgs = msg.args;
        localMessageMutationVersionRef.current += 1;
        setMessages((prev) => {
          const argsKey = JSON.stringify(toolArgs ?? {});
          if (state.pendingContent) {
            const isDuplicate = prev.some(
              (m) => m.toolCall
                && m.toolCall.output === undefined
                && m.toolCall.name === toolName
                && JSON.stringify(m.toolCall.args ?? {}) === argsKey,
            );
            if (isDuplicate) return prev;
          }

          return [
            ...prev,
            {
              id: generateUUID(),
              role: 'agent' as const,
              content: `${t('agent.tool_call_prefix')} ${toolName}(${argsKey})`,
              toolCall: { name: toolName, args: toolArgs, id: msg.id },
              timestamp: new Date(),
            },
          ];
        });
        break;
      }

      case 'tool_result': {
        // Defense in depth: mirrors the `tool_call` guard
        // above. Observability `tool_result`-shaped telemetry would otherwise
        // overwrite the most recent pending tool card with an empty output.
        if (!msg.name) {
          break;
        }
        const toolName = msg.name;
        const resultId = msg.id;
        localMessageMutationVersionRef.current += 1;
        setMessages((prev) => {
          // Correlate the result to its pending card by gateway tool_call_id so
          // out-of-order parallel results land on the right card; see
          // resolveToolResultIndex for the id-less fallback.
          const sameIdIdx = resultId !== undefined
            ? toolCardIndexByResultId(prev, resultId)
            : -1;
          const idx = sameIdIdx !== -1 ? sameIdIdx : resolveToolResultIndex(prev, resultId);
          if (idx !== -1) {
            const updated = [...prev];
            const existing = prev[idx]!;
            updated[idx] = {
              ...existing,
              toolCall: { ...existing.toolCall!, output: msg.output ?? '' },
            };
            return updated;
          }
          if (keepsLocalTranscripts()) {
            const cached = persistedToUiMessages(loadChatHistory(activeSessionIdRef.current));
            const cachedIdx = resultId !== undefined
              ? toolCardIndexByResultId(cached, resultId)
              : resolveToolResultIndex(cached, resultId);
            if (cachedIdx !== -1) {
              const card = cached[cachedIdx]!;
              const updatedCard = {
                ...card,
                toolCall: { ...card.toolCall!, output: msg.output ?? '' },
              };
              const cachedOrder = new Map(cached.map((message, index) => [message.id, index]));
              let insertAt = 0;
              for (let i = 0; i < prev.length; i += 1) {
                const order = cachedOrder.get(prev[i]!.id);
                if (order === undefined || order > cachedIdx) break;
                insertAt = i + 1;
              }
              return [...prev.slice(0, insertAt), updatedCard, ...prev.slice(insertAt)];
            }
          }
          return [
            ...prev,
            {
              id: generateUUID(),
              role: 'agent' as const,
              content: `${t('agent.tool_result_prefix')} ${msg.output ?? ''}`,
              toolCall: { name: toolName, output: msg.output ?? '' },
              timestamp: new Date(),
            },
          ];
        });
        break;
      }

      case 'cron_result': {
        const cronOutput = msg.output ?? '';
        if (cronOutput) {
          localMessageMutationVersionRef.current += 1;
          setMessages((prev) => [
            ...prev,
            {
              id: generateUUID(),
              role: 'agent' as const,
              content: cronOutput,
              markdown: true,
              origin: 'cron_result' as const,
              timestamp: new Date(msg.timestamp ?? Date.now()),
            },
          ]);
        }
        break;
      }

      case 'history_trimmed': {
        const content = buildHistoryTrimmedNotice(msg, t);
        // The trim lands after the usage sample the meter last rendered, and
        // the next refresh is the terminal `done` frame. Adopt the post-trim
        // count now so the bar does not keep the pre-trim snapshot.
        setContextInput((current) => applyHistoryTrimToDisplayedBudget(current, msg));
        localMessageMutationVersionRef.current += 1;
        setMessages((prev) => [
          ...prev,
          {
            id: generateUUID(),
            role: 'agent' as const,
            content,
            timestamp: new Date(),
            ephemeral: true,
            notice: true,
          },
        ]);
        break;
      }

      case 'safeguard_fallback': {
        // Display-only safety-safeguard downgrade notice. Mirrors
        // `history_trimmed`: rendered as an ephemeral warning bubble that is
        // never persisted to localStorage or the backend transcript. Privacy:
        // the gateway sends only model names and which layer switched — no
        // classifier category or refusal explanation reaches the browser.
        const served = msg.served_model ?? '';
        const requested = msg.requested_model ?? '';
        if (!served || !requested) break;
        const key = msg.fallback_kind === 'server'
          ? 'agent.safeguard_fallback_server'
          : msg.fallback_kind === 'client_server'
            ? 'agent.safeguard_fallback_client_server'
            : 'agent.safeguard_fallback_client';
        const content = t(key)
          .replace('{requested}', requested)
          .replace('{served}', served);
        localMessageMutationVersionRef.current += 1;
        setMessages((prev) => [
          ...prev,
          {
            id: generateUUID(),
            role: 'agent' as const,
            content,
            timestamp: new Date(),
            ephemeral: true,
            notice: true,
          },
        ]);
        break;
      }

      case 'approval_request': {
        // Supervised-mode tool consent prompt. Backend parks on a oneshot
        // until we send `approval_response`; if the socket closes or the
        // timeout elapses, the backend auto-denies on its side.
        if (!msg.request_id) break;
        setPendingApproval({
          requestId: msg.request_id,
          toolName: msg.tool ?? 'unknown',
          argumentsSummary: msg.arguments_summary ?? '',
          timeoutSecs: msg.timeout_secs ?? 120,
          options: msg.approval_options,
          // Older daemons did not send the policy marker; preserve the
          // ordinary approval affordance for those compatibility frames.
          allowAlways: msg.allow_always ?? true,
          receivedAt: Date.now(),
        });
        break;
      }

      case 'session_title':
        // The title itself is read from the session list, its one source.
        setSessionListVersion((v) => v + 1);
        break;

      case 'aborted': {
        // Gateway sends this after a cancelled turn; the parked approval (if
        // any) is no longer valid because its request_id belongs to the old
        // turn. Clear so the banner does not linger across the abort.
        foldTurnStream({ type: 'aborted' });
        if (!perSocket && typeof msg.codex_usage_available === 'boolean') {
          setCodexUsageAvailable(msg.codex_usage_available);
        }
        if (!perSocket) {
          applyPrimaryRoute(msg.active_route);
          const servingRef = msg.last_serving_provider_ref;
          if (servingRef) {
            setActiveRoute((current) => ({
              ...current,
              lastServingProviderRef: servingRef,
              lastServingModel: msg.last_serving_model ?? null,
              lastServingCostUsd: null,
            }));
          }
        }
        setStreamingContent('');
        setStreamingThinking('');
        setTyping(false);
        setPendingApproval(null);
        break;
      }

      case 'session_busy':
        setError(null);
        setConnectionBlock('active');
        break;

      case 'error': {
        // Only a failed turn's frame carries the flag.
        if (!perSocket) applyPrimaryRoute(msg.active_route);
        if (!perSocket && typeof msg.codex_usage_available === 'boolean') {
          setCodexUsageAvailable(msg.codex_usage_available);
        }
        // The limit line says it, and its Retry sends the waiting message; a
        // chat bubble would say it twice.
        if (perSocket && msg.code === 'CONVERSATION_LIMIT') break;
        const friendlyMessage = msg.code === 'TURN_RESULT_LOST'
          ? t('agent.turn_result_lost')
          : msg.code === 'APPROVAL_ACTION_UNAVAILABLE'
            ? t('agent.approval_action_unavailable')
          : friendlyAgentError(msg.message);
        localMessageMutationVersionRef.current += 1;
        const failure: ChatMessage = {
          id: generateUUID(),
          role: 'agent',
          content: `${t('agent.error_prefix')} ${friendlyMessage}`,
          timestamp: new Date(),
          ephemeral: msg.replayed_completion,
        };
        setMessages((prev) => [...prev, failure]);
        if (msg.replayed_completion && !perSocket) {
          refreshReplayedTurn(classifyCompletion(turnStreamStateRef.current, {}), failure);
        }
        if (msg.code === 'AGENT_INIT_FAILED' || msg.code === 'AUTH_ERROR' || msg.code === 'PROVIDER_ERROR') {
          setError(`${t('agent.configuration_error')}: ${friendlyMessage}`);
        } else if (msg.code === 'INVALID_JSON' || msg.code === 'UNKNOWN_MESSAGE_TYPE' || msg.code === 'EMPTY_CONTENT') {
          setError(`${t('agent.message_error')}: ${msg.message}`);
        }
        // The refusal is shown above; the turn itself is still running.
        if (!errorEndsTurn(msg.code)) break;
        setTyping(false);
        foldTurnStream({ type: 'error' });
        setStreamingContent('');
        setStreamingThinking('');
        setPendingApproval(null);
        break;
      }
    }
  }, [foldTurnStream, perSocket, refreshReplayedTurn, showStartedOver, applyPrimaryRoute]);

  // Wire up a WebSocketClient instance with version-guarded callbacks.
  const attachSocketCallbacks = useCallback((ws: SessionSocket) => {
    const version = ++wsVersionRef.current;
    setConnectionBlock(null);
    // Clear route capability for every socket creation or direct replacement
    // (switchModel / clearAllMessages) before the new session_start arrives.
    setCodexUsageAvailable(false);
    setRouteReady(false);
    setActiveRoute(EMPTY_ACTIVE_ROUTE);

    ws.onOpen = () => {
      if (version !== wsVersionRef.current) return;
      // The transport alone cannot send ahead of a queued first message.
      setConnected(!perSocket);
      setConnectionBlock(null);
      setError(null);
      if (resyncOnOpenRef.current) {
        resyncOnOpenRef.current = false;
        reloadDueRef.current = true;
        setTranscriptVersion((v) => v + 1);
      }

      // If we just reconnected after a committed model switch, apply the
      // pending model now. A session socket can open while the config write is
      // still pending; that socket was constructed from the old config and
      // must not settle the switch.
      if (
        pendingModelSwitchRef.current
        && modelSwitchConfigCommittedRef.current
        && modelSwitchSocketRef.current === ws
      ) {
        if (switchTimeoutRef.current) {
          clearTimeout(switchTimeoutRef.current);
          switchTimeoutRef.current = null;
        }
        setCurrentModel(pendingModelSwitchRef.current);
        setModelInfoVersion((v) => v + 1);
        pendingModelSwitchRef.current = null;
        modelSwitchConfigCommittedRef.current = false;
        modelSwitchSocketRef.current = null;
        setModelLoading(false);
      }
    };

    ws.onClose = (ev: CloseEvent) => {
      // A parked approval belongs to the socket that delivered it: the gateway
      // auto-denies that request_id when its socket closes, so the banner must
      // not survive this close even when the socket is already stale. But
      // ownership, not staleness, decides. A session switch disconnects the
      // outgoing socket without detaching this callback, so after A -> B the
      // browser can deliver A's close once B is current and holds its own
      // approval; A owns nothing live any more and must leave B's banner alone.
      if (approvalSocketVersionRef.current === version) {
        approvalSocketVersionRef.current = null;
        setPendingApproval(null);
      }
      if (version !== wsVersionRef.current) return;
      setConnected(false);
      setCodexUsageAvailable(false);
      setRouteReady(false);

      // Closed in the middle of a turn (the session ended, the gateway
      // reloaded, the network dropped). The turn can still finish on the
      // server, but not on this socket: stop showing it as running, and
      // reload the transcript once a socket opens again.
      // ACP resumes after the last delivered frame. Keep its partial output
      // until reattach completes or tells us the original turn is gone.
      if (typingRef.current && (!(ws instanceof AcpChatSocket) || perSocket)) {
        setTyping(false);
        setStreamingContent('');
        setStreamingThinking('');
        foldTurnStream({ type: 'reset' });
        // A turn this page was watching on the gateway: the reopen below
        // reloads and asks again.
        detachedTurnWatchRef.current?.abort();
        detachedTurnWatchRef.current = null;
        // A socket that is one conversation reopens onto a new one: there is
        // nothing to catch up on.
        if (!perSocket) resyncOnOpenRef.current = true;
      }

      if (
        pendingModelSwitchRef.current
        && modelSwitchConfigCommittedRef.current
        && modelSwitchSocketRef.current === ws
      ) {
        // We intentionally closed the old socket; non-normal codes mean the reconnect failed.
        if (ev.code !== 1000 && ev.code !== 1001) {
          setError(`${t('agent.connection_closed')} (code: ${ev.code}). ${t('agent.check_configuration')}.`);
        }
        pendingModelSwitchRef.current = null;
        modelSwitchConfigCommittedRef.current = false;
        modelSwitchSocketRef.current = null;
        if (switchTimeoutRef.current) {
          clearTimeout(switchTimeoutRef.current);
          switchTimeoutRef.current = null;
        }
        setModelLoading(false);
        return;
      }

      if (ev.code === WS_CLOSE_CONVERSATION_LIMIT) setConnectionBlock('limit');

      if (perSocket) {
        conversationIdRef.current = null;
        // Refused at the limit, no conversation was created: the waiting
        // message goes out after Retry.
        if (ev.code === WS_CLOSE_CONVERSATION_LIMIT) return;
        const unsent = pendingSendRef.current;
        pendingSendRef.current = null;
        setStartsConversationOnSend(true);
        localMessageMutationVersionRef.current += 1;
        if (unsent !== null) {
          // Closed before its conversation started (a restart, the network):
          // the message never left the page. It goes back to the composer
          // instead of staying on screen as if it had been sent.
          setMessages((prev) => {
            for (let i = prev.length - 1; i >= 0; i -= 1) {
              const m = prev[i]!;
              if (m.local && m.role === 'user' && m.content === unsent) {
                return [...prev.slice(0, i), ...prev.slice(i + 1)];
              }
            }
            return prev;
          });
          setUnsentMessage(unsent);
          // A signed-in session's end is the auth layer's to explain.
          if (ev.code !== WS_CLOSE_SESSION_ENDED && ev.code !== WS_CLOSE_ACCESS_LOST) {
            setError(t('agent.send_error'));
          }
          return;
        }
        // Whatever closed it (a reload, the session ending, the network), the
        // conversation is over. Its messages stay, marked; the next message
        // starts a new one.
        setMessages((prev) => {
          const last = prev[prev.length - 1];
          if (!prev.some((m) => !m.ephemeral) || (last?.notice && last.content === t('agent.conversation_ended'))) {
            return prev;
          }
          return [
            ...prev,
            {
              id: generateUUID(),
              role: 'agent',
              content: t('agent.conversation_ended'),
              timestamp: new Date(),
              ephemeral: true,
              notice: true,
            },
          ];
        });
        return;
      }

      // A signed-in session's close codes are the auth layer's to explain, and
      // the conversation codes arrive after an error frame that already did.
      if (
        ev.code !== 1000 &&
        ev.code !== 1001 &&
        ev.code !== WS_CLOSE_SESSION_ENDED &&
        ev.code !== WS_CLOSE_ACCESS_LOST &&
        ev.code !== WS_CLOSE_CONVERSATION_LIMIT &&
        ev.code !== WS_CLOSE_CONVERSATION_CLOSED
      ) {
        setError(`${t('agent.connection_closed')} (code: ${ev.code}). ${t('agent.check_configuration')}.`);
      }
    };

    ws.onError = () => {
      if (version !== wsVersionRef.current) return;
      // During the post-write reconnect we let onClose deliver the final
      // verdict. A socket failure during the config write is still an ordinary
      // connection error and does not make the persisted write disappear.
      if (
        !pendingModelSwitchRef.current
        || !modelSwitchConfigCommittedRef.current
        || modelSwitchSocketRef.current !== ws
      ) {
        setError(t('agent.connection_error'));
      }
    };

    ws.onMessage = (msg: WsMessage) => {
      if (version !== wsVersionRef.current) return;
      if (msg.type === 'approval_request' && msg.request_id) {
        approvalSocketVersionRef.current = version;
      }
      handleWsMessage(msg);
    };
  }, [handleWsMessage, foldTurnStream, perSocket]);

  // WebSocket bound to the configured agent and the active conversation.
  // Re-keys (via the outer <AgentProvider key={alias}>) when the alias changes,
  // and re-runs on a session switch so the gateway seeds a fresh Agent from the
  // selected session's persisted history.
  useEffect(() => {
    setCodexUsageAvailable(false);
    setRouteReady(false);
    setActiveRoute(EMPTY_ACTIVE_ROUTE);
    // One conversation per socket: none opens until a message starts one.
    if (perSocket && scopedSessionId === null) return;
    const ws = sessionRuntime.createSocket({
      agentAlias, sessionId: scopedSessionId ?? sessionId, autoReconnect: !perSocket,
    });
    // A navigation after the config write creates an equally valid replacement
    // to the one switchModel would build directly. Mark only sockets created
    // after commit; a socket merely opening after commit may still have been
    // constructed by the gateway from the old config.
    if (pendingModelSwitchRef.current && modelSwitchConfigCommittedRef.current) {
      modelSwitchSocketRef.current = ws;
    }
    attachSocketCallbacks(ws);
    ws.connect();
    wsRef.current = ws;

    return () => {
      ws.disconnect();
      // switchModel and clearAllMessages replace the socket this effect
      // created. Before sessions were switchable the effect only re-ran on an
      // alias change, so that replacement was never left behind; now a session
      // switch tears the effect down at any time, and closing only the captured
      // socket would strand the replacement — still connected, still streaming
      // into a conversation the UI has left.
      if (wsRef.current && wsRef.current !== ws) {
        wsRef.current.disconnect();
      }
    };
  }, [attachSocketCallbacks, agentAlias, sessionId, sessionRuntime, perSocket, scopedSessionId]);

  // Fetch current model and available models from config.
  useEffect(() => {
    let cancelled = false;

    async function loadModelInfo() {
      try {
        // Agent-scoped status: `/api/status?agent=<alias>` runs the same
        // `resolved_model_provider_for_agent` logic the gateway uses to build
        // the Agent, so the fallback `status.model` is correct for THIS agent
        // rather than the install-wide default.
        const status = await getStatus(agentAlias);
        if (cancelled) return;

        let activeModel = status.model;

        // An account without the operator dashboard can't switch models (the
        // switch rewrites the agent's config) and may not read the provider
        // config: show the model the status reports and offer no others.
        if (!navAccessFor(getOidcSession()).operatorPages) {
          setCurrentModel(activeModel);
          setAvailableModels([]);
          return;
        }

        // Per-agent model (multi-agent / schema V3). The old global `model` /
        // `default_model` keys were removed in V3, so the source of truth is THIS
        // agent's own `agents.<alias>.model_provider` — a ref into
        // `providers.models.<family>.<alias>`. (Previously this read the global
        // keys, which now 404, so the button fell back to the daemon's global
        // status model — the wrong model on every agent page.)
        let activeRef: string | null = null;
        try {
          const refProp = await getProp(`agents.${agentAlias}.model_provider`);
          // NOTE: GET /api/config/prop returns only `{ path, value }` — it has
          // no `populated` field (that exists only on /api/config/list). A set
          // prop has a string value; an unset one returns the "<unset>"
          // sentinel; a missing path throws. So gate on the value, not
          // `populated` (which would be undefined here and silently fail).
          if (typeof refProp.value === 'string' && refProp.value !== '<unset>') {
            activeRef = refProp.value;
          }
        } catch {
          // ignore — fall back to the status value below
        }
        if (cancelled) return;
        // Show the agent's configured provider ref (e.g. "kilo.minimax_m3"),
        // falling back to the daemon status model only if unset.
        setCurrentModel(activeRef ?? activeModel);

        // Available switch targets = every configured provider ref
        // (`providers.models.<family>.<alias>`), resolved and sorted by the
        // config layer's canonical alias-source resolver.
        //
        // The `/api/config/resolve-alias-source` endpoint only exists on
        // daemons that declare the `PropKind::AliasRef` contract. Embedded-web
        // builds ship the bundle inside the daemon binary, so skew is
        // impossible there — but `gateway.web_dist_dir` filesystem serving can
        // pair a newer bundle with an older daemon. `resolveAvailableModels`
        // falls back to the pre-resolver `listProps` scan (sorted through the
        // same `family.alias` key) when the endpoint is unavailable, so the
        // picker never silently collapses to a single ref on those deployments.
        try {
          const refs = await resolveAvailableModels({
            resolveAliasSource: () => resolveAliasSource('model_providers'),
            listProps: () => listProps('providers.models'),
          });
          if (cancelled) return;
          setAvailableModels(refs.length > 0 ? refs : activeRef ? [activeRef] : []);
        } catch {
          setAvailableModels(activeRef ? [activeRef] : []);
        }
      } catch {
        // Ignore errors — dropdown will just show current model once loaded
      }
    }

    loadModelInfo();

    return () => {
      cancelled = true;
    };
  }, [modelInfoVersion, agentAlias]);

  const sendMessage = useCallback((content: string) => {
    if (perSocket && (pendingSendRef.current !== null || closingScopedSocketRef.current !== null)) return;
    if (perSocket && !wsRef.current?.connected) {
      // No conversation is open: this message starts one on a new socket.
      pendingSendRef.current = content;
      setError(null);
      setConnectionBlock(null);
      setStartsConversationOnSend(false);
      localMessageMutationVersionRef.current += 1;
      setMessages((prev) => [
        ...prev,
        {
          id: generateUUID(),
          role: 'user',
          content,
          timestamp: new Date(),
          local: true,
        },
      ]);
      setScopedSessionId(newSessionId());
      return;
    }
    if (!wsRef.current?.connected) return;
    try {
      wsRef.current.sendMessage(content);

      setTyping(true);
      foldTurnStream({ type: 'turn_start' });
      localMessageMutationVersionRef.current += 1;
      setMessages((prev) => [
        ...prev,
        {
          id: generateUUID(),
          role: 'user',
          content,
          timestamp: new Date(),
          local: true,
        },
      ]);
    } catch {
      setError(t('agent.send_error'));
    }
  }, [foldTurnStream, perSocket]);

  const abortLiveSession = useCallback(async (target: string | null): Promise<{ status: string } | undefined> => {
    if (!target) return undefined;
    const socket = wsRef.current;
    if (socket?.connected && socket.abortSession) {
      try {
        await socket.abortSession();
        return undefined;
      } catch (error) {
        if (socket.connected) throw error;
      }
    }
    // The gateway can still be running a turn while ACP reconnects.
    return abortSession(target);
  }, []);
  const checkCodexUsage = useCallback(async () => {
    if (activeSessionIdRef.current !== sessionId || pendingModelSwitchRef.current || typingRef.current) return null;
    const socket: SessionSocket | null = wsRef.current;
    const version = wsVersionRef.current;
    const reply = await socket?.checkCodexUsage?.(sessionId);
    return socket === wsRef.current && version === wsVersionRef.current &&
      activeSessionIdRef.current === sessionId && !pendingModelSwitchRef.current && !typingRef.current
      ? reply
      : null;
  }, [sessionId]);

  const switchModel = useCallback(async (model: string) => {
    if (modelLoading) return; // debounce
    setModelLoading(true);
    pendingModelSwitchRef.current = model;
    modelSwitchConfigCommittedRef.current = false;
    modelSwitchSocketRef.current = null;

    // Watchdog so the UI can never get stuck on the loading spinner. It is
    // armed once per phase — for the config write, then again for the socket
    // reconnect — so each phase gets its own full budget. A single timer armed
    // at the top had to cover *both* phases: a slow daemon write could consume
    // the whole budget and fire "model switch timed out" while the switch was
    // still progressing (and, because it nulled the pending ref, the later
    // onOpen would skip updating currentModel — a timeout error for a switch
    // that actually succeeded). Splitting the budget keeps the spinner bounded
    // against a hung request *and* a reconnect that never opens, without the
    // false positive. The `=== model` identity check stops a fired watchdog
    // from clobbering a newer switch.
    const armWatchdog = () => {
      if (switchTimeoutRef.current) clearTimeout(switchTimeoutRef.current);
      switchTimeoutRef.current = setTimeout(() => {
        // The timer has fired; null its ref so it honestly reflects
        // "no watchdog armed" (a later clearTimeout on the dead id is a no-op).
        switchTimeoutRef.current = null;
        if (pendingModelSwitchRef.current === model) {
          pendingModelSwitchRef.current = null;
          modelSwitchConfigCommittedRef.current = false;
          modelSwitchSocketRef.current = null;
          setModelLoading(false);
          setError(t('agent.model_switch_timeout'));
        }
      }, MODEL_SWITCH_TIMEOUT_MS);
    };
    armWatchdog();

    try {
      // Per-agent switch: write THIS agent's own model_provider ref (multi-agent
      // / schema V3). `model` here is a provider ref (e.g. "kilo.minimax_m3").
      // The global `model`/`default_model` keys were removed in V3.
      await putProp(`agents.${agentAlias}.model_provider`, model);
      // The write-phase watchdog may have fired (or a newer switch may have
      // superseded this one) while the request was in flight. Bail before
      // touching the live socket so we never tear it down after giving up.
      if (pendingModelSwitchRef.current !== model) return;
      modelSwitchConfigCommittedRef.current = true;

      // If a turn is actively streaming, abort it on the backend before we tear
      // down the socket. This prevents the old model from continuing to execute
      // tools or persisting its response into the session after we switch.
      if (typingRef.current) {
        const sessionToAbort = perSocket ? conversationIdRef.current : activeSessionIdRef.current;
        try {
          await Promise.race([
            abortLiveSession(sessionToAbort),
            new Promise((_, reject) =>
              setTimeout(() => reject(new Error('abort-timeout')), 1_500),
            ),
          ]);
        } catch {
          // Best-effort: if abort fails or times out we still proceed with the
          // switch so the user is never stuck. The old turn may continue on the
          // server, but the UI will show a clean new session.
        }
      }

      // Abort any in-flight streaming before rebuilding the connection.
      foldTurnStream({ type: 'reset' });
      setStreamingContent('');
      setStreamingThinking('');
      setTyping(false);
      typingRef.current = false;
      detachedTurnWatchRef.current?.abort();
      detachedTurnWatchRef.current = null;
      pendingTurnCheckRef.current?.abort();
      pendingTurnCheckRef.current = null;
      // The old socket's request_id no longer maps to anything on the server
      // after we tear it down. Clear here explicitly because we null out the
      // old socket's callbacks below, so its onClose will not fire to do it.
      setPendingApproval(null);

      // Re-arm the watchdog with a fresh budget for the reconnect phase — the
      // one step no awaited promise covers. Bail first if the write phase
      // already timed out (or a newer switch superseded this one).
      if (pendingModelSwitchRef.current !== model) return;
      armWatchdog();

      // Tear down the old socket and create a fresh one.
      // The backend will read the updated config when the new socket opens
      // and construct a new Agent with the selected model.
      const oldWs = wsRef.current;
      if (oldWs) {
        oldWs.onOpen = null;
        oldWs.onClose = null;
        oldWs.onError = null;
        oldWs.onMessage = null;
        oldWs.disconnect();
      }

      const ws = sessionRuntimeRef.current.createSocket({
        agentAlias,
        sessionId: scopedSessionId ?? activeSessionIdRef.current,
        autoReconnect: !perSocket,
      });
      // Point wsRef at the NEW client before connect(), so a synchronous
      // connect() throw (e.g. an invalid WebSocket URL/protocol token) still
      // leaves a live, reconnect-capable socket in the ref instead of the old
      // intentionally-closed one — otherwise the page strands offline with no
      // reconnect path until reload.
      wsRef.current = ws;
      modelSwitchSocketRef.current = ws;
      attachSocketCallbacks(ws);
      ws.connect();
    } catch (err) {
      // If the per-phase watchdog already fired (timed out) and nulled the
      // pending ref while this request was in flight, bail so a late rejection
      // doesn't overwrite the timeout state. (The `if (modelLoading) return`
      // debounce above prevents truly concurrent switches.)
      if (pendingModelSwitchRef.current !== model) return;
      if (switchTimeoutRef.current) {
        clearTimeout(switchTimeoutRef.current);
        switchTimeoutRef.current = null;
      }
      pendingModelSwitchRef.current = null;
      modelSwitchConfigCommittedRef.current = false;
      modelSwitchSocketRef.current = null;
      setModelLoading(false);
      setError(err instanceof Error ? err.message : t('agent.failed_switch_model'));
    }
  }, [attachSocketCallbacks, modelLoading, typing, agentAlias, foldTurnStream, perSocket, scopedSessionId, abortLiveSession]);

  const deleteMessage = useCallback((id: string) => {
    localMessageMutationVersionRef.current += 1;
    hydrationFenceVersionRef.current += 1;
    if (keepsLocalTranscripts()) {
      const sid = activeSessionIdRef.current;
      const persisted = loadChatHistory(sid);
      if (persisted.some((message) => message.id === id)) {
        saveChatHistory(sid, persisted.filter((message) => message.id !== id));
      }
    }
    setMessages((prev) => prev.filter((m) => m.id !== id));
  }, []);

  /**
   * Wipe the rendered transcript and any in-flight streaming state. Bumping the
   * mutation version fences off a racing hydration fetch so it can't repopulate
   * the just-cleared view. Shared by "clear chat" and by session switching,
   * which must not show the outgoing conversation while the new one loads.
   */
  const resetTranscriptState = useCallback(() => {
    localMessageMutationVersionRef.current += 1;
    hydrationFenceVersionRef.current += 1;
    replayedCompletionRef.current = null;
    detachedTurnWatchRef.current?.abort();
    detachedTurnWatchRef.current = null;
    pendingTurnCheckRef.current?.abort();
    pendingTurnCheckRef.current = null;
    setMessages([]);
    foldTurnStream({ type: 'reset' });
    setStreamingContent('');
    setStreamingThinking('');
    setTyping(false);
    setPendingApproval(null);
    // Context-window figures describe the transcript we just dropped; leaving
    // them would show the outgoing conversation's token usage against an empty
    // one until the next `done` frame refreshes them.
    setContextInput(EMPTY_CONTEXT_INPUT);
    setActiveRoute(EMPTY_ACTIVE_ROUTE);
    setLiveConversationUsage(EMPTY_LIVE_USAGE);
  }, [foldTurnStream]);

  const addLocalMessage = useCallback((content: string) => {
    localMessageMutationVersionRef.current += 1;
    setMessages((prev) => [
      ...prev,
      {
        id: generateUUID(),
        role: 'agent',
        content,
        markdown: true,
        timestamp: new Date(),
        ephemeral: true,
      },
    ]);
  }, []);

  /**
   * Point this agent at `nextSessionId`. The socket effect tears down the old
   * connection and reconnects with the new id, and the hydration effect pulls
   * that conversation's transcript — so nothing here touches either directly.
   *
   * Ordinary switches abort a turn streaming on this socket. A fresh chat link
   * lets the gateway continue that turn after the socket detaches.
   */
  const transitionToSession = useCallback((
    nextSessionId: string,
    { force = false, keepRunningTurn = false } = {},
  ): boolean => {
    const currentSessionId = activeSessionIdRef.current;
    if (nextSessionId === currentSessionId) return false;
    // Unknown is deliberately denied alongside false. A failed or in-flight
    // hydration cannot prove there will be a persisted route back. The sole
    // forced caller is a completed delete whose target is now active: that
    // conversation no longer exists, so staying put is not a valid fallback.
    if (!force && sessionPersistenceRef.current !== true) return false;

    // A detached turn this page only watches belongs to the gateway.
    if (!keepRunningTurn && typingRef.current && !detachedTurnWatchRef.current) {
      void abortLiveSession(currentSessionId).catch(() => {
        // Best-effort: never block the switch on a failed abort.
      });
    }

    resetTranscriptState();
    // Invalidate the hydration marker in the same batch. Without it, switching
    // A -> B -> A before B's fetch lands would leave the marker on A while
    // `messages` is empty, and the mirror effect would write that empty
    // transcript over A's cache — the only copy when persistence is off.
    setHydratedTranscript(null);
    setSessionPersistence(null);
    setConnected(false);
    // Async delete/model operations consult these refs before React commits
    // the state update. Move them with the transition so two completions in
    // the same task cannot both act on the conversation we just left.
    activeSessionIdRef.current = nextSessionId;
    sessionPersistenceRef.current = null;
    typingRef.current = false;
    // The pointer records the alias's most recently selected conversation, so a
    // deep link or a fresh workspace resumes there. With the same agent open in
    // two panes the last switch wins, which is why a pane that has an owner
    // also reports upward — the owner, not the pointer, is what restores each
    // pane to its own conversation.
    setActiveSessionId(agentAlias, nextSessionId);
    setSessionId(nextSessionId);
    onSessionChange?.(nextSessionId);
    return true;
  }, [agentAlias, onSessionChange, resetTranscriptState, abortLiveSession]);

  const clearAllMessages = useCallback(() => {
    if (perSocket) {
      const oldWs = wsRef.current;
      const finishClear = () => {
        if (wsRef.current !== oldWs) return;
        resetTranscriptState();
        pendingSendRef.current = null;
        conversationIdRef.current = null;
        setConnectionBlock(null);
        setError(null);
        if (oldWs) {
          oldWs.onOpen = null;
          oldWs.onClose = null;
          oldWs.onError = null;
          oldWs.onMessage = null;
          oldWs.disconnect();
        }
        wsRef.current = null;
        setScopedSessionId(null);
        setConnected(false);
        setStartsConversationOnSend(true);
      };
      if (!oldWs?.closeSession || conversationIdRef.current === null) {
        finishClear();
        return;
      }
      if (closingScopedSocketRef.current === oldWs) return;
      closingScopedSocketRef.current = oldWs;
      setConnected(false);
      void oldWs.closeSession().then(finishClear, () => {
        if (wsRef.current !== oldWs) return;
        setConnected(oldWs.connected);
        setError(t('agent.session_close_failed'));
      }).finally(() => {
        if (closingScopedSocketRef.current === oldWs) closingScopedSocketRef.current = null;
      });
      return;
    }

    const sid = activeSessionIdRef.current;
    // Socket identity at the moment of the clear. If it changes while the
    // delete is in flight, a session switch (or another rebuild) has taken over
    // and this closure must not resurrect a connection for the old session.
    const wsAtClear = wsRef.current;
    if (wsAtClear instanceof AcpChatSocket) {
      void (async () => {
        try {
          await sessionRuntimeRef.current.delete(sid);
        } catch (err) {
          const status = err instanceof ApiError || err instanceof HttpError ? err.status : undefined;
          if (status !== 404) {
            if (activeSessionIdRef.current === sid) setError(t('agent.session_delete_failed'));
            return;
          }
        }
        removeChatHistory(sid);
        if (activeSessionIdRef.current === sid) {
          transitionToSession(sessionRuntimeRef.current.mintId(), { force: true });
        }
      })();
      return;
    }

    resetTranscriptState();
    removeChatHistory(sid);
    // The live WebSocket Agent holds the full conversation in memory for the
    // life of the connection, and the gateway persists each turn to the
    // session backend. Clearing only React state leaves both intact, so the
    // next turn still carries prior context and a reload/reconnect repopulates
    // the old transcript. To genuinely reset context we must:
    //   1. delete the persisted backend session history, and
    //   2. tear down + reconnect the socket so the gateway builds a fresh
    //      Agent that seeds from the now-empty backend.
    void (async () => {
      try {
        // Reuses the existing DELETE /api/sessions/{id} primitive
        // (gateway -> SessionBackend::delete_session). Best-effort: a 404 when
        // session persistence is disabled, or any transport failure, must not
        // block the local clear or the reconnect below.
        await sessionRuntimeRef.current.delete(sid);
      } catch {
        // Persistence disabled or request failed — proceed with the reconnect
        // so the live in-memory context is reset regardless.
      }

      if (wsRef.current !== wsAtClear) return;

      // Rebuild the socket so the backend constructs a new Agent with no seeded
      // history. Detach the old socket's callbacks first so its onClose does
      // not write stale connection state. If there is no socket (disconnected),
      // the alias-bound effect will reconnect on its own — nothing to do here.
      const oldWs = wsRef.current;
      if (oldWs) {
        oldWs.onOpen = null;
        oldWs.onClose = null;
        oldWs.onError = null;
        oldWs.onMessage = null;
        oldWs.disconnect();

        const ws = sessionRuntimeRef.current.createSocket({
          agentAlias,
          sessionId: activeSessionIdRef.current,
          autoReconnect: !perSocket,
        });
        // Assign wsRef before connect() so a synchronous throw can't strand the
        // page on the old intentionally-closed socket (see switchModel).
        wsRef.current = ws;
        attachSocketCallbacks(ws);
        ws.connect();
      }
    })();
  }, [agentAlias, attachSocketCallbacks, perSocket, resetTranscriptState, transitionToSession]);

  const goToSession = useCallback((nextSessionId: string): boolean => (
    transitionToSession(nextSessionId)
  ), [transitionToSession]);

  /** Start an additional conversation, leaving the current one intact. */
  const startNewSession = useCallback((options?: { keepRunningTurn?: boolean }): boolean => {
    // One conversation per socket: a new one is the next socket.
    if (perSocket) {
      clearAllMessages();
      return true;
    }
    // Do not even mint an unreachable id until the shared transition gate is
    // open. The transition rechecks the capability before mutating state.
    if (sessionPersistenceRef.current !== true) return false;
    return transitionToSession(sessionRuntimeRef.current.mintId(), options);
  }, [transitionToSession, perSocket, clearAllMessages]);

  /**
   * Drop a stored conversation. Deleting the one on screen leaves nothing to
   * display, so the agent moves to a fresh conversation rather than showing a
   * transcript the gateway no longer has.
   */
  const removeSession = useCallback(async (targetSessionId: string) => {
    if (sessionPersistenceRef.current !== true) {
      throw new Error('Session persistence is not available');
    }
    try {
      await sessionRuntimeRef.current.delete(targetSessionId);
    } catch (err) {
      // 404 means the gateway has nothing stored for this conversation, which
      // is already the outcome the operator asked for: a row another client
      // deleted, or one the picker still shows as "Not saved yet". The session
      // endpoints answer with a plain `{"error": ...}` body rather than the
      // structured envelope, so read the status from either error shape.
      // Anything else is a real failure — the transcript is still on the
      // server, so say so instead of quietly dropping the row.
      const status = err instanceof ApiError || err instanceof HttpError ? err.status : undefined;
      if (status !== 404) throw err;
    }
    // The browser cache is a second copy of the same transcript; a delete that
    // leaves it behind is not a delete.
    removeChatHistory(targetSessionId);
    // Decide at completion, not at invocation. The target may have become
    // active while the request was in flight (B delete -> select B), or may
    // have become active again (A -> B -> A). In either case the deleted
    // conversation must be replaced even though its hydration capability is
    // currently unknown. Conversely, A -> B must leave B alone.
    if (targetSessionId === activeSessionIdRef.current) {
      transitionToSession(sessionRuntimeRef.current.mintId(), { force: true });
    }
  }, [transitionToSession]);

  const renameConversation = useCallback(async (targetSessionId: string, name: string) => {
    if (sessionPersistence !== true) {
      throw new Error('Session persistence is not available');
    }
    await sessionRuntime.rename(targetSessionId, name);
  }, [sessionPersistence, sessionRuntime]);

  const respondToApproval = useCallback((decision: ApprovalDecision) => {
    setPendingApproval((current) => {
      if (!current) return null;
      try {
        wsRef.current?.sendApprovalResponse(current.requestId, decision);
      } catch {
        // Socket closed mid-prompt; backend will auto-deny on its side.
      }
      return null;
    });
  }, []);

  const takeUnsentMessage = useCallback(() => setUnsentMessage(null), []);

  const retryConnection = useCallback(() => {
    setConnectionBlock(null);
    wsRef.current?.connect();
  }, []);

  const value: AgentContextValue = {
    messages,
    sendMessage,
    connected,
    conversationLimited: connectionBlock === 'limit',
    sessionOpenElsewhere: connectionBlock === 'active',
    retryConnection,
    conversationPerSocket: perSocket,
    startsConversationOnSend,
    unsentMessage,
    takeUnsentMessage,
    error,
    typing,
    streamingContent,
    streamingThinking,
    currentModel,
    availableModels,
    switchModel,
    checkCodexUsage,
    codexUsageAvailable,
    routeReady,
    activeRoute,
    liveConversationUsage,
    modelInfoVersion,
    modelLoading,
    refreshModels: () => setModelInfoVersion((v) => v + 1),
    deleteMessage,
    clearAllMessages,
    sessionId,
    hydrated,
    sessionPersistence,
    reservedSessionIds: reservedSessionIds ?? NO_RESERVED_SESSIONS,
    startNewSession,
    goToSession,
    removeSession,
    renameConversation,
    sessionListVersion,
    addLocalMessage,
    abortSession: async () => {
      // Clear local approval state immediately — the in-flight request_id
      // belongs to the turn we're cancelling and will be rejected by the
      // backend on a late click anyway. Don't wait for the `aborted` frame
      // to round-trip; the user clicked Stop and expects the UI to follow.
      setPendingApproval(null);
      const target = perSocket ? conversationIdRef.current : sessionId;
      if (!target) return;
      const watched = watchedTurnRef.current;
      let status: string | undefined;
      try {
        status = (await abortLiveSession(target))?.status;
      } catch {
        // Best-effort abort
      }
      // The gateway runs no turn for a page that only watches one. Either the
      // turn has just ended, and the watch's next check sees it leave
      // `running`, or its stored state is stale, and that check ends the watch.
      // A turn without an id cannot be told apart from the next one, so it
      // is never suspected.
      if (
        status === 'no_active_response'
        && watched
        && watched.turnId !== ''
        && detachedTurnWatchRef.current === watched.watch
        && stopRefusedRef.current?.watch !== watched.watch
      ) {
        stopRefusedRef.current = { watch: watched.watch, turnId: watched.turnId, confirmations: 0 };
      }
    },
    pendingApproval,
    respondToApproval,
    // Context window tracking (from "done" WS frames).
    contextMaxTokens: contextLimits.maxTokens,
    contextModelWindow: contextLimits.modelWindow,
    contextInputTokens: contextInput.inputTokens,
    contextInputTokensSource: contextInput.source,
  };

  return <AgentContext.Provider value={value}>{children}</AgentContext.Provider>;
}
