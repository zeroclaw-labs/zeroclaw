import { test } from 'node:test';
import assert from 'node:assert/strict';
import type { ChannelDetail } from '@/types/api';
import { healthBg, healthBorder, healthColor } from './dashboardHealth.logic.ts';

const ERROR_COLOR = 'var(--color-status-error)';

test('a channel type this build lacks is shown as neutral, not as an error', () => {
  const health: ChannelDetail['health'] = 'unavailable';
  assert.equal(healthColor(health), 'var(--pc-text-secondary)');
  assert.equal(healthBorder(health), 'var(--pc-border)');
  assert.equal(healthBg(health), 'var(--pc-bg-surface)');
});

test('the other channel health values keep their colours', () => {
  const expected: Array<[ChannelDetail['health'], string]> = [
    ['healthy', 'var(--color-status-success)'],
    ['degraded', 'var(--color-status-warning)'],
    ['down', ERROR_COLOR],
  ];
  for (const [health, color] of expected) {
    assert.equal(healthColor(health), color, health);
  }
});

test('component statuses still map as before', () => {
  assert.equal(healthColor('ok'), 'var(--color-status-success)');
  assert.equal(healthColor('error'), ERROR_COLOR);
});
