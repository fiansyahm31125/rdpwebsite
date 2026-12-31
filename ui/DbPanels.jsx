import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Copy, Download, FolderOpen, Play, RefreshCw, Search, Square, X } from 'lucide-react';
import { adminPages, createStatement, exportSql, routinesQuery, searchQuery, tableDetails } from './dbCatalog';
import { formatCell } from './DbGrid';
import { downloadText } from './DbResult';
import { splitStatements } from './sqlTools';

/** A plain, filterable list of rows. */
function RowTable({ data, filter = '', action, onOpen }) {
  const wanted = filter.trim().toLowerCase();
  const rows = data.rows.filter(row => !wanted || row.some(value => formatCell(value).toLowerCase().includes(wanted)));
  if (!rows.length) return <p className="db-empty-hint">Tidak ada data.</p>;
  return <table className="wb-output-table db-rows">
    <thead><tr>{data.columns.map((name, i) => <th key={i}>{name}</th>)}{action && <th aria-label="Aksi" />}</tr></thead>
    <tbody>{rows.map((row, r) => <tr key={r}>
      {row.map((value, i) => <td key={i} title={formatCell(value)} className={value === null ? 'is-null' : ''} onDoubleClick={() => onOpen?.({ title: data.columns[i], value })}>{formatCell(value).slice(0, 300)}</td>)}
      {action && <td>{action(row)}</td>}
    </tr>)}</tbody>
  </table>;
}

/** Runs a query when shown and on demand: {data, error, loading, load}. */
function useRows(query, sql) {
  const [state, setState] = useState({ data: null, error: '', loading: true });
  const latest = useRef(0);
  const load = useCallback(async () => {
    latest.current += 1;
    const mine = latest.current;
    setState(previous => ({ ...previous, loading: true }));
    try {
      const parts = [];
      for (const statement of sql) parts.push(await query(statement));
      const data = { columns: parts.find(p => p.columns.length)?.columns ?? [], rows: parts.flatMap(p => p.rows) };
      if (mine === latest.current) setState({ data, error: '', loading: false });
    } catch (error) {
      if (mine === latest.current) setState({ data: null, error: error.message, loading: false });
    }
  }, [query, sql]);
  useEffect(() => {
    load();
    return () => { latest.current += 1; };
  }, [load]);
  return { ...state, load };
}

const INSPECTOR = [['info', 'Info'], ['columns', 'Columns'], ['indexes', 'Indexes'], ['foreignKeys', 'Foreign Keys'], ['triggers', 'Triggers'], ['ddl', 'DDL']];

function InspectorRows({ query, sql, onView }) {
  const list = useMemo(() => [sql], [sql]);
  const { data, error, load, loading } = useRows(query, list);
  return <>
    <div className="db-panel-bar"><button type="button" onClick={load} disabled={loading}><RefreshCw size={13} /> Refresh</button></div>
    {error ? <div className="db-banner error">{error}</div> : <div className="db-table-scroll">{data && <RowTable data={data} onOpen={onView} />}</div>}
  </>;
}

/** Table Inspector: size, columns, indexes, keys, triggers and the statement that creates it. */
export function InspectorPanel({ engine, table, query, onView, onSendToEditor }) {
  const [page, setPage] = useState('info');
  const [ddl, setDdl] = useState({ text: '', error: '' });
  const details = useMemo(() => tableDetails(engine, table), [engine, table]);
  useEffect(() => {
    if (page !== 'ddl') return undefined;
    let live = true;
    createStatement(engine, query, table)
      .then(text => live && setDdl({ text, error: '' }))
      .catch(error => live && setDdl({ text: '', error: error.message }));
    return () => { live = false; };
  }, [page, engine, query, table]);
  return <div className="db-panel">
    <div className="db-panel-bar">
      <h3>{table.schema}.{table.name}</h3>
      <div className="db-view-tabs" role="group" aria-label="Bagian tabel">
        {INSPECTOR.map(([id, label]) => <button key={id} type="button" className={page === id ? 'active' : ''} aria-pressed={page === id} onClick={() => setPage(id)}>{label}</button>)}
      </div>
    </div>
    {page !== 'ddl' ? <InspectorRows key={page} query={query} sql={details[page]} onView={onView} /> : <>
      <div className="db-panel-bar">
        <button type="button" disabled={!ddl.text} onClick={() => navigator.clipboard?.writeText(ddl.text).catch(() => {})}><Copy size={13} /> Salin</button>
        <button type="button" disabled={!ddl.text} onClick={() => onSendToEditor(`${ddl.text};`)}>Kirim ke editor</button>
      </div>
      {ddl.error ? <div className="db-banner error">{ddl.error}</div> : <pre className="db-ddl-code">{ddl.text || 'Memuat…'}</pre>}
    </>}
  </div>;
}

