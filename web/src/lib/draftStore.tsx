// Cross-section draft store for the config dashboard.
//
// Each field's unsaved value lives here keyed by its dotted prop path so
// drafts survive section navigation (clicking Channels then Memory and
// back doesn't lose the half-typed Channels webhook). The store also
// holds the tombstones (paths the operator clicked "unset" on but hasn't
// committed yet) and per-path comments.
//
// The top "unsaved changes" banner (rendered in Layout) subscribes to
// `useConfigDirtyCount`; FieldForm reads/writes drafts through `useConfigDraft`.

import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from 'react';
import { patchConfig, type PatchOp, type PatchResponse } from './api';
import { t } from './i18n';

type DraftEntry = {
  /** Raw input text the user has typed, as it appears in the input box. */
  input: string;
  /** Parsed JSON value to send on save. `undefined` means parse hasn't
   *  happened yet (input was just typed); FieldForm refreshes this on
   *  every keystroke so the save path can stay parse-free. */
  value?: unknown;
  invalidNumber?: never;
} | {
  /** Native number inputs do not expose malformed text to the application. */
  invalidNumber: true;
};

/** First pending native number error, optionally restricted to a form's save scope. */
export function invalidNumberDraftPath(
  drafts: Record<string, DraftEntry>,
  inScope: (path: string) => boolean = () => true,
): string | undefined {
  return Object.keys(drafts).find((path) => drafts[path]?.invalidNumber && inScope(path));
}

/** Localized save-blocking diagnostic, including the path if its row is hidden. */
export function invalidNumberDraftMessage(path: string): string {
  return `${path}: ${t('cfg.field.validation.mustBeNumber')}`;
}

type ConfigDraftState = {
  drafts: Record<string, DraftEntry>;
  comments: Record<string, string>;
  tombstones: Set<string>;
};

type DiscardOptions = { preserveInvalidNumbers?: boolean };

type ConfigDraftCtx = ConfigDraftState & {
  setDraft: (path: string, input: string, value?: unknown) => void;
  setInvalidNumberDraft: (path: string) => void;
  clearDraft: (path: string) => void;
  setComment: (path: string, comment: string) => void;
  clearComment: (path: string) => void;
  stageTombstone: (path: string) => void;
  unstageTombstone: (path: string) => void;
  /** Drop drafts / comments / tombstones for exactly these paths. */
  discardPaths: (paths: readonly string[], options?: DiscardOptions) => void;
  /** Drop every draft / comment / tombstone whose path begins with `prefix`. */
  discardSection: (prefix: string, options?: DiscardOptions) => void;
  /** Drop everything. */
  discardAll: () => void;
  /** Commit every staged draft + tombstone as a single PATCH and clear on success. */
  saveAll: () => Promise<PatchResponse>;
};

const Context = createContext<ConfigDraftCtx | null>(null);

