// Pure completion/turn-stream reducer used by AgentContext's WebSocket handler
// so the production lifecycle is testable without mounting React. This file
// makes no DOM/i18n/UUID side effects; it owns only per-turn stream state and
// completion classification.

/** Accumulated per-turn streaming state the reducer folds frames into. */
export interface TurnStreamState {
  /** Content deltas concatenated so far this turn (`chunk` frames). */
  pendingContent: string;
  /** Reasoning deltas concatenated so far this turn (`thinking` frames). */
  pendingThinking: string;
  /** Thinking snapshot taken at `chunk_reset`, before display state cleared. */
  capturedThinking: string;
  /** Whether a real `tool_call` (with a name) arrived this turn. */
  hadToolCall: boolean;
}

/** Fresh per-turn state. Returned after every completion so the next turn
 *  starts clean — the "ref state resets across turns" invariant. */
export function initialTurnStreamState(): TurnStreamState {
  return {
    pendingContent: '',
    pendingThinking: '',
    capturedThinking: '',
    hadToolCall: false,
  };
}

/** Events that affect the current turn's accumulated stream state. The handler
 *  maps gateway frames and local lifecycle boundaries to these before folding;
 *  events the completion decision does not depend on are not modeled. */
export type TurnStreamFrame =
  | { type: 'thinking'; content?: string }
  | { type: 'chunk'; content?: string }
  | { type: 'chunk_reset' }
  // `hasName` mirrors the handler's `if (!msg.name) break` guard: a nameless
  // observability telemetry frame is not a real tool call and must not flip
  // `hadToolCall`.
  | { type: 'tool_call'; hasName: boolean }
  | { type: 'done' | 'message'; full_response?: string; content?: string }
  // Every terminal/non-completion boundary resets the same canonical state.
  // `turn_start` is emitted locally after a new message is sent.
  | { type: 'turn_start' | 'aborted' | 'error' | 'reset' };

/** What the handler should do with the finished turn. `commit` renders an
 *  assistant bubble (possibly empty content when reasoning is present);
 *  `diagnostic` renders the one-off no-output notice; `skip` renders nothing
 *  (the tool cards are already the visible record). */
export type CompletionOutcome =
  | { kind: 'commit'; content: string; thinking?: string }
  | { kind: 'diagnostic' }
  | { kind: 'skip' };

/**
 * The text the live (in-flight) bubble should show for the accumulated stream.
 *
 * Some models send a bare "\n\n" as the content of a tool-call-only segment.
 * The committed bubble trims that when `done` arrives, but the live bubble
 * renders the raw stream with `whitespace-pre-wrap`, so the same whitespace
 * shows as blank lines — and, when there is no prose at all, a tall empty
 * bubble for every tool call. Edge whitespace is never meaningful in the
 * preview; blank lines inside a segment are kept.
 */
export function visibleStreamText(content: string): string {
  // Drop leading blank lines but keep indentation, and drop trailing
  // whitespace, which is never meaningful in the preview. A provider that
  // streams CRLF edges sends `"\r\n"`, so both characters are stripped —
  // matching the runtime normalizer, which trims `['\n', '\r']`.
  return content.replace(/^[\r\n]+/, '').replace(/\s+$/, '');
}

/** Classify a finished turn from its accumulated state and the terminal frame.
 *  Pure: the whole reasoning-only / empty / tool-only decision lives here. */
export function classifyCompletion(
  state: TurnStreamState,
  frame: { full_response?: string; content?: string },
): CompletionOutcome {
  // Fallback chain matches the handler: an explicit `full_response`, then a
  // frame `content`, then whatever was streamed live.
  const raw = frame.full_response ?? frame.content ?? state.pendingContent;
  // Trim so whitespace-only content (models that emit "\n\n" alongside
  // tool_calls) does not create a blank bubble.
  const content = raw.trim();
  const thinking =
    state.capturedThinking || state.pendingThinking || undefined;

  if (content || thinking) {
    // Reasoning-only turns land here with empty content but present thinking,
    // so the turn is visible instead of vanishing silently.
    return { kind: 'commit', content, thinking };
  }
  if (!state.hadToolCall) {
    // Nothing at all on a clean completion — surface a diagnostic so the turn
    // does not disappear. Mirrors zerocode's zc-turn-no-output.
    return { kind: 'diagnostic' };
  }
  // Empty content but tools ran: their cards are the record, render nothing.
  return { kind: 'skip' };
}

/** Fold one frame into the turn state. For `done`/`message` the returned
 *  `completion` is the classification and the returned `state` is fresh (the
 *  turn is over); for every other frame `completion` is null and `state`
 *  carries the accumulation forward. */
export function reduceTurnFrame(
  state: TurnStreamState,
  frame: TurnStreamFrame,
): { state: TurnStreamState; completion: CompletionOutcome | null } {
  switch (frame.type) {
    case 'thinking':
      return {
        state: { ...state, pendingThinking: state.pendingThinking + (frame.content ?? '') },
        completion: null,
      };
    case 'chunk':
      return {
        state: { ...state, pendingContent: state.pendingContent + (frame.content ?? '') },
        completion: null,
      };
    case 'chunk_reset':
      // Snapshot thinking, then clear the live display buffers. The server
      // signals the authoritative done message follows.
      return {
        state: {
          ...state,
          capturedThinking: state.pendingThinking,
          pendingContent: '',
          pendingThinking: '',
        },
        completion: null,
      };
    case 'tool_call':
      if (!frame.hasName) return { state, completion: null };
      return { state: { ...state, hadToolCall: true }, completion: null };
    case 'done':
    case 'message': {
      const completion = classifyCompletion(state, frame);
      // Turn is over: hand back fresh state so the next turn starts clean.
      return { state: initialTurnStreamState(), completion };
    }
    case 'turn_start':
    case 'aborted':
    case 'error':
    case 'reset':
      return { state: initialTurnStreamState(), completion: null };
  }
}

/**
 * Whether an `error` frame ends the running turn. Some codes refuse only the
 * request that caused them, so the turn keeps streaming: `CAPABILITY_MISSING`
 * (a message sent mid-turn, or an SOP approval answer, on a gateway that
 * serves chat through the core), `INVALID_JSON` (a malformed client frame),
 * `APPROVAL_ACTION_UNAVAILABLE` (an unacknowledged approval action), and
 * `STEERING_QUEUE_FULL` / `STEERING_CLOSED` (a mid-turn steering message
 * the running turn could not queue). Every other error code ends it.
 */
export function errorEndsTurn(code: string | undefined): boolean {
  return code !== 'CAPABILITY_MISSING' && code !== 'INVALID_JSON'
    && code !== 'APPROVAL_ACTION_UNAVAILABLE'
    && code !== 'INVALID_ASK_RESPONSE'
    && code !== 'STEERING_QUEUE_FULL' && code !== 'STEERING_CLOSED';
}
