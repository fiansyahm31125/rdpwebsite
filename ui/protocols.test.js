import test from 'node:test';
import assert from 'node:assert/strict';
import {
  DB_PROTOCOLS,
  PROTOCOLS,
  breadcrumbSegments,
  browserKindOf,
  computeTransferMetrics,
  defaultPortForProtocol,
  destination,
  formatBytes,
  formatDownloadLocationLabel,
  isDatabaseProtocol,
  isFileProtocol,
  workspaceModeOf,
  isTransientTransferError,
  joinRemotePath,
  normalizeRemotePath,
  parentRemotePath,
  protocolBadge,
  protocolOf,
  sortFileEntries,
  transferRetryDelayMs,
  validateRemoteEntryName,
} from './protocols.js';

test('protocol detection, defaults, badges, and destinations work across all 8 protocols', () => {
  assert.equal(PROTOCOLS.length, 9);
  assert.equal(DB_PROTOCOLS.length, 3);
  assert.equal(protocolOf({ protocol: 'app' }), 'app');
  assert.equal(workspaceModeOf({ protocol: 'app' }), 'computer');
  assert.equal(defaultPortForProtocol('app'), '');
  assert.equal(protocolBadge({ protocol: 'app' }), 'APP');
  assert.equal(destination({ protocol: 'app' }), 'Aplikasi Lokal (PC Ini)');
  assert.equal(destination({ protocol: 'app', appProcess: 'mspaint.exe' }), 'mspaint.exe');
  assert.equal(isDatabaseProtocol('mysql'), true);
  assert.equal(isDatabaseProtocol('postgres'), true);
  assert.equal(isDatabaseProtocol('sqlite'), true);
  assert.equal(isDatabaseProtocol('rdp'), false);
  assert.equal(workspaceModeOf({ protocol: 'mysql' }), 'database');
  assert.equal(workspaceModeOf({ protocol: 'postgres' }), 'database');
  assert.equal(workspaceModeOf({ protocol: 'sqlite' }), 'database');
  assert.equal(workspaceModeOf({ protocol: 'rdp' }), 'computer');
  assert.equal(defaultPortForProtocol('mysql'), '3306');
  assert.equal(defaultPortForProtocol('postgres'), '5432');
  assert.equal(defaultPortForProtocol('sqlite'), '');
  assert.equal(protocolBadge({ protocol: 'mysql' }), 'MySQL');
  assert.equal(protocolBadge({ protocol: 'mysql', useSsh: true }), 'MySQL+SSH');
  assert.equal(protocolBadge({ protocol: 'postgres' }), 'PG');
  assert.equal(protocolBadge({ protocol: 'postgres', useSsh: true }), 'PG+SSH');
  assert.equal(protocolBadge({ protocol: 'sqlite' }), 'SQLite');
  assert.equal(destination({ protocol: 'mysql', host: '127.0.0.1', port: '3308' }), '127.0.0.1:3308');
  assert.equal(destination({ protocol: 'postgres', host: 'db.local', port: '5432', database: 'app' }), 'db.local:5432/app');
  assert.equal(destination({ protocol: 'sqlite', database: ':memory:' }), ':memory:');
  assert.equal(protocolOf({ protocol: 'SSH' }), 'ssh');
  assert.equal(protocolOf({ protocol: 'CHROME' }), 'chrome');
  assert.equal(protocolOf({ protocol: 'unknown' }), 'rdp');
  assert.equal(protocolOf(null), 'rdp');

  assert.equal(isFileProtocol('sftp'), true);
  assert.equal(isFileProtocol('ftp'), true);
  assert.equal(isFileProtocol('webdav'), true);
  assert.equal(isFileProtocol('s3'), true);
  assert.equal(isFileProtocol('chrome'), false);
  assert.equal(isFileProtocol('ssh'), false);
  assert.equal(isFileProtocol('rdp'), false);

  assert.equal(defaultPortForProtocol('chrome'), '9222');
  assert.equal(defaultPortForProtocol('ssh'), '22');
  assert.equal(defaultPortForProtocol('sftp'), '22');
  assert.equal(defaultPortForProtocol('ftp', 'plain'), '21');
  assert.equal(defaultPortForProtocol('ftp', 'implicit'), '990');

  assert.equal(protocolBadge({ protocol: 'vnc', useSsh: true }), 'VNC+SSH');
  assert.equal(protocolBadge({ protocol: 'chrome' }), 'BROWSER');
  assert.equal(protocolBadge({ protocol: 'chrome', chromeBrowser: 'chrome' }), 'CHROME');
  assert.equal(protocolBadge({ protocol: 'chrome', chromeBrowser: 'brave' }), 'BRAVE');
  assert.equal(protocolBadge({ protocol: 'chrome', chromeBrowser: 'auto' }), 'BROWSER');
  assert.equal(browserKindOf({ protocol: 'chrome' }), 'auto');
  assert.equal(browserKindOf({ protocol: 'chrome', chromeBrowser: 'BRAVE' }), 'brave');
  assert.equal(browserKindOf({ protocol: 'chrome', chromeBrowser: 'chrome' }), 'chrome');
  assert.equal(protocolBadge({ protocol: 'ftp', ftpSecurity: 'explicit' }), 'FTPS');
  assert.equal(protocolBadge({ protocol: 'webdav' }), 'WebDAV');
  assert.equal(protocolBadge({ protocol: 's3' }), 'S3');

  assert.equal(
    destination({ protocol: 'chrome', host: '127.0.0.1', port: '9222' }),
    '127.0.0.1:9222'
  );

  assert.equal(
    destination({ protocol: 'webdav', webdavUrl: 'https://cloud.example.com/remote.php/dav/files/alice/' }),
    'cloud.example.com/remote.php/dav/files/alice/'
  );
  assert.equal(
    destination({ protocol: 's3', s3Bucket: 'backups', s3Region: 'ap-southeast-1' }),
    's3://backups · ap-southeast-1'
  );
  assert.equal(
    destination({ protocol: 's3', s3Bucket: 'assets', s3Endpoint: 'http://127.0.0.1:9000' }),
    's3://assets (127.0.0.1:9000)'
  );
  assert.equal(formatBytes(1536), '1.5 KB');
});

