import { displayMessageText } from '@/lib/chatMessageText';
import BrowserVoiceControls from '@/components/BrowserVoiceControls';
import { memo, useState, useEffect, useRef, useCallback, useMemo, useId } from 'react';
import { Link, Navigate, useParams } from 'react-router-dom';
import { Send, Square, User, AlertCircle, Copy, Check, X, Trash2, Minimize2, Maximize2, ChevronDown, ArrowDown, Wrench, Brain, BarChart2, FolderOpen, ImagePlus, Loader2 } from 'lucide-react';
import ReactMarkdown, { type Components } from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { useAgent, type ChatMessage } from '@/contexts/AgentContext';
import { ApiError, uploadChatImage } from '@/lib/api';
import { useDraft } from '@/hooks/useDraft';
import { useAvailableAgents, useNavAccess } from '@/hooks/useNavAccess';
import { t } from '@/lib/i18n';
import { visibleStreamText } from '@/contexts/turnStream.logic';
import {
  commandsFor,
  helpText,
  isSlashCommand,
  matchCommands,
  parseCommand,
  type CommandSpec,
} from '@/lib/slashCommands';
import { Button, Card } from '@/components/ui';
import { NotAvailable } from '@/components/auth/NotAvailable';
import ChatWorkspace from '@/pages/ChatWorkspace';
import { awaitsExplicitSend, holdForExplicitSend, releaseExplicitSend } from '@/pages/chatUrlPrompt.logic';

import ToolCallCard from '@/components/ToolCallCard';
import ApprovalBanner from '@/components/ApprovalBanner';
import { CONTEXT_BAR_WIDTH, resolveContextBarState } from '@/lib/contextBar';
import SessionPicker from '@/components/SessionPicker';
import { chatInputFocusOwner, nextChatInputRefocus } from '@/pages/chatInputRefocus.logic';
import { isNearBottom } from './agentChatScroll';
import RouteUsage from '@/components/RouteUsage';
import { AvatarIcon, useAgentAvatar } from '@/components/AgentAvatar';

const DRAFT_KEY_PREFIX = 'agent-chat';

// Open chat links in a new tab so navigation never replaces the live chat
// page. In-page anchors (e.g. GFM footnote refs) keep default navigation.
const markdownComponents: Components = {
  a: ({ node: _node, href, ...props }) =>
    href?.startsWith('#') ? (
      <a {...props} href={href} />
    ) : (
      <a {...props} href={href} target="_blank" rel="noopener noreferrer" />
    ),
};

/** Grow the message box to fit its text, up to the height at which it scrolls. */
function fitComposerHeight(field: HTMLTextAreaElement): void {
  field.style.height = 'auto';
  field.style.height = `${Math.min(field.scrollHeight, 200)}px`;
}

/** Format token count with commas (e.g., 12345 -> "12,345"). */
function fmtTokens(n: number): string {
  return n.toLocaleString();
}

/** Context bar component showing context window usage. */
function ContextBar({ contextMaxTokens, contextModelWindow, contextInputTokens, contextInputTokensSource }: {
  contextMaxTokens: number | null;
  contextModelWindow: number | null;
  contextInputTokens: number | null;
  contextInputTokensSource: string | null;
}) {
  const state = resolveContextBarState(
    contextMaxTokens,
    contextModelWindow,
    contextInputTokens,
  );
  if (!state) return null;

  // Keep the approx marker in a fixed slot so measured and derived labels have
  // equal width.
  const approx = contextInputTokensSource === 'estimate' || contextInputTokensSource === 'calibrated' ? '~' : ' ';
  const counts = `${t('agent.context_usage')}:${approx}${fmtTokens(state.used).padStart(7)} / ${fmtTokens(state.denominator).padStart(7)}`;

  return (
    <div className="px-4 py-1.5 border-b text-[11px] font-mono flex items-center gap-2" style={{ borderColor: 'var(--pc-border)', background: 'var(--pc-bg-surface)' }}>
      <BarChart2 className="h-3 w-3 shrink-0" style={{ color: 'var(--pc-text-muted)' }} />
      <span style={{ color: 'var(--pc-text-secondary)' }}>
        {counts}  [
        {/* Draw the meter with CSS cells: the █/░ glyphs are missing from the
            bundled web font, so Chrome falls back per glyph and the filled and
            empty blocks can end up different heights. */}
        <span
          aria-hidden="true"
          data-context-bar-trim={state.trimMarkerIndex ?? undefined}
          className="inline-flex align-middle mx-[0.15em]"
          style={{ height: '0.8em', gap: '1px' }}
        >
          {Array.from({ length: CONTEXT_BAR_WIDTH }, (_, index) => (
            <span
              key={index}
              style={{
                width: '0.5em',
                background: index < state.filled ? 'var(--pc-text-secondary)' : 'var(--pc-hover-strong)',
                borderLeft: index === state.trimMarkerIndex ? '1px solid var(--pc-text-primary)' : undefined,
              }}
            />
          ))}
        </span>
        ] {approx}{state.percent.toFixed(0)}%
      </span>
    </div>
  );
}

/**
 * Passes the route's alias to ChatWorkspace. The unkeyed workspace keeps its
 * open panes and their WebSockets across chat routes and tab switches.
 */
export default function AgentChat() {
  const { alias } = useParams<{ alias: string }>();
  const access = useNavAccess();
  if (!alias) {
    return <Navigate to="/agents" replace />;
  }
  if (!access.operatorPages) {
    return <ScopedChatWorkspace alias={alias} />;
  }
  return <ChatWorkspace initialAlias={alias} />;
}

/**
 * A signed-in account without the operator dashboard chats only with the
 * agents `/api/agents/available` lists. The gateway refuses any other agent
 * before the socket opens, which the browser would otherwise retry forever,
 * so an unlisted alias shows "not available" and stale tabs for other agents
 * are dropped. A list that failed to load says nothing about the account's
 * access, so it offers another try instead.
 */
function ScopedChatWorkspace({ alias }: { alias: string }) {
  const { loading, agents, error, retry } = useAvailableAgents(true);
  const allowed = useMemo(
    () => new Set(agents.filter((a) => a.enabled).map((a) => a.alias)),
    [agents],
  );
  if (loading) {
    return (
      <div className="min-h-[60vh] flex items-center justify-center">
        <div className="h-8 w-8 border-2 rounded-full animate-spin border-pc-border border-t-pc-accent" />
      </div>
    );
  }
  if (error !== null) {
    return <AvailabilityLoadError error={error} onRetry={retry} />;
  }
  if (!allowed.has(alias)) {
    return <NotAvailable access="not-available" />;
  }
  return <ChatWorkspace initialAlias={alias} allowedAliases={allowed} />;
}

/** The agents list failed to load: the error and a Retry, not a refusal. */
function AvailabilityLoadError({ error, onRetry }: { error: string; onRetry: () => void }) {
  return (
    <div className="p-6">
      <Card padded={false} className="p-6 w-full max-w-lg" data-agents-load-error="">
        <div className="flex items-center gap-2 mb-2">
          <AlertCircle className="h-5 w-5 shrink-0 text-status-error" />
          <h2 className="text-lg font-semibold" style={{ color: 'var(--pc-text-primary)' }}>
            {t('agent.availability_load_failed')}
          </h2>
        </div>
        {error && (
          <p className="text-sm mb-4 break-words" style={{ color: 'var(--pc-text-muted)' }}>
            {error}
          </p>
        )}
        <Button size="sm" onClick={onRetry} data-agents-retry="">
          {t('common.retry')}
        </Button>
      </Card>
    </div>
  );
}

