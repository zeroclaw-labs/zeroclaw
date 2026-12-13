import assert from 'node:assert/strict';
import test from 'node:test';
import { workspaceFileFromHash, workspaceFilePath } from './workspaceFileLink.ts';

test('workspace links need no extension and decode each URL destination once', () => {
  for (const file of ['tasks/demo/upgrade-status', 'README.md', 'logs/2026-12-13T03:20:26.log', 'reports/a+b & #1?.txt', 'muistiinpanot/kesä 100%', 'literal%20']) {
    assert.equal(workspaceFilePath(`./${encodeURI(file).replace('#', '%23').replace('?', '%3F')}`), file);
    assert.equal(workspaceFilePath(encodeURIComponent(file)), file);
  }
});

test('only plain relative file paths qualify for a workspace preview', () => {
  for (const href of [
    '', '.', './', '#note', '?q=hello', 'report?raw', 'notes#here', 'dir/', 'dir//file',
    '/agent/other', '//example.org/a', 'https://example.org', 'mailto:a@example.org', 'file:///tmp/a',
    '../other', './C:/report', 'file%3Apath', 'https%3A%2F%2Fexample.org', 'a/%2e%2e/b', '%2Fetc', 'C%3A%5Creport', 'a\\b', 'a%00b', 'bad%2',
  ]) assert.equal(workspaceFilePath(href), null, href);
});

test('only a trailing gateway notice is separate from the encoded file name', () => {
  const notice = '#zeroclaw-signed-in=12345678-abcd-4abc-8123-123456789abc';
  assert.equal(workspaceFileFromHash(`#file=notes${notice}`), 'notes');
  assert.equal(workspaceFileFromHash(`#file=notes${encodeURIComponent(notice)}`), `notes${notice}`);
  assert.equal(workspaceFileFromHash(`#file=%2e%2e%2Fother${notice}`), null);
  assert.equal(workspaceFileFromHash('#file=notes#extra'), null);
  assert.equal(workspaceFileFromHash('#file=notes#zeroclaw-signed-in=bad'), null);
  assert.equal(workspaceFilePath(`notes${notice}`), null);
});
