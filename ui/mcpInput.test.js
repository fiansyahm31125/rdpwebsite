import test from 'node:test';
import assert from 'node:assert/strict';
import { captureSize, charKeysym, collectSecrets, holdsSecret, parseKeys, toRemotePoint } from './mcpInput.js';

test('key combinations map to scancodes and keysyms', () => {
  assert.deepEqual(parseKeys('Ctrl+Shift+Esc').map(k => k.scancode), [0x1d, 0x2a, 0x01]);
  assert.deepEqual(parseKeys('win+r').map(k => k.scancode), [0xe05b, 0x13]);
  assert.deepEqual(parseKeys('alt+f4').map(k => k.keysym), [0xffe9, 0xffc1]);
  assert.deepEqual(['f1', 'f10', 'f11', 'f12'].map(n => parseKeys(n)[0].scancode), [0x3b, 0x44, 0x57, 0x58]);
  assert.deepEqual(['0', 'p', 'l', 'm'].map(n => parseKeys(n)[0].scancode), [0x0b, 0x19, 0x26, 0x32]);
  assert.equal(parseKeys('ctrl+entah'), null);
  assert.equal(parseKeys(''), null);
});

test('typed characters map to keysyms', () => {
  assert.deepEqual(['A', '\n', 'é', '€'].map(charKeysym), [0x41, 0xff0d, 0xe9, 0x010020ac]);
});

test('agent coordinates follow the scaled picture', () => {
  assert.deepEqual(captureSize(1280, 720), { width: 1280, height: 720 });
  assert.deepEqual(captureSize(3136, 1764), { width: 1568, height: 882 });
  assert.deepEqual(toRemotePoint(784, 441, { width: 3136, height: 1764 }), { x: 1568, y: 882 });
  assert.deepEqual(toRemotePoint(1280, 720, { width: 1280, height: 720 }), { x: 1279, y: 719 });
  assert.equal(toRemotePoint(1281, 5, { width: 1280, height: 720 }), null);
  assert.equal(toRemotePoint(NaN, 5, { width: 1280, height: 720 }), null);
});

test('credentials are recognised in clipboard text', () => {
  const secrets = collectSecrets([
    { savedPassword: 'Rahasia-1', privateKey: 'KEY\r\nBODY' },
    { password: 'abc', name: 'PC Kantor' },
  ]);
  assert.ok(holdsSecret('Rahasia-1', secrets));
  assert.ok(holdsSecret('user / Rahasia-1\n', secrets));
  assert.ok(holdsSecret('KEY\nBODY', secrets));
  assert.ok(holdsSecret('abc', secrets));
  assert.ok(!holdsSecret('abcdef', secrets));
  assert.ok(!holdsSecret('PC Kantor', secrets));
  assert.ok(!holdsSecret('', secrets));
});
