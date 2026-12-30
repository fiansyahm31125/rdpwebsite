import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { ArrowLeft, Bot, Check, Copy, ExternalLink, Eye, EyeOff, Folder, KeyRound, Lock, Pencil, Plus, RefreshCw, ScrollText, Search, Settings, Star, Trash2, X } from 'lucide-react';
import { isTauri } from '@tauri-apps/api/core';
import { filterEntries, generatePassword, siteUrl } from './passwords';

// Matches DEFAULT_MASTER in src/vault.rs.
const DEFAULT_MASTER = 'shellcrab123';
const REVEAL_MS = 30_000;
const LOCK_CHOICES = [[1, '1 menit'], [5, '5 menit'], [15, '15 menit'], [60, '1 jam'], [240, '4 jam'], [0, 'Tidak pernah']];
const LOG_LABELS = { reset: 'Reset', fail: 'Gagal', master: 'Sandi utama', unlock: 'Dibuka', lock: 'Dikunci', ai: 'AI', use: 'Dipakai', entry: 'Isi' };
const PASSWORD_COPIED = 'Sandi disalin. Clipboard dikosongkan dalam 30 detik.';
const EMPTY = { id: '', name: '', username: '', password: '', uri: '', notes: '', folder: '', favorite: false, aiAllowed: true };

// Kept in memory only: a window has to supply the master password again after a reload.
let token = '';

class LockedError extends Error {}

async function request(endpoint, action, body = {}) {
  const response = await fetch(endpoint, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ token, action, ...body }),
  });
  if (response.status === 423) throw new LockedError('Brankas terkunci.');
  if (!response.ok) throw new Error((await response.text()).trim() || 'Brankas tidak dapat diakses.');
  return response.json();
}

export function VaultButton({ onOpen }) {
  return <button type="button" className="sidebar-toggle" onClick={onOpen} title="Brankas sandi">
    <KeyRound size={15} aria-hidden="true"/>
    <span>Sandi</span>
  </button>;
}

function PasswordInput({ label, value, onChange, hint, ...rest }) {
  const [shown, setShown] = useState(false);
  return <label>{label}
    <span className="vault-secret">
      <input type={shown ? 'text' : 'password'} value={value} onChange={event => onChange(event.target.value)} autoComplete="off" spellCheck="false" {...rest}/>
      <button type="button" className="icon-btn" onClick={() => setShown(now => !now)} aria-label={shown ? 'Sembunyikan yang diketik' : 'Lihat yang diketik'}>{shown ? <EyeOff size={15}/> : <Eye size={15}/>}</button>
    </span>
    {hint && <small>{hint}</small>}
  </label>;
}

function NewMaster({ button, busy, submit, children }) {
  const [next, setNext] = useState('');
  const [again, setAgain] = useState('');
  const mismatch = again !== '' && next !== again;
  return <form onSubmit={(event) => { event.preventDefault(); if (!mismatch) submit(next).then(() => { setNext(''); setAgain(''); }, () => {}); }}>
    {children}
    <PasswordInput label="Sandi utama baru" value={next} onChange={setNext} required minLength={8} hint="Minimal 8 karakter."/>
    <PasswordInput label="Ulangi sandi utama baru" value={again} onChange={setAgain} required/>
    {mismatch && <p className="form-error">Kedua sandi belum sama.</p>}
    <button className="primary" disabled={busy || mismatch || !next || !again}>{button}</button>
  </form>;
}

function ResetMaster({ busy, submit }) {
  const [typed, setTyped] = useState('');
  return <form onSubmit={(event) => { event.preventDefault(); submit().then(() => setTyped(''), () => {}); }}>
    <p className="appearance-hint">Sandi utama kembali ke <code>{DEFAULT_MASTER}</code>. Isi brankas tetap ada, dan reset ini dicatat di log.</p>
    <label>Ketik RESET untuk melanjutkan<input value={typed} onChange={event => setTyped(event.target.value)} autoComplete="off"/></label>
    <button className="vault-danger" disabled={busy || typed.trim().toUpperCase() !== 'RESET'}>Reset ke sandi default</button>
  </form>;
}

