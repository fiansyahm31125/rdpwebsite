import React, { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
import { isTauri } from '@tauri-apps/api/core';
import { ArrowUpRight, Cable, ChevronUp, Expand, Laptop, Monitor, Palette, PanelLeftClose, PanelLeftOpen, Pencil, Plus, Search, Trash2, X } from 'lucide-react';
import './style.css';
import { UpdateNotice } from './UpdateNotice';
import { WebModeControl } from './WebModeControl';
import { APPEARANCE_KEY, COLOR_MODES, STYLES, applyAppearance, getSystemMode, loadAppearance, resolveEffectiveMode, saveAppearance } from './themes';

const storageKey = 'rdpworkspace.profiles.v1';
const profilesMigratedKey = 'rdpworkspace.profiles.migrated.v1';
const defaults = { protocol: 'rdp', name: '', host: '', port: '3389', username: '', domain: '', fingerprint: '', resolution: 'auto', viewOnly: false, useSsh: false, sshPort: '22', sshUsername: '', sshFingerprint: '', savePassword: false, savedPassword: '', savedSshPassword: '' };
let remoteModules;

function gatewayUrl(path) {
  return new URL(path, window.__RDP_GATEWAY__ || location.href);
}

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

function protocolOf(profile) {
  return profile?.protocol === 'vnc' ? 'vnc' : 'rdp';
}

function destination(profile) {
  const host = profile.host.includes(':') && !profile.host.startsWith('[') ? '[' + profile.host + ']' : profile.host;
  return host + ':' + profile.port;
}

const RDP_SCALE_STEPS = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

function nearestScalePercent(dpr) {
  const target = Math.max(100, Math.min(500, Math.round((dpr || 1) * 100)));
  return RDP_SCALE_STEPS.reduce((best, step) =>
    Math.abs(step - target) < Math.abs(best - target) ? step : best, 100);
}

function computeAutoDesktop(element) {
  const rect = element?.getBoundingClientRect();
  const dpr = Math.min(window.devicePixelRatio || 1, 3);
  const cssW = rect && rect.width >= 200 ? rect.width : Math.max(800, window.innerWidth);
  const cssH = rect && rect.height >= 200 ? rect.height : Math.max(600, window.innerHeight - 100);
  const width = Math.max(320, Math.min(8192, Math.round(cssW * dpr) & ~1));
  const height = Math.max(240, Math.min(8192, Math.round(cssH * dpr) & ~1));
  return { width, height, scaleFactor: nearestScalePercent(dpr) };
}

function parseDesktopSize(resolution, element) {
  if (!resolution || resolution === 'auto') return computeAutoDesktop(element);
  const [rawW, rawH] = resolution.split('x').map(Number);
  if (Number.isFinite(rawW) && Number.isFinite(rawH) && rawW >= 320 && rawH >= 240) {
    return { width: Math.round(rawW) & ~1, height: Math.round(rawH) & ~1, scaleFactor: 100 };
  }
  return computeAutoDesktop(element);
}

function RdpSession({ session, visible, update }) {
  const surfaceWrap = useRef(null);
  const surface = useRef(null);
  const interaction = useRef(null);
  const lastSizeRef = useRef(null);
  const [scaleMode, setScaleMode] = useState(() => (!session.profile.resolution || session.profile.resolution === 'auto') ? 'auto' : 'fit');
  const scaleModeRef = useRef(scaleMode);
  scaleModeRef.current = scaleMode;
  const [activeSize, setActiveSize] = useState(null);
  const [status, setStatus] = useState('Menghubungkan');
  const [detail, setDetail] = useState('');
  const live = status === 'Terhubung';

  useEffect(() => {
    let cancelled = false;
    let desktop;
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
            colorDepth: rdp.colorDepth,
            desktopScaleFactor: rdp.desktopScaleFactor,
            displayControl: rdp.displayControl,
          };
        }).catch(error => { remoteModules = undefined; throw error; });
        const rdp = await remoteModules;
        if (cancelled) return;
        desktop = document.createElement('iron-remote-desktop');
        desktop.className = 'remote-desktop';
        desktop.scale = 'fit';
        desktop.flexcenter = 'true';
        desktop.module = rdp.Backend;
        desktop.addEventListener('ready', async ({ detail: event }) => {
          if (cancelled) return;
          const ui = event.irgUserInteraction;
          interaction.current = ui;
          try {
            const { profile } = session;
            const url = new URL('/gateway', window.__RDP_GATEWAY__ || location.href);
            url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:';
            if (profile.fingerprint) url.searchParams.set('fingerprint', profile.fingerprint);
            const initial = parseDesktopSize(profile.resolution, surface.current);
            lastSizeRef.current = initial;
            if (!cancelled) setActiveSize(initial);
            const builder = ui.configBuilder()
              .withDestination(destination(profile)).withProxyAddress(url.href)
              .withAuthToken('local').withUsername(profile.username)
              .withPassword(session.password)
              .withDesktopSize({ width: initial.width, height: initial.height })
              .withExtension(rdp.colorDepth(32))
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
      interaction.current?.shutdown();
      interaction.current = null;
      desktop?.remove();
    };
  }, [session, update]);

  useEffect(() => {
    if (!live || !visible || !interaction.current || !surface.current) return;
    let timer = null;
    let raf = null;

    const applyDisplay = () => {
      const ui = interaction.current;
      const el = surface.current;
      if (!ui || !el) return;
      if (scaleMode === 'auto') {
        const next = computeAutoDesktop(el);
        const prev = lastSizeRef.current;
        if (!prev || next.width !== prev.width || next.height !== prev.height || next.scaleFactor !== prev.scaleFactor) {
          lastSizeRef.current = next;
          setActiveSize(next);
          try {
            ui.resize(next.width, next.height, next.scaleFactor);
          } catch {}
        }
        ui.setScale(1);
      } else {
        ui.setScale(scaleMode === 'real' ? 3 : 1);
      }
    };

    applyDisplay();

    const scheduleResize = () => {
      if (scaleMode === 'auto') {
        clearTimeout(timer);
        timer = setTimeout(applyDisplay, 220);
      } else {
        cancelAnimationFrame(raf);
        raf = requestAnimationFrame(applyDisplay);
      }
    };

    const observer = new ResizeObserver(scheduleResize);
    observer.observe(surface.current);
    document.addEventListener('fullscreenchange', scheduleResize);
    return () => {
      clearTimeout(timer);
      cancelAnimationFrame(raf);
      observer.disconnect();
      document.removeEventListener('fullscreenchange', scheduleResize);
    };
  }, [live, visible, scaleMode]);

  return <section className="session" hidden={!visible}>
    <div className="session-bar">
      <div>
        <strong>{session.profile.name} <span className="proto-badge rdp">RDP</span></strong>
        <span>{destination(session.profile)}{activeSize ? ` · ${activeSize.width}×${activeSize.height}${activeSize.scaleFactor > 100 ? ` (${activeSize.scaleFactor}%)` : ''} · 32-bit` : ''}</span>
      </div>
      <div className="actions">
        <select className="session-select" aria-label="Mode tampilan RDP" disabled={!live} value={scaleMode} onChange={event => setScaleMode(event.target.value)}>
          <option value="auto">Auto HD</option>
          <option value="fit">Fit</option>
          <option value="real">1:1 Asli</option>
        </select>
        <button type="button" disabled={!live} onClick={() => interaction.current?.ctrlAltDel()}>Ctrl + Alt + Del</button>
        <button type="button" disabled={!live} onClick={() => surfaceWrap.current.requestFullscreen().catch(error => setDetail(error.message))} aria-label="Layar penuh" title="Layar penuh"><Expand size={16}/></button>
      </div>
    </div>
    <div className="surface-wrap" ref={surfaceWrap}>
      <div className="surface" ref={surface}></div>
      {!live && <div className="session-message overlay"><Cable size={28}/><h2>{status}</h2><p>{detail || 'Menunggu desktop RDP.'}</p></div>}
    </div>
    {live && detail && <p className="form-error">{detail}</p>}
  </section>;
}

