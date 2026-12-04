import assert from 'node:assert/strict';
import test from 'node:test';

import { splitUrlPrompt } from './chatUrlPrompt.logic.ts';

test('a q parameter is the prompt, decoded as a browser search entry encodes it', () => {
  // Browsers fill a search entry's %s with `+` for spaces; a hand-written link
  // may use %20.
  assert.deepEqual(splitUrlPrompt('?q=what+changed+in+0.9%3F'), {
    prompt: 'what changed in 0.9?',
    search: '',
  });
  assert.equal(splitUrlPrompt('?q=two%20words').prompt, 'two words');
});

test('the prompt is kept as written, line breaks and leading slash included', () => {
  assert.equal(splitUrlPrompt('?q=line+one%0Aline+two').prompt, 'line one\nline two');
  assert.equal(splitUrlPrompt('?q=%2Fhelp').prompt, '/help');
});

test('taking the prompt leaves every other parameter in the query string', () => {
  assert.deepEqual(splitUrlPrompt('?tab=memories&q=hello&sort=asc'), {
    prompt: 'hello',
    search: '?tab=memories&sort=asc',
  });
});

test('a URL without q is returned untouched', () => {
  assert.deepEqual(splitUrlPrompt(''), { prompt: null, search: '' });
  assert.deepEqual(splitUrlPrompt('?tab=memories'), { prompt: null, search: '?tab=memories' });
});

test('a blank q is no prompt, and is still dropped from the URL', () => {
  assert.deepEqual(splitUrlPrompt('?q='), { prompt: null, search: '' });
  assert.deepEqual(splitUrlPrompt('?q=+%20&tab=memories'), { prompt: null, search: '?tab=memories' });
});

test('a repeated q takes the first value and drops them all', () => {
  assert.deepEqual(splitUrlPrompt('?q=first&q=second'), { prompt: 'first', search: '' });
});
