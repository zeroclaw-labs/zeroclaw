// Pure helpers for chat hydration. No imports: the logic suite runs under
// `node --experimental-strip-types --test` without the web alias config.

/** The shape of a transcript bubble that these helpers read. */
export interface HydrationBubble {
  role: 'user' | 'agent';
  content: string;
  local?: boolean;
  toolCall?: unknown;
  /** Client-only details a persisted server row may not carry. */
  thinking?: string;
  notice?: boolean;
  ephemeral?: boolean;
  markdown?: boolean;
  /** Client-only provenance of a live event with no persisted row here. */
  origin?: 'cron_result';
}

// The runtime prefixes every user turn it persists with
// `[CURRENT DATE & TIME: <date> <tz>]\n\n` (agent.rs `enrich_user_message`).
const ENRICHMENT_PREFIX_RE = /^\s*\[CURRENT DATE & TIME: [^\]]*\]\s*/;

/** A persisted user row's content with the runtime's date prefix removed. */
export function normalizeServerUserContent(content: string): string {
  return content.replace(ENRICHMENT_PREFIX_RE, '');
}

// What a user bubble says, for comparing it with the server's rows. A bubble
// the browser composed (`local: true`) is the user's verbatim input and never
// carries the gateway's prefix, so it is compared as is: stripping it would
// also strip a prefix the user typed themselves. Every other row came from the
// server and carries the gateway's prefix.
function comparableContent(bubble: HydrationBubble): string {
  return bubble.local === true ? bubble.content : normalizeServerUserContent(bubble.content);
}

// The last bubble of a finished turn: an agent reply that is not a tool call.
function isFinalAnswer(bubble: HydrationBubble): boolean {
  return bubble.role === 'agent' && !bubble.toolCall;
}

/**
 * The tail of the local transcript that a server snapshot cannot contain yet.
 *
 * The gateway commits a turn's user prompt only when the turn finishes, so a
 * snapshot fetched while a detached turn is still running predates the prompt
 * the browser already showed. The tail starts at the earliest pending prompt
 * the browser composed itself (`local: true`) and runs to the end of the local
 * transcript.
 *
 * A prompt is pending when it has more occurrences in the local transcript, up
 * to and including itself, than in the snapshot. Counting occurrences, rather
 * than testing presence, keeps a repeated prompt ("continue") from being
 * mistaken for one the snapshot already holds, and the gateway commits turns in
 * order, so the committed occurrences are always the earliest ones.
 *
 * Starting from the last local prompt, earlier pending prompts are included
 * while no finished turn lies between them: a turn that already has its final
 * answer in the local copy is not pending, and neither is any prompt the
 * snapshot holds. That keeps a second prompt, queued behind a turn that is
 * still running, from displacing the first one, without bringing back turns the
 * server has finished with.
 */
export function uncommittedLocalTail<T extends HydrationBubble>(
  snapshotUserContents: readonly string[],
  local: readonly T[],
): T[] {
  const inSnapshot = new Map<string, number>();
  for (const content of snapshotUserContents) {
    const key = normalizeServerUserContent(content);
    inSnapshot.set(key, (inSnapshot.get(key) ?? 0) + 1);
  }

  const occurrences = new Map<string, number>();
  const committed: boolean[] = new Array<boolean>(local.length).fill(false);
  local.forEach((bubble, index) => {
    if (bubble.role !== 'user') return;
    const key = comparableContent(bubble);
    const rank = (occurrences.get(key) ?? 0) + 1;
    occurrences.set(key, rank);
    committed[index] = rank <= (inSnapshot.get(key) ?? 0);
  });

  let last = -1;
  for (let i = local.length - 1; i >= 0; i -= 1) {
    if (local[i]!.role === 'user' && local[i]!.local === true) {
      last = i;
      break;
    }
  }
  if (last < 0 || committed[last]) return [];

  let start = last;
  for (let i = last - 1; i >= 0; i -= 1) {
    const bubble = local[i]!;
    if (isFinalAnswer(bubble)) break;
    if (bubble.role === 'user') {
      if (bubble.local === true && !committed[i]) start = i;
      else break;
    }
  }
  return local.slice(start);
}

/**
 * Merge messages that arrived while the server transcript was loading into
 * the fetched snapshot.
 *
 * `snapshot` is the fetched transcript, `baseline` is the pre-fetch local
 * transcript (on-screen messages plus the cached browser copy), and `late`
 * holds the messages appended during the fetch (for example an API-pushed chat
 * message or a cron result). A late bubble whose id matches a snapshot row
 * replaces that snapshot row in place. Otherwise an item in `late` is skipped
 * when the snapshot already contains an occurrence beyond what `baseline` had;
 * repeated identical messages count separately, so a server snapshot that
 * persisted the push is not duplicated while one that predates it keeps the
 * pushed bubble.
 */
