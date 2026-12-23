export const PROTOCOLS = [
  { value: 'rdp', label: 'RDP', title: 'RDP (Windows)' },
  { value: 'vnc', label: 'VNC', title: 'VNC / VNC+SSH' },
  { value: 'chrome', label: 'Browser', title: 'Remote Browser (Chrome / Brave CDP)' },
  { value: 'app', label: 'App', title: 'Aplikasi PC Lokal (Paint, GitHub Desktop, dll.)' },
  { value: 'ssh', label: 'SSH', title: 'SSH Terminal' },
  { value: 'sftp', label: 'SFTP', title: 'SFTP (SSH File)' },
  { value: 'ftp', label: 'FTP', title: 'FTP / FTPS' },
  { value: 'webdav', label: 'WebDAV', title: 'WebDAV' },
  { value: 's3', label: 'S3', title: 'Amazon S3' },
];

export const DB_PROTOCOLS = [
  { value: 'mysql', label: 'MySQL', title: 'MySQL / MariaDB' },
  { value: 'postgres', label: 'PostgreSQL', title: 'PostgreSQL Database' },
  { value: 'sqlite', label: 'SQLite', title: 'SQLite File / :memory:' },
];

const PROTOCOL_SET = new Set([...PROTOCOLS.map(p => p.value), ...DB_PROTOCOLS.map(p => p.value)]);
const FILE_PROTOCOLS = new Set(['sftp', 'ftp', 'webdav', 's3']);
const DB_PROTOCOL_SET = new Set(['mysql', 'postgres', 'sqlite']);

export function protocolOf(profile) {
  const raw = String(profile?.protocol || '').trim().toLowerCase();
  return PROTOCOL_SET.has(raw) ? raw : 'rdp';
}

export function isFileProtocol(proto) {
  return FILE_PROTOCOLS.has(String(proto || '').trim().toLowerCase());
}

export function isDatabaseProtocol(proto) {
  return DB_PROTOCOL_SET.has(String(proto || '').trim().toLowerCase());
}

export function workspaceModeOf(profile) {
  return isDatabaseProtocol(protocolOf(profile)) ? 'database' : 'computer';
}

export function defaultPortForProtocol(proto, ftpSecurity = 'plain') {
  switch (String(proto || '').toLowerCase()) {
    case 'vnc':
      return '5900';
    case 'chrome':
      return '9222';
    case 'ssh':
    case 'sftp':
      return '22';
    case 'ftp':
      return ftpSecurity === 'implicit' ? '990' : '21';
    case 'mysql':
      return '3306';
    case 'postgres':
      return '5432';
    case 'sqlite':
    case 'app':
      return '';
    default:
      return '3389';
  }
}

export function browserKindOf(profile) {
  const kind = String(profile?.chromeBrowser || '').trim().toLowerCase();
  if (kind === 'chrome' || kind === 'brave' || kind === 'auto') return kind;
  return 'auto';
}

export function protocolBadge(profile) {
  const proto = protocolOf(profile);
  if (proto === 'vnc' && profile?.useSsh) return 'VNC+SSH';
  if (proto === 'ftp') {
    const sec = String(profile?.ftpSecurity || 'plain').toLowerCase();
    if (sec === 'explicit' || sec === 'implicit') return 'FTPS';
  }
  if (proto === 'webdav') return 'WebDAV';
  if (proto === 'chrome') {
    const kind = browserKindOf(profile);
    if (kind === 'brave') return 'BRAVE';
    if (kind === 'chrome') return 'CHROME';
    return 'BROWSER';
  }
  if (proto === 'mysql') return profile?.useSsh ? 'MySQL+SSH' : 'MySQL';
  if (proto === 'postgres') return profile?.useSsh ? 'PG+SSH' : 'PG';
  if (proto === 'sqlite') return 'SQLite';
  if (proto === 'app') return 'APP';
  return proto.toUpperCase();
}

