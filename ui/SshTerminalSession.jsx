import React, { useEffect, useRef, useState } from 'react';
import { Terminal } from '@xterm/xterm';
import { FitAddon } from '@xterm/addon-fit';
import '@xterm/xterm/css/xterm.css';
import {
  ClipboardCopy,
  ClipboardPaste,
  Eraser,
  Expand,
  Keyboard,
  Maximize2,
  Minimize2,
  Minus,
  Plus,
  RefreshCw,
  Terminal as TerminalIcon,
} from 'lucide-react';
import { destination } from './protocols';
import { offerRemote } from './mcpBridge';
import { isPasswordPrompt } from './mcpInput';

const MOBILE_SHORTCUT_KEYS = [
  { label: 'Esc', seq: '\x1b', title: 'Escape' },
  { label: 'Tab', seq: '\t', title: 'Tab' },
  { label: 'Ctrl+C', seq: '\x03', title: 'Interrupt (Ctrl+C)' },
  { label: 'Ctrl+D', seq: '\x04', title: 'EOF / Keluar (Ctrl+D)' },
  { label: 'Ctrl+Z', seq: '\x1a', title: 'Suspend (Ctrl+Z)' },
  { label: 'Ctrl+L', seq: '\x0c', title: 'Clear (Ctrl+L)' },
  { label: '↑', seq: '\x1b[A', title: 'Panah Atas' },
  { label: '↓', seq: '\x1b[B', title: 'Panah Bawah' },
  { label: '←', seq: '\x1b[D', title: 'Panah Kiri' },
  { label: '→', seq: '\x1b[C', title: 'Panah Kanan' },
  { label: '|', seq: '|', title: 'Pipe' },
  { label: '/', seq: '/', title: 'Slash' },
  { label: '~', seq: '~', title: 'Tilde' },
];

function gatewayUrl(path) {
  return new URL(path, window.__RDP_GATEWAY__ || location.href);
}

function readTerminalTheme() {
  const styles = getComputedStyle(document.documentElement);
  const val = (name, fallback) => styles.getPropertyValue(name).trim() || fallback;
  const bg = val('--ui-canvas', '#11151d');
  const fg = val('--ui-ink', '#e4eaf5');
  const accent = val('--ui-accent', '#88aaff');
  const green = val('--ui-green', '#60d6a0');
  const danger = val('--ui-danger', '#ffa5ae');
  const muted = val('--ui-muted', '#9baabe');
  const elevated = val('--ui-elevated', '#242d3c');
  return {
    background: bg,
    foreground: fg,
    cursor: accent,
    cursorAccent: bg,
    selectionBackground: elevated,
    black: bg,
    red: danger,
    green,
    yellow: '#e5c07b',
    blue: accent,
    magenta: '#c678dd',
    cyan: '#56b6c2',
    white: fg,
    brightBlack: muted,
    brightRed: danger,
    brightGreen: green,
    brightYellow: '#f0d18a',
    brightBlue: accent,
    brightMagenta: '#d89ce8',
    brightCyan: '#6ecbd6',
    brightWhite: fg,
  };
}

