import test from 'node:test';
import assert from 'node:assert/strict';
import { GRACE_MS, updateGate } from './updateGate.js';

test('an update locks the app at once when no session is open', () => {
  assert.equal(updateGate({ foundAt: 1000, sessionCount: 0, now: 1000 }), 'locked');
});

test('open sessions get time to finish, and then the app locks', () => {
  assert.equal(updateGate({ foundAt: 1000, sessionCount: 2, now: 1000 + GRACE_MS - 1 }), 'grace');
  assert.equal(updateGate({ foundAt: 1000, sessionCount: 2, now: 1000 + GRACE_MS }), 'locked');
});

test('without an update the app stays open, and a locked app stays locked', () => {
  assert.equal(updateGate({ foundAt: null, sessionCount: 0, now: 5 }), 'open');
  assert.equal(updateGate({ foundAt: 1000, sessionCount: 1, locked: true, now: 1001 }), 'locked');
});
