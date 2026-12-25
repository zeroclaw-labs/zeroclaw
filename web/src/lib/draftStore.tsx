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
  useRef,
  useState,
  type ReactNode,
} from 'react';
import { patchConfig, type PatchOp, type PatchResponse, type ValidationWarning } from './api';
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
  comments: Record<string, { text: string }>;
  tombstones: Map<string, symbol>;
};

type SaveListener = (paths: ReadonlySet<string>, submittedAt: number) => Promise<void>;
type WarningListener = (warnings: ValidationWarning[]) => void;

type ConfigDraftCtx = ConfigDraftState & {
  setDraft: (path: string, input: string, value?: unknown) => void;
  setInvalidNumberDraft: (path: string) => void;
  clearDraft: (path: string) => void;
  setComment: (path: string, comment: string) => void;
  clearComment: (path: string) => void;
  stageTombstone: (path: string) => void;
  unstageTombstone: (path: string) => void;
  /** Drop everything. */
  discardAll: () => void;
  /** Increments when the operator discards staged edits so mounted forms can
   *  refresh their saved baseline. Save paths that also clear the store do
   *  not change this value. */
  discardGeneration: number;
  /** Drop no-op value drafts proven by an applied saved list, except paths held by another save. */
  reconcileSavedInputs: (
    saved: Readonly<Record<string, string>>,
    refreshedBy?: ReadonlySet<string>,
  ) => void;
  /** Active submissions make the prior saved baseline inconclusive for edits to these paths. */
  isSavingPath: (path: string) => boolean;
  /** Refresh the saved baseline of mounted forms before acknowledging submitted drafts. */
  subscribeToSave: (listener: SaveListener) => () => void;
  /** Order save outcomes by submission, even when responses arrive out of order. */
  nextSaveSequence: () => number;
  /** Report current save warnings before refreshing mounted forms. */
  saveOps: (
    ops: PatchOp[],
    onWarnings?: WarningListener,
    submittedAt?: number,
  ) => Promise<PatchResponse>;
  /** Commit every staged edit as a single PATCH. */
  saveAll: (onWarnings?: WarningListener) => Promise<PatchResponse>;
};

const Context = createContext<ConfigDraftCtx | null>(null);

export function ConfigDraftProvider({ children }: { children: ReactNode }) {
  const [drafts, setDrafts] = useState<Record<string, DraftEntry>>({});
  const [comments, setComments] = useState<ConfigDraftState['comments']>({});
  const [tombstones, setTombstones] = useState<ConfigDraftState['tombstones']>(() => new Map());
  const [discardGeneration, setDiscardGeneration] = useState(0);
  const saveListeners = useRef(new Set<SaveListener>());
  const submitting = useRef(new Set<ReadonlySet<string>>());
  const saveSequence = useRef(0);
  const nextSaveSequence = useCallback(() => ++saveSequence.current, []);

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
    setComments((prev) => ({ ...prev, [path]: { text: comment } }));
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
      const next = new Map(prev);
      next.set(path, Symbol());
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
      const next = new Map(prev);
      next.delete(path);
      return next;
    });
  }, []);

  const discardAll = useCallback(() => {
    setDrafts({});
    setComments({});
    setTombstones(new Map());
    setDiscardGeneration((n) => n + 1);
  }, []);

  const reconcileSavedInputs = useCallback((
    saved: Readonly<Record<string, string>>,
    refreshedBy?: ReadonlySet<string>,
  ) => {
    const settled = Object.keys(saved).filter((path) =>
      ![...submitting.current].some((paths) => paths !== refreshedBy && paths.has(path)),
    );
    if (settled.length === 0) return;
    setDrafts((current) => {
      let next = current;
      for (const path of settled) {
        const draft = current[path];
        if (draft && !draft.invalidNumber && draft.input === saved[path]) {
          if (next === current) next = { ...current };
          delete next[path];
        }
      }
      return next;
    });
  }, []);

  const isSavingPath = useCallback((path: string) => {
    for (const paths of submitting.current) {
      if (paths.has(path)) return true;
    }
    return false;
  }, []);

  const subscribeToSave = useCallback((listener: SaveListener) => {
    saveListeners.current.add(listener);
    return () => { saveListeners.current.delete(listener); };
  }, []);

  const saveOps = useCallback(async (
    ops: PatchOp[],
    onWarnings?: WarningListener,
    submittedAt = nextSaveSequence(),
  ): Promise<PatchResponse> => {
    if (ops.length === 0) return { saved: true, results: [], warnings: [] };
    const paths = new Set(ops.map(({ path }) => path));
    submitting.current.add(paths);
    try {
      const response = await patchConfig(ops, { onWarnings: onWarnings ?? (() => {}) });
      if (!response.saved) return response;

      // Refresh before exposing the clean value. Reloading reads only saved
      // entries; it cannot reseed the form from this request's older drafts.
      await Promise.all([...saveListeners.current].map((listener) => listener(paths, submittedAt)));

      // The closure is the submitted snapshot. Identity (not input equality)
      // distinguishes a later edit, including a comment retyped verbatim or
      // an unset staged again after Undo. Forms separately reconcile value
      // drafts against their applied readback of the saved values.
      setDrafts((current) => {
        const next = { ...current };
        for (const { op, path } of ops) {
          if ((op === 'replace' || op === 'add' || op === 'remove') &&
              current[path] === drafts[path]) delete next[path];
        }
        return next;
      });
      setComments((current) => {
        const next = { ...current };
        for (const { op, path, comment } of ops) {
          if ((comment !== undefined || op === 'remove') &&
              current[path] === comments[path]) delete next[path];
        }
        return next;
      });
      setTombstones((current) => {
        const next = new Map(current);
        for (const { op, path } of ops) {
          if (op === 'remove' && current.get(path) === tombstones.get(path)) next.delete(path);
        }
        return next;
      });
      return response;
    } finally {
      submitting.current.delete(paths);
    }
  }, [drafts, comments, tombstones, nextSaveSequence]);

  const saveAll = useCallback(async (onWarnings?: WarningListener): Promise<PatchResponse> => {
    const ops: PatchOp[] = [];
    const draftedPaths = new Set<string>();
    for (const [path, entry] of Object.entries(drafts)) {
      if (entry.invalidNumber) throw new Error(invalidNumberDraftMessage(path));
      draftedPaths.add(path);
      const op: PatchOp = { op: 'replace', path, value: entry.value };
      const c = comments[path]?.text;
      if (c && c.length > 0) op.comment = c;
      ops.push(op);
    }
    for (const [path, { text: comment }] of Object.entries(comments)) {
      if (draftedPaths.has(path) || tombstones.has(path)) continue;
      ops.push({ op: 'comment', path, comment });
    }
    for (const path of tombstones.keys()) {
      if (draftedPaths.has(path)) continue;
      ops.push({ op: 'remove', path });
    }
    return saveOps(ops, onWarnings);
  }, [drafts, comments, tombstones, saveOps]);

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
      discardAll,
      discardGeneration,
      reconcileSavedInputs,
      isSavingPath,
      subscribeToSave,
      nextSaveSequence,
      saveOps,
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
      discardAll,
      discardGeneration,
      reconcileSavedInputs,
      isSavingPath,
      subscribeToSave,
      nextSaveSequence,
      saveOps,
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
  for (const path of tombstones.keys()) seen.add(path);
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
  for (const path of tombstones.keys()) collect(path);
  return [...seen].sort();
}