test('remote path normalization, joining, parent, and breadcrumbs work for POSIX and S3', () => {
  assert.equal(normalizeRemotePath('/var/www/../log/', 'sftp'), '/var/log');
  assert.equal(normalizeRemotePath('', 'sftp'), '/');
  assert.equal(normalizeRemotePath('/logs/2026/', 's3'), 'logs/2026/');
  assert.equal(normalizeRemotePath('/', 's3'), '');

  assert.equal(joinRemotePath('/', 'file.txt', 'ftp'), '/file.txt');
  assert.equal(joinRemotePath('/var/log', 'app.log', 'sftp'), '/var/log/app.log');
  assert.equal(joinRemotePath('logs/', 'app.log', 's3'), 'logs/app.log');

  assert.equal(parentRemotePath('/var/log', 'sftp'), '/var');
  assert.equal(parentRemotePath('/var', 'sftp'), '/');
  assert.equal(parentRemotePath('logs/2026/', 's3'), 'logs/');
  assert.equal(parentRemotePath('logs/', 's3'), '');

  assert.deepEqual(breadcrumbSegments('/var/log', 'sftp'), [
    { label: '/', path: '/' },
    { label: 'var', path: '/var' },
    { label: 'log', path: '/var/log' },
  ]);
  assert.deepEqual(breadcrumbSegments('logs/2026/', 's3'), [
    { label: 'Bucket Root', path: '' },
    { label: 'logs', path: 'logs/' },
    { label: '2026', path: 'logs/2026/' },
  ]);

  assert.equal(validateRemoteEntryName(' new-dir '), 'new-dir');
  assert.equal(validateRemoteEntryName('..'), null);
  assert.equal(validateRemoteEntryName('a/b'), null);
});