export function destination(profile) {
  const proto = protocolOf(profile);
  if (proto === 'webdav') {
    const raw = String(profile?.webdavUrl || '').trim();
    if (!raw) return 'WebDAV';
    try {
      const parsed = new URL(raw);
      return `${parsed.host}${parsed.pathname === '/' ? '' : parsed.pathname}`;
    } catch {
      return raw;
    }
  }
  if (proto === 's3') {
    const bucket = String(profile?.s3Bucket || '').trim() || 's3';
    const endpoint = String(profile?.s3Endpoint || '').trim();
    if (endpoint) {
      try {
        return `s3://${bucket} (${new URL(endpoint).host})`;
      } catch {
        return `s3://${bucket}`;
      }
    }
    const region = String(profile?.s3Region || 'us-east-1').trim();
    return `s3://${bucket} · ${region}`;
  }
  if (proto === 'sqlite') {
    return String(profile?.database || '').trim() || ':memory:';
  }
  if (proto === 'app') {
    return String(profile?.appProcess || '').trim() || 'Aplikasi Lokal (PC Ini)';
  }
  if (proto === 'mysql' || proto === 'postgres') {
    const rawHost = String(profile?.host || '').trim() || 'localhost';
    const host = rawHost.includes(':') && !rawHost.startsWith('[') ? `[${rawHost}]` : rawHost;
    const port = profile?.port || defaultPortForProtocol(proto);
    const db = String(profile?.database || '').trim();
    return db ? `${host}:${port}/${db}` : `${host}:${port}`;
  }
  const rawHost = String(profile?.host || '').trim();
  const host = rawHost.includes(':') && !rawHost.startsWith('[') ? `[${rawHost}]` : rawHost;
  const port = profile?.port || defaultPortForProtocol(proto, profile?.ftpSecurity);
  return host ? `${host}:${port}` : `:${port}`;
}

export function formatBytes(bytes) {
  const value = Number(bytes) || 0;
  if (value < 1024) return `${value} B`;
  if (value < 1024 * 1024) return `${(value / 1024).toFixed(1)} KB`;
  if (value < 1024 * 1024 * 1024) return `${(value / (1024 * 1024)).toFixed(1)} MB`;
  return `${(value / (1024 * 1024 * 1024)).toFixed(2)} GB`;
}

export function formatModifiedDate(modified, modifiedMs) {
  if (modifiedMs && Number.isFinite(Number(modifiedMs)) && Number(modifiedMs) > 0) {
    try {
      return new Intl.DateTimeFormat('id-ID', {
        dateStyle: 'medium',
        timeStyle: 'short',
      }).format(new Date(Number(modifiedMs)));
    } catch {}
  }
  return modified || '—';
}

export function normalizeRemotePath(path, protocol) {
  const proto = String(protocol || '').toLowerCase();
  const stack = [];
  for (const seg of String(path || '').replace(/\\/g, '/').split('/')) {
    if (!seg || seg === '.') continue;
    if (seg === '..') {
      stack.pop();
    } else {
      stack.push(seg);
    }
  }
  if (proto === 's3') {
    return stack.length ? `${stack.join('/')}/` : '';
  }
  return stack.length ? `/${stack.join('/')}` : '/';
}

export function joinRemotePath(dir, name, protocol) {
  const proto = String(protocol || '').toLowerCase();
  const cleanName = String(name || '').trim().replace(/^\/+|\/+$/g, '');
  if (proto === 's3') {
    const cleanDir = normalizeRemotePath(dir, 's3');
    return `${cleanDir}${cleanName}`;
  }
  const cleanDir = normalizeRemotePath(dir, proto);
  return cleanDir === '/' ? `/${cleanName}` : `${cleanDir}/${cleanName}`;
}

