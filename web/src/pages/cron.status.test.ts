import assert from 'node:assert/strict';
import test from 'node:test';
import React, { act, createElement } from 'react';
import { Window } from 'happy-dom';

const dom = new Window({ url: 'http://localhost/' });
Object.assign(globalThis, {
  window: dom,
  document: dom.document,
  localStorage: dom.localStorage,
  React,
  IS_REACT_ACT_ENVIRONMENT: true,
});
const { createRoot } = await import('react-dom/client');
const { default: Cron } = await import('./Cron.tsx');

const statuses = [
  ['skipped_precondition', 'Skipped by precondition', 'text-pc-text-muted'],
  ['precondition_failed', 'Precondition failed', 'text-status-error'],
] as const;

test('cron job list and run history distinguish a quiet skip from a failed hook', async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = async (input) => {
    switch (input) {
      case '/api/cron':
        return Response.json(statuses.map(([status]) => ({
          id: status,
          job_type: 'shell',
          schedule: { kind: 'every', every_ms: 60_000 },
          enabled: true,
          last_status: status,
        })));
      case '/api/cron/settings':
        return Response.json({ enabled: true, catch_up_on_startup: true });
      case '/api/quickstart/state':
        return Response.json({ agents: [] });
      default: {
        const status = statuses.find(([value]) => input === `/api/cron/${value}/runs?limit=20`)?.[0];
        assert.ok(status, `unexpected request: ${input}`);
        return Response.json([{ id: 1, status }]);
      }
    }
  };

  const container = document.createElement('div');
  document.body.append(container);
  const root = createRoot(container);
  try {
    await act(async () => { root.render(createElement(Cron)); });
    const toggles = Array.from(container.querySelectorAll<HTMLButtonElement>('button[aria-expanded]'));
    assert.equal(toggles.length, statuses.length);
    for (const [index, [, label, tone]] of statuses.entries()) {
      const toggle = toggles[index]!;
      const jobRow = toggle.closest('tr');
      assert.ok(jobRow);
      await act(async () => { toggle.click(); });
      const historyRow = jobRow.nextElementSibling;
      assert.ok(historyRow);
      for (const row of [jobRow, historyRow]) {
        const status = Array.from(row.querySelectorAll('span')).find((span) => span.textContent?.trim() === label);
        assert.ok(status, `${label} must appear in both views`);
        const icon = status.querySelector('svg');
        assert.ok(icon, `${label} must have an icon`);
        assert.ok(icon.classList.contains(tone), `${label} must use ${tone}`);
        assert.equal(icon.getAttribute('aria-hidden'), 'true');
      }
      await act(async () => { toggle.click(); });
    }
  } finally {
    await act(async () => { root.unmount(); });
    container.remove();
    globalThis.fetch = originalFetch;
  }
});
