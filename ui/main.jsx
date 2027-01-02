import React, { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
import { isTauri } from '@tauri-apps/api/core';
import { ArrowUpRight, Cable, ChevronUp, ClipboardCopy, ClipboardPaste, Database, Expand, FolderLock, FolderOpen, FolderPlus, Globe, Laptop, LayoutGrid, Maximize2, Minimize2, Monitor, Palette, PanelLeftClose, PanelLeftOpen, Paperclip, Pencil, Plus, Search, Terminal, Trash2, Upload, X } from 'lucide-react';
import './style.css';
import { UpdateNotice } from './UpdateNotice';
import { WebModeControl } from './WebModeControl';
import { ZoomControl } from './ZoomControl';
import { ShellCrabLogo } from './ShellCrabLogo';
import { SshTerminalSession } from './SshTerminalSession';
import { FileManagerSession } from './FileManagerSession';
import { ChromeCdpSession } from './ChromeCdpSession';
import { AppWindowSession } from './AppWindowSession';
import { DbSession } from './DbSession';
import { ConnectionList, FolderForm, FolderNotEmpty } from './ConnectionList';
import { groupByFolder, moveToFolder, splitItems } from './folders';
import { McpButton, McpDialog } from './McpControl';
import { VaultButton, VaultDialog } from './Vault';
import { GUARDED_CLIPBOARD_MESSAGE, guardRdpClipboard, isGuardedText, offerRemote, rdpRemote, useMcpBridge, vncRemote, watchSentText } from './mcpBridge';
import { DB_PROTOCOLS, PROTOCOLS, defaultPortForProtocol, destination, formatBytes, isDatabaseProtocol, isFileProtocol, protocolBadge, protocolOf, workspaceModeOf } from './protocols';
import { DEFAULT_ZOOM, RDP_RESOLUTIONS, VNC_RESOLUTIONS, ZOOM_LEVELS, computeRdpTargetResolution, computeVncTargetResolution, computeZoomedSize, normalizeZoom } from './zoom';
import {
  VNC_CLIPBOARD_ECHO_WINDOW_MS,
  VNC_RFB_PASTE_DELAY_MS,
  VNC_SSH_PASTE_DELAY_MS,
  isVncPasteShortcut,
  normalizeVncNewlines,
  parseX11Display,
  prepareVncClipboardText,
  sendVncPasteKeys,
} from './vncClipboard';
import { APPEARANCE_KEY, COLOR_MODES, STYLES, applyAppearance, getSystemMode, loadAppearance, resolveEffectiveMode, saveAppearance } from './themes';
import {
  clampTabDragOffset,
  computeTabDropIndex,
  computeTabTranslateX,
  nextSelectedAfterClose,
  orderSessions,
  reconcileTabOrder,
  reorderTabIds,
} from './tabOrder';

const storageKey = 'rdpworkspace.profiles.v1';
const profilesMigratedKey = 'rdpworkspace.profiles.migrated.v1';
const AUTO_FILE_CLIPBOARD_LIMIT_BYTES = 150 * 1024 * 1024;
const defaults = {
  protocol: 'rdp',
  name: '',
  host: '',
  port: '3389',
  chromeBrowser: 'chrome',
  username: '',
  domain: '',
  fingerprint: '',
  resolution: 'auto',
  vncResolution: 'auto',
  zoom: DEFAULT_ZOOM,
  viewOnly: false,
  useSsh: false,
  sshHost: '',
  sshPort: '22',
  database: '',
  readOnly: false,
  appProcess: '',
  appInputMode: 'compatible',
  appNoHoverCursorHijack: true,
  appCdpPort: '9333',
  sshUsername: '',
  sshFingerprint: '',
  privateKey: '',
  initialPath: '',
  ftpSecurity: 'plain',
  insecureTls: false,
  webdavUrl: '',
  s3Bucket: '',
  s3Region: 'us-east-1',
  s3Endpoint: '',
  s3AccessKey: '',
  s3PathStyle: false,
  s3Prefix: '',
  terminalFontSize: 14,
  savePassword: false,
  savedPassword: '',
  savedSshPassword: '',
  savedSessionToken: '',
  folderId: '',
};
let remoteModules;

async function uploadFileViaSsh(session, file) {
  const { profile } = session;
  const meta = {
    ssh_host: profile.host,
    ssh_port: Number(profile.sshPort || 22),
    ssh_username: profile.sshUsername || '',
    ssh_password: session.sshPassword || '',
    ssh_fingerprint: profile.sshFingerprint || '',
    file_name: file.name || 'file',
  };
  const metaBytes = new TextEncoder().encode(JSON.stringify(meta));
  const lenPrefix = new Uint8Array(4);
  new DataView(lenPrefix.buffer).setUint32(0, metaBytes.length, false);
  const body = new Blob([lenPrefix, metaBytes, file]);
  const response = await fetch(gatewayUrl('/api/ssh-upload'), {
    method: 'POST',
    headers: { 'Content-Type': 'application/octet-stream' },
    body,
  });
  if (!response.ok) {
    throw new Error((await response.text()).trim() || `Gagal mengirim ${file.name}`);
  }
  return response.json();
}

function gatewayUrl(path) {
  return new URL(path, window.__RDP_GATEWAY__ || location.href);
}

const mcpAvailable = !window.__RDP_MOBILE__;
const mcpBridgeUrl = gatewayUrl('/api/mcp/bridge').href.replace(/^http/, 'ws');
const mcpEndpoint = gatewayUrl('/api/mcp').href;
const vaultEndpoint = gatewayUrl('/api/vault').href;

function normalizeProfiles(list) {
  if (!Array.isArray(list)) return [];
  return list
    .filter(profile => profile && typeof profile === 'object')
    .map(profile => (
      profile.resolution === '1600x900' && profile.resolutionPinned !== true
        ? { ...profile, resolution: 'auto' }
        : profile
    ));
}

function readProfiles() {
  try {
    return normalizeProfiles(JSON.parse(localStorage.getItem(storageKey)));
  } catch { return []; }
}

function writeProfilesCache(next) {
  try {
    localStorage.setItem(storageKey, JSON.stringify(next));
    return true;
  } catch {
    return false;
  }
}

async function fetchSharedProfiles() {
  const response = await fetch(gatewayUrl('/api/profiles'), { cache: 'no-store' });
  if (!response.ok) return null;
  return normalizeProfiles(await response.json());
}

async function saveSharedProfiles(next) {
  const response = await fetch(gatewayUrl('/api/profiles'), {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(next),
  });
  if (!response.ok) {
    throw new Error((await response.text()).trim() || 'Gagal menyimpan koneksi.');
  }
}

async function fetchSharedAppearance() {
  const response = await fetch(gatewayUrl('/api/appearance'), { cache: 'no-store' });
  if (!response.ok) return null;
  return response.json();
}

async function saveSharedAppearance(next) {
  const response = await fetch(gatewayUrl('/api/appearance'), {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(next),
  });
  return response.ok;
}

function resolveRdpSize(resolution, element, liteMode = false) {
  const rect = element?.getBoundingClientRect();
  return computeRdpTargetResolution(
    resolution,
    rect?.width,
    rect?.height,
    window.devicePixelRatio || 1,
    liteMode,
  );
}

function RdpSession({ session, visible, update, onZoomChange, onRdpResolutionChange, focusMode, onToggleFocus, liteMode = false }) {
  const liteModeRef = useRef(liteMode);
  liteModeRef.current = liteMode;
  const surfaceWrap = useRef(null);
  const viewportRef = useRef(null);
  const surface = useRef(null);
  const desktopRef = useRef(null);
  const interaction = useRef(null);
  const rdpModuleRef = useRef(null);
  const rdpSessionRef = useRef(null);
  const fileTransferRef = useRef(null);
  const lastSizeRef = useRef(null);
  const lastClipSeqRef = useRef('');
  const pendingAutoPasteRef = useRef(false);
  const syncInFlightRef = useRef(false);
  const dragDepthRef = useRef(0);
  const bannerTimerRef = useRef(null);
  const remoteStageRunRef = useRef(0);
  const activeRemoteBatchRef = useRef('');
  const clipboardWsRef = useRef(null);
  const clipboardModeRef = useRef('staged');
  const offerIdRef = useRef(0);
  const offeredFilesRef = useRef(null);
  const activeVirtualTransferRef = useRef(null);
  const virtualFetchQueueRef = useRef(Promise.resolve());
  const cancelledTransfersRef = useRef(new Set());
  const [rdpResolution, setRdpResolution] = useState(() => session.profile.resolution || 'auto');
  const rdpResolutionRef = useRef(rdpResolution);
  rdpResolutionRef.current = rdpResolution;
  const [scaleMode, setScaleMode] = useState('fit');
  const scaleModeRef = useRef(scaleMode);
  scaleModeRef.current = scaleMode;
  const [zoom, setZoom] = useState(() => normalizeZoom(session.profile.zoom));
  const [activeSize, setActiveSize] = useState(null);
  const [sessionColorDepth, setSessionColorDepth] = useState(() => (liteMode ? 16 : 32));
  const [status, setStatus] = useState('Menghubungkan');
  const [detail, setDetail] = useState('');
  const [transferBanner, setTransferBanner] = useState(null);
  const [hasRemoteClipboard, setHasRemoteClipboard] = useState(false);
  const [dragOver, setDragOver] = useState(false);
  const live = status === 'Terhubung';

  const showBanner = React.useCallback((next, autoHideMs = 0) => {
    clearTimeout(bannerTimerRef.current);
    setTransferBanner(next);
    if (autoHideMs > 0) {
      bannerTimerRef.current = setTimeout(() => setTransferBanner(null), autoHideMs);
    }
  }, []);

  const handleZoomChange = React.useCallback((nextZoom) => {
    const normalized = normalizeZoom(nextZoom);
    setZoom(normalized);
    onZoomChange?.(session.profile.id, normalized);
  }, [onZoomChange, session.profile.id]);

  const handleResolutionChange = React.useCallback((nextResolution) => {
    const value = String(nextResolution || 'auto');
    setRdpResolution(value);
    onRdpResolutionChange?.(session.profile.id, value);
  }, [onRdpResolutionChange, session.profile.id]);

  const uploadClipboardSnapshotFiles = React.useCallback(async (snapshot, autoPaste) => {
    const provider = fileTransferRef.current;
    if (!provider || !snapshot?.token || !Array.isArray(snapshot.files) || snapshot.files.length === 0) return;
    const fileEntries = snapshot.files.filter(entry => !entry.isDirectory);
    showBanner({
      kind: 'progress',
      text: `Menyiapkan ${fileEntries.length || snapshot.files.length} file dari clipboard lokal…`,
    });
    const dropped = [];
    for (const entry of snapshot.files) {
      if (entry.isDirectory) {
        dropped.push({
          file: null,
          name: entry.name,
          size: 0,
          lastModified: entry.lastModified || 0,
          path: entry.path || undefined,
          isDirectory: true,
        });
        continue;
      }
      const fileUrl = gatewayUrl('/api/clipboard/file');
      fileUrl.searchParams.set('token', snapshot.token);
      fileUrl.searchParams.set('index', String(entry.index));
      const resp = await fetch(fileUrl, { cache: 'no-store' });
      if (!resp.ok) {
        throw new Error((await resp.text()).trim() || `Gagal membaca ${entry.name}`);
      }
      const blob = await resp.blob();
      const file = new File([blob], entry.name, { lastModified: entry.lastModified || Date.now() });
      dropped.push({
        file,
        name: entry.name,
        size: file.size,
        lastModified: file.lastModified,
        path: entry.path || undefined,
        isDirectory: false,
      });
    }
    pendingAutoPasteRef.current = Boolean(autoPaste);
    const { completion } = provider.uploadFiles(dropped);
    completion.catch(() => {});
    const count = fileEntries.length || dropped.length;
    showBanner({
      kind: 'ready',
      text: `${count} file siap di clipboard RDP — tekan Ctrl+V di Explorer/Desktop RDP.`,
    });
  }, [showBanner]);

  const syncLocalClipboard = React.useCallback(async ({ autoPaste = false, manual = false, forceFiles = false } = {}) => {
    if (!live || syncInFlightRef.current) return;
    syncInFlightRef.current = true;
    try {
      const response = await fetch(gatewayUrl('/api/clipboard/local'), { cache: 'no-store' }).catch(() => null);
      if (response?.ok) {
        const data = await response.json();
        const unchanged = !manual && !forceFiles && data?.sequence && data.sequence === lastClipSeqRef.current;
        if (unchanged) return;
        if (data?.sequence) lastClipSeqRef.current = data.sequence;

        if (data?.kind === 'files' && Array.isArray(data.files) && data.files.length > 0) {
          const fileCount = data.files.filter(item => !item.isDirectory).length || data.files.length;
          if (!manual && !forceFiles && (data.totalBytes || 0) > AUTO_FILE_CLIPBOARD_LIMIT_BYTES) {
            showBanner({
              kind: 'large-files',
              text: `${fileCount} file di clipboard (${formatBytes(data.totalBytes)}) siap dikirim ke RDP.`,
              largeSnapshot: data,
            });
            return;
          }
          await uploadClipboardSnapshotFiles(data, autoPaste);
          return;
        }

        if (data?.kind === 'text' && typeof data.text === 'string' && data.text.length > 0) {
          if (isGuardedText(data.text)) {
            showBanner({ kind: 'error', text: GUARDED_CLIPBOARD_MESSAGE }, 5000);
            return;
          }
          const liveSession = rdpSessionRef.current;
          const ClipboardData = rdpModuleRef.current?.Backend?.ClipboardData;
          if (liveSession && ClipboardData) {
            const clip = new ClipboardData();
            clip.addText('text/plain', data.text);
            await liveSession.onClipboardPaste(clip);
            if (autoPaste) {
              setTimeout(() => interaction.current?.ctrlV(), 120);
            }
            if (manual) {
              showBanner({ kind: 'done', text: 'Teks clipboard dikirim ke RDP.' }, 2600);
            }
            return;
          }
        }
      }

      if (manual && interaction.current) {
        await interaction.current.sendClipboardData();
        if (autoPaste) {
          setTimeout(() => interaction.current?.ctrlV(), 120);
        }
        showBanner({ kind: 'done', text: 'Clipboard browser dikirim ke RDP.' }, 2600);
      }
    } catch (error) {
      if (manual) {
        showBanner({
          kind: 'error',
          text: `Gagal mengirim clipboard: ${String(error?.backtrace?.() || error?.message || error)}`,
        }, 6000);
      }
    } finally {
      syncInFlightRef.current = false;
    }
  }, [live, showBanner, uploadClipboardSnapshotFiles]);

  const pickFilesForRdp = React.useCallback(async () => {
    const provider = fileTransferRef.current;
    if (!provider || !live) return;
    try {
      const files = await provider.showFilePicker({ multiple: true });
      if (!files || files.length === 0) return;
      pendingAutoPasteRef.current = false;
      const { completion } = provider.uploadFiles(files);
      completion.catch(() => {});
      showBanner({
        kind: 'ready',
        text: `${files.length} file siap di clipboard RDP — klik folder/Desktop di RDP lalu tekan Ctrl+V.`,
      });
    } catch (error) {
      showBanner({
        kind: 'error',
        text: `Gagal menyiapkan file: ${String(error?.message || error)}`,
      }, 6000);
    }
  }, [live, showBanner]);

  const stageRemoteRdpFiles = React.useCallback(async (files) => {
    const provider = fileTransferRef.current;
    if (!provider || !Array.isArray(files) || files.length === 0) return;

    const runId = ++remoteStageRunRef.current;
    const prevBatch = activeRemoteBatchRef.current;
    activeRemoteBatchRef.current = '';
    const abortBatch = (batchId) => {
      if (!batchId) return;
      fetch(gatewayUrl('/api/clipboard/remote/abort'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ batchId }),
      }).catch(() => {});
    };
    if (prevBatch) abortBatch(prevBatch);

    const fileEntries = files.filter(file => !file.isDirectory);
    const totalBytes = fileEntries.reduce((sum, file) => sum + (Number(file.size) || 0), 0);
    if (totalBytes > 1024 * 1024 * 1024) {
      showBanner({
        kind: 'error',
        text: 'Ukuran file yang disalin melebihi batas clipboard (1 GB).',
      }, 6000);
      return;
    }

    const directories = files
      .filter(file => file.isDirectory)
      .map(file => (file.path ? `${file.path}/${file.name}` : file.name));

    let batchId = '';
    try {
      showBanner({
        kind: 'progress',
        text: `Menyiapkan ${fileEntries.length || files.length} item ke clipboard PC…`,
      });
      const beginResp = await fetch(gatewayUrl('/api/clipboard/remote/begin'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ directories }),
      });
      if (!beginResp.ok) {
        throw new Error((await beginResp.text()).trim() || 'Gagal menyiapkan clipboard lokal.');
      }
      const beginData = await beginResp.json();
      batchId = beginData.batchId || '';
      if (!batchId) throw new Error('Batch clipboard tidak valid.');
      if (remoteStageRunRef.current !== runId) {
        abortBatch(batchId);
        return;
      }
      activeRemoteBatchRef.current = batchId;

      const CHUNK_SIZE = 8 * 1024 * 1024;
      for (let index = 0; index < files.length; index += 1) {
        const file = files[index];
        if (file.isDirectory) continue;
        if (remoteStageRunRef.current !== runId) {
          abortBatch(batchId);
          return;
        }
        showBanner({ kind: 'progress', text: `Menyalin ${file.name} ke clipboard PC…` });
        const { completion } = provider.downloadFile(file, index);
        const blob = await completion;
        if (remoteStageRunRef.current !== runId) {
          abortBatch(batchId);
          return;
        }
        const relPath = file.path ? `${file.path}/${file.name}` : file.name;
        if (blob.size === 0) {
          const chunkUrl = gatewayUrl('/api/clipboard/remote/chunk');
          chunkUrl.searchParams.set('batchId', batchId);
          chunkUrl.searchParams.set('path', relPath);
          chunkUrl.searchParams.set('append', 'false');
          const chunkResp = await fetch(chunkUrl, { method: 'POST', body: new Uint8Array(0) });
          if (!chunkResp.ok) {
            throw new Error((await chunkResp.text()).trim() || `Gagal menyimpan ${file.name}`);
          }
        } else {
          for (let offset = 0; offset < blob.size; offset += CHUNK_SIZE) {
            if (remoteStageRunRef.current !== runId) {
              abortBatch(batchId);
              return;
            }
            const slice = blob.slice(offset, Math.min(blob.size, offset + CHUNK_SIZE));
            const chunkUrl = gatewayUrl('/api/clipboard/remote/chunk');
            chunkUrl.searchParams.set('batchId', batchId);
            chunkUrl.searchParams.set('path', relPath);
            chunkUrl.searchParams.set('append', offset > 0 ? 'true' : 'false');
            const chunkResp = await fetch(chunkUrl, { method: 'POST', body: slice });
            if (!chunkResp.ok) {
              throw new Error((await chunkResp.text()).trim() || `Gagal menyimpan ${file.name}`);
            }
          }
        }
      }

      if (remoteStageRunRef.current !== runId) {
        abortBatch(batchId);
        return;
      }
      const commitResp = await fetch(gatewayUrl('/api/clipboard/remote/commit'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ batchId }),
      });
      if (!commitResp.ok) {
        throw new Error((await commitResp.text()).trim() || 'Gagal menulis file ke clipboard PC.');
      }
      const commitData = await commitResp.json();
      if (activeRemoteBatchRef.current === batchId) activeRemoteBatchRef.current = '';
      if (commitData?.sequence) lastClipSeqRef.current = commitData.sequence;
      const count = Number(commitData?.count) || fileEntries.length || files.length;
      showBanner({
        kind: 'done',
        text: `${count} item siap ditempel di PC — langsung tekan Ctrl+V di folder tujuan.`,
      }, 3200);
    } catch (error) {
      if (activeRemoteBatchRef.current === batchId) activeRemoteBatchRef.current = '';
      abortBatch(batchId);
      if (remoteStageRunRef.current === runId) {
        showBanner({
          kind: 'error',
          text: `Gagal menyalin file dari RDP ke clipboard PC: ${String(error?.message || error)}`,
        }, 6000);
      }
    }
  }, [showBanner]);

  const stageRemoteRdpFilesRef = useRef(stageRemoteRdpFiles);
  stageRemoteRdpFilesRef.current = stageRemoteRdpFiles;

  useEffect(() => {
    const clip = navigator.clipboard;
    if (!clip || typeof clip.write !== 'function') return undefined;
    const origWrite = clip.write.bind(clip);
    const wrappedWrite = async (items) => {
      let pngBlob = null;
      if (Array.isArray(items)) {
        for (const item of items) {
          if (item && Array.isArray(item.types) && item.types.includes('image/png')) {
            try {
              pngBlob = await item.getType('image/png');
              if (pngBlob && pngBlob.size > 0) break;
            } catch {}
          }
        }
      }
      try {
        return await origWrite(items);
      } catch (err) {
        if (pngBlob && pngBlob.size > 0) {
          const resp = await fetch(gatewayUrl('/api/clipboard/remote/image'), {
            method: 'POST',
            headers: { 'Content-Type': 'image/png' },
            body: pngBlob,
          });
          if (resp.ok) {
            const data = await resp.json().catch(() => null);
            if (data?.sequence) lastClipSeqRef.current = data.sequence;
            showBanner({ kind: 'done', text: 'Gambar disalin dari RDP — langsung tekan Ctrl+V di komputer Anda.' }, 3000);
            return;
          }
        }
        throw err;
      }
    };
    try {
      clip.write = wrappedWrite;
    } catch {
      return undefined;
    }
    return () => {
      if (clip.write === wrappedWrite) {
        try { clip.write = origWrite; } catch {}
      }
    };
  }, [showBanner]);

  const saveRemoteClipboard = React.useCallback(async () => {
    try {
      await interaction.current?.saveRemoteClipboardData();
      setHasRemoteClipboard(false);
      showBanner({ kind: 'done', text: 'Clipboard RDP disalin ke komputer lokal.' }, 2500);
    } catch (error) {
      showBanner({
        kind: 'error',
        text: `Gagal menyalin clipboard RDP: ${String(error?.backtrace?.() || error?.message || error)}`,
      }, 5000);
    }
  }, [showBanner]);

  useEffect(() => {
    let cancelled = false;
    let desktop;
    let fileTransfer;
    let unguardClipboard;
    const show = (next, message = '') => {
      if (cancelled) return;
      setStatus(next);
      setDetail(message);
      update(session.id, next);
    };
    const fail = (error) => {
      interaction.current?.shutdown();
      const code = error?.rdcleanpathDetails?.()?.errorCode;
      const messages = {
        103: 'Host RDP tidak dapat dijangkau. Periksa alamat, port, dan jaringan.',
        105: 'Koneksi TLS gagal. Jika sertifikat host tidak dipercaya oleh Windows, isi fingerprint SHA-256 yang sudah diverifikasi pada profil.',
        16384: 'Fingerprint SHA-256 berbeda dari sertifikat host. Verifikasi sertifikat tujuan sebelum memperbarui profil.',
      };
      const reason = error?.backtrace?.() || error?.message || String(error);
      show('Gagal terhubung', messages[code] || reason + ' · Detail gateway tersedia di terminal Rust.');
    };

    async function connect() {
      try {
        remoteModules ??= Promise.all([
          import('@devolutions/iron-remote-desktop'),
          import('@devolutions/iron-remote-desktop-rdp')
        ]).then(async ([, rdp]) => {
          await rdp.init('OFF');
          return {
            Backend: rdp.Backend,
            RdpFileTransferProvider: rdp.RdpFileTransferProvider,
            colorDepth: rdp.colorDepth,
            desktopScaleFactor: rdp.desktopScaleFactor,
            displayControl: rdp.displayControl,
          };
        }).catch(error => { remoteModules = undefined; throw error; });
        const rdp = await remoteModules;
        if (cancelled) return;
        rdpModuleRef.current = rdp;
        desktop = document.createElement('iron-remote-desktop');
        desktop.className = 'remote-desktop';
        desktop.scale = 'fit';
        desktop.flexcenter = 'true';
        desktop.module = rdp.Backend;
        desktopRef.current = desktop;
        desktop.addEventListener('ready', async ({ detail: event }) => {
          if (cancelled) return;
          const ui = event.irgUserInteraction;
          interaction.current = ui;
          try {
            const { profile } = session;
            const url = new URL('/gateway', window.__RDP_GATEWAY__ || location.href);
            url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:';
            if (profile.fingerprint) url.searchParams.set('fingerprint', profile.fingerprint);

            ui.setEnableClipboard(true);
            ui.setEnableAutoClipboard(true);
            ui.onClipboardRemoteUpdateCallback(() => {
              if (!cancelled) setHasRemoteClipboard(true);
            });

            if (rdp.RdpFileTransferProvider) {
              const storageBackend = {
                name: 'rdp-workspace-stream',
                async createWriteHandle() {
                  const active = activeVirtualTransferRef.current;
                  if (!active) {
                    const chunks = [];
                    let total = 0;
                    return {
                      get bytesWritten() { return total; },
                      async write(chunk) {
                        chunks.push(new Uint8Array(chunk));
                        total += chunk.byteLength;
                      },
                      async finalize() {
                        return new Blob(chunks);
                      },
                      async abort() {
                        chunks.length = 0;
                      },
                    };
                  }
                  const transferId = active.transferId;
                  let written = 0;
                  let aborted = false;
                  return {
                    get bytesWritten() { return written; },
                    async write(chunk) {
                      const ws = clipboardWsRef.current;
                      if (aborted || active.finalized || cancelledTransfersRef.current.has(transferId) || !ws || ws.readyState !== WebSocket.OPEN) {
                        throw new Error('Transfer clipboard dibatalkan atau terputus.');
                      }
                      while (ws.bufferedAmount > 4 * 1024 * 1024) {
                        await new Promise(resolve => setTimeout(resolve, 15));
                        if (cancelledTransfersRef.current.has(transferId) || ws.readyState !== WebSocket.OPEN) {
                          throw new Error('Transfer clipboard dibatalkan.');
                        }
                      }
                      const bytes = chunk instanceof Uint8Array ? chunk : new Uint8Array(chunk);
                      const frame = new Uint8Array(4 + bytes.byteLength);
                      new DataView(frame.buffer).setUint32(0, transferId, false);
                      frame.set(bytes, 4);
                      ws.send(frame);
                      written += bytes.byteLength;
                    },
                    async finalize() {
                      if (!active.finalized) {
                        active.finalized = true;
                        const ws = clipboardWsRef.current;
                        if (ws && ws.readyState === WebSocket.OPEN) {
                          ws.send(JSON.stringify({ type: 'end', transferId }));
                        }
                      }
                      return new Blob([]);
                    },
                    async abort() {
                      aborted = true;
                      if (!active.finalized) {
                        active.finalized = true;
                        const ws = clipboardWsRef.current;
                        if (ws && ws.readyState === WebSocket.OPEN) {
                          ws.send(JSON.stringify({ type: 'error', transferId, message: 'Transfer dibatalkan.' }));
                        }
                      }
                    },
                  };
                },
                async dispose() {},
              };
              fileTransfer = new rdp.RdpFileTransferProvider({ chunkSize: 64 * 1024, storageBackend });
              const origSetSession = fileTransfer.setSession.bind(fileTransfer);
              fileTransfer.setSession = (liveSession) => {
                rdpSessionRef.current = liveSession;
                unguardClipboard?.();
                unguardClipboard = guardRdpClipboard(liveSession, rdp.Backend.ClipboardData, () => {
                  if (!cancelled) showBanner({ kind: 'error', text: GUARDED_CLIPBOARD_MESSAGE }, 5000);
                });
                origSetSession(liveSession);
              };
              fileTransfer.on('upload-progress', (progress) => {
                if (cancelled) return;
                showBanner({
                  kind: 'progress',
                  text: `Mengirim ${progress.fileName} (${Math.round(progress.percentage)}%)…`,
                });
              });
              fileTransfer.on('upload-complete', (file) => {
                if (cancelled) return;
                showBanner({
                  kind: 'done',
                  text: `File selesai dikirim ke RDP: ${file.name}`,
                }, 3500);
              });
              fileTransfer.on('download-progress', (progress) => {
                if (cancelled) return;
                const text = activeVirtualTransferRef.current
                  ? `Mengirim ${progress.fileName} ke folder PC (${Math.round(progress.percentage)}%)…`
                  : `Menyalin ${progress.fileName} ke clipboard PC (${Math.round(progress.percentage)}%)…`;
                showBanner({ kind: 'progress', text });
              });
              fileTransfer.on('files-available', (files) => {
                if (cancelled || !Array.isArray(files) || files.length === 0) return;
                const ws = clipboardWsRef.current;
                if (clipboardModeRef.current === 'virtual' && ws && ws.readyState === WebSocket.OPEN) {
                  const offerId = ++offerIdRef.current;
                  offeredFilesRef.current = { offerId, files };
                  ws.send(JSON.stringify({
                    type: 'offer',
                    offerId,
                    files: files.map((file, index) => ({
                      index,
                      name: file.name,
                      path: file.path || '',
                      size: Number(file.size) || 0,
                      lastModified: Number(file.lastModified) || 0,
                      isDirectory: Boolean(file.isDirectory),
                    })),
                  }));
                  return;
                }
                stageRemoteRdpFilesRef.current?.(files);
              });
              fileTransfer.on('format-list-response', (accepted) => {
                if (cancelled) return;
                if (accepted && pendingAutoPasteRef.current) {
                  pendingAutoPasteRef.current = false;
                  setTimeout(() => interaction.current?.ctrlV(), 40);
                } else if (!accepted && pendingAutoPasteRef.current) {
                  pendingAutoPasteRef.current = false;
                }
              });
              fileTransfer.on('error', (err) => {
                if (cancelled) return;
                pendingAutoPasteRef.current = false;
                showBanner({
                  kind: 'error',
                  text: `Transfer file gagal: ${err?.message || 'Terjadi kesalahan.'}`,
                }, 6000);
              });
              ui.enableFileTransfer(fileTransfer);
              fileTransferRef.current = fileTransfer;
            }

            const initial = resolveRdpSize(rdpResolutionRef.current, viewportRef.current || surface.current, liteModeRef.current);
            const depth = liteModeRef.current ? 16 : 32;
            lastSizeRef.current = initial;
            if (!cancelled) {
              setActiveSize(initial);
              setSessionColorDepth(depth);
            }
            const builder = ui.configBuilder()
              .withDestination(destination(profile)).withProxyAddress(url.href)
              .withAuthToken('local').withUsername(profile.username)
              .withPassword(session.password)
              .withDesktopSize({ width: initial.width, height: initial.height })
              .withExtension(rdp.colorDepth(depth))
              .withExtension(rdp.displayControl(true));
            if (initial.scaleFactor > 100) {
              builder.withExtension(rdp.desktopScaleFactor(initial.scaleFactor));
            }
            if (profile.domain) builder.withServerDomain(profile.domain);
            const connection = await ui.connect(builder.build());
            if (cancelled) { ui.shutdown(); return; }
            ui.setVisibility(true);
            ui.setScale(scaleModeRef.current === 'real' ? 3 : 1);
            show('Terhubung');
            const end = await connection.run();
            show('Terputus', end?.reason?.() || 'Sesi berakhir.');
          } catch (error) { fail(error); }
        }, { once: true });
        surface.current.append(desktop);
      } catch (error) { fail(error); }
    }

    connect();
    return () => {
      cancelled = true;
      remoteStageRunRef.current += 1;
      const pendingBatch = activeRemoteBatchRef.current;
      activeRemoteBatchRef.current = '';
      if (pendingBatch) {
        fetch(gatewayUrl('/api/clipboard/remote/abort'), {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ batchId: pendingBatch }),
        }).catch(() => {});
      }
      clearTimeout(bannerTimerRef.current);
      unguardClipboard?.();
      fileTransfer?.dispose();
      fileTransferRef.current = null;
      rdpSessionRef.current = null;
      desktopRef.current = null;
      interaction.current?.shutdown();
      interaction.current = null;
      desktop?.remove();
    };
  }, [session, update, showBanner]);

  useEffect(() => {
    if (!live || !rdpSessionRef.current) return undefined;
    return offerRemote(session.id, rdpRemote({
      canvas: () => desktopRef.current?.shadowRoot?.querySelector('canvas'),
      session: rdpSessionRef.current,
      backend: rdpModuleRef.current.Backend,
    }));
  }, [live, session.id]);

  useEffect(() => {
    if (!live) {
      clipboardModeRef.current = 'staged';
      try { clipboardWsRef.current?.close(); } catch {}
      clipboardWsRef.current = null;
      return;
    }

    let closed = false;
    const wsUrl = gatewayUrl('/api/clipboard/remote/channel');
    wsUrl.protocol = wsUrl.protocol === 'https:' ? 'wss:' : 'ws:';
    const ws = new WebSocket(wsUrl.href);
    clipboardWsRef.current = ws;

    ws.onmessage = (event) => {
      if (closed || typeof event.data !== 'string') return;
      let msg;
      try {
        msg = JSON.parse(event.data);
      } catch {
        return;
      }
      if (msg.type === 'hello') {
        clipboardModeRef.current = msg.mode === 'virtual' ? 'virtual' : 'staged';
        return;
      }
      if (msg.type === 'offered') {
        if (msg.sequence) lastClipSeqRef.current = msg.sequence;
        showBanner({
          kind: 'done',
          text: `${msg.count || 1} item disalin dari RDP — langsung tekan Ctrl+V di folder PC.`,
        }, 2600);
        return;
      }
      if (msg.type === 'offerError') {
        showBanner({
          kind: 'error',
          text: msg.message || 'Gagal menyiapkan clipboard RDP.',
        }, 4500);
        return;
      }
      if (msg.type === 'cancel') {
        cancelledTransfersRef.current.add(msg.transferId);
        return;
      }
      if (msg.type === 'fetch') {
        virtualFetchQueueRef.current = virtualFetchQueueRef.current.then(async () => {
          if (closed || ws.readyState !== WebSocket.OPEN) return;
          const { transferId, offerId, fileIndex } = msg;
          const provider = fileTransferRef.current;
          const offered = offeredFilesRef.current;
          const fileInfo = offered && offered.offerId === offerId ? offered.files?.[fileIndex] : null;
          if (!provider || !fileInfo || fileInfo.isDirectory) {
            if (ws.readyState === WebSocket.OPEN) {
              ws.send(JSON.stringify({
                type: 'error',
                transferId,
                message: 'File tidak lagi tersedia di sesi RDP.',
              }));
            }
            return;
          }
          if (cancelledTransfersRef.current.has(transferId)) {
            cancelledTransfersRef.current.delete(transferId);
            return;
          }
          const transferState = { transferId, finalized: false };
          activeVirtualTransferRef.current = transferState;
          let succeeded = false;
          try {
            const { completion } = provider.downloadFile(fileInfo, fileIndex);
            await completion;
            if (!transferState.finalized && ws.readyState === WebSocket.OPEN) {
              transferState.finalized = true;
              ws.send(JSON.stringify({ type: 'end', transferId }));
            }
            succeeded = true;
          } catch (error) {
            if (!transferState.finalized && ws.readyState === WebSocket.OPEN) {
              transferState.finalized = true;
              ws.send(JSON.stringify({
                type: 'error',
                transferId,
                message: String(error?.message || error || 'Gagal membaca file dari RDP.'),
              }));
            }
          } finally {
            cancelledTransfersRef.current.delete(transferId);
            if (activeVirtualTransferRef.current === transferState) {
              activeVirtualTransferRef.current = null;
            }
            if (succeeded && !closed) {
              showBanner({
                kind: 'done',
                text: `Selesai mengirim ${fileInfo.name} ke folder PC.`,
              }, 2200);
            }
          }
        });
      }
    };

    ws.onclose = () => {
      if (clipboardWsRef.current === ws) {
        clipboardWsRef.current = null;
        clipboardModeRef.current = 'staged';
      }
    };

    return () => {
      closed = true;
      clipboardModeRef.current = 'staged';
      if (clipboardWsRef.current === ws) clipboardWsRef.current = null;
      try { ws.close(); } catch {}
    };
  }, [live, showBanner]);

  useEffect(() => {
    if (!live || !visible) return;
    syncLocalClipboard({ autoPaste: false, manual: false });
    const onFocusOrVisible = () => {
      if (document.visibilityState === 'hidden') return;
      syncLocalClipboard({ autoPaste: false, manual: false });
    };
    window.addEventListener('focus', onFocusOrVisible);
    document.addEventListener('visibilitychange', onFocusOrVisible);
    return () => {
      window.removeEventListener('focus', onFocusOrVisible);
      document.removeEventListener('visibilitychange', onFocusOrVisible);
    };
  }, [live, visible, syncLocalClipboard]);

  useEffect(() => {
    if (!live || !visible || !interaction.current || !surface.current || !viewportRef.current) return;
    let timer = null;
    let postConnectTimer = null;
    let raf = null;

    const resetShadowSizing = (desktop) => {
      const shadow = desktop?.shadowRoot;
      if (!shadow) return;
      const wrapper = shadow.querySelector('.screen-wrapper');
      const viewer = shadow.querySelector('.screen-viewer');
      if (wrapper) {
        wrapper.style.width = '';
        wrapper.style.height = '';
        wrapper.style.overflow = '';
      }
      if (viewer) {
        viewer.style.width = '';
        viewer.style.height = '';
        viewer.style.minWidth = '';
        viewer.style.maxWidth = '';
        viewer.style.minHeight = '';
        viewer.style.maxHeight = '';
      }
    };

    const applyLocalScale = () => {
      const ui = interaction.current;
      const vp = viewportRef.current;
      const el = surface.current;
      const desktop = desktopRef.current;
      if (!ui || !vp || !el) return;

      if (zoom === DEFAULT_ZOOM) {
        el.style.width = '';
        el.style.height = '';
        el.style.margin = '';
        el.style.flex = '';
        resetShadowSizing(desktop);
        ui.setScale(scaleMode === 'real' ? 3 : 1);
        return;
      }

      const vpW = vp.clientWidth;
      const vpH = vp.clientHeight;
      if (vpW <= 0 || vpH <= 0) return;

      const canvas = desktop?.shadowRoot?.querySelector('canvas');
      const fbW = canvas?.width || lastSizeRef.current?.width || vpW;
      const fbH = canvas?.height || lastSizeRef.current?.height || vpH;
      const target = computeZoomedSize({
        viewportWidth: vpW,
        viewportHeight: vpH,
        contentWidth: fbW,
        contentHeight: fbH,
        scaleMode,
        zoom,
      });

      el.style.width = `${target.width}px`;
      el.style.height = `${target.height}px`;
      el.style.margin = 'auto';
      el.style.flex = 'none';

      const shadow = desktop?.shadowRoot;
      if (shadow) {
        const wrapper = shadow.querySelector('.screen-wrapper');
        const viewer = shadow.querySelector('.screen-viewer');
        if (wrapper) {
          wrapper.style.width = `${target.width}px`;
          wrapper.style.height = `${target.height}px`;
          wrapper.style.overflow = 'visible';
        }
        if (viewer) {
          viewer.style.width = `${target.width}px`;
          viewer.style.height = `${target.height}px`;
          viewer.style.minWidth = `${target.width}px`;
          viewer.style.maxWidth = `${target.width}px`;
          viewer.style.minHeight = `${target.height}px`;
          viewer.style.maxHeight = `${target.height}px`;
        }
      }
    };

    const syncRemoteResolution = () => {
      const ui = interaction.current;
      const vp = viewportRef.current;
      if (!ui || !vp) return;

      const next = resolveRdpSize(rdpResolution, vp, liteMode);
      const prev = lastSizeRef.current;
      if (!prev || next.width !== prev.width || next.height !== prev.height || next.scaleFactor !== prev.scaleFactor) {
        lastSizeRef.current = next;
        setActiveSize(next);
        try {
          ui.resize(next.width, next.height, next.scaleFactor);
        } catch {}
        applyLocalScale();
      }
    };

    applyLocalScale();
    syncRemoteResolution();
    postConnectTimer = setTimeout(() => {
      applyLocalScale();
      syncRemoteResolution();
    }, 220);

    const scheduleLayout = () => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(applyLocalScale);
    };

    const scheduleAll = () => {
      scheduleLayout();
      if (rdpResolution === 'auto' || rdpResolution === 'auto-fhd' || rdpResolution === 'exact') {
        clearTimeout(timer);
        timer = setTimeout(syncRemoteResolution, 220);
      }
    };

    const observer = new ResizeObserver(scheduleAll);
    observer.observe(viewportRef.current);

    let canvasObserver = null;
    const canvasEl = desktopRef.current?.shadowRoot?.querySelector('canvas');
    if (canvasEl) {
      canvasObserver = new MutationObserver(() => {
        if (canvasEl.width > 0 && canvasEl.height > 0) {
          setActiveSize(prev => (
            prev && prev.width === canvasEl.width && prev.height === canvasEl.height
              ? prev
              : {
                  width: canvasEl.width,
                  height: canvasEl.height,
                  scaleFactor: lastSizeRef.current?.scaleFactor || 100,
                }
          ));
        }
        scheduleLayout();
      });
      canvasObserver.observe(canvasEl, {
        attributes: true,
        attributeFilter: ['width', 'height'],
      });
    }

    window.addEventListener('resize', scheduleAll);
    document.addEventListener('fullscreenchange', scheduleAll);
    return () => {
      clearTimeout(timer);
      clearTimeout(postConnectTimer);
      cancelAnimationFrame(raf);
      observer.disconnect();
      canvasObserver?.disconnect();
      window.removeEventListener('resize', scheduleAll);
      document.removeEventListener('fullscreenchange', scheduleAll);
    };
  }, [live, visible, rdpResolution, scaleMode, zoom, liteMode]);

  const handleDragEnter = (event) => {
    if (!live || !fileTransferRef.current) return;
    if (event.dataTransfer?.types && !Array.from(event.dataTransfer.types).includes('Files')) return;
    event.preventDefault();
    dragDepthRef.current += 1;
    setDragOver(true);
  };

  const handleDragOver = (event) => {
    if (!live || !fileTransferRef.current) return;
    fileTransferRef.current.handleDragOver(event);
  };

  const handleDragLeave = () => {
    dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
    if (dragDepthRef.current === 0) setDragOver(false);
  };

  const handleDrop = async (event) => {
    dragDepthRef.current = 0;
    setDragOver(false);
    const provider = fileTransferRef.current;
    if (!live || !provider) return;
    event.preventDefault();
    try {
      const dropped = await provider.handleDrop(event);
      if (!dropped || dropped.length === 0) return;
      pendingAutoPasteRef.current = false;
      const { completion } = provider.uploadFiles(dropped);
      completion.catch(() => {});
      const fileCount = dropped.filter(item => !item.isDirectory).length || dropped.length;
      showBanner({
        kind: 'ready',
        text: `${fileCount} file siap di clipboard RDP — tekan Ctrl+V di Explorer/Desktop RDP.`,
      });
    } catch (error) {
      showBanner({
        kind: 'error',
        text: `Gagal menerima file drag-and-drop: ${String(error?.message || error)}`,
      }, 6000);
    }
  };

  const handleBrowserPaste = async (event) => {
    if (!live) return;
    const files = Array.from(event.clipboardData?.files || []);
    if (files.length > 0 && fileTransferRef.current) {
      event.preventDefault();
      pendingAutoPasteRef.current = true;
      const { completion } = fileTransferRef.current.uploadFiles(files);
      completion.catch(() => {});
      showBanner({
        kind: 'ready',
        text: `${files.length} file disalin ke clipboard RDP — menempel…`,
      });
    }
  };

  return <section className="session" hidden={!visible}>
    <div className="session-bar">
      <div>
        <strong>{session.profile.name} <span className="proto-badge rdp">RDP</span></strong>
        <span>{destination(session.profile)}{activeSize ? ` · ${activeSize.width}×${activeSize.height}${activeSize.scaleFactor > 100 ? ` (${activeSize.scaleFactor}%)` : ''} · ${sessionColorDepth}-bit${liteMode ? ' · Ringan' : ''}` : ''}{zoom !== DEFAULT_ZOOM ? ` · Zoom ${zoom}%` : ''}</span>
      </div>
      <div className="actions">
        <select className="session-select" aria-label="Resolusi RDP" title="Pilih resolusi desktop RDP (berubah langsung tanpa putus koneksi)" disabled={!live} value={rdpResolution} onChange={event => handleResolutionChange(event.target.value)}>
          {RDP_RESOLUTIONS.map(({ value, label }) => (
            <option key={value} value={value}>{label}</option>
          ))}
        </select>
        <select className="session-select" aria-label="Mode tampilan RDP" disabled={!live} value={scaleMode} onChange={event => setScaleMode(event.target.value)}>
          <option value="fit">Auto Fit</option>
          <option value="real">1:1 Asli</option>
        </select>
        <ZoomControl zoom={zoom} onChange={handleZoomChange} disabled={!live}/>
        <button type="button" disabled={!live} onClick={() => syncLocalClipboard({ autoPaste: true, manual: true })} title="Kirim teks atau file dari clipboard komputer ini ke RDP lalu tempel (Ctrl+V)">
          <ClipboardPaste size={15}/> <span>Paste</span>
        </button>
        <button type="button" disabled={!live} onClick={pickFilesForRdp} title="Pilih file dari komputer ini untuk disalin ke clipboard RDP (bisa juga drag & drop ke layar RDP)">
          <Paperclip size={15}/> <span>File</span>
        </button>
        {hasRemoteClipboard && (
          <button type="button" disabled={!live} onClick={saveRemoteClipboard} title="Simpan clipboard yang disalin dari RDP ke komputer lokal">
            <ClipboardCopy size={15}/> <span>Salin RDP</span>
          </button>
        )}
        <button type="button" disabled={!live} onClick={() => interaction.current?.ctrlAltDel()}>Ctrl + Alt + Del</button>
        <button type="button" className={focusMode ? 'active-btn' : ''} onClick={onToggleFocus} aria-pressed={focusMode} aria-label={focusMode ? 'Keluar mode fokus' : 'Mode fokus penuh'} title={focusMode ? 'Tampilkan header dan tab' : 'Mode fokus (sembunyikan header agar layar lebih penuh)'}>
          {focusMode ? <Minimize2 size={15}/> : <Maximize2 size={15}/>}
        </button>
        <button type="button" disabled={!live} onClick={() => surfaceWrap.current.requestFullscreen().catch(error => setDetail(error.message))} aria-label="Layar penuh" title="Layar penuh"><Expand size={16}/></button>
      </div>
    </div>
    {transferBanner && (
      <div className={'transfer-bar ' + transferBanner.kind} role="status">
        <span>{transferBanner.text}</span>
        <div className="transfer-bar-actions">
          {transferBanner.kind === 'ready' && (
            <button type="button" className="primary" onClick={() => interaction.current?.ctrlV()}>
              <ClipboardPaste size={13}/> Tempel (Ctrl+V)
            </button>
          )}
          {transferBanner.kind === 'large-files' && transferBanner.largeSnapshot && (
            <button type="button" className="primary" onClick={() => uploadClipboardSnapshotFiles(transferBanner.largeSnapshot, false).catch(err => showBanner({ kind: 'error', text: String(err?.message || err) }, 6000))}>
              <Upload size={13}/> Kirim ke RDP
            </button>
          )}
          <button type="button" className="icon-btn" aria-label="Tutup notifikasi transfer" onClick={() => setTransferBanner(null)}>
            <X size={14}/>
          </button>
        </div>
      </div>
    )}
    <div
      className={'surface-wrap' + (dragOver ? ' drag-over' : '')}
      ref={surfaceWrap}
      onDragEnter={handleDragEnter}
      onDragOver={handleDragOver}
      onDragLeave={handleDragLeave}
      onDrop={handleDrop}
      onPaste={handleBrowserPaste}
    >
      <div className="surface-viewport" ref={viewportRef}>
        <div className="surface" ref={surface}></div>
      </div>
      {dragOver && (
        <div className="drop-overlay" aria-hidden="true">
          <Upload size={34}/>
          <strong>Lepaskan file atau folder untuk dikirim ke RDP</strong>
          <span>Setelah terkirim ke clipboard RDP, tekan Ctrl+V di Explorer atau Desktop RDP.</span>
        </div>
      )}
      {!live && <div className="session-message overlay"><Cable size={28}/><h2>{status}</h2><p>{detail || 'Menunggu desktop RDP.'}</p></div>}
    </div>
    {live && detail && <p className="form-error">{detail}</p>}
  </section>;
}