/** Status snapshot a chat pane pushes up to the workspace tab bar. */
export interface AgentChatStatus {
  typing: boolean;
  messageCount: number;
}

interface ChatUrlRequest {
  fresh: boolean;
  prompt: string | null;
  finish: () => void;
}

/**
 * Full chat view for a single agent. Must be rendered inside an
 * `<AgentProvider>` (it calls `useAgent()` internally). Exported so the
 * multi-agent `ChatWorkspace` can mount one instance per open chat and keep
 * them all alive simultaneously.
 *
 * `onStatus` lets the host (the workspace) observe live typing / message-count
 * changes per pane without itself subscribing to the agent context — used to
 * drive the streaming and unread indicators in the tab bar.
 *
 * `urlRequest` belongs to the pane opened by the link. The workspace supplies
 * a new request for each navigation.
 */
export function AgentChatInner({
  agentAlias,
  onStatus,
  urlRequest,
  visible = true,
}: {
  agentAlias: string;
  onStatus?: (s: AgentChatStatus) => void;
  urlRequest?: ChatUrlRequest;
  visible?: boolean;
}) {
  const {
    messages,
    sendMessage,
    connected,
    conversationLimited,
    sessionOpenElsewhere,
    retryConnection,
    conversationPerSocket,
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
    deleteMessage,
    clearAllMessages,
    startNewSession,
    sessionId,
    hydrated,
    addLocalMessage,
    abortSession,
    pendingApproval,
    respondToApproval,
    contextMaxTokens,
    contextModelWindow,
    contextInputTokens,
    contextInputTokensSource,
  } = useAgent();
  // A signed-in account without the operator dashboard can't switch the
  // agent's model (that rewrites its config for everyone), upload, or open the
  // agent's workspace.
  const operator = useNavAccess().operatorPages;
  const avatar = useAgentAvatar(agentAlias);
  const commands = useMemo(() => commandsFor(operator), [operator]);
  // The command popover shows while the box holds only a command token (a
  // single leading '/' with no space yet) that matches at least one command.
  const commandHintFor = useCallback((value: string): boolean => (
    /^\/[^/\s]*$/.test(value) && matchCommands(value.slice(1), commands).length > 0
  ), [commands]);
  // With one conversation per socket, no socket is open between
  // conversations, and a message is what opens the next one.
  const canSend = connected || startsConversationOnSend;
  // Nothing can be typed while the conversation is connecting, still loading,
  // or mid-turn.
  const composerDisabled = !canSend || typing || !hydrated;
  // The live bubble shows only visible prose. A model can stream blank lines
  // (or nothing but blank lines) around a tool call.
  const liveContent = visibleStreamText(streamingContent);

  // Keyed by conversation, not just alias: with the same agent open in two
  // panes an alias-only key would make both share one draft, so typing in one
  // would overwrite the other's unsent message.
  const draftKey = `${DRAFT_KEY_PREFIX}.${agentAlias}.${sessionId}`;
  const { draft, saveDraft, clearDraft } = useDraft(draftKey);
  const [input, setInput] = useState(draft);
  // Mirror of `input` for writers that run after an await (an attachment
  // marker landing once the operator has typed more). A functional update
  // against React state alone could not also hand the final value to the draft
  // store, so the updater form of applyInput resolves against this instead.
  const inputValueRef = useRef(input);
  const writeInput = useCallback((value: string) => {
    inputValueRef.current = value;
    setInput(value);
  }, []);

  // `saveDraft` is bound to the conversation on screen when it was created.
  // A deferred writer (an upload that lands after the operator switched
  // conversations) reads the current text from `inputValueRef`, so it must
  // also write under the current key; using the key it captured would park
  // the text in the old conversation while showing it in the new one.
  // Resolve both at invocation time. Whether a deferred writer should instead
  // be dropped after a switch is the caller's decision.
  const saveDraftRef = useRef(saveDraft);
  saveDraftRef.current = saveDraft;

  /**
   * Single writer for the live composer text. Every change to what the
   * operator has typed (keystrokes, slash-command completion, a marker
   * appended by a later feature) goes through here so the per-conversation
   * draft store stays in step with the textarea. A bare `setInput` would leave
   * the stored draft behind and lose the change on the next conversation
   * switch. Accepts a value or an updater over the latest text; both the text
   * and the draft key are the ones current when it runs, not when it was
   * captured.
   */
  const applyInput = useCallback((next: string | ((prev: string) => string)) => {
    const value = typeof next === 'function' ? next(inputValueRef.current) : next;
    writeInput(value);
    saveDraftRef.current(value);
  }, [writeInput]);
  const [showModelDropdown, setShowModelDropdown] = useState(false);
  // Slash-command autocomplete popover. Shown while the input begins
  // with a single '/' and the token still matches at least one command.
  const [showCommandHint, setShowCommandHint] = useState(false);
  const [copiedId, setCopiedId] = useState<string | null>(null);
  const [compact, setCompact] = useState(() => {
    try { return localStorage.getItem('zeroclaw_chat_compact') === '1'; } catch { return false; }
  });
  // Tool execution is plumbing, not chat. Default off so tool_call /
  // tool_result frames do not surface inline in the conversation transcript.
  // Toggleable from the chat toolbar (Wrench button). The WebSocket lives in
  // AgentContext, which always pushes tool cards into messages; this toggle
  // filters them at render time so toggling on retroactively reveals prior
  // tool activity.
  const [showToolActivity, setShowToolActivity] = useState(() => {
    try { return localStorage.getItem('zeroclaw_show_tool_activity') === '1'; } catch { return false; }
  });
  // When set, the live Thinking box starts collapsed and is left to the user
  // to open; by default it is open until the answer starts.
  const [keepThinkingCollapsed, setKeepThinkingCollapsed] = useState(() => {
    try { return localStorage.getItem('zeroclaw_keep_thinking_collapsed') === '1'; } catch { return false; }
  });

  const messagesContainerRef = useRef<HTMLDivElement>(null);
  // Follow the live tail until the reader deliberately moves away from it.
  // The decision is based on the pane's current distance from the bottom, not
  // on the input gesture that produced it, so wheel, touch, keyboard, and
  // native scrollbar drags all behave the same — and the component's own
  // scroll-to-bottom cannot be mistaken for a manual scroll-up.
  const followTailRef = useRef(true);
  // The ref gates incoming chunks synchronously. Render only when the reader
  // crosses the threshold, not on every scroll event.
  const [showJumpToLatest, setShowJumpToLatest] = useState(false);
  const setFollowingTail = useCallback((follow: boolean) => {
    if (followTailRef.current === follow) return;
    followTailRef.current = follow;
    setShowJumpToLatest(!follow);
  }, []);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const modelDropdownRef = useRef<HTMLDivElement>(null);
  const modelButtonRef = useRef<HTMLButtonElement>(null);
  const modelMenuId = useId();
  // The menu renders only when there are models to pick from.
  const modelMenuOpen = showModelDropdown && availableModels.length > 0;

  // AgentChatInner stays mounted while the selected conversation changes.
  // Load that conversation's draft explicitly; useState's initializer only ran
  // for the first session and cannot provide this synchronization by itself.
  useEffect(() => {
    writeInput(draft);
  }, [draftKey, draft, writeInput]);

  // Text that reaches the composer from outside it goes ahead of anything
  // typed since, and is kept as the conversation's draft like a keystroke.
  const prependToComposer = useCallback((text: string) => {
    applyInput((typed) => (typed ? `${text}\n${typed}` : text));
  }, [applyInput]);

  // A message that never reached a conversation comes back to the composer.
  useEffect(() => {
    if (unsentMessage === null) return;
    prependToComposer(unsentMessage);
    takeUnsentMessage();
  }, [unsentMessage, prependToComposer, takeUnsentMessage]);

  // A prompt the page URL carried (`?q=`) is put in the composer and left
  // there: a link can fill the box, and only the operator's Enter or Send
  // sends it. Until then the prompt is held, and dictation's silence timeout
  // does not send a box that contains it (see below).
  // The conversation whose composer gets the caret once it can be typed in.
  const [caretPendingFor, setCaretPendingFor] = useState<string | null>(null);
  const urlProgress = useRef<{ request: ChatUrlRequest; outgoingSession: string | null } | null>(null);
  useEffect(() => {
    if (!urlRequest) {
      urlProgress.current = null;
      return;
    }
    const progress = urlProgress.current;
    if (progress?.request === urlRequest) {
      // Wait for the provider to commit the switch before writing any draft.
      if (progress.outgoingSession === null || progress.outgoingSession === sessionId) return;
    } else if (urlRequest.fresh && !conversationPerSocket) {
      // The first hydration resolves whether the gateway stores conversations.
      if (!hydrated) return;
      if (startNewSession({ keepRunningTurn: true })) {
        urlProgress.current = { request: urlRequest, outgoingSession: sessionId };
        return;
      }
    }
    urlProgress.current = { request: urlRequest, outgoingSession: null };
    if (urlRequest.prompt) {
      prependToComposer(urlRequest.prompt);
      holdForExplicitSend(draftKey, urlRequest.prompt);
      setCaretPendingFor(draftKey);
    }
    urlRequest.finish();
  }, [urlRequest, conversationPerSocket, hydrated, startNewSession, sessionId, draftKey, prependToComposer]);

  // The box grows to the prompt at once, as it does for typed text, so a
  // prompt of several lines is in view even before the conversation loads. A
  // disabled field cannot take focus, so the caret waits until the composer
  // can be typed in, and is dropped if the conversation changes first or the
  // operator has put focus somewhere else in the meantime.
  useEffect(() => {
    if (caretPendingFor === null) return;
    const field = inputRef.current;
    if (caretPendingFor !== draftKey || !field) {
      setCaretPendingFor(null);
      return;
    }
    fitComposerHeight(field);
    if (composerDisabled) return;
    setCaretPendingFor(null);
    setShowCommandHint(commandHintFor(field.value));
    const focused = document.activeElement;
    if (focused && focused !== document.body && focused !== field) return;
    field.focus();
    field.setSelectionRange(field.value.length, field.value.length);
  }, [caretPendingFor, draftKey, composerDisabled, commandHintFor]);

  // Report live status (typing + message count) up to the host workspace so it
  // can render streaming / unread indicators in the tab bar. Fires on every
  // typing flip or message-count change; the workspace decides what to do with
  // it (e.g. mark a hidden tab unread when its count grows).
  useEffect(() => {
    onStatus?.({ typing, messageCount: messages.length });
  }, [typing, messages.length, onStatus]);

  // The message box is disabled for the whole turn, which drops the focus
  // handleSend gave it. Give it back when the turn ends, unless this pane is
  // hidden or the user focused something else meanwhile.
  const refocusArmedRef = useRef(false);
  const composerActionRef = useRef<HTMLSpanElement>(null);
  const composerRowRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    const el = inputRef.current;
    const action = nextChatInputRefocus({
      armed: refocusArmedRef.current,
      typing,
      // Same readiness as the textarea's `disabled` prop: with one conversation
      // per socket, a close mid-turn leaves the box usable while disconnected.
      inputEnabled: canSend && hydrated,
      inputVisible: el !== null && el.getClientRects().length > 0,
      focusOwner: chatInputFocusOwner(
        document.activeElement === composerRowRef.current ? null : document.activeElement,
        document.body,
        el,
        composerActionRef.current?.querySelector('button') ?? null,
      ),
    });
    if (action === 'arm') refocusArmedRef.current = true;
    if (action === 'focus' || action === 'skip') refocusArmedRef.current = false;
    if (action === 'focus') el?.focus();
  }, [typing, canSend, hydrated]);

  const scrollToTail = useCallback(() => {
    const pane = messagesContainerRef.current;
    if (!pane) return;
    // Assign scrollTop instead of scrollIntoView({ behavior: 'smooth' }): an
    // animated follow lags a fast stream and emits intermediate scroll events,
    // while this lands at the tail in one step.
    pane.scrollTop = pane.scrollHeight;
  }, []);

  const handleMessagesScroll = useCallback(() => {
    const pane = messagesContainerRef.current;
    if (pane && pane.clientHeight > 0) setFollowingTail(isNearBottom(pane));
  }, [setFollowingTail]);

  const jumpToLatest = useCallback(() => {
    setFollowingTail(true);
    scrollToTail();
  }, [setFollowingTail, scrollToTail]);

  // Scroll to the tail on new messages / streaming, but only while the reader
  // is following. Reading the position instead of tracking gestures is what
  // lets a manual scroll-up survive the stream.
  // Note: WebSocket lifecycle, hydration, and tool_call/tool_result handling
  // moved to AgentContext. Tool activity is filtered at render
  // time below using `showToolActivity`, not at the message-handler layer.
  useEffect(() => {
    if (!followTailRef.current) return;
    scrollToTail();
  }, [messages, typing, streamingContent, scrollToTail]);

  // A conversation switch is a fresh transcript; follow its tail again even
  // if the reader had scrolled up in the previous one.
  useEffect(jumpToLatest, [sessionId, jumpToLatest]);

  // Content can shrink without moving scrollTop (for example Clear all at
  // the very top). Resume only if a paused reader is now near the end.
  useEffect(() => {
    if (visible && showJumpToLatest) handleMessagesScroll();
  }, [visible, showJumpToLatest, messages, typing, compact, showToolActivity, handleMessagesScroll]);

  // A Thinking or tool disclosure can collapse without a scroll event.
  useEffect(() => {
    const pane = messagesContainerRef.current;
    if (!visible || !pane || !showJumpToLatest) return;
    // The pane can grow to fit the transcript without a scroll event.
    const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(handleMessagesScroll);
    observer?.observe(pane);
    pane.addEventListener('toggle', handleMessagesScroll, true);
    return () => {
      observer?.disconnect();
      pane.removeEventListener('toggle', handleMessagesScroll, true);
    };
  }, [visible, showJumpToLatest, handleMessagesScroll]);

  // Close model dropdown when clicking outside
  useEffect(() => {
    function handleClickOutside(e: MouseEvent) {
      if (modelDropdownRef.current && !modelDropdownRef.current.contains(e.target as Node)) {
        setShowModelDropdown(false);
      }
    }
    document.addEventListener('mousedown', handleClickOutside);
    return () => document.removeEventListener('mousedown', handleClickOutside);
  }, []);

  // Escape closes the model menu, as it does the conversation picker's, so
  // keyboard users can dismiss it. An Escape that a React handler or an
  // earlier `document` listener already took (`preventDefault`), or one that
  // ends an IME composition, is left alone; dialogs listen on `window`, which
  // runs after this. Focus goes back to the button only if it was in the
  // picker (or nowhere), so Escape in the composer doesn't pull focus away.
  useEffect(() => {
    if (!modelMenuOpen) return;
    function handleEscape(e: KeyboardEvent) {
      if (e.key !== 'Escape' || e.defaultPrevented || e.isComposing) return;
      setShowModelDropdown(false);
      const active = document.activeElement;
      if (!active || active === document.body || modelDropdownRef.current?.contains(active)) {
        modelButtonRef.current?.focus();
      }
    }
    document.addEventListener('keydown', handleEscape);
    return () => document.removeEventListener('keydown', handleEscape);
  }, [modelMenuOpen]);

  /**
   * Slash-command dispatcher. Returns true when `trimmed` was handled
   * as a command (and therefore must NOT be sent to the model as a prompt).
   * Commands drive existing session primitives — clear/reset and model switch —
   * and surface their feedback as local info messages, never to the gateway.
   */
  const runCommand = useCallback((trimmed: string): boolean => {
    if (!isSlashCommand(trimmed)) return false;

    const { command, args } = parseCommand(trimmed);
    // The operator's /upload only opens a picker; it adds no message.
    if (command !== 'upload' || !operator) setFollowingTail(true);
    switch (command) {
      case 'help':
        addLocalMessage(helpText(commands));
        return true;

      case 'clear':
        clearAllMessages();
        addLocalMessage(t('agent.cmd_cleared'));
        return true;

      // Was an alias for /clear, which deleted the conversation. Now that an
      // agent can hold several, "new" means what it says: start another one and
      // leave this one on the gateway.
      case 'new':
        if (!startNewSession()) {
          addLocalMessage(t('agent.sessions_unavailable'));
        }
        return true;

      case 'upload':
        if (!operator) {
          addLocalMessage(t('auth.not_available'));
          return true;
        }
        // Same picker as the attach button — the input click is allowed here
        // because runCommand fires from the user's Enter keypress, keeping
        // the browser's user-activation requirement satisfied.
        fileInputRef.current?.click();
        return true;

      case 'model': {
        if (!operator) {
          addLocalMessage(t('auth.not_available'));
          return true;
        }
        const name = args.trim();
        if (!name) {
          const current = currentModel
            ? t('agent.cmd_model_current').replace('{model}', currentModel)
            : t('agent.cmd_model_none');
          const list = availableModels.length > 0
            ? `\n${t('agent.cmd_model_available').replace('{models}', availableModels.join(', '))}`
            : '';
          addLocalMessage(`${current}${list}`);
          return true;
        }
        if (name === currentModel) {
          addLocalMessage(t('agent.cmd_model_current').replace('{model}', name));
          return true;
        }
        if (availableModels.length > 0 && !availableModels.includes(name)) {
          addLocalMessage(
            t('agent.cmd_model_unknown')
              .replace('{model}', name)
              .replace('{models}', availableModels.join(', ')),
          );
          return true;
        }
        // switchModel silently no-ops while another switch is in flight, which
        // looks like the command was ignored. Surface that state explicitly.
        if (modelLoading) {
          addLocalMessage(t('agent.cmd_model_busy'));
          return true;
        }
        addLocalMessage(t('agent.cmd_model_switching').replace('{model}', name));
        // Reuse the existing model-switch path (config write + socket rebuild).
        void switchModel(name).catch(() => {
          // switchModel surfaces its own error via context `error` state, but
          // the user just typed a command and expects inline feedback there too.
          addLocalMessage(t('agent.cmd_model_failed').replace('{model}', name));
        });
        return true;
      }

      default:
        addLocalMessage(t('agent.cmd_unknown').replace('{cmd}', `/${command}`));
        return true;
    }
  }, [addLocalMessage, clearAllMessages, startNewSession, currentModel, availableModels, switchModel, modelLoading, operator, commands, setFollowingTail]);

  const [voiceSubmitRequested, setVoiceSubmitRequested] = useState<string | null>(null);
  const cancelVoiceCapture = useRef<(() => void) | null>(null);
  const cancelVoiceAutoSend = useRef<(() => void) | null>(null);
  const handleSend = () => {
    const trimmed = input.trim();
    if (!trimmed) return;
    const command = isSlashCommand(trimmed);
    if (!command && !canSend) return;
    cancelVoiceCapture.current?.();

    // Slash commands are dispatched BEFORE the connectivity check so purely
    // local commands like /help still work during transient disconnects.
    // Network-dependent commands (/clear, /model) self-recover via their own
    // reconnect paths inside the context.
    if (command) {
      runCommand(trimmed);
    } else {
      if (!canSend) return;
      setFollowingTail(true);
      // `//` is the documented escape for a literal leading slash;
      // strip one `/` so `//foo` is sent to the agent as `/foo`.
      sendMessage(trimmed.startsWith('//') ? trimmed.slice(1) : trimmed);
    }
    setShowCommandHint(false);
    writeInput('');
    clearDraft();
    releaseExplicitSend(draftKey, input);
    if (inputRef.current) {
      inputRef.current.style.height = 'auto';
      inputRef.current.focus();
    }
  };

  useEffect(() => {
    if (!voiceSubmitRequested) return;
    setVoiceSubmitRequested(null);
    // A voice timeout submits a normal ready draft, never a local slash command,
    // and never a box that still holds a prompt a link put there: that waits
    // for the operator's own Enter or Send, with the dictated text after it.
    if (voiceSubmitRequested === draftKey && !awaitsExplicitSend(draftKey, input) && canSend && (hydrated || startsConversationOnSend) && !typing && input.trim() && !isSlashCommand(input.trim())) handleSend();
  });

  const isComposingRef = useRef(false);

  const handleKeyDown = (e: React.KeyboardEvent) => {
    if (e.key === 'Escape' && showCommandHint) {
      // Taken here, so the same Escape doesn't also close the model menu.
      e.preventDefault();
      setShowCommandHint(false);
      return;
    }
    if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing && !isComposingRef.current) {
      e.preventDefault();
      // Holding Enter on Jump to latest can move focus here mid-keypress.
      // Only a new press in the composer may send its draft.
      if (!e.repeat) handleSend();
    }
  };

  // ── Image upload (picker + drag-and-drop) ──────────────────────────────
  // Both gestures funnel into one helper: upload each file, then append the
  // returned [IMAGE:<path>] marker to the draft so the user can add context
  // before sending. The gateway sniffs the payload by magic bytes; the
  // client-side type filter only spares an obviously wrong file the round
  // trip. Failures surface as chat-local messages (same channel as unknown
  // slash commands), never as sent messages.
  const [uploading, setUploading] = useState(false);
  const [dragActive, setDragActive] = useState(false);
  const fileInputRef = useRef<HTMLInputElement>(null);
  // dragenter/dragleave fire per child element; a depth counter keeps the
  // overlay stable while the pointer crosses inner boundaries.
  const dragDepthRef = useRef(0);

  const uploadImages = useCallback(async (files: Iterable<File>) => {
    const list = Array.from(files);
    if (list.length === 0) return;
    setUploading(true);
    try {
      for (const file of list) {
        if (file.type && !file.type.startsWith('image/')) {
          addLocalMessage(t('agent.upload_not_image').replace('{name}', file.name));
          continue;
        }
        try {
          const res = await uploadChatImage(agentAlias, file);
          applyInput((prev) => `${prev && !prev.endsWith(' ') ? `${prev} ` : prev}${res.marker} `);
        } catch (err) {
          const message = err instanceof ApiError
            ? err.envelope.message
            : err instanceof Error ? err.message : String(err);
          addLocalMessage(t('agent.upload_failed').replace('{error}', message));
        }
      }
    } finally {
      setUploading(false);
      inputRef.current?.focus();
    }
  }, [agentAlias, addLocalMessage, applyInput]);

  const dragHasFiles = (e: React.DragEvent) => e.dataTransfer.types.includes('Files');

  const handleDragEnter = (e: React.DragEvent) => {
    if (!dragHasFiles(e)) return;
    e.preventDefault();
    if (!operator) return;
    dragDepthRef.current += 1;
    setDragActive(true);
  };
  const handleDragOver = (e: React.DragEvent) => {
    if (dragHasFiles(e)) e.preventDefault();
  };
  const handleDragLeave = (e: React.DragEvent) => {
    if (!dragHasFiles(e) || !operator) return;
    dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
    if (dragDepthRef.current === 0) setDragActive(false);
  };
  const handleDrop = (e: React.DragEvent) => {
    if (!dragHasFiles(e)) return;
    // Without upload the drop is still swallowed, so the browser doesn't
    // navigate away to the file.
    e.preventDefault();
    dragDepthRef.current = 0;
    setDragActive(false);
    if (!operator) return;
    void uploadImages(e.dataTransfer.files);
  };

  const handleTextareaChange = (e: React.ChangeEvent<HTMLTextAreaElement>) => {
    const value = e.target.value;
    // Typing takes the draft back from dictation; it must not be sent without a click.
    cancelVoiceAutoSend.current?.();
    applyInput(value);
    // Hide the command popover once the user moves to arguments or the token
    // no longer matches any command.
    setShowCommandHint(commandHintFor(value));
    fitComposerHeight(e.target);
  };

  // Apply a command from the autocomplete popover: fill the input with the
  // command and a trailing space (for arg-taking commands) or dispatch it
  // immediately when it takes no further input.
  const applyCommandHint = useCallback((spec: CommandSpec) => {
    setShowCommandHint(false);
    const takesArgs = spec.usage.includes('[');
    const value = `/${spec.name}${takesArgs ? ' ' : ''}`;
    applyInput(value);
    inputRef.current?.focus();
  }, [applyInput]);

  const matchedCommands: CommandSpec[] = /^\/[^/\s]*$/.test(input)
    ? matchCommands(input.slice(1), commands)
    : commands.slice();

  const handleCopy = useCallback((msgId: string, content: string) => {
    const onSuccess = () => {
      setCopiedId(msgId);
      setTimeout(() => setCopiedId((prev) => (prev === msgId ? null : prev)), 2000);
    };

    if (navigator.clipboard?.writeText) {
      navigator.clipboard.writeText(content).then(onSuccess).catch(() => {
        fallbackCopy(content) && onSuccess();
      });
    } else {
      fallbackCopy(content) && onSuccess();
    }
  }, []);

  const handleDeleteMessage = useCallback((msgId: string) => {
    deleteMessage(msgId);
  }, [deleteMessage]);

  const handleClearAll = useCallback(() => {
    clearAllMessages();
  }, [clearAllMessages]);

  // Stop button: POST /api/sessions/{id}/abort. The gateway cancels the
  // in-flight turn, the WS handler sends an `error` frame which our
  // onMessage handler already maps to typing=false.
  const handleAbort = useCallback(async () => {
    try {
      await abortSession();
    } catch {
      // Best-effort: surface nothing if the abort itself fails. The
      // user can retry, and any leaked typing state clears on the next
      // server frame.
    }
  }, [abortSession]);

  const toggleCompact = useCallback(() => {
    setCompact((prev) => {
      const next = !prev;
      try { localStorage.setItem('zeroclaw_chat_compact', next ? '1' : '0'); } catch { /* noop */ }
      return next;
    });
  }, []);

  const toggleToolActivity = useCallback(() => {
    setShowToolActivity((prev) => {
      const next = !prev;
      try { localStorage.setItem('zeroclaw_show_tool_activity', next ? '1' : '0'); } catch { /* noop */ }
      return next;
    });
  }, []);

  const toggleKeepThinkingCollapsed = useCallback(() => {
    setKeepThinkingCollapsed((prev) => {
      const next = !prev;
      try { localStorage.setItem('zeroclaw_keep_thinking_collapsed', next ? '1' : '0'); } catch { /* noop */ }
      return next;
    });
  }, []);

  /**
   * Fallback copy using a temporary textarea for HTTP contexts
   * where navigator.clipboard is unavailable.
   */
  function fallbackCopy(text: string): boolean {
    const textarea = document.createElement('textarea');
    textarea.value = text;
    textarea.style.position = 'fixed';
    textarea.style.opacity = '0';
    document.body.appendChild(textarea);
    textarea.select();
    try {
      document.execCommand('copy');
      return true;
    } catch {
      return false;
    } finally {
      document.body.removeChild(textarea);
    }
  }

  const handleModelSwitch = async (model: string) => {
    setShowModelDropdown(false);
    if (model === currentModel) return;
    try {
      await switchModel(model);
    } catch {
      // Error is already set by switchModel internally
    }
  };

  return (
    /* translate="no" / notranslate: browser auto-translation (e.g.
       Chrome → Google Translate) rewrites text nodes into <font> wrappers.
       React reconciliation then trips "Failed to execute 'removeChild' on
       'Node'" and unmounts the view. The crash repro surface spans every
       dynamic-text region on this page: streaming output, ReactMarkdown
       message bodies, the {error} banner above the toolbar, and
       ApprovalBanner (whose <pre>{argumentsSummary}</pre> and per-second
       remainingSec re-render are at least as crash-prone as streaming).
       Hoisting the opt-out to the outermost container covers all of them
       with a single ancestor. Static UI chrome here localizes through
       t() i18n, so losing browser translation on it is intentional. */
    <div
      translate="no"
      className="notranslate relative flex flex-col h-full min-h-0"
      onDragEnter={handleDragEnter}
      onDragOver={handleDragOver}
      onDragLeave={handleDragLeave}
      onDrop={handleDrop}
    >
      {dragActive && (
        <div
          className="absolute inset-2 z-50 flex items-center justify-center pointer-events-none rounded-[var(--radius-md)]"
          style={{
            border: '2px dashed var(--pc-accent)',
            background: 'color-mix(in srgb, var(--pc-accent) 10%, transparent)',
          }}
        >
          <span
            className="px-3 py-1.5 text-sm font-medium rounded-[var(--radius-md)]"
            style={{ background: 'var(--pc-bg-surface)', color: 'var(--pc-accent)' }}
          >
            {t('agent.drop_to_attach')}
          </span>
        </div>
      )}
      {/* Header. A container query rather than a viewport breakpoint, so a
          narrow split pane counts too: below 36rem of header content width
          (@xl) the pickers take their own full-width line, and SessionPicker
          anchors its panel to match. Named so the pickers' `@xl/chat-header`
          variants can't bind to a nearer container. `relative z-10`: older
          engines in our browserslist treat `container-type` as layout
          containment (a stacking context), so later messages would otherwise
          paint over the `z-50` menus. While a picker is open the header rises
          to `z-20`, so in a stacked split view its menu stays above the next
          pane's header. */}
      <div className="@container/chat-header relative z-10 has-[[aria-expanded=true]]:z-20 flex flex-wrap items-center gap-x-4 gap-y-2 px-4 py-2 border-b border-pc-border bg-pc-surface">
        <div className="flex items-center gap-2 min-w-0">
          <AvatarIcon src={avatar} className="h-4 w-4 shrink-0 text-pc-accent" imageClassName="h-6 w-6 shrink-0" />
          <span className="text-sm font-medium text-pc-text truncate">{agentAlias}</span>
          {operator && (
            <Link
              to={`/agent/${encodeURIComponent(agentAlias)}/workspace`}
              className="inline-flex items-center gap-1 px-2 h-6 rounded-[var(--radius-md)] text-xs font-medium text-pc-text-secondary transition-colors hover:text-pc-text hover:bg-[var(--pc-hover)] focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--pc-focus)]"
              title={t('agentchat.open_workspace')}
            >
              <FolderOpen className="h-3.5 w-3.5" />
              {t('agentchat.files')}
            </Link>
          )}
        </div>

        <div className="relative flex items-center justify-between gap-2 min-w-0 w-full @xl/chat-header:w-auto ms-auto">
          {/* Nothing to list or reopen when each socket is its own conversation. */}
          {!conversationPerSocket && <SessionPicker agentAlias={agentAlias} />}

          {/* Operator-only: the active route's usage. Keyed so a conversation
              switch closes it and drops whatever it had loaded. */}
          {operator && visible && !conversationPerSocket && (
            <RouteUsage
              key={sessionId}
              activeRoute={activeRoute}
              currentModel={currentModel}
              codexUsageAvailable={codexUsageAvailable}
              routeReady={routeReady}
              liveUsage={liveConversationUsage}
              agentAlias={agentAlias}
              modelInfoVersion={modelInfoVersion}
              switching={modelLoading}
              connected={connected}
              busy={typing}
              sessionId={sessionId}
              fetchUsage={checkCodexUsage}
            />
          )}

          {operator ? (
            <div className="relative min-w-0" ref={modelDropdownRef}>
              <button
                ref={modelButtonRef}
                type="button"
                onClick={() => setShowModelDropdown((v) => !v)}
                aria-expanded={modelMenuOpen}
                aria-controls={modelMenuOpen ? modelMenuId : undefined}
                disabled={modelLoading || typing || (availableModels.length === 0 && currentModel === null)}
                className="flex items-center gap-2 px-3 h-7 max-w-full rounded-[var(--radius-md)] text-xs font-medium border border-pc-border bg-pc-elevated text-pc-text-secondary transition-colors hover:text-pc-text hover:border-pc-border-strong disabled:opacity-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--pc-focus)]"
              >
                <span className="max-w-[180px] truncate">
                  {modelLoading
                    ? t('agent.model_switching')
                    : (currentModel ?? (availableModels.length === 0 ? t('agent.model_loading') : t('agent.select_model')))}
                </span>
                <ChevronDown className="h-3 w-3 shrink-0" />
              </button>

              {modelMenuOpen && (
                <div id={modelMenuId} className="absolute end-0 mt-1.5 rounded-[var(--radius-md)] border border-pc-border bg-pc-elevated shadow-[var(--pc-shadow-md)] z-50 py-1 min-w-[200px] max-h-60 overflow-y-auto">
                  {availableModels.map((model) => {
                    const isActive = model === currentModel;
                    return (
                      <button
                        key={model}
                        type="button"
                        onClick={() => handleModelSwitch(model)}
                        className={`w-full text-left px-3 py-2 text-xs transition-colors ${
                          isActive
                            ? 'text-pc-accent bg-pc-accent/10'
                            : 'text-pc-text hover:bg-[var(--pc-hover)]'
                        }`}
                      >
                        {model}
                      </button>
                    );
                  })}
                </div>
              )}
            </div>
          ) : (
            // Read-only: switching rewrites the agent's config for everyone.
            <span
              data-model-readonly=""
              className="flex items-center px-3 h-7 rounded-[var(--radius-md)] text-xs font-medium border border-pc-border bg-pc-elevated text-pc-text-secondary"
            >
              <span className="max-w-[180px] truncate">{currentModel ?? t('agent.model_loading')}</span>
            </span>
          )}
        </div>
      </div>

      {error && (
        <div className="px-4 py-2 border-b border-status-error/20 bg-status-error/10 text-status-error flex items-center gap-2 text-sm animate-fade-in">
          <AlertCircle className="h-4 w-4 shrink-0" />
          {error}
        </div>
      )}
      {(conversationLimited || sessionOpenElsewhere) && (
        <div
          data-conversation-limit={conversationLimited ? '' : undefined}
          className="px-4 py-2 border-b border-pc-border bg-pc-surface text-pc-text-secondary flex items-center gap-2 text-sm animate-fade-in"
        >
          <AlertCircle className="h-4 w-4 shrink-0" />
          <span className="flex-1">
            {sessionOpenElsewhere ? t('agent.session_busy') : t('agent.conversation_limit')}
          </span>
          <Button size="sm" variant="ghost" onClick={retryConnection}>
            {t('common.retry')}
          </Button>
        </div>
      )}

      {messages.length > 0 && (
        <div className="flex flex-wrap items-center justify-end gap-2 px-4 py-2 border-b border-pc-border bg-pc-surface">
          <Button
            variant="ghost"
            size="sm"
            onClick={toggleCompact}
            aria-label={t('agent.compact_mode')}
          >
            {compact ? <Maximize2 className="h-3 w-3" /> : <Minimize2 className="h-3 w-3" />}
            {t('agent.compact_mode')}
          </Button>
          <Button
            variant="ghost"
            size="sm"
            onClick={toggleToolActivity}
            aria-label={showToolActivity ? t('agent.tool_activity_hide') : t('agent.tool_activity_show')}
            aria-pressed={showToolActivity}
          >
            <Wrench className="h-3 w-3" />
            {showToolActivity ? t('agent.tool_activity_hide') : t('agent.tool_activity_show')}
          </Button>
          <Button
            variant="ghost"
            size="sm"
            onClick={toggleKeepThinkingCollapsed}
            aria-pressed={keepThinkingCollapsed}
            className="aria-pressed:border-pc-accent aria-pressed:bg-pc-accent/10"
          >
            {/* A check while on, so the pressed state doesn't rely on the
                accent colour alone. */}
            {keepThinkingCollapsed && <Check className="h-3 w-3" />}
            <Brain className="h-3 w-3" />
            {t('agent.thinking_keep_collapsed')}
          </Button>
          <Button
            variant="danger"
            size="sm"
            onClick={handleClearAll}
            aria-label={t('agent.clear_all')}
          >
            <Trash2 className="h-3 w-3" />
            {t('agent.clear_all')}
          </Button>
        </div>
      )}

      {/* Messages area. The onScroll handler only records whether the pane is
          still near the tail; it never treats scroll events as a gesture, so
          the component's own scroll-to-bottom keeps following intact. */}
      <div
        ref={messagesContainerRef}
        onScroll={handleMessagesScroll}
        className={`flex-1 min-h-0 overflow-y-auto overscroll-contain p-4 ${compact ? 'space-y-1.5' : 'space-y-4'}`}
      >
        {messages.length === 0 && (
          <div className="flex flex-col items-center justify-center h-full text-center animate-fade-in text-pc-text-muted">
            <div className="h-14 w-14 rounded-[var(--radius-lg)] flex items-center justify-center mb-4 bg-pc-accent/10">
              <AvatarIcon src={avatar} className="h-7 w-7 text-pc-accent" imageClassName="h-full w-full" />
            </div>
            {/* Until the transcript lands, an empty list means "still loading",
                not "empty conversation" — saying the latter misreports a
                conversation the operator just picked precisely because it has
                history in it. */}
            {hydrated ? (
              <>
                <p className="text-base font-semibold mb-1 text-pc-text">{t('agentchat.empty_title')}</p>
                <p className="text-sm text-pc-text-muted">{t('agent.start_conversation')}</p>
                {conversationPerSocket && (
                  <p data-conversation-scope-note="" className="text-xs mt-2 text-pc-text-faint">
                    {t('agent.conversation_ends_with_page')}
                  </p>
                )}
              </>
            ) : (
              <p className="text-sm text-pc-text-muted">{t('agent.session_loading')}</p>
            )}
          </div>
        )}

        {messages
          .filter((msg) => showToolActivity || !msg.toolCall)
          .map((msg, idx) => (
            <MessageItem
              key={msg.id}
              msg={msg}
              avatar={avatar}
              idx={idx}
              compact={compact}
              isCopied={copiedId === msg.id}
              onCopy={handleCopy}
              onDelete={handleDeleteMessage}
            />
          ))}

        {typing && (
          <div className="flex items-start gap-3 animate-fade-in">
            <div className="flex-shrink-0 w-8 h-8 rounded-[var(--radius-md)] flex items-center justify-center border border-pc-border bg-pc-elevated">
              <AvatarIcon src={avatar} className="h-4 w-4 text-pc-accent" imageClassName="h-full w-full" />
            </div>
            {liveContent || streamingThinking ? (
              <div className="rounded-[var(--radius-lg)] px-4 py-3 border border-pc-border bg-pc-elevated text-pc-text max-w-[75%]">
                {streamingThinking && (
                  <details className="mb-2" open={keepThinkingCollapsed ? undefined : !liveContent}>
                    <summary className="text-xs cursor-pointer select-none text-pc-text-muted">{t('agentchat.thinking')}{!liveContent && '...'}</summary>
                    <pre className="text-xs mt-1 whitespace-pre-wrap break-words leading-relaxed overflow-auto max-h-60 p-2 rounded-[var(--radius-sm)] text-pc-text-muted bg-pc-code">{streamingThinking}</pre>
                  </details>
                )}
                {liveContent && <p className="text-sm whitespace-pre-wrap break-words leading-relaxed">{liveContent}</p>}
              </div>
            ) : (
              <div className="rounded-[var(--radius-lg)] px-4 py-3 border border-pc-border bg-pc-elevated flex items-center gap-1.5">
                <span className="bounce-dot w-1.5 h-1.5 rounded-full bg-pc-accent" />
                <span className="bounce-dot w-1.5 h-1.5 rounded-full bg-pc-accent" />
                <span className="bounce-dot w-1.5 h-1.5 rounded-full bg-pc-accent" />
              </div>
            )}
          </div>
        )}
      </div>

      {showJumpToLatest && (
        <div className="relative h-0 shrink-0">
          <button
            type="button"
            aria-label={t('agent.jump_to_latest')}
            title={t('agent.jump_to_latest')}
            className="absolute bottom-3 left-1/2 -translate-x-1/2 grid size-11 place-items-center rounded-full border border-pc-border bg-pc-elevated text-pc-text shadow-lg hover:border-pc-border-strong hover:text-pc-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--pc-focus)]"
            onMouseDown={(event) => {
              // A pointer jump should not blur a draft in either split pane.
              if (document.activeElement?.tagName === 'TEXTAREA') event.preventDefault();
            }}
            onClick={(event) => {
              jumpToLatest();
              // The button disappears. Keep keyboard users past the message
              // controls, without raising the soft keyboard on touch. Never
              // focus Stop: a held Enter key could cancel the current turn.
              if (event.detail === 0) {
                const target = composerDisabled ? composerRowRef.current : inputRef.current;
                target?.focus({ preventScroll: true });
              }
            }}
          >
            <ArrowDown className="size-5" aria-hidden />
          </button>
        </div>
      )}

      {/* Tool approval banner — supervised-mode consent prompt. */}
      {pendingApproval && (
        <ApprovalBanner pending={pendingApproval} onRespond={respondToApproval} />
      )}

      <div className="shrink-0 border-t border-pc-border bg-pc-surface p-4">
        {/* Slash-command autocomplete popover */}
        {showCommandHint && matchedCommands.length > 0 && (
          <div className="relative max-w-4xl mx-auto">
            <div
              className="absolute bottom-1 left-0 rounded-xl border shadow-lg z-50 py-1 min-w-[260px] overflow-hidden"
              style={{ background: 'var(--pc-bg-elevated)', borderColor: 'var(--pc-border)' }}
            >
              <div
                className="px-3 py-1 text-[10px] uppercase tracking-wide"
                style={{ color: 'var(--pc-text-faint)' }}
              >
                {t('agent.cmd_hint_title')}
              </div>
              {matchedCommands.map((spec) => (
                <button
                  key={spec.name}
                  type="button"
                  onMouseDown={(e) => { e.preventDefault(); applyCommandHint(spec); }}
                  className="w-full text-left px-3 py-2 text-xs transition-colors flex items-center gap-2"
                  style={{ color: 'var(--pc-text-primary)' }}
                  onMouseEnter={(e) => { e.currentTarget.style.background = 'var(--pc-bg-surface)'; }}
                  onMouseLeave={(e) => { e.currentTarget.style.background = 'transparent'; }}
                >
                  <span className="font-mono font-medium" style={{ color: 'var(--pc-accent)' }}>{spec.usage}</span>
                  <span className="truncate" style={{ color: 'var(--pc-text-muted)' }}>{t(spec.descriptionKey)}</span>
                </button>
              ))}
            </div>
          </div>
        )}
        <div ref={composerRowRef} tabIndex={-1} className="flex items-end gap-3 max-w-4xl mx-auto">
          <BrowserVoiceControls key={draftKey} captureRef={cancelVoiceCapture} autoSendCancelRef={cancelVoiceAutoSend} onSilence={() => setVoiceSubmitRequested(draftKey)} messages={messages} hydrated={hydrated} typing={typing} onTranscript={text => applyInput(prev => `${prev}${prev && !/\s$/.test(prev) ? ' ' : ''}${text}`)} />
          {operator && (
            <>
              <input
                ref={fileInputRef}
                type="file"
                accept="image/*"
                multiple
                className="hidden"
                onChange={(e) => {
                  if (e.target.files) void uploadImages(e.target.files);
                  // Reset so picking the same file again re-fires onChange.
                  e.target.value = '';
                }}
              />
              <Button
                variant="ghost"
                size="md"
                onClick={() => fileInputRef.current?.click()}
                disabled={uploading}
                className="flex-shrink-0 w-10 px-0"
                aria-label={t('agent.attach_image')}
                title={t('agent.attach_image')}
              >
                {uploading
                  ? <Loader2 className="h-4 w-4 animate-spin" />
                  : <ImagePlus className="h-4 w-4" />}
              </Button>
            </>
          )}
          <textarea
            ref={inputRef}
            rows={1}
            value={input}
            onChange={handleTextareaChange}
            onKeyDown={handleKeyDown}
            onCompositionStart={() => { isComposingRef.current = true; }}
            onCompositionEnd={() => { isComposingRef.current = false; }}
            placeholder={!canSend
              ? t('agent.connecting')
              : !hydrated
                ? t('agent.session_loading')
                : typing
                  ? t('agent.running')
                  : t('agent.type_message')}
            disabled={composerDisabled}
            className="flex-1 px-4 text-sm resize-none rounded-[var(--radius-md)] border border-pc-border bg-pc-input text-pc-text placeholder:text-pc-text-muted transition-colors focus:outline-none focus:border-pc-accent focus:ring-2 focus:ring-pc-accent/30 disabled:opacity-40"
            style={{ minHeight: '40px', maxHeight: '200px', paddingTop: '9px', paddingBottom: '9px' }}
          />
          {/* Stop and Send render as the same <button>; the refocus effect
              reads it here so pressing Stop still returns focus to the box. */}
          <span ref={composerActionRef} className="contents">
          {typing ? (
            <Button
              variant="danger"
              size="md"
              onClick={handleAbort}
              className="flex-shrink-0 w-10 px-0"
              aria-label={t('agent.stop')}
              title={t('agent.stop')}
            >
              <Square className="h-4 w-4" fill="currentColor" />
            </Button>
          ) : (
            <Button
              variant="primary"
              size="md"
              onClick={handleSend}
              disabled={!canSend || !hydrated || !input.trim()}
              className="flex-shrink-0 w-10 px-0"
              aria-label={t('agent.send')}
            >
              <Send className="h-4 w-4" />
            </Button>
          )}
          </span>
        </div>
        <div className="flex items-center justify-between mt-2 gap-2 max-w-4xl mx-auto">
          <div className="flex items-center gap-2">
            <span
              className="status-dot"
              style={typing
                ? { background: 'var(--pc-accent)', boxShadow: '0 0 6px var(--pc-accent)' }
                : connected
                  ? { background: 'var(--color-status-success)', boxShadow: '0 0 6px var(--color-status-success)' }
                  : startsConversationOnSend
                    ? { background: 'var(--pc-text-faint)' }
                    : { background: 'var(--color-status-error)', boxShadow: '0 0 6px var(--color-status-error)' }
              }
            />
            <span className="text-[10px]" style={{ color: 'var(--pc-text-faint)' }}>
              {typing
                ? t('agent.running')
                : connected
                  ? t('agent.connected_status')
                  : startsConversationOnSend
                    ? t('agent.ready_status')
                    : t('agent.disconnected_status')}
            </span>
          </div>
          <ContextBar contextMaxTokens={contextMaxTokens} contextModelWindow={contextModelWindow} contextInputTokens={contextInputTokens} contextInputTokensSource={contextInputTokensSource} />
        </div>
      </div>
    </div>
  );
}

