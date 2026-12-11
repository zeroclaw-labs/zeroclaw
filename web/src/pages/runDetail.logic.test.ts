import assert from 'node:assert/strict';
import test, { type TestContext } from 'node:test';
import { Window } from 'happy-dom';
import { createJiti } from 'jiti';
import { act, createElement } from 'react';
import { MemoryRouter, Route, Routes, useNavigate, type NavigateFunction } from 'react-router-dom';
import type { RunOverlay, Sop, SopCancelResult, SopGraph } from '../lib/sops';

const dom = new Window({ url: 'http://localhost/' });
Object.assign(globalThis, {
  window: dom,
  document: dom.document,
  IS_REACT_ACT_ENVIRONMENT: true,
});

// test:logic auto-discovers this file. Jiti loads the dashboard's TSX and aliases.
const jiti = createJiti(import.meta.url, { jsx: { runtime: 'automatic' }, tsconfigPaths: true });
const { default: RunDetail } = await jiti.import<typeof import('./RunDetail')>('./RunDetail.tsx');
const { CANONICAL_LAYOUT_GEOMETRY } = await jiti.import<typeof import('../lib/sops')>('../lib/sops.ts');
const { createRoot } = await import('react-dom/client');

const runA = '/runs/sop-a/run-1';
const runB = '/runs/sop-b/run-2';
const runAApi = '/api/sops/sop-a/runs/run-1';
const runBApi = '/api/sops/sop-b/runs/run-2';
const stopError = 'Failed to stop run. Retry.';
const refreshError = 'Stop accepted, but the latest run state could not be refreshed.';

function graph(name: string): SopGraph {
  return {
    nodes: [{ step: 1, title: `Process ${name}`, kind: 'step', inputs: [], outputs: [] }],
    wires: [],
    diagnostics: [],
    layout: {
      columns: 1, rows: 1, geometry: CANONICAL_LAYOUT_GEOMETRY,
      positions: [{ step: 1, col: 0, row: 0 }],
    },
  };
}

function sop(name: string): Sop {
  return {
    name, description: '', version: '1.0.0', priority: 'normal', execution_mode: 'supervised',
    cooldown_secs: 0, max_concurrent: 1, deterministic: false,
    triggers: [], steps: [{
      number: 1, title: `Process ${name}`, body: '', requires_confirmation: false,
      suggested_tools: [], kind: name === 'sop-a' ? 'checkpoint' : 'execute',
    }],
  };
}

function overlay(
  name: string,
  id: string,
  status: RunOverlay['status'] = 'waiting_approval',
  step = id === 'run-1' ? 1 : 2,
): RunOverlay {
  return {
    run_id: id, sop_name: name, status, current_step: step, total_steps: 3,
    waiting: status === 'waiting_approval', paused: false, nodes: [],
  };
}

function acceptedStop(): SopCancelResult {
  return {
    sop_name: 'sop-a', run_id: 'run-1', status: 'cancel_requested', already_terminal: false,
    run: {
      sop_name: 'sop-a', run_id: 'run-1', status: 'cancel_requested',
      current_step: 1, total_steps: 3, active: true, trigger_source: 'manual',
      started_at: '2026-01-01T00:00:00Z', completed_at: null,
    },
  };
}