/**
 * On devices with a touch screen noVNC draws the pointer on a canvas in <body>, which the browser
 * does not show while only `container` is full screen. Keep the canvas inside it meanwhile.
 */
function keepVncCursorVisible(rfb, container) {
  const cursor = rfb._cursor;
  const canvas = cursor?._canvas;
  if (!canvas || !container) return undefined;
  const place = (parent) => {
    // Without a parent, noVNC is using a normal CSS cursor or has already let go of the canvas.
    if (canvas.parentNode && canvas.parentNode !== parent) parent.append(canvas);
  };
  const follow = () => place(document.fullscreenElement === container ? container : document.body);
  const detach = cursor.detach;
  cursor.detach = () => {
    // noVNC removes the canvas from <body> and fails if it is elsewhere.
    place(document.body);
    detach.call(cursor);
  };
  follow();
  document.addEventListener('fullscreenchange', follow);
  return () => {
    document.removeEventListener('fullscreenchange', follow);
    place(document.body);
  };
}

function VncSession({ session, visible, update, onZoomChange, onVncResolutionChange, focusMode, onToggleFocus, liteMode = false }) {
  const liteModeRef = useRef(liteMode);
  liteModeRef.current = liteMode;
  const surfaceWrap = useRef(null);
  const viewportRef = useRef(null);
  const surface = useRef(null);
  const fileInputRef = useRef(null);
  const rfbRef = useRef(null);
  const rfbClassRef = useRef(null);
  const sentTextRef = useRef(null);
  const sshTokenRef = useRef('');
  const sshClipboardSupportedRef = useRef(true);
  const desktopNameRef = useRef('');
  const lastClipSeqRef = useRef('');
  const lastSentToRemoteRef = useRef({ text: '', at: 0 });
  const lastRemoteClipboardTextRef = useRef('');
  const lastRfbPushAtRef = useRef(0);
  const syncPromiseRef = useRef(null);
  const pasteInFlightRef = useRef(false);
  const lastRequestedResRef = useRef('');
  const dragDepthRef = useRef(0);
  const bannerTimerRef = useRef(null);
  const lastRemoteFileSigRef = useRef('');
  const pullFilesInFlightRef = useRef(false);
  const pullFilesTimerRef = useRef(null);
  const [status, setStatus] = useState('Menghubungkan');
  const [detail, setDetail] = useState('');
  const [desktopName, setDesktopName] = useState('');
  const [canvasSize, setCanvasSize] = useState(null);
  const [scaleMode, setScaleMode] = useState('fit');
  const [vncResolution, setVncResolution] = useState(() => session.profile.vncResolution || 'auto');
  const [zoom, setZoom] = useState(() => normalizeZoom(session.profile.zoom));
  const [transferBanner, setTransferBanner] = useState(null);
  const [dragOver, setDragOver] = useState(false);
  const live = status === 'Terhubung';
  const canSshUpload = Boolean(session.profile.useSsh);

  const showBanner = React.useCallback((next, autoHideMs = 0) => {
    clearTimeout(bannerTimerRef.current);
    setTransferBanner(next);
    if (autoHideMs > 0) {
      bannerTimerRef.current = setTimeout(() => setTransferBanner(null), autoHideMs);
    }
  }, []);

  const handleZoomChange = React.useCallback((nextZoom) => {
    const normalized = normalizeZoom(nextZoom);
    setZoom(normalized);
    onZoomChange?.(session.profile.id, normalized);
  }, [onZoomChange, session.profile.id]);

  const handleResolutionChange = React.useCallback((nextResolution) => {
    setVncResolution(nextResolution);
    lastRequestedResRef.current = '';
    onVncResolutionChange?.(session.profile.id, nextResolution);
  }, [onVncResolutionChange, session.profile.id]);

  const pushTextToVnc = React.useCallback(async (rawText) => {
    const rfb = rfbRef.current;
    if (!rfb || !live || session.profile.viewOnly || !rawText) {
      return { ok: false, via: 'none', readyImmediately: false };
    }
    if (isGuardedText(rawText)) {
      showBanner({ kind: 'error', text: GUARDED_CLIPBOARD_MESSAGE }, 5000);
      return { ok: false, via: 'none', readyImmediately: false, blocked: true };
    }
    sentTextRef.current?.sent(rawText);
    const normalized = normalizeVncNewlines(rawText);
    lastSentToRemoteRef.current = { text: normalized, at: Date.now() };

    const sshToken = sshTokenRef.current;
    if (canSshUpload && sshToken && sshClipboardSupportedRef.current) {
      try {
        const display = parseX11Display(desktopNameRef.current, session.profile.port);
        const resp = await fetch(gatewayUrl('/api/vnc-ssh-clipboard'), {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ token: sshToken, text: normalized, display }),
        });
        if (resp.ok) {
          const result = await resp.json();
          if (result?.ok) {
            return { ok: true, via: result.method || 'ssh', readyImmediately: true };
          }
          if (result?.method === 'none') {
            sshClipboardSupportedRef.current = false;
          }
        }
      } catch {}
    }

    const prepared = prepareVncClipboardText(normalized, rfb);
    lastSentToRemoteRef.current = { text: prepared, at: Date.now() };
    rfb.clipboardPasteFrom(prepared);
    lastRfbPushAtRef.current = Date.now();
    return { ok: true, via: 'rfb', readyImmediately: false };
  }, [canSshUpload, live, session.profile.port, session.profile.viewOnly, showBanner]);

  useEffect(() => {
    if (!live || !rfbRef.current) return undefined;
    return keepVncCursorVisible(rfbRef.current, surfaceWrap.current);
  }, [live]);

  const pushTextToVncRef = useRef(pushTextToVnc);
  pushTextToVncRef.current = pushTextToVnc;

  useEffect(() => {
    const watch = watchSentText(() => pushTextToVncRef.current(' '));
    sentTextRef.current = watch;
    return () => {
      sentTextRef.current = null;
      watch.stop();
    };
  }, []);

  useEffect(() => {
    if (!live || !rfbRef.current) return undefined;
    return offerRemote(session.id, vncRemote({
      canvas: () => surface.current?.querySelector('canvas'),
      rfb: rfbRef.current,
      RFB: rfbClassRef.current,
    }));
  }, [live, session.id]);

  const waitAndPasteVnc = React.useCallback((delayMs, withShift) => {
    const run = () => {
      const rfb = rfbRef.current;
      if (!rfb || !live || session.profile.viewOnly) return;
      sendVncPasteKeys(rfb, { withShift });
    };
    if (delayMs > 0) {
      setTimeout(run, delayMs);
    } else {
      run();
    }
  }, [live, session.profile.viewOnly]);

  const uploadFilesToVncSsh = React.useCallback(async (files) => {
    if (!canSshUpload || !files || files.length === 0) return;
    const list = Array.from(files).filter(Boolean);
    if (list.length === 0) return;
    try {
      let lastPath = '';
      for (let i = 0; i < list.length; i += 1) {
        const file = list[i];
        showBanner({
          kind: 'progress',
          text: `Mengirim ${file.name} (${i + 1}/${list.length}) ke VPS…`,
        });
        const res = await uploadFileViaSsh(session, file);
        lastPath = res.remote_path || `~/Downloads/${file.name}`;
      }
      showBanner({
        kind: 'done',
        text: list.length === 1
          ? `File tersimpan di VPS: ${lastPath}`
          : `${list.length} file tersimpan di VPS (~/Downloads/).`,
      }, 4500);
    } catch (error) {
      showBanner({
        kind: 'error',
        text: `Gagal mengirim file: ${String(error?.message || error)}`,
      }, 6000);
    }
  }, [canSshUpload, session, showBanner]);

  const syncLocalClipboardToVnc = React.useCallback(async ({ autoPaste = false, manual = false, withShift = false } = {}) => {
    const rfb = rfbRef.current;
    if (!rfb || !live || session.profile.viewOnly) return;

    if (syncPromiseRef.current) {
      if (!autoPaste && !manual) return syncPromiseRef.current;
      await syncPromiseRef.current.catch(() => {});
    }

    const task = (async () => {
      try {
        const response = await fetch(gatewayUrl('/api/clipboard/local'), { cache: 'no-store' }).catch(() => null);
        if (response?.ok) {
          const data = await response.json();
          const unchanged = !manual && data?.sequence && data.sequence === lastClipSeqRef.current;
          if (unchanged) {
            if (autoPaste) {
              const remaining = Math.max(0, VNC_RFB_PASTE_DELAY_MS - (Date.now() - lastRfbPushAtRef.current));
              waitAndPasteVnc(remaining, withShift);
            }
            return;
          }
          if (data?.sequence) lastClipSeqRef.current = data.sequence;

          if (data?.kind === 'files' && Array.isArray(data.files) && data.files.length > 0 && manual && canSshUpload) {
            const fileEntries = data.files.filter(item => !item.isDirectory);
            if (fileEntries.length > 0) {
              const loaded = [];
              for (const entry of fileEntries) {
                const fileUrl = gatewayUrl('/api/clipboard/file');
                fileUrl.searchParams.set('token', data.token);
                fileUrl.searchParams.set('index', String(entry.index));
                const resp = await fetch(fileUrl, { cache: 'no-store' });
                if (!resp.ok) throw new Error(`Gagal membaca ${entry.name}`);
                const blob = await resp.blob();
                loaded.push(new File([blob], entry.name, { lastModified: entry.lastModified || Date.now() }));
              }
              await uploadFilesToVncSsh(loaded);
              return;
            }
          }

          if (data?.kind === 'text' && typeof data.text === 'string' && data.text.length > 0) {
            const normalizedLocal = normalizeVncNewlines(data.text);
            if (!manual && normalizedLocal === lastRemoteClipboardTextRef.current) {
              if (autoPaste) {
                waitAndPasteVnc(0, withShift);
              }
              return;
            }
            lastRemoteClipboardTextRef.current = '';
            const pushed = await pushTextToVnc(data.text);
            if (pushed.blocked) return;
            if (autoPaste) {
              waitAndPasteVnc(
                pushed.readyImmediately ? VNC_SSH_PASTE_DELAY_MS : VNC_RFB_PASTE_DELAY_MS,
                withShift,
              );
            }
            if (manual) {
              showBanner({ kind: 'done', text: 'Teks clipboard dikirim ke VNC.' }, 2400);
            }
            return;
          }
        }

        if (manual && navigator.clipboard?.readText) {
          const text = await navigator.clipboard.readText();
          if (text) {
            lastRemoteClipboardTextRef.current = '';
            const pushed = await pushTextToVnc(text);
            if (pushed.blocked) return;
            if (autoPaste) {
              waitAndPasteVnc(
                pushed.readyImmediately ? VNC_SSH_PASTE_DELAY_MS : VNC_RFB_PASTE_DELAY_MS,
                withShift,
              );
            }
            showBanner({ kind: 'done', text: 'Teks clipboard browser dikirim ke VNC.' }, 2400);
            return;
          }
        }

        if (autoPaste) {
          waitAndPasteVnc(0, withShift);
        }
      } catch (error) {
        if (autoPaste && !manual) {
          waitAndPasteVnc(0, withShift);
        }
        if (manual) {
          showBanner({
            kind: 'error',
            text: `Gagal mengirim clipboard: ${String(error?.message || error)}`,
          }, 5000);
        }
      }
    })();

    syncPromiseRef.current = task;
    try {
      await task;
    } finally {
      if (syncPromiseRef.current === task) {
        syncPromiseRef.current = null;
      }
    }
  }, [live, session.profile.viewOnly, canSshUpload, pushTextToVnc, waitAndPasteVnc, showBanner, uploadFilesToVncSsh]);

  const pullRemoteVncFiles = React.useCallback(async () => {
    const sshToken = sshTokenRef.current;
    if (!canSshUpload || !live || !sshToken || pullFilesInFlightRef.current) return;
    pullFilesInFlightRef.current = true;
    try {
      const display = parseX11Display(desktopNameRef.current, session.profile.port);
      const resp = await fetch(gatewayUrl('/api/vnc-ssh-clipboard-pull'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          token: sshToken,
          display,
          lastSignature: lastRemoteFileSigRef.current,
        }),
      });
      if (!resp.ok) return;
      const data = await resp.json();
      if (data?.signature) lastRemoteFileSigRef.current = data.signature;
      if (data?.kind === 'files') {
        if (data?.sequence) lastClipSeqRef.current = data.sequence;
        showBanner({
          kind: 'done',
          text: data?.mode === 'virtual'
            ? `${data.count || 1} item disalin dari VNC — langsung tekan Ctrl+V di folder PC.`
            : `${data.count || 1} item dari VNC siap ditempel di PC — langsung tekan Ctrl+V di folder tujuan.`,
        }, 3200);
      } else if (data?.kind === 'image') {
        if (data?.sequence) lastClipSeqRef.current = data.sequence;
        showBanner({
          kind: 'done',
          text: 'Gambar disalin dari VNC — langsung tekan Ctrl+V di komputer Anda.',
        }, 3200);
      }
    } catch {} finally {
      pullFilesInFlightRef.current = false;
    }
  }, [canSshUpload, live, session.profile.port, showBanner]);

  const pullRemoteVncFilesRef = useRef(pullRemoteVncFiles);
  pullRemoteVncFilesRef.current = pullRemoteVncFiles;

  useEffect(() => {
    const el = surface.current;
    if (!el || !live || !visible || session.profile.viewOnly) return;
    const onKeyDownCapture = (event) => {
      if ((event.ctrlKey || event.metaKey) && !event.altKey && String(event.key || '').toLowerCase() === 'c' && canSshUpload) {
        clearTimeout(pullFilesTimerRef.current);
        pullFilesTimerRef.current = setTimeout(() => {
          pullRemoteVncFilesRef.current?.();
        }, 350);
        return;
      }
      if (!isVncPasteShortcut(event)) return;
      event.preventDefault();
      event.stopImmediatePropagation();
      if (event.repeat || pasteInFlightRef.current) return;
      pasteInFlightRef.current = true;
      const withShift = Boolean(event.shiftKey);
      syncLocalClipboardToVnc({ autoPaste: true, manual: false, withShift })
        .finally(() => {
          pasteInFlightRef.current = false;
        });
    };
    el.addEventListener('keydown', onKeyDownCapture, true);
    return () => {
      clearTimeout(pullFilesTimerRef.current);
      el.removeEventListener('keydown', onKeyDownCapture, true);
    };
  }, [live, visible, session.profile.viewOnly, canSshUpload, syncLocalClipboardToVnc]);

  useEffect(() => {
    if (visible && live) {
      rfbRef.current?.focus();
    }
  }, [visible, live]);

  useEffect(() => {
    if (!live || !visible || session.profile.viewOnly) return;
    syncLocalClipboardToVnc({ autoPaste: false, manual: false });
    const onFocusOrVisible = () => {
      if (document.visibilityState === 'hidden') {
        if (canSshUpload) pullRemoteVncFilesRef.current?.();
        return;
      }
      syncLocalClipboardToVnc({ autoPaste: false, manual: false });
    };
    const onWindowBlur = () => {
      if (canSshUpload) pullRemoteVncFilesRef.current?.();
    };
    window.addEventListener('focus', onFocusOrVisible);
    window.addEventListener('blur', onWindowBlur);
    document.addEventListener('visibilitychange', onFocusOrVisible);
    return () => {
      window.removeEventListener('focus', onFocusOrVisible);
      window.removeEventListener('blur', onWindowBlur);
      document.removeEventListener('visibilitychange', onFocusOrVisible);
    };
  }, [live, visible, session.profile.viewOnly, canSshUpload, syncLocalClipboardToVnc]);

  useEffect(() => {
    if (!live || !visible || !rfbRef.current || !viewportRef.current || !surface.current) return;
    let raf = null;
    let resTimer = null;

    const sendRemoteResolution = () => {
      const rfb = rfbRef.current;
      const RFB = rfbClassRef.current;
      const vp = viewportRef.current;
      if (!rfb || !RFB || !vp || session.profile.viewOnly) return;
      if (!rfb._supportsSetDesktopSize || !rfb._sock) return;

      const target = computeVncTargetResolution(vncResolution, vp.clientWidth, vp.clientHeight, liteMode);
      if (!target) return;
      const key = `${target.width}x${target.height}`;
      if (rfb._fbWidth === target.width && rfb._fbHeight === target.height) {
        lastRequestedResRef.current = key;
        return;
      }
      if (lastRequestedResRef.current === key) return;
      lastRequestedResRef.current = key;
      try {
        RFB.messages.setDesktopSize(
          rfb._sock,
          target.width,
          target.height,
          rfb._screenID || 0,
          rfb._screenFlags || 0,
        );
      } catch {}
    };

    const applyVncLayout = () => {
      const rfb = rfbRef.current;
      const vp = viewportRef.current;
      const el = surface.current;
      if (!rfb || !vp || !el) return;

      const canvas = el.querySelector('canvas');
      const fbW = canvas?.width || 0;
      const fbH = canvas?.height || 0;
      if (fbW > 0 && fbH > 0) {
        setCanvasSize((prev) => (prev && prev.width === fbW && prev.height === fbH ? prev : { width: fbW, height: fbH }));
      }

      rfb.resizeSession = false;
      rfb.clipViewport = false;

      if (zoom === DEFAULT_ZOOM && scaleMode === 'fit') {
        el.style.width = '';
        el.style.height = '';
        el.style.margin = '';
        el.style.flex = '';
        rfb.scaleViewport = true;
        return;
      }

      const vpW = vp.clientWidth;
      const vpH = vp.clientHeight;
      if (vpW <= 0 || vpH <= 0) return;

      const target = computeZoomedSize({
        viewportWidth: vpW,
        viewportHeight: vpH,
        contentWidth: fbW,
        contentHeight: fbH,
        scaleMode,
        zoom,
      });

      el.style.width = `${target.width}px`;
      el.style.height = `${target.height}px`;
      el.style.margin = 'auto';
      el.style.flex = 'none';
      rfb.scaleViewport = true;
    };

    const scheduleAll = () => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(applyVncLayout);
      clearTimeout(resTimer);
      resTimer = setTimeout(sendRemoteResolution, 260);
    };

    applyVncLayout();
    resTimer = setTimeout(sendRemoteResolution, 220);

    const resizeObserver = new ResizeObserver(scheduleAll);
    resizeObserver.observe(viewportRef.current);

    const mutationObserver = new MutationObserver(() => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(applyVncLayout);
    });
    mutationObserver.observe(surface.current, {
      subtree: true,
      attributes: true,
      attributeFilter: ['width', 'height'],
    });
    document.addEventListener('fullscreenchange', scheduleAll);

    return () => {
      cancelAnimationFrame(raf);
      clearTimeout(resTimer);
      resizeObserver.disconnect();
      mutationObserver.disconnect();
      document.removeEventListener('fullscreenchange', scheduleAll);
    };
  }, [live, visible, scaleMode, zoom, vncResolution, desktopName, session.profile.viewOnly, liteMode]);

  useEffect(() => {
    const rfb = rfbRef.current;
    if (!live || !rfb) return;
    rfb.qualityLevel = liteMode ? 4 : 9;
    rfb.compressionLevel = liteMode ? 6 : 1;
  }, [live, liteMode]);

  useEffect(() => {
    let cancelled = false;
    let rfb;
    let wasConnected = false;
    let sentCredentials = false;
    let failureReason = '';
    const controller = new AbortController();

    const show = (next, message = '') => {
      if (cancelled) return;
      setStatus(next);
      setDetail(message);
      update(session.id, next);
    };

    async function connect() {
      try {
        const [{ default: RFB }] = await Promise.all([import('@novnc/novnc')]);
        if (cancelled || !surface.current) return;

        const { profile } = session;
        const url = new URL('/vnc', window.__RDP_GATEWAY__ || location.href);
        url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:';

        if (profile.useSsh) {
          const sshPort = Number(profile.sshPort || 22);
          show('Membuka SSH…', `Menghubungkan SSH ke ${profile.host}:${sshPort}`);
          const response = await fetch(new URL('/api/vnc-tunnel', window.__RDP_GATEWAY__ || location.href), {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({
              ssh_host: profile.host,
              ssh_port: sshPort,
              ssh_username: profile.sshUsername || '',
              ssh_password: session.sshPassword || '',
              ssh_fingerprint: profile.sshFingerprint || '',
              vnc_host: '127.0.0.1',
              vnc_port: Number(profile.port),
            }),
            signal: controller.signal,
          });
          if (!response.ok) {
            const msg = (await response.text()).trim() || 'Gagal membuat SSH tunnel VNC.';
            show('Gagal terhubung', msg);
            return;
          }
          const { token } = await response.json();
          if (cancelled || !surface.current) return;
          sshTokenRef.current = token;
          sshClipboardSupportedRef.current = true;
          show('Menghubungkan VNC…');
          url.searchParams.set('token', token);
        } else {
          url.searchParams.set('host', profile.host);
          url.searchParams.set('port', String(profile.port));
        }

        const credentials = {};
        if (session.password) credentials.password = session.password;
        if (profile.username) credentials.username = profile.username;

        rfb = new RFB(surface.current, url.href, {
          credentials,
          wsProtocols: ['binary'],
        });
        rfbClassRef.current = RFB;
        rfbRef.current = rfb;
        rfb.scaleViewport = true;
        rfb.resizeSession = false;
        rfb.qualityLevel = liteModeRef.current ? 4 : 9;
        rfb.compressionLevel = liteModeRef.current ? 6 : 1;
        rfb.viewOnly = Boolean(profile.viewOnly);
        rfb.background = '#0a0d12';

        rfb.addEventListener('connect', () => {
          wasConnected = true;
          show('Terhubung');
          rfb.focus();
        });

        rfb.addEventListener('desktopname', (event) => {
          if (!cancelled && event.detail?.name) {
            desktopNameRef.current = event.detail.name;
            setDesktopName(event.detail.name);
          }
        });

        rfb.addEventListener('credentialsrequired', () => {
          if (!sentCredentials && (credentials.password || credentials.username)) {
            sentCredentials = true;
            rfb.sendCredentials(credentials);
            return;
          }
          failureReason = 'Server VNC meminta autentikasi. Periksa username atau password VNC lalu hubungkan ulang.';
          try { rfb.disconnect(); } catch {}
        });

        rfb.addEventListener('securityfailure', (event) => {
          const reason = event.detail?.reason;
          failureReason = reason ? `Autentikasi VNC ditolak: ${reason}` : 'Autentikasi VNC gagal.';
        });

        rfb.addEventListener('clipboard', (event) => {
          const incoming = event.detail?.text;
          if (incoming) {
            const normalized = normalizeVncNewlines(incoming);
            const lastSent = lastSentToRemoteRef.current;
            if (!(lastSent.text === normalized && Date.now() - lastSent.at < VNC_CLIPBOARD_ECHO_WINDOW_MS)) {
              lastRemoteClipboardTextRef.current = normalized;
              navigator.clipboard?.writeText(incoming).catch(() => {});
            }
          }
          if (profile.useSsh) {
            pullRemoteVncFilesRef.current?.();
          }
        });

        rfb.addEventListener('disconnect', (event) => {
          rfbRef.current = null;
          sshTokenRef.current = '';
          desktopNameRef.current = '';
          if (failureReason) {
            show('Gagal terhubung', failureReason);
          } else if (event.detail?.clean) {
            show('Terputus', 'Sesi VNC berakhir.');
          } else if (wasConnected) {
            show('Terputus', 'Koneksi VNC terputus.');
          } else {
            show('Gagal terhubung', 'Host VNC tidak dapat dijangkau atau menolak koneksi. Periksa alamat, port (biasanya 5900), dan server VNC.');
          }
        });
      } catch (error) {
        if (cancelled || error?.name === 'AbortError') return;
        const reason = error?.message || String(error);
        show('Gagal terhubung', reason);
      }
    }

    connect();
    return () => {
      cancelled = true;
      clearTimeout(bannerTimerRef.current);
      clearTimeout(pullFilesTimerRef.current);
      controller.abort();
      rfbRef.current = null;
      rfbClassRef.current = null;
      sshTokenRef.current = '';
      desktopNameRef.current = '';
      try { rfb?.disconnect(); } catch {}
    };
  }, [session, update]);

  const handleVncDragEnter = (event) => {
    if (!live || !canSshUpload) return;
    if (event.dataTransfer?.types && !Array.from(event.dataTransfer.types).includes('Files')) return;
    event.preventDefault();
    dragDepthRef.current += 1;
    setDragOver(true);
  };

  const handleVncDragOver = (event) => {
    if (!live || !canSshUpload) return;
    event.preventDefault();
  };

  const handleVncDragLeave = () => {
    dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
    if (dragDepthRef.current === 0) setDragOver(false);
  };

  const handleVncDrop = (event) => {
    dragDepthRef.current = 0;
    setDragOver(false);
    if (!live || !canSshUpload) return;
    event.preventDefault();
    const files = Array.from(event.dataTransfer?.files || []);
    if (files.length > 0) uploadFilesToVncSsh(files);
  };

  const subtitleText = `${session.profile.useSsh ? `${session.profile.sshUsername}@${session.profile.host}:${session.profile.sshPort || 22} → :${session.profile.port}` : destination(session.profile)}${canvasSize ? ` · ${canvasSize.width}×${canvasSize.height}` : ''}${desktopName ? ' · ' + desktopName : ''}${liteMode ? ' · Ringan' : ''}${session.profile.viewOnly ? ' · View-only' : ''}${zoom !== DEFAULT_ZOOM ? ` · Zoom ${zoom}%` : ''}`;

  return <section className="session" hidden={!visible}>
    <div className="session-bar">
      <div className="session-meta" title={subtitleText}>
        <strong>{session.profile.name} <span className="proto-badge vnc">{session.profile.useSsh ? 'VNC+SSH' : 'VNC'}</span></strong>
        <span>{subtitleText}</span>
      </div>
      <div className="actions">
        <select className="session-select" aria-label="Resolusi VNC" title="Pilih resolusi layar VPS" disabled={!live || session.profile.viewOnly} value={vncResolution} onChange={event => handleResolutionChange(event.target.value)}>
          {VNC_RESOLUTIONS.map(({ value, label }) => (
            <option key={value} value={value}>{label}</option>
          ))}
        </select>
        <select className="session-select" aria-label="Mode tampilan VNC" disabled={!live} value={scaleMode} onChange={event => setScaleMode(event.target.value)}>
          <option value="fit">Auto Fit</option>
          <option value="real">1:1 Asli</option>
        </select>
        <ZoomControl zoom={zoom} onChange={handleZoomChange} disabled={!live}/>
        <button type="button" disabled={!live || session.profile.viewOnly} onClick={() => syncLocalClipboardToVnc({ autoPaste: true, manual: true })} title={canSshUpload ? 'Tempel teks clipboard ke VNC (atau kirim file clipboard ke ~/Downloads VPS)' : 'Tempel teks clipboard komputer ini ke VNC'}>
          <ClipboardPaste size={15}/> <span>Paste</span>
        </button>
        {canSshUpload && (
          <>
            <input
              ref={fileInputRef}
              type="file"
              multiple
              hidden
              onChange={(event) => {
                const files = Array.from(event.target.files || []);
                event.target.value = '';
                if (files.length > 0) uploadFilesToVncSsh(files);
              }}
            />
            <button type="button" disabled={!live} onClick={() => fileInputRef.current?.click()} title="Kirim file dari komputer ini ke folder ~/Downloads di VPS lewat SSH">
              <Paperclip size={15}/> <span>File</span>
            </button>
          </>
        )}
        <button type="button" disabled={!live || session.profile.viewOnly} onClick={() => rfbRef.current?.sendCtrlAltDel()}>Ctrl + Alt + Del</button>
        <button type="button" className={focusMode ? 'active-btn' : ''} onClick={onToggleFocus} aria-pressed={focusMode} aria-label={focusMode ? 'Keluar mode fokus' : 'Mode fokus penuh'} title={focusMode ? 'Tampilkan header dan tab' : 'Mode fokus (sembunyikan header agar layar lebih penuh)'}>
          {focusMode ? <Minimize2 size={15}/> : <Maximize2 size={15}/>}
        </button>
        <button type="button" disabled={!live} onClick={() => surfaceWrap.current.requestFullscreen().catch(error => setDetail(error.message))} aria-label="Layar penuh" title="Layar penuh"><Expand size={16}/></button>
      </div>
    </div>
    {transferBanner && (
      <div className={'transfer-bar ' + transferBanner.kind} role="status">
        <span>{transferBanner.text}</span>
        <div className="transfer-bar-actions">
          <button type="button" className="icon-btn" aria-label="Tutup notifikasi" onClick={() => setTransferBanner(null)}>
            <X size={14}/>
          </button>
        </div>
      </div>
    )}
    <div
      className={'surface-wrap' + (dragOver ? ' drag-over' : '')}
      ref={surfaceWrap}
      onDragEnter={handleVncDragEnter}
      onDragOver={handleVncDragOver}
      onDragLeave={handleVncDragLeave}
      onDrop={handleVncDrop}
    >
      <div className="surface-viewport" ref={viewportRef}>
        <div className="vnc-surface" ref={surface}></div>
      </div>
      {dragOver && (
        <div className="drop-overlay" aria-hidden="true">
          <Upload size={34}/>
          <strong>Lepaskan file untuk dikirim ke VPS (~/Downloads)</strong>
          <span>File akan langsung diunggah lewat koneksi SSH.</span>
        </div>
      )}
      {!live && <div className="session-message overlay"><Cable size={28}/><h2>{status}</h2><p>{detail || 'Menunggu desktop VNC.'}</p></div>}
    </div>
    {live && detail && <p className="form-error">{detail}</p>}
  </section>;
}

