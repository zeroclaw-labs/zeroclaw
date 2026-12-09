import assert from 'node:assert/strict';
import test from 'node:test';
import React, { act, createElement } from 'react';
import { createRoot } from 'react-dom/client';
import { createJiti } from 'jiti';
import { Window } from 'happy-dom';

for (const prefix of ['', '/zero/', '/team/zero']) {
  test(`Pairing and reload requests stay on the gateway mounted at ${prefix || '/'}`, async () => {
    const base = prefix.replace(/\/+$/, '');
    const dom = new Window({ url: `https://gateway.example${base}/pairing` });
    Object.assign(globalThis, {
      window: Object.assign(dom, { __ZEROCLAW_BASE__: prefix }),
      document: dom.document,
      localStorage: dom.localStorage,
      React,
      IS_REACT_ACT_ENVIRONMENT: true,
    });
    // Reload import-time basePath for each deployment while retaining React's
    // renderer identity. Exercise the actual component event handlers.
    const fresh = createJiti(import.meta.url, {
      moduleCache: false, fsCache: false, jsx: true, tsconfigPaths: true,
      nativeModules: ['react', 'react-dom', 'react-dom/client'],
    });
    const { default: Pairing } = await fresh.import<typeof import('./Pairing.tsx')>('./Pairing.tsx');
    const { default: Reload } = await fresh.import<typeof import('../components/sections/ReloadDaemonButton.tsx')>(
      '../components/sections/ReloadDaemonButton.tsx',
    );
    dom.localStorage.setItem('zeroclaw_token', 'fixture-token');
    const calls: { url: string; method: string; headers: Headers; cache?: RequestCache }[] = [];
    const originalFetch = globalThis.fetch;
    globalThis.fetch = async (input, init) => {
      const url = String(input);
      const method = init?.method ?? 'GET';
      calls.push({ url, method, headers: new Headers(init?.headers), cache: init?.cache });
      if (url === `${base}/api/devices` && method === 'GET') {
        return Response.json({ devices: [{
          id: 'fixture-device', name: 'Fixture browser', device_type: 'browser',
          paired_at: '2026-01-01T00:00:00Z', last_seen: null, ip_address: null,
        }] });
      }
      if (url === `${base}/pair/code`) return Response.json({ pairing_code: null });
      if (url === `${base}/api/pairing/initiate` && method === 'POST') {
        return Response.json({ pairing_code: '123456' });
      }
      if (url === `${base}/api/devices/fixture-device` && method === 'DELETE') return Response.json({});
      if (url === `${base}/admin/reload` && method === 'POST') return Response.json({});
      if (url === `${base}/health`) return Response.json({ require_pairing: true });
      return Response.json({ error: 'wrong fixture route' }, { status: 404 });
    };
    const container = document.createElement('div');
    document.body.append(container);
    const root = createRoot(container);
    function button(label: string) {
      const found = [...container.querySelectorAll('button')].find((el) => el.textContent?.trim() === label);
      assert.ok(found, `missing button: ${label}`);
      return found;
    }
    try {
      await act(async () => { root.render(createElement(Pairing)); });
      assert.match(container.textContent ?? '', /Fixture browser/);
      assert.deepEqual(calls.filter((c) => c.url.endsWith('/api/devices')).map((c) => c.url), [`${base}/api/devices`]);
      await act(async () => { button('Pair New Device').click(); });
      assert.match(container.textContent ?? '', /123456/);
      const actions = container.querySelector<HTMLButtonElement>('button[aria-label="Actions"]');
      assert.ok(actions);
      await act(async () => { actions.click(); });
      await act(async () => { button('Revoke').click(); });
      assert.doesNotMatch(container.textContent ?? '', /Fixture browser/);
      for (const [method, url] of [
        ['POST', `${base}/api/pairing/initiate`],
        ['DELETE', `${base}/api/devices/fixture-device`],
      ]) {
        const call = calls.find((c) => c.method === method && c.url === url);
        assert.ok(call, `${method} ${url}`);
        assert.equal(call.headers.get('Authorization'), 'Bearer fixture-token');
      }

      await act(async () => { root.render(createElement(Reload, { timeoutMs: 1500 })); });
      await act(async () => { button('Reload daemon').click(); });
      await act(async () => { button('Reload').click(); });
      await act(async () => { await new Promise((resolve) => setTimeout(resolve, 600)); });
      assert.ok(calls.some((c) => c.method === 'POST' && c.url === `${base}/admin/reload`));
      assert.deepEqual(calls.filter((c) => c.cache === 'no-store').map((c) => c.url), [`${base}/health`]);
      // Let the component's success-state timer settle before unmounting.
      await act(async () => { await new Promise((resolve) => setTimeout(resolve, 1550)); });
      assert.ok(button('Reload daemon'));
    } finally {
      await act(async () => { root.unmount(); });
      container.remove();
      globalThis.fetch = originalFetch;
      await dom.happyDOM.close();
    }
  });
}
