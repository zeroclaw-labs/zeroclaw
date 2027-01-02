import assert from 'node:assert/strict';
import test from 'node:test';

import { createToolCatalogStore, settleToolCatalogResult } from './toolCatalog.logic.ts';
import type { CliTool, ToolSpec } from '../types/api.ts';

const agentTool: ToolSpec = {
  name: 'shell',
  description: 'Run a shell command',
  parameters: {},
};

const cliTool: CliTool = {
  name: 'git',
  path: '/usr/bin/git',
  version: '2.51.0',
  category: 'vcs',
};

test('catalog settling preserves CLI tools and warns when agent tools fail', () => {
  const result = settleToolCatalogResult(
    { status: 'rejected', reason: new Error('agent catalog unavailable') },
    { status: 'fulfilled', value: [cliTool] },
  );

  assert.deepEqual(result.entries.map((entry) => [entry.name, entry.group]), [['git', 'cli']]);
  assert.deepEqual(result.warnings, [
    { source: 'agent', message: 'agent catalog unavailable' },
  ]);
});

test('catalog settling preserves agent tools and warns when CLI tools fail', () => {
  const result = settleToolCatalogResult(
    { status: 'fulfilled', value: [agentTool] },
    { status: 'rejected', reason: 'CLI catalog unavailable' },
  );

  assert.deepEqual(result.entries.map((entry) => [entry.name, entry.group]), [
    ['shell', 'agent'],
  ]);
  assert.deepEqual(result.warnings, [{ source: 'cli', message: 'CLI catalog unavailable' }]);
});

test('catalog settling still fails when both sources fail', () => {
  assert.throws(
    () =>
      settleToolCatalogResult(
        { status: 'rejected', reason: new Error('agent catalog unavailable') },
        { status: 'rejected', reason: 'CLI catalog unavailable' },
      ),
    /agent catalog unavailable; CLI catalog unavailable/,
  );
});

test('invalidate clears cached entries and forces a fresh fetch', async () => {
  let agentCalls = 0;
  let currentTools: ToolSpec[] = [agentTool];
  const store = createToolCatalogStore({
    fetchTools: async () => {
      agentCalls += 1;
      return currentTools;
    },
    fetchCliTools: async () => [cliTool],
  });

  const first = await store.loadResult();
  assert.equal(agentCalls, 1);
  assert.deepEqual(first.entries.map((e) => e.name), ['shell', 'git']);
  assert.ok(store.peek() !== null);

  // Subsequent load uses cache without hitting fetcher.
  await store.loadResult();
  assert.equal(agentCalls, 1);

  // Invalidate simulates daemon reload with newly discovered MCP tool.
  currentTools = [
    agentTool,
    { name: 'kb__query', description: 'Query knowledge base', parameters: {} },
  ];
  store.invalidate();
  assert.equal(store.peek(), null);

  const second = await store.loadResult();
  assert.equal(agentCalls, 2);
  assert.deepEqual(second.entries.map((e) => e.name), ['shell', 'kb__query', 'git']);
});

test('subscribe notifies listeners on invalidate and honors unsubscribe', () => {
  const store = createToolCatalogStore({
    fetchTools: async () => [],
    fetchCliTools: async () => [],
  });

  let notifications = 0;
  const unsubscribe = store.subscribe(() => {
    notifications += 1;
  });

  store.invalidate();
  assert.equal(notifications, 1);

  unsubscribe();
  store.invalidate();
  assert.equal(notifications, 1);
});

test('pre-invalidation in-flight fetch does not repopulate stale cache', async () => {
  let resolveStale!: (tools: ToolSpec[]) => void;
  let callCount = 0;
  const store = createToolCatalogStore({
    fetchTools: () => {
      callCount += 1;
      if (callCount === 1) {
        return new Promise<ToolSpec[]>((resolve) => {
          resolveStale = resolve;
        });
      }
      return Promise.resolve([
        agentTool,
        { name: 'kb__query', description: 'Query knowledge base', parameters: {} },
      ]);
    },
    fetchCliTools: async () => [],
  });

  const stalePromise = store.loadResult();
  store.invalidate();

  // Resolve the pre-reload request after invalidation; cache must stay empty.
  resolveStale([agentTool]);
  await stalePromise;
  assert.equal(store.peek(), null);

  const fresh = await store.loadResult();
  assert.deepEqual(fresh.entries.map((e) => e.name), ['shell', 'kb__query']);
  assert.deepEqual(store.peek()?.map((e) => e.name), ['shell', 'kb__query']);
});

test('invalidate runs onInvalidate hook before notifying subscribers', () => {
  const order: string[] = [];
  const store = createToolCatalogStore(
    {
      fetchTools: async () => [],
      fetchCliTools: async () => [],
    },
    {
      onInvalidate: () => order.push('onInvalidate'),
    },
  );
  store.subscribe(() => order.push('subscriber'));
  store.invalidate();
  assert.deepEqual(order, ['onInvalidate', 'subscriber']);
});

test('loadResult retries transient 503 gateway-is-starting responses within bound', async () => {
  let calls = 0;
  const store = createToolCatalogStore(
    {
      fetchTools: async () => {
        calls += 1;
        if (calls <= 2) {
          const err = Object.assign(new Error('[STARTING] gateway is starting'), { status: 503 });
          throw err;
        }
        return [agentTool];
      },
      fetchCliTools: async () => [cliTool],
    },
    {
      startupRetryAttempts: 3,
      startupRetryDelayMs: 0,
    },
  );

  const result = await store.loadResult();
  assert.equal(calls, 3);
  assert.deepEqual(result.warnings, []);
  assert.deepEqual(result.entries.map((e) => e.name), ['shell', 'git']);
  assert.ok(store.peek() !== null);
});
