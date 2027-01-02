import React, { useCallback, useEffect, useRef, useState } from 'react';
import {
  ArrowLeft,
  ArrowRight,
  ClipboardPaste,
  Expand,
  Globe,
  Maximize2,
  Minimize2,
  Play,
  Plus,
  RefreshCw,
  RotateCw,
  Search,
  X,
} from 'lucide-react';
import { ZoomControl } from './ZoomControl';
import { AFTER_INPUT_DELAYS_MS, IDLE_AFTER_INPUT_MS, fitWithin, needsSnapshot, reconnectDelayMs } from './cdpFrames';
import { browserKindOf } from './protocols';
import { offerRemote } from './mcpBridge';
import { FOCUSED_FIELD, isHostOf } from './mcpInput';
import { DEFAULT_ZOOM, normalizeZoom } from './zoom';

function gatewayUrl(path) {
  return new URL(path, window.__RDP_GATEWAY__ || location.href);
}

function isLocalHost(host) {
  const h = String(host || '').trim().toLowerCase();
  return !h || h === '127.0.0.1' || h === 'localhost' || h === '::1' || h === '[::1]';
}

function cdpModifiers(event) {
  let mask = 0;
  if (event.altKey) mask |= 1;
  if (event.ctrlKey) mask |= 2;
  if (event.metaKey) mask |= 4;
  if (event.shiftKey) mask |= 8;
  return mask;
}

function cdpMouseButton(button) {
  if (button === 1) return 'middle';
  if (button === 2) return 'right';
  if (button === 3) return 'back';
  if (button === 4) return 'forward';
  return 'left';
}

function cdpButtonsMask(buttons) {
  return Number(buttons) || 0;
}

const SPECIAL_KEY_CODES = {
  Backspace: 8,
  Tab: 9,
  Enter: 13,
  Shift: 16,
  Control: 17,
  Alt: 18,
  Pause: 19,
  CapsLock: 20,
  Escape: 27,
  ' ': 32,
  PageUp: 33,
  PageDown: 34,
  End: 35,
  Home: 36,
  ArrowLeft: 37,
  ArrowUp: 38,
  ArrowRight: 39,
  ArrowDown: 40,
  Insert: 45,
  Delete: 46,
  Meta: 91,
  ContextMenu: 93,
  F1: 112,
  F2: 113,
  F3: 114,
  F4: 115,
  F5: 116,
  F6: 117,
  F7: 118,
  F8: 119,
  F9: 120,
  F10: 121,
  F11: 122,
  F12: 123,
};

function resolveVirtualKeyCode(event) {
  if (typeof event.keyCode === 'number' && event.keyCode > 0) return event.keyCode;
  if (SPECIAL_KEY_CODES[event.key]) return SPECIAL_KEY_CODES[event.key];
  if (event.key && event.key.length === 1) return event.key.toUpperCase().charCodeAt(0);
  return 0;
}

function normalizeAddressInput(raw) {
  const trimmed = String(raw || '').trim();
  if (!trimmed) return '';
  if (
    trimmed.includes('://')
    || trimmed.startsWith('about:')
    || trimmed.startsWith('chrome:')
    || trimmed.startsWith('edge:')
    || trimmed.startsWith('brave:')
  ) {
    return trimmed;
  }
  if (!trimmed.includes('.') && !trimmed.startsWith('localhost')) {
    return `https://www.google.com/search?q=${encodeURIComponent(trimmed)}`;
  }
  return `https://${trimmed}`;
}