export function ConfigDraftProvider({ children }: { children: ReactNode }) {
  const [drafts, setDrafts] = useState<Record<string, DraftEntry>>({});
  const [comments, setComments] = useState<Record<string, string>>({});
  const [tombstones, setTombstones] = useState<Set<string>>(() => new Set());

  const setDraft = useCallback((path: string, input: string, value?: unknown) => {
    setDrafts((prev) => ({ ...prev, [path]: { input, value } }));
  }, []);

  const setInvalidNumberDraft = useCallback((path: string) => {
    setDrafts((prev) =>
      prev[path]?.invalidNumber ? prev : { ...prev, [path]: { invalidNumber: true } },
    );
  }, []);

  const clearDraft = useCallback((path: string) => {
    setDrafts((prev) => {
      if (!(path in prev)) return prev;
      const next = { ...prev };
      delete next[path];
      return next;
    });
  }, []);

  const setComment = useCallback((path: string, comment: string) => {
    setComments((prev) => ({ ...prev, [path]: comment }));
  }, []);

  const clearComment = useCallback((path: string) => {
    setComments((prev) => {
      if (!(path in prev)) return prev;
      const next = { ...prev };
      delete next[path];
      return next;
    });
  }, []);

  const stageTombstone = useCallback((path: string) => {
    setTombstones((prev) => {
      if (prev.has(path)) return prev;
      const next = new Set(prev);
      next.add(path);
      return next;
    });
    // Tombstoning supersedes any draft for the same path.
    setDrafts((prev) => {
      if (!(path in prev)) return prev;
      const next = { ...prev };
      delete next[path];
      return next;
    });
  }, []);

  const unstageTombstone = useCallback((path: string) => {
    setTombstones((prev) => {
      if (!prev.has(path)) return prev;
      const next = new Set(prev);
      next.delete(path);
      return next;
    });
  }, []);

  const discardMatching = useCallback((
    matches: (path: string) => boolean,
    options?: DiscardOptions,
  ) => {
    setDrafts((prev) => {
      const next: Record<string, DraftEntry> = {};
      let changed = false;
      for (const [k, v] of Object.entries(prev)) {
        // Completion of an older save must not discard a newer invalid edit.
        if (matches(k) && !(options?.preserveInvalidNumbers && v.invalidNumber)) {
          changed = true;
        } else {
          next[k] = v;
        }
      }
      return changed ? next : prev;
    });
    setComments((prev) => {
      const next: Record<string, string> = {};
      let changed = false;
      for (const [k, v] of Object.entries(prev)) {
        if (matches(k)) {
          changed = true;
        } else {
          next[k] = v;
        }
      }
      return changed ? next : prev;
    });
    setTombstones((prev) => {
      let changed = false;
      const next = new Set<string>();
      for (const k of prev) {
        if (matches(k)) {
          changed = true;
        } else {
          next.add(k);
        }
      }
      return changed ? next : prev;
    });
  }, []);

  const discardPaths = useCallback((paths: readonly string[], options?: DiscardOptions) => {
    const discard = new Set(paths);
    if (discard.size > 0) discardMatching((path) => discard.has(path), options);
  }, [discardMatching]);

  const discardSection = useCallback((prefix: string, options?: DiscardOptions) => {
    discardMatching((path) => path === prefix || path.startsWith(`${prefix}.`), options);
  }, [discardMatching]);

  const discardAll = useCallback(() => {
    setDrafts({});
    setComments({});
    setTombstones(new Set());
  }, []);

  const saveAll = useCallback(async (): Promise<PatchResponse> => {
    const ops: PatchOp[] = [];
    const draftedPaths = new Set<string>();
    for (const [path, entry] of Object.entries(drafts)) {
      if (entry.invalidNumber) throw new Error(invalidNumberDraftMessage(path));
      draftedPaths.add(path);
      const op: PatchOp = { op: 'replace', path, value: entry.value };
      const c = comments[path];
      if (c && c.length > 0) op.comment = c;
      ops.push(op);
    }
    for (const [path, comment] of Object.entries(comments)) {
      if (draftedPaths.has(path) || tombstones.has(path)) continue;
      ops.push({ op: 'comment', path, comment });
    }
    for (const path of tombstones) {
      if (draftedPaths.has(path)) continue;
      ops.push({ op: 'remove', path });
    }
    if (ops.length === 0) {
      return { saved: true, results: [], warnings: [] };
    }
    const resp = await patchConfig(ops);
    discardMatching(() => true, { preserveInvalidNumbers: true });
    return resp;
  }, [drafts, comments, tombstones, discardMatching]);

  // The drafts outlive the config form, so the warning before leaving the
  // page lives here: a reload or a closed tab asks first while anything is
  // unsaved, whichever page is showing.
  const unsaved =
    Object.keys(drafts).length > 0 || Object.keys(comments).length > 0 || tombstones.size > 0;
  useEffect(() => {
    if (!unsaved) return;
    const warn = (e: BeforeUnloadEvent) => {
      e.preventDefault();
      e.returnValue = '';
    };
    window.addEventListener('beforeunload', warn);
    return () => window.removeEventListener('beforeunload', warn);
  }, [unsaved]);

  const value = useMemo<ConfigDraftCtx>(
    () => ({
      drafts,
      comments,
      tombstones,
      setDraft,
      setInvalidNumberDraft,
      clearDraft,
      setComment,
      clearComment,
      stageTombstone,
      unstageTombstone,
      discardPaths,
      discardSection,
      discardAll,
      saveAll,
    }),
    [
      drafts,
      comments,
      tombstones,
      setDraft,
      setInvalidNumberDraft,
      clearDraft,
      setComment,
      clearComment,
      stageTombstone,
      unstageTombstone,
      discardPaths,
      discardSection,
      discardAll,
      saveAll,
    ],
  );

  return <Context.Provider value={value}>{children}</Context.Provider>;
}

export function useConfigDraft(): ConfigDraftCtx {
  const ctx = useContext(Context);
  if (!ctx) {
    throw new Error('useConfigDraft must be used inside <ConfigDraftProvider>');
  }
  return ctx;
}

/** Count of pending changes — drafts + comments + tombstones, deduplicated by path. */
export function useConfigDirtyCount(): number {
  const { drafts, comments, tombstones } = useConfigDraft();
  const seen = new Set<string>();
  for (const path of Object.keys(drafts)) seen.add(path);
  for (const path of Object.keys(comments)) seen.add(path);
  for (const path of tombstones) seen.add(path);
  return seen.size;
}

/** Aggregate top-level section keys (`channels`, `memory`, ...) that have
 *  any pending edits. Used by the banner to show which sections to revisit. */
export function useConfigDirtySections(): string[] {
  const { drafts, comments, tombstones } = useConfigDraft();
  const seen = new Set<string>();
  const collect = (path: string) => {
    const top = path.split('.', 1)[0];
    if (top) seen.add(top);
  };
  for (const path of Object.keys(drafts)) collect(path);
  for (const path of Object.keys(comments)) collect(path);
  for (const path of tombstones) collect(path);
  return [...seen].sort();
}