/** One page of the Administration tab. */
export function AdminPanel({ engine, page, query, busy, visible, readOnly, onView, onConfirm, onOpenSql }) {
  const definition = useMemo(() => adminPages(engine).find(p => p.id === page), [engine, page]);
  const { data, error, loading, load } = useRows(query, definition.queries);
  const [filter, setFilter] = useState('');
  const [live, setLive] = useState(false);
  const [problem, setProblem] = useState('');
  useEffect(() => {
    // A refresh would only queue up behind a statement that is still running.
    if (!live || !visible || busy || loading) return undefined;
    const timer = setTimeout(load, 5000);
    return () => clearTimeout(timer);
  }, [live, visible, busy, loading, load]);
  const kill = async (row) => {
    if (!await onConfirm({ title: `Putuskan koneksi ${row[0]}?`, message: `Pengguna ${formatCell(row[1])} dari ${formatCell(row[2])}. Pekerjaannya yang belum selesai dibatalkan.`, confirm: 'Putuskan', danger: true })) return;
    setProblem('');
    try {
      await query(definition.kill(row[0]));
    } catch (failure) {
      setProblem(failure.message);
    }
    load();
  };
  let action = null;
  if (definition.kill && !readOnly) action = row => <button type="button" className="db-small" onClick={() => kill(row)}>Putuskan</button>;
  if (definition.grants) action = row => <button type="button" className="db-small" onClick={() => onOpenSql(definition.grants(row), 'Hak akses')}>Hak akses</button>;
  return <div className="db-panel">
    <div className="db-panel-bar">
      <h3>{definition.title}</h3>
      <input type="search" aria-label="Filter" placeholder="Filter" value={filter} onChange={e => setFilter(e.target.value)} />
      <button type="button" onClick={load} disabled={loading}><RefreshCw size={13} /> Refresh</button>
      {definition.live && <label><input type="checkbox" checked={live} onChange={e => setLive(e.target.checked)} /> Otomatis tiap 5 detik</label>}
    </div>
    {(error || problem) && <div className="db-banner error">{error || problem}</div>}
    <div className="db-table-scroll">{data && <RowTable data={data} filter={filter} action={action} onOpen={onView} />}</div>
  </div>;
}

