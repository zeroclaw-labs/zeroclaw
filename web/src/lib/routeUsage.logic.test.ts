import assert from 'node:assert/strict';
import test from 'node:test';
import {
  EMPTY_ACTIVE_ROUTE,
  EMPTY_LIVE_USAGE,
  computeCacheHitPercent,
  formatUsd,
  reconcileConversationUsage,
  resolveRoutePresentation,
} from './routeUsage.logic.ts';

const primary = { ...EMPTY_ACTIVE_ROUTE, primaryProviderRef: 'openai.astra', primaryModel: 'astra-1' };

test('mode follows Codex availability and the serving route', () => {
  assert.equal(resolveRoutePresentation(primary, null, false).mode, 'metered');
  assert.equal(resolveRoutePresentation(primary, null, true).mode, 'codex');
  const same = { ...primary, lastServingProviderRef: 'openai.astra', lastServingModel: 'astra-1' };
  assert.equal(resolveRoutePresentation(same, null, true).isFallback, false);
  const other = { ...primary, lastServingProviderRef: 'gemini.helium', lastServingModel: 'gemini-helium' };
  const shown = resolveRoutePresentation(other, null, true);
  assert.equal(shown.mode, 'codex_with_metered_fallback');
  assert.equal(shown.isFallback, true);
  assert.equal(shown.primaryLabel, 'openai.astra · astra-1');
  assert.equal(shown.servingLabel, 'gemini.helium · gemini-helium');
  assert.equal(resolveRoutePresentation(other, null, false).mode, 'metered');
  assert.equal(
    resolveRoutePresentation({ ...same, lastServingModel: 'astra-mini' }, null, false).isFallback,
    true,
  );
});

test('an unknown primary shows the current model and claims no fallback', () => {
  const shown = resolveRoutePresentation(
    { ...EMPTY_ACTIVE_ROUTE, promptRouted: true, lastServingProviderRef: 'gemini.helium' },
    'openai.picker',
    false,
  );
  assert.equal(shown.primaryLabel, 'openai.picker');
  assert.equal(shown.isFallback, false);
  assert.equal(shown.promptRouted, true);
});

test('a prompt-routed turn on the same provider names its model without claiming fallback', () => {
  const shown = resolveRoutePresentation(
    {
      ...EMPTY_ACTIVE_ROUTE,
      primaryProviderRef: 'openai.astra',
      promptRouted: true,
      lastServingProviderRef: 'openai.astra',
      lastServingModel: 'astra-mini',
    },
    'openai.astra',
    false,
  );
  assert.equal(shown.servingLabel, 'openai.astra · astra-mini');
  assert.equal(shown.promptRouted, true);
  assert.equal(shown.isFallback, false);

  const effortRouted = resolveRoutePresentation(
    {
      ...EMPTY_ACTIVE_ROUTE,
      primaryProviderRef: 'openai.astra',
      primaryModel: 'astra-base',
      promptRouted: true,
      lastServingProviderRef: 'openai.astra',
      lastServingModel: 'astra-high',
    },
    null,
    false,
  );
  assert.equal(effortRouted.servingLabel, 'openai.astra · astra-high');
  assert.equal(effortRouted.promptRouted, true);
  assert.equal(effortRouted.isFallback, false);
});

test('cache hit percent is null without input and clamped otherwise', () => {
  assert.equal(computeCacheHitPercent(0, 10), null);
  assert.equal(computeCacheHitPercent(-1, 0), null);
  assert.equal(computeCacheHitPercent(200, 50), 25);
  assert.equal(computeCacheHitPercent(100, 150), 100);
  assert.equal(computeCacheHitPercent(100, -5), 0);
});

test('formatUsd keeps sub-cent amounts visible', () => {
  assert.equal(formatUsd(0), '$0.00');
  assert.equal(formatUsd(0.0042), '$0.0042');
  assert.equal(formatUsd(0.01), '$0.01');
  assert.equal(formatUsd(1.42), '$1.42');
});

test('the ledger wins only once it has recorded requests', () => {
  const live = { ...EMPTY_LIVE_USAGE, inputTokens: 10, costUsd: 0.5, turnCount: 1 };
  const ledger = {
    cost_usd: 2, input_tokens: 100, output_tokens: 20, cached_input_tokens: 40,
    cache_creation_input_tokens: 0, total_tokens: 120, unpriced_tokens: 7,
    request_count: 3, by_model: {},
  };
  assert.deepEqual(reconcileConversationUsage(ledger, live), {
    inputTokens: 100, outputTokens: 20, cachedInputTokens: 40, costUsd: 2, unpricedTokens: 7,
  });
  assert.equal(reconcileConversationUsage({ ...ledger, request_count: 0 }, live).inputTokens, 10);
  assert.equal(reconcileConversationUsage(null, live).costUsd, 0.5);
});