function LogView({ call }) {
  const [lines, setLines] = useState(null);
  const [error, setError] = useState('');
  useEffect(() => {
    let active = true;
    call('log').then(next => { if (active) setLines(next.reverse()); }, failure => { if (active) setError(failure.message); });
    return () => { active = false; };
  }, [call]);
  if (error) return <p role="alert" className="form-error">{error}</p>;
  if (!lines) return <p className="appearance-hint">Memuat log…</p>;
  if (!lines.length) return <p className="appearance-hint">Belum ada catatan.</p>;
  return <ol className="vault-log">
    {lines.map((line, index) => <li key={lines.length - index}>
      <time dateTime={new Date(line.time * 1000).toISOString()}>{new Date(line.time * 1000).toLocaleString('id-ID', { dateStyle: 'medium', timeStyle: 'medium' })}</time>
      <b className={`vault-kind ${line.kind}`}>{LOG_LABELS[line.kind] || line.kind}</b>
      <span>{line.text}</span>
    </li>)}
  </ol>;
}

function CopyButton({ label, copy }) {
  const [copied, setCopied] = useState(false);
  return <button type="button" className="icon-btn" aria-label={label} title={label} onClick={() => copy().then(() => {
    setCopied(true);
    setTimeout(() => setCopied(false), 1500);
  }, () => {})}>{copied ? <Check size={15}/> : <Copy size={15}/>}</button>;
}

// A popover sits in the top layer, so the scrolling list does not clip it and Escape closes it before the dialog.
function CopyMenu({ entry, act }) {
  const [copied, setCopied] = useState(false);
  const button = useRef(null);
  const menu = useRef(null);
  const menuId = `vault-copy-${entry.id}`;
  useEffect(() => {
    const popover = menu.current;
    const hide = () => popover.hidePopover();
    const place = (event) => {
      if (event.newState !== 'open') {
        window.removeEventListener('scroll', hide, true);
        window.removeEventListener('resize', hide);
        return;
      }
      const box = button.current.getBoundingClientRect();
      const above = window.innerHeight - box.bottom < 110;
      popover.style.right = `${Math.max(8, document.documentElement.clientWidth - box.right)}px`;
      popover.style.top = above ? 'auto' : `${box.bottom + 4}px`;
      popover.style.bottom = above ? `${window.innerHeight - box.top + 4}px` : 'auto';
      window.addEventListener('scroll', hide, true);
      window.addEventListener('resize', hide);
    };
    popover.addEventListener('beforetoggle', place);
    return () => {
      popover.removeEventListener('beforetoggle', place);
      window.removeEventListener('scroll', hide, true);
      window.removeEventListener('resize', hide);
    };
  }, []);
  const copy = (field, notice) => {
    menu.current.hidePopover();
    act('copy', { id: entry.id, field }, notice).then(() => {
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    }, () => {});
  };
  return <>
    <button ref={button} type="button" className="icon-btn" popovertarget={menuId} aria-label={`Salin dari ${entry.name}`} title="Salin">{copied ? <Check size={15}/> : <Copy size={15}/>}</button>
    <div ref={menu} id={menuId} popover="auto" className="vault-copy-menu">
      <button type="button" disabled={!entry.username} onClick={() => copy('username', 'Username disalin.')}>Salin username</button>
      <button type="button" onClick={() => copy('password', PASSWORD_COPIED)}>Salin sandi</button>
    </div>
  </>;
}

