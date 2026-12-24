import assert from 'node:assert/strict';
import test from 'node:test';
import {
  askResponseFrame,
  isAcceptableAskAnswer,
  pendingAskFromFrame,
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
