import test from 'node:test';
import assert from 'node:assert/strict';
import { AFTER_INPUT_DELAYS_MS, fitWithin, needsSnapshot, reconnectDelayMs } from './cdpFrames.js';

test('a screenshot is only needed when no frame arrived after the input', () => {
  assert.equal(needsSnapshot(100, 200), true);
  assert.equal(needsSnapshot(250, 200), false);
  assert.ok(AFTER_INPUT_DELAYS_MS.every((ms, i) => i === 0 || ms > AFTER_INPUT_DELAYS_MS[i - 1]));
});

test('fitWithin shrinks large screenshots and never enlarges small ones', () => {
  assert.deepEqual(fitWithin(2732, 1536, 1600, 1080), { width: 1600, height: 900 });
  assert.deepEqual(fitWithin(800, 600, 1600, 1080), { width: 800, height: 600 });
});

test('reconnecting starts fast, slows down and stays bounded', () => {
  const delays = [0, 1, 2, 3, 4, 50].map(reconnectDelayMs);
  assert.ok(delays[0] < 500);
  assert.deepEqual(delays, [...delays].sort((a, b) => a - b));
  assert.equal(delays.at(-1), 5000);
});