/** Search Table Data: looks for a text in every column of the chosen tables. */
export function SearchPanel({ engine, tables, schemas, initial, query, onOpenSql, onView }) {
  const [schema, setSchema] = useState(initial.schema);
  const [table, setTable] = useState(initial.table ?? '');
  const [term, setTerm] = useState('');
  const [found, setFound] = useState([]);
  const [status, setStatus] = useState('');
  const [running, setRunning] = useState(false);
  const stop = useRef(false);
  useEffect(() => () => { stop.current = true; }, []);
  const start = async (event) => {
    event.preventDefault();
    if (!term || running) return;
    stop.current = false;
    setRunning(true);
    setFound([]);
    const chosen = tables.filter(t => t.schema === schema && t.kind === 'table' && t.columns.length && (!table || t.name === table));
    let failed = 0;
    let total = 0;
    for (const [i, item] of chosen.entries()) {
      if (stop.current) break;
      setStatus(`Mencari di ${item.name} (${i + 1}/${chosen.length})…`);
      const sql = searchQuery(engine, item, term, 100);
      try {
        const data = await query(sql);
        total += data.rows.length;
        if (data.rows.length) setFound(previous => [...previous, { table: item, data, sql }]);
      } catch {
        failed += 1;
      }
    }
    setStatus(`${total} baris ditemukan${failed ? `, ${failed} tabel gagal dibaca` : ''}${stop.current ? ' (dihentikan)' : ''}. Paling banyak 100 baris per tabel.`);
    setRunning(false);
  };
  return <div className="db-panel">
    <form className="db-panel-bar" onSubmit={start}>
      <h3>Search Table Data</h3>
      <input autoFocus type="search" aria-label="Teks yang dicari" placeholder="Teks yang dicari" value={term} onChange={e => setTerm(e.target.value)} />
      <select aria-label="Schema" value={schema} onChange={(e) => { setSchema(e.target.value); setTable(''); }}>{schemas.map(name => <option key={name}>{name}</option>)}</select>
      <select aria-label="Tabel" value={table} onChange={e => setTable(e.target.value)}>
        <option value="">Semua tabel</option>
        {tables.filter(t => t.schema === schema && t.kind === 'table').map(t => <option key={t.name}>{t.name}</option>)}
      </select>
      {running
        ? <button type="button" onClick={() => { stop.current = true; }}><Square size={13} /> Hentikan</button>
        : <button type="submit" className="primary" disabled={!term}><Search size={13} /> Cari</button>}
      <small>{status}</small>
    </form>
    <div className="db-table-scroll">
      {found.map(({ table: item, data, sql }) => <section key={`${item.schema}.${item.name}`} className="db-found">
        <h4>{item.name} <small>{data.rows.length} baris</small> <button type="button" className="db-small" onClick={() => onOpenSql(`${sql};`, item.name)}>Buka</button></h4>
        <RowTable data={{ columns: data.columns, rows: data.rows.slice(0, 20) }} onOpen={onView} />
      </section>)}
    </div>
  </div>;
}

/** Data Export: the chosen tables as an SQL script. */
export function ExportPanel({ engine, tables, schemas, initial, query }) {
  const [schema, setSchema] = useState(initial.schema);
  const listed = useMemo(() => tables.filter(t => t.schema === schema), [tables, schema]);
  const [chosen, setChosen] = useState(() => new Set(initial.table ? [initial.table] : listed.map(t => t.name)));
  const [options, setOptions] = useState({ structure: true, data: true, drop: false, routines: !initial.table });
  const [status, setStatus] = useState('');
  const [running, setRunning] = useState(false);
  const stop = useRef(false);
  useEffect(() => () => { stop.current = true; }, []);
  const pickSchema = (name) => {
    setSchema(name);
    setChosen(new Set(tables.filter(t => t.schema === name).map(t => t.name)));
  };
  const start = async () => {
    stop.current = false;
    setRunning(true);
    try {
      const wanted = options.routines && options.structure && engine !== 'sqlite';
      const routines = wanted ? (await query(routinesQuery(engine, schema))).rows.map(([name, kind, ref]) => ({ schema, name, kind, ref })) : [];
      const parts = await exportSql(engine, query, { ...options, routines, tables: listed.filter(t => chosen.has(t.name)) }, (name) => {
        if (stop.current) throw new Error('Ekspor dihentikan.');
        setStatus(`Mengekspor ${name}…`);
      });
      downloadText(`${initial.table && chosen.size === 1 ? [...chosen][0] : schema || 'database'}.sql`, parts, 'application/sql');
      setStatus('Selesai. Berkas SQL sudah diunduh.');
    } catch (error) {
      setStatus(error.message);
    } finally {
      setRunning(false);
    }
  };
  const toggle = name => setChosen((previous) => {
    const next = new Set(previous);
    if (!next.delete(name)) next.add(name);
    return next;
  });
  const option = (id, label) => <label key={id}><input type="checkbox" checked={options[id]} onChange={e => setOptions(o => ({ ...o, [id]: e.target.checked }))} /> {label}</label>;
  return <div className="db-panel">
    <div className="db-panel-bar">
      <h3>Data Export</h3>
      <select aria-label="Schema" value={schema} disabled={running} onChange={e => pickSchema(e.target.value)}>{schemas.map(name => <option key={name}>{name}</option>)}</select>
      {option('structure', 'Struktur')}{option('data', 'Data')}{option('drop', 'Sertakan DROP')}{engine !== 'sqlite' && option('routines', 'Prosedur & fungsi')}
      {running
        ? <button type="button" onClick={() => { stop.current = true; }}><Square size={13} /> Hentikan</button>
        : <button type="button" className="primary" onClick={start} disabled={!chosen.size || !(options.structure || options.data)}><Download size={13} /> Ekspor</button>}
      <small>{status}</small>
    </div>
    {engine === 'postgres' && <p className="db-empty-hint">Tipe buatan sendiri (ENUM dan sejenisnya) dan ekstensi tidak ikut diekspor.</p>}
    <div className="db-table-scroll db-checks">
      <label><input type="checkbox" checked={chosen.size === listed.length && listed.length > 0} onChange={e => setChosen(new Set(e.target.checked ? listed.map(t => t.name) : []))} /> <b>Semua ({listed.length})</b></label>
      {listed.map(t => <label key={t.name}><input type="checkbox" checked={chosen.has(t.name)} onChange={() => toggle(t.name)} /> {t.name} <small>{t.kind === 'view' ? 'view' : `${t.rows} baris`}</small></label>)}
    </div>
  </div>;
}

