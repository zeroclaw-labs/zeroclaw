import { useWorkspaceItems } from '@/components/layout/WorkspaceKeyboard';
import { useLayoutPreference } from '@/contexts/LayoutPreference';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useLocation, useNavigate } from 'react-router-dom';
import { AgentProvider } from '@/contexts/AgentContext';
import { AgentChatInner, type AgentChatStatus } from '@/pages/AgentChat';
import { ChatTabBar, type TabIndicator, type WorkspaceLayout } from '@/components/ChatTabBar';
import { useWorkspaceVisible } from '@/components/layout/WorkspaceOutlet';
import AgentSidebar from '@/components/AgentSidebar';
import {
  applySessionChange,
  loadPersisted,
  makeTab,
  matchesChatRequest,
  reservationsByKey,
  STORAGE_KEY,
  tabForOpenRequest,
  type ChatTab,
  type PersistedState,
} from '@/pages/chatWorkspace.state';
import { readChatUrl } from '@/pages/chatUrlPrompt.logic';

interface PaneStatus {
  /** Last message count the workspace has "seen" while this alias was visible. */
  lastSeenCount: number;
  /** Most recent message count the pane reported (visible or not). */
  liveCount: number;
  /** Agent is currently mid-turn. */
  streaming: boolean;
  /** New messages arrived while this alias was hidden. */
  unread: boolean;
}

type SplitKeys = PersistedState['splitKeys'];
type SplitSlot = 0 | 1;

type WorkspaceState = Omit<PersistedState, 'version'> & {
  /** The focused split slot when we left Split, while Tabs can select any chat. */
  lastSplitSlot: SplitSlot;
  /** The pane assigned to the current router navigation. */
  routePane: { locationKey: string; paneKey: string };
};

/** Fill missing slots without moving a surviving companion. */
function restoreSplitKeys(
  tabs: ChatTab[],
  saved: SplitKeys,
  activeKey: string,
  layout: WorkspaceLayout,
): SplitKeys {
  if (!saved[1]) {
    // With no saved pair, start the first split with the active chat.
    const companion = layout === 'split' ? tabs.find((tab) => tab.key !== activeKey)?.key : undefined;
    return [activeKey, companion ?? null];
  }
  const left = tabs.find((tab) => tab.key === saved[0])?.key;
  const right = tabs.find((tab) => tab.key === saved[1] && tab.key !== left)?.key;
  const pick = (other: string | undefined) =>
    tabs.find((tab) => tab.key === activeKey && tab.key !== other)?.key ??
    tabs.find((tab) => tab.key !== other)?.key;
  const first = left ?? pick(right) ?? right ?? '';
  const second = right && right !== first ? right : pick(first) ?? null;
  return first === saved[0] && second === saved[1] ? saved : [first, second];
}

function showInSplit(pair: SplitKeys, key: string, slot: SplitSlot): SplitKeys {
  if (pair.includes(key)) return pair;
  if (pair[1] === null || slot === 1) return [pair[0], key];
  return [key, pair[1]];
}

function activateChat(state: WorkspaceState, key: string): WorkspaceState {
  if (key === state.activeKey || !state.tabs.some((tab) => tab.key === key)) return state;
  const splitKeys = state.layout === 'split'
    ? showInSplit(state.splitKeys, key, state.activeKey === state.splitKeys[1] ? 1 : 0)
    : state.splitKeys;
  return { ...state, activeKey: key, splitKeys };
}