function VncSession({ session, visible, update }) {
  const surfaceWrap = useRef(null);
  const surface = useRef(null);
  const rfbRef = useRef(null);
  const [status, setStatus] = useState('Menghubungkan');
  const [detail, setDetail] = useState('');
  const [desktopName, setDesktopName] = useState('');
  const [scaleMode, setScaleMode] = useState('fit');
  const live = status === 'Terhubung';

  useEffect(() => {
    if (visible && live) {
      rfbRef.current?.focus();
    }
  }, [visible, live]);

  useEffect(() => {
    if (!live || !rfbRef.current) return;
    rfbRef.current.scaleViewport = scaleMode === 'fit';
    rfbRef.current.clipViewport = scaleMode === 'real';
  }, [scaleMode, live]);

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
        rfbRef.current = rfb;
        rfb.scaleViewport = true;
        rfb.resizeSession = true;
        rfb.qualityLevel = 9;
        rfb.compressionLevel = 1;
        rfb.viewOnly = Boolean(profile.viewOnly);
        rfb.background = '#0a0d12';

        rfb.addEventListener('connect', () => {
          wasConnected = true;
          show('Terhubung');
          rfb.focus();
        });

        rfb.addEventListener('desktopname', (event) => {
          if (!cancelled && event.detail?.name) {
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
          if (event.detail?.text) {
            navigator.clipboard?.writeText(event.detail.text).catch(() => {});
          }
        });

        rfb.addEventListener('disconnect', (event) => {
          rfbRef.current = null;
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
      controller.abort();
      rfbRef.current = null;
      try { rfb?.disconnect(); } catch {}
    };
  }, [session, update]);

  return <section className="session" hidden={!visible}>
    <div className="session-bar">
      <div>
        <strong>{session.profile.name} <span className="proto-badge vnc">{session.profile.useSsh ? 'VNC+SSH' : 'VNC'}</span></strong>
        <span>{session.profile.useSsh ? `${session.profile.sshUsername}@${session.profile.host}:${session.profile.sshPort || 22} → :${session.profile.port}` : destination(session.profile)}{desktopName ? ' · ' + desktopName : ''}{session.profile.viewOnly ? ' · View-only' : ''}</span>
      </div>
      <div className="actions">
        <select className="session-select" aria-label="Mode tampilan VNC" disabled={!live} value={scaleMode} onChange={event => setScaleMode(event.target.value)}>
          <option value="fit">Auto Fit</option>
          <option value="real">1:1 Asli</option>
        </select>
        <button type="button" disabled={!live || session.profile.viewOnly} onClick={() => rfbRef.current?.sendCtrlAltDel()}>Ctrl + Alt + Del</button>
        <button type="button" disabled={!live} onClick={() => surfaceWrap.current.requestFullscreen().catch(error => setDetail(error.message))} aria-label="Layar penuh" title="Layar penuh"><Expand size={16}/></button>
      </div>
    </div>
    <div className="surface-wrap" ref={surfaceWrap}>
      <div className="vnc-surface" ref={surface}></div>
      {!live && <div className="session-message overlay"><Cable size={28}/><h2>{status}</h2><p>{detail || 'Menunggu desktop VNC.'}</p></div>}
    </div>
    {live && detail && <p className="form-error">{detail}</p>}
  </section>;
}

