// Active-route usage popover: pure logic, no React or network imports, so it
// runs under plain `node --test`.
import type { ConversationCostStats } from '../types/api';

export interface ActiveRouteState {
  primaryProviderRef: string | null;
  primaryModel: string | null;
  promptRouted: boolean;
  lastServingProviderRef: string | null;
  lastServingModel: string | null;
}

export const EMPTY_ACTIVE_ROUTE: ActiveRouteState = {
  primaryProviderRef: null,
  primaryModel: null,
  promptRouted: false,
  lastServingProviderRef: null,
  lastServingModel: null,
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

/** `null` when there is no input to take a share of. */
export function computeCacheHitPercent(inputTokens: number, cachedInputTokens: number): number | null {
  if (!(inputTokens > 0)) return null;
  return Math.min(100, Math.max(0, (cachedInputTokens * 100) / inputTokens));
}

/** Sub-cent amounts keep four decimals so they don't read as zero. */
export function formatUsd(usd: number): string {
  return `$${usd.toFixed(usd > 0 && usd < 0.01 ? 4 : 2)}`;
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