function restoreWorkspace(
  initialAlias: string,
  locationKey: string,
  allowedAliases?: ReadonlySet<string>,
  initialSessionId?: string,
): WorkspaceState {
  const persisted = loadPersisted();
  const restored = (persisted.tabs ?? []).filter((tab) => !allowedAliases || allowedAliases.has(tab.alias));
  // A deep link opens the existing pane for its alias/session, or adds one if needed.
  const tabs = restored.some((tab) => matchesChatRequest(tab, initialAlias, initialSessionId))
    ? restored
    : [...restored, makeTab(initialAlias, initialSessionId)];
  // Choose the route's tab before the first render. Prefer the saved pane on
  // reload so two tabs for the same alias resume the right conversation.
  const activeTab = tabs.find((tab) => tab.key === persisted.activeKey && matchesChatRequest(tab, initialAlias, initialSessionId)) ??
    tabs.find((tab) => matchesChatRequest(tab, initialAlias, initialSessionId));
  const activeKey = activeTab?.key ?? '';
  const layout = persisted.layout ?? 'tabs';
  const pair = restoreSplitKeys(tabs, persisted.splitKeys ?? ['', null], activeKey, layout);
  const lastSplitSlot = pair[1] === persisted.activeKey ? 1 : 0;
  const splitKeys = layout === 'split' ? showInSplit(pair, activeKey, lastSplitSlot) : pair;
  return { tabs, activeKey, layout, splitKeys, lastSplitSlot, routePane: { locationKey, paneKey: activeKey } };
}

export interface ChatWorkspaceProps {
  /** Alias from the `/agent/:alias` route — opened + activated on mount and
   * whenever it changes (deep links / "Open chat"), without remounting the
   * workspace. */
  initialAlias: string;
  initialSessionId?: string;
  /** When set, only these agents may be open: tabs restored from storage for
   * any other agent are dropped (an account limited to some agents). */
  allowedAliases?: ReadonlySet<string>;
}

/**
 * Multi-agent chat workspace.
 *
 * Renders several agent chats as tabs. EVERY open chat is mounted at all times
 * inside its own `<AgentProvider>` (one provider = one live WebSocket). Tab and
 * layout switches change only CSS visibility (`hidden`), never the mounted set,
 * so background chats stay connected and keep streaming. A pane only unmounts —
 * and its socket only closes — when its tab is explicitly closed.
 */
