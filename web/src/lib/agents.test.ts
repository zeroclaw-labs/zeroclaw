import assert from 'node:assert/strict';
import test, { type TestContext } from 'node:test';

process.env.TZ = 'America/Los_Angeles';
Object.assign(globalThis, { window: {} });

const { loadAgentSummaries, memoryBackendDisplay } = await import('./agents.ts');
const { formatUsd } = await import('./format.ts');

function mockDashboard(t: TestContext, {
  tracking = true,
  globalTracking = true,
  costUnavailable = false,
  configUnavailable = false,
} = {}) {
  const requests: URL[] = [];
  const ledger = [
    { alias: 'active', at: '2026-11-30T23:59:59.999Z', usd: 7 },
    { alias: 'active', at: '2026-12-01T00:00:00.000Z', usd: 2 },
    { alias: 'active', at: '2027-01-01T00:00:00.000Z', usd: 3 },
    { alias: 'unused', at: '2026-11-30T12:00:00.000Z', usd: 4 },
  ];
  t.mock.timers.enable({ apis: ['Date'], now: new Date('2026-12-01T00:30:00Z') });
  t.mock.method(globalThis, 'fetch', async (input: string) => {
    const url = new URL(input, 'https://dashboard.test');
    const { pathname, searchParams } = url;
    if (pathname === '/api/config/map-keys') {
      return Response.json({ keys: searchParams.get('path') === 'agents' ? ['active', 'unused'] : [] });
    }
    if (pathname === '/api/config/list') {
      if (searchParams.get('prefix') === 'cost' && configUnavailable) {
        return Response.json({ error: 'config unavailable' }, { status: 500 });
      }
      const entries = searchParams.get('prefix') === 'cost'
        ? [
          { path: 'cost.enabled', value: String(globalTracking), populated: true },
          { path: 'cost.track_per_agent', value: String(tracking), populated: true },
        ]
        : [];
      return Response.json({ entries });
    }
    if (pathname === '/api/sessions' || pathname === '/api/memory') {
      return Response.json([]);
    }
    assert.equal(pathname, '/api/cost');
    requests.push(url);
    if (costUnavailable) return Response.json({ error: 'cost unavailable' }, { status: 500 });
    const from = searchParams.get('from');
    const to = searchParams.get('to');
    const byAgent: Record<string, { cost_usd: number }> = {};
    if (tracking && globalTracking) {
      for (const row of ledger) {
        if ((from && row.at < from) || (to && row.at >= to)) continue;
        (byAgent[row.alias] ??= { cost_usd: 0 }).cost_usd += row.usd;
      }
    }
    return Response.json({ cost: { by_agent: byAgent } });
  });
  return requests;
}

test('agent spend uses the current UTC month and shows zero for an unused agent', async (t) => {
  const requests = mockDashboard(t);
  const agents = await loadAgentSummaries();

  assert.deepEqual(requests.map(({ searchParams }) => Object.fromEntries(searchParams)), [{
    from: '2026-12-01T00:00:00.000Z',
    to: '2027-01-01T00:00:00.000Z',
  }]);
  assert.deepEqual(agents.map((agent) => agent.monthCostUsd), [2, 0]);
  assert.deepEqual(agents.map((agent) => formatUsd(agent.monthCostUsd)), ['$2.00', '$0.00']);
});

test('agent spend is unavailable when per-agent tracking is disabled', async (t) => {
  mockDashboard(t, { tracking: false });
  assert.deepEqual((await loadAgentSummaries()).map((agent) => agent.monthCostUsd), [null, null]);
});

test('agent spend is unavailable when all cost tracking is disabled', async (t) => {
  mockDashboard(t, { globalTracking: false });
  assert.deepEqual((await loadAgentSummaries()).map((agent) => agent.monthCostUsd), [null, null]);
});

test('an unavailable cost response does not show zero spend', async (t) => {
  mockDashboard(t, { costUnavailable: true });
  assert.deepEqual((await loadAgentSummaries()).map((agent) => agent.monthCostUsd), [null, null]);
});

