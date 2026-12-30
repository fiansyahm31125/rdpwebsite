import assert from 'node:assert/strict';
import test from 'node:test';
import { filterEntries, generatePassword, siteUrl } from './passwords.js';

test('generated passwords have the wanted length and characters', () => {
  const seen = new Set();
  for (let index = 0; index < 200; index += 1) {
    const password = generatePassword(20);
    assert.equal(password.length, 20);
    assert.match(password, /[a-zA-Z]/);
    assert.match(password, /\d/);
    assert.match(password, /[^a-zA-Z0-9]/);
    seen.add(password);
  }
  assert.equal(seen.size, 200);
  assert.match(generatePassword(12, { digits: false, symbols: false }), /^[a-zA-Z]{12}$/);
});

test('entries are found by section and search', () => {
  const entries = [
    { name: 'Email', username: 'budi', uri: 'mail.contoh.com', folder: 'Kerja', favorite: true, aiAllowed: true },
    { name: 'Bank', username: '', uri: '', folder: '', favorite: false, aiAllowed: false },
  ];
  const names = (...args) => filterEntries(entries, ...args).map(entry => entry.name);
  assert.deepEqual(names('all', ''), ['Email', 'Bank']);
  assert.deepEqual(names('all', ' CONTOH '), ['Email']);
  assert.deepEqual(names('favorite', ''), ['Email']);
  assert.deepEqual(names('ai', 'bank'), []);
  assert.deepEqual(names('folder:Kerja', ''), ['Email']);
});

test('only web addresses can be opened', () => {
  assert.equal(siteUrl('contoh.com/masuk'), 'https://contoh.com/masuk');
  assert.equal(siteUrl('http://192.168.1.1'), 'http://192.168.1.1/');
  assert.equal(siteUrl('javascript://alert(1)'), null);
  assert.equal(siteUrl('bukan alamat'), null);
});