// Each chat message is rendered through this memoized component so that
// typing into the input does not re-render every existing message (and
// re-run ReactMarkdown on each one). Keep the prop surface small and pass
// `isCopied` rather than the parent's full copiedId so only the affected
// row re-renders when the copy indicator flips.
interface MessageItemProps {
  msg: ChatMessage;
  avatar: string | null;
  idx: number;
  compact: boolean;
  isCopied: boolean;
  onCopy: (id: string, content: string) => void;
  onDelete: (id: string) => void;
}

const MessageItem = memo(function MessageItem({
  msg,
  avatar,
  idx,
  compact,
  isCopied,
  onCopy,
  onDelete,
}: MessageItemProps) {
  // Locally-composed user input and locally-generated command output are
  // verbatim and never carry the gateway's `[timestamp]` prefix, so don't strip
  // them (that would clip a message starting with a bracketed datetime). Only
  // server-sourced messages can be prefixed.
  const cleanContent = displayMessageText(msg);

  return (
    <div
      className={`group flex items-start ${compact ? 'gap-2' : 'gap-3'} ${
        msg.role === 'user' ? 'flex-row-reverse animate-slide-in-right' : 'animate-slide-in-left'
      }`}
      style={{ animationDelay: `${Math.min(idx * 30, 200)}ms` }}
    >
      {!compact && (
        <div
          className={`flex-shrink-0 w-8 h-8 rounded-[var(--radius-md)] flex items-center justify-center border ${
            msg.notice
              ? 'bg-status-warning/10 border-status-warning/30'
              : msg.role === 'user'
              ? 'bg-pc-accent/15 border-pc-accent/30'
              : 'bg-pc-elevated border-pc-border'
          }`}
        >
          {msg.notice ? (
            <AlertCircle className="h-4 w-4 text-status-warning" />
          ) : msg.role === 'user' ? (
            <User className="h-4 w-4 text-pc-accent" />
          ) : (
            <AvatarIcon src={avatar} className="h-4 w-4 text-pc-accent" imageClassName="h-full w-full" />
          )}
        </div>
      )}
      <div className="relative max-w-[75%]">
        <div
          className={`${compact ? 'rounded-[var(--radius-md)] px-3 py-1.5 border' : 'rounded-[var(--radius-lg)] px-4 py-3 border'} text-pc-text ${
            msg.notice
              ? 'bg-status-warning/5 border-status-warning/30'
              : msg.role === 'user'
              ? 'bg-pc-accent/10 border-pc-accent/20'
              : 'bg-pc-elevated border-pc-border'
          }`}
        >
          {msg.thinking && (
            <details className="mb-2">
              <summary className="text-xs cursor-pointer select-none text-pc-text-muted">{t('agentchat.thinking')}</summary>
              <pre className="text-xs mt-1 whitespace-pre-wrap break-words leading-relaxed overflow-auto max-h-60 p-2 rounded-[var(--radius-sm)] text-pc-text-muted bg-pc-code">{msg.thinking}</pre>
            </details>
          )}
          {msg.toolCall ? (
            <ToolCallCard toolCall={msg.toolCall} />
          ) : msg.markdown ? (
            <div className={`${compact ? 'text-xs' : 'text-sm'} break-words leading-relaxed chat-markdown`}><ReactMarkdown remarkPlugins={[remarkGfm]} components={markdownComponents}>{cleanContent}</ReactMarkdown></div>
          ) : (
            <p className={`${compact ? 'text-xs' : 'text-sm'} whitespace-pre-wrap break-words leading-relaxed`}>{cleanContent}</p>
          )}
          {!compact && (
            <p className="text-[10px] mt-1.5 text-pc-text-faint">
              {msg.timestamp.toLocaleTimeString()}
            </p>
          )}
        </div>
        <div className="flex items-center justify-end gap-1 mt-1 opacity-0 group-hover:opacity-100 transition-opacity">
          <button
            onClick={() => onCopy(msg.id, cleanContent)}
            aria-label={t('agent.copy_message')}
            className="p-1 rounded-[var(--radius-sm)] text-pc-text-muted hover:text-pc-text transition-colors"
          >
            {isCopied ? (
              <Check className="h-3.5 w-3.5 text-status-success" />
            ) : (
              <Copy className="h-3.5 w-3.5" />
            )}
          </button>
          <button
            onClick={() => onDelete(msg.id)}
            aria-label={t('agent.delete_message')}
            className="p-1 rounded-[var(--radius-sm)] text-pc-text-muted hover:text-status-error transition-colors"
          >
            <X className="h-3.5 w-3.5" />
          </button>
        </div>
      </div>
    </div>
  );
});
