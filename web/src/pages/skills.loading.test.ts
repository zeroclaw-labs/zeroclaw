import assert from 'node:assert/strict';
import test from 'node:test';
import React, { act, createElement } from 'react';
import { Window } from 'happy-dom';

const dom = new Window({ url: 'http://localhost/' });
Object.assign(globalThis, {
  window: dom,
  document: dom.document,
  React,
  IS_REACT_ACT_ENVIRONMENT: true,
});
const { createRoot } = await import('react-dom/client');
const { default: Skills } = await import('./Skills.tsx');

function skillsResponse(alias: string) {
  return Response.json({
    skills: [{ name: `${alias}-skill`, description: '', origin: 'workspace' }],
    dropped: [{ name: `${alias}-skipped`, origin: 'workspace', reason: 'fixture' }],
  });
}

for (const status of [200, 503]) {
  test(`a pending Skills reload returning ${status} cannot replace the newly selected agent`, async () => {
    let finishReload!: (response: Response) => void;
    const oldReload = new Promise<Response>((resolve) => { finishReload = resolve; });
    let apricotRequests = 0;
    const originalFetch = globalThis.fetch;
    globalThis.fetch = async (input) => {
      switch (input) {
        case '/api/config/agent-options':
          return Response.json({ agents: ['apricot', 'birch'] });
        case '/api/agents/apricot/skills':
          return ++apricotRequests === 1 ? skillsResponse('apricot') : oldReload;
        case '/api/agents/birch/skills':
          return skillsResponse('birch');
        default:
          throw new Error(`Unexpected fixture request ${input}`);
      }
    };

    const container = document.createElement('div');
    document.body.append(container);
    const root = createRoot(container);
    try {
      await act(async () => { root.render(createElement(Skills)); });
      assert.equal(container.querySelector('h3')?.textContent, 'apricot-skill');
      const reload = container.querySelector('button');
      assert.ok(reload);
      await act(async () => { reload.click(); });
      assert.equal(apricotRequests, 2);

      const select = container.querySelector('select');
      assert.ok(select);
      await act(async () => {
        select.value = 'birch';
        select.dispatchEvent(new dom.Event('change', { bubbles: true }) as unknown as Event);
      });
      assert.equal(container.querySelector('h3')?.textContent, 'birch-skill');

      await act(async () => {
        finishReload(status === 200
          ? skillsResponse('old-apricot')
          : Response.json({ error: 'stale reload error' }, { status }));
      });
      assert.equal(container.querySelector('select')?.value, 'birch');
      assert.equal(container.querySelector('h3')?.textContent, 'birch-skill');
      assert.match(container.textContent ?? '', /birch-skipped/);
      assert.doesNotMatch(container.textContent ?? '', /old-apricot-skipped|stale reload error/);
    } finally {
      await act(async () => {
        root.unmount();
        finishReload(skillsResponse('old-apricot'));
      });
      container.remove();
      globalThis.fetch = originalFetch;
    }
  });
}
