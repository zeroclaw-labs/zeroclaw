// Active-route usage popover: pure logic, no React or network imports, so it
// runs under plain `node --test`.
import type { ConversationCostStats, ModelSpend, PeriodModelCosts, ProviderUsageEntry } from '../types/api';

export interface ActiveRouteState {
  primaryProviderRef: string | null;
  primaryModel: string | null;
  promptRouted: boolean;
  lastServingProviderRef: string | null;
  lastServingModel: string | null;
  lastServingCostUsd: number | null;
}

export const EMPTY_ACTIVE_ROUTE: ActiveRouteState = {
  primaryProviderRef: null,
  primaryModel: null,
  promptRouted: false,
  lastServingProviderRef: null,
  lastServingModel: null,
  lastServingCostUsd: null,
};

export interface LiveConversationUsage {
  inputTokens: number;
  outputTokens: number;
  cachedInputTokens: number;
  costUsd: number;
  turnCount: number;
}

export const EMPTY_LIVE_USAGE: LiveConversationUsage = {
  inputTokens: 0,
  outputTokens: 0,
  cachedInputTokens: 0,
  costUsd: 0,
  turnCount: 0,
};

export type RouteMode = 'codex' | 'metered' | 'codex_with_metered_fallback';

export interface RoutePresentation {
  mode: RouteMode;
  primaryLabel: string;
  /** `null` until a turn has reported what served it. */
  servingLabel: string | null;
  isFallback: boolean;
  promptRouted: boolean;
}

function routeLabel(providerRef: string | null, model: string | null): string {
  return [providerRef, model].filter(Boolean).join(' · ');
}

export function resolveRoutePresentation(
  activeRoute: ActiveRouteState,
  currentModel: string | null,
  codexUsageAvailable: boolean,
): RoutePresentation {
  const {
    primaryProviderRef, primaryModel, promptRouted, lastServingProviderRef, lastServingModel,
  } = activeRoute;
  // Compare only what both sides report; an unknown primary or prompt-routed
  // selection is not a fallback mismatch.
  const isFallback = !promptRouted && primaryProviderRef !== null && lastServingProviderRef !== null
    && (primaryProviderRef !== lastServingProviderRef
      || (primaryModel !== null && lastServingModel !== null && primaryModel !== lastServingModel));
  return {
    mode: !codexUsageAvailable ? 'metered' : isFallback ? 'codex_with_metered_fallback' : 'codex',
    primaryLabel: routeLabel(primaryProviderRef, primaryModel) || currentModel || '',
    servingLabel: routeLabel(lastServingProviderRef, lastServingModel) || null,
    isFallback,
    promptRouted,
  };
}

/** The terminal frame groups all attempts by (provider, model). The ledger's
 * per-model totals cannot distinguish providers or isolate a fallback turn. */
export function servingRouteCost(
  entries: readonly ProviderUsageEntry[] | undefined,
  provider: string | null,
  model: string | null,
): number | null {
  if (!provider || !model) return null;
  const cost = entries?.find((e) => e.provider_ref === provider && e.model === model)?.cost_usd;
  // A zero aggregate can also mean that pricing was unavailable.
  return typeof cost === 'number' && Number.isFinite(cost) && cost > 0 ? cost : null;
}

/** `null` when there is no input to take a share of. */
export function computeCacheHitPercent(inputTokens: number, cachedInputTokens: number): number | null {
  if (!(inputTokens > 0)) return null;
  return Math.min(100, Math.max(0, (cachedInputTokens * 100) / inputTokens));
}

/** Coverage is weighted by input tokens, not by the number of requests.
 * An older gateway or a page-only total has no coverage denominator. */
export function cacheMetrics(input: number, cached: number, reported?: number) {
  if (!Number.isSafeInteger(input) || input <= 0 || !Number.isSafeInteger(cached)
    || cached < 0 || cached > input || reported === undefined || !Number.isSafeInteger(reported)
    || reported < cached || reported > input) {
    return { hit: null, coverage: null };
  }
  return {
    hit: computeCacheHitPercent(reported, cached),
    coverage: computeCacheHitPercent(input, reported),
  };
}

/** Sub-cent amounts keep four decimals so they don't read as zero. */
export function formatUsd(usd: number): string {
  return `$${usd.toFixed(usd > 0 && usd < 0.01 ? 4 : 2)}`;
}

function isPaidModelSpend(entry: unknown): entry is ModelSpend {
  if (typeof entry !== 'object' || entry === null) return false;
  const { model, cost_usd: cost } = entry as Partial<ModelSpend>;
  return typeof model === 'string' && model !== ''
    && typeof cost === 'number' && Number.isFinite(cost) && cost > 0;
}

/** `null` for a reply without a usable breakdown (e.g. an older daemon). */
export function parsePeriodModelCosts(raw: unknown): PeriodModelCosts | null {
  if (typeof raw !== 'object' || raw === null) return null;
  const { daily, monthly } = raw as Record<string, unknown>;
  if (!Array.isArray(daily) || !Array.isArray(monthly)) return null;
  return { daily: daily.filter(isPaidModelSpend), monthly: monthly.filter(isPaidModelSpend) };
}

/** The three costliest models, with the rest folded into one entry. */
export function formatModelSpendSummary(
  models: readonly ModelSpend[] | null | undefined,
  moreTemplate = '+{count} more ({amount})',
): string | null {
  const paid = (models ?? []).filter(isPaidModelSpend).sort(
    (a, b) => b.cost_usd - a.cost_usd || (a.model < b.model ? -1 : a.model > b.model ? 1 : 0),
  );
  if (paid.length === 0) return null;
  const parts = paid.slice(0, 3).map((m) => `${m.model}: ${formatUsd(m.cost_usd)}`);
  const rest = paid.slice(3);
  if (rest.length > 0) {
    const restSum = rest.reduce((sum, m) => sum + m.cost_usd, 0);
    parts.push(moreTemplate
      .replace('{count}', () => String(rest.length))
      .replace('{amount}', () => formatUsd(restSum)));
  }
  return parts.join(' · ');
}

export interface ConversationUsage {
  inputTokens: number;
  outputTokens: number;
  cachedInputTokens: number;
  costUsd: number;
  unpricedTokens: number;
}

/** The persisted ledger wins once it has this conversation; until then, what
 * this page has seen on its own socket. */
export function reconcileConversationUsage(
  ledger: ConversationCostStats | null | undefined,
  live: LiveConversationUsage,
): ConversationUsage {
  if (ledger && ledger.request_count > 0) {
    return {
      inputTokens: ledger.input_tokens,
      outputTokens: ledger.output_tokens,
      cachedInputTokens: ledger.cached_input_tokens,
      costUsd: ledger.cost_usd,
      unpricedTokens: ledger.unpriced_tokens,
    };
  }
  return {
    inputTokens: live.inputTokens,
    outputTokens: live.outputTokens,
    cachedInputTokens: live.cachedInputTokens,
    costUsd: live.costUsd,
    unpricedTokens: 0,
  };
}