export function ChromeCdpSession({
  session,
  visible,
  update,
  onZoomChange,
  focusMode,
  onToggleFocus,
  liteMode = false,
  electronMode = false,
  electronAppName = '',
  onRestartCdp = null,
  restartBusy = false,
  reconnectKey = 0,
}) {
  const host = String(session.profile.host || '127.0.0.1').trim() || '127.0.0.1';
  const port = Number(session.profile.port || 9222) || 9222;
  const localTarget = isLocalHost(host);

  const surfaceWrapRef = useRef(null);
  const canvasRef = useRef(null);
  // Hidden textarea that owns keyboard focus for the remote page. Unlike the canvas it also
  // receives text that arrives without keydown events (automation tools such as Claude Code,
  // IME composition, context-menu paste), which we forward with Input.insertText.
  const keyboardSinkRef = useRef(null);
  const focusRemoteInput = useCallback(() => {
    keyboardSinkRef.current?.focus({ preventScroll: true });
  }, []);
  const wsRef = useRef(null);
  const nextCmdIdRef = useRef(1);
  const pendingCmdsRef = useRef(new Map());
  const frameMetaRef = useRef({ deviceWidth: 1280, deviceHeight: 720, pageScaleFactor: 1, offsetTop: 0 });
  const moveRafRef = useRef(0);
  const pendingMoveRef = useRef(null);
  const moveInFlightRef = useRef(false);
  const bannerTimerRef = useRef(null);
  const decodingFrameRef = useRef(false);
  const latestFrameDataRef = useRef(null);
  const lastScreencastAtRef = useRef(0);
  const captureInFlightRef = useRef(null);
  const snapshotTimersRef = useRef([]);
  const trailingSnapshotRef = useRef(null);
  const lastInputAtRef = useRef(0);
  const captureSnapshotRef = useRef(null);
  const liteModeRef = useRef(liteMode);
  liteModeRef.current = liteMode;
  // Frames are only worth decoding while someone can see them. When the session tab is not
  // selected or the app window is hidden/minimized we stop the screencast instead of decoding
  // every JPEG in the background, which used to cost a full CPU core and hundreds of MB.
  const [pageVisible, setPageVisible] = useState(() => typeof document === 'undefined' || document.visibilityState !== 'hidden');
  const streamWanted = visible && pageVisible;
  const streamWantedRef = useRef(streamWanted);
  streamWantedRef.current = streamWanted;
  const streamingRef = useRef(false);
  const startStreamRef = useRef(null);

  const [status, setStatus] = useState('Menghubungkan');
  const [detail, setDetail] = useState('');
  const [selectedBrowser, setSelectedBrowser] = useState(() => (electronMode ? 'electron' : browserKindOf(session.profile)));
  const [browserName, setBrowserName] = useState('');

  const browserLabel = electronMode
    ? (electronAppName || 'Electron App')
    : selectedBrowser === 'brave' ? 'Brave' : selectedBrowser === 'chrome' ? 'Chrome' : 'Browser';
  const browserBadge = electronMode
    ? 'ELECTRON'
    : selectedBrowser === 'brave' ? 'BRAVE' : selectedBrowser === 'chrome' ? 'CHROME' : 'BROWSER';
  const inspectUrl = selectedBrowser === 'brave' ? 'brave://inspect/#remote-debugging' : 'chrome://inspect/#remote-debugging';
  const [connectionMode, setConnectionMode] = useState('');
  const [windows, setWindows] = useState([]);
  const [selectedWindowId, setSelectedWindowId] = useState('');
  const selectedWindowIdRef = useRef('');
  selectedWindowIdRef.current = selectedWindowId;
  const [targets, setTargets] = useState([]);
  const [activeTargetId, setActiveTargetId] = useState('');
  const [tabQuery, setTabQuery] = useState('');
  const tabstripRef = useRef(null);
  const [addressInput, setAddressInput] = useState('');
  const [addressFocused, setAddressFocused] = useState(false);
  const addressFocusedRef = useRef(false);
  addressFocusedRef.current = addressFocused;
  const [scaleMode, setScaleMode] = useState('fit');
  const [zoom, setZoom] = useState(() => normalizeZoom(session.profile.zoom));
  const [frameSize, setFrameSize] = useState(null);
  // Guidance that outlives the individual failed attempts, e.g. "tick this box in Chrome".
  const [launchHint, setLaunchHint] = useState('');
  // Chrome declined the connection: retrying by itself would keep showing its permission prompt.
  const [retryPaused, setRetryPaused] = useState(false);
  const [wsEpoch, setWsEpoch] = useState(0);
  const [retryNonce, setRetryNonce] = useState(0);
  const connectingRef = useRef(false);
  const attemptRef = useRef(0);
  // Chrome is opened at most once, and never again after the user closed it themselves.
  const mayLaunchRef = useRef(true);
  // Which tab to come back to: a failed attempt clears the active one.
  const lastTargetIdRef = useRef('');
  if (activeTargetId) lastTargetIdRef.current = activeTargetId;
  const targetsRef = useRef(targets);
  targetsRef.current = targets;
  const activeTargetIdRef = useRef(activeTargetId);
  activeTargetIdRef.current = activeTargetId;
  const [refreshingTabs, setRefreshingTabs] = useState(false);
  const [banner, setBanner] = useState(null);

  // Whether the canvas shows the selected tab. Until it does, input would land on a page the
  // user cannot see, so it is held back.
  const [painted, setPainted] = useState(false);
  const paintedTargetRef = useRef('');
  const socketTargetRef = useRef('');

  const live = status === 'Terhubung';
  const interactive = live && painted;
  const activeTarget = targets.find(item => item.id === activeTargetId) || null;

  const showBanner = useCallback((next, autoHideMs = 0) => {
    clearTimeout(bannerTimerRef.current);
    setBanner(next);
    if (autoHideMs > 0) {
      bannerTimerRef.current = setTimeout(() => setBanner(null), autoHideMs);
    }
  }, []);

  const handleZoomChange = useCallback((nextZoom) => {
    const normalized = normalizeZoom(nextZoom);
    setZoom(normalized);
    onZoomChange?.(session.profile.id, normalized);
  }, [onZoomChange, session.profile.id]);

  const sendCdp = useCallback((method, params = {}) => {
    const ws = wsRef.current;
    if (!ws || ws.readyState !== WebSocket.OPEN) {
      return Promise.reject(new Error('Koneksi Chrome CDP belum aktif.'));
    }
    const id = nextCmdIdRef.current++;
    return new Promise((resolve, reject) => {
      pendingCmdsRef.current.set(id, { resolve, reject });
      try {
        ws.send(JSON.stringify({ id, method, params }));
      } catch (err) {
        pendingCmdsRef.current.delete(id);
        reject(err);
      }
    });
  }, []);

  const sendCdpFireAndForget = useCallback((method, params = {}) => {
    const ws = wsRef.current;
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
    const id = nextCmdIdRef.current++;
    try {
      ws.send(JSON.stringify({ id, method, params }));
    } catch {}
  }, []);

  const loadTargets = useCallback(async ({ silent = false, preferredTargetId = '', reconnect = false } = {}) => {
    if (!silent) setRefreshingTabs(true);
    try {
      const resp = await fetch(gatewayUrl('/api/chrome/targets'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ host, port, browser: selectedBrowser }),
      });
      if (!resp.ok) {
        const msg = (await resp.text()).trim() || `Chrome CDP tidak terjangkau di ${host}:${port}.`;
        if (!silent) {
          setTargets([]);
          setActiveTargetId('');
          setStatus('Belum terhubung');
          setDetail(msg);
          if (resp.status === 403) {
            mayLaunchRef.current = false;
            setRetryPaused(true);
          }
          update(session.id, 'Gagal terhubung');
        }
        return null;
      }
      const data = await resp.json();
      const list = Array.isArray(data.targets) ? data.targets : [];
      const winList = Array.isArray(data.windows) ? data.windows : [];
      setBrowserName(data.browser || browserLabel);
      setConnectionMode(data.mode || '');
      if (electronMode && electronAppName && data.userAgent) {
        const expectedSlug = electronAppName
          .replace(/\.exe$/i, '')
          .toLowerCase()
          .replace(/[^a-z0-9]/g, '');
        const uaSlug = String(data.userAgent).toLowerCase().replace(/[^a-z0-9]/g, '');
        const targetBlob = list.map(t => `${t.title || ''} ${t.url || ''}`).join(' ').toLowerCase().replace(/[^a-z0-9]/g, '');
        const knownMismatchApps = ['githubdesktop', 'vscode', 'discord', 'slack', 'spotify', 'obsidian', 'bruno', 'postman', 'cursor', 'antigravity'];
        const detectedOther = knownMismatchApps.find(
          slug => slug !== expectedSlug && !expectedSlug.includes(slug) && uaSlug.includes(slug)
        );
        if (expectedSlug && detectedOther && !uaSlug.includes(expectedSlug) && !targetBlob.includes(expectedSlug)) {
          setTargets([]);
          setActiveTargetId('');
          setRetryPaused(true);
          setStatus('Port CDP dipakai aplikasi lain');
          setDetail(`Port ${host}:${port} saat ini terhubung ke aplikasi lain, bukan ${electronAppName}. Klik "Restart dengan CDP" untuk mengaktifkan CDP khusus ${electronAppName}.`);
          update(session.id, 'Gagal terhubung');
          return null;
        }
      }

      setTargets(list);
      setWindows(winList);

      let nextWinId = selectedWindowIdRef.current;
      if (winList.length === 0) {
        nextWinId = 'all';
      } else {
        const preferredTarget = preferredTargetId ? list.find(item => item.id === preferredTargetId) : null;
        if (preferredTarget?.windowId !== undefined && preferredTarget?.windowId !== null && nextWinId !== 'all') {
          nextWinId = String(preferredTarget.windowId);
        } else if (!nextWinId || (nextWinId !== 'all' && !winList.some(w => String(w.windowId) === nextWinId))) {
          nextWinId = String(winList[0].windowId);
        }
      }
      setSelectedWindowId(nextWinId);

      const scopedList = nextWinId && nextWinId !== 'all' && winList.length > 0
        ? list.filter(item => String(item.windowId) === nextWinId)
        : list;
      const effectiveList = scopedList.length > 0 ? scopedList : list;

      setActiveTargetId((current) => {
        if (preferredTargetId && effectiveList.some(item => item.id === preferredTargetId)) {
          return preferredTargetId;
        }
        if (current && effectiveList.some(item => item.id === current)) {
          return current;
        }
        return effectiveList[0]?.id || '';
      });
      // Same tab as before the drop: its id does not change, so ask for a new socket explicitly.
      if (reconnect && list.length > 0) setWsEpoch(epoch => epoch + 1);
      if (list.length === 0) {
        setStatus('Tidak ada tab');
        setDetail('Chrome terhubung tetapi belum ada tab halaman terbuka. Klik "+" untuk membuka tab baru.');
        update(session.id, 'Terhubung');
      }
      return list;
    } catch (error) {
      if (!silent) {
        setStatus('Belum terhubung');
        setDetail(error?.message || `Gagal menghubungi Chrome CDP di ${host}:${port}.`);
        update(session.id, 'Gagal terhubung');
      }
      return null;
    } finally {
      if (!silent) setRefreshingTabs(false);
    }
  }, [browserLabel, electronAppName, electronMode, host, port, selectedBrowser, session.id, update]);

  const launchBrowser = useCallback(async () => {
    try {
      const resp = await fetch(gatewayUrl('/api/chrome/launch'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ port, browser: selectedBrowser }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal membuka browser.');
      const result = await resp.json();
      if (result.launched) mayLaunchRef.current = false;
      setLaunchHint(result.message || '');
    } catch (error) {
      mayLaunchRef.current = false;
      setLaunchHint(error?.message || 'Gagal membuka browser.');
    }
  }, [port, selectedBrowser]);

  const connect = useCallback(async () => {
    if (connectingRef.current) return;
    connectingRef.current = true;
    attemptRef.current += 1;
    // Chrome holds the connection open while its permission prompt waits for an answer.
    let prompted = false;
    const promptTimer = electronMode ? 0 : setTimeout(() => {
      prompted = true;
      setLaunchHint('Jika Chrome menampilkan permintaan izin debugging, klik "Allow".');
    }, 2500);
    try {
      const list = await loadTargets({ reconnect: true, preferredTargetId: lastTargetIdRef.current });
      if (prompted) setLaunchHint('');
      if (!list && localTarget && !electronMode && mayLaunchRef.current) await launchBrowser();
    } finally {
      clearTimeout(promptTimer);
      connectingRef.current = false;
      setRetryNonce(nonce => nonce + 1);
    }
  }, [electronMode, launchBrowser, loadTargets, localTarget]);

  const connectNow = useCallback(() => {
    attemptRef.current = 0;
    mayLaunchRef.current = true;
    setRetryPaused(false);
    setLaunchHint('');
    connect();
  }, [connect]);

  useEffect(() => {
    connectNow();
  }, [connectNow, reconnectKey]);

  // Reconnect by itself until the tab is live again.
  useEffect(() => {
    if (!visible || live || retryPaused) return undefined;
    if (status === 'Menghubungkan' && activeTargetId) return undefined;
    const timer = setTimeout(connect, reconnectDelayMs(attemptRef.current));
    return () => clearTimeout(timer);
  }, [activeTargetId, connect, live, retryNonce, retryPaused, status, visible]);

  useEffect(() => {
    if (!live || !visible || !activeTargetId) return undefined;
    // Wait for each answer: a busy Chrome would otherwise collect more and more requests.
    let timer = 0;
    let stopped = false;
    const poll = () => {
      timer = setTimeout(async () => {
        await loadTargets({ silent: true });
        if (!stopped) poll();
      }, 5000);
    };
    poll();
    return () => { stopped = true; clearTimeout(timer); };
  }, [live, visible, activeTargetId, loadTargets]);

  useEffect(() => {
    if (!addressFocused && activeTarget?.url) {
      setAddressInput(activeTarget.url);
    }
  }, [activeTarget?.url, addressFocused]);

  const drawLatestFrame = useCallback(() => {
    if (decodingFrameRef.current) return;
    const base64Data = latestFrameDataRef.current;
    if (!base64Data) return;
    latestFrameDataRef.current = null;
    decodingFrameRef.current = true;
    const socket = wsRef.current;

    const finish = () => {
      decodingFrameRef.current = false;
      if (latestFrameDataRef.current) drawLatestFrame();
    };
    // Decode through a Blob + ImageBitmap instead of a data: URL <img>. Data URLs end up in the
    // renderer's image cache and each decoded frame lingers until GC; an ImageBitmap is released
    // immediately with close().
    let bytes;
    try {
      const binary = atob(base64Data);
      bytes = new Uint8Array(binary.length);
      for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
    } catch {
      finish();
      return;
    }
    createImageBitmap(new Blob([bytes], { type: 'image/jpeg' })).then((bitmap) => {
      const canvas = canvasRef.current;
      // Skip a picture of the previous tab that finished decoding after the switch.
      if (canvas && wsRef.current === socket) {
        const lite = liteModeRef.current;
        const size = fitWithin(bitmap.width, bitmap.height, lite ? 1024 : 1600, lite ? 768 : 1080);
        if (canvas.width !== size.width || canvas.height !== size.height) {
          canvas.width = size.width;
          canvas.height = size.height;
          setFrameSize(size);
        }
        const ctx = canvas.getContext('2d');
        if (ctx) ctx.drawImage(bitmap, 0, 0, size.width, size.height);
        paintedTargetRef.current = socketTargetRef.current;
        setPainted(true);
      }
      bitmap.close();
      finish();
    }, finish);
  }, []);

  const captureSnapshot = useCallback(async () => {
    const socket = wsRef.current;
    if (!streamWantedRef.current || socket?.readyState !== WebSocket.OPEN) return;
    // Held per socket, so a screenshot stuck on the previous tab does not block this one.
    if (captureInFlightRef.current === socket) return;
    captureInFlightRef.current = socket;
    const startedAt = Date.now();
    // Only one screenshot may wait in Chrome: on a hidden page it takes seconds, and queued
    // ones delay the user's clicks. The long limit only covers a reply that never comes.
    const withTimeout = promise => Promise.race([
      promise,
      new Promise((_, reject) => setTimeout(() => reject(new Error('timeout')), 30000)),
    ]);
    try {
      // Without screencast frames there is no size metadata, and clicks would be mapped wrong.
      if (startedAt - lastScreencastAtRef.current > 1000) {
        const size = await withTimeout(sendCdp('Runtime.evaluate', {
          expression: '[innerWidth, innerHeight]',
          returnByValue: true,
        }));
        const [width, height] = size?.result?.value || [];
        if (width && height) {
          frameMetaRef.current = { ...frameMetaRef.current, deviceWidth: width, deviceHeight: height };
        }
      }
      const res = await withTimeout(sendCdp('Page.captureScreenshot', {
        format: 'jpeg',
        quality: liteMode ? 55 : 70,
        fromSurface: true,
        captureBeyondViewport: false,
      }));
      // A screencast frame that arrived meanwhile is newer than this screenshot.
      if (res?.data && wsRef.current === socket && streamWantedRef.current && needsSnapshot(lastScreencastAtRef.current, startedAt)) {
        latestFrameDataRef.current = res.data;
        drawLatestFrame();
      }
    } catch {} finally {
      if (captureInFlightRef.current === socket) captureInFlightRef.current = null;
      // Input sent while this one was running is not in it, so take one more.
      if (lastInputAtRef.current > startedAt && needsSnapshot(lastScreencastAtRef.current, lastInputAtRef.current)) {
        setTimeout(() => captureSnapshotRef.current?.(), 100);
      }
    }
  }, [drawLatestFrame, liteMode, sendCdp]);

  captureSnapshotRef.current = captureSnapshot;

  const clearSnapshotTimers = useCallback(() => {
    snapshotTimersRef.current.forEach(clearTimeout);
    snapshotTimersRef.current = [];
    clearTimeout(trailingSnapshotRef.current);
  }, []);

  // Call after sending input. Early screenshots are not rescheduled by further input, so fast
  // typing or scrolling still updates; only the last one waits for the input to settle.
  const requestSnapshot = useCallback(() => {
    if (!streamWantedRef.current) return;
    lastInputAtRef.current = Date.now();
    const later = ms => setTimeout(() => {
      if (needsSnapshot(lastScreencastAtRef.current, lastInputAtRef.current)) captureSnapshot();
    }, ms);
    const early = AFTER_INPUT_DELAYS_MS.slice(0, -1);
    if (snapshotTimersRef.current.length === 0) {
      snapshotTimersRef.current = early.map(later);
      snapshotTimersRef.current.push(setTimeout(() => { snapshotTimersRef.current = []; }, early.at(-1) + 1));
    }
    clearTimeout(trailingSnapshotRef.current);
    trailingSnapshotRef.current = later(AFTER_INPUT_DELAYS_MS.at(-1));
  }, [captureSnapshot]);

  // Changes the user did not cause (new chat messages, timers) in a tab Chrome is not painting.
  useEffect(() => {
    if (!live || !streamWanted) return undefined;
    const every = electronMode ? 700 : 1500;
    const timer = setInterval(() => {
      if (Date.now() - lastInputAtRef.current < IDLE_AFTER_INPUT_MS) return;
      if (Date.now() - lastScreencastAtRef.current > every) captureSnapshot();
    }, every);
    return () => clearInterval(timer);
  }, [electronMode, live, streamWanted, captureSnapshot]);

  useEffect(() => {
    if (!activeTargetId) return undefined;

    let cancelled = false;
    setStatus('Menghubungkan');
    setDetail('');
    update(session.id, 'Menghubungkan');

    const wsUrl = gatewayUrl('/api/chrome/ws');
    wsUrl.protocol = wsUrl.protocol === 'https:' ? 'wss:' : 'ws:';
    wsUrl.searchParams.set('host', host);
    wsUrl.searchParams.set('port', String(port));
    wsUrl.searchParams.set('targetId', activeTargetId);
    wsUrl.searchParams.set('browser', selectedBrowser);

    // A new tab starts without frames or size metadata of its own.
    lastScreencastAtRef.current = 0;
    moveInFlightRef.current = false;
    socketTargetRef.current = activeTargetId;
    if (paintedTargetRef.current !== activeTargetId) {
      paintedTargetRef.current = '';
      setPainted(false);
      const canvas = canvasRef.current;
      canvas?.getContext('2d')?.clearRect(0, 0, canvas.width, canvas.height);
    }
    const ws = new WebSocket(wsUrl.href);
    wsRef.current = ws;

    const startStream = () => {
      streamingRef.current = true;
      // Chrome treats a covered or background tab as hidden and stops its animations, so popups
      // that fade out never go away and swallow every later click. While it is watched here, let
      // the page behave as the one in front.
      if (!electronMode) sendCdpFireAndForget('Emulation.setFocusEmulationEnabled', { enabled: true });
      const quality = liteMode ? 48 : 78;
      const maxWidth = liteMode ? 1024 : 1600;
      const maxHeight = liteMode ? 768 : 1080;
      sendCdpFireAndForget('Page.startScreencast', {
        format: 'jpeg',
        quality,
        maxWidth,
        maxHeight,
        everyNthFrame: 1,
      });
    };

    // The gateway accepts the socket before it reaches the tab, so an open socket alone does not
    // mean connected. A hidden tab can be slow to answer, hence the time limit.
    let marked = false;
    let liveTimer = 0;
    const markLive = () => {
      if (cancelled || marked) return;
      marked = true;
      clearTimeout(liveTimer);
      setStatus('Terhubung');
      setDetail('');
      setLaunchHint('');
      update(session.id, 'Terhubung');
    };

    ws.onopen = () => {
      if (cancelled) return;
      liveTimer = setTimeout(markLive, 2500);
      sendCdpFireAndForget('Page.enable');
      if (streamWantedRef.current) startStream();
    };
    startStreamRef.current = startStream;

    ws.onmessage = (event) => {
      if (cancelled || typeof event.data !== 'string') return;
      attemptRef.current = 0;
      mayLaunchRef.current = false;
      markLive();
      let msg;
      try {
        msg = JSON.parse(event.data);
      } catch {
        return;
      }

      if (msg.id && pendingCmdsRef.current.has(msg.id)) {
        const waiter = pendingCmdsRef.current.get(msg.id);
        pendingCmdsRef.current.delete(msg.id);
        if (msg.error) {
          waiter.reject(new Error(msg.error.message || 'Perintah CDP gagal.'));
        } else {
          waiter.resolve(msg.result);
        }
        return;
      }

      if (msg.method === 'Page.screencastFrame' && msg.params) {
        const { data, metadata, sessionId } = msg.params;
        lastScreencastAtRef.current = Date.now();
        if (typeof sessionId === 'number') {
          sendCdpFireAndForget('Page.screencastFrameAck', { sessionId });
        }
        if (metadata) {
          frameMetaRef.current = {
            deviceWidth: Number(metadata.deviceWidth) || frameMetaRef.current.deviceWidth || 1280,
            deviceHeight: Number(metadata.deviceHeight) || frameMetaRef.current.deviceHeight || 720,
            pageScaleFactor: Number(metadata.pageScaleFactor) || 1,
            offsetTop: Number(metadata.offsetTop) || 0,
          };
        }
        if (data && streamWantedRef.current) {
          latestFrameDataRef.current = data;
          drawLatestFrame();
        }
      } else if (msg.method === 'Page.screencastVisibilityChanged') {
        // A frame counts as recent for a second; forget it so the next screenshot re-checks size.
        lastScreencastAtRef.current = 0;
      } else if (msg.method === 'Page.frameNavigated' && msg.params?.frame && !msg.params.frame.parentId) {
        const nextUrl = msg.params.frame.url;
        if (nextUrl) {
          setTargets(prev => prev.map(item => (item.id === activeTargetId ? { ...item, url: nextUrl } : item)));
          if (!addressFocusedRef.current) setAddressInput(nextUrl);
        }
      }
    };

    ws.onerror = () => {
      if (cancelled) return;
      setDetail('Koneksi WebSocket Chrome CDP mengalami gangguan.');
    };

    ws.onclose = (event) => {
      clearTimeout(liveTimer);
      if (cancelled) return;
      marked = true;
      streamingRef.current = false;
      for (const waiter of pendingCmdsRef.current.values()) {
        waiter.reject(new Error('Koneksi Chrome CDP terputus.'));
      }
      pendingCmdsRef.current.clear();
      wsRef.current = null;
      setStatus('Terputus');
      setDetail(event.reason || 'Koneksi ke tab berakhir.');
      update(session.id, 'Terputus');
    };

    return () => {
      cancelled = true;
      clearTimeout(liveTimer);
      streamingRef.current = false;
      startStreamRef.current = null;
      cancelAnimationFrame(moveRafRef.current);
      latestFrameDataRef.current = null;
      try {
        if (ws.readyState === WebSocket.OPEN) {
          ws.send(JSON.stringify({ id: nextCmdIdRef.current++, method: 'Page.stopScreencast', params: {} }));
        }
        ws.close();
      } catch {}
      wsRef.current = null;
      for (const waiter of pendingCmdsRef.current.values()) {
        waiter.reject(new Error('Sesi ditutup.'));
      }
      pendingCmdsRef.current.clear();
    };
  }, [activeTargetId, wsEpoch, host, port, liteMode, session.id, update, drawLatestFrame, sendCdpFireAndForget]);

  useEffect(() => {
    const onVisibility = () => setPageVisible(document.visibilityState !== 'hidden');
    document.addEventListener('visibilitychange', onVisibility);
    return () => document.removeEventListener('visibilitychange', onVisibility);
  }, []);

  // Pause/resume the screencast without dropping the CDP connection.
  useEffect(() => {
    const ws = wsRef.current;
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
    if (streamWanted && !streamingRef.current) {
      startStreamRef.current?.();
    } else if (!streamWanted && streamingRef.current) {
      streamingRef.current = false;
      latestFrameDataRef.current = null;
      sendCdpFireAndForget('Page.stopScreencast');
      if (!electronMode) sendCdpFireAndForget('Emulation.setFocusEmulationEnabled', { enabled: false });
    }
  }, [electronMode, streamWanted, status, sendCdpFireAndForget]);

  useEffect(() => () => {
    clearTimeout(bannerTimerRef.current);
    clearSnapshotTimers();
    cancelAnimationFrame(moveRafRef.current);
  }, []);

  // No picture yet: Chrome never displayed this tab. Have it displayed for a moment, longer the
  // second time, then start over on a fresh connection.
  const glimpsesRef = useRef({ targetId: '', count: 0 });
  useEffect(() => {
    if (!live || !streamWanted || painted || electronMode || !activeTargetId) return undefined;
    if (glimpsesRef.current.targetId !== activeTargetId) glimpsesRef.current = { targetId: activeTargetId, count: 0 };
    const { count } = glimpsesRef.current;
    if (count >= 2) return undefined;
    let stopped = false;
    const timer = setTimeout(async () => {
      glimpsesRef.current.count += 1;
      await fetch(gatewayUrl('/api/chrome/tab/activate'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ host, port, browser: selectedBrowser, targetId: activeTargetId, glimpseMs: count === 0 ? 0 : 1200 }),
      }).catch(() => {});
      if (!stopped) setWsEpoch(epoch => epoch + 1);
    }, count === 0 ? 2000 : 5000);
    return () => { stopped = true; clearTimeout(timer); };
  }, [activeTargetId, electronMode, host, live, painted, port, selectedBrowser, streamWanted, wsEpoch]);

  const mapPointerToDevice = useCallback((event) => {
    const canvas = canvasRef.current;
    if (!canvas) return null;
    const rect = canvas.getBoundingClientRect();
    if (!rect.width || !rect.height) return null;
    const meta = frameMetaRef.current;
    const xRatio = Math.max(0, Math.min(1, (event.clientX - rect.left) / rect.width));
    const yRatio = Math.max(0, Math.min(1, (event.clientY - rect.top) / rect.height));
    return {
      x: Math.round(xRatio * (meta.deviceWidth || canvas.width || 1280)),
      y: Math.round(yRatio * (meta.deviceHeight || canvas.height || 720)),
    };
  }, []);

  const handleCanvasPointerDown = (event) => {
    if (!interactive) return;
    focusRemoteInput();
    // Keep receiving pointermove/up even if the cursor leaves the canvas mid-drag, otherwise the
    // remote page never sees mouseReleased and the button stays "stuck" pressed.
    try { event.currentTarget.setPointerCapture(event.pointerId); } catch {}
    const pt = mapPointerToDevice(event);
    if (!pt) return;
    if (event.button === 2) event.preventDefault();
    sendCdpFireAndForget('Input.dispatchMouseEvent', {
      type: 'mousePressed',
      x: pt.x,
      y: pt.y,
      button: cdpMouseButton(event.button),
      buttons: cdpButtonsMask(event.buttons) || 1,
      clickCount: Math.max(1, Number(event.detail) || 1),
      modifiers: cdpModifiers(event),
    });
  };

  const handleCanvasPointerUp = (event) => {
    if (!live) return;
    const pt = mapPointerToDevice(event);
    if (!pt) return;
    sendCdpFireAndForget('Input.dispatchMouseEvent', {
      type: 'mouseReleased',
      x: pt.x,
      y: pt.y,
      button: cdpMouseButton(event.button),
      buttons: cdpButtonsMask(event.buttons),
      clickCount: Math.max(1, Number(event.detail) || 1),
      modifiers: cdpModifiers(event),
    });
    requestSnapshot();
  };

  // Send the newest position only after Chrome took the previous one. A slow page would otherwise
  // queue hundreds of moves ahead of the next click.
  const scheduleMove = () => {
    if (moveRafRef.current || moveInFlightRef.current) return;
    moveRafRef.current = requestAnimationFrame(() => {
      moveRafRef.current = 0;
      const next = pendingMoveRef.current;
      pendingMoveRef.current = null;
      if (!next) return;
      moveInFlightRef.current = true;
      sendCdp('Input.dispatchMouseEvent', {
        type: 'mouseMoved',
        x: next.x,
        y: next.y,
        button: next.buttons & 1 ? 'left' : next.buttons & 2 ? 'right' : 'none',
        buttons: next.buttons,
        modifiers: next.modifiers,
      }).catch(() => {}).finally(() => {
        moveInFlightRef.current = false;
        if (pendingMoveRef.current) scheduleMove();
      });
    });
  };

  const handleCanvasPointerMove = (event) => {
    if (!interactive) return;
    const pt = mapPointerToDevice(event);
    if (!pt) return;
    pendingMoveRef.current = {
      x: pt.x,
      y: pt.y,
      buttons: cdpButtonsMask(event.buttons),
      modifiers: cdpModifiers(event),
    };
    scheduleMove();
  };

  const handleCanvasWheel = (event) => {
    if (!interactive) return;
    event.preventDefault();
    const pt = mapPointerToDevice(event);
    if (!pt) return;
    sendCdpFireAndForget('Input.dispatchMouseEvent', {
      type: 'mouseWheel',
      x: pt.x,
      y: pt.y,
      deltaX: event.deltaX,
      deltaY: event.deltaY,
      modifiers: cdpModifiers(event),
    });
    requestSnapshot();
  };

  // Chrome on the gateway's computer shares its clipboard, so it can paste by itself. That gives
  // the page a real paste event, with line breaks, formatting and pictures.
  const nativePaste = localTarget && !electronMode;
  const pendingPasteRef = useRef(null);
  const pasteClipboardText = useCallback(async () => {
    if (!interactive) {
      // Ctrl+V right after switching tabs: paste once the page is there.
      pendingPasteRef.current = { targetId: activeTargetId, at: Date.now() };
      return;
    }
    try {
      let text = '';
      let kind = '';
      try {
        const resp = await fetch(gatewayUrl('/api/clipboard/local'), { cache: 'no-store' });
        if (resp.ok) {
          const data = await resp.json();
          kind = data?.kind || '';
          if (data?.kind === 'text' && typeof data.text === 'string') {
            text = data.text;
          }
        }
      } catch {}
      const fromGateway = Boolean(text) || kind === 'files' || kind === 'remote';
      if (!text && navigator.clipboard?.readText) {
        text = await navigator.clipboard.readText().catch(() => '');
      }
      // Without text it may still be a picture, which the gateway reports as empty.
      if (nativePaste && (fromGateway || !text)) {
        const key = { key: 'v', code: 'KeyV', modifiers: 2, windowsVirtualKeyCode: 86, nativeVirtualKeyCode: 86 };
        await sendCdp('Input.dispatchKeyEvent', { type: 'rawKeyDown', ...key, commands: ['paste'] });
        await sendCdp('Input.dispatchKeyEvent', { type: 'keyUp', ...key });
        requestSnapshot();
        return;
      }
      if (!text) {
        showBanner({ kind: 'error', text: 'Clipboard lokal kosong atau tidak berisi teks.' }, 2600);
        return;
      }
      await sendCdp('Input.insertText', { text });
      showBanner({ kind: 'done', text: 'Teks clipboard ditempel ke Chrome.' }, 2000);
    } catch (error) {
      showBanner({ kind: 'error', text: `Gagal menempel clipboard: ${error?.message || error}` }, 4000);
    } finally {
      // Keep typing going to the remote page after using the toolbar button.
      focusRemoteInput();
    }
  }, [activeTargetId, interactive, nativePaste, sendCdp, showBanner, focusRemoteInput, requestSnapshot]);

  useEffect(() => {
    const pending = pendingPasteRef.current;
    if (!interactive || !pending) return;
    pendingPasteRef.current = null;
    if (pending.targetId === activeTargetId && Date.now() - pending.at < 8000) pasteClipboardText();
  }, [interactive, activeTargetId, pasteClipboardText]);

  const insertRemoteText = useCallback((text) => {
    if (!interactive || !text) return;
    sendCdp('Input.insertText', { text }).catch((error) => {
      showBanner({ kind: 'error', text: `Gagal mengirim teks ke Chrome: ${error?.message || error}` }, 4000);
    });
  }, [interactive, sendCdp, showBanner]);

  const isComposingKey = (event) => event.nativeEvent?.isComposing || event.key === 'Process' || event.keyCode === 229;

  const handleSinkKeyDown = (event) => {
    if (isComposingKey(event)) return; // let the IME build the text; it is sent on compositionend
    handleCanvasKeyDown(event);
  };

  const handleSinkKeyUp = (event) => {
    if (isComposingKey(event)) return;
    handleCanvasKeyUp(event);
  };

  const handleSinkInput = (event) => {
    if (event.nativeEvent?.isComposing) return;
    const el = event.currentTarget;
    const text = el.value;
    el.value = '';
    insertRemoteText(text);
  };

  const handleSinkCompositionEnd = (event) => {
    const el = event.currentTarget;
    const text = el.value || event.data || '';
    el.value = '';
    insertRemoteText(text);
  };

  const handleSinkPaste = (event) => {
    event.preventDefault();
    insertRemoteText(event.clipboardData?.getData('text/plain') || '');
  };

  // React registers `wheel` as a passive listener, so preventDefault() inside onWheel is ignored and
  // the surrounding viewport scrolls together with the remote page. Attach a non-passive native one.
  const wheelHandlerRef = useRef(handleCanvasWheel);
  wheelHandlerRef.current = handleCanvasWheel;
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return undefined;
    const onWheel = (event) => wheelHandlerRef.current(event);
    canvas.addEventListener('wheel', onWheel, { passive: false });
    return () => canvas.removeEventListener('wheel', onWheel);
  }, []);

  const handleCanvasKeyDown = (event) => {
    if ((event.ctrlKey || event.metaKey) && !event.altKey && event.key.toLowerCase() === 'v') {
      event.preventDefault();
      pasteClipboardText();
      return;
    }
    if (!interactive) return;
    event.preventDefault();
    const modifiers = cdpModifiers(event);
    const keyCode = resolveVirtualKeyCode(event);
    const printable = event.key && event.key.length === 1 && !event.ctrlKey && !event.metaKey && !event.altKey;
    // Chrome only inserts text for `keyDown`; Enter carries '\r' so it must use it too.
    const producesText = printable || (event.key === 'Enter' && !event.ctrlKey && !event.metaKey && !event.altKey);

    sendCdpFireAndForget('Input.dispatchKeyEvent', {
      type: producesText ? 'keyDown' : 'rawKeyDown',
      key: event.key,
      code: event.code,
      text: printable ? event.key : (event.key === 'Enter' ? '\r' : ''),
      unmodifiedText: printable ? event.key : (event.key === 'Enter' ? '\r' : ''),
      windowsVirtualKeyCode: keyCode,
      nativeVirtualKeyCode: keyCode,
      modifiers,
      autoRepeat: Boolean(event.repeat),
    });
  };

  const handleCanvasKeyUp = (event) => {
    if (!live) return;
    event.preventDefault();
    const keyCode = resolveVirtualKeyCode(event);
    sendCdpFireAndForget('Input.dispatchKeyEvent', {
      type: 'keyUp',
      key: event.key,
      code: event.code,
      windowsVirtualKeyCode: keyCode,
      nativeVirtualKeyCode: keyCode,
      modifiers: cdpModifiers(event),
    });
    requestSnapshot();
  };

  const handleNavigate = async (event) => {
    event.preventDefault();
    if (!live) return;
    const url = normalizeAddressInput(addressInput);
    if (!url) return;
    setAddressInput(url);
    try {
      await sendCdp('Page.navigate', { url });
      focusRemoteInput();
    } catch (error) {
      showBanner({ kind: 'error', text: `Gagal membuka URL: ${error?.message || error}` }, 4000);
    }
  };

  const handleHistoryStep = async (delta) => {
    if (!live) return;
    try {
      const history = await sendCdp('Page.getNavigationHistory');
      const idx = Number(history?.currentIndex);
      const entries = Array.isArray(history?.entries) ? history.entries : [];
      const nextEntry = entries[idx + delta];
      if (nextEntry?.id !== undefined) {
        await sendCdp('Page.navigateToHistoryEntry', { entryId: nextEntry.id });
      }
    } catch {}
  };

  // Pages into which MCP typed a saved password, by when they were loaded.
  const secretPagesRef = useRef(new Set());

  // MCP: the screen adapter drives the page over CDP (canvas pixels scaled to device pixels),
  // and browser.* functions run on the tab this component is already attached to. Navigating is
  // limited to http(s): a file:// or chrome:// page could reach this computer's own files.
  useEffect(() => {
    if (!live) return undefined;
    const toDevice = (point) => {
      const canvas = canvasRef.current;
      const meta = frameMetaRef.current;
      if (!canvas?.width || !canvas.height) return null;
      return {
        x: Math.round(point.x * (meta.deviceWidth || canvas.width) / canvas.width),
        y: Math.round(point.y * (meta.deviceHeight || canvas.height) / canvas.height),
      };
    };
    const httpUrl = (raw) => {
      const url = normalizeAddressInput(String(raw || ''));
      if (!/^https?:\/\//i.test(url) && url !== 'about:blank') {
        throw new Error('URL harus diawali http:// atau https://. file:// dan chrome:// tidak diizinkan lewat MCP.');
      }
      return url;
    };
    const historyStep = async (delta) => {
      const history = await sendCdp('Page.getNavigationHistory');
      const idx = Number(history?.currentIndex);
      const entries = Array.isArray(history?.entries) ? history.entries : [];
      const nextEntry = entries[idx + delta];
      if (nextEntry?.id !== undefined) {
        await sendCdp('Page.navigateToHistoryEntry', { entryId: nextEntry.id });
        return { moved: true };
      }
      return { moved: false };
    };
    const remote = {
      canvas: () => canvasRef.current,
      pointer(action, button, point) {
        const at = toDevice(point);
        if (!at) return;
        const type = action === 'down' ? 'mousePressed' : action === 'up' ? 'mouseReleased' : 'mouseMoved';
        sendCdpFireAndForget('Input.dispatchMouseEvent', {
          type,
          ...at,
          button: action === 'move' ? 'none' : button,
          buttons: action === 'down' ? 1 : 0,
          clickCount: action === 'move' ? 0 : 1,
        });
      },
      wheel(direction, point) {
        const at = toDevice(point);
        if (!at) return;
        const vertical = direction === 'up' || direction === 'down';
        const amount = direction === 'up' || direction === 'left' ? -100 : 100;
        sendCdpFireAndForget('Input.dispatchMouseEvent', {
          type: 'mouseWheel',
          ...at,
          deltaX: vertical ? 0 : amount,
          deltaY: vertical ? amount : 0,
        });
      },
      text(characters) {
        const text = characters.join('');
        if (text) sendCdp('Input.insertText', { text }).catch(() => {});
      },
      async secret(text, { host: savedHost }) {
        const probe = await sendCdp('Runtime.evaluate', { expression: FOCUSED_FIELD, returnByValue: true });
        const field = probe?.result?.value;
        if (field?.kind === 'frame') {
          throw new Error('Kolom ini berada di bingkai situs lain, jadi tidak dapat diperiksa. Minta pengguna mengisinya.');
        }
        if (field?.kind !== 'password') throw new Error('Yang aktif bukan kolom password. Klik kolom password dulu.');
        if (savedHost && !isHostOf(field.host, savedHost)) {
          throw new Error(`Sandi ini hanya untuk ${savedHost}, sedangkan halaman ini milik ${field.host}.`);
        }
        secretPagesRef.current.add(field.page);
        await sendCdp('Input.insertText', { text });
      },
      keys(keys) {
        const MODIFIERS = { ControlLeft: 2, AltLeft: 1, ShiftLeft: 8, MetaLeft: 4 };
        const modifiers = keys.reduce((mask, item) => mask | (MODIFIERS[item.code] || 0), 0);
        const nameOf = (code) => String(code || '')
          .replace(/^Key/, '').replace(/^Digit/, '');
        const main = [...keys].reverse().find(item => !MODIFIERS[item.code]) || keys.at(-1);
        if (!main) return;
        const keyName = nameOf(main.code);
        const printable = keyName.length === 1 && !modifiers;
        const params = {
          key: keyName === 'Space' ? ' ' : keyName,
          code: main.code,
          modifiers,
          windowsVirtualKeyCode: resolveVirtualKeyCode({ key: keyName, code: main.code }),
          nativeVirtualKeyCode: resolveVirtualKeyCode({ key: keyName, code: main.code }),
        };
        sendCdpFireAndForget('Input.dispatchKeyEvent', {
          ...params,
          type: printable || keyName === 'Enter' ? 'keyDown' : 'rawKeyDown',
          text: printable ? keyName : (keyName === 'Enter' ? '\r' : ''),
          unmodifiedText: printable ? keyName : (keyName === 'Enter' ? '\r' : ''),
        });
        sendCdpFireAndForget('Input.dispatchKeyEvent', { ...params, type: 'keyUp' });
      },
      async call(fn, args) {
        if (fn === 'browser.navigate') {
          const url = httpUrl(args.url);
          await sendCdp('Page.navigate', { url });
          return { url };
        }
        if (fn === 'browser.tabs') {
          return {
            activeTargetId: activeTargetIdRef.current,
            tabs: targetsRef.current.map(item => ({ id: item.id, title: item.title || '', url: item.url || '' })),
          };
        }
        if (fn === 'browser.new_tab') {
          const url = args.url ? httpUrl(args.url) : 'https://www.google.com';
          const resp = await fetch(gatewayUrl('/api/chrome/tab/new'), {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ host, port, browser: selectedBrowser, url }),
          });
          if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal membuka tab baru.');
          const created = await resp.json();
          await loadTargets({ preferredTargetId: created?.id || '' });
          return { id: created?.id || null, url };
        }
        if (fn === 'browser.close_tab') {
          const targetId = String(args.targetId || activeTargetIdRef.current || '');
          if (!targetId) throw new Error('targetId wajib diisi.');
          const resp = await fetch(gatewayUrl('/api/chrome/tab/close'), {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ host, port, browser: selectedBrowser, targetId }),
          });
          if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal menutup tab.');
          await loadTargets();
          return { ok: true, closedTargetId: targetId };
        }
        if (fn === 'browser.activate_tab') {
          const targetId = String(args.targetId || '');
          if (!targetId || !targetsRef.current.some(item => item.id === targetId)) {
            throw new Error('Tab tidak ditemukan. Ambil daftarnya dengan browser.tabs.');
          }
          setActiveTargetId(targetId);
          if (electronMode) {
            fetch(gatewayUrl('/api/chrome/tab/activate'), {
              method: 'POST',
              headers: { 'Content-Type': 'application/json' },
              body: JSON.stringify({ host, port, browser: selectedBrowser, targetId }),
            }).catch(() => {});
          }
          return { ok: true, activeTargetId: targetId };
        }
        if (fn === 'browser.reload') {
          sendCdpFireAndForget('Page.reload');
          return { ok: true };
        }
        if (fn === 'browser.back') return historyStep(-1);
        if (fn === 'browser.forward') return historyStep(1);
        if (fn === 'browser.evaluate') {
          const expression = String(args.expression || '');
          if (!expression) throw new Error('expression wajib diisi.');
          if (expression.length > 10000) throw new Error('expression terlalu panjang.');
          if (secretPagesRef.current.size) {
            const page = await sendCdp('Runtime.evaluate', { expression: 'performance.timeOrigin', returnByValue: true });
            if (secretPagesRef.current.has(page?.result?.value)) {
              throw new Error('Halaman ini berisi sandi tersimpan, jadi evaluate ditolak sampai halaman dimuat ulang.');
            }
          }
          const res = await sendCdp('Runtime.evaluate', { expression, returnByValue: true, awaitPromise: true });
          if (res?.exceptionDetails) {
            const detail = res.exceptionDetails.exception?.description || res.exceptionDetails.text || 'Evaluasi gagal.';
            throw new Error(String(detail).split('\n')[0].slice(0, 300));
          }
          return { type: res?.result?.type || null, value: res?.result?.value ?? null };
        }
        throw new Error(`Fungsi "${fn}" tidak dikenal untuk browser.`);
      },
    };
    return offerRemote(session.id, remote);
  }, [live, session.id, host, port, selectedBrowser, electronMode, sendCdp, sendCdpFireAndForget, loadTargets]);

  const handleNewTab = async () => {
    try {
      const resp = await fetch(gatewayUrl('/api/chrome/tab/new'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ host, port, browser: selectedBrowser, url: 'https://www.google.com' }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal membuka tab baru.');
      const created = await resp.json();
      await loadTargets({ preferredTargetId: created?.id || '' });
    } catch (error) {
      showBanner({ kind: 'error', text: error?.message || 'Gagal membuka tab baru.' }, 4000);
    }
  };

  const handleCloseTab = async (targetId, event) => {
    event.stopPropagation();
    try {
      const resp = await fetch(gatewayUrl('/api/chrome/tab/close'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ host, port, browser: selectedBrowser, targetId }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal menutup tab.');
      await loadTargets();
    } catch (error) {
      showBanner({ kind: 'error', text: error?.message || 'Gagal menutup tab.' }, 4000);
    }
  };

  const handleSelectTab = async (targetId) => {
    setActiveTargetId(targetId);
    // As in Chrome, typing and Ctrl+V go to the page right after its tab was clicked.
    focusRemoteInput();
    // Activating a tab raises the Chrome window on this computer, so only app windows get it.
    // A Chrome tab is viewed and clicked through CDP where it is.
    if (electronMode) {
      fetch(gatewayUrl('/api/chrome/tab/activate'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ host, port, browser: selectedBrowser, targetId }),
      }).catch(() => {});
    }
  };

  const handleSelectWindow = (nextWinId) => {
    setSelectedWindowId(nextWinId);
    const scoped = nextWinId && nextWinId !== 'all'
      ? targets.filter(item => String(item.windowId) === nextWinId)
      : targets;
    if (scoped.length > 0 && !scoped.some(item => item.id === activeTargetId)) {
      handleSelectTab(scoped[0].id);
    }
  };

  // A search looks through the tabs of every window.
  const tabWords = tabQuery.toLowerCase().split(/\s+/).filter(Boolean);
  const visibleTargets = tabWords.length > 0
    ? targets.filter(item => tabWords.every(word => `${item.title || ''} ${item.url || ''}`.toLowerCase().includes(word)))
    : selectedWindowId && selectedWindowId !== 'all' && windows.length > 0
      ? targets.filter(item => String(item.windowId) === selectedWindowId)
      : targets;

  const pickTab = (item) => {
    setTabQuery('');
    if (selectedWindowId && selectedWindowId !== 'all' && item.windowId !== undefined && item.windowId !== null) {
      setSelectedWindowId(String(item.windowId));
    }
    handleSelectTab(item.id);
  };

  useEffect(() => {
    if (tabQuery) return;
    tabstripRef.current?.querySelector('.chrome-tab.active')?.scrollIntoView({ block: 'nearest', inline: 'nearest' });
  }, [activeTargetId, tabQuery, selectedWindowId]);

  const formatWindowOption = (win, idx) => {
    const rawTitle = String(win.title || '').trim();
    const shortTitle = rawTitle.length > 26 ? `${rawTitle.slice(0, 26)}…` : rawTitle;
    return `${browserLabel} #${idx + 1} (${win.tabCount} tab)${shortTitle ? ` · ${shortTitle}` : ''}`;
  };

  const subtitleText = `${host}:${port}${browserName ? ` · ${browserName}` : ''}${connectionMode === 'main-profile' ? ' · Profil Utama' : ''}${frameSize ? ` · ${frameSize.width}×${frameSize.height}` : ''} · Background CDP${liteMode ? ' · Ringan' : ''}`;
  const canvasStyle = scaleMode === 'real'
    ? {
        width: frameSize ? `${Math.round((frameSize.width * zoom) / 100)}px` : 'auto',
        height: frameSize ? `${Math.round((frameSize.height * zoom) / 100)}px` : 'auto',
      }
    : zoom === DEFAULT_ZOOM
      ? { maxWidth: '100%', maxHeight: '100%', width: 'auto', height: 'auto' }
      : {
          width: frameSize ? `${Math.round((frameSize.width * zoom) / 100)}px` : `${zoom}%`,
          height: 'auto',
        };

  return <section className="session" hidden={!visible}>
    <div className="session-bar">
      <div className="session-meta" title={subtitleText}>
        <strong>{session.profile.name} <span className="proto-badge chrome">{browserBadge}</span></strong>
        <span>{subtitleText}</span>
      </div>
      <div className="actions">
        {windows.length > 0 && (
          <select
            className="session-select chrome-window-select"
            aria-label={`Pilih jendela ${browserLabel}`}
            title={`Pilih jendela ${browserLabel} yang ingin ditampilkan tab-nya`}
            value={selectedWindowId || String(windows[0].windowId)}
            onChange={event => handleSelectWindow(event.target.value)}
          >
            {windows.map((win, idx) => (
              <option key={win.windowId} value={String(win.windowId)}>
                {formatWindowOption(win, idx)}
              </option>
            ))}
            {windows.length > 1 && (
              <option value="all">Semua Jendela ({targets.length} tab)</option>
            )}
          </select>
        )}
        <select className="session-select" aria-label="Mode tampilan Chrome" disabled={!live} value={scaleMode} onChange={event => setScaleMode(event.target.value)}>
          <option value="fit">Auto Fit</option>
          <option value="real">1:1 Asli</option>
        </select>
        <ZoomControl zoom={zoom} onChange={handleZoomChange} disabled={!live}/>
        <button type="button" disabled={!live} onClick={pasteClipboardText} title="Tempel teks clipboard ke Chrome (tanpa mengganggu mouse/keyboard PC)">
          <ClipboardPaste size={15}/> <span>Paste</span>
        </button>
        <button type="button" onClick={() => loadTargets()} disabled={refreshingTabs} title="Muat ulang daftar tab Chrome">
          <RefreshCw size={15} className={refreshingTabs ? 'spin' : ''}/> <span>Tab</span>
        </button>
        <button type="button" className={focusMode ? 'active-btn' : ''} onClick={onToggleFocus} aria-pressed={focusMode} aria-label={focusMode ? 'Keluar mode fokus' : 'Mode fokus penuh'} title={focusMode ? 'Tampilkan header dan tab' : 'Mode fokus (sembunyikan header agar layar lebih penuh)'}>
          {focusMode ? <Minimize2 size={15}/> : <Maximize2 size={15}/>}
        </button>
        <button type="button" disabled={!live} onClick={() => surfaceWrapRef.current?.requestFullscreen?.().catch(error => setDetail(error.message))} aria-label="Layar penuh" title="Layar penuh">
          <Expand size={16}/>
        </button>
      </div>
    </div>

    {targets.length > 0 && (!electronMode || targets.length > 1) && (
      <div className="chrome-toolbar">
        <div className="chrome-tabs-row">
        <label className="search chrome-tab-search">
          <Search size={14} aria-hidden="true"/>
          <input
            type="search"
            aria-label="Cari tab"
            placeholder={`Cari ${targets.length} tab…`}
            value={tabQuery}
            onChange={event => setTabQuery(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === 'Escape') setTabQuery('');
              if (event.key === 'Enter' && tabWords.length > 0 && visibleTargets[0]) pickTab(visibleTargets[0]);
            }}
          />
        </label>
        <div ref={tabstripRef} className="chrome-tabstrip" role="tablist" aria-label="Tab Chrome terbuka">
          {visibleTargets.map(item => {
            const isCurrent = item.id === activeTargetId;
            return <div key={item.id} className={'chrome-tab' + (isCurrent ? ' active' : '')} role="tab" aria-selected={isCurrent}>
              <button type="button" className="chrome-tab-btn" onClick={() => pickTab(item)} title={`${item.title || 'Tab'}\n${item.url || ''}`}>
                <Globe size={13} aria-hidden="true"/>
                <span>{item.title || item.url || 'Tab baru'}</span>
              </button>
              <button type="button" className="chrome-tab-close" aria-label={'Tutup tab ' + (item.title || 'Chrome')} onClick={(event) => handleCloseTab(item.id, event)}>
                <X size={13}/>
              </button>
            </div>;
          })}
          {visibleTargets.length === 0 && tabWords.length > 0 && <span className="chrome-tabs-none">Tidak ada tab yang cocok.</span>}
          <button type="button" className="chrome-tab-add" onClick={handleNewTab} aria-label="Tab Chrome baru" title="Buka tab Chrome baru">
            <Plus size={14}/>
          </button>
        </div>
        </div>

        <form className="chrome-nav" onSubmit={handleNavigate}>
          <button type="button" className="icon-btn" disabled={!live} onClick={() => handleHistoryStep(-1)} aria-label="Kembali" title="Kembali">
            <ArrowLeft size={15}/>
          </button>
          <button type="button" className="icon-btn" disabled={!live} onClick={() => handleHistoryStep(1)} aria-label="Maju" title="Maju">
            <ArrowRight size={15}/>
          </button>
          <button type="button" className="icon-btn" disabled={!live} onClick={() => sendCdpFireAndForget('Page.reload')} aria-label="Muat ulang halaman" title="Muat ulang halaman">
            <RotateCw size={15}/>
          </button>
          <input
            type="text"
            className="chrome-address"
            aria-label="Alamat URL Chrome"
            placeholder="Masukkan URL atau pencarian…"
            value={addressInput}
            onFocus={() => setAddressFocused(true)}
            onBlur={() => setAddressFocused(false)}
            onChange={(event) => setAddressInput(event.target.value)}
            disabled={!live}
          />
        </form>
      </div>
    )}

    {banner && (
      <div className={'transfer-bar ' + banner.kind} role="status">
        <span>{banner.text}</span>
        <div className="transfer-bar-actions">
          <button type="button" className="icon-btn" aria-label="Tutup notifikasi" onClick={() => setBanner(null)}>
            <X size={14}/>
          </button>
        </div>
      </div>
    )}

    <div className="surface-wrap chrome-surface-wrap" ref={surfaceWrapRef}>
      <div className="surface-viewport chrome-viewport">
        <canvas
          ref={canvasRef}
          tabIndex={0}
          className="chrome-canvas"
          style={canvasStyle}
          onContextMenu={event => event.preventDefault()}
          onFocus={focusRemoteInput}
          onPointerDown={handleCanvasPointerDown}
          onPointerUp={handleCanvasPointerUp}
          onPointerCancel={handleCanvasPointerUp}
          onPointerMove={handleCanvasPointerMove}
        />
      </div>
      <textarea
        ref={keyboardSinkRef}
        className="chrome-keyboard-sink"
        aria-label="Input keyboard untuk halaman Chrome remote"
        autoComplete="off"
        autoCorrect="off"
        autoCapitalize="off"
        spellCheck={false}
        tabIndex={-1}
        onKeyDown={handleSinkKeyDown}
        onKeyUp={handleSinkKeyUp}
        onInput={handleSinkInput}
        onCompositionEnd={handleSinkCompositionEnd}
        onPaste={handleSinkPaste}
      />

      {live && !painted && (
        <div className="session-message overlay chrome-overlay" role="status">
          <RefreshCw size={26} className="spin"/>
          <p>Memuat tampilan tab…</p>
        </div>
      )}
      {!live && (
        <div className="session-message overlay chrome-overlay">
          <Globe size={30}/>
          <h2>{status}</h2>
          <p>{(!retryPaused && launchHint) || detail || `Menghubungkan ke ${browserLabel} CDP di ${host}:${port}…`}</p>
          <div className="chrome-overlay-actions">
            {electronMode && onRestartCdp && (
              <button type="button" className="primary" onClick={onRestartCdp} disabled={restartBusy}>
                <Play size={15}/> {restartBusy ? `Me-restart ${browserLabel}…` : 'Restart dengan CDP'}
              </button>
            )}
            {!electronMode && (
              <select
                aria-label="Pilih browser"
                value={selectedBrowser}
                onChange={(e) => setSelectedBrowser(e.target.value)}
              >
                <option value="chrome">Google Chrome</option>
                <option value="brave">Brave Browser</option>
                <option value="auto">Otomatis (Chrome / Brave)</option>
              </select>
            )}
            <button type="button" className={retryPaused ? 'primary' : ''} onClick={connectNow}>
              <RefreshCw size={15} className={retryPaused ? '' : 'spin'}/> {retryPaused ? 'Hubungkan sekarang' : 'Menyambung otomatis…'}
            </button>
          </div>
          {electronMode ? (
            <div className="chrome-help-box">
              <strong>Cara mengaktifkan Mode 2 Kursor (CDP) untuk {browserLabel}:</strong>
              <span>1. Tutup {browserLabel} sepenuhnya, lalu jalankan ulang dengan flag <code>--remote-debugging-port={port}</code>.</span>
              <span>2. Pastikan port <code>{port}</code> belum dipakai aplikasi lain (mis. Node/server lokal), lalu tunggu; ShellCrab menyambung sendiri.</span>
            </div>
          ) : localTarget && (
            <div className="chrome-help-box">
              <strong>Hanya sekali di awal:</strong>
              <span>Di {browserLabel}, buka <code>{inspectUrl}</code> lalu centang <em>Allow remote debugging for this browser instance</em>. Klik <em>Allow</em> bila {browserLabel} meminta izin.</span>
            </div>
          )}
        </div>
      )}
    </div>
  </section>;
}
