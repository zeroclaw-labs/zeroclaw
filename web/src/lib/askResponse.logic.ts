/** Helpers for the gateway `ask_request` / `ask_response` chat frames. */

export interface PendingAsk {
  requestId: string;
  question: string;
  /** Empty means a free-form question. */
  choices: string[];
  timeoutSecs: number;
  /** Wall-clock millis when the request arrived; used to compute remaining time. */
  receivedAt: number;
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
