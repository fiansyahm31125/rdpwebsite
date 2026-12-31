import React, { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  CaseUpper, Check, Database, Expand, FilePlus, FolderOpen, Hash, Lightbulb, PanelBottom, PanelLeft, PanelRight, Plus,
  RefreshCw, RotateCcw, Save, Search, Square, Star, TextCursorInput, Trash2, TriangleAlert, WandSparkles, WrapText, X, Zap,
} from 'lucide-react';
import { protocolBadge, protocolOf } from './protocols';
import { offerRemote } from './mcpBridge';
import { looksReadOnlySql } from './mcpInput';
import { beautifySql, changeKeywordCase, editableSource, firstWord, splitStatements, statementAt, touchesAllRows, withLimit } from './sqlTools';
import { createStatement, fullName, quoteName, quoteText, routinesQuery, tableDetails, tableStatement } from './dbCatalog';
import { formatCell } from './DbGrid';
import { DbResult, downloadText, editList, hasEdits } from './DbResult';
import { AdminPanel, DbDialog, DbMenu, ExportPanel, ImportPanel, InspectorPanel, SearchPanel } from './DbPanels';
import { DbNavigator } from './DbNavigator';
import { SqlEditor } from './SqlEditor';

function gatewayUrl(path) {
  return new URL(path, window.__RDP_GATEWAY__ || location.href);
}

const SNIPPETS_KEY = 'shellcrab-sql-snippets';
const BUILT_IN = [
  ['SELECT dengan filter', 'SELECT *\nFROM nama_tabel\nWHERE kolom = 1\nORDER BY kolom DESC;'],
  ['JOIN dua tabel', 'SELECT a.*, b.kolom\nFROM tabel_a AS a\nJOIN tabel_b AS b ON b.a_id = a.id;'],
  ['Hitung per kelompok', 'SELECT kolom, COUNT(*) AS jumlah\nFROM nama_tabel\nGROUP BY kolom\nHAVING COUNT(*) > 1\nORDER BY jumlah DESC;'],
  ['INSERT', 'INSERT INTO nama_tabel (kolom_a, kolom_b)\nVALUES (1, 2);'],
  ['UPDATE', 'UPDATE nama_tabel\nSET kolom_a = 1\nWHERE id = 1;'],
  ['ALTER TABLE: tambah kolom', 'ALTER TABLE nama_tabel ADD COLUMN kolom_baru VARCHAR(100);'],
];

function readSnippets() {
  try {
    const saved = JSON.parse(localStorage.getItem(SNIPPETS_KEY));
    return Array.isArray(saved) ? saved.filter(s => typeof s?.name === 'string' && typeof s.sql === 'string') : [];
  } catch {
    return [];
  }
}

const short = (sql) => {
  const line = sql.replace(/\s+/g, ' ').trim();
  return line.length > 160 ? `${line.slice(0, 160)}…` : line;
};
const seconds = ms => (ms === null || ms === undefined ? '-' : `${(ms / 1000).toFixed(3)} sec`);
const MIN = { nav: 170, editor: 70, output: 60 };

/** Dragging it resizes a neighbour; the arrow keys do too. */
function Splitter({ axis, label, onMove }) {
  const start = useRef(0);
  const at = e => (axis === 'x' ? e.clientX : e.clientY);
  return <div className={'db-splitter ' + axis} role="separator" tabIndex={0} aria-orientation={axis === 'x' ? 'vertical' : 'horizontal'} aria-label={label}
    onPointerDown={(e) => { start.current = at(e); e.currentTarget.setPointerCapture(e.pointerId); }}
    onPointerMove={(e) => { if (e.currentTarget.hasPointerCapture(e.pointerId)) { onMove(at(e) - start.current); start.current = at(e); } }}
    onKeyDown={(e) => {
      const step = { ArrowLeft: -20, ArrowUp: -20, ArrowRight: 20, ArrowDown: 20 }[e.key];
      if (step) { e.preventDefault(); onMove(step); }
    }} />;
}

const OutputPane = memo(function OutputPane({ log, onClear, onOpenSql }) {
  const [mode, setMode] = useState('action');
  const rows = mode === 'action' ? log : log.filter(item => item.sql);
  return <>
    <div className="wb-output-head">
      <select aria-label="Jenis output" value={mode} onChange={e => setMode(e.target.value)}>
        <option value="action">Action Output</option>
        <option value="history">History Output</option>
      </select>
      <button type="button" className="icon-btn" onClick={onClear} disabled={!log.length} title="Kosongkan" aria-label="Kosongkan output"><Trash2 size={12} /></button>
    </div>
    <div className="wb-output-scroll">
      <table className="wb-output-table">
        <thead><tr><th style={{ width: 38 }}>#</th><th style={{ width: 82 }}>Time</th><th style={{ width: '45%' }}>Action</th>{mode === 'action' && <><th>Message</th><th style={{ width: 110 }}>Duration</th></>}</tr></thead>
        <tbody>{rows.map(item => <tr key={item.id} className={item.isError ? 'err' : ''} onDoubleClick={() => item.sql && onOpenSql(item.sql)} title={item.sql ? 'Klik dua kali untuk membuka di editor' : undefined}>
          <td>{item.id}</td><td>{item.time}</td><td>{item.action}</td>{mode === 'action' && <><td title={item.message}>{item.message}</td><td>{seconds(item.duration)}</td></>}
        </tr>)}</tbody>
      </table>
    </div>
  </>;
});

