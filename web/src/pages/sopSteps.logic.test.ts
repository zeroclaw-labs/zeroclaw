import assert from 'node:assert/strict';
import test from 'node:test';

import { blankStep } from './sopSteps.logic.ts';

test('a new draft starts at one and appends consecutive steps', () => {
  const first = blankStep([]);
  assert.equal(first.number, 1);
  assert.equal(blankStep([first]).number, 2);
});

test('adding a step after removing the middle step keeps the remaining numbers unique', () => {
  const first = blankStep([]);
  const second = blankStep([first]);
  const third = blankStep([first, second]);
  const remaining = [first, third];

  const added = blankStep(remaining);
  assert.deepEqual([...remaining, added].map((step) => step.number), [1, 3, 4]);
});

test('a reordered draft can have its highest step number first', () => {
  const first = blankStep([]);
  const moved = { ...first, number: 5 };
  assert.equal(blankStep([moved, first]).number, 6);
});
