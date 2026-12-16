import assert from 'node:assert/strict';
import test from 'node:test';
import { createElement, act } from 'react';
import { Window } from 'happy-dom';
import { createJiti } from 'jiti';

test('unreadable aliases offer confirmed deletion without hiding healthy credentials', async () => {
  const dom = new Window();
  const keys = ['window', 'document', 'localStorage', 'IS_REACT_ACT_ENVIRONMENT', 'fetch'] as const;
  const previous = keys.map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const);
  Object.assign(globalThis, { window: dom, document: dom.document, localStorage: dom.localStorage, IS_REACT_ACT_ENVIRONMENT: true });
  dom.localStorage.setItem('zeroclaw_lang', 'en');
  const mutations: unknown[] = [];
  let unavailable = ['BROKEN'];
  let failRefresh = false;
  let encryptionEnabled = true;
  let healthy = true;
  globalThis.fetch = async (_input, init) => {
    if (init?.method === 'POST') {
      mutations.push(JSON.parse(String(init.body)));
      unavailable = [];
      if (JSON.parse(String(init.body)).name === 'HEALTHY'
        && JSON.parse(String(init.body)).operation === 'delete') healthy = false;
      return new Response(null, { status: 204 });
    }
    if (failRefresh) throw new Error('synthetic refresh failure');
    return Response.json({ encryption_enabled: encryptionEnabled, credentials: healthy ? [
      { name: 'HEALTHY', kind: 'api_key', origin: 'https://example.com', http_use_allowed: false, revision: 'revision-1' },
    ] : [], unavailable_credentials: unavailable });
  };
  const { createRoot } = await import('react-dom/client');
  const jiti = createJiti(import.meta.url, { jsx: { runtime: 'automatic' }, tsconfigPaths: true });
  const { default: HttpCredentials } = await jiti.import<typeof import('./HttpCredentials.tsx')>('./HttpCredentials.tsx');
  const container = document.createElement('div');
  document.body.append(container);
  const root = createRoot(container);
  try {
    await act(async () => { root.render(createElement(HttpCredentials, { kind: 'api_key' })); });
    assert.match(container.textContent ?? '', /HEALTHY/);
    const broken = Array.from(container.querySelectorAll('div')).find((el) => el.querySelector('p')?.textContent === 'BROKEN')!;
    assert.ok(broken);
    assert.equal(broken.querySelectorAll('button').length, 1);
    assert.match(broken.textContent ?? '', /cannot be read/);
    await act(async () => { broken.querySelector('button')!.click(); });
    assert.deepEqual(mutations, [], 'opening confirmation must not delete');
    const buttons = Array.from(container.querySelectorAll('button'));
    const deleteButtons = buttons.filter((button) => button.textContent === 'Delete');
    const confirm = deleteButtons[deleteButtons.length - 1]!;
    await act(async () => { confirm.click(); });
    assert.deepEqual(mutations, [{ name: 'BROKEN', operation: 'delete' }]);
    assert.doesNotMatch(container.textContent ?? '', /BROKEN/);
    assert.match(container.textContent ?? '', /HEALTHY/);
    failRefresh = true;
    const grant = Array.from(container.querySelectorAll('button')).find(button => button.textContent?.includes('Grant HTTP'));
    assert.ok(grant);
    await act(async () => { grant.click(); });
    assert.deepEqual(mutations[mutations.length - 1], { name: 'HEALTHY', operation: 'replace', permissions: { expected_revision: 'revision-1', http_use_allowed: true } });
    assert.match(container.textContent ?? '', /change was saved.*list could not be refreshed/i);

    failRefresh = false;
    encryptionEnabled = false;
    await act(async () => { root.unmount(); });
    const disabledEncryptionRoot = createRoot(container);
    try {
      await act(async () => { disabledEncryptionRoot.render(createElement(HttpCredentials, { kind: 'api_key' })); });
      const healthyRow = Array.from(container.querySelectorAll('div')).find(el => el.querySelector('p')?.textContent === 'HEALTHY')!;
      const rowButtons = Array.from(healthyRow.querySelectorAll('button'));
      assert.equal(rowButtons.find(button => button.textContent?.includes('Grant HTTP'))?.disabled, true);
      assert.equal(rowButtons.find(button => button.textContent === 'Replace')?.disabled, true);
      const remove = rowButtons.find(button => button.textContent === 'Delete')!;
      assert.equal(remove.disabled, false, 'deletion does not require encryption');
      const before = mutations.length;
      await act(async () => { remove.click(); });
      assert.equal(mutations.length, before, 'deletion still needs confirmation');
      const confirms = Array.from(container.querySelectorAll('button')).filter(button => button.textContent === 'Delete');
      await act(async () => { confirms[confirms.length - 1]!.click(); });
      assert.deepEqual(mutations[mutations.length - 1], { name: 'HEALTHY', operation: 'delete' });
      assert.doesNotMatch(container.textContent ?? '', /HEALTHY/);
    } finally {
      await act(async () => { disabledEncryptionRoot.unmount(); });
    }

  } finally {
    await act(async () => { root.unmount(); });
    await dom.happyDOM.close();
    for (const [key, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
  }
});
