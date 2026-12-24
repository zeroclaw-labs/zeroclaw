import assert from 'node:assert/strict';
import test from 'node:test';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import { Window } from 'happy-dom';
import { createJiti } from 'jiti';
import type { PendingAsk } from '../lib/askResponse.logic.ts';

test('ask banner renders the question literally and offers choices or a free-form reply', async () => {
  const previousWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  Object.defineProperty(globalThis, 'window', {
    configurable: true,
    value: { __ZEROCLAW_BASE__: '' },
  });
  const dom = new Window();
  try {
    const jiti = createJiti(import.meta.url, {
      fsCache: false, moduleCache: false, tsconfigPaths: true,
      jsx: { runtime: 'automatic' },
    });
    const { default: AskBanner } = await jiti.import<typeof import('./AskBanner.tsx')>('./AskBanner.tsx');
    const question = 'Deploy <img src="https://example.invalid/x" onerror="alert(1)"> **now**?';
    const choiceAsk: PendingAsk = {
      requestId: 'ask-choice',
      question,
      choices: ['Yes', 'No'],
      timeoutSecs: 30,
      receivedAt: Date.now(),
    };
    dom.document.body.innerHTML = renderToStaticMarkup(createElement(AskBanner, {
      pending: choiceAsk, onRespond: () => {},
    }));
    const rendered = dom.document.querySelector('#ask-banner-question');
    assert.equal(rendered?.textContent, question);
    assert.equal(rendered?.children.length, 0);
    assert.equal(dom.document.querySelectorAll('img, script, a').length, 0);
    const choiceButtons = [...dom.document.querySelectorAll('button')].map((button) => button.textContent);
    assert.ok(choiceButtons.some((label) => label?.includes('Yes')));
    assert.ok(choiceButtons.some((label) => label?.includes('No')));
    assert.equal(dom.document.querySelector('textarea'), null);

    const freeAsk: PendingAsk = {
      requestId: 'ask-free',
      question: 'What should I call this?',
      choices: [],
      timeoutSecs: 60,
      receivedAt: Date.now(),
    };
    dom.document.body.innerHTML = renderToStaticMarkup(createElement(AskBanner, {
      pending: freeAsk, onRespond: () => {},
    }));
    assert.ok(dom.document.querySelector('textarea'));
    assert.equal(dom.document.querySelector('#ask-banner-question')?.textContent, freeAsk.question);
  } finally {
    await dom.happyDOM.close();
    if (previousWindow) {
      Object.defineProperty(globalThis, 'window', previousWindow);
    } else {
      delete (globalThis as { window?: unknown }).window;
    }
  }
});
