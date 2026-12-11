import assert from 'node:assert/strict';
import test from 'node:test';

import {
  awaitsExplicitSend,
  holdForExplicitSend,
  readChatUrl,
  releaseExplicitSend,
  splitUrlPrompt,
} from './chatUrlPrompt.logic.ts';

test('a fresh chat link carries a new-conversation request and a prompt', () => {
  assert.deepEqual(readChatUrl('/agent/ops/new', '?q=hello&keep=one&keep=two'), {
    fresh: true,
    prompt: 'hello',
    pathname: '/agent/ops',
    search: '?keep=one&keep=two',
  });
});

test('a fresh chat link works without a prompt or with a blank q parameter', () => {
  for (const search of ['?mode=list', '?mode=list&q=+']) {
    assert.deepEqual(readChatUrl('/AGENT/ops/NEW/', search), {
      fresh: true,
      prompt: null,
      pathname: '/AGENT/ops',
      search: '?mode=list',
    });
  }
});

test('q on the ordinary chat route asks to fill the current conversation', () => {
  assert.deepEqual(readChatUrl('/agent/new', '?q=hello'), {
    fresh: false,
    prompt: 'hello',
    pathname: '/agent/new',
    search: '',
  });
  assert.equal(readChatUrl('/agent/ops', '?mode=list'), null);
  assert.equal(readChatUrl('/agent/ops/new/workspace', ''), null);
});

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

test("a link's prompt is held while its conversation's box contains it", () => {
  holdForExplicitSend('agent-chat.main.a', 'from the link');
  assert.equal(awaitsExplicitSend('agent-chat.main.a', 'from the link'), true);
  assert.equal(awaitsExplicitSend('agent-chat.main.a', 'from the link and my words'), true);
  assert.equal(awaitsExplicitSend('agent-chat.main.b', 'from the link'), false, 'another conversation is not held');

  // Deleted or rewritten, the text is the operator's own; back in the box
  // (undo, a late draft write), it is held again.
  assert.equal(awaitsExplicitSend('agent-chat.main.a', ''), false);
  assert.equal(awaitsExplicitSend('agent-chat.main.a', 'my own question'), false);
  assert.equal(awaitsExplicitSend('agent-chat.main.a', 'from the link [IMAGE:photo.png]'), true);

  // A send in another conversation leaves this hold alone.
  releaseExplicitSend('agent-chat.main.b', 'from the link');
  assert.equal(awaitsExplicitSend('agent-chat.main.a', 'from the link'), true);

  // Only a send that carries a prompt releases it: a message without it,
  // such as dictation sent after the box was cleared, leaves it held.
  holdForExplicitSend('agent-chat.main.a', 'second link');
  releaseExplicitSend('agent-chat.main.a', 'fresh words');
  assert.equal(awaitsExplicitSend('agent-chat.main.a', 'from the link'), true);
  releaseExplicitSend('agent-chat.main.a', 'from the link, edited');
  assert.equal(awaitsExplicitSend('agent-chat.main.a', 'from the link'), false);
  assert.equal(awaitsExplicitSend('agent-chat.main.a', 'second link'), true);
  releaseExplicitSend('agent-chat.main.a', 'second link');
  assert.equal(awaitsExplicitSend('agent-chat.main.a', 'second link'), false);
});

test('line breaks in the prompt are the ones a textarea reports', () => {
  // A browser's textarea gives LF line breaks once edited, so a CRLF or CR
  // prompt would stop matching the box it was put in.
  assert.equal(splitUrlPrompt('?q=line+one%0D%0Aline+two%0Dline+three').prompt, 'line one\nline two\nline three');
});

test('a prompt is held without its outer whitespace', () => {
  holdForExplicitSend('agent-chat.main.c', ' meeting notes ');
  assert.equal(awaitsExplicitSend('agent-chat.main.c', 'meeting notes for Monday'), true);
  releaseExplicitSend('agent-chat.main.c', 'meeting notes for Monday');
  assert.equal(awaitsExplicitSend('agent-chat.main.c', 'meeting notes'), false);
});
