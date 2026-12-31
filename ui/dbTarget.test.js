import test from 'node:test';
import assert from 'node:assert/strict';
import { connectRequest, refreshedSession } from './dbTarget.js';

const profile = { id: 'a', name: 'icha', protocol: 'mysql', host: '127.0.0.1', port: '3307', username: 'root' };
const session = { id: 's', profile, password: 'diketik', sshPassword: '' };

test('a tab reconnects with the profile as it is saved now', () => {
  const next = refreshedSession(session, { ...profile, name: 'toko', port: '3306' });
  assert.equal(connectRequest(next).port, 3306);
  assert.equal(next.profile.name, 'toko');
  assert.equal(next.id, 's');
  assert.equal(next.password, 'diketik');
  assert.equal(refreshedSession(session, { ...profile, savePassword: true, savedPassword: 'baru' }).password, 'baru');
});

test('nothing changes without a change to the connection', () => {
  assert.equal(refreshedSession(session, { ...profile, zoom: 120 }), session);
  assert.equal(refreshedSession(session, undefined), session); // the profile was deleted
  assert.equal(refreshedSession(session, { ...profile, protocol: 'ssh' }), session);
});