function ProtocolIcon({ protocol }) {
  switch (protocol) {
    case 'chrome':
      return <Globe size={17}/>;
    case 'app':
      return <LayoutGrid size={17}/>;
    case 'ssh':
      return <Terminal size={17}/>;
    case 'sftp':
      return <FolderLock size={17}/>;
    case 'ftp':
      return <FolderOpen size={17}/>;
    case 'webdav':
      return <Globe size={17}/>;
    case 's3':
    case 'mysql':
    case 'postgres':
    case 'sqlite':
      return <Database size={17}/>;
    default:
      return <Monitor size={17}/>;
  }
}

// Memoized: sidebar typing, tab dragging and status updates re-render App, but must not re-render
// every open session (a DB grid or file list can hold tens of thousands of nodes).
const RemoteSession = React.memo(function RemoteSession({ session, visible, update, onZoomChange, onRdpResolutionChange, onVncResolutionChange, focusMode, onToggleFocus, saved, onSessionChange, liteMode = false }) {
  const proto = protocolOf(session.profile);
  if (proto === 'vnc') {
    return <VncSession session={session} visible={visible} update={update} onZoomChange={onZoomChange} onVncResolutionChange={onVncResolutionChange} focusMode={focusMode} onToggleFocus={onToggleFocus} liteMode={liteMode}/>;
  }
  if (proto === 'chrome') {
    return <ChromeCdpSession session={session} visible={visible} update={update} onZoomChange={onZoomChange} focusMode={focusMode} onToggleFocus={onToggleFocus} liteMode={liteMode}/>;
  }
  if (proto === 'app') {
    return <AppWindowSession session={session} visible={visible} update={update} onZoomChange={onZoomChange} focusMode={focusMode} onToggleFocus={onToggleFocus} liteMode={liteMode}/>;
  }
  if (proto === 'ssh') {
    return <SshTerminalSession session={session} visible={visible} update={update} focusMode={focusMode} onToggleFocus={onToggleFocus} liteMode={liteMode}/>;
  }
  if (isFileProtocol(proto)) {
    return <FileManagerSession session={session} visible={visible} update={update} focusMode={focusMode} onToggleFocus={onToggleFocus}/>;
  }
  if (isDatabaseProtocol(proto)) {
    return <DbSession session={session} saved={saved} onSessionChange={onSessionChange} visible={visible} update={update} focusMode={focusMode} onToggleFocus={onToggleFocus}/>;
  }
  return <RdpSession session={session} visible={visible} update={update} onZoomChange={onZoomChange} onRdpResolutionChange={onRdpResolutionChange} focusMode={focusMode} onToggleFocus={onToggleFocus} liteMode={liteMode}/>;
});

