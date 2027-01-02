import test from 'node:test';
import assert from 'node:assert/strict';
import { folderNameError, groupByFolder, moveToFolder, splitItems } from './folders.js';

const vps = { id: 'f1', type: 'folder', name: 'VPS' };
const client = { id: 'f2', type: 'folder', name: 'Klien' };
const a = { id: 'a', name: 'A', folderId: 'f1' };
const b = { id: 'b', name: 'B' };
const lost = { id: 'c', name: 'C', folderId: 'sudah-dihapus' };

test('folders are told apart from connections', () => {
  assert.deepEqual(splitItems([vps, a, b]), { folders: [vps], profiles: [a, b] });
});

test('connections are listed in their folder, and none ever disappears', () => {
  const { groups, loose } = groupByFolder([a, b, lost], [vps, client]);
  assert.deepEqual(groups.map(group => [group.folder.name, group.profiles.length]), [['Klien', 0], ['VPS', 1]]);
  assert.deepEqual(loose, [b, lost]);
});

test('a connection moves into, between and out of folders', () => {
  const list = [a, b];
  assert.equal(moveToFolder(list, 'b', 'f2')[1].folderId, 'f2');
  assert.equal(moveToFolder(list, 'a', '')[0].folderId, '');
  assert.equal(moveToFolder(list, 'a', 'f1'), list);
  assert.equal(moveToFolder(list, 'b', ''), list);
});

test('folder names are required and unique', () => {
  assert.ok(folderNameError('  ', [vps], ''));
  assert.ok(folderNameError('vps ', [vps], ''));
  assert.equal(folderNameError('VPS', [vps], 'f1'), '');
  assert.equal(folderNameError('Baru', [vps], ''), '');
});
