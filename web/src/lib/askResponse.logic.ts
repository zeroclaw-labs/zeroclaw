/** Helpers for the gateway `ask_request` / `ask_response` chat frames. */

export interface PendingAsk {
  requestId: string;
  question: string;
  /** Empty means a free-form question. */
  choices: string[];
  timeoutSecs: number;
  /** Wall-clock millis when the request arrived; used to compute remaining time. */
  receivedAt: number;
  /** Sent on this socket. Keep the question until expiry or turn end in case of refusal. */
  submitted?: boolean;
}

export type AskReply =
  | { answer: string }
  | { dismissed: true };

/** Read a live `ask_request` frame. Missing id or question is ignored. */
export function pendingAskFromFrame(
  frame: {
    request_id?: string;
    question?: string;
    choices?: unknown;
    timeout_secs?: number;
  },
  receivedAt = Date.now(),
): PendingAsk | null {
  const requestId = frame.request_id?.trim();
  const question = frame.question;
  if (!requestId || typeof question !== 'string' || question.length === 0) {
    return null;
  }
  const choices = Array.isArray(frame.choices)
    ? frame.choices.filter((choice): choice is string => typeof choice === 'string')
    : [];
  const timeoutSecs = typeof frame.timeout_secs === 'number' && frame.timeout_secs > 0
    ? frame.timeout_secs
    : 300;
  return { requestId, question, choices, timeoutSecs, receivedAt };
}

/** True when `answer` is a non-empty reply the gateway will accept. */
export function isAcceptableAskAnswer(choices: readonly string[], answer: string): boolean {
  if (answer.length === 0) return false;
  return choices.length === 0 || choices.includes(answer);
}

/** Append a question unless that `request_id` is already waiting. */
export function enqueuePendingAsk(
  queue: readonly PendingAsk[],
  next: PendingAsk,
): PendingAsk[] {
  if (queue.some((item) => item.requestId === next.requestId)) {
    return queue as PendingAsk[];
  }
  return [...queue, next];
}

/** Older gateways omit the id. Only retry if the refusal is unambiguous. */
export function retryRefusedAsk(queue: PendingAsk[], requestId?: string): PendingAsk[] {
  const submitted = queue.filter((ask) => ask.submitted);
  const refused = requestId === undefined
    ? (submitted.length === 1 ? submitted[0] : undefined)
    : submitted.find((ask) => ask.requestId === requestId);
  if (!refused) return queue;
  return queue.map((ask) => ask === refused ? { ...ask, submitted: false } : ask);
}

/**
 * Drop questions whose gateway timeout has elapsed. The extra 500ms matches
 * the dashboard's previous single-question grace period.
 */
export function dropExpiredPendingAsks(
  queue: readonly PendingAsk[],
  now: number,
): PendingAsk[] {
  return queue.filter((item) => {
    const remainingMs = item.timeoutSecs * 1000 - (now - item.receivedAt) + 500;
    return remainingMs > 0;
  });
}

/** Milliseconds until the earliest waiting question should be dropped. */
export function msUntilNextPendingAskExpiry(
  queue: readonly PendingAsk[],
  now: number,
): number | null {
  if (queue.length === 0) return null;
  return Math.min(
    ...queue.map((item) => item.timeoutSecs * 1000 - (now - item.receivedAt) + 500),
  );
}

/** Client → server `ask_response` body. Exactly one of answer or dismissed. */
export function askResponseFrame(requestId: string, reply: AskReply): {
  type: 'ask_response';
  request_id: string;
  answer?: string;
  dismissed?: true;
} {
  if ('dismissed' in reply) {
    return { type: 'ask_response', request_id: requestId, dismissed: true };
  }
  return { type: 'ask_response', request_id: requestId, answer: reply.answer };
}