export default function ChatWorkspace({ initialAlias, initialSessionId, allowedAliases }: ChatWorkspaceProps) {
  const { layout: presentation } = useLayoutPreference();
  const visible = useWorkspaceVisible();
  const location = useLocation();
  const navigate = useNavigate();
  const [workspace, setWorkspace] = useState(() => restoreWorkspace(initialAlias, location.key, allowedAliases, initialSessionId));
  const { tabs, activeKey, layout, splitKeys, routePane } = workspace;
  const routePaneIsCurrent = routePane.locationKey === location.key;
  const workspaceRef = useRef(workspace);
  useEffect(() => { workspaceRef.current = workspace; }, [workspace]);

  const urlRequest = useMemo(() => {
    const link = readChatUrl(location.pathname, location.search);
    if (!link) return undefined;
    return {
      fresh: link.fresh,
      prompt: link.prompt,
      finish: () => navigate({ pathname: link.pathname, search: link.search, hash: location.hash }, {
        replace: true, state: location.state,
      }),
    };
  }, [location, navigate]);

  // Resolve the active tab, tolerating a stored key that no longer exists.
  const activeTab = useMemo(
    () => tabs.find((tb) => tb.key === activeKey) ?? tabs[0],
    [tabs, activeKey],
  );
  const promptPaneKey = routePaneIsCurrent && activeTab?.alias === initialAlias ? routePane.paneKey : undefined;

  // Per-alias streaming / unread bookkeeping. Kept in a ref (source of truth,
  // mutated synchronously from onStatus) plus mirrored to state for rendering.
  const statusRef = useRef<Record<string, PaneStatus>>({});
  const [indicators, setIndicators] = useState<Record<string, TabIndicator>>({});

  // Effective layout. Split works on mobile too — the panes stack vertically
  // there (top/bottom) instead of side-by-side; see the split container below.
  const effectiveLayout: WorkspaceLayout = layout;

  // Keys of the panes currently visible (so background panes can be `hidden`).
  const visibleKeys = useMemo<Set<string>>(() => {
    if (!visible) return new Set();
    if (effectiveLayout === 'split') {
      return new Set(splitKeys.filter((key): key is string => !!key));
    }
    return new Set(activeTab ? [activeTab.key] : []);
  }, [effectiveLayout, splitKeys, activeTab, visible]);

  // Tab bar order is independent of split slots. Keep the visible panes in
  // their on-screen and keyboard order, with stable keys for every provider.
  const paneTabs = useMemo(() => {
    if (effectiveLayout !== 'split') return tabs;
    const pair = splitKeys
      .map((key) => tabs.find((tab) => tab.key === key))
      .filter((tab) => tab !== undefined);
    return [...pair, ...tabs.filter((tab) => !visibleKeys.has(tab.key))];
  }, [effectiveLayout, splitKeys, tabs, visibleKeys]);

  // Recompute the rendered indicator map from the status ref. An alias that is
  // currently visible is never shown as unread.
  const syncIndicators = useCallback(() => {
    const next: Record<string, TabIndicator> = {};
    for (const [key, s] of Object.entries(statusRef.current)) {
      next[key] = {
        streaming: s.streaming,
        unread: s.unread && !visibleKeys.has(key),
      };
    }
    setIndicators(next);
  }, [visibleKeys]);

  // Stable ref to the latest syncIndicators so the per-alias onStatus closures
  // (cached for identity stability) always run against current visibility.
  const syncIndicatorsRef = useRef(syncIndicators);
  useEffect(() => { syncIndicatorsRef.current = syncIndicators; }, [syncIndicators]);

  // Status callback handed to each pane. Marks a hidden tab unread when its
  // message count grows; tracks streaming from `typing`. Cached per alias so
  // each pane receives a STABLE function identity — otherwise AgentChatInner's
  // onStatus effect would re-run on every workspace render.
  const onStatusCacheRef = useRef<Record<string, (s: AgentChatStatus) => void>>({});
  const onStatusFor = useCallback((key: string) => {
    const cached = onStatusCacheRef.current[key];
    if (cached) return cached;
    const fn = (s: AgentChatStatus) => {
      const prev = statusRef.current[key] ?? {
        lastSeenCount: s.messageCount, liveCount: s.messageCount, streaming: false, unread: false,
      };
      const visible = visibleKeysRef.current.has(key);
      const grew = s.messageCount > prev.lastSeenCount;
      statusRef.current[key] = {
        lastSeenCount: visible ? s.messageCount : prev.lastSeenCount,
        liveCount: s.messageCount,
        streaming: s.typing,
        unread: visible ? false : prev.unread || grew,
      };
      syncIndicatorsRef.current();
    };
    onStatusCacheRef.current[key] = fn;
    return fn;
  }, []);

  // Keep a ref mirror of visibleKeys so the stable onStatus closure reads
  // the latest visibility without being re-created on every visibility change.
  const visibleKeysRef = useRef(visibleKeys);
  useEffect(() => {
    visibleKeysRef.current = visibleKeys;
    // When visibility changes, clear unread for newly-visible panes and
    // snapshot their seen-count to the latest reported live count.
    for (const key of visibleKeys) {
      const s = statusRef.current[key];
      if (s) { s.unread = false; s.lastSeenCount = s.liveCount; }
    }
    syncIndicators();
  }, [visibleKeys, syncIndicators]);

  // A link stays with the pane chosen when the location changed, even if
  // focus moves to another pane of the same agent while hydration is pending.
  useEffect(() => {
    if (!visible) return;
    if (routePaneIsCurrent) {
      if (activeTab && activeTab.alias !== initialAlias) {
        navigate(`/agent/${encodeURIComponent(activeTab.alias)}`, { replace: true });
      } else if (urlRequest && !tabs.some((tab) => tab.key === routePane.paneKey)) {
        // The operator closed the target pane while its link was pending.
        urlRequest.finish();
      }
      return;
    }

    const tab = tabs.find((tb) => tb.key === activeKey && matchesChatRequest(tb, initialAlias, initialSessionId))
      ?? tabs.find((tb) => matchesChatRequest(tb, initialAlias, initialSessionId))
      ?? makeTab(initialAlias, initialSessionId);
    setWorkspace((prev) => {
      if (prev.routePane.locationKey === location.key) return prev;
      const next = prev.tabs.some((tb) => tb.key === tab.key) ? prev : { ...prev, tabs: [...prev.tabs, tab] };
      return { ...activateChat(next, tab.key), routePane: { locationKey: location.key, paneKey: tab.key } };
    });
  }, [activeKey, activeTab, initialAlias, initialSessionId, location.key, navigate, routePane, routePaneIsCurrent, tabs, urlRequest, visible]);

  // Persist workspace shape on any structural change.
  useEffect(() => {
    if (!activeTab) return;
    const snapshot: PersistedState = {
      version: 2,
      tabs,
      activeKey: activeTab.key,
      layout,
      splitKeys,
    };
    try {
      const value = JSON.stringify(snapshot);
      if (localStorage.getItem(STORAGE_KEY) !== value) localStorage.setItem(STORAGE_KEY, value);
    } catch { /* noop */ }
  }, [tabs, activeTab, layout, splitKeys]);

  /** Record the conversation a pane moved to, so a reload restores it there. */
  const handleSessionChange = useCallback((key: string, sessionId: string) => {
    setWorkspace((prev) => ({ ...prev, tabs: applySessionChange(prev.tabs, key, sessionId) }));
  }, []);

  /**
   * Conversations held by the *other* panes.
   *
   * Two sockets on one gateway session get two server-side Agents, each seeded
   * from the snapshot taken when it connected, so their histories diverge and
   * the persisted transcript interleaves two branches. Stop and "Clear all"
   * also address a session by id, so one pane would cancel or wipe the other's
   * turn. Panes therefore claim a conversation exclusively, and the picker
   * refuses to hand one to a second pane or delete it out from under the pane
   * that owns it. The identity array is cached so a pane's props stay stable
   * between renders that did not change its siblings.
   */
  const reservedByKey = useMemo(() => reservationsByKey(tabs), [tabs]);

  // Cached per tab so each pane gets a stable callback identity, matching the
  // reason onStatusFor is cached.
  const onSessionChangeCacheRef = useRef<Record<string, (sessionId: string) => void>>({});
  const onSessionChangeFor = useCallback((key: string) => {
    const cached = onSessionChangeCacheRef.current[key];
    if (cached) return cached;
    const fn = (sessionId: string) => handleSessionChange(key, sessionId);
    onSessionChangeCacheRef.current[key] = fn;
    return fn;
  }, [handleSessionChange]);

  // ── Tab bar handlers ──────────────────────────────────────────────────
  const selectTab = useCallback((key: string) => {
    setWorkspace((prev) => activateChat(prev, key));
  }, []);

  /**
   * Open another pane for `alias`, even when one is already open — that is the
   * point of the picker now. The extra pane starts on a brand-new conversation
   * rather than the alias's last one, so two panes of one agent never open onto
   * the same transcript and fight over it.
   */
  // Mint the tab outside the updater: React double-invokes updaters in
  // StrictMode, which would generate two keys and activate the discarded one.
  const openChat = useCallback((alias: string) => {
    const tab = tabForOpenRequest(workspaceRef.current.tabs, alias);
    setWorkspace((prev) => activateChat({ ...prev, tabs: [...prev.tabs, tab] }, tab.key));
  }, []);

  const closeChat = useCallback((key: string) => {
    if (workspaceRef.current.tabs.length <= 1) return;
    setWorkspace((prev) => {
      const idx = prev.tabs.findIndex((tb) => tb.key === key);
      if (idx < 0 || prev.tabs.length <= 1) return prev;
      const tabs = prev.tabs.filter((tb) => tb.key !== key);
      // If we closed the active pane, move activation to a neighbour.
      const activeKey = prev.activeKey === key
        ? tabs[Math.min(idx, tabs.length - 1)]?.key ?? prev.activeKey
        : prev.activeKey;
      const splitKeys = restoreSplitKeys(tabs, prev.splitKeys, activeKey, prev.layout);
      return { ...prev, tabs, activeKey, splitKeys };
    });

    delete statusRef.current[key];
    delete onStatusCacheRef.current[key];
    delete onSessionChangeCacheRef.current[key];
    syncIndicators();
  }, [syncIndicators]);

  const toggleLayout = useCallback(() => {
    setWorkspace((prev) => {
      if (prev.layout === 'split') {
        const lastSplitSlot = prev.activeKey === prev.splitKeys[1] ? 1 : 0;
        return { ...prev, layout: 'tabs', lastSplitSlot };
      }
      const pair = restoreSplitKeys(prev.tabs, prev.splitKeys, prev.activeKey, 'split');
      const splitKeys = showInSplit(pair, prev.activeKey, prev.lastSplitSlot);
      return { ...prev, layout: 'split', splitKeys };
    });
  }, []);

  // Split is only offered when there are >= 2 panes.
  const splitDisabled = tabs.length < 2;

  // Number the panes of an agent that is open more than once, so two tabs
  // reading "coder" can be told apart. A single pane keeps the bare alias.
  const labelledTabs = useMemo(() => {
    const totals = new Map<string, number>();
    for (const tb of tabs) totals.set(tb.alias, (totals.get(tb.alias) ?? 0) + 1);
    const seen = new Map<string, number>();
    return tabs.map((tb) => {
      const ordinal = (seen.get(tb.alias) ?? 0) + 1;
      seen.set(tb.alias, ordinal);
      return {
        ...tb,
        label: (totals.get(tb.alias) ?? 0) > 1 ? `${tb.alias} ${ordinal}` : tb.alias,
      };
    });
  }, [tabs]);

  useWorkspaceItems('agent', visible && presentation === 'classic', {
    ids: labelledTabs.map((tab) => tab.key),
    selected: activeTab?.key,
    select: selectTab,
  });
  const Navigation = presentation === 'classic' ? ChatTabBar : AgentSidebar;
  return (
    <div translate="no" className={`notranslate relative flex h-full min-h-0 ${presentation === 'classic' ? 'flex-col' : ''}`}>
      <Navigation
        tabs={labelledTabs}
        activeKey={activeTab?.key ?? ''}
        indicators={indicators}
        layout={effectiveLayout}
        splitDisabled={splitDisabled}
        onSelect={selectTab}
        onClose={closeChat}
        onOpen={openChat}
        onToggleLayout={toggleLayout}
      />

      {/* Content area. Every open chat is mounted here at all times; only CSS
          visibility changes between tab/layout switches, so background sockets
          stay alive. In split layout the two visible panes share the width. */}
      <div className={effectiveLayout === 'split' ? 'flex flex-col md:flex-row flex-1 min-h-0' : 'flex-1 min-w-0 min-h-0'}>
        {paneTabs.map((tab) => {
          const visible = visibleKeys.has(tab.key);
          // In split, each visible pane takes an equal share of the row.
          const paneClass = visible
            ? effectiveLayout === 'split'
              ? `flex flex-col flex-1 min-w-0 min-h-0${tab.key === splitKeys[1] ? ' border-t md:border-t-0 md:border-l border-pc-border' : ''}`
              : 'flex flex-col h-full'
            : 'hidden';
          return (
            <div
              key={tab.key}
              role="tabpanel"
              id={`chat-panel-${tab.key}`}
              aria-labelledby={`chat-tab-${tab.key}`}
              aria-hidden={!visible}
              className={paneClass}
            >
              {/* Keyed by the tab, not the alias, so one agent can be mounted
                  twice — and so a conversation switch inside a pane does not
                  remount the provider and drop its socket. */}
              <AgentProvider
                key={tab.key}
                agentAlias={tab.alias}
                initialSessionId={tab.sessionId}
                reservedSessionIds={reservedByKey[tab.key]}
                onSessionChange={onSessionChangeFor(tab.key)}
              >
                <AgentChatInner
                  agentAlias={tab.alias}
                  onStatus={onStatusFor(tab.key)}
                  urlRequest={tab.key === promptPaneKey ? urlRequest : undefined}
                />
              </AgentProvider>
            </div>
          );
        })}
      </div>
    </div>
  );
}