function Detail({ entry, isProtected, act, edit, remove, back }) {
  const [password, setPassword] = useState('');
  const [asking, setAsking] = useState(false);
  const [master, setMaster] = useState('');
  const [deleting, setDeleting] = useState(false);
  useEffect(() => {
    if (!password) return undefined;
    const timer = setTimeout(() => setPassword(''), REVEAL_MS);
    return () => clearTimeout(timer);
  }, [password]);
  const reveal = () => act('reveal', { id: entry.id, master }).then((result) => {
    setPassword(result.password);
    setAsking(false);
    setMaster('');
  }, () => {});
  const toggle = () => {
    if (password) setPassword('');
    else if (isProtected) setAsking(now => !now);
    else reveal();
  };
  // The desktop window has no way to open other sites.
  const site = isTauri() ? null : siteUrl(entry.uri);
  return <section className="vault-detail" aria-label={entry.name}>
    <header>
      <button type="button" className="icon-btn vault-back" onClick={back} aria-label="Kembali ke daftar"><ArrowLeft size={17}/></button>
      <h3>{entry.name}</h3>
      {entry.favorite && <Star size={15} className="vault-star" aria-label="Favorit"/>}
      <button type="button" className="icon-btn" onClick={edit} aria-label="Ubah" title="Ubah"><Pencil size={15}/></button>
      <button type="button" className="icon-btn" onClick={() => setDeleting(true)} aria-label="Hapus" title="Hapus"><Trash2 size={15}/></button>
    </header>
    {deleting && <div className="vault-note danger-note"><span>Hapus sandi ini selamanya?</span>
      <button type="button" className="vault-danger" onClick={remove}>Hapus</button>
      <button type="button" onClick={() => setDeleting(false)}>Batal</button></div>}
    <dl>
      {entry.username && <div><dt>Username</dt><dd>{entry.username}</dd><CopyButton label="Salin username" copy={() => act('copy', { id: entry.id, field: 'username' })}/></div>}
      <div><dt>Sandi</dt><dd className="vault-mono">{password || '••••••••••••'}</dd>
        <button type="button" className="icon-btn" onClick={toggle} aria-label={password ? 'Sembunyikan sandi' : 'Tampilkan sandi'} title={password ? 'Sembunyikan' : 'Tampilkan'}>{password ? <EyeOff size={15}/> : <Eye size={15}/>}</button>
        <CopyButton label="Salin sandi" copy={() => act('copy', { id: entry.id, field: 'password' }, PASSWORD_COPIED)}/></div>
      {asking && <form className="vault-ask" onSubmit={(event) => { event.preventDefault(); reveal(); }}>
        <PasswordInput label="Masukkan sandi utama untuk menampilkan" value={master} onChange={setMaster} autoFocus required/>
        <button className="primary">Tampilkan</button>
      </form>}
      {entry.uri && <div><dt>Situs</dt><dd>{entry.uri}</dd>{site && <a className="icon-btn" href={site} target="_blank" rel="noreferrer" aria-label="Buka situs" title="Buka situs"><ExternalLink size={15}/></a>}</div>}
      {entry.folder && <div><dt>Folder</dt><dd>{entry.folder}</dd></div>}
      {entry.notes && <div><dt>Catatan</dt><dd className="vault-notes">{entry.notes}</dd></div>}
    </dl>
    <p className="appearance-hint">{entry.aiAllowed ? 'AI boleh memakai sandi ini lewat MCP. AI melihat nama, username, dan situsnya, bukan sandinya.' : 'AI tidak dapat memakai atau melihat entri ini lewat MCP.'}</p>
  </section>;
}

function EntryForm({ entry, folders, busy, save, cancel }) {
  const [form, setForm] = useState({ ...EMPTY, ...entry, password: '' });
  const [length, setLength] = useState(20);
  const [symbols, setSymbols] = useState(true);
  const set = key => event => setForm(now => ({ ...now, [key]: event.target.type === 'checkbox' ? event.target.checked : event.target.value }));
  return <form className="vault-detail" onSubmit={(event) => { event.preventDefault(); save(form); }}>
    <header><h3>{entry.id ? 'Ubah sandi' : 'Sandi baru'}</h3></header>
    <label>Nama<input value={form.name} onChange={set('name')} required maxLength={300} autoFocus autoComplete="off"/></label>
    <label>Username<input value={form.username} onChange={set('username')} maxLength={300} autoComplete="off" spellCheck="false"/></label>
    <PasswordInput label="Sandi" value={form.password} onChange={password => setForm(now => ({ ...now, password }))} required={!entry.id} maxLength={300} placeholder={entry.id ? 'Kosongkan agar tidak berubah' : ''}/>
    <div className="vault-generate">
      <button type="button" onClick={() => setForm(now => ({ ...now, password: generatePassword(length, { symbols }) }))}><RefreshCw size={14}/> Buat acak</button>
      <label><input type="number" min={8} max={128} value={length} onChange={event => setLength(Number(event.target.value))} aria-label="Panjang sandi acak"/> karakter</label>
      <label className="checkbox-field"><input type="checkbox" checked={symbols} onChange={event => setSymbols(event.target.checked)}/> Simbol</label>
    </div>
    <label>Situs<input value={form.uri} onChange={set('uri')} maxLength={300} placeholder="https://contoh.com" autoComplete="off" spellCheck="false"/><small>Bila diisi, di sesi Browser AI hanya bisa mengetiknya di situs ini.</small></label>
    <label>Folder<input value={form.folder} onChange={set('folder')} maxLength={300} list="vault-folders" autoComplete="off"/></label>
    <datalist id="vault-folders">{folders.map(folder => <option key={folder} value={folder}/>)}</datalist>
    <label>Catatan<textarea rows={3} value={form.notes} onChange={set('notes')} maxLength={5000}/></label>
    <label className="checkbox-field"><input type="checkbox" checked={form.favorite} onChange={set('favorite')}/> Favorit</label>
    <label className="checkbox-field"><input type="checkbox" checked={form.aiAllowed} onChange={set('aiAllowed')}/> AI boleh memakai (tanpa melihat isinya)</label>
    <footer><button type="button" onClick={cancel}>Batal</button><button className="primary" disabled={busy}>Simpan</button></footer>
  </form>;
}