function Dialog({ title, subtitle, children, close }) {
  const modal = useRef(null);
  useEffect(() => { modal.current.showModal(); }, []);
  return <dialog ref={modal} onCancel={event => { event.preventDefault(); close(); }} aria-labelledby="dialog-title">
    <div className="dialog-head"><div><h2 id="dialog-title">{title}</h2><p>{subtitle}</p></div>
      <button type="button" className="icon-btn" aria-label="Tutup dialog" onClick={close}><X size={19}/></button></div>
    {children}
  </dialog>;
}

function AppearanceDialog({ appearance, setAppearance, close }) {
  const systemLabel = getSystemMode() === 'dark' ? 'Gelap' : 'Terang';
  const effectiveMode = resolveEffectiveMode(appearance.mode);
  return <Dialog title="Tema" subtitle="Atur mode warna dan gaya tampilan aplikasi." close={close}>
    <div className="appearance-dialog">
      <fieldset className="appearance-section">
        <legend>Mode warna</legend>
        <div className="mode-group">
          {COLOR_MODES.map(({ value, label }) => <label key={value} className="mode-choice">
            <input type="radio" name="color-mode" value={value} checked={appearance.mode === value} onChange={() => setAppearance(current => ({ ...current, mode: value }))}/>
            <span>{value === 'system' ? `${label} (${systemLabel})` : label}</span>
          </label>)}
        </div>
      </fieldset>
      <fieldset className="appearance-section">
        <legend>Gaya tema</legend>
        <div className="style-grid">
          {STYLES.map(({ value, label }) => <label key={value} className="appearance-choice">
            <span className="theme-preview" data-mode={effectiveMode} data-style={value} aria-hidden="true">
              <span className="theme-preview-sidebar"/>
              <span className="theme-preview-editor"><i/><i/><i/></span>
            </span>
            <span className="appearance-choice-foot">
              <span>{label}</span>
              <input type="radio" name="appearance-style" value={value} checked={appearance.style === value} onChange={() => setAppearance(current => ({ ...current, style: value }))}/>
            </span>
          </label>)}
        </div>
      </fieldset>
      <fieldset className="appearance-section">
        <legend>Performa (HP spek rendah)</legend>
        <label className="checkbox-field appearance-toggle">
          <input type="checkbox" checked={Boolean(appearance.liteMode)} onChange={event => setAppearance(current => ({ ...current, liteMode: event.target.checked }))}/>
          <span>Mode Ringan (Hemat RAM &amp; Bandwidth)</span>
        </label>
        <p className="appearance-hint">Membatasi resolusi otomatis RDP/VNC ke mode ringan, memakai warna RDP 16-bit dan kompresi VNC hemat, memperkecil riwayat SSH, serta menonaktifkan efek blur/animasi.</p>
      </fieldset>
      <footer><button type="button" className="primary" onClick={close}>Selesai</button></footer>
    </div>
  </Dialog>;
}