export function parentRemotePath(path, protocol) {
  const proto = String(protocol || '').toLowerCase();
  const clean = normalizeRemotePath(path, proto);
  const parts = clean.replace(/^\/+|\/+$/g, '').split('/').filter(Boolean);
  parts.pop();
  if (proto === 's3') {
    return parts.length ? `${parts.join('/')}/` : '';
  }
  return parts.length ? `/${parts.join('/')}` : '/';
}

export function breadcrumbSegments(path, protocol) {
  const proto = String(protocol || '').toLowerCase();
  const clean = normalizeRemotePath(path, proto);
  const parts = clean.replace(/^\/+|\/+$/g, '').split('/').filter(Boolean);
  const segments = [{ label: proto === 's3' ? 'Bucket Root' : '/', path: proto === 's3' ? '' : '/' }];
  let acc = '';
  for (const part of parts) {
    acc = proto === 's3' ? `${acc}${part}/` : `${acc}/${part}`;
    segments.push({ label: part, path: acc });
  }
  return segments;
}

export function validateRemoteEntryName(name) {
  const trimmed = String(name || '').trim();
  if (!trimmed || trimmed === '.' || trimmed === '..') return null;
  if (/[/\\\0]/.test(trimmed)) return null;
  return trimmed;
}

const nameCollator = new Intl.Collator(undefined, { numeric: true, sensitivity: 'base' });

export function sortFileEntries(entries, column = 'name', direction = 'ascending') {
  const factor = direction === 'descending' ? -1 : 1;
  return [...entries].sort((a, b) => {
    if (Boolean(a.isDir) !== Boolean(b.isDir)) {
      return a.isDir ? -1 : 1;
    }
    if (column === 'size') {
      const diff = (Number(a.size) || 0) - (Number(b.size) || 0);
      if (diff !== 0) return factor * diff;
    } else if (column === 'modified') {
      const am = Number(a.modifiedMs) || 0;
      const bm = Number(b.modifiedMs) || 0;
      if (am !== bm) return factor * (am - bm);
    }
    return factor * nameCollator.compare(a.name || '', b.name || '');
  });
}

export function computeTransferMetrics({ loadedBytes = 0, totalBytes = 0, elapsedMs = 0 } = {}) {
  const loaded = Math.max(0, Number(loadedBytes) || 0);
  const total = Math.max(0, Number(totalBytes) || 0);
  const knownTotal = total > 0;
  const percent = knownTotal ? Math.max(0, Math.min(100, Math.round((loaded / total) * 100))) : null;
  const secs = Math.max(0, Number(elapsedMs) || 0) / 1000;
  const speedBps = secs >= 0.4 && loaded > 0 ? loaded / secs : 0;
  return { loaded, total, knownTotal, percent, speedBps };
}

export function formatDownloadLocationLabel({ mode = 'ask', dir = '', canPickDir = true } = {}) {
  if (!canPickDir || mode === 'browser') return 'Browser';
  if (mode === 'folder' && String(dir || '').trim()) {
    const trimmed = String(dir).trim().replace(/[\\/]+$/, '');
    const parts = trimmed.split(/[\\/]/).filter(Boolean);
    return parts.at(-1) || String(dir).trim();
  }
  return 'Tanya';
}

export function isTransientTransferError(status = 0, message = '', online = true) {
  if (!online) return true;
  const code = Number(status) || 0;
  const msg = String(message || '');
  if (code === 400 || code === 403 || code === 404) return false;
  if (/530\s+login|autentikasi|ditolak|tidak ditemukan|tidak valid|melebihi batas/i.test(msg)) {
    return false;
  }
  if (code === 0 || code === 401 || code === 408 || code === 429 || code === 502 || code === 503 || code === 504) {
    return true;
  }
  return /network|failed to fetch|load failed|timeout|timed out|terputus|terhenti|melambat|reset|broken pipe|eof|connection|offline|tidak dapat dijangkau|berakhir/i.test(msg);
}

export function transferRetryDelayMs(attempt = 0) {
  return Math.min(10000, 2000 * (2 ** Math.max(0, Number(attempt) || 0)));
}