function setup(context: TestContext) {
  const pending = new Map<string, Promise<Response>>();
  const settleOnCleanup: Array<() => void> = [];
  const fetch = context.mock.method(globalThis, 'fetch', async (input: string, options?: RequestInit) => {
    const { pathname } = new URL(input, dom.location.href);
    const key = `${options?.method ?? 'GET'} ${pathname}`;
    const response = pending.get(key);
    if (response) {
      pending.delete(key);
      return response;
    }
    if (pathname === '/api/logs') return Response.json({ events: [], at_end: true });
    if (pathname === '/api/sops/graph-legend') {
      return Response.json({ flow_roles: [], pin_classes: [], run_states: [] });
    }
    const [, , , name, resource, id] = pathname.split('/');
    if (name && key.startsWith('GET ')) {
      if (resource === 'graph') return Response.json(graph(name));
      if (resource === 'full') return Response.json(sop(name));
      if (id && pathname.endsWith('/overlay')) return Response.json(overlay(name, id));
    }
    throw new Error(`Unexpected request ${key}`);
  });
  const setInterval = context.mock.method(window, 'setInterval', () => 1);
  context.mock.method(window, 'clearInterval', () => {});
  const container = document.createElement('div');
  document.body.appendChild(container);
  const root = createRoot(container);
  let navigate: NavigateFunction;

  function DetailRoute() {
    navigate = useNavigate();
    return createElement(RunDetail);
  }

  let mounted = false;
  async function unmount() {
    if (mounted) await act(async () => root.unmount());
    mounted = false;
    container.remove();
  }
  context.after(async () => {
    await unmount();
    // Clear the API client's in-flight GET cache even when an assertion fails.
    await act(async () => { settleOnCleanup.forEach((settle) => settle()); });
  });

  function button(label: string) {
    return Array.from(container.querySelectorAll('button')).find((item) => item.textContent === label);
  }

  return {
    async mount() {
      mounted = true;
      await act(async () => root.render(
        createElement(MemoryRouter, { initialEntries: [runA] },
          createElement(Routes, null,
            createElement(Route, { path: '/runs/:sop/:runId', element: createElement(DetailRoute) }),
          ),
        ),
      ));
    },
    unmount,
    async go(path: string) {
      await act(async () => { navigate(path); });
    },
    defer(path: string, method = 'GET') {
      let resolve!: (response: Response) => void;
      const promise = new Promise<Response>((finish) => { resolve = finish; });
      settleOnCleanup.push(() => resolve(Response.json({}, { status: 500 })));
      const key = `${method} ${path}`;
      pending.set(key, promise);
      return {
        requested: () => !pending.has(key),
        async respond(body: unknown, status = 200) {
          await act(async () => resolve(Response.json(body, { status })));
        },
      };
    },
    async pollOverlay() {
      const poll = setInterval.mock.calls.find(({ arguments: args }) => args[1] === 2000)?.arguments[0];
      assert.ok(typeof poll === 'function');
      await act(async () => { poll(); });
    },
    button,
    async click(label: string) {
      const target = button(label);
      assert.ok(target, `expected ${label} button`);
      await act(async () => target.click());
    },
    text: () => container.textContent ?? '',
    graphText: () => Array.from(container.querySelectorAll('svg text')).map((node) => node.textContent).join(' '),
    requestBody(path: string) {
      const lastCall = fetch.mock.calls.reverse().find(({ arguments: args }) => args[0] === path);
      return lastCall?.arguments[1]?.body;
    },
  };
}

test.after(async () => { await dom.happyDOM.close(); });

test('navigation clears SOP and overlay errors while the next run loads', async (context) => {
  const page = setup(context);
  const oldGraph = page.defer('/api/sops/sop-a/graph');
  const oldOverlay = page.defer(`${runAApi}/overlay`);
  await page.mount();
  await oldGraph.respond({ error: 'SOP A graph failed' }, 500);
  await oldOverlay.respond({ error: 'run 1 overlay failed' }, 500);
  assert.match(page.text(), /SOP A graph failed/);

  const newGraph = page.defer('/api/sops/sop-b/graph');
  const newOverlay = page.defer(`${runBApi}/overlay`);
  await page.go(runB);
  assert.doesNotMatch(page.text(), /SOP A graph failed|run 1 overlay failed/);
  assert.equal(page.graphText(), '');

  await newGraph.respond(graph('sop-b'));
  await newOverlay.respond(overlay('sop-b', 'run-2', 'running'));
  assert.match(page.graphText(), /Process sop-b/);
  assert.match(page.text(), /runningStep 2\/3/);
  assert.doesNotMatch(page.text(), /SOP A graph failed|run 1 overlay failed/);
});