export function SshTerminalSession({ session, visible, update, focusMode, onToggleFocus, liteMode = false }) {
  const wrapRef = useRef(null);
  const hostRef = useRef(null);
  const termRef = useRef(null);
  const fitRef = useRef(null);
  const wsRef = useRef(null);
  const liteModeRef = useRef(liteMode);
  liteModeRef.current = liteMode;
  const [status, setStatus] = useState('Menghubungkan');
  const [detail, setDetail] = useState('');
  const [fontSize, setFontSize] = useState(() => Number(session.profile.terminalFontSize) || 14);
  const [showMobileKeys, setShowMobileKeys] = useState(() => Boolean(window.__RDP_MOBILE__) || (typeof window !== 'undefined' && window.innerWidth < 768));
  const [dims, setDims] = useState(null);
  const [reconnectTick, setReconnectTick] = useState(0);
  const [banner, setBanner] = useState('');
  const bannerTimerRef = useRef(null);
  const live = status === 'Terhubung';

  const flashBanner = React.useCallback((text) => {
    clearTimeout(bannerTimerRef.current);
    setBanner(text);
    bannerTimerRef.current = setTimeout(() => setBanner(''), 2400);
  }, []);

  // MCP: the agent calls these functions on the already-connected terminal; the SSH settings
  // (host, username, password) never leave this component.
  const readTerminalText = React.useCallback((maxLines) => {
    const term = termRef.current;
    if (!term) return '';
    const buffer = term.buffer.active;
    const lines = [];
    for (let index = 0; index < buffer.length; index += 1) {
      lines.push(buffer.getLine(index)?.translateX(true) ?? '');
    }
    while (lines.length && !lines.at(-1)) lines.pop();
    return lines.slice(-maxLines).join('\n');
  }, []);

  useEffect(() => {
    if (!live) return undefined;
    return offerRemote(session.id, {
      async secret(text, { enter }) {
        const ws = wsRef.current;
        if (!ws || ws.readyState !== WebSocket.OPEN) throw new Error('Terminal SSH belum terhubung.');
        // Anywhere but at a password prompt the terminal would show it.
        if (!isPasswordPrompt(readTerminalText(20))) {
          throw new Error('Terminal tidak sedang meminta sandi. Jalankan dulu perintah yang memintanya, misalnya sudo.');
        }
        ws.send(JSON.stringify({ type: 'input', data: text + (enter ? '\r' : '') }));
      },
      async call(fn, args) {
        const ws = wsRef.current;
        const sendInput = (data) => {
          if (!ws || ws.readyState !== WebSocket.OPEN) throw new Error('Terminal SSH belum terhubung.');
          ws.send(JSON.stringify({ type: 'input', data }));
        };
        if (fn === 'ssh.write') {
          const text = String(args.text || '');
          if (!text) throw new Error('text wajib diisi.');
          if (text.length > 5000) throw new Error('text melebihi 5000 karakter.');
          sendInput(text + (args.enter === false ? '' : '\r'));
          return { ok: true };
        }
        if (fn === 'ssh.read') {
          const lines = Math.min(500, Math.max(1, Number(args.lines) || 100));
          return { text: readTerminalText(lines) };
        }
        if (fn === 'ssh.exec') {
          const command = String(args.command || '').trim();
          if (!command) throw new Error('command wajib diisi.');
          if (command.length > 1000) throw new Error('command terlalu panjang.');
          const waitMs = Math.min(10000, Math.max(100, Number(args.waitMs) || 1500));
          const before = readTerminalText(5000).split('\n').length;
          sendInput(`${command}\r`);
          await new Promise(resolve => setTimeout(resolve, waitMs));
          const after = readTerminalText(5000).split('\n');
          const delta = after.slice(before);
          return { command, text: (delta.some(line => line.trim()) ? delta : after.slice(-100)).join('\n') };
        }
        if (fn === 'ssh.clear') {
          termRef.current?.clear();
          return { ok: true };
        }
        throw new Error(`Fungsi "${fn}" tidak dikenal untuk terminal SSH.`);
      },
    });
  }, [live, session.id, readTerminalText]);

  const sendShortcutKey = React.useCallback((seq) => {
    const ws = wsRef.current;
    if (ws && ws.readyState === WebSocket.OPEN && seq) {
      ws.send(JSON.stringify({ type: 'input', data: seq }));
      termRef.current?.focus();
    }
  }, []);

  const copySelection = React.useCallback(async () => {
    const sel = termRef.current?.getSelection();
    if (!sel) {
      flashBanner('Sorot teks di terminal terlebih dahulu untuk menyalin.');
      return;
    }
    try {
      await navigator.clipboard?.writeText(sel);
      flashBanner('Teks terminal disalin ke clipboard.');
    } catch {
      flashBanner('Gagal menyalin teks ke clipboard browser.');
    }
  }, [flashBanner]);

  const pasteToTerminal = React.useCallback(async () => {
    const ws = wsRef.current;
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
    try {
      let text = '';
      const clipResp = await fetch(gatewayUrl('/api/clipboard/local'), { cache: 'no-store' }).catch(() => null);
      if (clipResp?.ok) {
        const data = await clipResp.json();
        if (data?.kind === 'text' && typeof data.text === 'string') {
          text = data.text;
        }
      }
      if (!text && navigator.clipboard?.readText) {
        text = await navigator.clipboard.readText();
      }
      if (text) {
        ws.send(JSON.stringify({ type: 'input', data: text }));
        termRef.current?.focus();
      }
    } catch {
      flashBanner('Tidak dapat membaca clipboard.');
    }
  }, [flashBanner]);

  useEffect(() => {
    let cancelled = false;
    const controller = new AbortController();

    const show = (next, message = '') => {
      if (cancelled) return;
      setStatus(next);
      setDetail(message);
      update(session.id, next);
    };

    const term = new Terminal({
      cursorBlink: !liteModeRef.current,
      fontFamily: 'var(--font-mono)',
      fontSize,
      scrollback: liteModeRef.current ? 1000 : 5000,
      theme: readTerminalTheme(),
      allowProposedApi: false,
    });
    const fitAddon = new FitAddon();
    term.loadAddon(fitAddon);
    termRef.current = term;
    fitRef.current = fitAddon;

    if (hostRef.current) {
      hostRef.current.innerHTML = '';
      term.open(hostRef.current);
      try {
        fitAddon.fit();
      } catch {}
    }

    const sendResize = (cols, rows) => {
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN && cols > 0 && rows > 0) {
        ws.send(JSON.stringify({ type: 'resize', cols, rows }));
      }
      setDims({ cols, rows });
    };

    term.attachCustomKeyEventHandler((event) => {
      if (event.type !== 'keydown') return true;
      const mod = event.ctrlKey || event.metaKey;
      if (mod && event.shiftKey && !event.altKey) {
        const key = String(event.key || '').toLowerCase();
        if (key === 'c') {
          event.preventDefault();
          copySelection();
          return false;
        }
        if (key === 'v') {
          event.preventDefault();
          pasteToTerminal();
          return false;
        }
      }
      return true;
    });

    const dataDispose = term.onData((data) => {
      const ws = wsRef.current;
      if (ws && ws.readyState === WebSocket.OPEN) {
        ws.send(JSON.stringify({ type: 'input', data }));
      }
    });

    const resizeDispose = term.onResize(({ cols, rows }) => {
      sendResize(cols, rows);
    });

    async function connect() {
      show('Menghubungkan', `Menghubungi SSH ${session.profile.username}@${destination(session.profile)}…`);
      try {
        try {
          fitAddon.fit();
        } catch {}
        const initialCols = Math.max(20, term.cols || 80);
        const initialRows = Math.max(8, term.rows || 24);
        setDims({ cols: initialCols, rows: initialRows });

        const response = await fetch(gatewayUrl('/api/ssh/terminal/connect'), {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            host: session.profile.host,
            port: Number(session.profile.port || 22),
            username: session.profile.username || '',
            password: session.password || '',
            privateKey: session.privateKey || session.profile.privateKey || '',
            fingerprint: session.profile.sshFingerprint || session.profile.fingerprint || '',
            cols: initialCols,
            rows: initialRows,
          }),
          signal: controller.signal,
        });
        if (!response.ok) {
          const msg = (await response.text()).trim() || 'Gagal membuka sesi SSH Terminal.';
          show('Gagal terhubung', msg);
          return;
        }
        const { token } = await response.json();
        if (cancelled) return;

        const wsUrl = gatewayUrl('/api/ssh/terminal');
        wsUrl.protocol = wsUrl.protocol === 'https:' ? 'wss:' : 'ws:';
        wsUrl.searchParams.set('token', token);

        const ws = new WebSocket(wsUrl.href);
        ws.binaryType = 'arraybuffer';
        wsRef.current = ws;

        ws.onopen = () => {
          if (cancelled) {
            ws.close();
            return;
          }
          show('Terhubung');
          try {
            fitAddon.fit();
            sendResize(term.cols, term.rows);
          } catch {}
          term.focus();
        };

        ws.onmessage = (event) => {
          if (cancelled) return;
          if (event.data instanceof ArrayBuffer) {
            term.write(new Uint8Array(event.data));
          } else if (typeof event.data === 'string') {
            try {
              const msg = JSON.parse(event.data);
              if (msg?.type === 'exit') {
                term.writeln(`\r\n\x1b[90m[Sesi shell selesai dengan kode ${msg.code ?? 0}]\x1b[0m`);
              }
            } catch {
              term.write(event.data);
            }
          }
        };

        ws.onclose = (event) => {
          if (wsRef.current === ws) wsRef.current = null;
          if (cancelled) return;
          if (event.code === 1000) {
            show('Terputus', event.reason || 'Sesi SSH berakhir.');
          } else {
            show('Terputus', event.reason || 'Koneksi terminal SSH ditutup.');
          }
        };

        ws.onerror = () => {
          if (cancelled) return;
          show('Gagal terhubung', 'Koneksi WebSocket terminal SSH terputus.');
        };
      } catch (error) {
        if (cancelled || error?.name === 'AbortError') return;
        show('Gagal terhubung', String(error?.message || error));
      }
    }

    connect();

    return () => {
      cancelled = true;
      clearTimeout(bannerTimerRef.current);
      controller.abort();
      dataDispose.dispose();
      resizeDispose.dispose();
      const ws = wsRef.current;
      wsRef.current = null;
      try { ws?.close(); } catch {}
      termRef.current = null;
      fitRef.current = null;
      term.dispose();
    };
  }, [session, reconnectTick, update, copySelection, pasteToTerminal]);

  useEffect(() => {
    const term = termRef.current;
    const fit = fitRef.current;
    if (!term || !fit) return;
    term.options.fontSize = fontSize;
    if (visible) {
      requestAnimationFrame(() => {
        try {
          fit.fit();
          const ws = wsRef.current;
          if (ws && ws.readyState === WebSocket.OPEN) {
            ws.send(JSON.stringify({ type: 'resize', cols: term.cols, rows: term.rows }));
          }
          setDims({ cols: term.cols, rows: term.rows });
        } catch {}
      });
    }
  }, [fontSize, visible]);

  useEffect(() => {
    const term = termRef.current;
    if (!term) return;
    term.options.cursorBlink = !liteMode;
    term.options.scrollback = liteMode ? 1000 : 5000;
  }, [liteMode]);

  useEffect(() => {
    if (!visible || !hostRef.current || !fitRef.current || !termRef.current) return;
    let raf = null;
    const syncFit = () => {
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(() => {
        try {
          fitRef.current?.fit();
          const term = termRef.current;
          const ws = wsRef.current;
          if (term && ws && ws.readyState === WebSocket.OPEN) {
            ws.send(JSON.stringify({ type: 'resize', cols: term.cols, rows: term.rows }));
          }
          if (term) setDims({ cols: term.cols, rows: term.rows });
        } catch {}
      });
    };
    syncFit();
    termRef.current.focus();
    const observer = new ResizeObserver(syncFit);
    observer.observe(hostRef.current);
    return () => {
      cancelAnimationFrame(raf);
      observer.disconnect();
    };
  }, [visible, live]);

  useEffect(() => {
    const observer = new MutationObserver(() => {
      if (termRef.current) {
        termRef.current.options.theme = readTerminalTheme();
      }
    });
    observer.observe(document.documentElement, {
      attributes: true,
      attributeFilter: ['data-mode', 'data-style'],
    });
    return () => observer.disconnect();
  }, []);

  const subtitle = `${session.profile.username}@${destination(session.profile)}${dims ? ` · ${dims.cols}×${dims.rows}` : ''}`;

  return <section className="session" hidden={!visible}>
    <div className="session-bar">
      <div className="session-meta" title={subtitle}>
        <strong>{session.profile.name} <span className="proto-badge ssh">SSH</span></strong>
        <span>{subtitle}</span>
      </div>
      <div className="actions">
        <div className="zoom-control" role="group" aria-label="Ukuran font terminal">
          <button type="button" className="zoom-btn" onClick={() => setFontSize(s => Math.max(10, s - 1))} aria-label="Perkecil font terminal" title="Perkecil font">
            <Minus size={14}/>
          </button>
          <span className="terminal-font-label">{fontSize}px</span>
          <button type="button" className="zoom-btn" onClick={() => setFontSize(s => Math.min(26, s + 1))} aria-label="Perbesar font terminal" title="Perbesar font">
            <Plus size={14}/>
          </button>
        </div>
        <button type="button" disabled={!live} onClick={copySelection} title="Salin teks terpilih (Ctrl+Shift+C)">
          <ClipboardCopy size={15}/> <span>Salin</span>
        </button>
        <button type="button" disabled={!live} onClick={pasteToTerminal} title="Tempel dari clipboard (Ctrl+Shift+V)">
          <ClipboardPaste size={15}/> <span>Tempel</span>
        </button>
        <button type="button" disabled={!live} onClick={() => { termRef.current?.clear(); termRef.current?.focus(); }} title="Bersihkan layar terminal">
          <Eraser size={15}/> <span>Bersihkan</span>
        </button>
        <button type="button" className={showMobileKeys ? 'active-btn' : ''} onClick={() => setShowMobileKeys(v => !v)} aria-pressed={showMobileKeys} title="Tampilkan bar tombol pintasan (Esc, Tab, Ctrl, Panah)">
          <Keyboard size={15}/> <span>Keys</span>
        </button>
        {!live && (
          <button type="button" className="primary" onClick={() => setReconnectTick(t => t + 1)}>
            <RefreshCw size={15}/> <span>Hubungkan ulang</span>
          </button>
        )}
        <button type="button" className={focusMode ? 'active-btn' : ''} onClick={onToggleFocus} aria-pressed={focusMode} aria-label={focusMode ? 'Keluar mode fokus' : 'Mode fokus penuh'} title={focusMode ? 'Tampilkan header dan tab' : 'Mode fokus'}>
          {focusMode ? <Minimize2 size={15}/> : <Maximize2 size={15}/>}
        </button>
        <button type="button" disabled={!live} onClick={() => wrapRef.current?.requestFullscreen().catch(err => setDetail(err.message))} aria-label="Layar penuh" title="Layar penuh">
          <Expand size={16}/>
        </button>
      </div>
    </div>
    {banner && (
      <div className="transfer-bar done" role="status">
        <span>{banner}</span>
      </div>
    )}
    {showMobileKeys && (
      <div className="ssh-mobile-keys" role="toolbar" aria-label="Pintasan keyboard SSH">
        {MOBILE_SHORTCUT_KEYS.map(item => (
          <button
            key={item.label}
            type="button"
            disabled={!live}
            title={item.title}
            onClick={() => sendShortcutKey(item.seq)}
          >
            {item.label}
          </button>
        ))}
      </div>
    )}
    <div className="surface-wrap ssh-terminal-wrap" ref={wrapRef}>
      <div className="ssh-terminal-host" ref={hostRef} onClick={() => termRef.current?.focus()}/>
      {!live && status !== 'Terputus' && (
        <div className="session-message overlay">
          <TerminalIcon size={28}/>
          <h2>{status}</h2>
          <p>{detail || 'Membuka terminal SSH…'}</p>
          {status === 'Gagal terhubung' && (
            <button type="button" className="primary" onClick={() => setReconnectTick(t => t + 1)}>
              <RefreshCw size={15}/> Coba lagi
            </button>
          )}
        </div>
      )}
    </div>
    {status === 'Terputus' && (
      <div className="transfer-bar error" role="status">
        <span>{detail || 'Koneksi terminal SSH berakhir.'}</span>
        <div className="transfer-bar-actions">
          <button type="button" className="primary" onClick={() => setReconnectTick(t => t + 1)}>
            <RefreshCw size={13}/> Hubungkan ulang
          </button>
        </div>
      </div>
    )}
  </section>;
}