function Additions({ engine, tables, activeSchema, query, onInsert, wordAtCursor, selectedSql, ask }) {
  const [side, setSide] = useState('snippets');
  const [saved, setSaved] = useState(readSnippets);
  const [help, setHelp] = useState(null);
  const store = (next) => {
    setSaved(next);
    try { localStorage.setItem(SNIPPETS_KEY, JSON.stringify(next)); } catch { /* storage may be off */ }
  };
  const add = async () => {
    const sql = selectedSql();
    if (!sql.trim()) return;
    const name = await ask({ title: 'Simpan snippet', message: 'Nama untuk teks yang dipilih (atau seluruh isi editor).', value: short(sql).slice(0, 40), confirm: 'Simpan' });
    if (name) store([...saved, { name, sql }]);
  };
  const lookUp = async () => {
    const word = wordAtCursor();
    if (!word) return setHelp({ title: 'Letakkan kursor di sebuah kata dulu.' });
    const table = tables.find(t => t.name.toLowerCase() === word.toLowerCase() && t.schema === activeSchema);
    if (table) return setHelp({ title: table.name, columns: table.columns });
    if (engine !== 'mysql') return setHelp({ title: word, text: 'Bantuan perintah hanya disediakan oleh server MySQL. Untuk nama tabel, kolomnya ditampilkan di sini.' });
    try {
      const { columns, rows } = await query(`HELP ${quoteText(engine, word)}`);
      const at = columns.indexOf('description');
      if (at >= 0 && rows[0]) return setHelp({ title: rows[0][0], text: rows[0].slice(at).join('\n\n') });
      return setHelp({ title: word, text: rows.length ? rows.map(row => row.at(-2)).join('\n') : 'Tidak ada bantuan untuk kata ini.' });
    } catch (error) {
      return setHelp({ title: word, text: error.message });
    }
  };
  return <aside className="wb-additions">
    <div className="wb-nav-title"><span>SQL Additions</span></div>
    <div className="wb-side-tabs" role="tablist">
      {[['help', 'Context Help'], ['snippets', 'Snippets']].map(([id, label]) => <button key={id} type="button" role="tab" aria-selected={side === id} onClick={() => setSide(id)}>{label}</button>)}
    </div>
    {side === 'help' ? <div className="wb-additions-body">
      <button type="button" onClick={lookUp}>Bantuan untuk kata di kursor</button>
      {help && <><strong>{help.title}</strong>{help.columns && <dl>{help.columns.map(c => <React.Fragment key={c.name}><dt>{c.name}</dt><dd>{c.dataType}</dd></React.Fragment>)}</dl>}{help.text && <pre>{help.text}</pre>}</>}
    </div> : <div className="wb-additions-body">
      <button type="button" onClick={add}><Star size={13} /> Simpan dari editor</button>
      {saved.map((item, i) => <div key={i} className="wb-snippet">
        <button type="button" onClick={() => onInsert(item.sql)} title={item.sql}><b>{item.name}</b><small>{short(item.sql)}</small></button>
        <button type="button" className="icon-btn" aria-label={`Hapus ${item.name}`} title="Hapus" onClick={() => store(saved.filter((_, at) => at !== i))}><X size={12} /></button>
      </div>)}
      {BUILT_IN.map(([name, sql]) => <div key={name} className="wb-snippet"><button type="button" onClick={() => onInsert(sql)} title={sql}><b>{name}</b><small>{short(sql)}</small></button></div>)}
    </div>}
  </aside>;
}

let nextId = 1;
const newId = () => nextId++;
const queryTab = (title, sql = '') => ({ id: newId(), kind: 'query', title, sql, results: [], active: 0, error: '' });