test('navigation drops the old graph, SOP metadata and controls before new responses arrive', async (context) => {
  const page = setup(context);
  await page.mount();
  assert.match(page.graphText(), /Process sop-a/);
  assert.match(page.graphText(), /checkpoint/i);
  const rejectedDecision = page.defer(`${runAApi}/decide`, 'POST');
  await page.click('Deny');
  await rejectedDecision.respond({ error: 'run 1 decision rejected' }, 409);
  assert.match(page.text(), /run 1 decision rejected/);

  const newSop = page.defer('/api/sops/sop-b/full');
  const newOverlay = page.defer(`${runBApi}/overlay`);
  await page.go(runB);
  assert.equal(page.graphText(), '');
  assert.equal(page.button('Approve'), undefined);
  assert.equal(page.button('Stop'), undefined);

  await newSop.respond(sop('sop-b'));
  await newOverlay.respond(overlay('sop-b', 'run-2', 'running'));
  assert.match(page.graphText(), /Process sop-b/);
  assert.doesNotMatch(page.graphText(), /checkpoint/i);
  assert.doesNotMatch(page.text(), /run 1 decision rejected/);
});

for (const status of [200, 409]) {
  test(`late decision HTTP ${status} leaves the next run's overlay and pending decision intact`, async (context) => {
    const page = setup(context);
    await page.mount();
    const oldDecision = page.defer(`${runAApi}/decide`, 'POST');
    await page.click('Approve');
    assert.ok(oldDecision.requested());
    assert.equal(page.button('Approve')?.disabled, true);

    await page.go(runB);
    const enabledOnArrival = page.button('Approve')?.disabled === false;
    const currentDecision = page.defer(`${runBApi}/decide`, 'POST');
    await page.click('Deny');
    await oldDecision.respond(status === 200
      ? overlay('sop-a', 'run-1')
      : { error: 'run 1 decision failed' }, status);

    assert.match(page.text(), /waiting approvalStep 2\/3/);
    assert.doesNotMatch(page.text(), /run 1 decision failed/);
    assert.equal(page.button('Approve')?.disabled, true);
    assert.equal(enabledOnArrival, true);
    assert.ok(currentDecision.requested());
    await currentDecision.respond(overlay('sop-b', 'run-2', 'failed'));
    assert.match(page.text(), /failedStep 2\/3/);
  });
}

for (const status of [202, 500]) {
  test(`late Stop HTTP ${status} leaves the next run's overlay and pending Stop intact`, async (context) => {
    const page = setup(context);
    await page.mount();
    const oldStop = page.defer(`${runAApi}/cancel`, 'POST');
    await page.click('Stop');
    assert.ok(oldStop.requested());

    await page.go(runB);
    const enabledOnArrival = page.button('Stop')?.disabled === false;
    const currentStop = page.defer(`${runBApi}/cancel`, 'POST');
    await page.click('Stop');
    const oldRefresh = page.defer(`${runAApi}/overlay`);
    await oldStop.respond(status === 202 ? acceptedStop() : { error: 'run 1 Stop failed' }, status);

    assert.match(page.text(), /waiting approvalStep 2\/3/);
    assert.ok(!page.text().includes(stopError));
    assert.equal(page.button('Stop')?.disabled, true);
    assert.equal(enabledOnArrival, true);
    assert.ok(currentStop.requested());
    assert.equal(oldRefresh.requested(), false);
  });
}