test('agent spend keeps recorded amounts when the tracking configuration is unavailable', async (t) => {
  mockDashboard(t, { configUnavailable: true });
  assert.deepEqual((await loadAgentSummaries()).map((agent) => agent.monthCostUsd), [2, null]);
});

test('memory backend label marks inherited and inert backends', () => {
  assert.deepEqual(memoryBackendDisplay('sqlite', 'postgres.default', 'inherited'), {
    state: 'inherit',
    selector: 'sqlite',
    owns: false,
    effective: 'postgres',
    label: 'postgres (inherited)',
  });
  assert.deepEqual(memoryBackendDisplay(' qdrant ', 'postgres.work', 'inherited'), {
    state: 'inert',
    selector: 'qdrant',
    owns: false,
    effective: 'postgres',
    label: 'postgres (inherited)',
  });
});

test('Hindsight resolves to the installation backend without a Markdown fallback', () => {
  assert.equal(memoryBackendDisplay('hindsight', 'hindsight', 'inherited').effective, 'hindsight');
  assert.equal(memoryBackendDisplay('none', 'hindsight', 'inherited').effective, 'none');
});

test('memory backend label keeps the markdown and none overrides', () => {
  for (const selector of ['markdown', 'none', ' Markdown ']) {
    const normalized = selector.trim().toLowerCase();
    assert.deepEqual(memoryBackendDisplay(selector, 'postgres.default', 'inherited'), {
      state: 'override',
      selector: normalized,
      owns: true,
      effective: normalized,
      label: normalized,
    });
  }
});

test('memory backend label shows only the inherited marker when the value is unknown', () => {
  assert.deepEqual(memoryBackendDisplay('', '', 'inherited'), {
    state: 'unknown',
    selector: null,
    owns: false,
    effective: null,
    label: 'inherited',
  });
  assert.deepEqual(memoryBackendDisplay('sqlite', '', 'inherited'), {
    state: 'unknown',
    selector: 'sqlite',
    owns: false,
    effective: null,
    label: 'inherited',
  });
});

test('memory backend label names a removed install-wide backend like the daemon does', () => {
  assert.deepEqual(memoryBackendDisplay('sqlite', 'lucid.default', 'inherited'), {
    state: 'inherit',
    selector: 'sqlite',
    owns: false,
    effective: 'lucid',
    label: 'lucid (inherited)',
  });
});

test('memory backend label mirrors the daemon fallback for an unknown install-wide kind', () => {
  assert.deepEqual(memoryBackendDisplay('sqlite', 'custom.default', 'inherited'), {
    state: 'inherit',
    selector: 'sqlite',
    owns: false,
    effective: 'markdown',
    label: 'markdown (inherited)',
  });
});

test('memory backend label treats every inert selector as inherited', () => {
  for (const selector of ['postgres', 'qdrant']) {
    assert.deepEqual(memoryBackendDisplay(selector, 'postgres.default', 'inherited'), {
      state: 'inert',
      selector,
      owns: false,
      effective: 'postgres',
      label: 'postgres (inherited)',
    });
  }
});

test('memory backend label treats unset and sqlite selectors as inherited', () => {
  for (const selector of ['', 'sqlite']) {
    assert.deepEqual(memoryBackendDisplay(selector, 'postgres.default', 'inherited'), {
      state: 'inherit',
      selector: selector || null,
      owns: false,
      effective: 'postgres',
      label: 'postgres (inherited)',
    });
  }
});

test('memory backend label prefers unknown over an inert selector', () => {
  assert.deepEqual(memoryBackendDisplay('qdrant', '', 'inherited'), {
    state: 'unknown',
    selector: 'qdrant',
    owns: false,
    effective: null,
    label: 'inherited',
  });
});

test('memory backend label keeps overrides without an install-wide backend', () => {
  assert.deepEqual(memoryBackendDisplay('markdown', '', 'inherited'), {
    state: 'override',
    selector: 'markdown',
    owns: true,
    effective: 'markdown',
    label: 'markdown',
  });
  assert.deepEqual(memoryBackendDisplay('none', 'custom.default', 'inherited'), {
    state: 'override',
    selector: 'none',
    owns: true,
    effective: 'none',
    label: 'none',
  });
});
