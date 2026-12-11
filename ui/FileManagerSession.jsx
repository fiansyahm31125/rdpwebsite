import React, { useEffect, useId, useMemo, useRef, useState } from 'react';
import { invoke, isTauri } from '@tauri-apps/api/core';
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
  joinRemotePath,
  normalizeRemotePath,
  parentRemotePath,
  protocolBadge,
  protocolOf,
  sortFileEntries,
  validateRemoteEntryName,
} from './protocols';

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

async function postFileUpload(token, remoteDir, file) {
  const meta = {
    token,
    path: remoteDir,
    fileName: file.name || 'file.bin',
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
    throw new Error((await resp.text()).trim() || `Gagal mengunggah ${file.name}`);
  }
  return resp.json();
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

  const live = status === 'Terhubung';

  const updateAppIconProgress = React.useCallback(({ active = false, percent = null, label = '', error = false } = {}) => {
    if (typeof document !== 'undefined') {
      if (!originalTitleRef.current) originalTitleRef.current = document.title || 'ShellCrab';
      const iconEl = document.querySelector('link[rel="icon"]');
      if (iconEl && !originalFaviconRef.current) {
        originalFaviconRef.current = iconEl.getAttribute('href') || '';
      }
      if (active) {
        document.title = percent !== null
          ? `↓ ${percent}% · ${label || 'Mengunduh'} — ShellCrab`
          : `↓ ${label || 'Mengunduh'} — ShellCrab`;
        if (iconEl) iconEl.setAttribute('href', buildProgressFaviconDataUrl(percent, false));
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
        : !active
          ? 'none'
          : percent !== null
            ? 'normal'
            : 'indeterminate';
      invoke('set_taskbar_progress', {
        status: statusStr,
        progress: active && percent !== null ? percent : null,
      }).catch(() => {});
    }
  }, []);

  useEffect(() => {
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
      clearInterval(progressPollRef.current);
      clearTimeout(errorFlashTimerRef.current);
      updateAppIconProgress({ active: false });
    };
  }, [updateAppIconProgress]);

  const showBanner = React.useCallback((next, autoHideMs = 0) => {
    clearTimeout(bannerTimerRef.current);
    setBanner(next);
    if (autoHideMs > 0) {
      bannerTimerRef.current = setTimeout(() => setBanner(null), autoHideMs);
    }
  }, []);

  const loadDirectory = React.useCallback(async (targetPath, tokenOverride) => {
    const token = tokenOverride || tokenRef.current;
    if (!token) return;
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
      const resolved = data.path ?? targetPath;
      setCurrentPath(resolved);
      setPathInput(proto === 's3' ? `/${resolved}` : resolved);
      setEntries(Array.isArray(data.entries) ? data.entries : []);
      setTruncated(Boolean(data.truncated));
      setLiveStatus(`Menampilkan ${Array.isArray(data.entries) ? data.entries.length : 0} item di ${resolved || '/'}`);
    } catch (error) {
      showBanner({ kind: 'error', text: String(error?.message || error) }, 6000);
    } finally {
      setLoading(false);
    }
  }, [proto, showBanner]);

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
          body: JSON.stringify({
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
          }),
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
  }, [session, proto, badge, reconnectTick, update, loadDirectory]);

  const sortedEntries = useMemo(() => {
    const q = filterText.trim().toLowerCase();
    const visibleItems = q
      ? entries.filter(item => (item.name || '').toLowerCase().includes(q))
      : entries;
    return sortFileEntries(visibleItems, sortCol, sortDir);
  }, [entries, filterText, sortCol, sortDir]);

  const toggleSort = (col) => {
    const nextDir = sortCol === col && sortDir === 'ascending' ? 'descending' : 'ascending';
    setSortCol(col);
    setSortDir(nextDir);
    setLiveStatus(`Diurutkan berdasarkan ${col}, ${nextDir}, ${sortedEntries.length} baris`);
  };

  const executeDownload = async (entry, targetMode, targetDir) => {
    const token = tokenRef.current;
    if (!token || entry.isDir) return;
    if (downloadingPaths[entry.path]) return;

    const totalSize = Number(entry.size) || 0;
    const startedAt = Date.now();
    clearTimeout(errorFlashTimerRef.current);
    clearInterval(progressPollRef.current);
    setDownloadingPaths(prev => ({ ...prev, [entry.path]: true }));

    const renderProgress = (loadedBytes, knownTotalBytes) => {
      const elapsedMs = Date.now() - startedAt;
      const metrics = computeTransferMetrics({
        loadedBytes,
        totalBytes: knownTotalBytes || totalSize,
        elapsedMs,
      });
      const elapsedSec = Math.max(1, Math.round(elapsedMs / 1000));
      let text;
      if (metrics.loaded > 0 && metrics.knownTotal) {
        const speedText = metrics.speedBps > 0 ? ` · ${formatBytes(metrics.speedBps)}/d` : '';
        text = `Mengunduh ${entry.name} — ${formatBytes(metrics.loaded)} / ${formatBytes(metrics.total)} (${metrics.percent}%)${speedText}`;
      } else if (metrics.loaded > 0) {
        const speedText = metrics.speedBps > 0 ? ` · ${formatBytes(metrics.speedBps)}/d` : '';
        text = `Mengunduh ${entry.name} — ${formatBytes(metrics.loaded)}${speedText}`;
      } else if (metrics.knownTotal) {
        text = `Menyiapkan unduhan ${entry.name} (${formatBytes(metrics.total)}) · ${elapsedSec} dtk…`;
      } else {
        text = `Mengunduh ${entry.name} · ${elapsedSec} dtk…`;
      }
      showBanner({
        kind: 'progress',
        text,
        percent: metrics.percent,
      });
      updateAppIconProgress({
        active: true,
        percent: metrics.percent,
        label: entry.name,
      });
    };

    renderProgress(0, totalSize);
    progressPollRef.current = setInterval(() => {
      fetch(gatewayUrl('/api/files/progress'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token }),
      })
        .then(r => (r.ok ? r.json() : null))
        .then(data => {
          if (data && data.active) {
            renderProgress(data.loadedBytes, data.totalBytes || totalSize);
          } else {
            renderProgress(0, totalSize);
          }
        })
        .catch(() => {});
    }, 250);

    try {
      const useFolder = targetMode === 'folder' && Boolean(String(targetDir || '').trim());
      const resp = await fetch(gatewayUrl('/api/files/download'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          token,
          path: entry.path,
          size: totalSize,
          downloadDir: useFolder ? String(targetDir).trim() : '',
        }),
      });
      if (!resp.ok) {
        throw new Error((await resp.text()).trim() || `Gagal mengunduh ${entry.name}`);
      }
      clearInterval(progressPollRef.current);
      if (useFolder) {
        const savedInfo = await resp.json();
        showBanner({
          kind: 'done',
          text: `Berhasil mengunduh ${savedInfo.fileName || entry.name} (${formatBytes(savedInfo.size)}) ke ${savedInfo.path}`,
          revealPath: savedInfo.path,
        }, 7000);
        updateAppIconProgress({ active: false });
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
        updateAppIconProgress({ active: false });
      }
    } catch (error) {
      clearInterval(progressPollRef.current);
      showBanner({ kind: 'error', text: String(error?.message || error) }, 6000);
      updateAppIconProgress({ active: false, error: true });
      errorFlashTimerRef.current = setTimeout(() => {
        updateAppIconProgress({ active: false });
      }, 1500);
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

  const handleUploadFiles = async (fileList) => {
    const token = tokenRef.current;
    const files = Array.from(fileList || []).filter(Boolean);
    if (!token || files.length === 0) return;
    try {
      for (let i = 0; i < files.length; i += 1) {
        const file = files[i];
        showBanner({
          kind: 'progress',
          text: `Mengunggah ${file.name} (${i + 1}/${files.length})…`,
        });
        await postFileUpload(token, currentPath, file);
      }
      showBanner({
        kind: 'done',
        text: files.length === 1
          ? `Berhasil mengunggah ${files[0].name}.`
          : `${files.length} file berhasil diunggah.`,
      }, 3200);
      await loadDirectory(currentPath);
    } catch (error) {
      showBanner({ kind: 'error', text: String(error?.message || error) }, 6000);
    }
  };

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
          {banner.revealPath && !window.__RDP_MOBILE__ && (
            <button type="button" onClick={() => handleRevealSavedFile(banner.revealPath)}>
              <FolderOpen size={13}/> Buka Folder
            </button>
          )}
          <button type="button" className="icon-btn" aria-label="Tutup notifikasi" onClick={() => setBanner(null)}>
            <X size={14}/>
          </button>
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
        <div className="fm-table-wrap" tabIndex={0} role="region" aria-labelledby={captionId}>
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
              ) : sortedEntries.map(entry => {
                const isDownloading = Boolean(downloadingPaths[entry.path]);
                return (
                <tr
                  key={entry.path}
                  className={(entry.isDir ? 'is-dir' : 'is-file') + (isDownloading ? ' is-downloading' : '')}
                  onDoubleClick={() => {
                    if (entry.isDir) {
                      loadDirectory(entry.path);
                    } else if (!isDownloading) {
                      handleDownload(entry);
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
                          loadDirectory(entry.path);
                        } else {
                          handleDownload(entry);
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
                          onClick={() => handleDownload(entry)}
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
              })}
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
