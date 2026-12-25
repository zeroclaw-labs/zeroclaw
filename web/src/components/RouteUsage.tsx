import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import { Gauge } from 'lucide-react';
import CodexUsage from '@/components/CodexUsage';
import { Button } from '@/components/ui';
import { getCostForConversation } from '@/lib/api';
import { AUTH_EVENTS, subscribeOidcSession } from '@/lib/auth';
import { formatPercent, type CodexUsageFetcher } from '@/lib/codexUsage.logic';
import { t } from '@/lib/i18n';
import {
  computeCacheHitPercent,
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

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex justify-between gap-2">
      <dt className="text-pc-text-secondary">{label}</dt>
      <dd className="text-pc-text">{value}</dd>
    </div>
  );
}

/**
 * Local spend estimate from the gateway's cost ledger. Mounted only while the
 * popover is open, so opening it is what fetches.
 */
function MeteredUsage({ sessionId, modelInfoVersion, switching, connected, liveUsage, fallback }: {
  sessionId: string;
  modelInfoVersion: number;
  switching: boolean;
  connected: boolean;
  liveUsage: LiveConversationUsage;
  fallback: boolean;
}) {
  const [state, setState] = useState<CostState>({ kind: 'loading' });
  const [refresh, setRefresh] = useState(0);

  // Before paint: old figures must not flicker under a new chat or model.
  useLayoutEffect(() => {
    if (!connected || switching) {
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
  }, [sessionId, modelInfoVersion, switching, connected, refresh]);

  const data = state.kind === 'ok' ? state.data : null;
  const rejected = data?.cost.rejected_records ?? 0;
  const bars = data ? costOverviewBars(data.cost, data.budget) : null;
  // After a failed load, what this page saw itself is still worth showing.
  const usage = data || (state.kind === 'error' && liveUsage.turnCount > 0)
    ? reconcileConversationUsage(data?.conversation, liveUsage)
    : null;
  const cacheHit = usage ? computeCacheHitPercent(usage.inputTokens, usage.cachedInputTokens) : null;

  return (
    <div className="flex flex-col gap-2 border-t border-pc-border pt-2">
      <div className="flex items-center justify-between gap-2">
        <h2 className="text-sm font-semibold text-pc-text">
          {t(fallback ? 'agent.route_usage_fallback_heading' : 'agent.route_usage_metered_heading')}
        </h2>
        <Button
          size="sm"
          variant="ghost"
          disabled={state.kind === 'loading'}
          onClick={() => setRefresh((n) => n + 1)}
        >
          {t('agent.route_usage_refresh')}
        </Button>
      </div>
      <div role="status" aria-live="polite" className="flex flex-col gap-2">
        {state.kind === 'loading' && (
          <p className="text-pc-text-secondary">{t('agent.route_usage_loading')}</p>
        )}
        {state.kind === 'error' && (
          <p className="text-status-error">{t('agent.route_usage_failed')}</p>
        )}
        {data && (data.budget?.tracking ? (
          <>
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
        {usage && (
          <>
            <h3 className="font-medium text-pc-text">{t('agent.route_usage_conversation')}</h3>
            <dl className="flex flex-col gap-0.5">
              <Stat label={t('agent.route_usage_input')} value={usage.inputTokens.toLocaleString()} />
              <Stat label={t('agent.route_usage_output')} value={usage.outputTokens.toLocaleString()} />
              <Stat
                label={t('agent.route_usage_cache_hit')}
                value={cacheHit === null ? t('agent.route_usage_unknown') : `${formatPercent(cacheHit)}%`}
              />
              <Stat label={t('agent.route_usage_spend')} value={formatUsd(usage.costUsd)} />
            </dl>
            {usage.unpricedTokens > 0 && (
              <p className="text-status-warning">
                {t('agent.route_usage_unpriced')
                  .replace('{tokens}', () => usage.unpricedTokens.toLocaleString())}
              </p>
            )}
          </>
        )}
      </div>
      <p className="text-pc-text-secondary">{t('agent.route_usage_disclaimer')}</p>
    </div>
  );
}

/**
 * Operator-only usage for the chat's active route, beside the model picker:
 * Codex subscription windows on native Codex, the local spend estimate
 * otherwise.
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
  const rootRef = useRef<HTMLDivElement>(null);
  const buttonRef = useRef<HTMLButtonElement>(null);
  const route = resolveRoutePresentation(activeRoute, currentModel, codexUsageAvailable);

  // Wait for the current socket to report its route (even on older daemons
  // that omit `active_route`) so switches, drops, and reopens never read an
  // unknown route as metered and fire `/api/cost`.
  const awaitingRoute = switching || !connected || !routeReady;
  const title = t(open && awaitingRoute
    ? 'agent.route_usage'
    : route.mode === 'metered'
      ? 'agent.route_usage_title_metered'
      : 'agent.route_usage_title_codex');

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
    <div className="min-w-0 @xl/chat-header:relative" ref={rootRef}>
      <button
        ref={buttonRef}
        type="button"
        title={title}
        data-route-mode={route.mode}
        onClick={() => setOpen(!open)}
        aria-expanded={open}
        aria-controls={open ? panelId : undefined}
        className="flex max-w-full items-center gap-1.5 px-3 h-7 rounded-[var(--radius-md)] text-xs font-medium border border-pc-border bg-pc-elevated text-pc-text-secondary transition-colors hover:text-pc-text hover:border-pc-border-strong focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-[var(--pc-focus)]"
      >
        <Gauge className="h-3 w-3 shrink-0" aria-hidden="true" />
        <span className="truncate">{t('agent.route_usage')}</span>
      </button>

      {open && (
        <section
          id={panelId}
          aria-label={title}
          className="absolute start-0 @xl/chat-header:start-auto @xl/chat-header:end-0 mt-1.5 z-50 w-72 max-w-[100cqw] max-h-[min(75dvh,28rem)] overflow-y-auto rounded-[var(--radius-md)] border border-pc-border bg-pc-elevated p-3 text-xs shadow-[var(--pc-shadow-md)] flex flex-col gap-2"
        >
          <p className="break-all text-pc-text">
            {t('agent.route_usage_primary')
              .replace('{route}', () => route.primaryLabel || t('agent.route_usage_unknown'))}
            {route.promptRouted && (
              <span className="ms-1.5 inline-block rounded border border-pc-border px-1 text-pc-text-secondary">
                {t('agent.route_usage_prompt_routed')}
              </span>
            )}
          </p>
          {(route.isFallback || route.promptRouted) && route.servingLabel && (
            <p className={`break-all rounded border border-pc-border px-2 py-1 ${route.isFallback ? 'text-status-warning' : 'text-pc-text-secondary'}`}>
              {t('agent.route_usage_served_by').replace('{route}', () => route.servingLabel ?? '')}
            </p>
          )}
          {codexUsageAvailable && (
            <CodexUsage
              agentAlias={agentAlias}
              modelInfoVersion={modelInfoVersion}
              switching={switching}
              connected={connected}
              busy={busy}
              sessionId={sessionId}
              fetchUsage={fetchUsage}
              routeIdentity={JSON.stringify(
                [activeRoute.primaryProviderRef, activeRoute.primaryModel],
              )}
            />
          )}
          {awaitingRoute && (
            <p role="status" className="text-pc-text-secondary">{t('agent.route_usage_loading')}</p>
          )}
          {!awaitingRoute && route.mode !== 'codex' && (
            <MeteredUsage
              sessionId={sessionId}
              modelInfoVersion={modelInfoVersion}
              switching={switching}
              connected={connected}
              liveUsage={liveUsage}
              fallback={route.mode === 'codex_with_metered_fallback'}
            />
          )}
        </section>
      )}
    </div>
  );
}