function ProfileForm({ folders = [], profile, mode = 'computer', save, remove, close }) {
  const initialProto = profile ? protocolOf(profile) : (mode === 'database' ? 'mysql' : 'rdp');
  const [form, setForm] = useState({
    ...defaults,
    ...profile,
    protocol: initialProto,
    port: profile?.port ?? defaultPortForProtocol(initialProto, profile?.ftpSecurity),
  });
  const [error, setError] = useState('');
  const [dbTest, setDbTest] = useState(null);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [probe, setProbe] = useState(null);
  const request = useRef(null);
  const keyFileInputRef = useRef(null);
  const proto = form.protocol;
  const isRdp = proto === 'rdp';
  const isVnc = proto === 'vnc';
  const isChrome = proto === 'chrome';
  const isApp = proto === 'app';
  const isSshFamily = proto === 'ssh' || proto === 'sftp';
  const isFtp = proto === 'ftp';
  const isWebDav = proto === 'webdav';
  const isS3 = proto === 's3';
  const isMysql = proto === 'mysql';
  const isPostgres = proto === 'postgres';
  const isDbServer = isMysql || isPostgres;
  const isSqlite = proto === 'sqlite';
  const isDb = isDbServer || isSqlite;
  const availableProtocols = isDb || mode === 'database' ? DB_PROTOCOLS : PROTOCOLS;

  useEffect(() => () => request.current?.abort(), []);

  const switchProtocol = (nextProtocol) => {
    if (form.protocol === nextProtocol) return;
    request.current?.abort();
    setProbe(null);
    setError('');
    const currentPort = String(form.port || '').trim();
    const prevDefault = defaultPortForProtocol(form.protocol, form.ftpSecurity);
    const nextDefault = defaultPortForProtocol(nextProtocol, form.ftpSecurity);
    const nextPort = !currentPort || currentPort === prevDefault ? nextDefault : currentPort;
    const nextHost = nextProtocol === 'chrome' && !String(form.host || '').trim() ? '127.0.0.1' : form.host;
    setForm(previous => ({ ...previous, protocol: nextProtocol, port: nextPort, host: nextHost }));
  };

  const field = (key) => ({
    value: form[key] ?? '',
    onChange: event => {
      const endpointChanged = key === 'host' || key === 'port';
      if (endpointChanged) {
        request.current?.abort();
        setProbe(null);
      }
      setForm({ ...form, ...(endpointChanged ? { fingerprint: '', sshFingerprint: '' } : {}), [key]: event.target.value });
    },
  });

  async function fetchFingerprint() {
    request.current?.abort();
    const controller = new AbortController();
    request.current = controller;
    setProbe({ pending: true });
    try {
      const response = await fetch(new URL('/api/fingerprint', window.__RDP_GATEWAY__ || location.href), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ host: form.host.trim(), port: Number(form.port) }),
        signal: controller.signal,
      });
      if (!response.ok) throw new Error(await response.text() || 'Fingerprint tidak dapat diambil.');
      const { sha256 } = await response.json();
      if (!controller.signal.aborted) setProbe({ sha256 });
    } catch (failure) {
      if (!controller.signal.aborted) setProbe({ error: failure.message });
    }
  }

  async function testDbConnection() {
    setError('');
    setDbTest({ pending: true });
    try {
      const portNum = Number(form.port || defaultPortForProtocol(proto));
      const response = await fetch(new URL('/api/db/test', window.__RDP_GATEWAY__ || location.href), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          engine: proto,
          host: form.host.trim(),
          port: isSqlite ? 0 : portNum,
          database: form.database.trim(),
          username: form.username.trim(),
          password: form.savedPassword || '',
          readOnly: Boolean(form.readOnly),
          useSsh: isDbServer && Boolean(form.useSsh),
          sshHost: form.sshHost.trim(),
          sshPort: Number(form.sshPort || 22) || 22,
          sshUsername: form.sshUsername.trim(),
          sshPassword: form.savedSshPassword || '',
          sshFingerprint: form.sshFingerprint.trim(),
        }),
      });
      if (!response.ok) throw new Error((await response.text()).trim() || 'Tes koneksi gagal.');
      const data = await response.json();
      setDbTest({ ok: true, message: data.message || 'Koneksi berhasil.' });
    } catch (failure) {
      setDbTest({ ok: false, message: failure?.message || 'Tes koneksi gagal.' });
    }
  }

  return <Dialog title={profile?.id ? 'Edit koneksi' : (isDb ? 'Manage Database Connection' : 'Koneksi baru')} subtitle={isDb ? 'Pilih MySQL, PostgreSQL, atau SQLite (Default Schema opsional).' : 'Pilih protokol remote desktop, terminal, atau file manager.'} close={close}>
    <form onSubmit={event => {
      event.preventDefault();
      const host = form.host.trim();
      const name = form.name.trim();
      const username = form.username.trim();
      const sshUsername = form.sshUsername.trim();
      const sshPortNum = Number(form.sshPort || 22);
      const portNum = Number(form.port || defaultPortForProtocol(proto, form.ftpSecurity));

      if (!name) {
        setError('Nama koneksi wajib diisi.');
        return;
      }
      if (isWebDav) {
        const rawUrl = form.webdavUrl.trim();
        try {
          const parsed = new URL(rawUrl);
          if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
            throw new Error('bad scheme');
          }
        } catch {
          setError('Isi URL WebDAV lengkap dengan http:// atau https://.');
          return;
        }
      } else if (isS3) {
        if (!form.s3Bucket.trim() || !form.s3AccessKey.trim()) {
          setError('Nama Bucket S3 dan Access Key ID wajib diisi.');
          return;
        }
        if (form.s3Endpoint.trim()) {
          try {
            const parsed = new URL(form.s3Endpoint.trim());
            if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') throw new Error('bad');
          } catch {
            setError('Endpoint S3 harus diawali http:// atau https://.');
            return;
          }
        }
      } else if (isSqlite) {
        if (!form.database.trim()) {
          setError('Path file SQLite (atau :memory:) wajib diisi.');
          return;
        }
      } else if (isApp) {
        // Aplikasi lokal di PC ini tidak memerlukan Host/Port
      } else {
        if (!host || /[\s/\\?#@]/.test(host) || !Number.isInteger(portNum) || portNum < 1 || portNum > 65535) {
          setError('Isi Host/IP dan Port (1–65535) dengan benar.');
          return;
        }
        if ((isRdp || isSshFamily || isDbServer) && !username) {
          setError('Username wajib diisi untuk protokol ini.');
          return;
        }
      }
      if ((isVnc || isDbServer) && form.useSsh && (!sshUsername || !Number.isInteger(sshPortNum) || sshPortNum < 1 || sshPortNum > 65535)) {
        setError('Isi Username SSH dan Port SSH (1–65535) dengan benar.');
        return;
      }
      if (isDbServer && form.useSsh && !form.sshHost.trim()) {
        setError('Isi Host SSH untuk tunnel database.');
        return;
      }

      save({
        ...form,
        protocol: proto,
        id: profile?.id || crypto.randomUUID(),
        name,
        host: isWebDav || isS3 || isSqlite || isApp ? '' : host,
        port: isWebDav || isS3 || isSqlite || isApp ? '' : String(portNum),
        username: isS3 || isSqlite || isApp ? '' : username,
        appProcess: isApp ? form.appProcess.trim() : '',
        appInputMode: isApp ? (['background', 'cdp'].includes(form.appInputMode) ? form.appInputMode : 'compatible') : 'compatible',
        appNoHoverCursorHijack: isApp ? (form.appNoHoverCursorHijack !== false) : true,
        appCdpPort: isApp ? String(Number(form.appCdpPort || 9333) || 9333) : '9333',
        database: isDb ? form.database.trim() : '',
        readOnly: isDb ? Boolean(form.readOnly) : false,
        domain: isRdp ? form.domain.trim() : '',
        fingerprint: isRdp ? form.fingerprint.replace(/[: ]/g, '').toLowerCase() : '',
        vncResolution: isVnc ? (form.vncResolution || 'auto') : 'auto',
        zoom: normalizeZoom(form.zoom),
        resolutionPinned: true,
        viewOnly: isVnc ? Boolean(form.viewOnly) : false,
        useSsh: isVnc || isDbServer ? Boolean(form.useSsh) : false,
        sshHost: isDbServer && form.useSsh ? form.sshHost.trim() : '',
        sshPort: (isVnc || isDbServer) && form.useSsh ? String(sshPortNum) : '22',
        sshUsername: (isVnc || isDbServer) && form.useSsh ? sshUsername : '',
        sshFingerprint: ((isVnc || isDbServer) && form.useSsh) || isSshFamily ? form.sshFingerprint.trim() : '',
        privateKey: isSshFamily ? (form.privateKey || '') : '',
        initialPath: proto === 'sftp' || isFtp ? form.initialPath.trim() : '',
        ftpSecurity: isFtp ? (form.ftpSecurity || 'plain') : 'plain',
        insecureTls: (isFtp && form.ftpSecurity !== 'plain') || isWebDav || isS3 ? Boolean(form.insecureTls) : false,
        webdavUrl: isWebDav ? form.webdavUrl.trim() : '',
        s3Bucket: isS3 ? form.s3Bucket.trim() : '',
        s3Region: isS3 ? (form.s3Region.trim() || 'us-east-1') : 'us-east-1',
        s3Endpoint: isS3 ? form.s3Endpoint.trim() : '',
        s3AccessKey: isS3 ? form.s3AccessKey.trim() : '',
        s3PathStyle: isS3 ? Boolean(form.s3PathStyle) : false,
        s3Prefix: isS3 ? form.s3Prefix.trim() : '',
        terminalFontSize: proto === 'ssh' ? (Number(form.terminalFontSize) || 14) : 14,
        savePassword: Boolean(form.savePassword),
        savedPassword: form.savePassword ? (form.savedPassword || '') : '',
        savedSshPassword: form.savePassword && (isVnc || isDbServer) && form.useSsh ? (form.savedSshPassword || '') : '',
        savedSessionToken: form.savePassword && isS3 ? (form.savedSessionToken || '') : '',
      });
    }}>
      <div className="protocol-switch" role="group" aria-label="Protokol koneksi">
        {availableProtocols.map(({ value, label, title }) => (
          <button
            key={value}
            type="button"
            className={proto === value ? 'active' : ''}
            aria-pressed={proto === value}
            title={title}
            onClick={() => switchProtocol(value)}
          >
            {label}
          </button>
        ))}
      </div>

      <label>
        Nama koneksi
        <input required placeholder={isMysql ? 'laragon MySQL' : isPostgres ? 'Production DB' : isSqlite ? 'Local SQLite' : isApp ? 'Paint / GitHub Desktop' : isChrome ? 'Browser Lokal' : isS3 ? 'Bucket Backup S3' : isWebDav ? 'Nextcloud WebDAV' : isSshFamily ? 'VPS Production' : isFtp ? 'FTP Server' : isVnc ? 'Server VNC' : 'PC kantor'} autoFocus {...field('name')}/>
      </label>

      {folders.length > 0 && <label>
        Folder <small>opsional</small>
        <select value={folders.some(folder => folder.id === form.folderId) ? form.folderId : ''} onChange={event => setForm({ ...form, folderId: event.target.value })}>
          <option value="">Tanpa folder</option>
          {groupByFolder([], folders).groups.map(({ folder }) => <option key={folder.id} value={folder.id}>{folder.name}</option>)}
        </select>
      </label>}

      {isSqlite && <>
        <label>
          Path File SQLite <small>atau :memory:</small>
          <input required placeholder="C:\data\app.db atau :memory:" {...field('database')}/>
        </label>
        <label className="checkbox-field">
          <input type="checkbox" checked={Boolean(form.readOnly)} onChange={e => setForm({ ...form, readOnly: e.target.checked })}/>
          <span>Mode Read-Only (blokir INSERT/UPDATE/DELETE/DDL)</span>
        </label>
      </>}

      {isWebDav && <>
        <label>
          URL WebDAV
          <input required type="url" placeholder="https://cloud.example.com/remote.php/dav/files/user/" {...field('webdavUrl')}/>
        </label>
        <label>
          Username <small>opsional</small>
          <input placeholder="user@example.com" {...field('username')}/>
        </label>
        <label className="checkbox-field">
          <input type="checkbox" checked={Boolean(form.insecureTls)} onChange={e => setForm({ ...form, insecureTls: e.target.checked })}/>
          <span>Izinkan sertifikat HTTPS self-signed</span>
        </label>
      </>}

      {isS3 && <>
        <div className="fields">
          <label>Nama Bucket<input required placeholder="my-bucket" {...field('s3Bucket')}/></label>
          <label>Region<input placeholder="us-east-1 / ap-southeast-1" {...field('s3Region')}/></label>
        </div>
        <label>Access Key ID<input required placeholder="AKIA..." {...field('s3AccessKey')}/></label>
        <label>Endpoint Custom <small>opsional (MinIO / R2 / Spaces / Wasabi)</small><input type="url" placeholder="Kosongkan untuk Amazon S3 standar" {...field('s3Endpoint')}/></label>
        <label>Prefix Awal <small>opsional</small><input placeholder="backups/2026/" {...field('s3Prefix')}/></label>
        <label className="checkbox-field">
          <input type="checkbox" checked={Boolean(form.s3PathStyle)} onChange={e => setForm({ ...form, s3PathStyle: e.target.checked })}/>
          <span>Gunakan URL Path-Style (wajib untuk kebanyakan MinIO)</span>
        </label>
        <label className="checkbox-field">
          <input type="checkbox" checked={Boolean(form.insecureTls)} onChange={e => setForm({ ...form, insecureTls: e.target.checked })}/>
          <span>Izinkan sertifikat HTTPS self-signed</span>
        </label>
      </>}

      {!isWebDav && !isS3 && !isSqlite && !isApp && (
        <div className="fields host-fields">
          <label>Hostname / IP<input required placeholder={isDbServer ? '127.0.0.1' : '192.168.1.20'} {...field('host')}/></label>
          <label>{isVnc && form.useSsh ? <>Port VNC <small>server</small></> : 'Port'}<input required type="number" min="1" max="65535" {...field('port')}/></label>
        </div>
      )}

      {isDbServer && <>
        <div className="fields">
          <label>Username<input required placeholder={isMysql ? 'root' : 'postgres'} {...field('username')}/></label>
          <label>Default Schema <small>opsional</small><input placeholder="Kosongkan untuk semua schema" {...field('database')}/></label>
        </div>
        <label className="checkbox-field"><input type="checkbox" checked={Boolean(form.readOnly)} onChange={e => setForm({ ...form, readOnly: e.target.checked })}/><span>Mode Read-Only (blokir INSERT/UPDATE/DELETE/DDL)</span></label>
        <label className="checkbox-field"><input type="checkbox" checked={Boolean(form.useSsh)} onChange={e => setForm({ ...form, useSsh: e.target.checked, sshPort: form.sshPort || '22' })}/><span>Standard TCP/IP over SSH</span></label>
        {form.useSsh && <div className="ssh-box">
          <label>Host SSH<input required placeholder="bastion.example.com" {...field('sshHost')}/></label>
          <div className="fields host-fields">
            <label>Username SSH<input required placeholder="root / ubuntu" {...field('sshUsername')}/></label>
            <label>Port SSH<input required type="number" min="1" max="65535" {...field('sshPort')}/></label>
          </div>
          <label>Fingerprint SSH <small>opsional</small><input placeholder="SHA256:... (kosongkan untuk otomatis)" {...field('sshFingerprint')}/></label>
        </div>}
      </>}

      {isVnc && <>
        <label className="checkbox-field"><input type="checkbox" checked={Boolean(form.useSsh)} onChange={event => setForm({ ...form, useSsh: event.target.checked, sshPort: form.sshPort || '22' })}/><span>Lewat SSH Tunnel (tanpa PuTTY)</span></label>
        {form.useSsh && <div className="ssh-box">
          <div className="fields host-fields">
            <label>Username SSH<input required placeholder="root / ubuntu" {...field('sshUsername')}/></label>
            <label>Port SSH<input required type="number" min="1" max="65535" {...field('sshPort')}/></label>
          </div>
          <label>Fingerprint SSH <small>opsional</small><input placeholder="SHA256:... (kosongkan untuk otomatis)" {...field('sshFingerprint')}/></label>
        </div>}
        <label>Username VNC <small>opsional</small><input placeholder="opsional" {...field('username')}/></label>
        <label>Resolusi VNC
          <select value={form.vncResolution || 'auto'} onChange={event => setForm(previous => ({ ...previous, vncResolution: event.target.value }))}>
            {VNC_RESOLUTIONS.map(({ value, label }) => (
              <option key={value} value={value}>{label}</option>
            ))}
          </select>
        </label>
        <label className="checkbox-field"><input type="checkbox" checked={Boolean(form.viewOnly)} onChange={event => setForm({ ...form, viewOnly: event.target.checked })}/><span>Mode lihat saja (View-only)</span></label>
      </>}

      {isRdp && <>
        <div className="fields"><label>Username<input required placeholder="administrator" {...field('username')}/></label>
          <label>Domain <small>opsional</small><input placeholder="OFFICE" {...field('domain')}/></label></div>
        <label>Resolusi<select {...field('resolution')}>
          {RDP_RESOLUTIONS.map(({ value, label }) => (
            <option key={value} value={value}>{label}</option>
          ))}
        </select></label>
        <label>Fingerprint SHA-256 <small>opsional</small><input pattern="(?=(?:[: ]*[0-9a-fA-F]){64}[: ]*$)[0-9a-fA-F: ]+" title="64 digit heksadesimal, pemisah titik dua atau spasi diperbolehkan" placeholder="Untuk sertifikat self-signed" {...field('fingerprint')}/></label>
        <div className="fingerprint-tools">
          <button type="button" onClick={fetchFingerprint} disabled={probe?.pending || !form.host.trim() || !Number.isInteger(Number(form.port)) || Number(form.port) < 1 || Number(form.port) > 65535}>
            {probe?.pending ? 'Membaca sertifikat…' : 'Ambil fingerprint dari host'}
          </button>
          {probe?.error && <p role="alert" className="form-error">{probe.error}</p>}
          {probe?.sha256 && <div className="fingerprint-review">
            <code tabIndex="0">{probe.sha256}</code>
            <p>Cocokkan dengan fingerprint dari komputer tujuan atau admin sebelum dipakai.</p>
            <button type="button" onClick={() => {
              setForm(previous => ({ ...previous, fingerprint: probe.sha256 }));
              setProbe(null);
            }}>Gunakan fingerprint ini</button>
          </div>}
        </div>
      </>}

      {isSshFamily && <>
        <label>Username SSH<input required placeholder="root / ubuntu" {...field('username')}/></label>
        {proto === 'sftp' && (
          <label>Folder Awal <small>opsional</small><input placeholder="/var/www atau biarkan kosong untuk home" {...field('initialPath')}/></label>
        )}
        {proto === 'ssh' && (
          <label>Ukuran Font Terminal
            <input type="number" min="10" max="26" value={form.terminalFontSize || 14} onChange={e => setForm({ ...form, terminalFontSize: Number(e.target.value) || 14 })}/>
          </label>
        )}
        <label>
          <span className="label-row">
            <span>Private Key PEM <small>opsional (kosongkan jika pakai password)</small></span>
            <input
              ref={keyFileInputRef}
              type="file"
              accept=".pem,.key,.ppk,.txt"
              hidden
              onChange={async (e) => {
                const file = e.target.files?.[0];
                e.target.value = '';
                if (!file) return;
                const txt = await file.text();
                setForm(prev => ({ ...prev, privateKey: txt }));
              }}
            />
            <button type="button" className="inline-pick-btn" onClick={() => keyFileInputRef.current?.click()}>Pilih file key</button>
          </span>
          <textarea rows={3} placeholder="-----BEGIN OPENSSH PRIVATE KEY-----" value={form.privateKey || ''} onChange={e => setForm({ ...form, privateKey: e.target.value })}/>
        </label>
        <label>Fingerprint SSH <small>opsional</small><input placeholder="SHA256:... (kosongkan untuk otomatis)" {...field('sshFingerprint')}/></label>
      </>}

      {isFtp && <>
        <div className="fields">
          <label>Keamanan FTP
            <select
              value={form.ftpSecurity || 'plain'}
              onChange={e => {
                const nextSec = e.target.value;
                const oldDefault = defaultPortForProtocol('ftp', form.ftpSecurity);
                const nextDefault = defaultPortForProtocol('ftp', nextSec);
                const nextPort = !form.port || form.port === oldDefault ? nextDefault : form.port;
                setForm({ ...form, ftpSecurity: nextSec, port: nextPort });
              }}
            >
              <option value="plain">FTP Biasa (Port 21)</option>
              <option value="explicit">FTPS Explicit TLS (AUTH TLS)</option>
              <option value="implicit">FTPS Implicit TLS (Port 990)</option>
            </select>
          </label>
          <label>Username <small>kosong = anonymous</small><input placeholder="anonymous" {...field('username')}/></label>
        </div>
        <label>Folder Awal <small>opsional</small><input placeholder="/public_html" {...field('initialPath')}/></label>
        {(form.ftpSecurity === 'explicit' || form.ftpSecurity === 'implicit') && (
          <label className="checkbox-field">
            <input type="checkbox" checked={Boolean(form.insecureTls)} onChange={e => setForm({ ...form, insecureTls: e.target.checked })}/>
            <span>Izinkan sertifikat FTPS self-signed</span>
          </label>
        )}
      </>}

      {isChrome && (
        <div className="ssh-box">
          <label>
            Jenis Browser
            <select value={form.chromeBrowser || 'auto'} onChange={e => setForm(f => ({ ...f, chromeBrowser: e.target.value }))}>
              <option value="chrome">Google Chrome</option>
              <option value="brave">Brave Browser</option>
              <option value="auto">Otomatis (Chrome / Brave)</option>
            </select>
          </label>
          <small>Mengontrol tab Chrome atau Brave di background lewat CDP tanpa mengganggu mouse &amp; keyboard PC. Gunakan host <code>127.0.0.1</code> dan port <code>9222</code> untuk browser di komputer ini.</small>
        </div>
      )}

      {isApp && (
        <div className="ssh-box">
          <label>
            Target Aplikasi <small>opsional (kosongkan untuk pilih saat sesi dibuka)</small>
            <input placeholder={form.appInputMode === 'cdp' ? 'GitHubDesktop.exe / Code.exe / Discord.exe' : 'mspaint.exe / GitHubDesktop.exe'} {...field('appProcess')}/>
          </label>
          <label>
            Mode Input
            <select value={form.appInputMode || 'compatible'} onChange={e => setForm(f => ({ ...f, appInputMode: e.target.value }))}>
              <option value="compatible">Compatible (SendInput — Semua Aplikasi)</option>
              <option value="background">Background (PostMessage — Win32 Klasik)</option>
              <option value="cdp">⚡ CDP Background (2 Kursor — Khusus Electron)</option>
            </select>
          </label>
          {form.appInputMode === 'cdp' && (
            <label>
              Port CDP Electron
              <input type="number" min="1" max="65535" placeholder="9333" {...field('appCdpPort')}/>
            </label>
          )}
          {form.appInputMode !== 'cdp' && (
            <label className="checkbox-field">
              <input
                type="checkbox"
                checked={form.appNoHoverCursorHijack !== false}
                onChange={e => setForm(f => ({ ...f, appNoHoverCursorHijack: e.target.checked }))}
              />
              <span>Cegah kursor geser saat hover (no-hover-cursor-hijack)</span>
            </label>
          )}
          <small>{form.appInputMode === 'cdp' ? 'Khusus aplikasi Electron (GitHub Desktop, VS Code, Discord, dll.) — 100% di background tanpa mengganggu mouse PC utama.' : 'Mengakses jendela aplikasi yang sedang berjalan di komputer ini (PC lokal, tanpa Host/Port). Saat opsi no-hover-cursor-hijack aktif (default), kursor hanya berpindah ketika klik, drag, atau scroll.'}</small>
        </div>
      )}

      {(isRdp || isVnc || isChrome || isApp) && (
        <label>Zoom tampilan awal
          <select value={normalizeZoom(form.zoom)} onChange={event => setForm(previous => ({ ...previous, zoom: normalizeZoom(event.target.value) }))}>
            {ZOOM_LEVELS.map(step => (
              <option key={step} value={step}>{step === DEFAULT_ZOOM ? '100% (Normal)' : `${step}%`}</option>
            ))}
          </select>
        </label>
      )}

      {!isChrome && !isSqlite && !isApp && (
        <label className="checkbox-field">
          <input type="checkbox" checked={Boolean(form.savePassword)} onChange={event => {
            const checked = event.target.checked;
            setForm(previous => ({
              ...previous,
              savePassword: checked,
              ...(checked ? {} : { savedPassword: '', savedSshPassword: '', savedSessionToken: '' }),
            }));
          }}/>
          <span>{isS3 ? 'Simpan Secret Key di perangkat ini' : 'Simpan password di perangkat ini'} <small>opsional</small></span>
        </label>
      )}

      {!isChrome && !isSqlite && !isApp && form.savePassword && <div className="ssh-box">
        {(isVnc || isDbServer) && form.useSsh ? <>
          <label>Password SSH <small>opsional</small><input type="password" autoComplete="off" placeholder="Biarkan kosong jika diisi saat konek" {...field('savedSshPassword')}/></label>
          <label>{isMysql ? 'Password MySQL' : isPostgres ? 'Password PostgreSQL' : 'Password VNC'} <small>opsional</small><input type="password" autoComplete="off" placeholder="Opsional" {...field('savedPassword')}/></label>
        </> : isS3 ? <>
          <label>Secret Access Key S3<input type="password" autoComplete="off" placeholder="Secret key…" {...field('savedPassword')}/></label>
          <label>Session Token STS <small>opsional</small><input type="password" autoComplete="off" placeholder="Kosongkan jika bukan credential sementara" {...field('savedSessionToken')}/></label>
        </> : (
          <label>{isSshFamily ? (form.privateKey?.trim() ? 'Passphrase Key SSH' : 'Password SSH') : isVnc ? 'Password VNC' : isMysql ? 'Password MySQL' : isPostgres ? 'Password PostgreSQL' : isFtp ? 'Password FTP' : isWebDav ? 'Password WebDAV' : 'Password RDP'} <small>opsional</small><input type="password" autoComplete="off" placeholder="Biarkan kosong jika diisi saat konek" {...field('savedPassword')}/></label>
        )}
        <small>Kredensial disimpan di penyimpanan lokal perangkat ini saja.</small>
      </div>}

      {dbTest && !dbTest.pending && (
        <p role="status" className={dbTest.ok ? 'db-test-ok' : 'form-error'}>{dbTest.message}</p>
      )}
      {error && <p role="alert" className="form-error">{error}</p>}
      <footer>{profile?.id && <button type="button" className="danger" onClick={() => confirmDelete ? remove() : setConfirmDelete(true)}><Trash2 size={16}/> {confirmDelete ? 'Konfirmasi hapus' : 'Hapus'}</button>}{isDb && <button type="button" onClick={testDbConnection} disabled={Boolean(dbTest?.pending)}>{dbTest?.pending ? 'Menguji…' : 'Test Connection'}</button>}<button type="button" onClick={close}>Batal</button><button type="submit" className="primary">Simpan koneksi</button></footer>
    </form>
  </Dialog>;
}