function SettingsView({ status, lockMinutes, busy, act, setMaster, reset }) {
  const [current, setCurrent] = useState('');
  const [mode, setMode] = useState('');
  const master = next => setMaster(current, next).then(() => { setCurrent(''); setMode(''); });
  return <section className="vault-settings">
    <h3>Pengaturan</h3>
    <label className="checkbox-field appearance-toggle">
      <input type="checkbox" checked={status.protected} disabled={busy} onChange={() => setMode(now => (now === 'toggle' ? '' : 'toggle'))}/>
      <span>Minta sandi utama sebelum brankas dibuka</span>
    </label>
    {mode === 'toggle' && (status.protected
      ? <form onSubmit={(event) => { event.preventDefault(); master(null).catch(() => {}); }}>
          <p className="appearance-hint">Setelah dimatikan, siapa pun yang membuka ShellCrab di komputer ini dapat melihat semua sandi.</p>
          <PasswordInput label="Sandi utama sekarang" value={current} onChange={setCurrent} required/>
          <button className="vault-danger" disabled={busy}>Matikan sandi utama</button>
        </form>
      : <NewMaster button="Nyalakan" busy={busy} submit={master}/>)}
    {status.protected && <>
      <label className="vault-select">Kunci otomatis bila tidak dipakai
        <select value={lockMinutes} disabled={busy} onChange={event => act('setLock', { minutes: Number(event.target.value) }).catch(() => {})}>
          {LOCK_CHOICES.map(([minutes, label]) => <option key={minutes} value={minutes}>{label}</option>)}
        </select></label>
      <div className="vault-actions">
        <button type="button" onClick={() => setMode(now => (now === 'change' ? '' : 'change'))}>Ganti sandi utama</button>
        <button type="button" onClick={() => setMode(now => (now === 'reset' ? '' : 'reset'))}>Reset ke default</button>
      </div>
      {mode === 'change' && <NewMaster button="Ganti sandi utama" busy={busy} submit={master}><PasswordInput label="Sandi utama sekarang" value={current} onChange={setCurrent} required/></NewMaster>}
      {mode === 'reset' && <ResetMaster busy={busy} submit={reset}/>}
    </>}
    <p className="appearance-hint">Karena sandi utama dapat direset, ia melindungi dari orang atau AI yang memakai ShellCrab, bukan dari program yang berjalan dengan akun komputer Anda. Setiap reset tercatat di log.</p>
  </section>;
}

