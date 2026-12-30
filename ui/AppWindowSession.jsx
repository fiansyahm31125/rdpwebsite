import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Expand, LayoutGrid, RefreshCw, RotateCcw } from 'lucide-react';
import { ChromeCdpSession } from './ChromeCdpSession';
import { ZoomControl } from './ZoomControl';
import { DEFAULT_ZOOM, computeZoomedSize, normalizeZoom } from './zoom';
import { offerRemote } from './mcpBridge';

function gatewayUrl(path) {
  return new URL(path, window.__RDP_GATEWAY__ || location.href);
}

function mouseButtonName(button) {
  if (button === 2) return 'right';
  if (button === 1) return 'middle';
  return 'left';
}

const KNOWN_ELECTRON_PORTS = {
  'githubdesktop.exe': 9333,
  'code.exe': 9334,
  'code - insiders.exe': 9334,
  'antigravity.exe': 9335,
  'discord.exe': 9336,
  'discordptb.exe': 9336,
  'discordcanary.exe': 9336,
  'slack.exe': 9337,
  'spotify.exe': 9338,
  'obsidian.exe': 9339,
  'bruno.exe': 9340,
  'ms-teams.exe': 9341,
  'teams.exe': 9341,
  'postman.exe': 9342,
  'cursor.exe': 9343,
  'insomnia.exe': 9344,
  'notion.exe': 9345,
  'figma.exe': 9346,
};

function defaultCdpPortForProcess(processName) {
  const key = String(processName || '').trim().toLowerCase();
  if (!key) return 9333;
  if (KNOWN_ELECTRON_PORTS[key]) return KNOWN_ELECTRON_PORTS[key];
  let hash = 0;
  for (let i = 0; i < key.length; i += 1) {
    hash = ((hash << 5) - hash + key.charCodeAt(i)) | 0;
  }
  return 9350 + (Math.abs(hash) % 40);
}