export function appendLateHydrationMessages<T extends HydrationBubble>(
  snapshot: readonly T[],
  baseline: readonly T[],
  late: readonly T[],
): T[] {
  if (late.length === 0) return [...snapshot];
  const snapshotIndices = new Map<string, number[]>();
  const snapshotIndexById = new Map<string, number>();
  snapshot.forEach((bubble, index) => {
    const key = hydrationKey(bubble);
    const indices = snapshotIndices.get(key) ?? [];
    indices.push(index);
    snapshotIndices.set(key, indices);
    const id = bubbleId(bubble);
    if (id !== undefined && !snapshotIndexById.has(id)) snapshotIndexById.set(id, index);
  });
  const baselineCounts = new Map<string, number>();
  for (const bubble of baseline) {
    const key = hydrationKey(bubble);
    baselineCounts.set(key, (baselineCounts.get(key) ?? 0) + 1);
  }
  const extraIndices = new Map<string, number[]>();
  for (const [key, indices] of snapshotIndices) {
    const consumed = Math.min(baselineCounts.get(key) ?? 0, indices.length);
    const extras = indices.slice(consumed);
    if (extras.length > 0) extraIndices.set(key, extras);
  }

  const matches: Array<{ item: T; index: number | null }> = [];
  const matchedLateByIndex = new Map<number, T>();
  const sameIdMatchedIndices = new Set<number>();
  const claimedSnapshotIndices = new Set<number>();
  for (const bubble of late) {
    const id = bubbleId(bubble);
    const byId = id === undefined ? undefined : snapshotIndexById.get(id);
    if (byId !== undefined && !claimedSnapshotIndices.has(byId)) {
      claimedSnapshotIndices.add(byId);
      matchedLateByIndex.set(byId, bubble);
      sameIdMatchedIndices.add(byId);
      matches.push({ item: bubble, index: byId });
      continue;
    }
    const key = hydrationKey(bubble);
    const extras = extraIndices.get(key);
    let matched: number | undefined;
    while (extras && extras.length > 0) {
      const candidate = extras.shift()!;
      if (!claimedSnapshotIndices.has(candidate)) {
        matched = candidate;
        break;
      }
    }
    if (matched !== undefined) {
      claimedSnapshotIndices.add(matched);
      matchedLateByIndex.set(matched, bubble);
    }
    matches.push({ item: bubble, index: matched ?? null });
  }

  // Place unmatched pending items immediately before the next pending item the
  // snapshot already represents, preserving their prior relative order; items
  // after the last represented one are appended at the end.
  const nextAnchor: Array<number | null> = new Array(matches.length).fill(null);
  let next: number | null = null;
  for (let i = matches.length - 1; i >= 0; i -= 1) {
    const match = matches[i]!;
    if (match.index !== null) next = match.index;
    else nextAnchor[i] = next;
  }
  const beforeAnchor = new Map<number, T[]>();
  const trailing: T[] = [];
  for (let i = 0; i < matches.length; i += 1) {
    const match = matches[i]!;
    if (match.index !== null) continue;
    const anchor = nextAnchor[i]!;
    if (anchor === null) {
      trailing.push(match.item);
    } else {
      const before = beforeAnchor.get(anchor) ?? [];
      before.push(match.item);
      beforeAnchor.set(anchor, before);
    }
  }

  const merged: T[] = [];
  snapshot.forEach((bubble, index) => {
    const before = beforeAnchor.get(index);
    if (before) merged.push(...before);
    const matchedLate = matchedLateByIndex.get(index);
    merged.push(
      matchedLate
        ? sameIdMatchedIndices.has(index)
          ? mergeSameIdBubble(bubble, matchedLate)
          : mergeMatchedLateBubble(bubble, matchedLate)
        : bubble,
    );
  });
  merged.push(...trailing);
  return merged;
}

/**
 * Apply in-place updates to baseline bubbles (for example a tool_result
 * filling in a tool card) to the hydrated transcript. A matching id keeps its
 * position in `base`; a client-only baseline bubble absent from the server
 * snapshot is inserted before the next baseline bubble that appears in `base`,
 * or after the previous matching baseline bubble (or at the start) when no
 * later one does. Key-based anchors only consider bubbles whose ids appear in
 * `anchorBase`; callers pass the pre-late base plus any cached baseline rows
 * still pending, so a late push cannot stand in for a missing baseline row.
 */
