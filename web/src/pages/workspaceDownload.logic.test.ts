import assert from 'node:assert/strict';
import test from 'node:test';
import { workspaceBytes } from './workspaceBytes.ts';
import { workspaceDownload } from './workspaceDownload.ts';
import type { AgentWorkspaceFileRead } from '../lib/api';

function prepareDownload(file: AgentWorkspaceFileRead) {
  const bytes = workspaceBytes(file);
  return bytes && workspaceDownload(file.path, bytes);
}

function text(content: string, path = 'folder/report.pdf') {
  return { path, content, encoding: 'utf8' as const, is_text: true, size: Buffer.byteLength(content) };
}
function binary(raw: string, path = 'folder/report.pdf') {
  return { path, content: btoa(raw), encoding: 'base64' as const, is_text: false, size: raw.length };
}
const fixture = '%PDF-1.7\r\nstartxref\r\n123\r\n%%EOF\r\n';

test('PDF action accepts binary and all-ASCII files; keeps the original filename and exact bytes', async () => {
  for (const file of [binary('%PDF-2.0\n%\xff\x00\nstartxref\n10\n%%EOF', 'tasks/talk.PDF'), text(fixture)]) {
    const result = prepareDownload(file);
    assert.ok(result?.pdf);
    assert.equal(result.name, file.path.split('/').pop());
    assert.equal(result.blob.type, 'application/pdf');
    assert.deepEqual(Buffer.from(await result.blob.arrayBuffer()), Buffer.from(file.content, file.is_text ? 'utf8' : 'base64'));
  }
});

test('HTML, SVG, disguised or truncated files never get a PDF action', () => {
  for (const file of [text('<html>memo</html>'), text('<svg/>', 'chart.svg'), text(fixture, 'file.html'),
    text('note\n' + fixture), binary('%PDF-1.4\n...'), binary('%PDF-1.4\n%%EOF'), binary('PK\x03\x04', 'report.pptx')]) {
    const result = prepareDownload(file);
    assert.equal(result?.pdf, false);
    assert.equal(result?.blob.type, 'application/octet-stream');
  }
});

test('preserves an empty file and multi-byte UTF-8, BOM and original line endings', async () => {
  for (const content of ['', '\ufeffReport 📄\r\n']) {
    const result = prepareDownload(text(content, 'tasks/résumé.md'));
    assert.ok(result);
    assert.equal(result.name, 'résumé.md');
    assert.deepEqual(Buffer.from(await result.blob.arrayBuffer()), Buffer.from(content));
  }
});

test('rejects malformed base64, wrong byte count or inconsistent encoding before creating a download', () => {
  const file = binary('ab');
  for (const bad of [{...file, content:'####'}, {...file, content:'YR==', size:1}, {...file, size:3},
    {...file, is_text:true}, {...text('π'), size:1}, {...text('x'), content:'\ud800', size:3}, {...file, size:-1}, {...file, size:1.5}]) {
    assert.equal(prepareDownload(bad), null);
  }
});

test('honors the workspace cap and removes path and directional controls from suggested filenames', () => {
  const atLimit = text('x'.repeat(4 * 1024 * 1024), 'foo/bar\\a\u202e.txt');
  assert.equal(prepareDownload(atLimit)?.name, 'bar_a_.txt');
  assert.equal(prepareDownload(text(atLimit.content + 'x')), null);
});