export function VaultDialog({ endpoint, close }) {
  const modal = useRef(null);
  const [status, setStatus] = useState(null);
  const [listing, setListing] = useState(null);
  const [view, setView] = useState('entries');
  const [section, setSection] = useState('all');
  const [query, setQuery] = useState('');
  const [selected, setSelected] = useState('');
  const [editing, setEditing] = useState(null);
  const [master, setMasterInput] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const idle = useRef(null);

  const leave = useCallback(() => {
    setListing(null);
    setEditing(null);
    setSelected('');
    setView('entries');
  }, []);
  const call = useCallback((action, body) => request(endpoint, action, body), [endpoint]);

  const load = useCallback(async () => {
    const response = await fetch(endpoint, { cache: 'no-store' });
    if (!response.ok) throw new Error((await response.text()).trim() || 'Brankas tidak dapat dibaca.');
    const next = await response.json();
    setStatus(next);
    if (!next.exists) return leave();
    try {
      if (!next.protected && !token) token = (await call('unlock', { master: '' })).token;
      setListing(await call('list'));
    } catch (failure) {
      if (!(failure instanceof LockedError)) throw failure;
      token = '';
      leave();
    }
    return undefined;
  }, [endpoint, call, leave]);

  useEffect(() => { modal.current.showModal(); }, []);
  useEffect(() => { load().catch(failure => setError(failure.message)); }, [load]);

  // The gateway locks itself; this only takes the contents off the screen at the same time.
  useEffect(() => {
    clearTimeout(idle.current);
    if (listing && status?.protected && listing.lockMinutes > 0) {
      idle.current = setTimeout(() => { token = ''; leave(); }, listing.lockMinutes * 60_000);
    }
    return () => clearTimeout(idle.current);
  }, [listing, status, leave]);

  /** Runs an action, refreshes what is shown and reports a failure; rejects so that forms stay. */
  const act = async (action, body, done = '') => {
    setBusy(true);
    setError('');
    setNotice('');
    try {
      const result = await call(action, body);
      if (result.token) token = result.token;
      await load();
      setNotice(done);
      return result;
    } catch (failure) {
      if (failure instanceof LockedError) {
        token = '';
        leave();
      }
      setError(failure.message);
      throw failure;
    } finally {
      setBusy(false);
    }
  };

  const entries = listing?.entries;
  const folders = useMemo(() => [...new Set((entries || []).map(entry => entry.folder).filter(Boolean))].sort((a, b) => a.localeCompare(b)), [entries]);
  const shown = useMemo(() => filterEntries(entries || [], section, query), [entries, section, query]);
  const entry = entries?.find(item => item.id === selected);
  const open = (next, nextSection) => {
    setView(next);
    if (nextSection) setSection(nextSection);
    setEditing(null);
    setSelected('');
    setError('');
    setNotice('');
  };
  const navButton = (id, icon, label) => <button key={id} type="button" className={view === 'entries' && section === id ? 'active' : ''} onClick={() => open('entries', id)}>{icon}<span>{label}</span></button>;
  const reset = () => act('resetMaster', {}, `Sandi utama direset ke ${DEFAULT_MASTER}. Buka brankas lalu ganti sandinya.`);
  const changeMaster = (current, next) => act('setMaster', { current, next }, next === null ? 'Sandi utama dimatikan.' : 'Sandi utama disimpan.');

  let body;
  if (!status) body = <p className="appearance-hint vault-gate">{error ? '' : 'Membuka brankas…'}</p>;
  else if (!status.exists) {
    body = <div className="vault-gate"><KeyRound size={30} aria-hidden="true"/><h3>Buat brankas sandi</h3>
      <p className="appearance-hint">Tentukan sandi utama. Sandi ini diminta sebelum isi brankas bisa dibuka.</p>
      <NewMaster button="Buat brankas" busy={busy} submit={next => act('create', { master: next })}/></div>;
  } else if (!listing) {
    body = <div className="vault-gate">
      {view === 'log' ? <><h3>Log brankas</h3><LogView call={call}/><button type="button" onClick={() => open('entries')}>Kembali</button></>
        : view === 'reset' ? <><h3>Reset sandi utama</h3><ResetMaster busy={busy} submit={() => reset().then(() => setView('entries'))}/><button type="button" onClick={() => open('entries')}>Batal</button></>
          : <><Lock size={30} aria-hidden="true"/><h3>Brankas terkunci</h3>
            <form onSubmit={(event) => { event.preventDefault(); act('unlock', { master }).catch(() => {}).finally(() => setMasterInput('')); }}>
              <PasswordInput label="Sandi utama" value={master} onChange={setMasterInput} required autoFocus/>
              {status.defaultMaster && <p className="vault-note">Sandi utama masih default: <code>{DEFAULT_MASTER}</code></p>}
              <button className="primary" disabled={busy}>{busy ? 'Membuka…' : 'Buka brankas'}</button>
            </form>
            <div className="vault-actions"><button type="button" onClick={() => open('reset')}>Lupa sandi? Reset</button><button type="button" onClick={() => open('log')}><ScrollText size={14}/> Lihat log</button></div></>}
    </div>;
  } else {
    body = <div className={'vault-body' + (view !== 'entries' ? ' wide' : '') + (entry || editing ? ' has-detail' : '')}>
      <nav aria-label="Bagian brankas">
        {navButton('all', <KeyRound size={15}/>, 'Semua')}
        {navButton('favorite', <Star size={15}/>, 'Favorit')}
        {navButton('ai', <Bot size={15}/>, 'Boleh dipakai AI')}
        {folders.map(folder => navButton(`folder:${folder}`, <Folder size={15}/>, folder))}
        <hr/>
        <button type="button" className={view === 'settings' ? 'active' : ''} onClick={() => open('settings')}><Settings size={15}/><span>Pengaturan</span></button>
        <button type="button" className={view === 'log' ? 'active' : ''} onClick={() => open('log')}><ScrollText size={15}/><span>Log</span></button>
      </nav>
      {view === 'settings' && <SettingsView status={status} lockMinutes={listing.lockMinutes} busy={busy} act={act} setMaster={changeMaster} reset={reset}/>}
      {view === 'log' && <section className="vault-settings"><h3>Log brankas</h3><LogView call={call}/></section>}
      {view === 'entries' && <>
        <div className="vault-list">
          {shown.map(item => <div key={item.id} className={'vault-item' + (item.id === selected ? ' active' : '')}>
            <button type="button" onClick={() => { setSelected(item.id); setEditing(null); setNotice(''); }}>
              <i aria-hidden="true">{[...item.name][0]?.toUpperCase()}</i>
              <span><b>{item.name}</b><small>{item.username || item.uri || 'Tanpa username'}</small></span>
            </button>
            <CopyMenu entry={item} act={act}/>
          </div>)}
          {!shown.length && <p className="appearance-hint">{entries.length ? 'Tidak ada yang cocok.' : 'Belum ada sandi. Klik Tambah untuk menyimpan yang pertama.'}</p>}
        </div>
        {editing
          ? <EntryForm key={editing.id || 'new'} entry={editing} folders={folders} busy={busy} cancel={() => setEditing(null)}
              save={form => act('save', { entry: form }, 'Sandi disimpan.').then(({ id }) => { setSelected(id); setEditing(null); }, () => {})}/>
          : entry
            ? <Detail key={entry.id} entry={entry} isProtected={status.protected} act={act} edit={() => setEditing(entry)} back={() => setSelected('')}
                remove={() => act('delete', { id: entry.id }, 'Sandi dihapus.').then(() => setSelected(''), () => {})}/>
            : <div className="vault-detail vault-empty"><p className="appearance-hint">Pilih sandi untuk melihat rinciannya.</p></div>}
      </>}
    </div>;
  }

  return <dialog ref={modal} className="vault" onCancel={(event) => { event.preventDefault(); close(); }} aria-labelledby="vault-title">
    <div className="vault-head">
      <h2 id="vault-title">Brankas sandi</h2>
      {listing && <>
        <label className="search"><Search size={15}/><input aria-label="Cari sandi" placeholder="Cari sandi…" value={query} onChange={(event) => { setQuery(event.target.value); setView('entries'); }}/></label>
        <button type="button" className="primary" onClick={() => { setView('entries'); setSelected(''); setEditing(EMPTY); }}><Plus size={15}/> Tambah</button>
        {status.protected && <button type="button" onClick={() => act('lock').catch(() => {})}><Lock size={14}/> Kunci</button>}
      </>}
      <button type="button" className="icon-btn" aria-label="Tutup brankas" onClick={close}><X size={19}/></button>
    </div>
    {listing && status.defaultMaster && status.protected && <p className="vault-note">Sandi utama masih default. <button type="button" onClick={() => open('settings')}>Ganti sekarang</button></p>}
    {error && <p role="alert" className="form-error">{error}</p>}
    <p role="status" className="vault-status">{notice}</p>
    {body}
  </dialog>;
}
