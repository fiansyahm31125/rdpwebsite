import React, { useEffect, useState } from 'react';
import { Bot, Check, Copy, RefreshCw } from 'lucide-react';
import { useMcpState } from './mcpBridge';

export function McpButton({ sessions, onOpen }) {
  const { enabled, known, activeSession } = useMcpState();
  const on = known && enabled;
  const name = sessions.find(session => session.id === activeSession)?.profile.name;
  return <button
    type="button"
    className={'sidebar-toggle' + (on ? ' active' : '') + (name ? ' mcp-busy' : '')}
    onClick={onOpen}
    title={on ? 'MCP aktif: agen AI dapat melihat dan mengendalikan semua sesi yang terbuka' : 'Izinkan agen AI mengendalikan semua sesi lewat MCP'}
  >
    <Bot size={15} aria-hidden="true"/>
    <span>{name ? `AI: ${name}` : 'MCP'}</span>
    {on && <i className="web-mode-dot" aria-hidden="true"/>}
  </button>;
}

function CopyField({ label, value }) {
  const [copied, setCopied] = useState(false);
  const copy = async () => {
    try {
      await navigator.clipboard.writeText(value);
      setCopied(true);
      setTimeout(() => setCopied(false), 1500);
    } catch {}
  };
  return <div className="mcp-field">
    <span>{label}</span>
    <div>
      <code>{value}</code>
      <button type="button" className="icon-btn" onClick={copy} aria-label={`Salin ${label}`} title="Salin">
        {copied ? <Check size={15}/> : <Copy size={15}/>}
      </button>
    </div>
  </div>;
}

export function McpDialog({ Dialog, endpoint, close }) {
  const [status, setStatus] = useState(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    let active = true;
    fetch(endpoint, { cache: 'no-store' })
      .then(response => (response.ok ? response.json() : Promise.reject(new Error())))
      .then(next => { if (active) setStatus(next); })
      .catch(() => { if (active) setError('Status MCP tidak dapat dibaca.'); });
    return () => { active = false; };
  }, [endpoint]);

  const change = async (body) => {
    setBusy(true);
    setError('');
    try {
      const response = await fetch(endpoint, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
      });
      if (!response.ok) throw new Error((await response.text()).trim());
      setStatus(await response.json());
    } catch (failure) {
      setError(failure?.message || 'Gagal mengubah status MCP.');
    } finally {
      setBusy(false);
    }
  };

  const enabled = Boolean(status?.enabled);
  return <Dialog title="MCP" subtitle="Izinkan agen AI melihat dan mengendalikan semua sesi yang terbuka." close={close}>
    <div className="appearance-dialog">
      <label className="checkbox-field appearance-toggle">
        <input type="checkbox" checked={enabled} disabled={busy || !status} onChange={event => change({ enabled: event.target.checked })}/>
        <span>Aktifkan MCP</span>
      </label>
      <p className="appearance-hint">AI bekerja lewat screenshot, klik, dan ketikan di latar belakang untuk sesi berlayar, dan dengan memanggil fungsi sesi (terminal SSH, file, database, browser) untuk sesi lainnya. Pengaturan koneksi — host, username, password — tidak tersedia di MCP: fungsi berjalan pada sesi yang sudah terhubung dan argumen berisi kredensial ditolak. Password yang terdeteksi juga ditahan dari clipboard remote dan disaring dari hasil fungsi. AI tetap bisa membaca apa pun yang ada di dalam sesi yang terbuka (layar, isi terminal/file, data database), jadi aktifkan hanya saat sesi yang ingin dikendalikan sedang terbuka.</p>
      {enabled && <>
        <CopyField label="Perintah Claude Code" value={`claude mcp add --transport http shellcrab ${status.url} --header "Authorization: Bearer ${status.token}"`}/>
        <CopyField label="URL" value={status.url}/>
        <CopyField label="Token" value={status.token}/>
        <p className="appearance-hint">Siapa pun yang punya token ini di komputer Anda dapat mengendalikan sesi yang terbuka. <button type="button" className="mcp-renew" disabled={busy} onClick={() => change({ enabled: true, renewToken: true })}><RefreshCw size={12}/> Ganti token</button></p>
      </>}
      {error && <p role="alert" className="form-error">{error}</p>}
      <footer><button type="button" className="primary" onClick={close}>Selesai</button></footer>
    </div>
  </Dialog>;
}
