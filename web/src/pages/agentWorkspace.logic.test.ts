import assert from 'node:assert/strict';
import test from 'node:test';
import { conversation, visibleRoster, workspaceScope } from './agentWorkspace.logic.ts';

test('only enabled and distinct agents can mount a pane', () => {
  const ember = { alias: 'Ember', enabled: true };
  assert.deepEqual(visibleRoster([ember, { alias: 'Orbit', enabled: false }, ember]), ['Ember']);
  assert.deepEqual(visibleRoster([]), []);
});

test('different accounts and paired devices cannot resume one another’s chats', async () => {
  const session = { provider: 'oidc.main', principal_id: 'first', features: { operator_pages: true } };
  const scope = await workspaceScope(session, null);
  assert.notEqual(scope, await workspaceScope({ ...session, principal_id: 'second' }, null));
  assert.notEqual(scope, await workspaceScope({ ...session, provider: 'oidc.other' }, null));
  const paired = await workspaceScope(null, 'first-device');
  assert.notEqual(paired, await workspaceScope(null, 'second-device'));
  assert.ok(!paired?.includes('first-device'));
  assert.equal(await workspaceScope({ ...session, features: { operator_pages: false } }, null), null);
  assert.equal(await workspaceScope({ ...session, features: { operator_pages: true, core_sessions: true } }, null), null);
});

test('one pointer per account and alias, no socket reuse or writes to native tab pointers', () => {
  const values = new Map<string, string>();
  Object.defineProperty(globalThis, 'localStorage', {
    configurable: true,
    value: { getItem: (key: string) => values.get(key), setItem: (key: string, value: string) => values.set(key, value) },
  });
  try {
    let sequence = 0;
    const mint = () => String(++sequence);
    assert.equal(conversation('one', 'Ember', mint), conversation('one', 'Ember', mint));
    assert.notEqual(conversation('two', 'Ember', mint), conversation('one', 'Ember', mint));
    assert.notEqual(conversation('one', 'Orbit', mint), conversation('one', 'Ember', mint));
    assert.notEqual(conversation(null, 'Orbit', mint), conversation(null, 'Orbit', mint));
    assert.equal(values.size, 3);
    assert.ok([...values.keys()].every(key => key.startsWith('zeroclaw.workspace.')));
  } finally {
    Reflect.deleteProperty(globalThis, 'localStorage');
  }
});
