import assert from 'node:assert/strict';
import test from 'node:test';
import {
  EMPTY_ACTIVE_ROUTE,
  EMPTY_LIVE_USAGE,
  cacheMetrics,
  computeCacheHitPercent,
  formatModelSpendSummary,
  formatUsd,
  parsePeriodModelCosts,
  reconcileConversationUsage,
  resolveRoutePresentation,
  servingRouteCost,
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

test('cache hit uses reported input, coverage uses all input', () => {
  assert.deepEqual(cacheMetrics(400, 20, 100), { hit: 20, coverage: 25 });
  assert.deepEqual(cacheMetrics(400, 0, 400), { hit: 0, coverage: 100 });
  assert.deepEqual(cacheMetrics(400, 0, 0), { hit: null, coverage: 0 });
});

test('unknown or inconsistent counters do not imply zero or perfect cache use', () => {
  for (const result of [cacheMetrics(0, 0, 0), cacheMetrics(100, 25), cacheMetrics(100, 25, 20),
    cacheMetrics(100, 25, 101), cacheMetrics(100, 0, NaN), cacheMetrics(100, -1, 100)]) {
    assert.deepEqual(result, { hit: null, coverage: null });
  }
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

test('period model costs keep only named, finite, positive entries', () => {
  const valid = { model: 'gemini-helium', cost_usd: 6.5 };
  assert.deepEqual(parsePeriodModelCosts({ daily: [valid], monthly: [] }), {
    daily: [valid], monthly: [],
  });
  const junk = [
    null, 'x', { model: '', cost_usd: 1 }, { model: 7, cost_usd: 1 }, { model: 'free', cost_usd: 0 },
    { model: 'negative', cost_usd: -1 }, { model: 'nan', cost_usd: Number.NaN },
    { model: 'inf', cost_usd: Number.POSITIVE_INFINITY }, { model: 'text', cost_usd: '1' },
  ];
  assert.deepEqual(parsePeriodModelCosts({ daily: junk, monthly: [...junk, valid] }), {
    daily: [], monthly: [valid],
  });
});

test('a malformed period model costs root is unknown, not empty', () => {
  for (const raw of [undefined, null, 'x', 3, [], {}, { daily: [] }, { daily: {}, monthly: [] }]) {
    assert.equal(parsePeriodModelCosts(raw), null, JSON.stringify(raw));
  }
});

test('model spend summary is null without paid models', () => {
  assert.equal(formatModelSpendSummary(undefined), null);
  assert.equal(formatModelSpendSummary(null), null);
  assert.equal(formatModelSpendSummary([]), null);
  assert.equal(formatModelSpendSummary([{ model: 'free', cost_usd: 0 }, { model: '', cost_usd: 2 }]), null);
});

test('model spend summary lists paid models by cost, then name', () => {
  assert.equal(formatModelSpendSummary([{ model: 'gemini-helium', cost_usd: 6.5 }]), 'gemini-helium: $6.50');
  assert.equal(
    formatModelSpendSummary([
      { model: 'b', cost_usd: 1 }, { model: 'c', cost_usd: 3 }, { model: 'a', cost_usd: 1 },
    ]),
    'c: $3.00 · a: $1.00 · b: $1.00',
  );
});

test('model spend summary folds everything past three into one entry', () => {
  const models = [
    { model: 'e', cost_usd: 0.002 }, { model: 'a', cost_usd: 3 }, { model: 'd', cost_usd: 0.003 },
    { model: 'c', cost_usd: 1 }, { model: 'b', cost_usd: 2 },
  ];
  assert.equal(
    formatModelSpendSummary(models),
    'a: $3.00 · b: $2.00 · c: $1.00 · +2 more ($0.0050)',
  );
  assert.equal(
    formatModelSpendSummary(models, '{amount} in {count} others'),
    'a: $3.00 · b: $2.00 · c: $1.00 · $0.0050 in 2 others',
  );
});

test('fallback pricing never guesses from a partial identity or a missing price', () => {
  const entry = { provider_ref: 'fixture.a', model: 'one', cost_usd: 0.5,
    input_tokens: 10, output_tokens: 20, cached_input_tokens: 5 };
  assert.equal(servingRouteCost([entry], 'fixture.a', 'one'), 0.5);
  assert.equal(servingRouteCost([entry], 'fixture.b', 'one'), null);
  assert.equal(servingRouteCost([entry], 'fixture.a', null), null);
  assert.equal(servingRouteCost(undefined, 'fixture.a', 'one'), null);
  assert.equal(servingRouteCost([{ ...entry, cost_usd: 0 }], 'fixture.a', 'one'), null);
});
