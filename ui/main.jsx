import React, { useEffect, useRef, useState } from 'react';
import { createRoot } from 'react-dom/client';
import { ArrowUpRight, Cable, Expand, Laptop, Monitor, Pencil, Plus, Search, Trash2, X } from 'lucide-react';
import './style.css';

const storageKey = 'rdpworkspace.profiles.v1';
const defaults = { name: '', host: '', port: '3389', username: '', domain: '', fingerprint: '', resolution: '1600x900' };
let remoteModules;

function readProfiles() {
  try {
    const stored = JSON.parse(localStorage.getItem(storageKey));
    return Array.isArray(stored) ? stored : [];
  } catch { return []; }
}

function destination(profile) {
  const host = profile.host.includes(':') && !profile.host.startsWith('[') ? '[' + profile.host + ']' : profile.host;
  return host + ':' + profile.port;
}

function RemoteSession({ session, visible, update }) {
  const surface = useRef(null);
  const interaction = useRef(null);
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
          return rdp.Backend;
        }).catch(error => { remoteModules = undefined; throw error; });
        const Backend = await remoteModules;
        if (cancelled) return;
        desktop = document.createElement('iron-remote-desktop');
        desktop.className = 'remote-desktop';
        desktop.scale = 'fit';
        desktop.flexcenter = 'true';
        desktop.module = Backend;
        desktop.addEventListener('ready', async ({ detail: event }) => {
          if (cancelled) return;
          const ui = event.irgUserInteraction;
          interaction.current = ui;
          try {
            const { profile } = session;
            const url = new URL('/gateway', location.href);
            url.protocol = 'ws:';
            if (profile.fingerprint) url.searchParams.set('fingerprint', profile.fingerprint);
            const [width, height] = profile.resolution.split('x').map(Number);
            const builder = ui.configBuilder()
              .withDestination(destination(profile)).withProxyAddress(url.href)
              .withAuthToken('local').withUsername(profile.username)
              .withPassword(session.password).withDesktopSize({ width, height });
            if (profile.domain) builder.withServerDomain(profile.domain);
            const connection = await ui.connect(builder.build());
            if (cancelled) { ui.shutdown(); return; }
            ui.setVisibility(true);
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

  return <section className="session" hidden={!visible}>
    <div className="session-bar">
      <div><strong>{session.profile.name}</strong><span>{destination(session.profile)}</span></div>
      <div className="actions">
        <button disabled={!live} onClick={() => interaction.current?.ctrlAltDel()}>Ctrl + Alt + Del</button>
        <button disabled={!live} onClick={() => surface.current.requestFullscreen().catch(error => setDetail(error.message))} aria-label="Layar penuh" title="Layar penuh"><Expand size={16}/></button>
      </div>
    </div>
    <div className="surface" ref={surface} hidden={!live}></div>
    {!live && <div className="session-message"><Cable size={28}/><h2>{status}</h2><p>{detail || 'Menunggu desktop RDP.'}</p></div>}
    {live && detail && <p className="form-error">{detail}</p>}
  </section>;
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

function ProfileForm({ profile, save, remove, close }) {
  const [form, setForm] = useState({ ...defaults, ...profile });
  const [error, setError] = useState('');
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [probe, setProbe] = useState(null);
  const request = useRef(null);

  useEffect(() => () => request.current?.abort(), []);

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
      const response = await fetch('/api/fingerprint', {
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
  return <Dialog title={profile?.id ? 'Edit koneksi' : 'Koneksi baru'} subtitle="Atur host Remote Desktop yang ingin dibuka." close={close}>
    <form onSubmit={event => {
      event.preventDefault();
      if (![form.name, form.host, form.username].every(value => value.trim()) || /[\s/\\?#@]/.test(form.host.trim())) {
        setError('Isi nama, host RDP, dan username dengan benar.');
        return;
      }
      save({ ...form, id: profile?.id || crypto.randomUUID(), host: form.host.trim(), name: form.name.trim(), username: form.username.trim(), domain: form.domain.trim(), fingerprint: form.fingerprint.replace(/[: ]/g, '').toLowerCase() });
    }}>
      <label>Nama koneksi<input required placeholder="PC kantor" autoFocus {...field('name')}/></label>
      <div className="fields host-fields"><label>Host atau IP<input required placeholder="192.168.1.20" {...field('host')}/></label>
        <label>Port<input required type="number" min="1" max="65535" {...field('port')}/></label></div>
      <div className="fields"><label>Username<input required placeholder="administrator" {...field('username')}/></label>
        <label>Domain <small>opsional</small><input placeholder="OFFICE" {...field('domain')}/></label></div>
      <label>Resolusi<select {...field('resolution')}><option value="1280x720">1280 × 720</option><option value="1600x900">1600 × 900</option><option value="1920x1080">1920 × 1080</option></select></label>
      <label>Fingerprint SHA-256 <small>opsional</small><input pattern="(?=(?:[: ]*[0-9a-fA-F]){64}[: ]*$)[0-9a-fA-F: ]+" title="64 digit heksadesimal, pemisah titik dua atau spasi diperbolehkan" placeholder="Untuk sertifikat self-signed" {...field('fingerprint')}/></label>
      {error && <p role="alert" className="form-error">{error}</p>}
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
      <footer>{profile?.id && <button type="button" className="danger" onClick={() => confirmDelete ? remove() : setConfirmDelete(true)}><Trash2 size={16}/> {confirmDelete ? 'Konfirmasi hapus' : 'Hapus'}</button>}<button type="button" onClick={close}>Batal</button><button type="submit" className="primary">Simpan koneksi</button></footer>
    </form>
  </Dialog>;
}

function ConnectForm({ profile, start, close }) {
  const [password, setPassword] = useState('');
  return <Dialog title={'Hubungkan ke ' + profile.name} subtitle={profile.username + ' · ' + destination(profile)} close={close}>
    <form onSubmit={event => { event.preventDefault(); start(profile, password); }}>
      <label>Password RDP<input type="password" autoComplete="off" required autoFocus value={password} onChange={event => setPassword(event.target.value)}/></label>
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
  const update = React.useCallback((id, status) => setStatuses(previous => ({ ...previous, [id]: status })), []);
  const filtered = profiles.filter(profile => [profile.name, profile.host, profile.username].some(value => value.toLowerCase().includes(query.trim().toLowerCase())));

  function persist(next) {
    try { localStorage.setItem(storageKey, JSON.stringify(next)); setStorageError(''); }
    catch { setStorageError('Penyimpanan browser tidak tersedia. Perubahan berlaku sampai halaman dimuat ulang.'); }
    setProfiles(next);
    setDialog(null);
  }

  function start(profile, password) {
    const id = crypto.randomUUID();
    setSessions(previous => [...previous, { id, profile, password }]);
    setSelected(id);
    setDialog(null);
  }

  function closeSession(id) {
    setSessions(previous => previous.filter(session => session.id !== id));
    setStatuses(previous => { const next = { ...previous }; delete next[id]; return next; });
    if (selected === id) setSelected(sessions.filter(session => session.id !== id).at(-1)?.id ?? null);
  }

  return <div className="layout">
    <header className="header"><div className="brand"><span className="logo"><Monitor size={21}/></span><span>RDP Workspace</span></div><span className="local"><i/> Lokal</span></header>
    <aside className="sidebar">
      <div className="side-title"><h2>Koneksi</h2><button className="icon-btn" aria-label="Koneksi baru" title="Koneksi baru" onClick={() => setDialog({ type: 'profile' })}><Plus size={19}/></button></div>
      <label className="search"><Search size={16}/><input aria-label="Cari koneksi" placeholder="Cari koneksi…" value={query} onChange={event => setQuery(event.target.value)}/></label>
      {storageError && <p role="alert" className="form-error">{storageError}</p>}
      <div className="profiles">{filtered.map(profile => <div className="profile" key={profile.id}>
        <button className="profile-open" onClick={() => setDialog({ type: 'connect', profile })} title={'Hubungkan ke ' + profile.name}>
          <Monitor size={17}/><span><strong>{profile.name}</strong><small>{destination(profile)}</small></span>
        </button>
        <button className="icon-btn edit" title="Edit koneksi" aria-label={'Edit ' + profile.name} onClick={() => setDialog({ type: 'profile', profile })}><Pencil size={14}/></button>
      </div>)}</div>
      {filtered.length === 0 && <p className="side-empty">{profiles.length ? 'Koneksi tidak ditemukan.' : 'Belum ada koneksi tersimpan.'}</p>}
      <div className="side-foot"><Cable size={15}/> Remote Desktop Protocol</div>
    </aside>
    <main className="workspace">
      <nav className="tabs" aria-label="Sesi RDP">
        <button className={selected === null ? 'active' : ''} onClick={() => setSelected(null)}><Laptop size={16}/> Workspace</button>
        {sessions.map(({ id, profile }) => <div className={'tab ' + (selected === id ? 'active' : '')} key={id}>
          <button onClick={() => setSelected(id)}><i className={statuses[id] === 'Terhubung' ? 'online' : ''}/>{profile.name}</button>
          <button className="tab-close" aria-label={'Tutup sesi ' + profile.name} onClick={() => closeSession(id)}><X size={15}/></button>
        </div>)}
      </nav>
      {selected === null && <div className="welcome">
        <div className="welcome-icon"><Monitor size={40} strokeWidth={1.4}/><span/></div>
        <h1>Remote Desktop</h1>
        <p>{profiles.length ? 'Pilih koneksi di sidebar untuk membuka sesi RDP.' : 'Tambahkan koneksi RDP untuk membuka desktop dari browser ini.'}</p>
        <button className="primary" onClick={() => setDialog({ type: 'profile' })}><Plus size={17}/> Koneksi baru</button>
      </div>}
      {sessions.map(session => <RemoteSession key={session.id} session={session} visible={selected === session.id} update={update}/>)}
    </main>
    {dialog?.type === 'profile' && <ProfileForm profile={dialog.profile} close={() => setDialog(null)} remove={() => persist(profiles.filter(profile => profile.id !== dialog.profile.id))} save={profile => persist(dialog.profile ? profiles.map(previous => previous.id === profile.id ? profile : previous) : [...profiles, profile])}/>}
    {dialog?.type === 'connect' && <ConnectForm profile={dialog.profile} start={start} close={() => setDialog(null)}/>}
  </div>;
}

createRoot(document.getElementById('root')).render(<App/>);
