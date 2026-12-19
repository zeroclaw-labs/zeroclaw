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
  let revision = 'revision-1';
  let revisionCounter = 1;
  let allowed = false;
  let conflict: 'plain' | 'structured' | undefined;
  let environmentControlled = false;
  globalThis.fetch = async (_input, init) => {
    if (init?.method === 'POST') {
      mutations.push(JSON.parse(String(init.body)));
      if (environmentControlled) return Response.json({ error: 'environment override' }, { status: 423 });
      if (conflict) {
        revision = `revision-${++revisionCounter}`;
        const body = conflict === 'structured'
          ? { code: 'config_changed_externally', message: 'synthetic conflict' }
          : { error: 'synthetic conflict' };
        conflict = undefined;
        return Response.json(body, { status: 409 });
      }
      unavailable = [];
      const mutation = JSON.parse(String(init.body));
      if (mutation.permissions) allowed = mutation.permissions.http_use_allowed;
      if (JSON.parse(String(init.body)).name === 'HEALTHY'
        && JSON.parse(String(init.body)).operation === 'delete') healthy = false;
      return new Response(null, { status: 204 });
    }
    if (failRefresh) throw new Error('synthetic refresh failure');
    return Response.json({ encryption_enabled: encryptionEnabled, credentials: healthy ? [
      { name: 'HEALTHY', kind: 'api_key', origin: 'https://example.com', http_use_allowed: allowed, revision },
    ] : [], unavailable_credentials: unavailable });
  };
  const { createRoot } = await import('react-dom/client');
  const jiti = createJiti(import.meta.url, { jsx: { runtime: 'automatic' }, tsconfigPaths: true });
  const { default: HttpCredentials } = await jiti.import<typeof import('./HttpCredentials.tsx')>('./HttpCredentials.tsx');
  const container = document.createElement('div');
  document.body.append(container);
  let root = createRoot(container);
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
    for (const response of ['plain', 'structured'] as const) {
      conflict = response;
      const before: number = mutations.length;
      const targetAllowed: boolean = !allowed;
      const staleRevision: string = revision;
      const toggle = () => Array.from(container.querySelectorAll('button')).find(button => button.textContent?.includes(allowed ? 'Revoke HTTP' : 'Grant HTTP'))!;
      await act(async () => { toggle().click(); });
      assert.equal(mutations.length, before + 1, 'a conflict must not retry the mutation automatically');
      assert.deepEqual(mutations[mutations.length - 1], { name: 'HEALTHY', operation: 'replace', permissions: { expected_revision: staleRevision, http_use_allowed: targetAllowed } });
      assert.notEqual(revision, staleRevision, 'both grant and revoke must observe a changed revision');
      if (response === 'structured') {
        assert.match(container.textContent ?? '', /alias changed in the saved configuration.*Reload the daemon.*No credential change was saved/);
        assert.doesNotMatch(container.textContent ?? '', /HEALTHY/);
        await act(async () => { root.unmount(); });
        root = createRoot(container);
        await act(async () => { root.render(createElement(HttpCredentials, { kind: 'api_key' })); });
      } else {
        assert.match(container.textContent ?? '', /configuration changed.*review the current permissions/i);
      }
      await act(async () => { toggle().click(); });
      assert.deepEqual(mutations[mutations.length - 1], { name: 'HEALTHY', operation: 'replace', permissions: { expected_revision: revision, http_use_allowed: targetAllowed } });
    }
    environmentControlled = true;
    const beforeLocked = mutations.length;
    const revokeControlled = Array.from(container.querySelectorAll('button')).find(button => button.textContent?.includes(allowed ? 'Revoke HTTP' : 'Grant HTTP'))!;
    const priorAllowed = allowed;
    await act(async () => { revokeControlled.click(); });
    assert.equal(mutations.length, beforeLocked + 1, 'locked aliases must not be retried');
    assert.equal(allowed, priorAllowed);
    assert.match(container.textContent ?? '', /daemon environment.*ZEROCLAW_http_request__scoped_credentials__.*not saved/);
    assert.doesNotMatch(container.querySelector('[role="status"]')?.textContent ?? '', /successfully/i);
    environmentControlled = false;
    // A conflict whose refresh fails must also discard the stale catalog.
    failRefresh = true;
    conflict = 'plain';
    const grant = Array.from(container.querySelectorAll('button')).find(button => button.textContent?.includes('Grant HTTP'));
    assert.ok(grant);
    await act(async () => { grant.click(); });
    assert.match(container.textContent ?? '', /Could not load HTTP credentials/);
    assert.doesNotMatch(container.textContent ?? '', /HEALTHY/);

    failRefresh = false;
    await act(async () => { root.unmount(); });
    root = createRoot(container);
    await act(async () => { root.render(createElement(HttpCredentials, { kind: 'api_key' })); });
    failRefresh = true;
    const saveThenFailRefresh = Array.from(container.querySelectorAll('button')).find(button => button.textContent?.includes('Grant HTTP'))!;
    await act(async () => { saveThenFailRefresh.click(); });
    assert.match(container.textContent ?? '', /change was saved.*list could not be refreshed/i);
    assert.doesNotMatch(container.textContent ?? '', /HEALTHY/);

    failRefresh = false;
    allowed = false;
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