/** Data Import / Run SQL Script: runs a file without opening it in the editor. */
export function ImportPanel({ engine, readOnly, query, onStop, onDone }) {
  const [file, setFile] = useState(null);
  const [goOn, setGoOn] = useState(false);
  const [state, setState] = useState({ done: 0, total: 0, errors: [], message: '' });
  const [running, setRunning] = useState(false);
  const stop = useRef(false);
  const picker = useRef(null);
  useEffect(() => () => { stop.current = true; }, []);
  const start = async () => {
    stop.current = false;
    setRunning(true);
    setState({ done: 0, total: 0, errors: [], message: 'Membaca berkas…' });
    const statements = splitStatements((await file.text()).replace(/^\ufeff/, ''), engine);
    const errors = [];
    let done = 0;
    let shown = 0;
    for (const { text } of statements) {
      if (stop.current) break;
      try {
        await query(text);
      } catch (error) {
        errors.push({ at: done + 1, text: text.slice(0, 200), message: error.message });
        if (!goOn) break;
      }
      done += 1;
      if (Date.now() - shown > 200) {
        shown = Date.now();
        setState({ done, total: statements.length, errors: [...errors], message: 'Menjalankan…' });
      }
    }
    const message = stop.current ? 'Dihentikan.' : errors.length ? (goOn ? `Selesai dengan ${errors.length} kesalahan.` : 'Berhenti karena kesalahan.') : 'Selesai tanpa kesalahan.';
    setState({ done, total: statements.length, errors, message });
    setRunning(false);
    onDone(`Import ${file.name}`, `${done}/${statements.length} pernyataan. ${message}`, errors.length > 0);
  };
  return <div className="db-panel">
    <div className="db-panel-bar">
      <h3>Data Import</h3>
      <input ref={picker} type="file" accept=".sql,.txt" hidden onChange={(e) => { setFile(e.target.files[0] ?? null); e.target.value = ''; }} />
      <button type="button" disabled={running || readOnly} onClick={() => picker.current.click()}><FolderOpen size={13} /> {file ? file.name : 'Pilih berkas SQL'}</button>
      <label><input type="checkbox" checked={goOn} onChange={e => setGoOn(e.target.checked)} /> Lanjut walau ada kesalahan</label>
      {running
        ? <button type="button" onClick={() => { stop.current = true; onStop(); }}><Square size={13} /> Hentikan</button>
        : <button type="button" className="primary" disabled={!file || readOnly} onClick={start}><Play size={13} /> Jalankan</button>}
    </div>
    {readOnly && <p className="db-empty-hint">Profil ini read-only, jadi impor dimatikan.</p>}
    {state.message && <div className="db-import"><progress max={state.total || 1} value={state.done} /><p>{state.done} / {state.total} pernyataan. {state.message}</p></div>}
    <div className="db-table-scroll">{state.errors.length > 0 && <RowTable data={{ columns: ['#', 'Pernyataan', 'Kesalahan'], rows: state.errors.map(e => [e.at, e.text, e.message]) }} />}</div>
  </div>;
}

