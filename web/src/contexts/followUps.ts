import { isSlashCommand } from '../lib/slashCommands';

export const QUEUE_LIMIT = 32;
export interface FollowUp { readonly id: number; readonly text: string }
export type QueueChange =
  | { type: 'add'; text: string }
  | { type: 'edit'; id: number; text: string }
  | { type: 'remove' | 'up' | 'down'; id: number }
  | { type: 'pause' | 'resume' };

/** First pass: explicit plain text only. Never run composer commands from a queue. */
export function plainFollowUp(input: string): boolean {
  const text = input.trim();
  return !!text && text.length <= 16_384 && !isSlashCommand(text) && !/\[(?:image|document|audio|video|file|voice):/i.test(text);
}

export interface QueueView {
  readonly items: readonly FollowUp[];
  readonly paused: boolean;
  readonly ready: boolean;
  readonly owned: boolean;
  readonly parkedFull?: boolean;
}
const empty: QueueView = { items: [], paused: false, ready: false, owned: false };

/** One instance per agent pane. No browser storage. A conversation selected
 * again in this pane gets its pending text back, but never a send permit. */
export function followUps(initial: string) {
  let session = initial;
  let nextId = 0;
  let view = empty;
  const parked = new Map<string, readonly FollowUp[]>();
  const listeners = new Set<() => void>();
  const update = (next: QueueView) => {
    view = parked.size >= QUEUE_LIMIT && !next.items.length ? { ...next, parkedFull: true } : next;
    for (const notify of listeners) notify();
  };
  const interrupt = () => update(view.items.length ? { ...empty, items: view.items, paused: true } : empty);
  const change = (sid: string, action: QueueChange) => {
    if (session !== sid) return false;
    const items = [...view.items];
    switch (action.type) {
      case 'add':
        if (!view.owned || items.length >= QUEUE_LIMIT || !plainFollowUp(action.text)) return false;
        // Also bound memory used by parked conversations in this pane.
        if (parked.size >= QUEUE_LIMIT && !items.length) return false;
        items.push({ id: ++nextId, text: action.text.trim() });
        break;
      case 'pause':
        if (!items.length && !view.owned) return false;
        update({ ...view, paused: true, ready: false });
        return true;
      case 'resume':
        if (!items.length || !view.paused) return false;
        update({ ...view, paused: false, ready: !view.owned });
        return true;
      default: {
        const at = items.findIndex(item => item.id === action.id);
        if (at < 0) return false;
        if (action.type === 'remove') items.splice(at, 1);
        else if (action.type === 'edit') {
          if (!plainFollowUp(action.text)) return false;
          items[at] = { id: action.id, text: action.text.trim() };
        } else {
          const to = at + (action.type === 'up' ? -1 : 1);
          if (!items[to]) return false;
          [items[at], items[to]] = [items[to]!, items[at]!];
        }
      }
    }
    update(items.length ? { ...view, items } : { ...empty, owned: view.owned, paused: view.owned && view.paused });
    return true;
  };
  return {
    subscribe: (listener: () => void) => { listeners.add(listener); return () => { listeners.delete(listener); }; },
    snapshot: () => view,
    change,
    interrupt,
    clear() { update(empty); },
    reset() { parked.clear(); update(empty); },
    forget(sid: string) {
      if (sid === session) update(empty);
      else if (parked.delete(sid) && view.parkedFull) update({ ...view, parkedFull: false });
    },
    select(sid: string) {
      if (view.items.length) parked.set(session, view.items);
      session = sid;
      const items = parked.get(sid);
      parked.delete(sid);
      update(items ? { ...empty, items, paused: true } : empty);
    },
    started() { update({ ...view, owned: true, ready: false }); },
    done() {
      if (!view.owned) {
        // A second terminal before dispatch invalidates the previous permit.
        if (view.ready) interrupt();
        return;
      }
      update(view.items.length ? { ...view, owned: false, ready: !view.paused } : empty);
    },
    /** Consume the permit synchronously, before invoking any transport code.
     * A successfully submitted item is never sent again, even on a lost reply. */
    dispatch(sid: string, send: (text: string) => boolean) {
      if (sid !== session || !view.ready || view.paused || view.owned) return;
      const first = view.items[0];
      if (!first) return;
      update({ ...view, ready: false });
      if (!send(first.text.startsWith('//') ? first.text.slice(1) : first.text)) {
        interrupt();
        return;
      }
      change(sid, { type: 'remove', id: first.id });
    },
  };
}
