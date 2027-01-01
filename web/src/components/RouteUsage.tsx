import { useEffect, useId, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from 'react';
import { Gauge, RefreshCw } from 'lucide-react';
import CodexUsage from '@/components/CodexUsage';
import { Button } from '@/components/ui';
import { getCostForConversation } from '@/lib/api';
import { AUTH_EVENTS, subscribeOidcSession } from '@/lib/auth';
import { CodexUsageChecker, formatPercent, type CodexUsageFetcher } from '@/lib/codexUsage.logic';
import { t } from '@/lib/i18n';
import {
  cacheMetrics,
  formatModelSpendSummary,
  formatUsd,
  reconcileConversationUsage,
  resolveRoutePresentation,
  type ActiveRouteState,
  type LiveConversationUsage,
} from '@/lib/routeUsage.logic';
import {
  costOverviewBars,
  nextUtcDayStart,
  nextUtcMonthStart,
  type CostBar,
} from '@/pages/costBudget.logic';
import type { ModelSpend } from '@/types/api';

type CostReply = Awaited<ReturnType<typeof getCostForConversation>>;
type CostState =
  | { kind: 'idle' }
  | { kind: 'loading' }
  | { kind: 'ok'; data: CostReply }
  | { kind: 'error' };

const BAR_TONE: Record<CostBar['tone'], string> = {
  normal: 'bg-pc-accent',
  warning: 'bg-status-warning',
  reached: 'bg-status-error',
};

function BudgetRow({ label, spentUsd, bar, resetsAt, models }: {
  label: string;
  spentUsd: number;
  bar: CostBar | null;
  resetsAt: Date;
  models: ModelSpend[] | undefined;
}) {
  const summary = formatModelSpendSummary(models, t('agent.route_usage_models_more'));
  const spent = bar
    ? t('agent.route_usage_spent_of')
      .replace('{spent}', () => formatUsd(spentUsd))
      .replace('{limit}', () => formatUsd(bar.limitUsd))
    : t('agent.route_usage_spent_no_limit').replace('{spent}', () => formatUsd(spentUsd));
  const reset = resetsAt.toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
  return (
    <div className="flex flex-col gap-1">
      <p className="flex justify-between gap-2">
        <span className="text-pc-text-secondary">{label}</span>
        <span className="text-pc-text">{spent}</span>
      </p>
      {bar && (
        <div
          role="progressbar"
          aria-label={label}
          aria-valuemin={0}
          aria-valuemax={100}
          aria-valuenow={Math.round(bar.percent)}
          className="h-1.5 overflow-hidden rounded-full bg-[var(--pc-hover)]"
        >
          <div className={`h-full ${BAR_TONE[bar.tone]}`} style={{ width: `${bar.percent}%` }} />
        </div>
      )}
      {summary !== null && <p className="text-pc-text-secondary break-words">{summary}</p>}
      <p className="text-pc-text-secondary">
        {t('agent.route_usage_resets').replace('{time}', () => reset)}
      </p>
    </div>
  );
}

function Stat({ label, value, note }: { label: string; value: string; note?: string }) {
  return (
    <div className="grid grid-cols-[minmax(0,1fr)_auto] items-start gap-x-2 [overflow-wrap:anywhere]">
      <dt className="text-pc-text-secondary">
        {label}
        {note && <small className="block text-xs">{note}</small>}
      </dt>
      <dd className="text-end tabular-nums text-pc-text">{value}</dd>
    </div>
  );
}

// A null session means the panel is closed or waiting for a confirmed route.
function useLocalUsage(sessionId: string | null, modelInfoVersion: number) {
  const [state, setState] = useState<CostState>({ kind: 'idle' });
  const [revision, setRevision] = useState(0);

  // Before paint: old figures must not flicker under a new chat or model.
  useLayoutEffect(() => {
    if (sessionId === null) {
      setState({ kind: 'idle' });
      return;
    }
    const controller = new AbortController();
    setState({ kind: 'loading' });
    getCostForConversation(sessionId, controller.signal).then(
      (data) => { if (!controller.signal.aborted) setState({ kind: 'ok', data }); },
      () => { if (!controller.signal.aborted) setState({ kind: 'error' }); },
    );
    const clear = () => { controller.abort(); setState({ kind: 'idle' }); };
    const unsubscribe = subscribeOidcSession(clear);
    const events = [...Object.values(AUTH_EVENTS), 'storage'];
    events.forEach((name) => window.addEventListener(name, clear));
    return () => {
      controller.abort();
      unsubscribe();
      events.forEach((name) => window.removeEventListener(name, clear));
    };
  }, [sessionId, modelInfoVersion, revision]);

  return { state, refresh: () => setRevision((n) => n + 1) };
}

function LocalUsage({ state, liveUsage, showBudget }: {
  state: CostState;
  liveUsage: LiveConversationUsage;
  showBudget: boolean;
}) {
  const data = state.kind === 'ok' ? state.data : null;
  const rejected = data?.cost.rejected_records ?? 0;
  const bars = data ? costOverviewBars(data.cost, data.budget) : null;
  const recorded = (data?.conversation?.request_count ?? 0) > 0;
  const usage = (data || state.kind === 'error') && (recorded || liveUsage.turnCount > 0)
    ? reconcileConversationUsage(data?.conversation, liveUsage)
    : null;
  const ledger = recorded ? data?.conversation : null;
  const cache = usage && cacheMetrics(
    usage.inputTokens, usage.cachedInputTokens, ledger?.cache_reported_input_tokens,
  );
  const reasoning = ledger?.reasoning_tokens;
  const reporting = ledger?.reasoning_request_count;
  const knownReasoning = ledger && reasoning !== undefined && Number.isSafeInteger(reasoning)
    && reasoning >= 0 && reporting !== undefined && Number.isSafeInteger(reporting)
    && reporting > 0 && reporting <= ledger.request_count;

  return (
    <div className="flex flex-col gap-2 border-t border-pc-border pt-2">
      <h2 className="text-sm font-semibold text-pc-text">
        {t('agent.route_usage_conversation')}
      </h2>
      <div role="status" aria-live="polite" className="flex flex-col gap-2">
        {state.kind === 'loading' && (
          <p className="text-pc-text-secondary">{t('agent.route_usage_loading')}</p>
        )}
        {state.kind === 'error' && (
          <p className="text-status-error">{t('agent.route_usage_failed')}</p>
        )}
        {usage && (
          <>
            {!recorded && <p className="text-pc-text-secondary">{t('agent.route_usage_page_only')}</p>}
            <dl className="flex flex-col gap-0.5">
              <Stat label={t('agent.route_usage_input')} value={usage.inputTokens.toLocaleString()} />
              <Stat label={t('agent.route_usage_output')} value={usage.outputTokens.toLocaleString()} />
              <Stat
                label={t('agent.route_usage_cached')}
                value={cache?.hit == null && usage.cachedInputTokens === 0
                  ? t('agent.route_usage_unknown') : usage.cachedInputTokens.toLocaleString()}
              />
              <Stat
                label={t('agent.route_usage_cache_hit')}
                value={cache?.hit == null ? t('agent.route_usage_unknown') : `${formatPercent(cache.hit)}%`}
              />
              <Stat
                label={t('agent.route_usage_coverage')}
                value={cache?.coverage == null ? t('agent.route_usage_unknown') : `${formatPercent(cache.coverage)}%`}
              />
              {knownReasoning && (
                <Stat
                  label={t('agent.route_usage_reasoning')}
                  note={reporting === ledger.request_count ? undefined
                    : t('agent.route_usage_partial_reasoning')
                      .replace('{count}', () => reporting.toLocaleString())
                      .replace('{total}', () => ledger.request_count.toLocaleString())}
                  value={reasoning.toLocaleString()}
                />
              )}
              {(usage.costUsd > 0 || (recorded && usage.unpricedTokens === 0)) && (
                <Stat label={t('agent.route_usage_spend')} value={formatUsd(usage.costUsd)} />
              )}
            </dl>
            {usage.unpricedTokens > 0 && (
              <p className="text-status-warning">
                {t('agent.route_usage_unpriced')
                  .replace('{tokens}', () => usage.unpricedTokens.toLocaleString())}
              </p>
            )}
          </>
        )}
        {data && !usage && <p className="text-pc-text-secondary">{t('agent.route_usage_empty')}</p>}
        {data && showBudget && (data.budget?.tracking ? (
          <>
            <h3 className="font-medium text-pc-text">{t('agent.route_usage_metered_heading')}</h3>
            <BudgetRow
              label={t('agent.route_usage_daily')}
              spentUsd={data.cost.daily_cost_usd}
              bar={bars?.daily ?? null}
              resetsAt={nextUtcDayStart()}
              models={data.periodModels?.daily}
            />
            <BudgetRow
              label={t('agent.route_usage_monthly')}
              spentUsd={data.cost.monthly_cost_usd}
              bar={bars?.monthly ?? null}
              resetsAt={nextUtcMonthStart()}
              models={data.periodModels?.monthly}
            />
          </>
        ) : (
          <p className="text-pc-text-secondary">{t('agent.route_usage_tracking_off')}</p>
        ))}
        {Number.isInteger(rejected) && rejected > 0 && (
          <p className="text-status-warning">
            {t('agent.route_usage_rejected').replace('{count}', () => rejected.toLocaleString())}
          </p>
        )}
      </div>
      <p className="text-pc-text-secondary">{t('agent.route_usage_disclaimer')}</p>
    </div>
  );
}

/**
 * Operator-only usage for the chat's active route, beside the model picker:
 * local conversation totals on every route, plus quota on native Codex.
 */
export default function RouteUsage({
  activeRoute,
  currentModel,
  codexUsageAvailable,
  routeReady,
  liveUsage,
  agentAlias,
  modelInfoVersion,
  switching,
  connected,
  busy,
  sessionId,
  fetchUsage,
}: {
  activeRoute: ActiveRouteState;
  currentModel: string | null;
  codexUsageAvailable: boolean;
  routeReady: boolean;
  liveUsage: LiveConversationUsage;
  agentAlias: string;
  modelInfoVersion: number;
  switching: boolean;
  connected: boolean;
  busy: boolean;
  sessionId: string;
  fetchUsage: CodexUsageFetcher;
}) {
  const [open, setOpen] = useState(false);
  const panelId = useId();
  const panelRef = useRef<HTMLElement>(null);
  // A fraction of the viewport alone can extend past a wrapped header or
  // the bottom of a split pane. Keep the whole report reachable by scrolling.
  useLayoutEffect(() => {
    const panel = panelRef.current;
    if (!open || !panel) return;
    const pane = panel.closest('[role="tabpanel"]');
    const fit = () => {
      const viewport = window.visualViewport;
      const bottom = viewport ? viewport.offsetTop + viewport.height : window.innerHeight;
      const limit = Math.min(bottom, pane?.getBoundingClientRect().bottom ?? bottom);
      const room = Math.floor(limit - panel.getBoundingClientRect().top - 6);
      if (room > 0) panel.style.setProperty('--usage-room', `${room}px`);
      else panel.style.removeProperty('--usage-room');
    };
    fit();
    const observer = new ResizeObserver(fit);
    if (pane) observer.observe(pane);
    if (panel.parentElement) observer.observe(panel.parentElement);
    window.addEventListener('resize', fit);
    window.visualViewport?.addEventListener('resize', fit);
    window.visualViewport?.addEventListener('scroll', fit);
    return () => {
      observer.disconnect();
      window.removeEventListener('resize', fit);
      window.visualViewport?.removeEventListener('resize', fit);
      window.visualViewport?.removeEventListener('scroll', fit);
    };
  }, [open]);
  const rootRef = useRef<HTMLDivElement>(null);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const route = resolveRoutePresentation(activeRoute, currentModel, codexUsageAvailable);

  const checker = useMemo(() => new CodexUsageChecker(fetchUsage), [fetchUsage]);
  const awaitingRoute = switching || !connected || !routeReady;
  const { lastServingCostUsd } = activeRoute;
  const showCodex = !awaitingRoute && codexUsageAvailable && !route.promptRouted;
  const local = useLocalUsage(open && !awaitingRoute ? sessionId : null, modelInfoVersion);
  const quota = useSyncExternalStore(
    (listener) => checker.subscribe(listener),
    () => checker.state,
  );
  const refreshing = local.state.kind === 'loading' || quota.kind === 'loading';
  const title = t(awaitingRoute
    ? 'agent.route_usage'
    : route.mode === 'metered'
      ? 'agent.route_usage_title_metered'
      : 'agent.route_usage_title_codex');

  // The operator's click, never an effect: neither StrictMode nor a change
  // of route, connection or turn state may start an external quota request.
  function checkQuota() {
    if (showCodex && !busy && checker.state.kind !== 'loading') {
      void checker.check({ connected, switching });
    }
  }

  useLayoutEffect(() => {
    checker.reset();
  }, [checker, agentAlias, modelInfoVersion, sessionId, showCodex, busy,
    activeRoute.primaryProviderRef, activeRoute.primaryModel]);

  useLayoutEffect(() => {
    if (!open) return;
    const clear = () => checker.reset();
    const unsubscribe = subscribeOidcSession(clear);
    const events = [...Object.values(AUTH_EVENTS), 'storage', 'blur', 'pagehide'];
    events.forEach((name) => window.addEventListener(name, clear));
    document.addEventListener('visibilitychange', clear);
    return () => {
      unsubscribe();
      events.forEach((name) => window.removeEventListener(name, clear));
      document.removeEventListener('visibilitychange', clear);
      clear();
    };
  }, [checker, open]);

  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || e.defaultPrevented || e.isComposing) return;
      setOpen(false);
      const active = document.activeElement;
      if (!active || active === document.body || rootRef.current?.contains(active)) {
        buttonRef.current?.focus();
      }
    };
    document.addEventListener('mousedown', onDown);
    document.addEventListener('keydown', onKey);
    return () => {
      document.removeEventListener('mousedown', onDown);
      document.removeEventListener('keydown', onKey);
    };
  }, [open]);

  return (
    <div className="min-w-0 shrink-0 @xl/chat-header:relative" ref={rootRef}>
      <button
        ref={buttonRef}
        type="button"
        title={title}
        data-route-mode={route.mode}
        onClick={() => {
          if (!open) checkQuota();
          setOpen(!open);
        }}
        aria-expanded={open}
        aria-controls={open ? panelId : undefined}
        className="flex max-w-full items-center gap-1.5 px-2 h-7 rounded-[var(--radius-md)] text-xs font-medium border border-pc-border bg-pc-elevated text-pc-text-secondary transition-colors hover:text-pc-text hover:border-pc-border-strong focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--pc-focus)]"
      >
        <Gauge className="h-3 w-3 shrink-0" aria-hidden="true" />
        <span className="truncate">{t('agent.route_usage')}</span>
      </button>

      {open && (
        <section
          ref={panelRef}
          id={panelId}
          aria-label={title}
          className="absolute start-0 @xl/chat-header:start-auto @xl/chat-header:end-0 mt-1.5 z-50 w-80 max-w-[100cqw] max-h-[min(68dvh,33rem,var(--usage-room,68dvh))] overflow-y-auto overscroll-contain rounded-[var(--radius-md)] border border-pc-border bg-pc-elevated p-3 text-xs shadow-[var(--pc-shadow-md)] flex flex-col gap-2"
        >
          <div className="flex items-center justify-between gap-2">
            <p className="min-w-0 [overflow-wrap:anywhere] text-pc-text">
              {t('agent.route_usage_primary')
                .replace('{route}', () => route.primaryLabel || t('agent.route_usage_unknown'))}
              {route.promptRouted && (
                <span className="ms-1.5 inline-block rounded border border-pc-border px-1 text-pc-text-secondary">
                  {t('agent.route_usage_prompt_routed')}
                </span>
              )}
            </p>
            <Button
              size="sm"
              variant="ghost"
              className="shrink-0 pointer-coarse:min-h-11 pointer-coarse:min-w-11"
              title={showCodex && !busy ? t('agent.route_usage_refresh_both') : t('common.refresh')}
              disabled={awaitingRoute || refreshing}
              aria-busy={refreshing}
              onClick={() => {
                local.refresh();
                checkQuota();
              }}
            >
              <RefreshCw aria-hidden="true" className={`h-4 w-4 ${refreshing ? 'motion-safe:animate-spin' : ''}`} />
              <span className="sr-only">{t('common.refresh')}</span>
            </Button>
          </div>
          {(route.isFallback || route.promptRouted) && route.servingLabel && (
            <p className={`[overflow-wrap:anywhere] rounded border border-pc-border px-2 py-1 ${route.isFallback ? 'text-status-warning' : 'text-pc-text-secondary'}`}>
              {t('agent.route_usage_served_by').replace('{route}', () => route.servingLabel ?? '')}
            </p>
          )}
          {!awaitingRoute && route.isFallback && route.servingLabel && lastServingCostUsd !== null && (
            <p>
              {t('agent.route_usage_fallback_cost').replace('{amount}', () => formatUsd(lastServingCostUsd))}
            </p>
          )}
          {showCodex && <CodexUsage state={quota} busy={busy} />}
          {awaitingRoute ? (
            <p role="status" className="text-pc-text-secondary">{t('agent.route_usage_loading')}</p>
          ) : (
            <LocalUsage
              state={local.state}
              liveUsage={liveUsage}
              showBudget={route.mode !== 'codex'}
            />
          )}
        </section>
      )}
    </div>
  );
}
