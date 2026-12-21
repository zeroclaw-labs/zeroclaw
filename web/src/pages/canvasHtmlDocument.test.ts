import assert from 'node:assert/strict';
import test from 'node:test';
import { canvasHtmlDocument } from './canvasHtmlDocument.ts';

test('canvasHtmlDocument installs CSP first without stripping literal tags or body attributes', () => {
  const sample =
    '<!doctype html><html lang="en"><head><style>.report{color:rgb(12,34,56)}</style></head><body class="report" onload="init()"><textarea><body>example</body></textarea></body></html>';
  const doc = canvasHtmlDocument(sample);

  assert.ok(
    doc.startsWith('<!DOCTYPE html><html><head><meta http-equiv="Content-Security-Policy"'),
    'CSP meta must be emitted first in application-controlled head',
  );
  assert.ok(doc.includes("connect-src 'none'"), 'connect-src must be locked down');
  assert.ok(doc.includes("form-action 'none'"), 'form-action must be locked down');
  assert.ok(
    doc.includes('<textarea><body>example</body></textarea>'),
    'literal tag text inside textarea must survive untouched',
  );
  assert.ok(
    doc.includes('<body class="report" onload="init()">'),
    'body attributes must survive untouched',
  );
});
