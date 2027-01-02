import assert from 'node:assert/strict';
import test from 'node:test';
import {
  appendLateHydrationMessages,
  mergeHydrationBaselineUpdates,
  normalizeServerUserContent,
  uncommittedLocalTail,
  type HydrationBubble,
} from './chatHydration.logic.ts';

const stamp = (prompt: string) => `[CURRENT DATE & TIME: 2026-10-01 10:00:00 UTC]\n\n${prompt}`;
const user = (content: string, local = false): HydrationBubble => ({ role: 'user', content, local });
const agent = (content: string): HydrationBubble => ({ role: 'agent', content });
const cloneBubbles = <T extends HydrationBubble>(bubbles: readonly T[]): T[] =>
  bubbles.map((bubble) => ({ ...bubble }));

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
  const local = [user('continue', true), agent('r1'), user('continue', true)];
  assert.deepEqual(uncommittedLocalTail([stamp('continue')], local), [user('continue', true)]);
  assert.deepEqual(
    uncommittedLocalTail([stamp('continue'), stamp('continue')], local),
    [],
  );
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

test('known limit: a prompt another client already committed hides the same prompt in flight here', () => {
  // Another browser, device or API caller committed "continue" to this
  // conversation; this browser then sent its own "continue" and reloaded while
  // that turn is still running. The snapshot holds one occurrence and so does
  // the local copy, so the counting rule sees nothing uncommitted and the
  // in-flight prompt is dropped. The client cannot tell who committed a row;
  // only a turn id from the server can. Pinned so it is not changed by accident.
  const local = [user('continue', true)];
  assert.deepEqual(uncommittedLocalTail([stamp('continue')], local), []);
});

test('known limit: a repeated prompt is lost when the local copy was truncated below the server count', () => {
  // The server holds 4 committed "continue" rows, but localStorage keeps only
  // the newest 100 bubbles, so the browser holds 3 committed ones plus the
  // in-flight one (4 occurrences, as many as the snapshot). Without a turn id or a reliable created_at the client
  // cannot tell "repeated and committed" from "repeated and in flight", so the
  // tail is empty and the prompt is dropped. This pins the limit so it is not
  // changed by accident; only a server-side commit of the prompt on accept
  // removes it.
  const committed = [stamp('continue'), stamp('continue'), stamp('continue'), stamp('continue')];
  const local = [
    user('continue', true),
    agent('r1'),
    user('continue', true),
    agent('r2'),
    user('continue', true),
    agent('r3'),
    user('continue', true),
  ];
  assert.deepEqual(uncommittedLocalTail(committed, local), []);
});