function ConnectForm({ profile, start, close }) {
  const proto = protocolOf(profile);
  const isVnc = proto === 'vnc';
  const isMysql = proto === 'mysql';
  const isPostgres = proto === 'postgres';
  const isDbServer = isMysql || isPostgres;
  const viaSsh = (isVnc || isDbServer) && Boolean(profile.useSsh);
  const isSshFamily = proto === 'ssh' || proto === 'sftp';
  const isFtp = proto === 'ftp';
  const isWebDav = proto === 'webdav';
  const isS3 = proto === 's3';
  const hasPrivateKey = isSshFamily && Boolean(String(profile.privateKey || '').trim());

  const [password, setPassword] = useState(() => (profile.savePassword ? (profile.savedPassword || '') : ''));
  const [sshPassword, setSshPassword] = useState(() => (profile.savePassword ? (profile.savedSshPassword || '') : ''));
  const [sessionToken, setSessionToken] = useState(() => (profile.savePassword ? (profile.savedSessionToken || '') : ''));
  const [remember, setRemember] = useState(() => Boolean(profile.savePassword));

  const subtitle = viaSsh
    ? (isDbServer
      ? `SSH ${profile.sshUsername}@${profile.sshHost}:${profile.sshPort || 22} → ${destination(profile)}`
      : `SSH ${profile.sshUsername}@${profile.host}:${profile.sshPort || 22} → VNC :${profile.port}`)
    : isS3
      ? `${profile.s3AccessKey} · ${destination(profile)}`
      : `${profile.username ? profile.username + ' · ' : ''}${protocolBadge(profile)} · ${destination(profile)}`;

  const mainLabel = isS3
    ? 'Secret Access Key S3'
    : isSshFamily
      ? (hasPrivateKey ? <>Passphrase Key SSH <small>opsional jika key tanpa passphrase</small></> : 'Password SSH')
      : isVnc
        ? <>Password VNC <small>opsional jika tanpa password</small></>
        : isMysql
          ? <>Password MySQL <small>opsional jika tanpa password</small></>
          : isPostgres
            ? <>Password PostgreSQL <small>opsional jika trust/kosong</small></>
            : isFtp
              ? <>Password FTP <small>opsional untuk anonymous</small></>
              : isWebDav
                ? <>Password WebDAV <small>opsional</small></>
                : 'Password RDP';

  const requireMain = isS3 || (proto === 'rdp') || (isSshFamily && !hasPrivateKey);

  return <Dialog title={'Hubungkan ke ' + profile.name} subtitle={subtitle} close={close}>
    <form onSubmit={event => {
      event.preventDefault();
      start(profile, { password, sshPassword, privateKey: profile.privateKey || '', sessionToken, remember });
    }}>
      {viaSsh && <label>
        Password SSH
        <input type="password" autoComplete="off" required autoFocus value={sshPassword} onChange={event => setSshPassword(event.target.value)}/>
      </label>}
      <label>
        {mainLabel}
        <input type="password" autoComplete="off" required={requireMain} autoFocus={!viaSsh} value={password} onChange={event => setPassword(event.target.value)}/>
      </label>
      {isS3 && <label>
        Session Token STS <small>opsional</small>
        <input type="password" autoComplete="off" placeholder="Hanya jika memakai STS temporary credentials" value={sessionToken} onChange={event => setSessionToken(event.target.value)}/>
      </label>}
      <label className="checkbox-field">
        <input type="checkbox" checked={remember} onChange={event => setRemember(event.target.checked)}/>
        <span>{isS3 ? 'Simpan Secret Key di perangkat ini' : 'Simpan password di perangkat ini'}</span>
      </label>
      <footer><button type="button" onClick={close}>Batal</button><button type="submit" className="primary"><ArrowUpRight size={16}/> Hubungkan</button></footer>
    </form>
  </Dialog>;
}

