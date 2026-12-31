import test from 'node:test';
import assert from 'node:assert/strict';
import { TILE, captureSize, changedAreas, changedTiles, charKeysym, collectSecrets, holdsSecret, isHostOf, isPasswordPrompt, looksReadOnlySql, parseKeys, scrubSecrets, toRemotePoint } from './mcpInput.js';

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
  assert.deepEqual(captureSize(1024, 768), { width: 1024, height: 768 });
  assert.deepEqual(captureSize(3136, 1764), { width: 1232, height: 693 });
  assert.deepEqual(toRemotePoint(616, 346.5, { width: 3136, height: 1764 }), { x: 1568, y: 882 });
  assert.deepEqual(toRemotePoint(1024, 768, { width: 1024, height: 768 }), { x: 1023, y: 767 });
  assert.equal(toRemotePoint(1025, 5, { width: 1024, height: 768 }), null);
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

test('function results are scrubbed of credential values', () => {
  const secrets = collectSecrets([{ password: 'Rahasia-1', savedSshPassword: 'abc' }]);
  assert.deepEqual(
    scrubSecrets({ text: 'login Rahasia-1 selesai', password: 'apapun', rows: [['abc'], ['biasa']] }, secrets),
    { text: 'login ••• selesai', password: '•••', rows: [['•••'], ['biasa']] },
  );
  assert.equal(scrubSecrets('abcabc', secrets), 'abcabc');
  assert.equal(scrubSecrets(42, secrets), 42);
  assert.deepEqual(scrubSecrets({ a: 1 }, new Set()), { a: 1 });
});

test('read-only SQL is recognised by its first keyword', () => {
  assert.ok(looksReadOnlySql('SELECT * FROM t'));
  assert.ok(looksReadOnlySql(' -- catatan\n/* lagi */ with x as (select 1) select * from x'));
  assert.ok(!looksReadOnlySql('UPDATE t SET a = 1'));
  assert.ok(!looksReadOnlySql('-- catatan lalu berhenti'));
  assert.ok(!looksReadOnlySql(''));
});

test('only changed parts of the screen are sent', () => {
  const width = 1232;
  const height = 693;
  const before = new Uint8ClampedArray(width * height * 4);
  const areas = (...boxes) => {
    const after = before.slice();
    for (const [left, top, right, bottom, value = 255] of boxes) {
      for (let y = top; y < bottom; y += 1) after.fill(value, (y * width + left) * 4, (y * width + right) * 4);
    }
    return changedAreas(changedTiles(before, after, width, height), width, height);
  };
  assert.deepEqual(areas(), []);
  assert.deepEqual(areas([100, 100, 200, 200, 10]), []);
  assert.deepEqual(areas([0, 0, width, 600]), [[0, 0, width, height]]);

  // A caret one pixel wide still counts, with enough around it to make sense of it.
  const [caret] = areas([600, 300, 601, 316]);
  assert.ok(caret[0] <= 600 && caret[2] >= 601 && caret[1] <= 300 && caret[3] >= 316);
  assert.equal((caret[2] - caret[0]) / TILE, 8);

  // The clock in the corner must not turn a small change into a full picture.
  const parts = areas([60, 60, 300, 200], [1190, 675, 1225, 690]);
  assert.equal(parts.length, 2);
  assert.ok(parts.every(([left, top, right, bottom]) => left >= 0 && top >= 0 && right <= width && bottom <= height));

  assert.equal(areas(...[50, 400, 750, 1100].map(x => [x, 50, x + 5, 60])).length, 1);
});

test('saved passwords go only to a password prompt or the site they belong to', () => {
  for (const text of ['[sudo] password for budi: ', 'ls\nPassword:', "root@pc's password:\n", 'Enter passphrase for key /a/b:', 'Kata sandi:', "Password for 'https://budi@github.com': "]) {
    assert.ok(isPasswordPrompt(text), text);
  }
  for (const text of ['', 'budi@pc:~$ ', 'Password: \nbudi@pc:~$', 'cat password.txt', 'New user:', "password 'https://x': selesai"]) {
    assert.ok(!isPasswordPrompt(text), text);
  }
  assert.ok(isHostOf('contoh.com', 'www.contoh.com'));
  assert.ok(isHostOf('login.contoh.com', 'contoh.com'));
  assert.ok(!isHostOf('contoh.com.jahat.id', 'contoh.com'));
  assert.ok(!isHostOf('jahatcontoh.com', 'contoh.com'));
  assert.ok(!isHostOf('contoh.com', ''));
});
