import assert from 'node:assert/strict';
import test from 'node:test';
import {
  normalizeServerUserContent,
  uncommittedLocalTail,
  type HydrationBubble,
} from './chatHydration.logic.ts';

const stamp = (prompt: string) => `[CURRENT DATE & TIME: 2026-10-01 10:00:00 UTC]\n\n${prompt}`;
const user = (content: string, local = false): HydrationBubble => ({ role: 'user', content, local });
const agent = (content: string): HydrationBubble => ({ role: 'agent', content });

test('strips the runtime date prefix the gateway persists on user rows', () => {
  assert.equal(normalizeServerUserContent(stamp('long task')), 'long task');
  assert.equal(normalizeServerUserContent('long task'), 'long task');
  assert.equal(
    normalizeServerUserContent('Explain [CURRENT DATE & TIME: x] literally'),
    'Explain [CURRENT DATE & TIME: x] literally',
  );
});

test('an empty snapshot keeps the in-flight prompt and what followed it', () => {
  const local = [user('long task', true), agent('partial tool bubble')];
  assert.deepEqual(uncommittedLocalTail([], local), local);
});

test('a snapshot that already holds the prompt yields no tail', () => {
  const local = [user('long task', true), agent('done')];
  assert.deepEqual(uncommittedLocalTail([stamp('long task')], local), []);
});

test('only the last prompt and its trailing bubbles are returned', () => {
  const local = [user('one', true), agent('a1'), user('two', true), agent('tool')];
  assert.deepEqual(
    uncommittedLocalTail([stamp('one')], local),
    [user('two', true), agent('tool')],
  );
});

test('a repeated prompt is not mistaken for the committed one', () => {
  const prompt = user('continue', true);
  const local = [prompt];
  for (const count of [1, 2, 3, 4]) {
    const committed = Array<string>(count).fill(stamp('continue'));
    // Equal counts can also mean a second client sent the same prompt or
    // local history was truncated. Only server turn IDs can disambiguate.
    assert.deepEqual(uncommittedLocalTail(committed, local), [], `committed: ${count}`);
    local.push(agent(`r${count}`), prompt);
    assert.deepEqual(uncommittedLocalTail(committed, local), [prompt], `in flight: ${count}`);
  }
});

test('server-rebuilt bubbles from an earlier reload count toward the local occurrences', () => {
  // After a prior reload the older "continue" is a server-rebuilt (non-local,
  // still date-prefixed) bubble; only the new one carries local: true.
  const local = [user(stamp('continue')), agent('r1'), user('continue', true)];
  assert.deepEqual(uncommittedLocalTail([stamp('continue')], local), [user('continue', true)]);
});

test('no locally-composed prompt means nothing to keep', () => {
  assert.deepEqual(uncommittedLocalTail([], [user(stamp('old')), agent('x')]), []);
  assert.deepEqual(uncommittedLocalTail([], []), []);
});

const tool = (content: string): HydrationBubble => ({
  role: 'agent',
  content,
  toolCall: { name: 'search' },
});

test('every pending prompt is kept, with the tool bubbles between them', () => {
  // A reload mid-turn, then a second prompt queued behind the first one, then
  // another reload before either commits: nothing the browser showed may go.
  const local = [user('first', true), tool('tool-1'), user('second', true)];
  assert.deepEqual(uncommittedLocalTail([], local), local);
});

test('an earlier prompt the snapshot already holds is not brought back with the pending one', () => {
  const local = [user('first', true), user('second', true)];
  assert.deepEqual(uncommittedLocalTail([stamp('first')], local), [user('second', true)]);
  // Same text twice: the first occurrence is the committed one.
  const repeated = [user('continue', true), user('continue', true)];
  assert.deepEqual(uncommittedLocalTail([stamp('continue')], repeated), [user('continue', true)]);
  assert.deepEqual(uncommittedLocalTail([], repeated), repeated);
});

test('answered turns are not brought back with a pending prompt', () => {
  const local = [
    user('one', true), agent('a1'),
    user('two', true), agent('a2'),
    user('three', true), agent('a3'),
  ];
  assert.deepEqual(uncommittedLocalTail([], local), [user('three', true), agent('a3')]);
});

test('a prompt that begins with the runtime prefix is compared verbatim while it is still local', () => {
  // The user typed the prefix themselves; the gateway then put its own in front.
  const typed = '[CURRENT DATE & TIME: 2000-01-01 00:00:00 UTC] hello';
  assert.deepEqual(uncommittedLocalTail([stamp(typed)], [user(typed, true), agent('done')]), []);
  assert.deepEqual(uncommittedLocalTail([], [user(typed, true)]), [user(typed, true)]);
  // Once rebuilt from the server the row is no longer local and carries the gateway prefix.
  assert.deepEqual(
    uncommittedLocalTail([stamp(typed)], [user(stamp(typed)), agent('done'), user('next', true)]),
    [user('next', true)],
  );
});
