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
const { MemoryRouter } = await import('react-router-dom');
const { default: ReloadBanner } = await import('./ReloadBanner.tsx');

test('reload warning can be expanded, cancelled and dismissed; a fresh warning reappears', async () => {
  const host = document.createElement('div');
  document.body.append(host);
  const root = createRoot(host);
  const savedFetch = globalThis.fetch;
  const path = 'risk_profiles.default.auto_approve';
  let drift = true;
  let pending = false;
  let posts = 0;
  globalThis.fetch = async (url, init) => {
    if (init?.method === 'POST') posts++;
    if (url === '/api/config/reload-status') return Response.json({ pending_reload: pending });
    if (url === '/api/config/drift') {
      return Response.json({ drifted: drift ? [{ path, drifted: true }] : [] });
    }
    throw new Error(`Unexpected fixture request: ${url}`);
  };
  const poll = () => act(async () => { dom.document.dispatchEvent(new dom.Event('visibilitychange')); });
  const click = (selector: string) => act(async () => {
    const button = host.querySelector<HTMLButtonElement>(selector);
    assert.ok(button, selector);
    button.click();
  });
  try {
    await act(async () => { root.render(createElement(MemoryRouter, null, createElement(ReloadBanner))); });
    const toggle = host.querySelector('button[aria-expanded]');
    assert.ok(toggle);
    assert.equal(toggle.getAttribute('aria-expanded'), 'false');
    await click('button[aria-expanded]');
    assert.equal(toggle.getAttribute('aria-expanded'), 'true');
    const details = document.getElementById(toggle.getAttribute('aria-controls')!);
    assert.ok(details?.textContent?.includes(path));
    await poll();
    assert.equal(toggle.getAttribute('aria-expanded'), 'true');
    await click('button[aria-expanded]');
    assert.equal(toggle.getAttribute('aria-expanded'), 'false');
    // Opening the dialog expands the details. test:reload-resize checks actual viewport changes.
    await click('button[aria-haspopup="dialog"]');
    assert.equal(toggle.getAttribute('aria-expanded'), 'true');
    assert.ok(host.querySelector('dialog[open]'));
    await click('dialog button[aria-label]');
    assert.equal(host.querySelector('dialog'), null);
    assert.equal(document.activeElement, host.querySelector('button[aria-haspopup=dialog]'));
    await click('button[aria-haspopup="dialog"]');
    await act(async () => {
      const dialog = host.querySelector<HTMLDialogElement>('dialog[open]')!;
      dialog.close();
      dialog.dispatchEvent(new dom.Event('close') as unknown as Event);
    });
    assert.equal(host.querySelector('dialog'), null);
    await click('button[aria-haspopup="dialog"]');
    assert.ok(host.querySelector('dialog[open]'));
    await click('dialog button.btn-secondary');
    assert.equal(host.querySelector('dialog'), null);
    await click('button.reload-dismiss');
    assert.equal(host.childElementCount, 0);
    await poll();
    assert.equal(host.childElementCount, 0);
    drift = false;
    await poll();
    drift = true;
    await poll();
    assert.ok(host.querySelector('button[aria-expanded="false"]'));
    drift = false;
    pending = true;
    await poll();
    assert.ok(host.querySelector('button[aria-haspopup="dialog"]'));
    assert.ok(!host.textContent?.includes(path));
    assert.equal(posts, 0);
  } finally {
    await act(async () => { root.unmount(); });
    host.remove();
    globalThis.fetch = savedFetch;
  }
});