export function AppWindowSession({
  session,
  visible,
  update,
  onZoomChange,
  focusMode,
  onToggleFocus,
  liteMode = false,
}) {
  const profile = session.profile;
  const preferredProcess = String(profile.appProcess || '').trim().toLowerCase();

  const wrapRef = useRef(null);
  const canvasRef = useRef(null);
  const wsRef = useRef(null);
  const decodingRef = useRef(false);
  const latestPacketRef = useRef(null);
  const pointerDownRef = useRef(false);
  const frameSizeRef = useRef({ width: 1024, height: 680 });
  const noHoverCursorHijack = profile.appNoHoverCursorHijack !== false;

  const [windows, setWindows] = useState([]);
  const [selectedHwnd, setSelectedHwnd] = useState('');
  const [inputMode, setInputMode] = useState(() => {
    if (profile.appInputMode === 'background') return 'background';
    if (profile.appInputMode === 'cdp') return 'cdp';
    return 'compatible';
  });
  const [cdpPort, setCdpPort] = useState(() => String(profile.appCdpPort || '9333'));
  const portsByProcessRef = useRef({});
  const [restartBusy, setRestartBusy] = useState(false);
  const [restartNote, setRestartNote] = useState('');
  const [reconnectKey, setReconnectKey] = useState(0);
  const inputModeRef = useRef(inputMode);
  inputModeRef.current = inputMode;
  const visibleRef = useRef(visible);
  visibleRef.current = visible;
  const isCdpMode = inputMode === 'cdp';
  const [status, setStatus] = useState('Memuat daftar aplikasi');
  const [detail, setDetail] = useState('');
  const [supported, setSupported] = useState(true);
  const [minimizedNotice, setMinimizedNotice] = useState(false);
  const [refreshing, setRefreshing] = useState(false);
  const [zoom, setZoom] = useState(() => normalizeZoom(profile.zoom));
  const [wrapSize, setWrapSize] = useState({ width: 0, height: 0 });
  const [frameSize, setFrameSize] = useState({ width: 1024, height: 680 });

  const selectedWindow = windows.find(w => w.hwnd === selectedHwnd) || null;
  const visibleWindows = useMemo(
    () => (isCdpMode ? windows.filter(w => w.isElectron) : windows),
    [isCdpMode, windows]
  );

  // Keep CDP port synchronized to the currently selected Electron app so switching apps auto-switches target.
  useEffect(() => {
    if (!isCdpMode || !selectedWindow?.isElectron) return;
    const procKey = String(selectedWindow.processName || '').trim().toLowerCase();
    if (!procKey) return;
    const mapped = portsByProcessRef.current[procKey] || String(defaultCdpPortForProcess(procKey));
    if (mapped !== cdpPort) {
      setCdpPort(mapped);
    }
  }, [isCdpMode, selectedWindow?.hwnd, selectedWindow?.processName]);

  useEffect(() => {
    const el = wrapRef.current;
    if (!el || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(entries => {
      const cr = entries[0]?.contentRect;
      if (cr) setWrapSize({ width: Math.round(cr.width), height: Math.round(cr.height) });
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const loadWindows = useCallback(async () => {
    setRefreshing(true);
    try {
      const resp = await fetch(gatewayUrl('/api/app/windows'));
      if (!resp.ok) throw new Error((await resp.text()).trim() || `Gagal membaca daftar aplikasi (HTTP ${resp.status}).`);
      const data = await resp.json();
      if (data.supported === false) {
        setSupported(false);
        setStatus('Tidak didukung');
        setDetail(data.message || 'Fitur App / Window hanya mendukung host Windows.');
        update(session.id, 'Tidak terhubung');
        return;
      }
      const list = Array.isArray(data.windows) ? data.windows : [];
      setWindows(list);
      if (list.length === 0) {
        setSelectedHwnd('');
        setStatus('Tidak ada aplikasi terbuka');
        setDetail('Buka aplikasi (seperti Paint atau GitHub Desktop) di Windows lalu klik Muat Ulang.');
        update(session.id, 'Menunggu');
        return;
      }

      setSelectedHwnd(prev => {
        const pool = inputModeRef.current === 'cdp' ? list.filter(w => w.isElectron) : list;
        const effectivePool = pool.length > 0 ? pool : list;
        if (prev && effectivePool.some(w => w.hwnd === prev)) return prev;
        if (preferredProcess) {
          const matched = effectivePool.find(
            w =>
              w.processName.toLowerCase().includes(preferredProcess) ||
              w.title.toLowerCase().includes(preferredProcess)
          );
          if (matched) return matched.hwnd;
        }
        return (effectivePool.find(w => !w.minimized) || effectivePool[0]).hwnd;
      });
    } catch (err) {
      setStatus('Gagal memuat');
      setDetail(err?.message || 'Gagal membaca aplikasi berjalan.');
      update(session.id, 'Tidak terhubung');
    } finally {
      setRefreshing(false);
    }
  }, [preferredProcess, session.id, update]);

  useEffect(() => {
    loadWindows();
  }, [loadWindows]);

  const drawPacket = useCallback(async (arrayBuffer) => {
    if (!(arrayBuffer instanceof ArrayBuffer) || arrayBuffer.byteLength <= 8) return;
    const view = new DataView(arrayBuffer);
    const width = view.getUint32(0, true);
    const height = view.getUint32(4, true);
    const jpegBytes = new Uint8Array(arrayBuffer, 8);
    const blob = new Blob([jpegBytes], { type: 'image/jpeg' });
    let bmp = null;
    try {
      bmp = await createImageBitmap(blob);
      const canvas = canvasRef.current;
      if (!canvas) return;
      if (canvas.width !== width || canvas.height !== height) {
        canvas.width = width;
        canvas.height = height;
      }
      if (frameSizeRef.current.width !== width || frameSizeRef.current.height !== height) {
        frameSizeRef.current = { width, height };
        setFrameSize({ width, height });
      }
      const ctx = canvas.getContext('2d');
      ctx?.drawImage(bmp, 0, 0, width, height);
    } finally {
      bmp?.close?.();
    }
  }, []);

  const pumpFrames = useCallback(async () => {
    if (decodingRef.current) return;
    decodingRef.current = true;
    try {
      while (latestPacketRef.current) {
        const next = latestPacketRef.current;
        latestPacketRef.current = null;
        await drawPacket(next);
      }
    } finally {
      decodingRef.current = false;
    }
  }, [drawPacket]);

  useEffect(() => {
    if (!selectedHwnd || !supported || isCdpMode) return;
    setMinimizedNotice(false);
    setStatus('Menghubungkan');
    setDetail('');
    update(session.id, 'Menghubungkan');

    const wsUrl = gatewayUrl('/api/app/ws');
    wsUrl.protocol = wsUrl.protocol === 'https:' ? 'wss:' : 'ws:';
    wsUrl.searchParams.set('hwnd', selectedHwnd);
    wsUrl.searchParams.set('mode', inputModeRef.current);
    wsUrl.searchParams.set('fps', liteMode ? '10' : '15');

    const ws = new WebSocket(wsUrl.toString());
    ws.binaryType = 'arraybuffer';
    wsRef.current = ws;

    ws.onopen = () => {
      if (!visibleRef.current || document.hidden) {
        ws.send(JSON.stringify({ type: 'pause' }));
      }
    };

    ws.onmessage = (event) => {
      if (typeof event.data === 'string') {
        try {
          const msg = JSON.parse(event.data);
          if (msg.type === 'status') {
            if (msg.state === 'active') {
              setMinimizedNotice(false);
              setStatus('Terhubung');
              setDetail('');
              update(session.id, 'Terhubung');
            } else if (msg.state === 'minimized') {
              setMinimizedNotice(true);
              setStatus('Jendela di-minimize');
              setDetail(msg.message || 'Jendela aplikasi sedang di-minimize di taskbar.');
              update(session.id, 'Menunggu');
            } else if (msg.state === 'blocked') {
              setRestartNote(msg.message);
              setTimeout(() => setRestartNote(note => (note === msg.message ? '' : note)), 6000);
            } else if (msg.state === 'closed') {
              setStatus('Aplikasi ditutup');
              setDetail(msg.message || 'Jendela aplikasi telah ditutup.');
              update(session.id, 'Tidak terhubung');
            }
          } else if (msg.type === 'error') {
            setStatus('Gagal terhubung');
            setDetail(msg.message || 'Gagal mengakses aplikasi.');
            update(session.id, 'Tidak terhubung');
          }
        } catch {}
        return;
      }
      latestPacketRef.current = event.data;
      pumpFrames();
    };

    ws.onclose = () => {
      if (wsRef.current === ws) wsRef.current = null;
    };

    return () => {
      ws.close();
      if (wsRef.current === ws) wsRef.current = null;
    };
  }, [isCdpMode, liteMode, pumpFrames, selectedHwnd, session.id, supported, update]);

  useEffect(() => {
    const syncPause = () => {
      const ws = wsRef.current;
      if (!ws || ws.readyState !== WebSocket.OPEN) return;
      ws.send(JSON.stringify({ type: visible && !document.hidden ? 'resume' : 'pause' }));
    };
    syncPause();
    document.addEventListener('visibilitychange', syncPause);
    return () => document.removeEventListener('visibilitychange', syncPause);
  }, [visible]);

  const sendInput = (payload) => {
    const ws = wsRef.current;
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
    ws.send(JSON.stringify(payload));
  };

  // MCP (non-CDP mode): the screen adapter reuses the same input messages as the user's own
  // pointer/keyboard, and app.* functions act on the window list this component already loaded.
  // In CDP mode the embedded browser session registers itself under this session id instead.
  useEffect(() => {
    if (isCdpMode || status !== 'Terhubung') return undefined;
    const fraction = (point) => {
      const canvas = canvasRef.current;
      if (!canvas?.width || !canvas.height) return null;
      return {
        x: Math.min(1, Math.max(0, point.x / canvas.width)),
        y: Math.min(1, Math.max(0, point.y / canvas.height)),
      };
    };
    const keyNameOf = (code) => String(code || '')
      .replace(/^Key/, '').replace(/^Digit/, '')
      .replace(/^Arrow/, 'Arrow');
    const remote = {
      canvas: () => canvasRef.current,
      pointer(action, button, point) {
        const at = fraction(point);
        if (!at) return;
        if (action === 'down') sendInput({ type: 'mouseDown', ...at, button });
        else if (action === 'up') sendInput({ type: 'mouseUp', ...at, button });
        else sendInput({ type: 'mouseMove', ...at });
      },
      wheel(direction, point) {
        const at = fraction(point);
        if (!at) return;
        const vertical = direction === 'up' || direction === 'down';
        const amount = direction === 'up' || direction === 'left' ? -100 : 100;
        sendInput({ type: 'wheel', ...at, deltaX: vertical ? 0 : amount, deltaY: vertical ? amount : 0 });
      },
      text(characters) {
        let run = '';
        const flush = () => {
          if (run) sendInput({ type: 'text', text: run });
          run = '';
        };
        for (const character of characters) {
          if (character === '\n' || character === '\t') {
            flush();
            const key = character === '\n' ? 'Enter' : 'Tab';
            sendInput({ type: 'keyDown', key, code: key });
            sendInput({ type: 'keyUp', key, code: key });
          } else {
            run += character;
          }
        }
        flush();
      },
      keys(keys) {
        const flags = (item) => ({
          ctrl: item.code === 'ControlLeft',
          alt: item.code === 'AltLeft',
          meta: item.code === 'MetaLeft',
        });
        for (const item of keys) {
          const key = keyNameOf(item.code);
          sendInput({ type: 'keyDown', key, code: item.code, ...flags(item) });
        }
        for (const item of [...keys].reverse()) {
          const key = keyNameOf(item.code);
          sendInput({ type: 'keyUp', key, code: item.code, ...flags(item) });
        }
      },
      async call(fn, args) {
        if (fn === 'app.windows') {
          const resp = await fetch(gatewayUrl('/api/app/windows'));
          if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal membaca daftar aplikasi.');
          const data = await resp.json();
          return {
            windows: (Array.isArray(data.windows) ? data.windows : []).map(w => ({
              hwnd: w.hwnd,
              title: w.title || '',
              processName: w.processName || '',
              isElectron: Boolean(w.isElectron),
              minimized: Boolean(w.minimized),
            })),
          };
        }
        if (fn === 'app.select') {
          const hwnd = String(args.hwnd || '');
          if (!hwnd || !windows.some(w => String(w.hwnd) === hwnd)) {
            throw new Error('Jendela tidak ada di daftar. Ambil daftarnya dengan app.windows.');
          }
          setSelectedHwnd(hwnd);
          return { hwnd };
        }
        if (fn === 'app.restore') {
          const hwnd = String(args.hwnd || selectedHwnd || '');
          if (!hwnd) throw new Error('hwnd wajib diisi.');
          const resp = await fetch(gatewayUrl('/api/app/restore'), {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ hwnd }),
          });
          if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal memulihkan jendela.');
          await loadWindows();
          return { ok: true, hwnd };
        }
        if (fn === 'app.refresh') {
          await loadWindows();
          return { ok: true };
        }
        throw new Error(`Fungsi "${fn}" tidak dikenal untuk aplikasi lokal. Pakai mode CDP untuk fungsi browser.`);
      },
    };
    return offerRemote(session.id, remote);
  }, [isCdpMode, status, session.id, windows, selectedHwnd, loadWindows]);

  const normCoords = (event) => {
    const canvas = canvasRef.current;
    if (!canvas) return { x: 0, y: 0 };
    const rect = canvas.getBoundingClientRect();
    const x = rect.width > 0 ? Math.max(0, Math.min(1, (event.clientX - rect.left) / rect.width)) : 0;
    const y = rect.height > 0 ? Math.max(0, Math.min(1, (event.clientY - rect.top) / rect.height)) : 0;
    return { x, y };
  };

  const handleRestore = async () => {
    if (!selectedHwnd) return;
    try {
      const resp = await fetch(gatewayUrl('/api/app/restore'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ hwnd: selectedHwnd }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal memulihkan jendela.');
      setMinimizedNotice(false);
      await loadWindows();
    } catch (err) {
      setDetail(err?.message || 'Gagal memulihkan jendela.');
    }
  };

  const handleRestartWithCdp = useCallback(async () => {
    if (!selectedHwnd || !selectedWindow?.isElectron || restartBusy) return;
    const portNum = Math.max(1, Math.min(65535, Number(cdpPort) || 9333));
    setRestartBusy(true);
    setRestartNote('');
    setDetail('');
    try {
      const resp = await fetch(gatewayUrl('/api/app/restart-cdp'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ hwnd: selectedHwnd, port: portNum }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || `Gagal me-restart aplikasi (HTTP ${resp.status}).`);
      const data = await resp.json();
      setRestartNote(data.message || `Dijalankan ulang dengan --remote-debugging-port=${portNum}. Menghubungkan…`);
      setTimeout(async () => {
        await loadWindows();
        setReconnectKey(k => k + 1);
      }, 2200);
      setTimeout(() => {
        setReconnectKey(k => k + 1);
      }, 4500);
      // WebView2 apps such as Teams take longer to open their debugging port.
      if (selectedWindow.isWebview2) {
        setTimeout(() => setReconnectKey(k => k + 1), 12000);
      }
    } catch (err) {
      setRestartNote(err?.message || 'Gagal me-restart aplikasi dengan CDP.');
    } finally {
      setRestartBusy(false);
    }
  }, [cdpPort, loadWindows, restartBusy, selectedHwnd, selectedWindow]);

  const cdpSessionObj = useMemo(() => ({
    ...session,
    profile: {
      ...profile,
      protocol: 'chrome',
      host: '127.0.0.1',
      port: String(Number(cdpPort) || 9333),
      chromeBrowser: 'electron',
      zoom,
    },
  }), [cdpPort, profile, session, zoom]);

  const hasWrapSize = wrapSize.width >= 20 && wrapSize.height >= 20;
  const zoomed = hasWrapSize
    ? computeZoomedSize({
        viewportWidth: wrapSize.width,
        viewportHeight: wrapSize.height,
        contentWidth: frameSize.width,
        contentHeight: frameSize.height,
        scaleMode: 'fit',
        zoom,
      })
    : null;

  return (
    <section className="session app-session" style={{ display: visible ? 'flex' : 'none' }}>
      <div className="session-bar">
        <strong>
          {profile.name} <span className="proto-badge app">APP</span>
        </strong>
        <div className="session-controls">
          <select
            className="app-window-select"
            aria-label="Pilih aplikasi berjalan"
            value={selectedHwnd}
            onChange={e => {
              const nextHwnd = e.target.value;
              setSelectedHwnd(nextHwnd);
              const nextWin = windows.find(w => w.hwnd === nextHwnd);
              if (inputMode === 'cdp' && !nextWin?.isElectron) {
                setInputMode('compatible');
              }
            }}
            disabled={visibleWindows.length === 0}
          >
            {visibleWindows.length === 0 && (
              <option value="">{isCdpMode ? '(Tidak ada aplikasi Electron/WebView2)' : '(Tidak ada aplikasi)'}</option>
            )}
            {visibleWindows.map(w => (
              <option key={w.hwnd} value={w.hwnd}>
                {w.isElectron ? '⚡ ' : ''}{w.processName ? `[${w.processName}] ` : ''}{w.title}{w.isElectron ? ' [CDP · 2 Kursor]' : ''}{w.minimized ? ' (Minimized)' : ''}
              </option>
            ))}
          </select>
          <button type="button" onClick={loadWindows} disabled={refreshing} title="Muat ulang daftar aplikasi berjalan">
            <RefreshCw size={14} className={refreshing ? 'spin' : ''} />
          </button>
          <select
            className="app-mode-select"
            aria-label="Mode input aplikasi"
            value={inputMode}
            onChange={e => {
              const next = e.target.value;
              setInputMode(next);
              if (next === 'cdp') {
                const electronApps = windows.filter(w => w.isElectron);
                if (electronApps.length > 0 && !selectedWindow?.isElectron) {
                  setSelectedHwnd((electronApps.find(w => !w.minimized) || electronApps[0]).hwnd);
                }
              } else {
                sendInput({ type: 'setMode', mode: next });
              }
            }}
            title="Compatible: bekerja di semua aplikasi. Background: PostMessage Win32. CDP (2 Kursor): khusus aplikasi Electron dan WebView2."
          >
            <option value="compatible">Compatible (Semua App)</option>
            <option value="background">Background (Win32)</option>
            {(selectedWindow?.isElectron || isCdpMode || windows.some(w => w.isElectron)) && (
              <option value="cdp">⚡ CDP Background (2 Kursor)</option>
            )}
          </select>
          {isCdpMode && (
            <>
              <input
                type="number"
                min="1"
                max="65535"
                className="app-cdp-port-input"
                aria-label="Port CDP aplikasi Electron"
                title="Port remote debugging (--remote-debugging-port)"
                value={cdpPort}
                onChange={e => {
                  const nextPort = e.target.value;
                  setCdpPort(nextPort);
                  const procKey = String(selectedWindow?.processName || '').trim().toLowerCase();
                  if (procKey) portsByProcessRef.current[procKey] = nextPort;
                }}
              />
              {selectedWindow?.isElectron && (
                <button
                  type="button"
                  className="app-restart-cdp-btn"
                  onClick={handleRestartWithCdp}
                  disabled={restartBusy}
                  title={`Tutup dan jalankan ulang ${selectedWindow.processName || 'aplikasi'} dengan port debugging ${Number(cdpPort) || 9333}. Selama port terbuka, program lain di PC ini bisa mengendalikannya.`}
                >
                  <RotateCcw size={13} className={restartBusy ? 'spin' : ''} />
                  <span>{restartBusy ? 'Restarting…' : 'Restart CDP'}</span>
                </button>
              )}
            </>
          )}
          <ZoomControl
            zoom={zoom}
            onChange={(next) => {
              const normalized = normalizeZoom(next);
              setZoom(normalized);
              onZoomChange?.(profile.id, normalized);
            }}
          />
          <button
            type="button"
            className={'icon-btn' + (focusMode ? ' active' : '')}
            onClick={onToggleFocus}
            title={focusMode ? 'Keluar layar penuh' : 'Layar penuh'}
          >
            <Expand size={15} />
          </button>
        </div>
      </div>

      {isCdpMode ? (
        <div className="app-cdp-embed">
          {restartNote && (
            <div className="app-cdp-hint">
              <span>{restartNote}</span>
            </div>
          )}
          <ChromeCdpSession
            key={`${selectedHwnd}-${Number(cdpPort) || 9333}-${reconnectKey}`}
            session={cdpSessionObj}
            visible={visible}
            update={update}
            onZoomChange={onZoomChange}
            focusMode={focusMode}
            onToggleFocus={onToggleFocus}
            liteMode={liteMode}
            electronMode={true}
            electronAppName={selectedWindow?.processName || selectedWindow?.title || 'Electron App'}
            onRestartCdp={selectedWindow?.isElectron ? handleRestartWithCdp : null}
            restartBusy={restartBusy}
            reconnectKey={reconnectKey}
          />
        </div>
      ) : (
      <>
      {restartNote && (
        <div className="app-cdp-hint" role="status">
          <span>{restartNote}</span>
        </div>
      )}
      <div
        ref={wrapRef}
        className="app-canvas-wrap"
        tabIndex={0}
        onKeyDown={e => {
          if (status !== 'Terhubung') return;
          e.preventDefault();
          sendInput({
            type: 'keyDown',
            key: e.key,
            code: e.code,
            ctrl: e.ctrlKey,
            alt: e.altKey,
            shift: e.shiftKey,
            meta: e.metaKey,
          });
        }}
        onKeyUp={e => {
          if (status !== 'Terhubung') return;
          e.preventDefault();
          sendInput({
            type: 'keyUp',
            key: e.key,
            code: e.code,
            ctrl: e.ctrlKey,
            alt: e.altKey,
            shift: e.shiftKey,
            meta: e.metaKey,
          });
        }}
      >
        <canvas
          ref={canvasRef}
          className="app-canvas"
          style={{
            width: zoomed ? `${zoomed.width}px` : undefined,
            height: zoomed ? `${zoomed.height}px` : undefined,
            maxWidth: zoomed ? 'none' : '100%',
            maxHeight: zoomed ? 'none' : '100%',
            display: status === 'Terhubung' ? 'block' : 'none',
          }}
          onContextMenu={e => e.preventDefault()}
          onPointerDown={e => {
            pointerDownRef.current = true;
            wrapRef.current?.focus();
            e.currentTarget.setPointerCapture?.(e.pointerId);
            const { x, y } = normCoords(e);
            sendInput({ type: 'mouseDown', x, y, button: mouseButtonName(e.button) });
          }}
          onPointerMove={e => {
            if (inputMode === 'compatible' && noHoverCursorHijack && !pointerDownRef.current && e.buttons === 0) {
              return;
            }
            const { x, y } = normCoords(e);
            sendInput({ type: 'mouseMove', x, y });
          }}
          onPointerUp={e => {
            pointerDownRef.current = false;
            const { x, y } = normCoords(e);
            sendInput({ type: 'mouseUp', x, y, button: mouseButtonName(e.button) });
          }}
          onPointerCancel={() => {
            pointerDownRef.current = false;
          }}
          onWheel={e => {
            e.preventDefault();
            const { x, y } = normCoords(e);
            sendInput({ type: 'wheel', x, y, deltaX: e.deltaX, deltaY: e.deltaY });
          }}
        />

        {status !== 'Terhubung' && (
          <div className="session-message">
            <LayoutGrid size={30} />
            <h2>{status}</h2>
            <p>{detail || (selectedWindow ? `Menghubungkan ke ${selectedWindow.title}…` : 'Memilih aplikasi berjalan…')}</p>
            <div className="chrome-overlay-actions">
              {minimizedNotice && (
                <button type="button" className="primary" onClick={handleRestore}>
                  <RotateCcw size={15} /> Restore &amp; Hubungkan
                </button>
              )}
              <button type="button" onClick={loadWindows} disabled={refreshing}>
                <RefreshCw size={15} className={refreshing ? 'spin' : ''} /> Muat Ulang Aplikasi
              </button>
            </div>
          </div>
        )}
      </div>
      </>
      )}
    </section>
  );
}