const tool = (
  content: string,
  name = 'search',
  details: { args?: unknown; output?: string } = {},
): HydrationBubble => ({
  role: 'agent',
  content,
  toolCall: { name, ...details },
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

test('late hydration messages are appended when the snapshot predates them', () => {
  const snapshot = [agent('from B')];
  const late = [agent('pushed while loading')];
  assert.deepEqual(appendLateHydrationMessages(snapshot, [], late), [
    ...snapshot,
    ...late,
  ]);
});

test('a late hydration message already present in the snapshot is not duplicated', () => {
  const snapshot = [agent('from B'), agent('pushed while loading')];
  const expected = cloneBubbles(snapshot);
  assert.deepEqual(
    appendLateHydrationMessages(snapshot, [agent('from B')], [agent('pushed while loading')]),
    expected,
  );
});

test('identical late messages count against extra snapshot occurrences', () => {
  const snapshot = [agent('from B'), agent('repeat'), agent('repeat')];
  const baseline = [agent('from B'), agent('repeat')];
  assert.deepEqual(
    appendLateHydrationMessages(snapshot, baseline, [agent('repeat'), agent('repeat')]),
    [...snapshot, agent('repeat')],
  );
});

test('unmatched late messages keep their order before an anchor and at the end', () => {
  const snapshot = [agent('from B'), agent('anchor')];
  const baseline = [agent('from B')];
  const pending = [
    user('first', true),
    agent('middle'),
    agent('anchor'),
    user('tail 1', true),
    agent('tail 2'),
  ];
  assert.deepEqual(
    appendLateHydrationMessages(snapshot, baseline, pending),
    [
      agent('from B'),
      user('first', true),
      agent('middle'),
      agent('anchor'),
      user('tail 1', true),
      agent('tail 2'),
    ],
  );
});

test('known limit: an identical push with no baseline occurrence matches existing server history', () => {
  const snapshot = [agent('repeat')];
  const expected = cloneBubbles(snapshot);
  assert.deepEqual(
    appendLateHydrationMessages(snapshot, [], [agent('repeat')]),
    expected,
  );
});

test('a late bubble with a distinct origin stays beside identical server history', () => {
  const snapshot = [agent('Backup complete')];
  const cron: HydrationBubble = { ...agent('Backup complete'), origin: 'cron_result' };
  assert.deepEqual(
    appendLateHydrationMessages(snapshot, [], [cron]),
    [...snapshot, cron],
  );
});

test('a persisted late API push still deduplicates against identical earlier history', () => {
  const snapshot = [agent('Backup complete'), agent('Backup complete')];
  const expected = cloneBubbles(snapshot);
  assert.deepEqual(
    appendLateHydrationMessages(snapshot, [agent('Backup complete')], [agent('Backup complete')]),
    expected,
  );
});

test('late notices survive hydration with their extra fields', () => {
  const notice: HydrationBubble & { notice: true; ephemeral: true } = {
    role: 'agent',
    content: 'history trimmed',
    notice: true,
    ephemeral: true,
  };
  assert.deepEqual(
    appendLateHydrationMessages([agent('from B')], [], [notice]),
    [agent('from B'), notice],
  );
  assert.deepEqual(
    appendLateHydrationMessages([agent('from B'), notice], [], [notice]),
    [agent('from B'), notice],
  );
});

test('a matched late message adds client-only fields the snapshot row lacks', () => {
  const late: HydrationBubble = {
    role: 'agent',
    content: 'same',
    thinking: 'reasoning',
    notice: true,
    ephemeral: true,
    markdown: true,
  };
  assert.deepEqual(
    appendLateHydrationMessages([agent('same')], [], [late]),
    [{
      role: 'agent',
      content: 'same',
      thinking: 'reasoning',
      notice: true,
      ephemeral: true,
      markdown: true,
    }],
  );
});

test('a matched late message keeps client-only fields already on the snapshot row', () => {
  const snapshot: HydrationBubble[] = [{
    role: 'agent',
    content: 'same',
    thinking: 'snapshot reasoning',
    notice: false,
    ephemeral: false,
    markdown: false,
  }];
  const expected = cloneBubbles(snapshot);
  const late: HydrationBubble = {
    role: 'agent',
    content: 'same',
    thinking: 'late reasoning',
    notice: true,
    ephemeral: true,
    markdown: true,
  };
  assert.deepEqual(appendLateHydrationMessages(snapshot, [], [late]), expected);
});

test('late messages are matched by role as well as content', () => {
  const local = user('same');
  const server = agent('same');
  assert.deepEqual(appendLateHydrationMessages([server], [], [local]), [server, local]);
  assert.deepEqual(
    appendLateHydrationMessages([user('same')], [], [agent('same')]),
    [user('same'), agent('same')],
  );
});

test('late messages with different tool calls are not treated as duplicates', () => {
  const snapshot = [tool('same')];
  const late = [tool('same', 'fetch'), agent('same')];
  assert.deepEqual(appendLateHydrationMessages(snapshot, [], late), [...snapshot, ...late]);
});

test('same-name tool calls with different arguments or output are distinct', () => {
  const snapshot = [tool('same', 'search', { args: { q: 'a' } })];
  const late = [
    tool('same', 'search', { args: { q: 'b' } }),
    tool('same', 'search', { args: { q: 'a' }, output: 'done' }),
  ];
  assert.deepEqual(appendLateHydrationMessages(snapshot, [], late), [...snapshot, ...late]);
});

test('a late local prompt matches a date-prefixed server row', () => {
  const snapshot = [user(stamp('long task'))];
  assert.deepEqual(
    appendLateHydrationMessages(snapshot, [], [user('long task', true)]),
    [{ ...snapshot[0]!, content: 'long task', local: true }],
  );
});

test('a late message with the same id replaces the matching snapshot row in place', () => {
  const oldCard = {
    id: 'card',
    role: 'agent' as const,
    content: 'Ran shell',
    toolCall: { id: 'call-1', name: 'shell' },
  };
  const snapshot = [
    oldCard,
    { id: 'answer', role: 'agent' as const, content: 'answer' },
  ];
  const updatedCard = {
    ...oldCard,
    toolCall: { id: 'call-1', name: 'shell', output: '/workspace' },
  };
  assert.deepEqual(
    appendLateHydrationMessages(snapshot, [oldCard], [updatedCard]),
    [updatedCard, snapshot[1]],
  );
});

test('agent content starting with the runtime prefix compares verbatim', () => {
  const literal = agent(stamp('agent reply'));
  const stripped = agent('agent reply');
  assert.deepEqual(appendLateHydrationMessages([literal], [], [stripped]), [literal, stripped]);
  assert.deepEqual(appendLateHydrationMessages([literal], [], [literal]), [literal]);
});

test('a baseline update with a matching base id replaces that row in place', () => {
  const base = [
    { id: 'card', role: 'agent' as const, content: 'Ran shell', toolCall: { id: 'call-1' } },
    { id: 'answer', role: 'agent' as const, content: 'answer' },
  ];
  const baseline = [base[0]!];
  const updated = [
    { ...base[0]!, toolCall: { id: 'call-1', output: '/workspace' } },
  ];
  assert.deepEqual(mergeHydrationBaselineUpdates(base, baseline, updated), [
    updated[0],
    base[1],
  ]);
});

test('a baseline update missing from base is inserted before the next matching baseline row', () => {
  const base = [
    { id: 'server-u1', role: 'user' as const, content: 'earlier' },
    { id: 'server-a1', role: 'agent' as const, content: 'answer' },
  ];
  const baseline = [
    { id: 'client-u1', role: 'user' as const, content: 'earlier' },
    {
      id: 'card',
      role: 'agent' as const,
      content: 'Ran shell',
      toolCall: { id: 'call-1' },
    },
    { id: 'client-a1', role: 'agent' as const, content: 'answer' },
  ];
  const updated = [
    { ...baseline[1]!, toolCall: { id: 'call-1', output: '/workspace' } },
  ];
  assert.deepEqual(mergeHydrationBaselineUpdates(base, baseline, updated), [
    base[0],
    updated[0],
    base[1],
  ]);
});

test('a missing baseline update targets the matching occurrence of a repeated anchor', () => {
  const base = [
    { id: 's1', role: 'agent' as const, content: 'same' },
    { id: 's2', role: 'agent' as const, content: 'same' },
  ];
  const baseline = [
    { id: 'b1', role: 'agent' as const, content: 'same' },
    {
      id: 'card',
      role: 'agent' as const,
      content: 'Ran shell',
      toolCall: { id: 'call-1' },
    },
    { id: 'b2', role: 'agent' as const, content: 'same' },
  ];
  const updated = [
    { ...baseline[1]!, toolCall: { id: 'call-1', output: '/workspace' } },
  ];
  assert.deepEqual(mergeHydrationBaselineUpdates(base, baseline, updated), [
    base[0],
    updated[0],
    base[1],
  ]);
});

test('a missing anchor occurrence falls through to the next matching baseline row', () => {
  const base = [
    { id: 's1', role: 'agent' as const, content: 'same' },
    { id: 's2', role: 'agent' as const, content: 'end' },
  ];
  const baseline = [
    { id: 'b1', role: 'agent' as const, content: 'same' },
    {
      id: 'card',
      role: 'agent' as const,
      content: 'Ran shell',
      toolCall: { id: 'call-1' },
    },
    { id: 'b2', role: 'agent' as const, content: 'same' },
    { id: 'b3', role: 'agent' as const, content: 'end' },
  ];
  const updated = [
    { ...baseline[1]!, toolCall: { id: 'call-1', output: '/workspace' } },
  ];
  assert.deepEqual(mergeHydrationBaselineUpdates(base, baseline, updated), [
    base[0],
    updated[0],
    base[1],
  ]);
});

test('a late push does not satisfy a missing baseline anchor', () => {
  const hydrated = [
    { id: 's1', role: 'agent' as const, content: 'same' },
    { id: 's2', role: 'agent' as const, content: 'end' },
  ];
  const push = { id: 'push', role: 'agent' as const, content: 'same' };
  const baseline = [
    { id: 'b1', role: 'agent' as const, content: 'same' },
    {
      id: 'card',
      role: 'agent' as const,
      content: 'Ran shell',
      toolCall: { id: 'call-1' },
    },
    { id: 'b2', role: 'agent' as const, content: 'same' },
    { id: 'b3', role: 'agent' as const, content: 'end' },
  ];
  const updated = [
    { ...baseline[1]!, toolCall: { id: 'call-1', output: '/workspace' } },
  ];
  assert.deepEqual(
    mergeHydrationBaselineUpdates([...hydrated, push], baseline, updated, hydrated),
    [hydrated[0], updated[0], hydrated[1], push],
  );
});

test('a trailing baseline update stays before a later appended message', () => {
  const base = [
    { id: 'prompt', role: 'user' as const, content: 'pending prompt' },
    { id: 'push', role: 'agent' as const, content: 'pushed' },
  ];
  const baseline = [
    { id: 'prompt', role: 'user' as const, content: 'pending prompt' },
    {
      id: 'card',
      role: 'agent' as const,
      content: 'Ran shell',
      toolCall: { id: 'call-1' },
    },
  ];
  const updated = [
    { ...baseline[1]!, toolCall: { id: 'call-1', output: '/workspace' } },
  ];
  assert.deepEqual(mergeHydrationBaselineUpdates(base, baseline, updated), [
    base[0],
    updated[0],
    base[1],
  ]);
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
