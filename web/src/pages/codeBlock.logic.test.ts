import assert from 'node:assert/strict';
import test from 'node:test';
import { createElement } from 'react';

import { codeTextFromChildren } from './codeBlock.logic.ts';

test('extracts fenced code text without the trailing newline', () => {
  const code = createElement('code', { className: 'language-ts' }, 'const x = 1;\n');
  assert.equal(codeTextFromChildren(code), 'const x = 1;');
});

test('preserves indentation and inner line breaks', () => {
  const code = createElement('code', null, 'if (ok) {\n  run();\n}\n');
  assert.equal(codeTextFromChildren(code), 'if (ok) {\n  run();\n}');
});

test('joins nested highlighted fragments in order', () => {
  const code = createElement(
    'code',
    null,
    createElement('span', null, 'echo '),
    createElement('span', null, '"hi"'),
    '\n',
  );
  assert.equal(codeTextFromChildren(code), 'echo "hi"');
});

test('returns empty text for empty or non-text children', () => {
  assert.equal(codeTextFromChildren(null), '');
  assert.equal(codeTextFromChildren(createElement('code', null)), '');
});