export function mergeHydrationBaselineUpdates<T extends HydrationBubble & { id: string }>(
  base: readonly T[],
  baseline: readonly T[],
  updated: readonly T[],
  anchorBase: readonly T[] = base,
): T[] {
  if (updated.length === 0) return [...base];
  const merged = [...base];
  const baseIndexById = new Map<string, number>();
  merged.forEach((bubble, index) => baseIndexById.set(bubble.id, index));
  const anchorIds = new Set<string>();
  anchorBase.forEach((bubble) => anchorIds.add(bubble.id));
  const baseIndicesByKey = new Map<string, number[]>();
  merged.forEach((bubble, index) => {
    if (!anchorIds.has(bubble.id)) return;
    const key = hydrationKey(bubble);
    const indices = baseIndicesByKey.get(key) ?? [];
    indices.push(index);
    baseIndicesByKey.set(key, indices);
  });
  const baselineIndexById = new Map<string, number>();
  const baselineRanks: number[] = [];
  const baselineCounts = new Map<string, number>();
  baseline.forEach((bubble, index) => {
    baselineIndexById.set(bubble.id, index);
    const key = hydrationKey(bubble);
    const rank = (baselineCounts.get(key) ?? 0) + 1;
    baselineCounts.set(key, rank);
    baselineRanks.push(rank);
  });

  const baseIndexForBaselineRow = (index: number): number | undefined => {
    const bubble = baseline[index]!;
    const byId = baseIndexById.get(bubble.id);
    if (byId !== undefined) return byId;
    const candidates = baseIndicesByKey.get(hydrationKey(bubble));
    const rank = baselineRanks[index]!;
    return candidates && candidates.length >= rank ? candidates[rank - 1] : undefined;
  };

  const inserts: Array<{ bubble: T; baselineIndex: number; targetIndex: number }> = [];
  for (const bubble of updated) {
    const baseIndex = baseIndexById.get(bubble.id);
    if (baseIndex !== undefined) {
      merged[baseIndex] = bubble;
      continue;
    }
    const baselineIndex = baselineIndexById.get(bubble.id);
    let targetIndex: number | undefined;
    if (baselineIndex !== undefined) {
      for (let i = baselineIndex + 1; i < baseline.length; i += 1) {
        targetIndex = baseIndexForBaselineRow(i);
        if (targetIndex !== undefined) break;
      }
      if (targetIndex === undefined) {
        for (let i = baselineIndex - 1; i >= 0; i -= 1) {
          const previousIndex = baseIndexForBaselineRow(i);
          if (previousIndex !== undefined) {
            targetIndex = previousIndex + 1;
            break;
          }
        }
      }
      if (targetIndex === undefined) targetIndex = 0;
    } else {
      targetIndex = merged.length;
    }
    inserts.push({
      bubble,
      baselineIndex: baselineIndex ?? Number.MAX_SAFE_INTEGER,
      targetIndex,
    });
  }
  inserts.sort((a, b) => b.targetIndex - a.targetIndex || b.baselineIndex - a.baselineIndex);
  for (const insert of inserts) merged.splice(insert.targetIndex, 0, insert.bubble);
  return merged;
}

function mergeMatchedLateBubble<T extends HydrationBubble>(snapshot: T, late: T): T {
  const merged = { ...snapshot };
  if (late.thinking !== undefined && merged.thinking === undefined) merged.thinking = late.thinking;
  if (late.notice !== undefined && merged.notice === undefined) merged.notice = late.notice;
  if (late.ephemeral !== undefined && merged.ephemeral === undefined) merged.ephemeral = late.ephemeral;
  if (late.markdown !== undefined && merged.markdown === undefined) merged.markdown = late.markdown;
  if (late.local === true) {
    merged.local = true;
    merged.content = late.content;
  }
  return merged;
}

function mergeSameIdBubble<T extends HydrationBubble>(snapshot: T, late: T): T {
  return { ...snapshot, ...late };
}

function bubbleId(bubble: HydrationBubble): string | undefined {
  const id = (bubble as { id?: unknown }).id;
  return typeof id === 'string' && id.length > 0 ? id : undefined;
}

function hydrationKey(bubble: HydrationBubble): string {
  // The runtime only prefixes persisted user rows; an agent reply that starts
  // with the same bracket text is genuine content and must compare verbatim.
  const content = bubble.role === 'user' ? comparableContent(bubble) : bubble.content;
  const origin = bubble.origin ?? '';
  return `${bubble.role}\u0000${content}\u0000${JSON.stringify(bubble.toolCall ?? null)}\u0000${origin}`;
}