function RemoteSession({ session, visible, update }) {
  if (protocolOf(session.profile) === 'vnc') {
    return <VncSession session={session} visible={visible} update={update}/>;
  }
  return <RdpSession session={session} visible={visible} update={update}/>;
}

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
      <footer><button type="button" className="primary" onClick={close}>Selesai</button></footer>
    </div>
  </Dialog>;
}

function ProfileForm({ profile, save, remove, close }) {
  const [form, setForm] = useState({ ...defaults, ...profile, protocol: protocolOf(profile) });
  const [error, setError] = useState('');
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [probe, setProbe] = useState(null);
  const request = useRef(null);
  const isVnc = form.protocol === 'vnc';

  useEffect(() => () => request.current?.abort(), []);

  const switchProtocol = (nextProtocol) => {
    if (form.protocol === nextProtocol) return;
    request.current?.abort();
    setProbe(null);
    setError('');
    const currentPort = String(form.port || '').trim();
    const defaultPort = nextProtocol === 'vnc' ? '5900' : '3389';
    const otherDefault = nextProtocol === 'vnc' ? '3389' : '5900';
    const nextPort = !currentPort || currentPort === otherDefault ? defaultPort : currentPort;
    setForm(previous => ({ ...previous, protocol: nextProtocol, port: nextPort }));
  };

  const field = (key) => ({
    value: form[key],
    onChange: event => {
      const endpointChanged = key === 'host' || key === 'port';
      if (endpointChanged) {
        request.current?.abort();
        setProbe(null);
      }
      setForm({ ...form, ...(endpointChanged ? { fingerprint: '' } : {}), [key]: event.target.value });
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
  return <Dialog title={profile?.id ? 'Edit koneksi' : 'Koneksi baru'} subtitle="Atur host RDP atau VNC yang ingin dibuka." close={close}>
    <form onSubmit={event => {
      event.preventDefault();
      const host = form.host.trim();
      const name = form.name.trim();
      const username = form.username.trim();
      const sshUsername = form.sshUsername.trim();
      const sshPortNum = Number(form.sshPort || 22);
      if (!name || !host || /[\s/\\?#@]/.test(host) || (!isVnc && !username)) {
        setError(isVnc ? 'Isi nama dan host VNC dengan benar.' : 'Isi nama, host RDP, dan username dengan benar.');
        return;
      }
      if (isVnc && form.useSsh && (!sshUsername || !Number.isInteger(sshPortNum) || sshPortNum < 1 || sshPortNum > 65535)) {
        setError('Isi Username SSH dan Port SSH (1–65535) dengan benar.');
        return;
      }
      save({
        ...form,
        protocol: isVnc ? 'vnc' : 'rdp',
        id: profile?.id || crypto.randomUUID(),
        host,
        name,
        username,
        domain: isVnc ? '' : form.domain.trim(),
        fingerprint: isVnc ? '' : form.fingerprint.replace(/[: ]/g, '').toLowerCase(),
        resolutionPinned: true,
        viewOnly: isVnc ? Boolean(form.viewOnly) : false,
        useSsh: isVnc ? Boolean(form.useSsh) : false,
        sshPort: isVnc && form.useSsh ? String(sshPortNum) : '22',
        sshUsername: isVnc && form.useSsh ? sshUsername : '',
        sshFingerprint: isVnc && form.useSsh ? form.sshFingerprint.trim() : '',
        savePassword: Boolean(form.savePassword),
        savedPassword: form.savePassword ? (form.savedPassword || '') : '',
        savedSshPassword: form.savePassword && isVnc && form.useSsh ? (form.savedSshPassword || '') : '',
      });
    }}>
      <div className="protocol-switch" role="group" aria-label="Protokol koneksi">
        <button type="button" className={!isVnc ? 'active' : ''} aria-pressed={!isVnc} onClick={() => switchProtocol('rdp')}>RDP (Windows)</button>
        <button type="button" className={isVnc ? 'active' : ''} aria-pressed={isVnc} onClick={() => switchProtocol('vnc')}>VNC</button>
      </div>
      <label>Nama koneksi<input required placeholder={isVnc ? 'Server VNC' : 'PC kantor'} autoFocus {...field('name')}/></label>
      <div className="fields host-fields"><label>Host atau IP<input required placeholder="192.168.1.20" {...field('host')}/></label>
        <label>{isVnc && form.useSsh ? <>Port VNC <small>server</small></> : 'Port'}<input required type="number" min="1" max="65535" placeholder={isVnc ? '5900 / 5901' : '3389'} {...field('port')}/></label></div>
      {isVnc ? <>
        <label className="checkbox-field"><input type="checkbox" checked={Boolean(form.useSsh)} onChange={event => setForm({ ...form, useSsh: event.target.checked, sshPort: form.sshPort || '22' })}/><span>Lewat SSH Tunnel (tanpa PuTTY)</span></label>
        {form.useSsh && <div className="ssh-box">
          <div className="fields host-fields">
            <label>Username SSH<input required placeholder="root / ubuntu" {...field('sshUsername')}/></label>
            <label>Port SSH<input required type="number" min="1" max="65535" {...field('sshPort')}/></label>
          </div>
          <label>Fingerprint SSH <small>opsional</small><input placeholder="SHA256:... (kosongkan untuk otomatis)" {...field('sshFingerprint')}/></label>
        </div>}
        <label>Username VNC <small>opsional</small><input placeholder="opsional" {...field('username')}/></label>
        <label className="checkbox-field"><input type="checkbox" checked={Boolean(form.viewOnly)} onChange={event => setForm({ ...form, viewOnly: event.target.checked })}/><span>Mode lihat saja (View-only)</span></label>
      </> : <>
        <div className="fields"><label>Username<input required placeholder="administrator" {...field('username')}/></label>
          <label>Domain <small>opsional</small><input placeholder="OFFICE" {...field('domain')}/></label></div>
        <label>Resolusi<select {...field('resolution')}>
          <option value="auto">Otomatis · HD (sesuai layar)</option>
          <option value="1920x1080">1920 × 1080 (Full HD)</option>
          <option value="2560x1440">2560 × 1440 (2K QHD)</option>
          <option value="3840x2160">3840 × 2160 (4K UHD)</option>
          <option value="1600x900">1600 × 900 (HD+)</option>
          <option value="1280x720">1280 × 720 (HD)</option>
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
      <label className="checkbox-field">
        <input type="checkbox" checked={Boolean(form.savePassword)} onChange={event => {
          const checked = event.target.checked;
          setForm(previous => ({
            ...previous,
            savePassword: checked,
            ...(checked ? {} : { savedPassword: '', savedSshPassword: '' }),
          }));
        }}/>
        <span>Simpan password di perangkat ini <small>opsional</small></span>
      </label>
      {form.savePassword && <div className="ssh-box">
        {isVnc && form.useSsh ? <>
          <label>Password SSH <small>opsional</small><input type="password" autoComplete="off" placeholder="Biarkan kosong jika diisi saat konek" {...field('savedSshPassword')}/></label>
          <label>Password VNC <small>opsional</small><input type="password" autoComplete="off" placeholder="Opsional" {...field('savedPassword')}/></label>
        </> : isVnc ? (
          <label>Password VNC <small>opsional</small><input type="password" autoComplete="off" placeholder="Opsional" {...field('savedPassword')}/></label>
        ) : (
          <label>Password RDP <small>opsional</small><input type="password" autoComplete="off" placeholder="Biarkan kosong jika diisi saat konek" {...field('savedPassword')}/></label>
        )}
        <small>Password disimpan di penyimpanan lokal perangkat ini saja.</small>
      </div>}
      {error && <p role="alert" className="form-error">{error}</p>}
      <footer>{profile?.id && <button type="button" className="danger" onClick={() => confirmDelete ? remove() : setConfirmDelete(true)}><Trash2 size={16}/> {confirmDelete ? 'Konfirmasi hapus' : 'Hapus'}</button>}<button type="button" onClick={close}>Batal</button><button type="submit" className="primary">Simpan koneksi</button></footer>
    </form>
  </Dialog>;
}

function ConnectForm({ profile, start, close }) {
  const [password, setPassword] = useState(() => (profile.savePassword ? (profile.savedPassword || '') : ''));
  const [sshPassword, setSshPassword] = useState(() => (profile.savePassword ? (profile.savedSshPassword || '') : ''));
  const [remember, setRemember] = useState(() => Boolean(profile.savePassword));
  const isVnc = protocolOf(profile) === 'vnc';
  const viaSsh = isVnc && Boolean(profile.useSsh);
  const subtitle = viaSsh
    ? `SSH ${profile.sshUsername}@${profile.host}:${profile.sshPort || 22} → VNC :${profile.port}`
    : (profile.username ? profile.username + ' · ' : '') + (isVnc ? 'VNC · ' : '') + destination(profile);
  return <Dialog title={'Hubungkan ke ' + profile.name} subtitle={subtitle} close={close}>
    <form onSubmit={event => { event.preventDefault(); start(profile, password, sshPassword, remember); }}>
      {viaSsh && <label>
        Password SSH
        <input type="password" autoComplete="off" required autoFocus value={sshPassword} onChange={event => setSshPassword(event.target.value)}/>
      </label>}
      <label>
        {isVnc ? <>Password VNC <small>opsional jika tanpa password</small></> : 'Password RDP'}
        <input type="password" autoComplete="off" required={!isVnc} autoFocus={!viaSsh} value={password} onChange={event => setPassword(event.target.value)}/>
      </label>
      <label className="checkbox-field">
        <input type="checkbox" checked={remember} onChange={event => setRemember(event.target.checked)}/>
        <span>Simpan password di perangkat ini</span>
      </label>
      <footer><button type="button" onClick={close}>Batal</button><button type="submit" className="primary"><ArrowUpRight size={16}/> Hubungkan</button></footer>
    </form>
  </Dialog>;
}

function App() {
  const [profiles, setProfiles] = useState(readProfiles);
  const [sessions, setSessions] = useState([]);
  const [statuses, setStatuses] = useState({});
  const [selected, setSelected] = useState(null);
  const [query, setQuery] = useState('');
  const [dialog, setDialog] = useState(null);
  const [storageError, setStorageError] = useState('');
  const [sidebarHidden, setSidebarHidden] = useState(false);
  const [appearance, setAppearance] = useState(loadAppearance);
  const saveRevisionRef = useRef(0);
  const update = React.useCallback((id, status) => setStatuses(previous => ({ ...previous, [id]: status })), []);
  const filtered = profiles.filter(profile => [profile.name, profile.host, profile.username || '', profile.sshUsername || '', protocolOf(profile), profile.useSsh ? 'ssh' : ''].some(value => value.toLowerCase().includes(query.trim().toLowerCase())));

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
        setProfiles(resolved);
      } catch {}

      try {
        const remoteAppearance = await fetchSharedAppearance();
        if (!active) return;
        if (remoteAppearance && typeof remoteAppearance === 'object' && remoteAppearance.mode && remoteAppearance.style) {
          setAppearance((current) => (
            current.mode === remoteAppearance.mode && current.style === remoteAppearance.style
              ? current
              : { mode: remoteAppearance.mode, style: remoteAppearance.style }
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
      if (event.key === storageKey) setProfiles(readProfiles());
    };
    media?.addEventListener?.('change', onSchemeChange);
    window.addEventListener('storage', onStorage);
    return () => {
      media?.removeEventListener?.('change', onSchemeChange);
      window.removeEventListener('storage', onStorage);
    };
  }, [appearance]);

  function commitProfiles(next) {
    saveRevisionRef.current += 1;
    const cached = writeProfilesCache(next);
    try { localStorage.setItem(profilesMigratedKey, '1'); } catch {}
    setProfiles(next);
    saveSharedProfiles(next)
      .then(() => setStorageError(''))
      .catch(() => {
        if (!cached) {
          setStorageError('Penyimpanan lokal tidak tersedia. Perubahan berlaku sampai halaman dimuat ulang.');
        }
      });
  }

  function persist(next) {
    commitProfiles(next);
    setDialog(null);
  }

  function start(profile, password, sshPassword = '', remember = false) {
    let activeProfile = profile;
    const shouldUpdateSaved = remember || profile.savePassword || profile.savedPassword || profile.savedSshPassword;
    if (shouldUpdateSaved) {
      activeProfile = remember
        ? { ...profile, savePassword: true, savedPassword: password, savedSshPassword: profile.useSsh ? sshPassword : '' }
        : { ...profile, savePassword: false, savedPassword: '', savedSshPassword: '' };
      const nextProfiles = profiles.map(previous => previous.id === profile.id ? activeProfile : previous);
      commitProfiles(nextProfiles);
    }
    const id = crypto.randomUUID();
    setSessions(previous => [...previous, { id, profile: activeProfile, password, sshPassword }]);
    setSelected(id);
    setDialog(null);
  }

  function closeSession(id) {
    setSessions(previous => previous.filter(session => session.id !== id));
    setStatuses(previous => { const next = { ...previous }; delete next[id]; return next; });
    if (selected === id) setSelected(sessions.filter(session => session.id !== id).at(-1)?.id ?? null);
  }

  return <div className={'layout' + (sidebarHidden ? ' sidebar-hidden' : '')}>
    <header className="header">
      <div className="brand"><span className="logo"><Monitor size={21} aria-hidden="true"/></span><span>RDP Workspace</span></div>
      <div className="header-actions">
        <WebModeControl/>
        <button type="button" className="sidebar-toggle" onClick={() => setDialog({ type: 'appearance' })} title="Ubah tema tampilan">
          <Palette size={15} aria-hidden="true"/>
          <span>Tema</span>
        </button>
        <button type="button" className={'sidebar-toggle' + (sidebarHidden ? ' active' : '')} aria-expanded={!sidebarHidden} aria-controls="connections-sidebar" aria-label="Panel koneksi" title={sidebarHidden ? 'Tampilkan panel koneksi' : 'Sembunyikan panel koneksi'} onClick={() => setSidebarHidden(hidden => !hidden)}>
          {sidebarHidden ? <PanelLeftOpen size={16} aria-hidden="true"/> : <PanelLeftClose size={16} aria-hidden="true"/>}
          <span>Koneksi</span>
        </button>
        <span className="local" title="Hanya mendengarkan di antarmuka lokal (127.0.0.1)"><i/> {isTauri() ? 'Lokal' : 'Web · Lokal'}</span>
      </div>
    </header>
    <aside id="connections-sidebar" className="sidebar" hidden={sidebarHidden}>
      <div className="side-title">
        <h2>Koneksi</h2>
        <div className="side-actions">
          <button type="button" className="icon-btn" aria-label="Koneksi baru" title="Koneksi baru" onClick={() => setDialog({ type: 'profile' })}><Plus size={19} aria-hidden="true"/></button>
          <button type="button" className="icon-btn" aria-label="Sembunyikan panel koneksi" title="Sembunyikan panel koneksi" onClick={() => setSidebarHidden(true)}><ChevronUp size={18} className="hide-icon-narrow" aria-hidden="true"/><PanelLeftClose size={17} className="hide-icon-wide" aria-hidden="true"/></button>
        </div>
      </div>
      <label className="search"><Search size={16}/><input aria-label="Cari koneksi" placeholder="Cari koneksi…" value={query} onChange={event => setQuery(event.target.value)}/></label>
      {storageError && <p role="alert" className="form-error">{storageError}</p>}
      <div className="profiles">{filtered.map(profile => {
        const proto = protocolOf(profile);
        const badge = proto === 'vnc' && profile.useSsh ? 'VNC+SSH' : proto.toUpperCase();
        return <div className="profile" key={profile.id}>
          <button className="profile-open" onClick={() => setDialog({ type: 'connect', profile })} title={'Hubungkan ke ' + profile.name}>
            <Monitor size={17}/><span><strong>{profile.name} <span className={'proto-badge ' + proto}>{badge}</span></strong><small>{destination(profile)}</small></span>
          </button>
          <button className="icon-btn edit" title="Edit koneksi" aria-label={'Edit ' + profile.name} onClick={() => setDialog({ type: 'profile', profile })}><Pencil size={14}/></button>
        </div>;
      })}</div>
      {filtered.length === 0 && <p className="side-empty">{profiles.length ? 'Koneksi tidak ditemukan.' : 'Belum ada koneksi tersimpan.'}</p>}
      <div className="side-foot"><Cable size={15}/> RDP &amp; VNC</div>
    </aside>
    <main className="workspace">
      <nav className="tabs" aria-label="Sesi remote">
        <button className={selected === null ? 'active' : ''} onClick={() => setSelected(null)}><Laptop size={16}/> Workspace</button>
        {sessions.map(({ id, profile }) => <div className={'tab ' + (selected === id ? 'active' : '')} key={id}>
          <button onClick={() => setSelected(id)}><i className={statuses[id] === 'Terhubung' ? 'online' : ''}/>{profile.name}</button>
          <button className="tab-close" aria-label={'Tutup sesi ' + profile.name} onClick={() => closeSession(id)}><X size={15}/></button>
        </div>)}
      </nav>
      {selected === null && <div className="welcome">
        <div className="welcome-icon"><Monitor size={40} strokeWidth={1.4}/><span/></div>
        <h1>Remote Desktop</h1>
        <p>{profiles.length ? 'Pilih koneksi di sidebar untuk membuka sesi RDP atau VNC.' : 'Tambahkan koneksi RDP atau VNC untuk membuka desktop dari aplikasi ini.'}</p>
        <button className="primary" onClick={() => setDialog({ type: 'profile' })}><Plus size={17}/> Koneksi baru</button>
      </div>}
      {sessions.map(session => <RemoteSession key={session.id} session={session} visible={selected === session.id} update={update}/>)}
    </main>
    {dialog?.type === 'profile' && <ProfileForm profile={dialog.profile} close={() => setDialog(null)} remove={() => persist(profiles.filter(profile => profile.id !== dialog.profile.id))} save={profile => persist(dialog.profile ? profiles.map(previous => previous.id === profile.id ? profile : previous) : [...profiles, profile])}/>}
    {dialog?.type === 'connect' && <ConnectForm profile={dialog.profile} start={start} close={() => setDialog(null)}/>}
    {dialog?.type === 'appearance' && <AppearanceDialog appearance={appearance} setAppearance={updateAppearance} close={() => setDialog(null)}/>}
    <UpdateNotice/>
  </div>;
}

applyAppearance(loadAppearance());
createRoot(document.getElementById('root')).render(<App/>);