function App() {
  // Connections and their folders, as they are stored.
  const [items, setItems] = useState(readProfiles);
  const { profiles, folders } = useMemo(() => splitItems(items), [items]);
  const [sessions, setSessions] = useState([]);
  const [tabOrder, setTabOrder] = useState([]);
  const [tabDrag, setTabDrag] = useState(null);
  const [statuses, setStatuses] = useState({});
  const [selected, setSelected] = useState(null);
  const [query, setQuery] = useState('');
  const [workspaceMode, setWorkspaceMode] = useState('computer');
  const [dialog, setDialog] = useState(null);
  const [storageError, setStorageError] = useState('');
  const [sidebarHidden, setSidebarHidden] = useState(false);
  const [focusMode, setFocusMode] = useState(false);
  const [appearance, setAppearance] = useState(loadAppearance);
  const saveRevisionRef = useRef(0);
  const sessionsRef = useRef(sessions);
  sessionsRef.current = sessions;
  const tabsNavRef = useRef(null);
  const tabElsRef = useRef(new Map());
  const dragSessionRef = useRef(null);
  const suppressTabClickRef = useRef(false);
  const suppressClickTimerRef = useRef(null);
  const orderedIds = reconcileTabOrder(tabOrder, sessions);
  const orderedSessions = orderSessions(sessions, orderedIds);
  const update = React.useCallback((id, status) => setStatuses(previous => (previous[id] === status ? previous : { ...previous, [id]: status })), []);
  const toggleFocus = React.useCallback(() => setFocusMode(active => !active), []);
  useMcpBridge({ url: mcpBridgeUrl, active: mcpAvailable, profiles, sessions, statuses });
  const modeProfiles = profiles.filter(profile => workspaceModeOf(profile) === workspaceMode);
  const modeFolders = folders.filter(folder => folder.mode === workspaceMode);
  const filtered = modeProfiles.filter(profile => [
    profile.name,
    profile.host,
    profile.database || '',
    profile.username || '',
    profile.sshUsername || '',
    profile.webdavUrl || '',
    profile.s3Bucket || '',
    profile.s3Endpoint || '',
    profile.s3Region || '',
    protocolOf(profile),
    protocolBadge(profile),
    profile.useSsh ? 'ssh' : '',
  ].some(value => String(value || '').toLowerCase().includes(query.trim().toLowerCase())));
  const filteredIds = new Set(filtered.map(profile => profile.id));

  useLayoutEffect(() => {
    applyAppearance(appearance);
    saveAppearance(appearance);
  }, [appearance]);

  const updateAppearance = React.useCallback((updater) => {
    setAppearance((current) => {
      const next = typeof updater === 'function' ? updater(current) : updater;
      saveSharedAppearance(next).catch(() => {});
      return next;
    });
  }, []);

  useEffect(() => {
    let active = true;

    async function syncWorkspace() {
      const revisionAtStart = saveRevisionRef.current;
      try {
        const remote = await fetchSharedProfiles();
        if (!active || remote === null || saveRevisionRef.current !== revisionAtStart) return;

        let migrated = false;
        try {
          migrated = localStorage.getItem(profilesMigratedKey) === '1';
        } catch {}

        let resolved = remote;
        if (!migrated) {
          const local = readProfiles();
          const seenIds = new Set(remote.map(item => item.id).filter(Boolean));
          const missingLocal = local.filter(item => !item.id || !seenIds.has(item.id));
          if (missingLocal.length > 0) {
            resolved = [...remote, ...missingLocal];
            await saveSharedProfiles(resolved);
          }
          try { localStorage.setItem(profilesMigratedKey, '1'); } catch {}
        }

        if (!active || saveRevisionRef.current !== revisionAtStart) return;
        writeProfilesCache(resolved);
        setItems(resolved);
      } catch {}

      try {
        const remoteAppearance = await fetchSharedAppearance();
        if (!active) return;
        if (remoteAppearance && typeof remoteAppearance === 'object' && remoteAppearance.mode && remoteAppearance.style) {
          const nextLiteMode = Boolean(remoteAppearance.liteMode);
          setAppearance((current) => (
            current.mode === remoteAppearance.mode
            && current.style === remoteAppearance.style
            && Boolean(current.liteMode) === nextLiteMode
              ? current
              : { mode: remoteAppearance.mode, style: remoteAppearance.style, liteMode: nextLiteMode }
          ));
        } else {
          saveSharedAppearance(loadAppearance()).catch(() => {});
        }
      } catch {}
    }

    syncWorkspace();

    const onFocusOrVisible = () => {
      if (document.visibilityState === 'hidden') return;
      syncWorkspace();
    };
    window.addEventListener('focus', onFocusOrVisible);
    document.addEventListener('visibilitychange', onFocusOrVisible);
    return () => {
      active = false;
      window.removeEventListener('focus', onFocusOrVisible);
      document.removeEventListener('visibilitychange', onFocusOrVisible);
    };
  }, []);

  useEffect(() => {
    const media = window.matchMedia?.('(prefers-color-scheme: dark)');
    const onSchemeChange = () => {
      if (appearance.mode === 'system') applyAppearance(appearance);
    };
    const onStorage = (event) => {
      if (event.key === APPEARANCE_KEY) setAppearance(loadAppearance());
      if (event.key === storageKey) setItems(readProfiles());
    };
    media?.addEventListener?.('change', onSchemeChange);
    window.addEventListener('storage', onStorage);
    return () => {
      media?.removeEventListener?.('change', onSchemeChange);
      window.removeEventListener('storage', onStorage);
    };
  }, [appearance]);

  function commitProfiles(nextProfiles, nextFolders = folders) {
    const next = [...nextFolders, ...nextProfiles];
    saveRevisionRef.current += 1;
    const cached = writeProfilesCache(next);
    try { localStorage.setItem(profilesMigratedKey, '1'); } catch {}
    setItems(next);
    saveSharedProfiles(next)
      .then(() => setStorageError(''))
      .catch(() => {
        if (!cached) {
          setStorageError('Penyimpanan lokal tidak tersedia. Perubahan berlaku sampai halaman dimuat ulang.');
        }
      });
  }

  function persist(nextProfiles, nextFolders) {
    commitProfiles(nextProfiles, nextFolders);
    setDialog(null);
  }

  const saveProfileZoom = React.useCallback((profileId, nextZoom) => {
    if (!profileId) return;
    const normalized = normalizeZoom(nextZoom);
    setItems((current) => {
      let changed = false;
      const next = current.map((item) => {
        if (item.id === profileId && normalizeZoom(item.zoom) !== normalized) {
          changed = true;
          return { ...item, zoom: normalized };
        }
        return item;
      });
      if (!changed) return current;
      saveRevisionRef.current += 1;
      writeProfilesCache(next);
      try { localStorage.setItem(profilesMigratedKey, '1'); } catch {}
      saveSharedProfiles(next).catch(() => {});
      return next;
    });
  }, []);

  const saveProfileRdpResolution = React.useCallback((profileId, nextResolution) => {
    if (!profileId) return;
    const value = String(nextResolution || 'auto');
    setItems((current) => {
      let changed = false;
      const next = current.map((item) => {
        if (item.id === profileId && ((item.resolution || 'auto') !== value || item.resolutionPinned !== true)) {
          changed = true;
          return { ...item, resolution: value, resolutionPinned: true };
        }
        return item;
      });
      if (!changed) return current;
      saveRevisionRef.current += 1;
      writeProfilesCache(next);
      try { localStorage.setItem(profilesMigratedKey, '1'); } catch {}
      saveSharedProfiles(next).catch(() => {});
      return next;
    });
  }, []);

  const saveProfileVncResolution = React.useCallback((profileId, nextResolution) => {
    if (!profileId) return;
    const value = String(nextResolution || 'auto');
    setItems((current) => {
      let changed = false;
      const next = current.map((item) => {
        if (item.id === profileId && (item.vncResolution || 'auto') !== value) {
          changed = true;
          return { ...item, vncResolution: value };
        }
        return item;
      });
      if (!changed) return current;
      saveRevisionRef.current += 1;
      writeProfilesCache(next);
      try { localStorage.setItem(profilesMigratedKey, '1'); } catch {}
      saveSharedProfiles(next).catch(() => {});
      return next;
    });
  }, []);

  useEffect(() => () => {
    dragSessionRef.current?.cancel();
    clearTimeout(suppressClickTimerRef.current);
  }, []);

  useEffect(() => {
    dragSessionRef.current?.cancel();
  }, [sessions]);

  function start(profile, { password = '', sshPassword = '', privateKey = '', sessionToken = '', remember = false } = {}) {
    let activeProfile = profile;
    const isS3 = protocolOf(profile) === 's3';
    const shouldUpdateSaved = remember || profile.savePassword || profile.savedPassword || profile.savedSshPassword || profile.savedSessionToken;
    if (shouldUpdateSaved) {
      activeProfile = remember
        ? {
            ...profile,
            savePassword: true,
            savedPassword: password,
            savedSshPassword: profile.useSsh ? sshPassword : '',
            savedSessionToken: isS3 ? sessionToken : '',
          }
        : { ...profile, savePassword: false, savedPassword: '', savedSshPassword: '', savedSessionToken: '' };
      const nextProfiles = profiles.map(previous => previous.id === profile.id ? activeProfile : previous);
      commitProfiles(nextProfiles);
    }
    const id = crypto.randomUUID();
    setSessions(previous => [...previous, { id, profile: activeProfile, password, sshPassword, privateKey, sessionToken }]);
    setTabOrder(previous => [...reconcileTabOrder(previous, sessionsRef.current), id]);
    setSelected(id);
    setDialog(null);
  }

  const replaceSession = React.useCallback(next => setSessions(previous => (
    previous.some(session => session.id === next.id && session !== next)
      ? previous.map(session => (session.id === next.id ? next : session))
      : previous
  )), []);

  function closeSession(id) {
    const visualIds = reconcileTabOrder(tabOrder, sessions);
    const remaining = sessions.filter(session => session.id !== id);
    setSessions(remaining);
    setTabOrder(previous => previous.filter(tabId => tabId !== id));
    setStatuses(previous => { const next = { ...previous }; delete next[id]; return next; });
    if (selected === id) {
      const nextSelected = nextSelectedAfterClose(visualIds, id, selected);
      setSelected(nextSelected);
      if (nextSelected === null) setFocusMode(false);
    }
  }

  function handleTabKeyDown(event, index) {
    if (!event.altKey || orderedSessions.length < 2) return;
    if (event.key === 'ArrowLeft' && index > 0) {
      event.preventDefault();
      setTabOrder(previous => reorderTabIds(reconcileTabOrder(previous, sessionsRef.current), index, index - 1));
    } else if (event.key === 'ArrowRight' && index < orderedSessions.length - 1) {
      event.preventDefault();
      setTabOrder(previous => reorderTabIds(reconcileTabOrder(previous, sessionsRef.current), index, index + 1));
    }
  }

  function handleTabPointerDown(event, id, fromIndex) {
    const isTouch = event.pointerType === 'touch';
    if (!isTouch && event.button !== 0) return;
    if (event.target.closest('.tab-close')) return;
    if (orderedSessions.length < 2) return;

    dragSessionRef.current?.cancel();

    const pointerId = event.pointerId;
    const tabEl = event.currentTarget;
    const snapshotIds = orderedIds.slice();
    let startClientX = event.clientX;
    const startClientY = event.clientY;
    let lastClientX = event.clientX;
    let startScrollLeft = 0;
    let rects = null;
    let active = false;
    let done = false;
    let latestTargetIndex = fromIndex;
    let longPressTimer = null;
    let autoScrollRaf = 0;

    const updateDragPosition = (clientX) => {
      if (!active || !rects || done) return;
      lastClientX = clientX;
      const tabsEl = tabsNavRef.current;
      const scrollDelta = tabsEl ? (tabsEl.scrollLeft - startScrollLeft) : 0;
      const rawDx = (clientX - startClientX) + scrollDelta;
      const dx = clampTabDragOffset(rects, fromIndex, rawDx);
      const targetIndex = computeTabDropIndex(rects, fromIndex, dx);
      latestTargetIndex = targetIndex;
      setTabDrag({ id, fromIndex, targetIndex, dx, width: rects[fromIndex].width });
    };

    const tickAutoScroll = () => {
      if (!active || done) return;
      const tabsEl = tabsNavRef.current;
      if (tabsEl && tabsEl.scrollWidth > tabsEl.clientWidth) {
        const containerRect = tabsEl.getBoundingClientRect();
        const edge = 36;
        let delta = 0;
        if (lastClientX < containerRect.left + edge) {
          delta = -Math.ceil(((containerRect.left + edge - lastClientX) / edge) * 10);
        } else if (lastClientX > containerRect.right - edge) {
          delta = Math.ceil(((lastClientX - (containerRect.right - edge)) / edge) * 10);
        }
        if (delta !== 0) {
          const before = tabsEl.scrollLeft;
          tabsEl.scrollLeft += delta;
          if (tabsEl.scrollLeft !== before) {
            updateDragPosition(lastClientX);
          }
        }
      }
      autoScrollRaf = requestAnimationFrame(tickAutoScroll);
    };

    const finish = (commit) => {
      if (done) return;
      done = true;
      if (dragSessionRef.current === controller) {
        dragSessionRef.current = null;
      }
      clearTimeout(longPressTimer);
      cancelAnimationFrame(autoScrollRaf);
      window.removeEventListener('pointermove', onPointerMove);
      window.removeEventListener('pointerup', onPointerUp);
      window.removeEventListener('pointercancel', onPointerCancel);
      window.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('blur', onBlur);
      try {
        if (tabEl.hasPointerCapture?.(pointerId)) {
          tabEl.releasePointerCapture(pointerId);
        }
      } catch {}

      if (active) {
        suppressTabClickRef.current = true;
        clearTimeout(suppressClickTimerRef.current);
        suppressClickTimerRef.current = setTimeout(() => {
          suppressTabClickRef.current = false;
        }, 0);
        setTabDrag(null);
        if (commit && latestTargetIndex !== fromIndex) {
          setTabOrder((previous) => {
            const reconciled = reconcileTabOrder(previous, sessionsRef.current);
            const currentFrom = reconciled.indexOf(id);
            return currentFrom === -1 ? reconciled : reorderTabIds(reconciled, currentFrom, latestTargetIndex);
          });
        }
      }
    };

    const activateDrag = (currentClientX) => {
      if (active || done) return;
      const tabsEl = tabsNavRef.current;
      if (!tabsEl) {
        finish(false);
        return;
      }
      const containerRect = tabsEl.getBoundingClientRect();
      const scrollLeft = tabsEl.scrollLeft;
      const measured = snapshotIds.map((tabId) => {
        const el = tabElsRef.current.get(tabId);
        if (!el) return null;
        const r = el.getBoundingClientRect();
        const left = r.left - containerRect.left + scrollLeft;
        return { id: tabId, left, right: left + r.width, width: r.width, center: left + r.width / 2 };
      });
      if (measured.some(item => !item) || !measured[fromIndex]) {
        finish(false);
        return;
      }

      active = true;
      rects = measured;
      startScrollLeft = scrollLeft;
      if (isTouch) startClientX = currentClientX;
      try {
        tabEl.setPointerCapture?.(pointerId);
      } catch {}
      try {
        window.getSelection?.()?.removeAllRanges?.();
      } catch {}
      updateDragPosition(currentClientX);
      autoScrollRaf = requestAnimationFrame(tickAutoScroll);
    };

    const onPointerMove = (moveEvent) => {
      if (moveEvent.pointerId !== pointerId) return;
      lastClientX = moveEvent.clientX;
      if (!active) {
        const movedX = Math.abs(moveEvent.clientX - startClientX);
        const movedY = Math.abs(moveEvent.clientY - startClientY);
        if (isTouch) {
          if (movedX > 8 || movedY > 8) finish(false);
          return;
        }
        if (movedX >= 6) {
          if (moveEvent.cancelable) moveEvent.preventDefault();
          activateDrag(moveEvent.clientX);
          return;
        }
        return;
      }
      if (moveEvent.cancelable) moveEvent.preventDefault();
      updateDragPosition(moveEvent.clientX);
    };

    const onPointerUp = (upEvent) => {
      if (upEvent.pointerId !== pointerId) return;
      finish(true);
    };

    const onPointerCancel = (cancelEvent) => {
      if (cancelEvent.pointerId !== pointerId) return;
      finish(false);
    };

    const onKeyDown = (keyEvent) => {
      if (keyEvent.key === 'Escape') finish(false);
    };

    const onBlur = () => {
      finish(false);
    };

    const controller = { cancel: () => finish(false) };
    dragSessionRef.current = controller;

    if (isTouch) {
      longPressTimer = setTimeout(() => activateDrag(lastClientX), 220);
    }

    window.addEventListener('pointermove', onPointerMove, { passive: false });
    window.addEventListener('pointerup', onPointerUp);
    window.addEventListener('pointercancel', onPointerCancel);
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('blur', onBlur);
  }

  const effectiveFocus = focusMode && selected !== null;

  return <div className={'layout' + (sidebarHidden || effectiveFocus ? ' sidebar-hidden' : '') + (effectiveFocus ? ' focus-mode' : '')}>
    <header className="header" hidden={effectiveFocus}>
      <div className="header-left">
        <div className="brand"><span className="logo"><ShellCrabLogo size={24}/></span><span>ShellCrab</span></div>
        <div className="mode-switch" role="group" aria-label="Mode koneksi">
          <button
            type="button"
            className={workspaceMode === 'computer' ? 'active' : ''}
            aria-pressed={workspaceMode === 'computer'}
            onClick={() => setWorkspaceMode('computer')}
            title="Remote Desktop, VNC, Browser, SSH, dan File"
          >
            <Monitor size={14} aria-hidden="true"/>
            <span>Connect Computer</span>
          </button>
          <button
            type="button"
            className={workspaceMode === 'database' ? 'active' : ''}
            aria-pressed={workspaceMode === 'database'}
            onClick={() => setWorkspaceMode('database')}
            title="Koneksi Database (MySQL, PostgreSQL & SQLite)"
          >
            <Database size={14} aria-hidden="true"/>
            <span>Connect Database</span>
          </button>
        </div>
      </div>
      <div className="header-actions">
        <WebModeControl/>
        {!window.__RDP_MOBILE__ && <VaultButton onOpen={() => setDialog({ type: 'vault' })}/>}
        {mcpAvailable && <McpButton sessions={sessions} onOpen={() => setDialog({ type: 'mcp' })}/>}
        <UpdateNotice sessionCount={sessions.length}/>
        <button type="button" className="sidebar-toggle" onClick={() => setDialog({ type: 'appearance' })} title={appearance.liteMode ? 'Ubah tema & performa (Mode Ringan aktif)' : 'Ubah tema & performa'}>
          <Palette size={15} aria-hidden="true"/>
          <span>Tema</span>
        </button>
        <button type="button" className={'sidebar-toggle' + (sidebarHidden ? ' active' : '')} aria-expanded={!sidebarHidden} aria-controls="connections-sidebar" aria-label="Panel koneksi" title={sidebarHidden ? 'Tampilkan panel koneksi' : 'Sembunyikan panel koneksi'} onClick={() => setSidebarHidden(hidden => !hidden)}>
          {sidebarHidden ? <PanelLeftOpen size={16} aria-hidden="true"/> : <PanelLeftClose size={16} aria-hidden="true"/>}
          <span>Koneksi</span>
        </button>
        <span className="local" title="Hanya mendengarkan di antarmuka lokal (127.0.0.1)"><i/> {isTauri() ? (window.__RDP_MOBILE__ ? 'Android · Lokal' : 'Lokal') : 'Web · Lokal'}</span>
      </div>
    </header>
    <aside id="connections-sidebar" className="sidebar" hidden={sidebarHidden || effectiveFocus}>
      <div className="side-title">
        <h2>Koneksi</h2>
        <div className="side-actions">
          <button type="button" className="icon-btn" aria-label="Koneksi baru" title="Koneksi baru" onClick={() => setDialog({ type: 'profile' })}><Plus size={19} aria-hidden="true"/></button>
          <button type="button" className="icon-btn" aria-label="Folder baru" title="Folder baru" onClick={() => setDialog({ type: 'folder' })}><FolderPlus size={17} aria-hidden="true"/></button>
          <button type="button" className="icon-btn" aria-label="Sembunyikan panel koneksi" title="Sembunyikan panel koneksi" onClick={() => setSidebarHidden(true)}><ChevronUp size={18} className="hide-icon-narrow" aria-hidden="true"/><PanelLeftClose size={17} className="hide-icon-wide" aria-hidden="true"/></button>
        </div>
      </div>
      <label className="search"><Search size={16}/><input aria-label="Cari koneksi" placeholder="Cari koneksi…" value={query} onChange={event => setQuery(event.target.value)}/></label>
      {storageError && <p role="alert" className="form-error">{storageError}</p>}
      <ConnectionList
        profiles={modeProfiles}
        folders={modeFolders}
        query={query}
        matches={profile => filteredIds.has(profile.id)}
        onMove={(id, folderId) => {
          const next = moveToFolder(profiles, id, folderId);
          if (next !== profiles) commitProfiles(next);
        }}
        onEditFolder={folder => setDialog({ type: 'folder', folder })}
        onDeleteFolder={(folder, children) => (children.length
          ? setDialog({ type: 'folder-not-empty', folder, names: children.map(child => child.name) })
          : commitProfiles(profiles, folders.filter(item => item.id !== folder.id)))}
        renderProfile={profile => {
          const proto = protocolOf(profile);
          const badge = protocolBadge(profile);
          return <>
            <button className="profile-open" onClick={() => (proto === 'chrome' || proto === 'sqlite' || proto === 'app') ? start(profile) : setDialog({ type: 'connect', profile })} title={'Hubungkan ke ' + profile.name}>
              <ProtocolIcon protocol={proto}/><span><strong><span className="profile-name">{profile.name}</span><span className={'proto-badge ' + proto}>{badge}</span></strong><small>{destination(profile)}</small></span>
            </button>
            <button className="icon-btn edit" title="Edit koneksi" aria-label={'Edit ' + profile.name} onClick={() => setDialog({ type: 'profile', profile })}><Pencil size={14}/></button>
          </>;
        }}
      />
      {filtered.length === 0 && !modeFolders.some(folder => !query.trim() || folder.name.toLowerCase().includes(query.trim().toLowerCase())) && <p className="side-empty">{modeProfiles.length ? 'Koneksi tidak ditemukan.' : (workspaceMode === 'database' ? 'Belum ada koneksi database.' : 'Belum ada koneksi tersimpan.')}</p>}
      <div className="side-foot"><Cable size={15}/> {workspaceMode === 'database' ? 'MySQL · PostgreSQL · SQLite' : 'RDP · VNC · Browser · App · SSH · File'}</div>
    </aside>
    <main className="workspace">
      <nav
        ref={tabsNavRef}
        className={'tabs' + (tabDrag ? ' dragging-tabs' : '')}
        aria-label="Sesi remote"
        hidden={effectiveFocus}
        onClickCapture={(event) => {
          if (suppressTabClickRef.current) {
            suppressTabClickRef.current = false;
            event.preventDefault();
            event.stopPropagation();
          }
        }}
      >
        <button type="button" className={selected === null ? 'active' : ''} onClick={() => { setSelected(null); setFocusMode(false); }}><Laptop size={16}/> Workspace</button>
        {orderedSessions.map(({ id, profile }, index) => {
          const isDragging = tabDrag?.id === id;
          const translateX = computeTabTranslateX(index, tabDrag);
          const tabStyle = translateX !== 0 ? { transform: `translate3d(${translateX}px, 0, 0)` } : undefined;
          const canReorder = orderedSessions.length > 1;
          return <div
            className={'tab' + (selected === id ? ' active' : '') + (canReorder ? ' reorderable' : '') + (isDragging ? ' dragging' : '')}
            key={id}
            ref={(el) => {
              if (el) tabElsRef.current.set(id, el);
              else tabElsRef.current.delete(id);
            }}
            style={tabStyle}
            draggable={false}
            onDragStart={(event) => event.preventDefault()}
            onPointerDown={(event) => handleTabPointerDown(event, id, index)}
          >
            <button
              type="button"
              draggable={false}
              title={canReorder ? `${profile.name} — geser untuk mengatur urutan tab` : profile.name}
              onClick={() => setSelected(id)}
              onKeyDown={(event) => handleTabKeyDown(event, index)}
            >
              <i className={statuses[id] === 'Terhubung' ? 'online' : ''}/>{profile.name}
            </button>
            <button
              type="button"
              draggable={false}
              className="tab-close"
              aria-label={'Tutup sesi ' + profile.name}
              onClick={() => closeSession(id)}
            >
              <X size={15}/>
            </button>
          </div>;
        })}
      </nav>
      {selected === null && workspaceMode === 'database' && (
        <div className="wb-home">
          <div className="wb-home-head">
            <div>
              <h2>Database Connections</h2>
              <p>Pilih koneksi di bawah untuk membuka Workbench SQL &amp; Schema Navigator.</p>
            </div>
            <button type="button" className="primary" onClick={() => setDialog({ type: 'profile' })}><Plus size={16}/> Database baru</button>
          </div>
          {filtered.length === 0 ? (
            <div className="wb-home-empty">
              <Database size={36}/>
              <p>{modeProfiles.length ? 'Koneksi database tidak ditemukan.' : 'Belum ada koneksi database. Tambahkan MySQL, PostgreSQL, atau SQLite.'}</p>
            </div>
          ) : (
            <div className="wb-card-grid">
              {filtered.map(profile => {
                const proto = protocolOf(profile);
                const badge = protocolBadge(profile);
                return (
                  <div className="wb-conn-card" key={profile.id}>
                    <button
                      type="button"
                      className="wb-conn-main"
                      onClick={() => proto === 'sqlite' ? start(profile) : setDialog({ type: 'connect', profile })}
                    >
                      <div className="wb-conn-title">
                        <strong>{profile.name}</strong>
                        <span className={'proto-badge ' + proto}>{badge}</span>
                      </div>
                      <small>{profile.username || (proto === 'sqlite' ? 'local' : 'user')}</small>
                      <small>{destination(profile)}</small>
                    </button>
                    <button
                      type="button"
                      className="icon-btn wb-conn-edit"
                      title="Edit koneksi"
                      onClick={() => setDialog({ type: 'profile', profile })}
                    >
                      <Pencil size={14}/>
                    </button>
                  </div>
                );
              })}
            </div>
          )}
        </div>
      )}
      {selected === null && workspaceMode !== 'database' && <div className="welcome">
        <div className="welcome-icon"><ShellCrabLogo size={54}/><span/></div>
        <h1>ShellCrab</h1>
        <p>{modeProfiles.length ? 'Pilih koneksi di sidebar untuk membuka desktop, terminal SSH, atau file manager.' : 'Tambahkan koneksi RDP, VNC, SSH Terminal, SFTP, FTP, WebDAV, atau Amazon S3.'}</p>
        <div className="welcome-actions">
          <button className="primary" onClick={() => setDialog({ type: 'profile' })}><Plus size={16}/> Koneksi baru</button>
          <button type="button" onClick={() => setDialog({ type: 'appearance' })}><Palette size={15}/> Tema</button>
        </div>
        <p className="welcome-hint">{['RDP', 'VNC', 'SSH', 'SFTP', 'FTP', 'WebDAV', 'S3', 'Browser'].map(label => <span key={label} className={'proto-badge ' + (label === 'Browser' ? 'chrome' : label.toLowerCase())}>{label}</span>)}</p>
      </div>}
      {sessions.map(session => <RemoteSession key={session.id} session={session} visible={selected === session.id} update={update} onZoomChange={saveProfileZoom} onRdpResolutionChange={saveProfileRdpResolution} onVncResolutionChange={saveProfileVncResolution} focusMode={effectiveFocus} onToggleFocus={toggleFocus} liteMode={Boolean(appearance.liteMode)} onSessionChange={replaceSession} saved={isDatabaseProtocol(protocolOf(session.profile)) ? profiles.find(profile => profile.id === session.profile.id) : undefined}/>)}
    </main>
    {dialog?.type === 'profile' && <ProfileForm profile={dialog.profile} mode={workspaceMode} folders={modeFolders} close={() => setDialog(null)} remove={() => persist(profiles.filter(profile => profile.id !== dialog.profile.id))} save={profile => persist(dialog.profile ? profiles.map(previous => previous.id === profile.id ? profile : previous) : [...profiles, profile])}/>}
    {dialog?.type === 'folder' && <FolderForm Dialog={Dialog} folder={dialog.folder} folders={modeFolders} close={() => setDialog(null)} save={name => persist(profiles, dialog.folder
      ? folders.map(folder => (folder.id === dialog.folder.id ? { ...folder, name } : folder))
      : [...folders, { id: crypto.randomUUID(), type: 'folder', mode: workspaceMode, name }])}/>}
    {dialog?.type === 'folder-not-empty' && <FolderNotEmpty Dialog={Dialog} folder={dialog.folder} names={dialog.names} close={() => setDialog(null)}/>}
    {dialog?.type === 'connect' && <ConnectForm profile={dialog.profile} start={start} close={() => setDialog(null)}/>}
    {dialog?.type === 'mcp' && <McpDialog Dialog={Dialog} endpoint={mcpEndpoint} close={() => setDialog(null)}/>}
    {dialog?.type === 'vault' && <VaultDialog endpoint={vaultEndpoint} close={() => setDialog(null)}/>}
    {dialog?.type === 'appearance' && <AppearanceDialog appearance={appearance} setAppearance={updateAppearance} close={() => setDialog(null)}/>}
  </div>;
}

applyAppearance(loadAppearance());
createRoot(document.getElementById('root')).render(<App/>);