test('usage permissions explain an environment-controlled revoke without reporting success', async () => {
  const dom = new Window();
  const keys = ['window', 'document', 'localStorage', 'FormData', 'IS_REACT_ACT_ENVIRONMENT', 'fetch'] as const;
  const previous = keys.map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const);
  Object.assign(globalThis, { window: dom, document: dom.document, localStorage: dom.localStorage, FormData: dom.FormData, IS_REACT_ACT_ENVIRONMENT: true });
  dom.localStorage.setItem('zeroclaw_lang', 'en');
  const mutations: unknown[] = [];
  let externalChange = false;
  globalThis.fetch = async (_input, init) => {
    if (init?.method === 'POST') {
      mutations.push(JSON.parse(String(init.body)));
      return externalChange
        ? Response.json({ code: 'config_changed_externally', message: 'synthetic disk rotation' }, { status: 409 })
        : Response.json({ error: 'environment override' }, { status: 423 });
    }
    return Response.json({ encryption_enabled: true, credentials: [{ name: 'CONTROLLED', kind: 'api_key', origin: 'https://example.com', http_use_allowed: true, revision: 'revision-1' }] });
  };
  const { createRoot } = await import('react-dom/client');
  const jiti = createJiti(import.meta.url, { jsx: { runtime: 'automatic' }, tsconfigPaths: true });
  const { default: CredentialPermissions } = await jiti.import<typeof import('./CredentialPermissions.tsx')>('./CredentialPermissions.tsx');
  const container = document.createElement('div');
  document.body.append(container);
  const root = createRoot(container);
  try {
    await act(async () => { root.render(createElement(CredentialPermissions)); });
    const checkbox = container.querySelector<HTMLInputElement>('input[name="http"]')!;
    assert.equal(checkbox.checked, true);
    checkbox.checked = false;
    await act(async () => { container.querySelector('form')!.dispatchEvent(new dom.Event('submit', { bubbles: true, cancelable: true }) as unknown as Event); });
    assert.deepEqual(mutations, [{ name: 'CONTROLLED', operation: 'replace', permissions: { http_use_allowed: false, expected_revision: 'revision-1' } }]);
    assert.match(container.querySelector('[role="status"]')?.textContent ?? '', /daemon environment.*ZEROCLAW_http_request__scoped_credentials__.*not saved/);
    assert.equal(mutations.length, 1, 'a locked revoke must not be retried');
    externalChange = true;
    await act(async () => { container.querySelector('form')!.dispatchEvent(new dom.Event('submit', { bubbles: true, cancelable: true }) as unknown as Event); });
    assert.equal(mutations.length, 2);
    assert.equal(container.querySelector('form'), null, 'externally stale rows must be discarded');
    assert.match(container.querySelector('[role="status"]')?.textContent ?? '', /alias changed in the saved configuration.*Reload the daemon.*No credential change was saved/);
  } finally {
    await act(async () => { root.unmount(); });
    await dom.happyDOM.close();
    for (const [key, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
  }
});
