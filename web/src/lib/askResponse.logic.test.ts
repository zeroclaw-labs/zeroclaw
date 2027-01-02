import assert from 'node:assert/strict';
import test from 'node:test';
import {
  askResponseFrame,
  dropExpiredPendingAsks,
  enqueuePendingAsk,
  isAcceptableAskAnswer,
  msUntilNextPendingAskExpiry,
  pendingAskFromFrame,
  retryRefusedAsk,
  type PendingAsk,
} from './askResponse.logic.ts';

test('ask_request frames become a pending question', () => {
  const pending = pendingAskFromFrame({
    request_id: 'q-1',
    question: 'Deploy now?',
    choices: ['Yes', 'No'],
    timeout_secs: 30,
  }, 1_000);
  assert.deepEqual(pending, {
    requestId: 'q-1',
    question: 'Deploy now?',
    choices: ['Yes', 'No'],
    timeoutSecs: 30,
    receivedAt: 1_000,
  });
});

test('an empty choices list is a free-form question', () => {
  const pending = pendingAskFromFrame({
    request_id: 'q-2',
    question: 'What should I name it?',
    choices: [],
    timeout_secs: 120,
  }, 2_000);
  assert.equal(pending?.choices.length, 0);
});

test('ask_request without an id or question is ignored', () => {
  assert.equal(pendingAskFromFrame({ question: 'Hi?' }), null);
  assert.equal(pendingAskFromFrame({ request_id: 'q-3' }), null);
  assert.equal(pendingAskFromFrame({ request_id: 'q-3', question: '' }), null);
});

test('choice answers must match an offered option', () => {
  assert.equal(isAcceptableAskAnswer(['Yes', 'No'], 'Yes'), true);
  assert.equal(isAcceptableAskAnswer(['Yes', 'No'], 'Maybe'), false);
  assert.equal(isAcceptableAskAnswer([], 'free text'), true);
  assert.equal(isAcceptableAskAnswer([], ''), false);
});

function ask(requestId: string, receivedAt: number, timeoutSecs = 30): PendingAsk {
  return {
    requestId,
    question: `${requestId}?`,
    choices: [],
    timeoutSecs,
    receivedAt,
  };
}

test('a later ask_request stays behind the earlier waiting question', () => {
  const first = ask('ask-1', 1_000);
  const second = ask('ask-2', 2_000);
  const queued = enqueuePendingAsk(enqueuePendingAsk([], first), second);
  assert.deepEqual(queued.map((item) => item.requestId), ['ask-1', 'ask-2']);
  assert.deepEqual(
    enqueuePendingAsk(queued, first).map((item) => item.requestId),
    ['ask-1', 'ask-2'],
  );
});

test('a refusal without a request id must not guess between submissions', () => {
  const first = { ...ask('ask-1', 1_000), submitted: true };
  const second = { ...ask('ask-2', 2_000), submitted: true };
  const queue = [first, second];
  assert.equal(retryRefusedAsk(queue), queue);
  assert.equal(retryRefusedAsk(queue, 'unknown'), queue);
  assert.equal(retryRefusedAsk([first])[0]?.submitted, false);
});

test('expired questions leave the queue without dropping a later live one', () => {
  const expired = ask('ask-old', 0, 1);
  const live = ask('ask-live', 2_000, 30);
  const remaining = dropExpiredPendingAsks([expired, live], 2_000);
  assert.deepEqual(remaining.map((item) => item.requestId), ['ask-live']);
  assert.equal(msUntilNextPendingAskExpiry([live], 2_000), 30_500);
  assert.equal(msUntilNextPendingAskExpiry([], 2_000), null);
});

test('ask_response carries exactly one of answer or dismissed', () => {
  assert.deepEqual(askResponseFrame('q-1', { answer: 'No' }), {
    type: 'ask_response',
    request_id: 'q-1',
    answer: 'No',
  });
  assert.deepEqual(askResponseFrame('q-1', { dismissed: true }), {
    type: 'ask_response',
    request_id: 'q-1',
    dismissed: true,
  });
});
