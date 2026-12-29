import assert from 'node:assert/strict';
import test, { afterEach } from 'node:test';
import React, { createElement } from 'react';
import { act, create, type ReactTestInstance, type ReactTestRenderer } from 'react-test-renderer';
import type { AgentSummary } from '../lib/agents.ts';

// The memory backend chip in the agent drawer, read from the rendered link a
// person sees: its text and its hover title. These cover the two drawer states
// the Lucid retirement changes. An install-wide `lucid` is shown by name, the
// way the daemon reports a backend its factory refuses. A per-agent `lucid`
// selector is no longer a selectable backend, so it is not shown as an inert
// selector.

// The drawer's focus trap reads `document.activeElement` and listens on
// `window`; it loads with these in place.
Object.assign(globalThis, {
  window: Object.assign(new EventTarget(), {
    location: { protocol: 'https:', host: 'zc.example', hostname: 'zc.example', port: '', pathname: '/', search: '' },
  }),
  document: Object.assign(new EventTarget(), { activeElement: null }),
  React,
});
(globalThis as typeof globalThis & { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const { default: AgentDrawer } = await import('./AgentDrawer.tsx');
const { MemoryRouter } = await import('react-router-dom');
const { entityConfigPath } = await import('../lib/entityLinks.ts');

function agent(memoryBackend: string, defaultMemoryBackend: string): AgentSummary {
  return {
    alias: 'ops',
    enabled: true,
    modelProvider: '',
    channels: [],
    riskProfile: '',
    runtimeProfile: '',
    memoryBackend,
    defaultMemoryBackend,
    skillBundles: [],
    knowledgeBundles: [],
    mcpBundles: [],
    cronJobs: [],
    peerGroups: [],
    sessionCount: 0,
    lastActivity: null,
    monthCostUsd: null,
    memoryCount: 0,
  };
}

let renderer: ReactTestRenderer | null = null;

afterEach(async () => {
  await act(async () => {
    renderer?.unmount();
  });
  renderer = null;
});

async function renderDrawer(summary: AgentSummary): Promise<ReactTestRenderer> {
  await act(async () => {
    renderer = create(
      createElement(
        MemoryRouter,
        null,
        createElement(AgentDrawer, {
          agent: summary,
          onClose: () => {},
          onToggle: () => {},
          toggling: false,
        }),
      ),
    );
  });
  assert.ok(renderer);
  return renderer;
}

function text(node: ReactTestInstance): string {
  return node.children.map((c) => (typeof c === 'string' ? c : text(c))).join('');
}

// The chip is the drawer's one link into the memory config section.
function memoryChip(r: ReactTestRenderer): { label: string; title: string } {
  const href = entityConfigPath('memory-backend', '');
  const links = r.root.findAll((n) => n.type === 'a' && n.props.href === href);
  assert.equal(links.length, 1, `expected one memory backend link to ${href}`);
  const [link] = links;
  assert.ok(link);
  return { label: text(link).trim(), title: String(link.props.title) };
}

const INHERITS = 'No per-agent override. Inherits the install-wide memory backend from [memory]:';

test('the drawer names an install-wide lucid backend, as the daemon reports it', async () => {
  const r = await renderDrawer(agent('sqlite', 'lucid.default'));

  assert.deepEqual(memoryChip(r), {
    label: 'lucid (inherited)',
    title: `${INHERITS} lucid`,
  });
});

test('the drawer does not show a per-agent lucid selector as inert', async () => {
  // Control: a selector that is still inert gets the inert title, so the
  // drawer can show that state and the lucid check below is meaningful.
  const inert = await renderDrawer(agent('qdrant', 'postgres.default'));
  assert.deepEqual(memoryChip(inert), {
    label: 'postgres (inherited)',
    title: 'Selected qdrant does not override [memory].backend. Using postgres.',
  });
  await act(async () => {
    inert.unmount();
  });
  renderer = null;

  const lucid = await renderDrawer(agent('lucid', 'postgres.default'));
  assert.deepEqual(memoryChip(lucid), {
    label: 'postgres (inherited)',
    title: `${INHERITS} postgres`,
  });
});