for (const status of [200, 500]) {
  test(`late Stop refresh HTTP ${status} is ignored after navigating`, async (context) => {
    const page = setup(context);
    await page.mount();
    const stop = page.defer(`${runAApi}/cancel`, 'POST');
    const refresh = page.defer(`${runAApi}/overlay`);
    await page.click('Stop');
    await stop.respond(acceptedStop(), 202);
    assert.ok(refresh.requested());
    assert.match(page.text(), /stoppingStep 1\/3/);

    await page.go(runB);
    await refresh.respond(status === 200
      ? overlay('sop-a', 'run-1', 'cancelled')
      : { error: 'run 1 refresh failed' }, status);
    assert.match(page.text(), /waiting approvalStep 2\/3/);
    assert.ok(!page.text().includes(refreshError));
    assert.equal(page.button('Stop')?.disabled, false);
  });
}

test('a late decision is ignored when returning to the same run', async (context) => {
  const page = setup(context);
  await page.mount();
  const decision = page.defer(`${runAApi}/decide`, 'POST');
  await page.click('Approve');
  await page.go('/runs/sop-a/run-2');
  const enabledForRun2 = page.button('Approve')?.disabled === false;
  assert.match(page.graphText(), /Process sop-a/);
  await page.go(runA);
  await decision.respond({ error: 'previous visit failed' }, 409);
  assert.doesNotMatch(page.text(), /previous visit failed/);
  assert.equal(enabledForRun2, true);
  assert.equal(page.button('Approve')?.disabled, false);
});

test('accepted Stop skips the overlay refresh after unmount', async (context) => {
  const page = setup(context);
  await page.mount();
  const stop = page.defer(`${runAApi}/cancel`, 'POST');
  await page.click('Stop');
  await page.unmount();
  const refresh = page.defer(`${runAApi}/overlay`);
  await stop.respond(acceptedStop(), 202);
  assert.equal(refresh.requested(), false);
});

for (const [label, decision, nextStatus] of [
  ['Approve', 'approve', 'running'],
  ['Deny', { deny: {} }, 'failed'],
] as const) {
  test(`${label} on the same run clears an earlier decision error and applies the new overlay`, async (context) => {
    const page = setup(context);
    await page.mount();
    const path = `${runAApi}/decide`;
    const failure = page.defer(path, 'POST');
    await page.click(label);
    await failure.respond({ error: 'decision failed' }, 409);
    assert.match(page.text(), /decision failed/);
    assert.equal(page.button(label)?.disabled, false);

    const retry = page.defer(path, 'POST');
    await page.click(label);
    assert.equal(page.requestBody(path), JSON.stringify(decision));
    assert.doesNotMatch(page.text(), /decision failed/);
    await retry.respond(overlay('sop-a', 'run-1', nextStatus, 2));
    assert.match(page.text(), new RegExp(`${nextStatus}Step 2/3`));
    assert.equal(page.button(label), undefined);
  });
}

test('same-run Stop clears its error and preserves the progress received during the request', async (context) => {
  const page = setup(context);
  await page.mount();
  context.mock.method(console, 'error', () => {});
  const failure = page.defer(`${runAApi}/cancel`, 'POST');
  await page.click('Stop');
  await failure.respond({ error: 'Stop failed' }, 500);
  assert.ok(page.text().includes(stopError));
  assert.equal(page.button('Stop')?.disabled, false);

  const stop = page.defer(`${runAApi}/cancel`, 'POST');
  await page.click('Stop');
  assert.ok(!page.text().includes(stopError));
  const latestPoll = page.defer(`${runAApi}/overlay`);
  await page.pollOverlay();
  await latestPoll.respond(overlay('sop-a', 'run-1', 'running', 2));

  const refresh = page.defer(`${runAApi}/overlay`);
  await stop.respond(acceptedStop(), 202);
  assert.ok(refresh.requested());
  assert.match(page.text(), /stoppingStep 2\/3/);
  assert.equal(page.button('Stopping…')?.disabled, true);
  await refresh.respond(overlay('sop-a', 'run-1', 'cancelled', 2));
  assert.match(page.text(), /cancelledStep 2\/3/);
  assert.equal(page.button('Stop'), undefined);
});