test('sortFileEntries keeps folders first and sorts naturally', () => {
  const items = [
    { name: 'file10.txt', isDir: false, size: 500, modifiedMs: 100 },
    { name: 'file2.txt', isDir: false, size: 100, modifiedMs: 300 },
    { name: 'zeta', isDir: true, size: 0, modifiedMs: 50 },
    { name: 'alpha', isDir: true, size: 0, modifiedMs: 200 },
  ];

  const byNameAsc = sortFileEntries(items, 'name', 'ascending').map(i => i.name);
  assert.deepEqual(byNameAsc, ['alpha', 'zeta', 'file2.txt', 'file10.txt']);

  const bySizeDesc = sortFileEntries(items, 'size', 'descending').map(i => i.name);
  assert.deepEqual(bySizeDesc, ['zeta', 'alpha', 'file10.txt', 'file2.txt']);

  const byModDesc = sortFileEntries(items, 'modified', 'descending').map(i => i.name);
  assert.deepEqual(byModDesc, ['alpha', 'zeta', 'file2.txt', 'file10.txt']);
});

test('computeTransferMetrics and formatDownloadLocationLabel compute accurate download progress', () => {
  const half = computeTransferMetrics({ loadedBytes: 5120, totalBytes: 10240, elapsedMs: 2000 });
  assert.equal(half.knownTotal, true);
  assert.equal(half.percent, 50);
  assert.equal(half.speedBps, 2560);

  const clamped = computeTransferMetrics({ loadedBytes: 1200, totalBytes: 1000, elapsedMs: 1000 });
  assert.equal(clamped.percent, 100);

  const unknown = computeTransferMetrics({ loadedBytes: 2048, totalBytes: 0, elapsedMs: 100 });
  assert.equal(unknown.knownTotal, false);
  assert.equal(unknown.percent, null);
  assert.equal(unknown.speedBps, 0);

  assert.equal(formatDownloadLocationLabel({ mode: 'folder', dir: 'D:\\Backup\\FTP\\', canPickDir: true }), 'FTP');
  assert.equal(formatDownloadLocationLabel({ mode: 'folder', dir: '/home/user/Downloads', canPickDir: true }), 'Downloads');
  assert.equal(formatDownloadLocationLabel({ mode: 'browser', dir: 'D:\\Backup', canPickDir: true }), 'Browser');
  assert.equal(formatDownloadLocationLabel({ mode: 'ask', dir: '', canPickDir: true }), 'Tanya');
  assert.equal(formatDownloadLocationLabel({ mode: 'folder', dir: 'D:\\Backup', canPickDir: false }), 'Browser');
});

test('isTransientTransferError distinguishes network drops from permanent rejections', () => {
  assert.equal(isTransientTransferError(200, 'anything', false), true);
  assert.equal(isTransientTransferError(0, 'Failed to fetch', true), true);
  assert.equal(isTransientTransferError(502, 'Koneksi data FTP terputus saat mengunduh.', true), true);
  assert.equal(isTransientTransferError(401, 'Sesi file manager berakhir.', true), true);
  assert.equal(isTransientTransferError(502, '530 Login incorrect', true), false);
  assert.equal(isTransientTransferError(404, 'File tidak ditemukan', true), false);
  assert.equal(isTransientTransferError(400, 'Nama file tidak valid.', true), false);
  assert.equal(isTransientTransferError(502, 'Ukuran file melebihi batas unduhan', true), false);

  assert.equal(transferRetryDelayMs(0), 2000);
  assert.equal(transferRetryDelayMs(1), 4000);
  assert.equal(transferRetryDelayMs(2), 8000);
  assert.equal(transferRetryDelayMs(5), 10000);
});