/** Asks something in a modal. `request` is {title, message, value?, confirm, danger, extra, resolve}. */
export function DbDialog({ request, onClose }) {
  const modal = useRef(null);
  const [value, setValue] = useState(request.value ?? '');
  useEffect(() => { modal.current.showModal(); }, []);
  const finish = (answer) => {
    modal.current.close();
    request.resolve(answer);
    onClose();
  };
  const asks = request.value !== undefined;
  return <dialog ref={modal} className={'db-dialog' + (request.wide ? ' wide' : '')} onCancel={(e) => { e.preventDefault(); finish(null); }} aria-labelledby="db-dialog-title">
    <form onSubmit={(e) => { e.preventDefault(); finish(asks ? value : true); }}>
      <div className="dialog-head"><h2 id="db-dialog-title">{request.title}</h2><button type="button" className="icon-btn" aria-label="Tutup" onClick={() => finish(null)}><X size={16} /></button></div>
      {request.message && <p>{request.message}</p>}
      {request.code && <pre className="db-ddl-code">{request.code}</pre>}
      {asks && (request.wide
        ? <textarea className="db-value" aria-label={request.title} readOnly={request.locked} value={value} onChange={e => setValue(e.target.value)} />
        : <input autoFocus aria-label={request.title} value={value} onChange={e => setValue(e.target.value)} />)}
      <div className="db-dialog-actions">
        {request.extra && <button type="button" onClick={() => finish('extra')}>{request.extra}</button>}
        <button type="button" onClick={() => finish(null)}>{request.confirm ? 'Batal' : 'Tutup'}</button>
        {request.confirm && <button type="submit" className={request.danger ? 'db-danger' : 'primary'} disabled={asks && !request.wide && !value.trim()}>{request.confirm}</button>}
      </div>
    </form>
  </dialog>;
}

/** Menu at the pointer. `menu` is {x, y, items}. */
export function DbMenu({ menu, onClose }) {
  const box = useRef(null);
  const [place, setPlace] = useState({ left: menu.x, top: menu.y });
  useEffect(() => {
    const { width, height } = box.current.getBoundingClientRect();
    setPlace({ left: Math.max(4, Math.min(menu.x, innerWidth - width - 4)), top: Math.max(4, Math.min(menu.y, innerHeight - height - 4)) });
    box.current.querySelector('button')?.focus();
    const away = (e) => { if (!box.current?.contains(e.target)) onClose(); };
    addEventListener('pointerdown', away, true);
    addEventListener('resize', onClose);
    return () => {
      removeEventListener('pointerdown', away, true);
      removeEventListener('resize', onClose);
    };
  }, [menu, onClose]);
  const onKeyDown = (e) => {
    const step = { ArrowDown: 1, ArrowUp: -1 }[e.key];
    if (e.key === 'Escape') onClose();
    if (!step) return;
    e.preventDefault();
    const all = [...box.current.querySelectorAll('button')];
    all[(all.indexOf(document.activeElement) + step + all.length) % all.length].focus();
  };
  return <div ref={box} className="db-menu" role="menu" style={place} onKeyDown={onKeyDown} onContextMenu={e => e.preventDefault()}>
    {menu.items.map((item, i) => (item === '-'
      ? <hr key={i} />
      : <button key={i} type="button" role="menuitem" className={item.danger ? 'danger-item' : ''} onClick={() => { onClose(); item.run(); }}>{item.label}</button>))}
  </div>;
}
