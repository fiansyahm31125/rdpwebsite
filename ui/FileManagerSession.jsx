import React, { useDeferredValue, useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { invoke, isTauri } from '@tauri-apps/api/core';
import { visibleRowRange } from './rowWindow';
import {
  ArrowUp,
  ArrowUpDown,
  ChevronDown,
  ChevronUp,
  Download,
  File as FileIcon,
  Folder,
  FolderDown,
  FolderOpen,
  FolderPlus,
  Loader2,
  Maximize2,
  Minimize2,
  Pencil,
  RefreshCw,
  Search,
  Trash2,
  Upload,
  X,
} from 'lucide-react';
import {
  breadcrumbSegments,
  computeTransferMetrics,
  destination,
  formatBytes,
  formatDownloadLocationLabel,
  formatModifiedDate,
  isTransientTransferError,
  joinRemotePath,
  normalizeRemotePath,
  parentRemotePath,
  protocolBadge,
  protocolOf,
  sortFileEntries,
  transferRetryDelayMs,
  validateRemoteEntryName,
} from './protocols';
import { offerRemote } from './mcpBridge';

// Longer listings only mount the rows near the viewport.
const WINDOW_MIN_ROWS = 150;
const DOWNLOAD_PREF_KEY = 'rdpworkspace.downloadLocation.v1';

function readDownloadPref() {
  try {
    const raw = localStorage.getItem(DOWNLOAD_PREF_KEY);
    if (!raw) return { mode: 'ask', dir: '' };
    const parsed = JSON.parse(raw);
    const mode = parsed?.mode === 'folder' || parsed?.mode === 'browser' ? parsed.mode : 'ask';
    return { mode, dir: String(parsed?.dir || '').trim() };
  } catch {
    return { mode: 'ask', dir: '' };
  }
}

function saveDownloadPref(pref) {
  try {
    localStorage.setItem(DOWNLOAD_PREF_KEY, JSON.stringify({
      mode: pref?.mode === 'folder' || pref?.mode === 'browser' ? pref.mode : 'ask',
      dir: String(pref?.dir || '').trim(),
    }));
  } catch {}
}

function buildProgressFaviconDataUrl(percent, isError = false) {
  const pct = typeof percent === 'number' && Number.isFinite(percent)
    ? Math.max(0, Math.min(100, Math.round(percent)))
    : null;
  const fillWidth = pct !== null ? Math.max(6, Math.round((pct / 100) * 52)) : 30;
  const fillX = pct !== null ? 6 : 17;
  const barColor = isError ? '%23ffa5ae' : '%2360d6a0';
  return `data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 64 64'%3E%3Crect width='64' height='64' rx='14' fill='%23131b2e'/%3E%3Crect x='14' y='13' width='36' height='30' rx='6' fill='%23ff6e4a'/%3E%3Crect x='18' y='17' width='28' height='22' rx='3.5' fill='%23131b2e'/%3E%3Cpath d='M32 21v12m0 0-5-5m5 5 5-5' stroke='%2388aaff' stroke-width='3' stroke-linecap='round' stroke-linejoin='round' fill='none'/%3E%3Crect x='6' y='49' width='52' height='9' rx='4.5' fill='%23242d3c'/%3E%3Crect x='${fillX}' y='49' width='${fillWidth}' height='9' rx='4.5' fill='${barColor}'/%3E%3C/svg%3E`;
}

function gatewayUrl(path) {
  return new URL(path, window.__RDP_GATEWAY__ || location.href);
}

async function postFileUpload(token, remoteDir, file, resume = false) {
  const meta = {
    token,
    path: remoteDir,
    fileName: file.name || 'file.bin',
    resume: Boolean(resume),
  };
  const metaBytes = new TextEncoder().encode(JSON.stringify(meta));
  const prefix = new Uint8Array(4);
  new DataView(prefix.buffer).setUint32(0, metaBytes.length, false);
  const body = new Blob([prefix, metaBytes, file]);
  const resp = await fetch(gatewayUrl('/api/files/upload'), {
    method: 'POST',
    headers: { 'Content-Type': 'application/octet-stream' },
    body,
  });
  if (!resp.ok) {
    const parsed = await parseTransferError(resp, `Gagal mengunggah ${file.name}`);
    const err = new Error(parsed.message);
    err.status = resp.status;
    err.loadedBytes = parsed.loadedBytes;
    err.resumable = parsed.resumable;
    throw err;
  }
  return resp.json();
}

async function parseTransferError(resp, fallback) {
  let raw = '';
  try {
    raw = (await resp.text()).trim();
  } catch {}
  if (raw) {
    try {
      const json = JSON.parse(raw);
      if (json && typeof json.message === 'string') {
        return {
          message: json.message,
          loadedBytes: Number(json.loadedBytes) || 0,
          resumable: Boolean(json.resumable),
        };
      }
    } catch {}
    return { message: raw, loadedBytes: 0, resumable: false };
  }
  return { message: fallback, loadedBytes: 0, resumable: false };
}

function makeTransferId() {
  if (typeof crypto !== 'undefined' && crypto.randomUUID) {
    return crypto.randomUUID().replace(/-/g, '').slice(0, 24);
  }
  return `${Date.now().toString(36)}${Math.random().toString(36).slice(2, 10)}`;
}

function ModalDialog({ title, subtitle, close, children }) {
  const ref = useRef(null);
  const titleId = useId();
  useEffect(() => {
    ref.current?.showModal();
  }, []);
  return <dialog ref={ref} onCancel={e => { e.preventDefault(); close(); }} aria-labelledby={titleId}>
    <div className="dialog-head">
      <div><h2 id={titleId}>{title}</h2>{subtitle && <p>{subtitle}</p>}</div>
      <button type="button" className="icon-btn" aria-label="Tutup dialog" onClick={close}><X size={18}/></button>
    </div>
    {children}
  </dialog>;
}

export function FileManagerSession({ session, visible, update, focusMode, onToggleFocus }) {
  const proto = protocolOf(session.profile);
  const badge = protocolBadge(session.profile);
  const tokenRef = useRef('');
  const fileInputRef = useRef(null);
  const dragDepthRef = useRef(0);
  const bannerTimerRef = useRef(null);
  const progressPollRef = useRef(null);
  const errorFlashTimerRef = useRef(null);
  const recoveryWaitRef = useRef(null);
  const pausedTransferRef = useRef(null);
  const executeDownloadRef = useRef(null);
  const executeUploadBatchRef = useRef(null);
  const mountedRef = useRef(true);
  // Newest folder-listing request wins: a slow response for an older folder must not overwrite it.
  const listSeqRef = useRef(0);
  const originalTitleRef = useRef('');
  const originalFaviconRef = useRef('');
  const captionId = useId();

  const [status, setStatus] = useState('Menghubungkan');
  const [detail, setDetail] = useState('');
  const [currentPath, setCurrentPath] = useState(() => (proto === 's3' ? normalizeRemotePath(session.profile.s3Prefix || '', 's3') : '/'));
  const [pathInput, setPathInput] = useState('/');
  const [entries, setEntries] = useState([]);
  const [truncated, setTruncated] = useState(false);
  const [loading, setLoading] = useState(false);
  const [downloadingPaths, setDownloadingPaths] = useState({});
  const [downloadPref, setDownloadPref] = useState(readDownloadPref);
  const [envDownloadInfo, setEnvDownloadInfo] = useState(() => ({
    defaultDir: '',
    canPickDir: !window.__RDP_MOBILE__,
  }));
  const [targetModalMode, setTargetModalMode] = useState('folder');
  const [targetModalDir, setTargetModalDir] = useState('');
  const [targetModalRemember, setTargetModalRemember] = useState(false);
  const [pickingDir, setPickingDir] = useState(false);
  const [filterText, setFilterText] = useState('');
  const [sortCol, setSortCol] = useState('name');
  const [sortDir, setSortDir] = useState('ascending');
  const [banner, setBanner] = useState(null);
  const [liveStatus, setLiveStatus] = useState('');
  const [dragOver, setDragOver] = useState(false);
  const [actionModal, setActionModal] = useState(null);
  const [modalValue, setModalValue] = useState('');
  const [modalError, setModalError] = useState('');
  const [reconnectTick, setReconnectTick] = useState(0);
  const [pausedTransfer, setPausedTransfer] = useState(null);
  pausedTransferRef.current = pausedTransfer;

  const live = status === 'Terhubung';
  const currentPathRef = useRef(currentPath);
  currentPathRef.current = currentPath;

  const buildConnectPayload = React.useCallback(() => ({
    protocol: proto,
    host: session.profile.host || '',
    port: Number(session.profile.port || 22),
    username: session.profile.username || '',
    password: session.password || '',
    privateKey: session.privateKey || session.profile.privateKey || '',
    fingerprint: session.profile.sshFingerprint || session.profile.fingerprint || '',
    initialPath: session.profile.initialPath || '',
    ftpSecurity: session.profile.ftpSecurity || 'plain',
    insecureTls: Boolean(session.profile.insecureTls),
    webdavUrl: session.profile.webdavUrl || '',
    s3Bucket: session.profile.s3Bucket || '',
    s3Region: session.profile.s3Region || 'us-east-1',
    s3Endpoint: session.profile.s3Endpoint || '',
    s3AccessKey: session.profile.s3AccessKey || '',
    s3SessionToken: session.sessionToken || session.profile.savedSessionToken || '',
    s3PathStyle: Boolean(session.profile.s3PathStyle),
    s3Prefix: session.profile.s3Prefix || '',
  }), [proto, session]);

  const updateAppIconProgress = React.useCallback(({ active = false, percent = null, label = '', error = false, paused = false, arrow = '↓' } = {}) => {
    if (typeof document !== 'undefined') {
      if (!originalTitleRef.current) originalTitleRef.current = document.title || 'ShellCrab';
      const iconEl = document.querySelector('link[rel="icon"]');
      if (iconEl && !originalFaviconRef.current) {
        originalFaviconRef.current = iconEl.getAttribute('href') || '';
      }
      if (active) {
        document.title = percent !== null
          ? `${arrow} ${percent}% · ${label || 'Transfer'} — ShellCrab`
          : `${arrow} ${label || 'Transfer'} — ShellCrab`;
        if (iconEl) iconEl.setAttribute('href', buildProgressFaviconDataUrl(percent, false));
      } else if (paused) {
        document.title = percent !== null
          ? `⏸ ${percent}% · ${label || 'Tertunda'} — ShellCrab`
          : `⏸ ${label || 'Tertunda'} — ShellCrab`;
        if (iconEl) iconEl.setAttribute('href', buildProgressFaviconDataUrl(percent ?? 50, false));
      } else if (error) {
        document.title = originalTitleRef.current;
        if (iconEl) iconEl.setAttribute('href', buildProgressFaviconDataUrl(100, true));
      } else {
        document.title = originalTitleRef.current;
        if (iconEl && originalFaviconRef.current) {
          iconEl.setAttribute('href', originalFaviconRef.current);
        }
      }
    }
    if (isTauri() && !window.__RDP_MOBILE__) {
      const statusStr = error
        ? 'error'
        : paused
          ? 'paused'
          : !active
            ? 'none'
            : percent !== null
              ? 'normal'
              : 'indeterminate';
      invoke('set_taskbar_progress', {
        status: statusStr,
        progress: (active || paused) && percent !== null ? percent : null,
      }).catch(() => {});
    }
  }, []);

  const showBanner = React.useCallback((next, autoHideMs = 0) => {
    clearTimeout(bannerTimerRef.current);
    setBanner(next);
    if (autoHideMs > 0) {
      bannerTimerRef.current = setTimeout(() => setBanner(null), autoHideMs);
    }
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    let active = true;
    if (!window.__RDP_MOBILE__) {
      fetch(gatewayUrl('/api/files/default-download-dir'))
        .then(r => (r.ok ? r.json() : null))
        .then(data => {
          if (!active || !data) return;
          setEnvDownloadInfo({
            defaultDir: String(data.defaultDir || ''),
            canPickDir: Boolean(data.canPickDir),
          });
        })
        .catch(() => {});
    }
    return () => {
      active = false;
      mountedRef.current = false;
      clearInterval(progressPollRef.current);
      clearTimeout(errorFlashTimerRef.current);
      recoveryWaitRef.current?.cancel?.();
      updateAppIconProgress({ active: false });
    };
  }, [updateAppIconProgress]);

  const loadDirectory = React.useCallback(async (targetPath, tokenOverride) => {
    const token = tokenOverride || tokenRef.current;
    if (!token) return;
    const seq = ++listSeqRef.current;
    setLoading(true);
    try {
      const resp = await fetch(gatewayUrl('/api/files/list'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token, path: targetPath }),
      });
      if (!resp.ok) {
        throw new Error((await resp.text()).trim() || 'Gagal membuka folder.');
      }
      const data = await resp.json();
      if (seq !== listSeqRef.current) return;
      const resolved = data.path ?? targetPath;
      setCurrentPath(resolved);
      setPathInput(proto === 's3' ? `/${resolved}` : resolved);
      setEntries(Array.isArray(data.entries) ? data.entries : []);
      setTruncated(Boolean(data.truncated));
      setLiveStatus(`Menampilkan ${Array.isArray(data.entries) ? data.entries.length : 0} item di ${resolved || '/'}`);
    } catch (error) {
      if (seq !== listSeqRef.current) return;
      showBanner({ kind: 'error', text: String(error?.message || error) }, 6000);
    } finally {
      if (seq === listSeqRef.current) setLoading(false);
    }
  }, [proto, showBanner]);

  // MCP: functions run on this component's own file session. The connection token stays in
  // tokenRef and is never part of a call or a result.
  useEffect(() => {
    if (!live) return undefined;
    const apiPost = async (path, body) => {
      const token = tokenRef.current;
      if (!token) throw new Error('Sesi file belum terhubung.');
      const resp = await fetch(gatewayUrl(path), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token, ...body }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Permintaan file gagal.');
      return resp.json();
    };
    const listFolder = async (target) => {
      const data = await apiPost('/api/files/list', { path: target });
      return {
        path: data.path ?? target,
        truncated: Boolean(data.truncated),
        entries: (Array.isArray(data.entries) ? data.entries : []).slice(0, 500)
          .map(({ name, path: entryPath, isDir, size, modifiedMs }) => ({ name, path: entryPath, isDir, size, modifiedMs })),
      };
    };
    const entryIsDir = async (entryPath, supplied) => {
      if (typeof supplied === 'boolean') return supplied;
      const parent = parentRemotePath(entryPath, proto);
      const listing = await listFolder(parent);
      const found = listing.entries.find(entry => entry.path === entryPath);
      if (!found) throw new Error('Item tidak ditemukan di folder induknya.');
      return found.isDir;
    };
    return offerRemote(session.id, {
      async call(fn, args) {
        if (fn === 'files.list') {
          const target = args.path || currentPathRef.current;
          const raw = await apiPost('/api/files/list', { path: target });
          const resolved = raw.path ?? target;
          // Keep the visible folder in step with what the agent is shown.
          setCurrentPath(resolved);
          setPathInput(proto === 's3' ? `/${resolved}` : resolved);
          setEntries(Array.isArray(raw.entries) ? raw.entries : []);
          setTruncated(Boolean(raw.truncated));
          return {
            path: resolved,
            truncated: Boolean(raw.truncated),
            entries: (Array.isArray(raw.entries) ? raw.entries : []).slice(0, 500)
              .map(({ name, path: entryPath, isDir, size, modifiedMs }) => ({ name, path: entryPath, isDir, size, modifiedMs })),
          };
        }
        if (fn === 'files.read') {
          const entryPath = String(args.path || '');
          if (!entryPath) throw new Error('path wajib diisi.');
          const token = tokenRef.current;
          if (!token) throw new Error('Sesi file belum terhubung.');
          const resp = await fetch(gatewayUrl('/api/files/download'), {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ token, path: entryPath }),
          });
          if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal membaca file.');
          const blob = await resp.blob();
          if (blob.size > 1024 * 1024) {
            throw new Error(`File terlalu besar untuk dibaca lewat MCP (${blob.size} byte). Unduh lewat UI.`);
          }
          return { path: entryPath, size: blob.size, text: (await blob.text()).slice(0, 100000) };
        }
        if (fn === 'files.write') {
          const fullPath = String(args.path || '');
          const text = String(args.text ?? '');
          if (!fullPath) throw new Error('path wajib diisi.');
          if (text.length > 1024 * 1024) throw new Error('text melebihi 1 MB.');
          const slash = fullPath.replace(/\\+/g, '/').lastIndexOf('/');
          const name = validateRemoteEntryName(slash >= 0 ? fullPath.slice(slash + 1) : fullPath);
          if (!name) throw new Error('Nama file dalam path tidak valid.');
          const dir = slash > 0 ? fullPath.slice(0, slash) : (proto === 's3' ? '' : currentPathRef.current);
          const token = tokenRef.current;
          if (!token) throw new Error('Sesi file belum terhubung.');
          await postFileUpload(token, dir, new File([text], name, { type: 'text/plain' }));
          await loadDirectory(currentPathRef.current).catch(() => {});
          return { path: joinRemotePath(dir, name, proto), size: text.length };
        }
        if (fn === 'files.mkdir') {
          const name = validateRemoteEntryName(args.name || '');
          if (!name) throw new Error('Nama folder tidak valid.');
          const data = await apiPost('/api/files/mkdir', { path: args.path || currentPathRef.current, name });
          await loadDirectory(currentPathRef.current).catch(() => {});
          return data;
        }
        if (fn === 'files.rename') {
          const entryPath = String(args.path || '');
          const newName = validateRemoteEntryName(args.newName || '');
          if (!entryPath || !newName) throw new Error('path dan newName wajib diisi dengan benar.');
          const data = await apiPost('/api/files/rename', {
            from: entryPath,
            newName,
            isDir: await entryIsDir(entryPath, args.isDir),
          });
          await loadDirectory(currentPathRef.current).catch(() => {});
          return data;
        }
        if (fn === 'files.delete') {
          const entryPath = String(args.path || '');
          if (!entryPath) throw new Error('path wajib diisi.');
          const data = await apiPost('/api/files/delete', {
            path: entryPath,
            isDir: await entryIsDir(entryPath, args.isDir),
          });
          await loadDirectory(currentPathRef.current).catch(() => {});
          return data;
        }
        throw new Error(`Fungsi "${fn}" tidak dikenal untuk file manager.`);
      },
    });
  }, [live, loadDirectory, proto, session.id]);

  useEffect(() => {
    let cancelled = false;
    const controller = new AbortController();

    const show = (next, message = '') => {
      if (cancelled) return;
      setStatus(next);
      setDetail(message);
      update(session.id, next);
    };

    async function connectAndLoad() {
      show('Menghubungkan', `Membuka koneksi ${badge} ke ${destination(session.profile)}…`);
      try {
        const resp = await fetch(gatewayUrl('/api/files/connect'), {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify(buildConnectPayload()),
          signal: controller.signal,
        });
        if (!resp.ok) {
          const msg = (await resp.text()).trim() || `Gagal terhubung ke ${badge}.`;
          show('Gagal terhubung', msg);
          return;
        }
        const data = await resp.json();
        if (cancelled) {
          fetch(gatewayUrl('/api/files/disconnect'), {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ token: data.token }),
            keepalive: true,
          }).catch(() => {});
          return;
        }
        tokenRef.current = data.token;
        show('Terhubung');
        await loadDirectory(data.rootPath || (proto === 's3' ? '' : '/'), data.token);
      } catch (error) {
        if (cancelled || error?.name === 'AbortError') return;
        show('Gagal terhubung', String(error?.message || error));
      }
    }

    connectAndLoad();

    return () => {
      cancelled = true;
      clearTimeout(bannerTimerRef.current);
      controller.abort();
      const activeToken = tokenRef.current;
      tokenRef.current = '';
      if (activeToken) {
        fetch(gatewayUrl('/api/files/disconnect'), {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ token: activeToken }),
          keepalive: true,
        }).catch(() => {});
      }
    };
  }, [session, proto, badge, reconnectTick, update, loadDirectory, buildConnectPayload]);

  const deferredFilter = useDeferredValue(filterText);
  const sortedEntries = useMemo(() => {
    const q = deferredFilter.trim().toLowerCase();
    const visibleItems = q
      ? entries.filter(item => (item.name || '').toLowerCase().includes(q))
      : entries;
    return sortFileEntries(visibleItems, sortCol, sortDir);
  }, [entries, deferredFilter, sortCol, sortDir]);

  const toggleSort = (col) => {
    const nextDir = sortCol === col && sortDir === 'ascending' ? 'descending' : 'ascending';
    setSortCol(col);
    setSortDir(nextDir);
    setLiveStatus(`Diurutkan berdasarkan ${col}, ${nextDir}, ${sortedEntries.length} baris`);
  };

  const reconnectSessionSilently = React.useCallback(async () => {
    const resp = await fetch(gatewayUrl('/api/files/connect'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(buildConnectPayload()),
    });
    if (!resp.ok) {
      const parsed = await parseTransferError(resp, `Gagal menyambungkan ulang sesi ${badge}.`);
      const err = new Error(parsed.message);
      err.status = resp.status;
      throw err;
    }
    const data = await resp.json();
    const oldToken = tokenRef.current;
    tokenRef.current = data.token;
    if (oldToken && oldToken !== data.token) {
      fetch(gatewayUrl('/api/files/disconnect'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token: oldToken }),
        keepalive: true,
      }).catch(() => {});
    }
    setStatus('Terhubung');
    setDetail('');
    update(session.id, 'Terhubung');
    return data.token;
  }, [badge, buildConnectPayload, session.id, update]);

  const waitForSignalRecovery = React.useCallback((delayMs, onWaitingMessage) => {
    recoveryWaitRef.current?.cancel?.();
    return new Promise((resolve) => {
      let finished = false;
      let timer = null;
      const cleanup = () => {
        clearTimeout(timer);
        if (typeof window !== 'undefined') {
          window.removeEventListener('online', handleOnline);
        }
        if (recoveryWaitRef.current === controller) {
          recoveryWaitRef.current = null;
        }
      };
      const done = (result) => {
        if (finished) return;
        finished = true;
        cleanup();
        resolve(result);
      };
      const schedule = (waitMs) => {
        clearTimeout(timer);
        timer = setTimeout(() => done('retry'), waitMs);
      };
      const handleOnline = () => {
        onWaitingMessage?.('Sinyal kembali terdeteksi — melanjutkan transfer dalam 1,5 dtk…');
        schedule(1500);
      };
      const controller = {
        triggerNow: () => done('now'),
        cancel: () => done('cancelled'),
      };
      recoveryWaitRef.current = controller;
      if (typeof window !== 'undefined') {
        window.addEventListener('online', handleOnline);
      }
      if (typeof navigator !== 'undefined' && navigator.onLine === false) {
        onWaitingMessage?.('Sinyal terputus — menunggu jaringan stabil untuk melanjutkan…');
      } else {
        schedule(delayMs);
      }
    });
  }, []);

  const startProgressPoller = React.useCallback(({
    getToken,
    label,
    totalSize,
    baselineLoaded = 0,
    startedAt,
    verb,
    arrow = '↓',
    batchSuffix = '',
  }) => {
    let latestLoaded = baselineLoaded;
    let latestTotal = totalSize;

    const render = (loadedBytes, knownTotalBytes) => {
      latestLoaded = Math.max(latestLoaded, Number(loadedBytes) || 0);
      latestTotal = Math.max(latestTotal, Number(knownTotalBytes) || 0);
      const elapsedMs = Date.now() - startedAt;
      const metrics = computeTransferMetrics({
        loadedBytes: latestLoaded,
        totalBytes: latestTotal,
        elapsedMs,
      });
      const elapsedSec = Math.max(1, Math.round(elapsedMs / 1000));
      let text;
      if (metrics.loaded > 0 && metrics.knownTotal) {
        const speedText = metrics.speedBps > 0 ? ` · ${formatBytes(metrics.speedBps)}/d` : '';
        text = `${verb} ${label}${batchSuffix} — ${formatBytes(metrics.loaded)} / ${formatBytes(metrics.total)} (${metrics.percent}%)${speedText}`;
      } else if (metrics.loaded > 0) {
        const speedText = metrics.speedBps > 0 ? ` · ${formatBytes(metrics.speedBps)}/d` : '';
        text = `${verb} ${label}${batchSuffix} — ${formatBytes(metrics.loaded)}${speedText}`;
      } else if (metrics.knownTotal) {
        text = `Menyiapkan ${verb.toLowerCase()} ${label}${batchSuffix} (${formatBytes(metrics.total)}) · ${elapsedSec} dtk…`;
      } else {
        text = `${verb} ${label}${batchSuffix} · ${elapsedSec} dtk…`;
      }
      showBanner({
        kind: 'progress',
        text,
        percent: metrics.percent,
      });
      updateAppIconProgress({
        active: true,
        percent: metrics.percent,
        label,
        arrow,
      });
    };

    render(baselineLoaded, totalSize);
    clearInterval(progressPollRef.current);
    progressPollRef.current = setInterval(() => {
      const tok = getToken();
      if (!tok) return;
      fetch(gatewayUrl('/api/files/progress'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token: tok }),
      })
        .then(r => (r.ok ? r.json() : null))
        .then(data => {
          if (data && data.active) {
            render(data.loadedBytes, data.totalBytes || latestTotal);
          } else {
            render(latestLoaded, latestTotal);
          }
        })
        .catch(() => {});
    }, 250);

    return {
      stop: () => clearInterval(progressPollRef.current),
      snapshot: () => ({ loadedBytes: latestLoaded, totalBytes: latestTotal }),
      setBaseline: (nextLoaded) => {
        latestLoaded = Math.max(latestLoaded, Number(nextLoaded) || 0);
      },
    };
  }, [showBanner, updateAppIconProgress]);

  const executeDownload = async (entry, targetMode, targetDir, existingResume = null) => {
    const initialToken = tokenRef.current;
    if ((!initialToken && !existingResume) || entry.isDir) return;
    if (downloadingPaths[entry.path]) return;

    const totalSize = Number(entry.size) || existingResume?.totalSize || 0;
    const transferId = existingResume?.transferId || makeTransferId();
    const useFolder = targetMode === 'folder' && Boolean(String(targetDir || '').trim());
    const cleanDir = useFolder ? String(targetDir).trim() : '';
    const startedAt = Date.now();
    let knownLoaded = existingResume?.loadedBytes || 0;
    let isResume = Boolean(existingResume?.transferId);

    clearTimeout(errorFlashTimerRef.current);
    clearInterval(progressPollRef.current);
    setPausedTransfer(null);
    setDownloadingPaths(prev => ({ ...prev, [entry.path]: true }));

    const maxAutoRetries = 3;
    try {
      for (let attempt = 0; attempt <= maxAutoRetries; attempt += 1) {
        if (!mountedRef.current) return;
        let activeToken = tokenRef.current;
        if (!activeToken || isResume) {
          try {
            activeToken = await reconnectSessionSilently();
          } catch (recErr) {
            if (!isTransientTransferError(recErr?.status || 0, recErr?.message, typeof navigator === 'undefined' || navigator.onLine) || attempt >= maxAutoRetries) {
              throw Object.assign(new Error(String(recErr?.message || recErr)), { loadedBytes: knownLoaded });
            }
            const waitPct = totalSize > 0 ? Math.min(100, Math.round((knownLoaded / totalSize) * 100)) : null;
            updateAppIconProgress({ paused: true, percent: waitPct, label: entry.name, arrow: '↓' });
            showBanner({
              kind: 'warning',
              text: `Menyambung ulang untuk melanjutkan ${entry.name}${waitPct !== null ? ` (${waitPct}%)` : ''}…`,
              waitingRetry: true,
            });
            const outcome = await waitForSignalRecovery(transferRetryDelayMs(attempt), (msg) => {
              showBanner({ kind: 'warning', text: `${msg} (${entry.name})`, waitingRetry: true });
            });
            if (outcome === 'cancelled' || !mountedRef.current) return;
            continue;
          }
        }

        const poller = startProgressPoller({
          getToken: () => tokenRef.current,
          label: entry.name,
          totalSize,
          baselineLoaded: knownLoaded,
          startedAt,
          verb: isResume ? 'Melanjutkan' : 'Mengunduh',
          arrow: '↓',
        });

        try {
          const resp = await fetch(gatewayUrl('/api/files/download'), {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({
              token: activeToken,
              path: entry.path,
              size: totalSize,
              downloadDir: cleanDir,
              transferId,
              resume: isResume,
            }),
          });
          if (!resp.ok) {
            const parsed = await parseTransferError(resp, `Gagal mengunduh ${entry.name}`);
            poller.stop();
            const snap = poller.snapshot();
            knownLoaded = Math.max(knownLoaded, parsed.loadedBytes || snap.loadedBytes);
            const err = new Error(parsed.message);
            err.status = resp.status;
            err.loadedBytes = knownLoaded;
            throw err;
          }
          poller.stop();
          if (useFolder) {
            const savedInfo = await resp.json();
            showBanner({
              kind: 'done',
              text: `Berhasil mengunduh ${savedInfo.fileName || entry.name} (${formatBytes(savedInfo.size)}) ke ${savedInfo.path}`,
              revealPath: savedInfo.path,
            }, 7000);
          } else {
            const blob = await resp.blob();
            const objUrl = URL.createObjectURL(blob);
            const a = document.createElement('a');
            a.href = objUrl;
            a.download = entry.name;
            document.body.appendChild(a);
            a.click();
            a.remove();
            setTimeout(() => URL.revokeObjectURL(objUrl), 5000);
            showBanner({ kind: 'done', text: `Berhasil mengunduh ${entry.name} (${formatBytes(blob.size)}).` }, 4200);
          }
          updateAppIconProgress({ active: false });
          return;
        } catch (err) {
          poller.stop();
          const snap = poller.snapshot();
          knownLoaded = Math.max(knownLoaded, Number(err?.loadedBytes) || snap.loadedBytes || 0);
          const transient = isTransientTransferError(
            err?.status ?? 0,
            err?.message || String(err),
            typeof navigator === 'undefined' || navigator.onLine,
          );
          if (!transient || attempt >= maxAutoRetries) {
            err.loadedBytes = knownLoaded;
            err.transient = transient;
            throw err;
          }
          isResume = true;
          const waitPct = totalSize > 0 ? Math.min(100, Math.round((knownLoaded / totalSize) * 100)) : null;
          const waitDelay = transferRetryDelayMs(attempt);
          updateAppIconProgress({ paused: true, percent: waitPct, label: entry.name, arrow: '↓' });
          showBanner({
            kind: 'warning',
            text: `Kendala jaringan saat mengunduh ${entry.name}${waitPct !== null ? ` (${waitPct}%)` : ''}. Melanjutkan otomatis dalam ${Math.round(waitDelay / 1000)} dtk…`,
            waitingRetry: true,
          });
          const outcome = await waitForSignalRecovery(waitDelay, (msg) => {
            showBanner({
              kind: 'warning',
              text: `${msg} (${entry.name}${waitPct !== null ? ` · ${waitPct}%` : ''})`,
              waitingRetry: true,
            });
          });
          if (outcome === 'cancelled' || !mountedRef.current) {
            fetch(gatewayUrl('/api/files/download/discard'), {
              method: 'POST',
              headers: { 'Content-Type': 'application/json' },
              body: JSON.stringify({ transferId, downloadDir: cleanDir }),
            }).catch(() => {});
            updateAppIconProgress({ active: false });
            showBanner({ kind: 'error', text: `Unduhan ${entry.name} dibatalkan.` }, 3200);
            return;
          }
        }
      }
    } catch (error) {
      const loaded = Number(error?.loadedBytes) || knownLoaded;
      const reason = String(error?.message || error);
      const transient = error?.transient ?? isTransientTransferError(error?.status ?? 0, reason, typeof navigator === 'undefined' || navigator.onLine);
      if (transient) {
        const pausedPct = totalSize > 0 ? Math.min(100, Math.round((loaded / totalSize) * 100)) : null;
        setPausedTransfer({
          kind: 'download',
          entry,
          targetMode,
          targetDir: cleanDir,
          transferId,
          totalSize,
          loadedBytes: loaded,
          reason,
        });
        updateAppIconProgress({ paused: true, percent: pausedPct, label: entry.name, arrow: '↓' });
        showBanner({
          kind: 'warning',
          text: `Unduhan ${entry.name} tertunda${pausedPct !== null ? ` di ${pausedPct}% (${formatBytes(loaded)} / ${formatBytes(totalSize)})` : loaded > 0 ? ` (${formatBytes(loaded)})` : ''}: ${reason}`,
        });
      } else {
        fetch(gatewayUrl('/api/files/download/discard'), {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ transferId, downloadDir: cleanDir }),
        }).catch(() => {});
        showBanner({ kind: 'error', text: reason }, 6000);
        updateAppIconProgress({ active: false, error: true });
        errorFlashTimerRef.current = setTimeout(() => {
          updateAppIconProgress({ active: false });
        }, 1500);
      }
    } finally {
      clearInterval(progressPollRef.current);
      setDownloadingPaths(prev => {
        const next = { ...prev };
        delete next[entry.path];
        return next;
      });
    }
  };

  const openDownloadTargetModal = (entry = null) => {
    const fallbackDir = downloadPref.dir || envDownloadInfo.defaultDir || '';
    const initialMode = downloadPref.mode === 'browser' && !entry
      ? 'browser'
      : (fallbackDir && envDownloadInfo.canPickDir ? 'folder' : 'browser');
    setTargetModalMode(initialMode);
    setTargetModalDir(fallbackDir);
    setTargetModalRemember(downloadPref.mode !== 'ask');
    setModalError('');
    setActionModal({ type: 'download-target', entry });
  };

  const handleDownload = (entry) => {
    const token = tokenRef.current;
    if (!token || entry.isDir || downloadingPaths[entry.path]) return;
    if (!window.__RDP_MOBILE__ && envDownloadInfo.canPickDir && (downloadPref.mode === 'ask' || (downloadPref.mode === 'folder' && !downloadPref.dir))) {
      openDownloadTargetModal(entry);
      return;
    }
    const mode = !window.__RDP_MOBILE__ && downloadPref.mode === 'folder' && downloadPref.dir ? 'folder' : 'browser';
    executeDownload(entry, mode, downloadPref.dir);
  };

  const handlePickDownloadDir = async () => {
    setModalError('');
    setPickingDir(true);
    try {
      const resp = await fetch(gatewayUrl('/api/files/pick-download-dir'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ initialDir: targetModalDir || envDownloadInfo.defaultDir || '' }),
      });
      if (!resp.ok) {
        throw new Error((await resp.text()).trim() || 'Gagal membuka pemilih folder.');
      }
      const data = await resp.json();
      if (!data.cancelled && data.path) {
        setTargetModalMode('folder');
        setTargetModalDir(data.path);
      }
    } catch (error) {
      setModalError(String(error?.message || error));
    } finally {
      setPickingDir(false);
    }
  };

  const handleConfirmDownloadTarget = (event) => {
    event.preventDefault();
    const trimmedDir = targetModalDir.trim();
    if (targetModalMode === 'folder' && !trimmedDir) {
      setModalError('Pilih atau isi folder tujuan unduhan terlebih dahulu.');
      return;
    }
    const pendingEntry = actionModal?.entry || null;
    const nextPref = targetModalRemember || !pendingEntry
      ? {
          mode: !pendingEntry && !targetModalRemember ? 'ask' : targetModalMode,
          dir: trimmedDir || downloadPref.dir,
        }
      : { mode: 'ask', dir: trimmedDir || downloadPref.dir };
    setDownloadPref(nextPref);
    saveDownloadPref(nextPref);
    setActionModal(null);
    setModalError('');
    if (pendingEntry) {
      executeDownload(pendingEntry, targetModalMode, trimmedDir);
    } else {
      showBanner({
        kind: 'done',
        text: nextPref.mode === 'folder'
          ? `Lokasi unduh default diatur ke: ${trimmedDir}`
          : nextPref.mode === 'browser'
            ? 'Unduhan diatur langsung lewat browser.'
            : 'ShellCrab akan menanyakan lokasi setiap kali mengunduh.',
      }, 3200);
    }
  };

  const handleRevealSavedFile = async (revealPath) => {
    if (!revealPath) return;
    try {
      await fetch(gatewayUrl('/api/files/reveal'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ path: revealPath }),
      });
    } catch {}
  };

  const executeUploadBatch = async (files, startIndex = 0, resumeInitial = false, priorLoadedBytes = 0) => {
    const cleanFiles = Array.from(files || []).filter(Boolean);
    if (!tokenRef.current && startIndex === 0 && !resumeInitial) return;
    if (cleanFiles.length === 0) return;

    clearTimeout(errorFlashTimerRef.current);
    clearInterval(progressPollRef.current);
    setPausedTransfer(null);

    const maxAutoRetries = 3;
    let index = startIndex;
    let resumeCurrent = resumeInitial;
    let knownLoaded = priorLoadedBytes;

    try {
      while (index < cleanFiles.length) {
        const file = cleanFiles[index];
        const batchSuffix = cleanFiles.length > 1 ? ` (${index + 1}/${cleanFiles.length})` : '';
        const startedAt = Date.now();
        let fileDone = false;

        for (let attempt = 0; attempt <= maxAutoRetries && !fileDone; attempt += 1) {
          if (!mountedRef.current) return;
          let activeToken = tokenRef.current;
          if (!activeToken || resumeCurrent) {
            try {
              activeToken = await reconnectSessionSilently();
            } catch (recErr) {
              const online = typeof navigator === 'undefined' || navigator.onLine;
              if (!isTransientTransferError(recErr?.status || 0, recErr?.message, online) || attempt >= maxAutoRetries) {
                throw Object.assign(new Error(String(recErr?.message || recErr)), {
                  index,
                  loadedBytes: knownLoaded,
                });
              }
              const waitPct = file.size > 0 ? Math.min(100, Math.round((knownLoaded / file.size) * 100)) : null;
              updateAppIconProgress({ paused: true, percent: waitPct, label: file.name, arrow: '↑' });
              showBanner({
                kind: 'warning',
                text: `Menyambung ulang untuk melanjutkan unggah ${file.name}${batchSuffix}…`,
                waitingRetry: true,
              });
              const outcome = await waitForSignalRecovery(transferRetryDelayMs(attempt), (msg) => {
                showBanner({ kind: 'warning', text: `${msg} (${file.name})`, waitingRetry: true });
              });
              if (outcome === 'cancelled' || !mountedRef.current) return;
              continue;
            }
          }

          const poller = startProgressPoller({
            getToken: () => tokenRef.current,
            label: file.name,
            totalSize: Number(file.size) || 0,
            baselineLoaded: knownLoaded,
            startedAt,
            verb: resumeCurrent ? 'Melanjutkan unggah' : 'Mengunggah',
            arrow: '↑',
            batchSuffix,
          });

          try {
            await postFileUpload(activeToken, currentPath, file, resumeCurrent);
            poller.stop();
            fileDone = true;
            index += 1;
            resumeCurrent = false;
            knownLoaded = 0;
          } catch (err) {
            poller.stop();
            const snap = poller.snapshot();
            knownLoaded = Math.max(knownLoaded, Number(err?.loadedBytes) || snap.loadedBytes || 0);
            const transient = isTransientTransferError(
              err?.status ?? 0,
              err?.message || String(err),
              typeof navigator === 'undefined' || navigator.onLine,
            );
            if (!transient || attempt >= maxAutoRetries) {
              err.index = index;
              err.loadedBytes = knownLoaded;
              err.transient = transient;
              throw err;
            }
            resumeCurrent = true;
            const waitPct = file.size > 0 ? Math.min(100, Math.round((knownLoaded / file.size) * 100)) : null;
            const waitDelay = transferRetryDelayMs(attempt);
            updateAppIconProgress({ paused: true, percent: waitPct, label: file.name, arrow: '↑' });
            showBanner({
              kind: 'warning',
              text: `Kendala jaringan saat mengunggah ${file.name}${batchSuffix}${waitPct !== null ? ` (${waitPct}%)` : ''}. Melanjutkan otomatis dalam ${Math.round(waitDelay / 1000)} dtk…`,
              waitingRetry: true,
            });
            const outcome = await waitForSignalRecovery(waitDelay, (msg) => {
              showBanner({
                kind: 'warning',
                text: `${msg} (${file.name}${batchSuffix})`,
                waitingRetry: true,
              });
            });
            if (outcome === 'cancelled' || !mountedRef.current) {
              updateAppIconProgress({ active: false });
              showBanner({ kind: 'error', text: `Unggahan ${file.name} dibatalkan.` }, 3200);
              return;
            }
          }
        }
      }

      updateAppIconProgress({ active: false });
      showBanner({
        kind: 'done',
        text: cleanFiles.length === 1
          ? `Berhasil mengunggah ${cleanFiles[0].name}.`
          : `${cleanFiles.length} file berhasil diunggah.`,
      }, 3600);
      await loadDirectory(currentPath);
    } catch (error) {
      const failedIdx = Number.isInteger(error?.index) ? error.index : index;
      const failedFile = cleanFiles[failedIdx] || cleanFiles[0];
      const loaded = Number(error?.loadedBytes) || knownLoaded;
      const total = Number(failedFile?.size) || 0;
      const reason = String(error?.message || error);
      const transient = error?.transient ?? isTransientTransferError(error?.status ?? 0, reason, typeof navigator === 'undefined' || navigator.onLine);
      if (transient) {
        const pausedPct = total > 0 ? Math.min(100, Math.round((loaded / total) * 100)) : null;
        setPausedTransfer({
          kind: 'upload',
          files: cleanFiles,
          index: failedIdx,
          loadedBytes: loaded,
          totalSize: total,
          reason,
        });
        updateAppIconProgress({ paused: true, percent: pausedPct, label: failedFile?.name || 'Upload', arrow: '↑' });
        showBanner({
          kind: 'warning',
          text: `Unggahan ${failedFile?.name || 'file'}${cleanFiles.length > 1 ? ` (${failedIdx + 1}/${cleanFiles.length})` : ''} tertunda${pausedPct !== null ? ` di ${pausedPct}%` : ''}: ${reason}`,
        });
      } else {
        showBanner({ kind: 'error', text: reason }, 6000);
        updateAppIconProgress({ active: false, error: true });
        errorFlashTimerRef.current = setTimeout(() => {
          updateAppIconProgress({ active: false });
        }, 1500);
      }
    } finally {
      clearInterval(progressPollRef.current);
    }
  };

  const handleUploadFiles = (fileList) => {
    executeUploadBatch(fileList, 0, false, 0);
  };

  executeDownloadRef.current = executeDownload;
  executeUploadBatchRef.current = executeUploadBatch;

  const resumePausedTransfer = React.useCallback(() => {
    const paused = pausedTransferRef.current;
    if (!paused) return;
    if (paused.kind === 'download') {
      executeDownloadRef.current?.(paused.entry, paused.targetMode, paused.targetDir, paused);
    } else if (paused.kind === 'upload') {
      executeUploadBatchRef.current?.(paused.files, paused.index, true, paused.loadedBytes);
    }
  }, []);

  const discardPausedTransfer = () => {
    const paused = pausedTransferRef.current;
    setPausedTransfer(null);
    updateAppIconProgress({ active: false });
    if (paused?.kind === 'download') {
      fetch(gatewayUrl('/api/files/download/discard'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          transferId: paused.transferId,
          downloadDir: paused.targetMode === 'folder' ? paused.targetDir : '',
        }),
      }).catch(() => {});
    }
    setBanner(null);
  };

  useEffect(() => {
    if (!pausedTransfer || typeof window === 'undefined') return undefined;
    let timer = null;
    const onOnline = () => {
      showBanner({
        kind: 'warning',
        text: `Sinyal kembali stabil — melanjutkan ${pausedTransfer.kind === 'download' ? pausedTransfer.entry.name : pausedTransfer.files[pausedTransfer.index]?.name || 'transfer'}…`,
      });
      clearTimeout(timer);
      timer = setTimeout(() => {
        if (pausedTransferRef.current) {
          resumePausedTransfer();
        }
      }, 1500);
    };
    window.addEventListener('online', onOnline);
    return () => {
      clearTimeout(timer);
      window.removeEventListener('online', onOnline);
    };
  }, [pausedTransfer, resumePausedTransfer, showBanner]);

  const handleCreateFolder = async (event) => {
    event.preventDefault();
    const safe = validateRemoteEntryName(modalValue);
    if (!safe) {
      setModalError('Nama folder tidak valid.');
      return;
    }
    const token = tokenRef.current;
    if (!token) return;
    try {
      const resp = await fetch(gatewayUrl('/api/files/mkdir'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token, path: currentPath, name: safe }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal membuat folder.');
      setActionModal(null);
      showBanner({ kind: 'done', text: `Folder "${safe}" dibuat.` }, 2800);
      await loadDirectory(currentPath);
    } catch (error) {
      setModalError(String(error?.message || error));
    }
  };

  const handleRenameSubmit = async (event) => {
    event.preventDefault();
    const entry = actionModal?.entry;
    const safe = validateRemoteEntryName(modalValue);
    if (!entry || !safe) {
      setModalError('Nama baru tidak valid.');
      return;
    }
    const token = tokenRef.current;
    if (!token) return;
    try {
      const resp = await fetch(gatewayUrl('/api/files/rename'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          token,
          from: entry.path,
          newName: safe,
          isDir: Boolean(entry.isDir),
        }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal mengubah nama.');
      setActionModal(null);
      showBanner({ kind: 'done', text: `Diubah menjadi "${safe}".` }, 2800);
      await loadDirectory(currentPath);
    } catch (error) {
      setModalError(String(error?.message || error));
    }
  };

  const handleDeleteConfirm = async () => {
    const entry = actionModal?.entry;
    const token = tokenRef.current;
    if (!entry || !token) return;
    try {
      const resp = await fetch(gatewayUrl('/api/files/delete'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token, path: entry.path, isDir: Boolean(entry.isDir) }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal menghapus item.');
      setActionModal(null);
      showBanner({ kind: 'done', text: `"${entry.name}" dihapus.` }, 2800);
      await loadDirectory(currentPath);
    } catch (error) {
      setModalError(String(error?.message || error));
    }
  };

  // Built once per listing: transfer progress ticks every 250 ms and must not rebuild thousands of rows.
  const rowActionsRef = useRef(null);
  rowActionsRef.current = { loadDirectory, handleDownload };
  const tableWrapRef = useRef(null);
  const [rowWindow, setRowWindow] = useState({ start: 0, end: 60, height: 45 });
  const windowed = sortedEntries.length > WINDOW_MIN_ROWS;
  const syncRows = React.useCallback(() => {
    const wrap = tableWrapRef.current;
    if (!wrap || wrap.clientHeight === 0) return;
    const height = wrap.querySelector('tr[data-entry]')?.getBoundingClientRect().height || 45;
    const next = visibleRowRange(wrap.scrollTop, wrap.clientHeight, sortedEntries.length, height);
    setRowWindow(prev => (prev.start === next.start && prev.end === next.end && prev.height === height ? prev : { ...next, height }));
  }, [sortedEntries.length]);
  useLayoutEffect(() => {
    if (tableWrapRef.current) tableWrapRef.current.scrollTop = 0;
  }, [currentPath]);
  useLayoutEffect(() => { syncRows(); }, [syncRows, currentPath, visible]);
  useEffect(() => {
    if (!windowed || !tableWrapRef.current) return undefined;
    const observer = new ResizeObserver(syncRows);
    observer.observe(tableWrapRef.current);
    return () => observer.disconnect();
  }, [windowed, syncRows]);
  const rowStart = windowed ? Math.min(rowWindow.start, sortedEntries.length) : 0;
  const rowEnd = windowed ? Math.min(rowWindow.end, sortedEntries.length) : sortedEntries.length;

  const entryRows = useMemo(() => sortedEntries.slice(rowStart, rowEnd).map(entry => {
                const isDownloading = Boolean(downloadingPaths[entry.path]);
                return (
                <tr
                  key={entry.path}
                  data-entry=""
                  className={(entry.isDir ? 'is-dir' : 'is-file') + (isDownloading ? ' is-downloading' : '')}
                  onDoubleClick={() => {
                    if (entry.isDir) {
                      rowActionsRef.current.loadDirectory(entry.path);
                    } else if (!isDownloading) {
                      rowActionsRef.current.handleDownload(entry);
                    }
                  }}
                >
                  <th scope="row" className="fm-name-cell">
                    <button
                      type="button"
                      className="fm-entry-link"
                      disabled={isDownloading}
                      onClick={() => {
                        if (entry.isDir) {
                          rowActionsRef.current.loadDirectory(entry.path);
                        } else {
                          rowActionsRef.current.handleDownload(entry);
                        }
                      }}
                      title={entry.isDir ? `Buka folder ${entry.name}` : isDownloading ? `Sedang mengunduh ${entry.name}…` : `Unduh ${entry.name}`}
                    >
                      {entry.isDir
                        ? <Folder size={16} className="fm-icon-dir" aria-hidden="true"/>
                        : isDownloading
                          ? <Loader2 size={16} className="fm-icon-downloading spin" aria-hidden="true"/>
                          : <FileIcon size={16} className="fm-icon-file" aria-hidden="true"/>}
                      <span>{entry.name}</span>
                      {isDownloading && <span className="fm-downloading-pill">Mengunduh…</span>}
                      {!isDownloading && entry.permissions && <code className="fm-perm">{entry.permissions}</code>}
                    </button>
                  </th>
                  <td className="col-size" data-value={entry.size}>
                    {entry.isDir ? 'Folder' : formatBytes(entry.size)}
                  </td>
                  <td className="col-modified" data-value={entry.modifiedMs || 0}>
                    {formatModifiedDate(entry.modified, entry.modifiedMs)}
                  </td>
                  <td className="col-actions">
                    <div className="fm-row-actions">
                      {!entry.isDir && (
                        <button
                          type="button"
                          className="icon-btn"
                          disabled={isDownloading}
                          title={isDownloading ? 'Sedang mengunduh…' : 'Unduh'}
                          aria-label={isDownloading ? `Sedang mengunduh ${entry.name}` : `Unduh ${entry.name}`}
                          onClick={() => rowActionsRef.current.handleDownload(entry)}
                        >
                          {isDownloading ? <Loader2 size={14} className="spin"/> : <Download size={14}/>}
                        </button>
                      )}
                      <button
                        type="button"
                        className="icon-btn"
                        title="Ubah nama"
                        aria-label={`Ubah nama ${entry.name}`}
                        onClick={() => {
                          setModalValue(entry.name);
                          setModalError('');
                          setActionModal({ type: 'rename', entry });
                        }}
                      >
                        <Pencil size={14}/>
                      </button>
                      <button
                        type="button"
                        className="icon-btn danger-icon"
                        title="Hapus"
                        aria-label={`Hapus ${entry.name}`}
                        onClick={() => {
                          setModalError('');
                          setActionModal({ type: 'delete', entry });
                        }}
                      >
                        <Trash2 size={14}/>
                      </button>
                    </div>
                  </td>
                </tr>
                );
              }), [sortedEntries, downloadingPaths, rowStart, rowEnd]);

  const breadcrumbs = useMemo(() => breadcrumbSegments(currentPath, proto), [currentPath, proto]);
  const canGoUp = proto === 's3' ? currentPath !== '' : currentPath !== '/';

  const sortIcon = (col) => {
    if (sortCol !== col) return <ArrowUpDown size={13} aria-hidden="true" className="sort-icon muted"/>;
    return sortDir === 'ascending'
      ? <ChevronUp size={13} aria-hidden="true" className="sort-icon"/>
      : <ChevronDown size={13} aria-hidden="true" className="sort-icon"/>;
  };

  const badgeClass = proto === 'ftp' && (session.profile.ftpSecurity === 'explicit' || session.profile.ftpSecurity === 'implicit')
    ? 'ftp'
    : proto;

  return <section className="session" hidden={!visible}>
    <div className="session-bar">
      <div className="session-meta" title={destination(session.profile)}>
        <strong>{session.profile.name} <span className={'proto-badge ' + badgeClass}>{badge}</span></strong>
        <span>{destination(session.profile)} · {proto === 's3' ? (currentPath || 'Bucket Root') : currentPath}</span>
      </div>
      <div className="actions">
        <button type="button" disabled={!live || loading} onClick={() => loadDirectory(currentPath)} title="Muat ulang isi folder">
          <RefreshCw size={15} className={loading ? 'spin' : ''}/> <span>Muat ulang</span>
        </button>
        <button type="button" disabled={!live} onClick={() => { setModalValue(''); setModalError(''); setActionModal({ type: 'mkdir' }); }} title="Buat folder baru">
          <FolderPlus size={15}/> <span>Folder baru</span>
        </button>
        <input
          ref={fileInputRef}
          type="file"
          multiple
          hidden
          onChange={(event) => {
            const picked = Array.from(event.target.files || []);
            event.target.value = '';
            if (picked.length > 0) handleUploadFiles(picked);
          }}
        />
        <button type="button" disabled={!live} onClick={() => fileInputRef.current?.click()} title="Unggah file ke folder ini">
          <Upload size={15}/> <span>Unggah</span>
        </button>
        {!window.__RDP_MOBILE__ && envDownloadInfo.canPickDir && (
          <button
            type="button"
            disabled={!live}
            onClick={() => openDownloadTargetModal(null)}
            title={downloadPref.mode === 'folder' && downloadPref.dir ? `Lokasi simpan: ${downloadPref.dir}` : 'Atur lokasi folder penyimpanan hasil unduhan'}
          >
            <FolderDown size={15}/> <span>Tujuan: {formatDownloadLocationLabel({ ...downloadPref, canPickDir: envDownloadInfo.canPickDir })}</span>
          </button>
        )}
        {!live && status === 'Terputus' && (
          <button type="button" className="primary" onClick={() => setReconnectTick(t => t + 1)}>
            <RefreshCw size={15}/> <span>Hubungkan ulang</span>
          </button>
        )}
        <button type="button" className={focusMode ? 'active-btn' : ''} onClick={onToggleFocus} aria-pressed={focusMode} aria-label={focusMode ? 'Keluar mode fokus' : 'Mode fokus penuh'} title={focusMode ? 'Tampilkan header dan tab' : 'Mode fokus'}>
          {focusMode ? <Minimize2 size={15}/> : <Maximize2 size={15}/>}
        </button>
      </div>
    </div>

    {live && (
      <div className="fm-toolbar">
        <button
          type="button"
          className="fm-up-btn"
          disabled={!canGoUp || loading}
          onClick={() => loadDirectory(parentRemotePath(currentPath, proto))}
          title="Naik ke folder induk"
        >
          <ArrowUp size={15}/> <span>Naik</span>
        </button>
        <nav className="fm-breadcrumbs" aria-label="Lokasi folder">
          {breadcrumbs.map((seg, idx) => (
            <React.Fragment key={seg.path || 'root'}>
              {idx > 0 && <span className="fm-sep" aria-hidden="true">/</span>}
              <button
                type="button"
                className={idx === breadcrumbs.length - 1 ? 'current' : ''}
                onClick={() => loadDirectory(seg.path)}
              >
                {seg.label}
              </button>
            </React.Fragment>
          ))}
        </nav>
        <form
          className="fm-path-form"
          onSubmit={(event) => {
            event.preventDefault();
            const target = normalizeRemotePath(pathInput, proto);
            loadDirectory(target);
          }}
        >
          <input
            aria-label="Path direktori"
            value={pathInput}
            onChange={event => setPathInput(event.target.value)}
            placeholder={proto === 's3' ? '/prefix/' : '/path/folder'}
          />
        </form>
        <label className="fm-filter">
          <Search size={14}/>
          <input
            aria-label="Filter file"
            placeholder="Filter…"
            value={filterText}
            onChange={event => setFilterText(event.target.value)}
          />
        </label>
      </div>
    )}

    {banner && (
      <div className={'transfer-bar ' + banner.kind} role="status">
        <div className="transfer-bar-main">
          {banner.kind === 'progress' && <Loader2 size={15} className="spin" aria-hidden="true"/>}
          <span>{banner.text}</span>
        </div>
        <div className="transfer-bar-actions">
          {banner.waitingRetry && recoveryWaitRef.current && (
            <>
              <button type="button" className="primary" onClick={() => recoveryWaitRef.current?.triggerNow?.()}>
                <RefreshCw size={13}/> Coba Sekarang
              </button>
              <button type="button" onClick={() => recoveryWaitRef.current?.cancel?.()}>
                Batalkan
              </button>
            </>
          )}
          {!banner.waitingRetry && pausedTransfer && (
            <>
              <button type="button" className="primary" onClick={resumePausedTransfer}>
                <RefreshCw size={13}/> Lanjutkan
              </button>
              <button type="button" onClick={discardPausedTransfer}>
                Batalkan
              </button>
            </>
          )}
          {banner.revealPath && !window.__RDP_MOBILE__ && (
            <button type="button" onClick={() => handleRevealSavedFile(banner.revealPath)}>
              <FolderOpen size={13}/> Buka Folder
            </button>
          )}
          {!banner.waitingRetry && !pausedTransfer && (
            <button type="button" className="icon-btn" aria-label="Tutup notifikasi" onClick={() => setBanner(null)}>
              <X size={14}/>
            </button>
          )}
        </div>
        {banner.kind === 'progress' && (
          <div className="fm-progress-track" aria-hidden="true">
            <div
              className={'fm-progress-fill' + (typeof banner.percent === 'number' ? '' : ' indeterminate')}
              style={typeof banner.percent === 'number' ? { width: `${banner.percent}%` } : undefined}
            />
          </div>
        )}
      </div>
    )}

    {truncated && (
      <div className="transfer-bar ready" role="status">
        <span>Menampilkan 1.000 objek pertama di prefix ini. Gunakan filter atau subfolder untuk mempersempit hasil.</span>
      </div>
    )}

    <div
      className={'fm-workspace' + (dragOver ? ' drag-over' : '')}
      onDragEnter={(e) => {
        if (!live) return;
        if (e.dataTransfer?.types && !Array.from(e.dataTransfer.types).includes('Files')) return;
        e.preventDefault();
        dragDepthRef.current += 1;
        setDragOver(true);
      }}
      onDragOver={(e) => { if (live) e.preventDefault(); }}
      onDragLeave={() => {
        dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
        if (dragDepthRef.current === 0) setDragOver(false);
      }}
      onDrop={(e) => {
        dragDepthRef.current = 0;
        setDragOver(false);
        if (!live) return;
        e.preventDefault();
        if (e.dataTransfer?.files?.length) {
          handleUploadFiles(e.dataTransfer.files);
        }
      }}
    >
      <div className="sr-only" role="status">{liveStatus}</div>
      {live && (
        <div className="fm-table-wrap" ref={tableWrapRef} onScroll={windowed ? syncRows : undefined} tabIndex={0} role="region" aria-labelledby={captionId}>
          <table className="fm-table">
            <caption id={captionId} className="sr-only">
              Daftar file {badge} di {currentPath || '/'}
            </caption>
            <thead>
              <tr>
                <th scope="col" aria-sort={sortCol === 'name' ? sortDir : undefined}>
                  <button type="button" aria-description="Sortable" onClick={() => toggleSort('name')}>
                    <span>Nama</span> {sortIcon('name')}
                  </button>
                </th>
                <th scope="col" className="col-size" aria-sort={sortCol === 'size' ? sortDir : undefined}>
                  <button type="button" aria-description="Sortable" onClick={() => toggleSort('size')}>
                    <span>Ukuran</span> {sortIcon('size')}
                  </button>
                </th>
                <th scope="col" className="col-modified" aria-sort={sortCol === 'modified' ? sortDir : undefined}>
                  <button type="button" aria-description="Sortable" onClick={() => toggleSort('modified')}>
                    <span>Diubah</span> {sortIcon('modified')}
                  </button>
                </th>
                <th scope="col" className="col-actions">Aksi</th>
              </tr>
            </thead>
            <tbody>
              {sortedEntries.length === 0 ? (
                <tr className="fm-empty-row">
                  <td colSpan={4}>
                    {loading ? 'Memuat daftar file…' : filterText ? 'Tidak ada item yang cocok dengan filter.' : 'Folder ini kosong.'}
                  </td>
                </tr>
              ) : <>
                {rowStart > 0 && <tr aria-hidden="true" style={{ height: rowStart * rowWindow.height }}/>}
                {entryRows}
                {rowEnd < sortedEntries.length && <tr aria-hidden="true" style={{ height: (sortedEntries.length - rowEnd) * rowWindow.height }}/>}
              </>}
            </tbody>
          </table>
        </div>
      )}

      {dragOver && (
        <div className="drop-overlay" aria-hidden="true">
          <Upload size={34}/>
          <strong>Lepaskan file untuk diunggah ke {currentPath || '/'}</strong>
          <span>File akan dikirim langsung melalui {badge}.</span>
        </div>
      )}

      {!live && (
        <div className="session-message overlay">
          <Folder size={28}/>
          <h2>{status}</h2>
          <p>{detail || `Menyiapkan koneksi ${badge}…`}</p>
          {status === 'Gagal terhubung' && (
            <button type="button" className="primary" onClick={() => setReconnectTick(t => t + 1)}>
              <RefreshCw size={15}/> Coba lagi
            </button>
          )}
        </div>
      )}
    </div>

    {actionModal?.type === 'mkdir' && (
      <ModalDialog title="Folder baru" subtitle={`Buat di ${currentPath || '/'}`} close={() => setActionModal(null)}>
        <form onSubmit={handleCreateFolder}>
          <label>
            Nama folder
            <input autoFocus required placeholder="backup-baru" value={modalValue} onChange={e => setModalValue(e.target.value)}/>
          </label>
          {modalError && <p role="alert" className="form-error">{modalError}</p>}
          <footer>
            <button type="button" onClick={() => setActionModal(null)}>Batal</button>
            <button type="submit" className="primary">Buat folder</button>
          </footer>
        </form>
      </ModalDialog>
    )}

    {actionModal?.type === 'rename' && (
      <ModalDialog title="Ubah nama" subtitle={actionModal.entry.name} close={() => setActionModal(null)}>
        <form onSubmit={handleRenameSubmit}>
          <label>
            Nama baru
            <input autoFocus required value={modalValue} onChange={e => setModalValue(e.target.value)}/>
          </label>
          {modalError && <p role="alert" className="form-error">{modalError}</p>}
          <footer>
            <button type="button" onClick={() => setActionModal(null)}>Batal</button>
            <button type="submit" className="primary">Simpan</button>
          </footer>
        </form>
      </ModalDialog>
    )}

    {actionModal?.type === 'download-target' && (
      <ModalDialog
        title={actionModal.entry ? `Unduh "${actionModal.entry.name}"` : 'Lokasi Tujuan Unduhan'}
        subtitle={actionModal.entry ? `Ukuran: ${actionModal.entry.size ? formatBytes(actionModal.entry.size) : 'Tidak diketahui'}. Pilih lokasi penyimpanan hasil unduhan.` : 'Tentukan lokasi penyimpanan saat mengunduh file.'}
        close={() => setActionModal(null)}
      >
        <form onSubmit={handleConfirmDownloadTarget}>
          <div className="download-target-options">
            <label className="mode-choice download-mode-item">
              <input
                type="radio"
                name="download-target-mode"
                value="folder"
                checked={targetModalMode === 'folder'}
                onChange={() => setTargetModalMode('folder')}
              />
              <span>Simpan langsung ke folder PC</span>
            </label>
            <label className="mode-choice download-mode-item">
              <input
                type="radio"
                name="download-target-mode"
                value="browser"
                checked={targetModalMode === 'browser'}
                onChange={() => setTargetModalMode('browser')}
              />
              <span>Unduh standar browser</span>
            </label>
          </div>
          {targetModalMode === 'folder' && (
            <label>
              Folder tujuan di komputer
              <div className="download-dir-row">
                <input
                  value={targetModalDir}
                  onChange={event => setTargetModalDir(event.target.value)}
                  placeholder="C:\Users\Nama\Downloads"
                />
                <button type="button" disabled={pickingDir} onClick={handlePickDownloadDir}>
                  <FolderOpen size={14}/> {pickingDir ? 'Membuka…' : 'Pilih Folder…'}
                </button>
              </div>
            </label>
          )}
          <label className="checkbox-field">
            <input
              type="checkbox"
              checked={targetModalRemember}
              onChange={event => setTargetModalRemember(event.target.checked)}
            />
            <span>Simpan sebagai default (langsung unduh tanpa bertanya lagi)</span>
          </label>
          {actionModal.entry && Number(actionModal.entry.size) > 256 * 1024 * 1024 && (
            <p className="appearance-hint">File berukuran besar ({formatBytes(actionModal.entry.size)}). Gunakan "Simpan langsung ke folder PC" agar streaming langsung ke disk hingga 16 GB dengan RAM ringan.</p>
          )}
          {modalError && <p role="alert" className="form-error">{modalError}</p>}
          <footer>
            <button type="button" onClick={() => setActionModal(null)}>Batal</button>
            <button type="submit" className="primary">
              {actionModal.entry ? <><Download size={14}/> Mulai Unduh</> : 'Simpan Pengaturan'}
            </button>
          </footer>
        </form>
      </ModalDialog>
    )}

    {actionModal?.type === 'delete' && (
      <ModalDialog
        title={actionModal.entry.isDir ? 'Hapus folder?' : 'Hapus file?'}
        subtitle={`Item "${actionModal.entry.name}" akan dihapus permanen dari server.`}
        close={() => setActionModal(null)}
      >
        {modalError && <p role="alert" className="form-error">{modalError}</p>}
        <footer>
          <button type="button" onClick={() => setActionModal(null)}>Batal</button>
          <button type="button" className="danger primary" onClick={handleDeleteConfirm}>
            <Trash2 size={15}/> Hapus permanen
          </button>
        </footer>
      </ModalDialog>
    )}
  </section>;
}