export function DbSession({ session, visible, update, focusMode, onToggleFocus }) {
  const profile = session.profile;
  const engine = protocolOf(profile);
  const readOnly = Boolean(profile.readOnly);

  const [status, setStatus] = useState('Menghubungkan');
  const [connectError, setConnectError] = useState('');
  const [catalog, setCatalog] = useState({ schemas: [], tables: [], activeSchema: '' });
  const [selectedKey, setSelectedKey] = useState('');
  const [details, setDetails] = useState({});
  const [routines, setRoutines] = useState({});
  const [tabs, setTabs] = useState(() => [queryTab('Query 1')]);
  const [activeTab, setActiveTab] = useState(() => tabs[0].id);
  const [log, setLog] = useState([]);
  const [busy, setBusy] = useState(false);
  const [limit, setLimit] = useState(1000);
  const [stopOnError, setStopOnError] = useState(true);
  const [manualCommit, setManualCommit] = useState(false);
  const [wrap, setWrap] = useState(false);
  const [finding, setFinding] = useState(false);
  const [panels, setPanels] = useState({ left: true, bottom: true, right: false });
  const [sizes, setSizes] = useState({ nav: 255, editor: 190, output: 130 });
  const [menu, setMenu] = useState(null);
  const [dialogs, setDialogs] = useState([]);

  const connected = useRef(false);
  const busyRef = useRef(false);
  const stopping = useRef(false);
  const editor = useRef(null);
  const filePicker = useRef(null);
  const queryCount = useRef(1);
  const latest = useRef(null);
  latest.current = { tabs, catalog, limit, stopOnError, routines, details };

  const { schemas, tables, activeSchema } = catalog;
  const selectedTable = useMemo(() => tables.find(t => `${t.schema}.${t.name}` === selectedKey) ?? null, [tables, selectedKey]);
  const tab = tabs.find(t => t.id === activeTab) ?? tabs[0];

  const ask = useCallback(request => new Promise((resolve) => {
    setDialogs(previous => [...previous, { ...request, id: newId(), resolve }]);
  }), []);
  const patchTab = useCallback((id, change) => {
    setTabs(previous => previous.map(t => (t.id === id ? { ...t, ...(typeof change === 'function' ? change(t) : change) } : t)));
  }, []);
  const pushLog = useCallback((action, message, duration = null, isError = false, sql = '') => {
    setLog(previous => [{ id: (previous[0]?.id ?? 0) + 1, time: new Date().toLocaleTimeString('en-GB'), action: short(action), message, duration, isError, sql }, ...previous.slice(0, 199)]);
  }, []);

  const post = useCallback(async (path, body = {}) => {
    const response = await fetch(gatewayUrl(`/api/db/${path}`), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ sessionId: session.id, ...body }),
    });
    if (!response.ok) throw new Error((await response.text()).trim() || 'Permintaan database gagal.');
    return response.json();
  }, [session.id]);
  const query = useCallback(sql => post('query', { sql }), [post]);

  const takeSnapshot = useCallback((data) => {
    const next = {
      schemas: Array.isArray(data.schemas) ? data.schemas : [],
      tables: Array.isArray(data.tables) ? data.tables : [],
      activeSchema: data.activeSchema || data.schemas?.[0] || '',
    };
    setCatalog(next);
    latest.current.catalog = next; // for a running script, which does not wait for a render
    setDetails({});
    setRoutines({});
    return next;
  }, []);

  const refreshSchema = useCallback(async () => {
    const data = await post('tables');
    const next = takeSnapshot(data);
    pushLog('Refresh Schemas', `${next.schemas.length} schema(s), ${next.tables.length} table(s)`);
    return data;
  }, [post, pushLog, takeSnapshot]);

  const connect = useCallback(async () => {
    setStatus('Menghubungkan');
    setConnectError('');
    update(session.id, 'Menghubungkan');
    try {
      const data = await post('connect', {
        engine,
        host: String(profile.host || '127.0.0.1').trim(),
        port: Number(profile.port) || (engine === 'postgres' ? 5432 : 3306),
        database: String(profile.database || (engine === 'sqlite' ? ':memory:' : '')).trim(),
        username: String(profile.username || '').trim(),
        password: String(session.password || ''),
        readOnly,
        useSsh: Boolean(profile.useSsh),
        sshHost: String(profile.sshHost || '').trim(),
        sshPort: Number(profile.sshPort || 22) || 22,
        sshUsername: String(profile.sshUsername || '').trim(),
        sshPassword: String(session.sshPassword || ''),
        sshFingerprint: String(profile.sshFingerprint || '').trim(),
      });
      connected.current = true;
      const next = takeSnapshot(data);
      setManualCommit(false);
      setStatus('Terhubung');
      update(session.id, 'Terhubung');
      pushLog('Connect', `Connected (${next.schemas.length} schema, ${next.tables.length} tabel)`);
    } catch (error) {
      const message = error?.message || 'Gagal menghubungkan ke database.';
      setStatus('Gagal terhubung');
      setConnectError(message);
      update(session.id, 'Gagal terhubung');
      pushLog('Connect', message, null, true);
    }
  }, [engine, post, profile, pushLog, readOnly, session.id, session.password, session.sshPassword, takeSnapshot, update]);

  useEffect(() => {
    connect();
    return () => { if (connected.current) post('disconnect').catch(() => {}); };
  }, [connect, post]);

  const useSchema = useCallback(async (name) => {
    try {
      await post('use-schema', { schema: name });
      setCatalog(previous => ({ ...previous, activeSchema: name }));
      pushLog(`USE ${name}`, `Active schema: ${name}`);
    } catch (error) {
      pushLog(`USE ${name}`, error.message, null, true);
    }
  }, [post, pushLog]);

  /** Runs `work` while the session counts as busy; only one thing runs at a time. */
  const whileBusy = async (work) => {
    if (busyRef.current) return;
    busyRef.current = true;
    stopping.current = false;
    setBusy(true);
    try {
      await work();
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };

  const resultOf = useCallback((data, sql, extra = {}) => {
    const { catalog: known } = latest.current;
    const named = extra.source ?? editableSource(sql, engine);
    const same = (a, b) => a.toLowerCase() === b.toLowerCase();
    const name = named?.table ?? named?.name;
    const schema = named?.schema || known.activeSchema;
    const source = named && (known.tables.find(t => t.name === name && t.schema === schema)
      ?? known.tables.find(t => same(t.name, name) && same(t.schema, schema)));
    const keys = source?.columns.filter(c => c.pk).map(c => c.name) ?? [];
    const editable = !readOnly && source?.kind === 'table' && keys.length > 0 && keys.every(key => data.columns.includes(key));
    let lockedReason = 'Hanya baca';
    if (readOnly) lockedReason = 'Hanya baca: profil read-only';
    else if (!source) lockedReason = 'Hanya baca: bukan SELECT * dari satu tabel';
    else if (!keys.length) lockedReason = 'Hanya baca: tabel tanpa primary key';
    return { id: newId(), sql, data, source: source ?? null, keys: editable ? keys : null, lockedReason, edits: null, page: null, title: source?.name ?? 'Result', ...extra.result };
  }, [engine, readOnly]);

  const mayDiscard = async results => !results.some(hasEdits)
    || ask({ title: 'Perubahan belum disimpan', message: 'Perubahan di grid belum di-Apply dan akan hilang.', confirm: 'Buang perubahan', danger: true });

  const execute = async (tabId, statements, { explain = false } = {}) => {
    if (busyRef.current || !statements.length) return;
    const current = latest.current.tabs.find(t => t.id === tabId);
    if (!await mayDiscard(current.results)) return;
    const risky = explain ? [] : statements.filter(text => touchesAllRows(text, engine));
    if (risky.length && !readOnly && !await ask({
      title: 'Ubah semua baris?', message: 'Tidak ada WHERE, jadi setiap baris tabel ikut berubah.', code: risky.join(';\n'), confirm: 'Tetap jalankan', danger: true,
    })) return;
    await whileBusy(async () => {
      const results = [];
      let error = '';
      let changedStructure = false;
      patchTab(tabId, { error: '' });
      for (const text of statements) {
        if (stopping.current) break;
        const word = firstWord(text, engine);
        const sql = explain ? `${engine === 'sqlite' ? 'EXPLAIN QUERY PLAN' : 'EXPLAIN'} ${text}` : withLimit(text, latest.current.limit, engine);
        const started = performance.now();
        try {
          if (word === 'USE' && engine === 'mysql' && !explain) {
            const name = text.replace(/^\s*use\s+/i, '').trim();
            const schema = name.startsWith('`') ? name.slice(1, -1).replaceAll('``', '`') : name;
            await post('use-schema', { schema });
            setCatalog(previous => ({ ...previous, activeSchema: schema }));
            latest.current.catalog = { ...latest.current.catalog, activeSchema: schema };
            pushLog(text, `Active schema: ${schema}`, performance.now() - started, false, text);
            continue;
          }
          const data = await query(sql);
          if (data.columns.length && changedStructure) {
            await refreshSchema().catch(() => {}); // the rows may be from a table made just now
            changedStructure = false;
          }
          if (data.columns.length) results.push(resultOf(data, explain ? '' : sql, { result: explain ? { title: 'Explain', lockedReason: 'Rencana eksekusi' } : {} }));
          pushLog(sql, data.message || `${data.rows.length} row(s) returned`, data.durationMs, false, text);
          if (['CREATE', 'ALTER', 'DROP', 'RENAME', 'TRUNCATE'].includes(word) && !explain) changedStructure = true;
        } catch (failure) {
          const message = stopping.current ? 'Dihentikan.' : failure.message;
          pushLog(sql, message, performance.now() - started, true, text);
          error ||= message;
          if (latest.current.stopOnError) break;
        }
      }
      patchTab(tabId, { results, active: 0, error });
      if (changedStructure) await refreshSchema().catch(() => {});
    });
  };

  const stop = async () => {
    stopping.current = true;
    try {
      await post('cancel');
    } catch (error) {
      pushLog('Stop', error.message, null, true);
    }
  };

  const executeFrom = (scope, options) => {
    if (tab.kind !== 'query') return;
    const { start, end } = editor.current.selection();
    const selected = start !== end && scope !== 'current';
    const all = splitStatements(selected ? tab.sql.slice(start, end) : tab.sql, engine);
    const chosen = scope === 'current' ? [statementAt(all, start)].filter(Boolean) : all;
    execute(tab.id, chosen.map(s => s.text), options);
  };

  const transaction = async (action) => {
    await whileBusy(async () => {
      try {
        const { manualCommit: manual } = await post('transaction', { action });
        setManualCommit(manual);
        pushLog({ auto: 'AUTOCOMMIT ON', manual: 'AUTOCOMMIT OFF', commit: 'COMMIT', rollback: 'ROLLBACK' }[action], 'OK');
      } catch (error) {
        pushLog(action, error.message, null, true);
      }
    });
  };

  // ---------- Tabs ----------

  const addTab = useCallback((next) => {
    setTabs(previous => [...previous, next]);
    setActiveTab(next.id);
    return next.id;
  }, []);
  const openSql = useCallback((sql, title) => {
    const blank = latest.current.tabs.find(t => t.kind === 'query' && !t.sql.trim() && !t.results.length);
    if (blank) {
      patchTab(blank.id, title ? { sql, title } : { sql });
      setActiveTab(blank.id);
      return blank.id;
    }
    queryCount.current += 1;
    return addTab(queryTab(title || `Query ${queryCount.current}`, sql));
  }, [addTab, patchTab]);
  const newTab = useCallback(() => {
    queryCount.current += 1;
    addTab(queryTab(`Query ${queryCount.current}`));
  }, [addTab]);
  const openPanel = useCallback((key, panel) => {
    const open = latest.current.tabs.find(t => t.key === key);
    if (open) setActiveTab(open.id);
    else addTab({ id: newId(), key, ...panel });
  }, [addTab]);
  const closeTab = async (id) => {
    const closing = latest.current.tabs.find(t => t.id === id);
    if (closing.results && !await mayDiscard(closing.results)) return;
    // Text that came from a table or a file is easy to get back; typed text is not.
    if (closing.typed && closing.sql.trim() && !await ask({ title: `Tutup ${closing.title}?`, message: 'SQL di tab ini belum disimpan ke berkas.', confirm: 'Tutup tab', danger: true })) return;
    const { tabs: open } = latest.current;
    const at = open.findIndex(t => t.id === id);
    const rest = open.filter(t => t.id !== id);
    if (!rest.length) rest.push(queryTab('Query 1'));
    setTabs(rest);
    setActiveTab(current => (current === id ? rest[Math.max(0, at - 1)].id : current));
  };

  const loadPage = async (tabId, table, offset, pageLimit) => {
    await whileBusy(async () => {
      const text = `SELECT * FROM ${table.schema}.${table.name} LIMIT ${pageLimit}${offset ? ` OFFSET ${offset}` : ''}`;
      try {
        const data = await post('page', { schema: table.schema, table: table.name, offset, limit: pageLimit });
        patchTab(tabId, { results: [resultOf(data, '', { source: table, result: { page: { offset, limit: pageLimit } } })], active: 0, error: '' });
        pushLog(text, `${data.rows.length} row(s) returned`, data.durationMs);
      } catch (error) {
        patchTab(tabId, { error: error.message });
        pushLog(text, error.message, null, true);
      }
    });
  };
  const openTable = async (table) => {
    if (busyRef.current) return;
    setSelectedKey(`${table.schema}.${table.name}`);
    const sql = `SELECT * FROM ${fullName(engine, table)};`;
    const open = latest.current.tabs.find(t => t.kind === 'query' && t.title === table.name && t.sql.trim() === sql);
    if (open && !await mayDiscard(open.results)) return;
    if (open) setActiveTab(open.id);
    const id = open?.id ?? openSql(sql, table.name);
    await loadPage(id, table, 0, latest.current.limit);
  };

  const reload = async (tabId, resultId) => {
    const target = latest.current.tabs.find(t => t.id === tabId)?.results.find(r => r.id === resultId);
    if (!target || !await mayDiscard([target])) return;
    if (target.page) {
      await loadPage(tabId, target.source, target.page.offset, target.page.limit);
      return;
    }
    if (!target.sql) return;
    await whileBusy(async () => {
      try {
        const data = await query(target.sql);
        patchTab(tabId, t => ({ results: t.results.map(r => (r.id === resultId ? { ...resultOf(data, target.sql), id: resultId } : r)), error: '' }));
        pushLog(target.sql, `${data.rows.length} row(s) returned`, data.durationMs);
      } catch (error) {
        patchTab(tabId, { error: error.message });
        pushLog(target.sql, error.message, null, true);
      }
    });
  };
  const editResult = (tabId, resultId, change) => patchTab(tabId, t => ({ results: t.results.map(r => (r.id === resultId ? { ...r, edits: change(r.edits) } : r)) }));
  const applyEdits = async (tabId, resultId) => {
    const target = latest.current.tabs.find(t => t.id === tabId).results.find(r => r.id === resultId);
    const edits = editList(target);
    let saved = false;
    await whileBusy(async () => {
      const action = `Apply ${target.source.schema}.${target.source.name}`;
      try {
        const { affected } = await post('apply', { schema: target.source.schema, table: target.source.name, edits });
        saved = true;
        pushLog(action, `${affected} row(s) affected${affected < edits.length ? `. ${edits.length - affected} perubahan tidak mengenai baris mana pun` : ''}`, null, affected < edits.length);
      } catch (error) {
        patchTab(tabId, { error: error.message });
        pushLog(action, error.message, null, true);
      }
    });
    if (!saved) return;
    editResult(tabId, resultId, () => null);
    // `latest` still has the edits until the next render, and they are saved now.
    if (target.page) await loadPage(tabId, target.source, target.page.offset, target.page.limit);
    else {
      target.edits = null;
      await reload(tabId, resultId);
    }
  };

  // ---------- Navigator ----------

  const openMenu = useCallback((event, items) => {
    event.preventDefault();
    event.stopPropagation();
    const kept = items.filter(Boolean);
    let { clientX: x, clientY: y } = event;
    if (event.type === 'click') {
      const box = event.currentTarget.getBoundingClientRect();
      x = box.left;
      y = box.bottom + 2;
    }
    setMenu({ x, y, items: kept });
  }, []);
  const closeMenu = useCallback(() => setMenu(null), []);
  const viewValue = useCallback(async ({ title, value, save }) => {
    const text = value === null ? '' : formatCell(value).replace(/\r\n?/g, '\n');
    let shown = text;
    if (!save) {
      try { if (/^\s*[[{]/.test(text)) shown = JSON.stringify(JSON.parse(text), null, 2); } catch { /* not JSON */ }
    }
    const answer = await ask({ title, value: shown, wide: true, locked: !save, confirm: save ? 'Simpan ke grid' : undefined, message: value === null ? 'NULL' : `${text.length} karakter` });
    if (save && typeof answer === 'string' && answer !== text) save(answer);
  }, [ask]);

  const copy = text => navigator.clipboard?.writeText(text).catch(() => {});
  const withDefinition = async (target, use) => {
    try {
      use(await createStatement(engine, query, target));
    } catch (error) {
      pushLog(`SHOW CREATE ${target.name}`, error.message, null, true);
    }
  };
  /** Workbench's choice between running a destructive statement and looking at it first. */
  const confirmDrop = async (sql, title, message) => {
    const answer = await ask({ title, message, code: sql, confirm: 'Jalankan sekarang', extra: 'Lihat SQL', danger: true });
    if (answer === 'extra') openSql(`${sql};`);
    else if (answer) {
      await whileBusy(async () => {
        try {
          const data = await query(sql);
          pushLog(sql, data.message || 'OK', data.durationMs, false, sql);
          await refreshSchema();
        } catch (error) {
          pushLog(sql, error.message, null, true, sql);
          patchTab(activeTab, { error: error.message });
        }
      });
    }
  };
  const routineSql = (text) => (engine === 'mysql' ? `DELIMITER $$\n${text}$$\nDELIMITER ;\n` : `${text};`);

  const navActions = {
    refresh: () => refreshSchema().catch(error => pushLog('Refresh Schemas', error.message, null, true)),
    selectTable: table => setSelectedKey(`${table.schema}.${table.name}`),
    openTable,
    useSchema,
    inspect: table => openPanel(`inspect:${table.schema}.${table.name}`, { kind: 'inspector', title: table.name, table }),
    openAdmin: (page, title) => openPanel(`admin:${page}`, { kind: 'admin', title, page }),
    openExport: (initial = { schema: activeSchema }) => openPanel(`export:${initial.schema}.${initial.table ?? ''}`, { kind: 'export', title: 'Data Export', initial }),
    openImport: () => openPanel('import', { kind: 'import', title: 'Data Import' }),
    async loadDetails(table) {
      const key = `${table.schema}.${table.name}`;
      if (table.kind === 'view' || latest.current.details[key]) return;
      const statements = tableDetails(engine, table);
      const parts = {};
      for (const id of ['indexes', 'foreignKeys', 'triggers']) {
        const data = await query(statements[id]).catch(() => ({ rows: [] }));
        parts[id] = data.rows.map(row => ({ name: String(row[0]), detail: formatCell(row[1]) }));
      }
      setDetails(previous => ({ ...previous, [key]: parts }));
    },
    async loadRoutines(schema) {
      if (latest.current.routines[schema]) return;
      const data = await query(routinesQuery(engine, schema)).catch((error) => {
        pushLog('Routines', error.message, null, true);
        return { rows: [] };
      });
      setRoutines(previous => ({ ...previous, [schema]: data.rows.map(([name, kind, ref]) => ({ schema, name, kind, ref })) }));
    },
    openRoutine: routine => withDefinition(routine, text => openSql(routineSql(text), routine.name)),
    routineMenu: (event, routine) => openMenu(event, [
      { label: 'Kirim definisi ke editor', run: () => navActions.openRoutine(routine) },
      { label: 'Salin definisi', run: () => withDefinition(routine, copy) },
      { label: 'Salin nama', run: () => copy(routine.name) },
    ]),
    tableMenu(event, table) {
      setSelectedKey(`${table.schema}.${table.name}`);
      const name = fullName(engine, table);
      const view = table.kind === 'view';
      const kind = view ? 'VIEW' : 'TABLE';
      const send = [['select', 'SELECT'], ...(view ? [] : [['insert', 'INSERT'], ['update', 'UPDATE'], ['delete', 'DELETE']])];
      openMenu(event, [
        { label: `Select Rows (limit ${limit})`, run: () => openTable(table) },
        { label: 'Table Inspector', run: () => navActions.inspect(table) },
        !view && { label: 'Search Table Data…', run: () => openPanel(`search:${table.schema}.${table.name}`, { kind: 'search', title: 'Search', initial: { schema: table.schema, table: table.name } }) },
        !view && { label: 'Table Data Export…', run: () => navActions.openExport({ schema: table.schema, table: table.name }) },
        '-',
        { label: 'Salin nama', run: () => copy(table.name) },
        { label: 'Salin CREATE', run: () => withDefinition(table, copy) },
        '-',
        ...send.map(([id, label]) => ({ label: `Kirim ${label} ke editor`, run: () => openSql(tableStatement(engine, table, id)) })),
        { label: 'Kirim CREATE ke editor', run: () => withDefinition(table, text => openSql(`${text};`, table.name)) },
        !readOnly && !view && { label: 'Alter Table…', run: () => openSql(`ALTER TABLE ${name}\n    ADD COLUMN kolom_baru VARCHAR(100);`, `Alter ${table.name}`) },
        !readOnly && '-',
        !readOnly && !view && { label: 'Truncate Table…', danger: true, run: () => confirmDrop(engine === 'sqlite' ? `DELETE FROM ${name}` : `TRUNCATE TABLE ${name}`, `Kosongkan ${table.name}?`, 'Semua baris dihapus dan tidak dapat dikembalikan.') },
        !readOnly && { label: view ? 'Drop View…' : 'Drop Table…', danger: true, run: () => confirmDrop(`DROP ${kind} ${name}`, `Hapus ${table.name}?`, view ? 'View ini dihapus. Data di tabel asalnya tetap ada.' : 'Tabel beserta semua isinya dihapus dan tidak dapat dikembalikan.') },
      ]);
    },
    schemaMenu(event, name) {
      const server = engine !== 'sqlite';
      const word = engine === 'mysql' ? 'DATABASE' : 'SCHEMA';
      openMenu(event, [
        server && { label: 'Set as Default Schema', run: () => useSchema(name) },
        { label: 'Search Table Data…', run: () => openPanel(`search:${name}`, { kind: 'search', title: 'Search', initial: { schema: name } }) },
        { label: 'Data Export…', run: () => navActions.openExport({ schema: name }) },
        { label: 'Salin nama', run: () => copy(name) },
        !readOnly && '-',
        !readOnly && { label: 'Create Table…', run: () => openSql(`CREATE TABLE ${fullName(engine, { schema: name, name: 'tabel_baru' })} (\n    id ${{ mysql: 'INT AUTO_INCREMENT', postgres: 'BIGSERIAL', sqlite: 'INTEGER' }[engine]} PRIMARY KEY,\n    nama VARCHAR(100) NOT NULL\n);`, 'Create Table') },
        !readOnly && { label: 'Create View…', run: () => openSql(`CREATE VIEW ${fullName(engine, { schema: name, name: 'view_baru' })} AS\nSELECT 1 AS kolom;`, 'Create View') },
        !readOnly && server && { label: 'Create Schema…', run: () => openSql(`CREATE ${word} schema_baru;`, 'Create Schema') },
        !readOnly && server && { label: 'Drop Schema…', danger: true, run: () => confirmDrop(`DROP ${word} ${quoteName(engine, name)}`, `Hapus schema ${name}?`, 'Schema beserta semua tabel dan isinya dihapus dan tidak dapat dikembalikan.') },
        '-',
        { label: 'Refresh All', run: navActions.refresh },
      ]);
    },
  };
  // The tree is memoized, so it gets one object that always calls the latest version.
  const navRef = useRef(null);
  navRef.current = navActions;
  const stableNav = useMemo(() => Object.fromEntries(Object.keys(navActions).map(name => [name, (...args) => navRef.current[name](...args)])), []);

  // ---------- Editor ----------

  const statements = useMemo(() => (tab.kind === 'query' && tab.sql.length < 60_000 ? splitStatements(tab.sql, engine) : []), [tab.kind, tab.sql, engine]);
  const saveScript = () => {
    downloadText(`${tab.title.replace(/[\\/:*?"<>|]/g, '_').replace(/\.sql$/i, '')}.sql`, tab.sql, 'application/sql');
    patchTab(tab.id, { typed: false });
  };
  const openFile = async (file) => {
    if (!file) return;
    if (file.size > 2_000_000) {
      pushLog(`Open ${file.name}`, 'Berkas lebih dari 2 MB. Jalankan lewat Data Import tanpa membukanya di editor.', null, true);
      if (!readOnly) navActions.openImport();
      return;
    }
    openSql((await file.text()).replace(/^\ufeff/, '').replace(/\r\n?/g, '\n'), file.name);
  };
  const editorActions = useRef(null);
  editorActions.current = {
    executeAll: () => executeFrom('all'),
    executeCurrent: () => executeFrom('current'),
    beautify: () => editor.current.transform(text => beautifySql(text, engine)),
    comment: () => editor.current.comment(),
    find: () => setFinding(true),
    save: saveScript,
    open: () => filePicker.current.click(),
    newTab,
    insertText: text => editor.current.insert(text),
  };
  const act = name => () => editorActions.current[name]();
  const setSql = useCallback(sql => patchTab(activeTab, { sql, typed: true }), [patchTab, activeTab]);
  useEffect(() => { document.getElementById(`db-tab-${tab.id}`)?.scrollIntoView({ block: 'nearest', inline: 'nearest' }); }, [tab.id]);
  const wordAtCursor = () => {
    if (tab.kind !== 'query') return '';
    const { start } = editor.current.selection();
    return (/[\p{L}\p{N}_]*$/u.exec(tab.sql.slice(0, start))[0] + /^[\p{L}\p{N}_]*/u.exec(tab.sql.slice(start))[0]);
  };

  // MCP: functions run against this component's database session (keyed by session.id on the
  // gateway). Connection settings live in connect above and are never part of a call; a read-only
  // profile also refuses writing SQL here, on top of the gateway's own check.
  const showForAgent = (result) => {
    const open = latest.current.tabs.find(t => t.key === 'agent');
    if (open) patchTab(open.id, { sql: result.sql || open.sql, results: [result], active: 0, error: '' });
    else setTabs(previous => [...previous, { ...queryTab('Agen AI', result.sql), key: 'agent', results: [result] }]);
  };
  const agentRef = useRef(null);
  agentRef.current = async (fn, args) => {
    const shape = data => ({
      columns: data.columns || [],
      rows: (data.rows || []).slice(0, 100),
      totalRows: data.totalRows ?? null,
      truncated: Boolean(data.truncated) || (data.rows || []).length > 100,
      message: data.message || null,
      durationMs: data.durationMs ?? null,
    });
    if (fn === 'db.tables') return refreshSchema();
    if (fn === 'db.query') {
      const sql = String(args.sql || '').trim();
      if (!sql) throw new Error('sql wajib diisi.');
      if (sql.length > 20000) throw new Error('sql terlalu panjang.');
      if (readOnly && !looksReadOnlySql(sql)) throw new Error('Profil database ini read-only, jadi query yang mengubah data ditolak.');
      const data = await query(sql);
      if (data.columns.length) showForAgent(resultOf(data, sql));
      pushLog(sql, data.message || `${data.rows.length} row(s) returned`, data.durationMs, false, sql);
      if (!data.columns.length) await refreshSchema().catch(() => {});
      return shape(data);
    }
    if (fn === 'db.page') {
      const schema = String(args.schema || '');
      const table = String(args.table || '');
      if (!schema || !table) throw new Error('schema dan table wajib diisi.');
      const offset = Math.max(0, Math.floor(Number(args.offset) || 0));
      const pageLimit = Math.min(1000, Math.max(1, Math.floor(Number(args.limit) || Math.min(limit, 1000))));
      const data = await post('page', { schema, table, offset, limit: pageLimit });
      const source = { schema, name: table };
      showForAgent(resultOf(data, '', { source, result: { page: { offset, limit: pageLimit } } }));
      return shape(data);
    }
    if (fn === 'db.use_schema') {
      const schema = String(args.schema || '');
      if (!schema) throw new Error('schema wajib diisi.');
      await post('use-schema', { schema });
      setCatalog(previous => ({ ...previous, activeSchema: schema }));
      return { activeSchema: schema };
    }
    throw new Error(`Fungsi "${fn}" tidak dikenal untuk sesi database.`);
  };
  useEffect(() => {
    if (status !== 'Terhubung') return undefined;
    return offerRemote(session.id, { call: (fn, args) => agentRef.current(fn, args) });
  }, [status, session.id]);

  const resize = (name, by) => setSizes(previous => ({ ...previous, [name]: Math.max(MIN[name], Math.min(name === 'nav' ? 600 : innerHeight - 260, previous[name] + by)) }));
  const togglePanel = name => setPanels(previous => ({ ...previous, [name]: !previous[name] }));
  const sessionInfo = useMemo(() => [
    ['Koneksi', profile.name], ['Mesin', protocolBadge(profile)],
    ...(engine === 'sqlite' ? [['Berkas', profile.database || ':memory:']] : [['Host', profile.host || '127.0.0.1'], ['Port', profile.port], ['User', profile.username]]),
    ['SSH tunnel', profile.useSsh ? 'ya' : 'tidak'], ['Mode', readOnly ? 'read-only' : 'baca & tulis'],
  ], [profile, engine, readOnly]);

  const isQuery = tab.kind === 'query';
  const result = isQuery ? tab.results[tab.active] : null;
  const tool = (label, Icon, onClick, { active, disabled, size = 15 } = {}) => (
    <button type="button" className={'icon-btn' + (active ? ' active' : '')} title={label} aria-label={label} aria-pressed={active} disabled={disabled} onClick={onClick}><Icon size={size} /></button>
  );
  const readyToRun = isQuery && !busy && Boolean(tab.sql.trim());

  return (
    <section className="session db-session" style={{ display: visible ? 'flex' : 'none' }}>
      <div className="session-bar">
        <strong>
          {profile.name} <span className={'proto-badge ' + engine}>{protocolBadge(profile)}</span>
          {readOnly && <span className="db-ro-badge">Read-Only</span>}
        </strong>
        <div className="session-controls">
          {tool('Panel kiri', PanelLeft, () => togglePanel('left'), { active: panels.left })}
          {tool('Panel output', PanelBottom, () => togglePanel('bottom'), { active: panels.bottom })}
          {tool('SQL Additions', PanelRight, () => togglePanel('right'), { active: panels.right })}
          {tool('Sambungkan ulang ke server', RefreshCw, async () => {
            if (busyRef.current || !await mayDiscard(tabs.flatMap(t => t.results ?? []))) return;
            connect();
          }, { size: 14 })}
          {tool(focusMode ? 'Keluar layar penuh' : 'Layar penuh', Expand, onToggleFocus, { active: focusMode })}
        </div>
      </div>

      {status !== 'Terhubung' ? (
        <div className="session-message">
          <Database size={30} />
          <h2>{status}</h2>
          <p>{connectError || 'Membuka koneksi database…'}</p>
          {status === 'Gagal terhubung' && <button type="button" className="primary" onClick={connect}><RefreshCw size={14} /> Coba Hubungkan Ulang</button>}
        </div>
      ) : (
        <div className="wb-body" style={{ '--nav-width': `${sizes.nav}px`, '--editor-height': `${sizes.editor}px`, '--output-height': `${sizes.output}px` }}>
          {panels.left && <>
            <DbNavigator engine={engine} readOnly={readOnly} schemas={schemas} tables={tables} activeSchema={activeSchema} selectedTable={selectedTable}
              details={details} routines={routines} session={sessionInfo} actions={stableNav} />
            <Splitter axis="x" label="Lebar Navigator" onMove={by => resize('nav', by)} />
          </>}

          <div className="wb-center">
            <div className="wb-tabs" role="tablist" aria-label="Tab query">
              {tabs.map(t => <div key={t.id} id={`db-tab-${t.id}`} className={'wb-tab' + (t.id === tab.id ? ' active' : '')}>
                <button type="button" role="tab" aria-selected={t.id === tab.id} onClick={() => setActiveTab(t.id)} onAuxClick={(e) => { if (e.button === 1) closeTab(t.id); }}
                  onDoubleClick={async () => {
                    if (t.kind !== 'query') return;
                    const title = await ask({ title: 'Nama tab', value: t.title, confirm: 'Simpan' });
                    if (title) patchTab(t.id, { title });
                  }}>{t.title}{t.results?.some(hasEdits) ? ' *' : ''}</button>
                <button type="button" className="icon-btn" aria-label={`Tutup ${t.title}`} onClick={() => closeTab(t.id)}><X size={12} /></button>
              </div>)}
              <button type="button" className="icon-btn" title="Tab query baru (Ctrl+T)" aria-label="Tab query baru" onClick={newTab}><Plus size={14} /></button>
            </div>

            {isQuery && <div className="wb-query">
              <div className="wb-sql-toolbar" role="toolbar" aria-label="Alat SQL">
                <input ref={filePicker} type="file" accept=".sql,.txt" hidden onChange={(e) => { openFile(e.target.files[0]); e.target.value = ''; }} />
                {tool('Tab query baru (Ctrl+T)', FilePlus, newTab)}
                {tool('Buka skrip SQL (Ctrl+O)', FolderOpen, act('open'))}
                {tool('Simpan skrip (Ctrl+S)', Save, saveScript, { disabled: !tab.sql.trim() })}
                <i />
                <button type="button" className="primary" onClick={act('executeAll')} disabled={!readyToRun} title="Jalankan semua, atau hanya teks yang dipilih (Ctrl+Shift+Enter)"><Zap size={14} /> {busy ? 'Menjalankan…' : 'Execute'}</button>
                {tool('Jalankan pernyataan di kursor (Ctrl+Enter)', TextCursorInput, act('executeCurrent'), { disabled: !readyToRun })}
                {tool('Explain: rencana eksekusi pernyataan di kursor', Lightbulb, () => executeFrom('current', { explain: true }), { disabled: !readyToRun })}
                {tool('Hentikan yang sedang berjalan', Square, stop, { disabled: !busy })}
                {tool(stopOnError ? 'Berhenti saat ada kesalahan: aktif' : 'Berhenti saat ada kesalahan: mati', TriangleAlert, () => setStopOnError(on => !on), { active: stopOnError })}
                {!readOnly && <>
                  <i />
                  {tool('Commit', Check, () => transaction('commit'), { disabled: busy || !manualCommit })}
                  {tool('Rollback', RotateCcw, () => transaction('rollback'), { disabled: busy || !manualCommit })}
                  <label className="wb-check" title="Mati: perubahan baru tersimpan setelah Commit"><input type="checkbox" checked={!manualCommit} disabled={busy} onChange={e => transaction(e.target.checked ? 'auto' : 'manual')} /> Auto-commit</label>
                </>}
                <i />
                <select aria-label="Batas baris" value={limit} onChange={e => setLimit(Number(e.target.value))}>
                  {[10, 50, 100, 200, 500, 1000, 2000].map(n => <option key={n} value={n}>Limit to {n} rows</option>)}
                </select>
                <i />
                {tool('Rapikan SQL (Ctrl+B)', WandSparkles, act('beautify'))}
                {tool('Kata kunci huruf besar / kecil', CaseUpper, e => openMenu(e, [
                  { label: 'KATA KUNCI HURUF BESAR', run: () => editor.current.transform(text => changeKeywordCase(text, true, engine)) },
                  { label: 'kata kunci huruf kecil', run: () => editor.current.transform(text => changeKeywordCase(text, false, engine)) },
                ]))}
                {tool('Beri / lepas komentar (Ctrl+/)', Hash, act('comment'))}
                {tool('Cari dan ganti (Ctrl+F)', Search, () => setFinding(on => !on), { active: finding })}
                {tool('Lipat baris panjang', WrapText, () => setWrap(on => !on), { active: wrap })}
              </div>
              <SqlEditor key={tab.id} ref={editor} value={tab.sql} onChange={setSql} engine={engine} statements={statements} catalog={catalog} wrap={wrap}
                finding={finding} onCloseFind={() => setFinding(false)} actionsRef={editorActions} />
              <Splitter axis="y" label="Tinggi editor" onMove={by => resize('editor', by)} />
              {tab.error && <div className="db-banner error" role="alert">{tab.error}</div>}
              <div className="wb-result-pane">
                {result ? <DbResult key={result.id} engine={engine} result={result} busy={busy}
                  onEdit={(id, change) => editResult(tab.id, id, change)} onApply={id => applyEdits(tab.id, id)} onReload={id => reload(tab.id, id)}
                  onPage={async (id, offset) => { if (await mayDiscard([result])) loadPage(tab.id, result.source, offset, result.page.limit); }}
                  onMenu={openMenu} onView={viewValue} />
                  : <p className="db-empty-hint">{busy ? 'Menjalankan…' : 'Hasil query tampil di sini. Klik dua kali tabel di Navigator untuk membuka barisnya.'}</p>}
              </div>
              {tab.results.length > 1 && <div className="wb-result-tabs" role="tablist" aria-label="Hasil">
                {tab.results.map((r, i) => <button key={r.id} type="button" role="tab" aria-selected={i === tab.active} onClick={() => patchTab(tab.id, { active: i })}>{r.title} {i + 1}{hasEdits(r) ? ' *' : ''}</button>)}
              </div>}
            </div>}

            {tabs.filter(t => t.kind !== 'query').map(t => <div key={t.id} className="wb-panel-host" hidden={t.id !== tab.id}>
              {t.kind === 'inspector' && <InspectorPanel engine={engine} table={t.table} query={query} onView={viewValue} onSendToEditor={openSql} />}
              {t.kind === 'admin' && <AdminPanel engine={engine} page={t.page} query={query} busy={busy} visible={visible && t.id === tab.id} readOnly={readOnly} onView={viewValue} onConfirm={ask}
                onOpenSql={(sql, title) => { const id = openSql(sql, title); setTimeout(() => execute(id, [sql]), 0); }} />}
              {t.kind === 'search' && <SearchPanel engine={engine} tables={tables} schemas={schemas} initial={t.initial} query={query} onOpenSql={openSql} onView={viewValue} />}
              {t.kind === 'export' && <ExportPanel engine={engine} tables={tables} schemas={schemas} initial={t.initial} query={query} />}
              {t.kind === 'import' && <ImportPanel engine={engine} readOnly={readOnly} query={query} onStop={() => post('cancel').catch(() => {})}
                onDone={async (action, message, failed) => {
                  pushLog(action, message, null, failed);
                  // The script may have switched to another schema with USE.
                  const data = await refreshSchema().catch(() => null);
                  if (data?.schemas.includes(activeSchema)) await post('use-schema', { schema: activeSchema }).catch(() => {});
                }} />}
            </div>)}

            {panels.bottom && <>
              <Splitter axis="y" label="Tinggi output" onMove={by => resize('output', -by)} />
              <div className="wb-output-pane"><OutputPane log={log} onClear={() => setLog([])} onOpenSql={openSql} /></div>
            </>}
          </div>

          {panels.right && <Additions engine={engine} tables={tables} activeSchema={activeSchema} query={query} ask={ask} wordAtCursor={wordAtCursor}
            onInsert={text => (isQuery ? editor.current.insert(text) : openSql(text))}
            selectedSql={() => {
              if (!isQuery) return '';
              const { start, end } = editor.current.selection();
              return start === end ? tab.sql : tab.sql.slice(start, end);
            }} />}
        </div>
      )}
      {menu && <DbMenu menu={menu} onClose={closeMenu} />}
      {dialogs[0] && <DbDialog key={dialogs[0].id} request={dialogs[0]} onClose={() => setDialogs(previous => previous.slice(1))} />}
    </section>
  );
}
