import React, { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { DB_ROW_HEIGHT, columnWidths, visibleRowRange } from './rowWindow';
import {
  Check,
  ChevronDown,
  ChevronRight,
  Code2,
  Copy,
  Database,
  Download,
  Expand,
  Eye,
  Folder,
  Play,
  Plus,
  RefreshCw,
  RotateCcw,
  Table2,
  Trash2,
  Zap,
} from 'lucide-react';
import { protocolBadge, protocolOf } from './protocols';
import { offerRemote } from './mcpBridge';
import { looksReadOnlySql } from './mcpInput';

function gatewayUrl(path) {
  return new URL(path, window.__RDP_GATEWAY__ || location.href);
}

function quoteIdFor(engine, name) {
  if (engine === 'mysql') return `\`${String(name || '').replace(/`/g, '``')}\``;
  return `"${String(name || '').replace(/"/g, '""')}"`;
}

function generateTableDdl(table, engine) {
  if (!table) return '';
  const q = n => quoteIdFor(engine, n);
  const full = table.schema && table.schema !== 'main' ? `${q(table.schema)}.${q(table.name)}` : q(table.name);
  if (table.kind === 'view') {
    const cols = (table.columns || [])
      .map(c => `  ${q(c.name)} -- ${c.dataType || 'text'}`)
      .join(',\n');
    return `-- View: ${table.schema}.${table.name}\nCREATE OR REPLACE VIEW ${full} AS\nSELECT\n${cols}\nFROM ...;\n`;
  }
  const cols = table.columns || [];
  const pks = cols.filter(c => c.pk);
  const fks = cols.filter(c => Boolean(c.fk));
  const lines = cols.map(col => {
    const parts = [`  ${q(col.name)} ${col.dataType || 'text'}`];
    if (!col.nullable || col.pk) parts.push('NOT NULL');
    if (col.defaultValue) parts.push(`DEFAULT ${col.defaultValue}`);
    if (col.pk && pks.length === 1) parts.push('PRIMARY KEY');
    return parts.join(' ');
  });
  if (pks.length > 1) {
    lines.push(`  PRIMARY KEY (${pks.map(c => q(c.name)).join(', ')})`);
  }
  for (const col of fks) {
    const fk = String(col.fk || '');
    const dot = fk.lastIndexOf('.');
    const refTable = dot > 0 ? fk.slice(0, dot) : fk;
    const refCol = dot > 0 ? fk.slice(dot + 1) : 'id';
    const refFull =
      table.schema && table.schema !== 'main' && !refTable.includes('.')
        ? `${q(table.schema)}.${q(refTable)}`
        : q(refTable);
    lines.push(
      `  CONSTRAINT ${q(`fk_${table.name}_${col.name}`)} FOREIGN KEY (${q(col.name)}) REFERENCES ${refFull} (${q(refCol)})`
    );
  }
  return `CREATE TABLE ${full} (\n${lines.join(',\n')}\n);\n`;
}

function formatSqlQuick(raw) {
  const keywords = [
    'SELECT', 'FROM', 'WHERE', 'GROUP BY', 'ORDER BY', 'HAVING',
    'LIMIT', 'OFFSET', 'LEFT JOIN', 'RIGHT JOIN', 'INNER JOIN', 'JOIN',
    'ON', 'VALUES', 'SET', 'INSERT INTO', 'UPDATE', 'DELETE FROM',
  ];
  let out = String(raw || '').trim().replace(/\s+/g, ' ');
  for (const kw of keywords) {
    const re = new RegExp(`\\b${kw.replace(/ /g, '\\s+')}\\b`, 'gi');
    out = out.replace(re, `\n${kw}`);
  }
  return out.trim();
}

function formatCell(val) {
  if (val === null || val === undefined) return 'NULL';
  if (typeof val === 'object') return JSON.stringify(val);
  return String(val);
}

function parseCellInput(raw, original) {
  if (raw === '' && original === null) return null;
  if (raw.toUpperCase() === 'NULL' && original === null) return null;
  if (typeof original === 'number') {
    const n = Number(raw);
    if (!Number.isNaN(n) && raw.trim() !== '') return n;
  }
  if (typeof original === 'boolean') {
    if (raw.toLowerCase() === 'true') return true;
    if (raw.toLowerCase() === 'false') return false;
  }
  return raw;
}

function nowTimeStr() {
  return new Date().toLocaleTimeString('en-GB', { hour12: false });
}

const DbGridRow = memo(function DbGridRow({ row, rowIndex, columns, changes, deleted, editable, actionsRef }) {
  const [editing, setEditing] = useState(null);
  const closedRef = useRef(true);

  useEffect(() => {
    closedRef.current = true;
    setEditing(null);
  }, [row, editable]);

  const close = (commit) => {
    if (closedRef.current) return;
    closedRef.current = true;
    if (commit) actionsRef.current.stageCellUpdate(rowIndex, editing.colName, editing.value);
    setEditing(null);
  };

  return (
    <tr data-row={rowIndex} className={(rowIndex % 2 ? 'alt' : '') + (deleted ? ' deleted-row' : '')}>
      {editable && (
        <td className="db-row-action">
          <button type="button" className="icon-btn" title="Hapus baris" aria-label={`Hapus baris ${rowIndex + 1}`} onClick={() => actionsRef.current.stageRowDelete(rowIndex)}>
            <Trash2 size={13} />
          </button>
        </td>
      )}
      {row.map((cell, cIdx) => {
        const colName = columns[cIdx];
        const hasChange = Boolean(changes && colName in changes);
        const shown = hasChange ? changes[colName] : cell;
        return (
          <td
            key={cIdx}
            className={(shown === null ? 'is-null ' : '') + (hasChange ? 'is-dirty' : '')}
            onDoubleClick={editable ? () => {
              closedRef.current = false;
              setEditing({ colName, value: shown === null ? '' : formatCell(shown) });
            } : undefined}
          >
            {editing?.colName === colName ? (
              <input
                autoFocus
                aria-label={colName}
                value={editing.value}
                onChange={e => setEditing({ colName, value: e.target.value })}
                onBlur={() => close(true)}
                onKeyDown={e => {
                  if (e.key === 'Enter') close(true);
                  if (e.key === 'Escape') close(false);
                }}
              />
            ) : (
              formatCell(shown)
            )}
          </td>
        );
      })}
    </tr>
  );
});

// Memoized and windowed: only rows near the viewport are in the DOM. With all 1000 rows mounted,
// every keystroke anywhere in the app paid for laying out tens of thousands of nodes.
const DbResultGrid = memo(function DbResultGrid({ result, isTable, editable, pkColumn, stagedEdits, actionsRef }) {
  const scrollRef = useRef(null);
  const { columns, rows } = result;
  const pkIdx = isTable && pkColumn ? columns.indexOf(pkColumn) : -1;
  const staged = useMemo(() => {
    const updates = new Map();
    const deletes = new Set();
    for (const edit of stagedEdits) {
      if (edit.kind === 'update') updates.set(edit.pkVal, edit.changes);
      else if (edit.kind === 'delete') deletes.add(edit.pkVal);
    }
    return { updates, deletes };
  }, [stagedEdits]);

  const [range, setRange] = useState(() => visibleRowRange(0, 600, rows.length));
  const widths = useMemo(() => columnWidths(columns, rows, formatCell), [columns, rows]);
  const totalWidth = widths.reduce((sum, width) => sum + width, editable ? 34 : 0);

  const syncRange = useCallback(() => {
    const el = scrollRef.current;
    if (!el || el.clientHeight === 0) return;
    const next = visibleRowRange(el.scrollTop, el.clientHeight, rows.length);
    // A cell being edited is about to leave the DOM: blur it first so its value is staged.
    const active = document.activeElement;
    if (active?.tagName === 'INPUT' && el.contains(active)) {
      const index = Number(active.closest('tr')?.dataset.row);
      if (index < next.start || index >= next.end) active.blur();
    }
    setRange(prev => (prev.start === next.start && prev.end === next.end ? prev : next));
  }, [rows.length]);

  useLayoutEffect(() => {
    if (scrollRef.current) scrollRef.current.scrollTop = 0;
    syncRange();
  }, [result, syncRange]);

  useEffect(() => {
    const observer = new ResizeObserver(syncRange);
    observer.observe(scrollRef.current);
    return () => observer.disconnect();
  }, [syncRange]);

  const start = Math.min(range.start, rows.length);
  const end = Math.min(range.end, rows.length);

  return (
    <div className="db-table-scroll" ref={scrollRef} onScroll={syncRange}>
      <table className="db-grid-table" style={{ width: `max(100%, ${totalWidth}px)` }} aria-rowcount={rows.length + 1}>
        <colgroup>
          {editable && <col style={{ width: 34 }} />}
          {widths.map((width, cIdx) => <col key={cIdx} style={{ width }} />)}
        </colgroup>
        <thead>
          <tr>
            {editable && <th className="db-row-action" aria-label="Aksi" />}
            {columns.map((col, cIdx) => <th key={cIdx} title={col}>{col}</th>)}
          </tr>
        </thead>
        <tbody>
          {start > 0 && <tr aria-hidden="true" style={{ height: start * DB_ROW_HEIGHT }} />}
          {rows.slice(start, end).map((row, offset) => {
            const rIdx = start + offset;
            return <DbGridRow
              key={rIdx}
              row={row}
              rowIndex={rIdx}
              columns={columns}
              changes={pkIdx >= 0 ? staged.updates.get(row[pkIdx]) : undefined}
              deleted={pkIdx >= 0 && staged.deletes.has(row[pkIdx])}
              editable={editable}
              actionsRef={actionsRef}
            />;
          })}
          {end < rows.length && <tr aria-hidden="true" style={{ height: (rows.length - end) * DB_ROW_HEIGHT }} />}
        </tbody>
      </table>
    </div>
  );
});

export function DbSession({ session, visible, update, focusMode, onToggleFocus }) {
  const profile = session.profile;
  const proto = protocolOf(profile);
  const badge = protocolBadge(profile);
  const readOnly = Boolean(profile.readOnly);

  const [status, setStatus] = useState('Menghubungkan');
  const [errorMsg, setErrorMsg] = useState('');
  const [schemas, setSchemas] = useState([]);
  const [activeSchema, setActiveSchema] = useState('');
  const [tables, setTables] = useState([]);
  const [objectFilter, setObjectFilter] = useState('');
  const [expandedSchemas, setExpandedSchemas] = useState({});
  const [expandedTables, setExpandedTables] = useState({});
  const [selectedTableKey, setSelectedTableKey] = useState('');

  const [rowLimit, setRowLimit] = useState(1000);
  const [pageOffset, setPageOffset] = useState(0);
  const [resultSource, setResultSource] = useState('table'); // 'table' | 'sql' | 'ddl'
  const [activeResult, setActiveResult] = useState(null);
  const [loadingData, setLoadingData] = useState(false);

  const [sqlText, setSqlText] = useState('');
  const [sqlRunning, setSqlRunning] = useState(false);

  const [stagedEdits, setStagedEdits] = useState([]);
  const [applyingEdits, setApplyingEdits] = useState(false);
  const [newRowDraft, setNewRowDraft] = useState(null);
  const [copiedDdl, setCopiedDdl] = useState(false);
  const [actionLog, setActionLog] = useState([]);

  const connectedRef = useRef(false);
  const sourceBeforeDdlRef = useRef('table');

  const pushLog = useCallback((action, message, durationMs = null, isError = false) => {
    setActionLog(prev => [
      {
        id: (prev[0]?.id ?? 0) + 1,
        time: nowTimeStr(),
        action,
        message,
        duration: durationMs === null ? '-' : `${(durationMs / 1000).toFixed(3)} sec`,
        isError,
      },
      ...prev.slice(0, 99),
    ]);
  }, []);

  const selectedTable = useMemo(
    () => tables.find(t => `${t.schema}.${t.name}` === selectedTableKey) || null,
    [tables, selectedTableKey]
  );

  const tablesBySchema = useMemo(() => {
    const q = objectFilter.trim().toLowerCase();
    const map = new Map();
    for (const s of schemas) map.set(s, []);
    for (const t of tables) {
      if (q && !t.name.toLowerCase().includes(q) && !t.schema.toLowerCase().includes(q)) continue;
      if (!map.has(t.schema)) map.set(t.schema, []);
      map.get(t.schema).push(t);
    }
    if (q) {
      for (const [s, list] of map.entries()) {
        if (list.length === 0 && !s.toLowerCase().includes(q)) map.delete(s);
      }
    }
    return map;
  }, [schemas, tables, objectFilter]);

  const loadPage = useCallback(async (tbl, offset, limitVal = rowLimit) => {
    if (!tbl) return;
    setLoadingData(true);
    setErrorMsg('');
    try {
      const resp = await fetch(gatewayUrl('/api/db/page'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          sessionId: session.id,
          schema: tbl.schema,
          table: tbl.name,
          offset,
          limit: limitVal,
        }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal memuat tabel.');
      const data = await resp.json();
      setActiveResult(data);
      setResultSource('table');
      setPageOffset(offset);
      pushLog(
        `SELECT * FROM ${tbl.schema}.${tbl.name} LIMIT ${limitVal}`,
        `${data.rows?.length ?? 0} row(s) returned`,
        data.durationMs
      );
    } catch (err) {
      const msg = err?.message || 'Gagal memuat data tabel.';
      setErrorMsg(msg);
      pushLog(`SELECT ${tbl.schema}.${tbl.name}`, msg, null, true);
    } finally {
      setLoadingData(false);
    }
  }, [pushLog, rowLimit, session.id]);

  const refreshSchema = useCallback(async () => {
    const resp = await fetch(gatewayUrl('/api/db/tables'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ sessionId: session.id }),
    });
    if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal membaca skema.');
    const data = await resp.json();
    const nextSchemas = Array.isArray(data.schemas) ? data.schemas : [];
    const nextTables = Array.isArray(data.tables) ? data.tables : [];
    setSchemas(nextSchemas);
    setTables(nextTables);
    if (data.activeSchema) setActiveSchema(data.activeSchema);
    pushLog('Refresh Schemas', `${nextSchemas.length} schema(s), ${nextTables.length} table(s)`);
    return data;
  }, [pushLog, session.id]);

  const connectDb = useCallback(async () => {
    setStatus('Menghubungkan');
    setErrorMsg('');
    update(session.id, 'Menghubungkan');
    try {
      const resp = await fetch(gatewayUrl('/api/db/connect'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          sessionId: session.id,
          engine: proto,
          host: String(profile.host || '127.0.0.1').trim(),
          port: Number(profile.port || (proto === 'mysql' ? 3306 : 5432)) || 3306,
          database: String(profile.database || (proto === 'sqlite' ? ':memory:' : '')).trim(),
          username: String(profile.username || '').trim(),
          password: String(session.password || ''),
          readOnly,
          useSsh: Boolean(profile.useSsh),
          sshHost: String(profile.sshHost || '').trim(),
          sshPort: Number(profile.sshPort || 22) || 22,
          sshUsername: String(profile.sshUsername || '').trim(),
          sshPassword: String(session.sshPassword || ''),
          sshFingerprint: String(profile.sshFingerprint || '').trim(),
        }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Koneksi database gagal.');
      const data = await resp.json();
      const nextSchemas = Array.isArray(data.schemas) ? data.schemas : [];
      const nextTables = Array.isArray(data.tables) ? data.tables : [];
      const active = data.activeSchema || nextSchemas[0] || '';
      connectedRef.current = true;
      setSchemas(nextSchemas);
      setTables(nextTables);
      setActiveSchema(active);
      if (active) setExpandedSchemas({ [active]: true });
      setStatus('Terhubung');
      update(session.id, 'Terhubung');
      pushLog('Connect', `Connected (${nextSchemas.length} schema, ${nextTables.length} tabel)`);
    } catch (err) {
      const msg = err?.message || 'Gagal menghubungkan ke database.';
      setStatus('Gagal terhubung');
      setErrorMsg(msg);
      update(session.id, 'Gagal terhubung');
      pushLog('Connect', msg, null, true);
    }
  }, [profile, proto, pushLog, readOnly, session.id, session.password, session.sshPassword, update]);

  useEffect(() => {
    connectDb();
    return () => {
      if (connectedRef.current) {
        fetch(gatewayUrl('/api/db/disconnect'), {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ sessionId: session.id }),
        }).catch(() => {});
      }
    };
  }, [connectDb, session.id]);

  const handleSelectSchema = async (schemaName) => {
    setExpandedSchemas(prev => ({ ...prev, [schemaName]: !prev[schemaName] }));
    if (schemaName === activeSchema) return;
    try {
      const resp = await fetch(gatewayUrl('/api/db/use-schema'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ sessionId: session.id, schema: schemaName }),
      });
      if (resp.ok) {
        setActiveSchema(schemaName);
        pushLog(`USE ${schemaName}`, `Active schema: ${schemaName}`);
      }
    } catch {}
  };

  const handleSelectTable = (tbl) => {
    const key = `${tbl.schema}.${tbl.name}`;
    setSelectedTableKey(key);
    setStagedEdits([]);
    setNewRowDraft(null);
    const q = n => quoteIdFor(proto, n);
    const full = tbl.schema && tbl.schema !== 'main' ? `${q(tbl.schema)}.${q(tbl.name)}` : q(tbl.name);
    setSqlText(`SELECT * FROM ${full} LIMIT ${rowLimit};`);
    loadPage(tbl, 0, rowLimit);
  };

  const handleRunSql = async () => {
    if (!sqlText.trim() || sqlRunning) return;
    setSqlRunning(true);
    setErrorMsg('');
    try {
      const resp = await fetch(gatewayUrl('/api/db/query'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ sessionId: session.id, sql: sqlText }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Query gagal.');
      const data = await resp.json();
      setActiveResult(data);
      setResultSource('sql');
      pushLog(
        sqlText.trim().split(/\s+/).slice(0, 6).join(' '),
        data.message || `${data.rows?.length ?? 0} row(s) returned`,
        data.durationMs
      );
      if (data.message && data.columns?.length === 0) {
        await refreshSchema().catch(() => {});
      }
    } catch (err) {
      const msg = err?.message || 'Query gagal dijalankan.';
      setErrorMsg(msg);
      pushLog(sqlText.trim().split(/\s+/).slice(0, 5).join(' '), msg, null, true);
    } finally {
      setSqlRunning(false);
    }
  };

  // MCP: functions run against this component's database session (keyed by session.id on the
  // gateway). Connection settings live in connectDb above and are never part of a call; a
  // read-only profile also refuses writing SQL here, on top of the gateway's own check.
  useEffect(() => {
    if (status !== 'Terhubung') return undefined;
    const postDb = async (path, body) => {
      const resp = await fetch(gatewayUrl(path), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ sessionId: session.id, ...body }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Permintaan database gagal.');
      return resp.json();
    };
    const shapeResult = (data) => ({
      columns: data.columns || [],
      rows: (data.rows || []).slice(0, 100),
      totalRows: data.totalRows ?? null,
      truncated: Boolean(data.truncated) || (data.rows || []).length > 100,
      message: data.message || null,
      durationMs: data.durationMs ?? null,
    });
    return offerRemote(session.id, {
      async call(fn, args) {
        if (fn === 'db.tables') {
          return refreshSchema();
        }
        if (fn === 'db.query') {
          const sql = String(args.sql || '').trim();
          if (!sql) throw new Error('sql wajib diisi.');
          if (sql.length > 20000) throw new Error('sql terlalu panjang.');
          if (readOnly && !looksReadOnlySql(sql)) {
            throw new Error('Profil database ini read-only, jadi query yang mengubah data ditolak.');
          }
          const data = await postDb('/api/db/query', { sql });
          setActiveResult(data);
          setResultSource('sql');
          pushLog(sql.split(/\s+/).slice(0, 6).join(' '), data.message || `${data.rows?.length ?? 0} row(s) returned`, data.durationMs);
          if (data.message && data.columns?.length === 0) {
            await refreshSchema().catch(() => {});
          }
          return shapeResult(data);
        }
        if (fn === 'db.page') {
          const schema = String(args.schema || '');
          const table = String(args.table || '');
          if (!schema || !table) throw new Error('schema dan table wajib diisi.');
          const offset = Math.max(0, Math.floor(Number(args.offset) || 0));
          const limit = Math.min(1000, Math.max(1, Math.floor(Number(args.limit) || rowLimit)));
          const data = await postDb('/api/db/page', { schema, table, offset, limit });
          setActiveResult(data);
          setResultSource('table');
          setPageOffset(offset);
          return shapeResult(data);
        }
        if (fn === 'db.use_schema') {
          const schema = String(args.schema || '');
          if (!schema) throw new Error('schema wajib diisi.');
          await postDb('/api/db/use-schema', { schema });
          setActiveSchema(schema);
          return { activeSchema: schema };
        }
        throw new Error(`Fungsi "${fn}" tidak dikenal untuk sesi database.`);
      },
    });
  }, [status, session.id, readOnly, refreshSchema, pushLog, rowLimit]);

  const pkColumn = useMemo(
    () => selectedTable?.columns?.find(c => c.pk)?.name || '',
    [selectedTable]
  );

  const stageCellUpdate = (rowIndex, colName, nextRaw) => {
    if (!activeResult || resultSource !== 'table' || !pkColumn || readOnly) return;
    const pkIndex = activeResult.columns.indexOf(pkColumn);
    const colIndex = activeResult.columns.indexOf(colName);
    if (pkIndex < 0 || colIndex < 0) return;
    const row = activeResult.rows[rowIndex];
    const pkVal = row[pkIndex];
    const origVal = row[colIndex];
    const nextVal = parseCellInput(nextRaw, origVal);
    if (nextVal === origVal) {
      // Typing the original value back undoes a previously staged change for this cell.
      setStagedEdits(prev => prev.flatMap(e => {
        if (e.kind !== 'update' || e.pkVal !== pkVal || !(colName in e.changes)) return [e];
        const { [colName]: _removed, ...rest } = e.changes;
        return Object.keys(rest).length > 0 ? [{ ...e, changes: rest }] : [];
      }));
        return;
    }
    setStagedEdits(prev => {
      const idx = prev.findIndex(e => e.kind === 'update' && e.pkVal === pkVal);
      if (idx >= 0) {
        const copy = [...prev];
        copy[idx] = { ...copy[idx], changes: { ...copy[idx].changes, [colName]: nextVal } };
        return copy;
      }
      return [...prev, { kind: 'update', pkCol: pkColumn, pkVal, changes: { [colName]: nextVal } }];
    });
  };

  const stageRowDelete = (rowIndex) => {
    if (!activeResult || resultSource !== 'table' || !pkColumn || readOnly) return;
    const pkIndex = activeResult.columns.indexOf(pkColumn);
    if (pkIndex < 0) return;
    const pkVal = activeResult.rows[rowIndex][pkIndex];
    setStagedEdits(prev => {
      if (prev.some(e => e.kind === 'delete' && e.pkVal === pkVal)) return prev;
      return [...prev, { kind: 'delete', pkCol: pkColumn, pkVal }];
    });
  };

  const applyStagedEdits = async () => {
    if (!selectedTable || stagedEdits.length === 0 || applyingEdits) return;
    setApplyingEdits(true);
    setErrorMsg('');
    try {
      const resp = await fetch(gatewayUrl('/api/db/apply'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          sessionId: session.id,
          schema: selectedTable.schema,
          table: selectedTable.name,
          edits: stagedEdits,
        }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal menyimpan perubahan.');
      const data = await resp.json();
      setStagedEdits([]);
      pushLog('Apply Edits', `${data.affected ?? 0} row(s) affected`);
      await refreshSchema().catch(() => {});
      await loadPage(selectedTable, pageOffset, rowLimit);
    } catch (err) {
      const msg = err?.message || 'Gagal menerapkan perubahan.';
      setErrorMsg(msg);
      pushLog('Apply Edits', msg, null, true);
    } finally {
      setApplyingEdits(false);
    }
  };

  const exportCsv = () => {
    if (!activeResult?.columns?.length) return;
    const escapeCsv = v => {
      const s = v === null || v === undefined ? '' : formatCell(v);
      return /[",\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s;
    };
    const lines = [
      activeResult.columns.map(escapeCsv).join(','),
      ...(activeResult.rows || []).map(r => r.map(escapeCsv).join(',')),
    ];
    const blob = new Blob([lines.join('\n')], { type: 'text/csv;charset=utf-8' });
    const a = document.createElement('a');
    a.href = URL.createObjectURL(blob);
    a.download = `${selectedTable?.name || 'query'}.csv`;
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 1000);
  };

  // Return to whatever was shown before: treating a SQL result as the selected table's rows would
  // make it editable and write the edits to the wrong table.
  const toggleDdl = () => {
    if (resultSource === 'ddl') {
      setResultSource(sourceBeforeDdlRef.current);
    } else {
      sourceBeforeDdlRef.current = resultSource;
      setResultSource('ddl');
    }
  };

  const gridActionsRef = useRef(null);
  gridActionsRef.current = { stageCellUpdate, stageRowDelete };

  const ddlText = useMemo(() => generateTableDdl(selectedTable, proto), [selectedTable, proto]);
  const sqlLineCount = useMemo(() => Math.max(6, sqlText.split('\n').length), [sqlText]);

  return (
    <section className="session db-session" style={{ display: visible ? 'flex' : 'none' }}>
      <div className="session-bar">
        <strong>
          {profile.name} <span className={'proto-badge ' + proto}>{badge}</span>
          {readOnly && <span className="db-ro-badge">Read-Only</span>}
        </strong>
        <div className="session-controls">
          <button type="button" onClick={exportCsv} title="Export hasil sebagai CSV" disabled={!activeResult?.columns?.length}>
            <Download size={14} /> CSV
          </button>
          <button type="button" onClick={toggleDdl} disabled={!selectedTable}>
            <Code2 size={14} /> DDL
          </button>
          <button type="button" onClick={() => refreshSchema().catch(() => {})} title="Refresh Navigator Schemas">
            <RefreshCw size={14} />
          </button>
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

      {status !== 'Terhubung' ? (
        <div className="session-message">
          <Database size={30} />
          <h2>{status}</h2>
          <p>{errorMsg || 'Membuka koneksi database…'}</p>
          {status === 'Gagal terhubung' && (
            <button type="button" className="primary" onClick={connectDb}>
              <RefreshCw size={14} /> Coba Hubungkan Ulang
            </button>
          )}
        </div>
      ) : (
        <div className="wb-body">
          {/* Left Navigator Sidebar (SCHEMAS + Information) */}
          <aside className="wb-navigator">
            <div className="wb-nav-title">
              <span>Navigator</span>
              <button type="button" className="icon-btn" onClick={() => refreshSchema().catch(() => {})} title="Refresh schemas">
                <RefreshCw size={13} />
              </button>
            </div>
            <div className="wb-nav-subhead">SCHEMAS</div>
            <div className="wb-nav-filter">
              <input
                type="search"
                placeholder="Filter objects"
                value={objectFilter}
                onChange={e => setObjectFilter(e.target.value)}
              />
            </div>

            <div className="wb-tree">
              {Array.from(tablesBySchema.entries()).map(([schemaName, schemaTables]) => {
                const isSchemaOpen = Boolean(expandedSchemas[schemaName] || objectFilter.trim());
                const isActiveSchema = schemaName === activeSchema;
                const regularTables = schemaTables.filter(t => t.kind !== 'view');
                const viewTables = schemaTables.filter(t => t.kind === 'view');

                return (
                  <div className="wb-schema-node" key={schemaName}>
                    <button
                      type="button"
                      className={'wb-tree-row wb-schema-row' + (isActiveSchema ? ' active-schema' : '')}
                      onClick={() => handleSelectSchema(schemaName)}
                    >
                      {isSchemaOpen ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
                      <Database size={13} />
                      <span className="wb-tree-label">{schemaName}</span>
                      <small>{schemaTables.length}</small>
                    </button>

                    {isSchemaOpen && (
                      <div className="wb-schema-children">
                        <div className="wb-group-label">
                          <Folder size={12} /> <span>Tables ({regularTables.length})</span>
                        </div>
                        {regularTables.map(tbl => {
                          const key = `${tbl.schema}.${tbl.name}`;
                          const isSelected = key === selectedTableKey;
                          const isTableOpen = Boolean(expandedTables[key]);
                          return (
                            <div key={key}>
                              <div className={'wb-tree-row wb-table-row' + (isSelected ? ' selected' : '')}>
                                <button
                                  type="button"
                                  className="wb-caret-btn"
                                  onClick={() => setExpandedTables(p => ({ ...p, [key]: !p[key] }))}
                                  aria-label="Toggle columns"
                                >
                                  {isTableOpen ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
                                </button>
                                <button
                                  type="button"
                                  className="wb-table-select"
                                  onClick={() => handleSelectTable(tbl)}
                                  title={`${key} (${tbl.rows} baris)`}
                                >
                                  <Table2 size={12} />
                                  <span className="wb-tree-label">{tbl.name}</span>
                                  <small>{tbl.rows}</small>
                                </button>
                              </div>
                              {isTableOpen && (
                                <div className="wb-col-tree">
                                  {(tbl.columns || []).map(col => (
                                    <div className="wb-col-row" key={col.name}>
                                      {col.pk && <em className="db-pk">PK</em>}
                                      {col.fk && <em className="db-fk" title={`FK → ${col.fk}`}>FK</em>}
                                      <span>{col.name}</span>
                                      <small>{col.dataType}</small>
                                    </div>
                                  ))}
                                </div>
                              )}
                            </div>
                          );
                        })}

                        {viewTables.length > 0 && (
                          <>
                            <div className="wb-group-label">
                              <Eye size={12} /> <span>Views ({viewTables.length})</span>
                            </div>
                            {viewTables.map(tbl => {
                              const key = `${tbl.schema}.${tbl.name}`;
                              return (
                                <button
                                  key={key}
                                  type="button"
                                  className={'wb-tree-row wb-table-select' + (key === selectedTableKey ? ' selected' : '')}
                                  onClick={() => handleSelectTable(tbl)}
                                >
                                  <Eye size={12} />
                                  <span className="wb-tree-label">{tbl.name}</span>
                                </button>
                              );
                            })}
                          </>
                        )}
                      </div>
                    )}
                  </div>
                );
              })}
            </div>

            <div className="wb-info-box">
              <div className="wb-nav-subhead">Information</div>
              <div className="wb-info-body">
                <div>Schema: <strong className="wb-info-schema">{activeSchema || '(none)'}</strong></div>
                {selectedTable && (
                  <small>{selectedTable.name} · {selectedTable.columns?.length || 0} kolom · {selectedTable.rows} baris</small>
                )}
              </div>
            </div>
          </aside>

          {/* Center Workbench Area: Toolbar + SQL Editor + Result Grid + Action Output */}
          <div className="wb-center">
            <div className="wb-sql-toolbar">
              <button type="button" className="primary" onClick={handleRunSql} disabled={sqlRunning} title="Jalankan SQL (Ctrl+Enter)">
                <Zap size={14} /> {sqlRunning ? 'Menjalankan…' : 'Execute'}
              </button>
              <button type="button" onClick={() => setSqlText(t => formatSqlQuick(t))} title="Rapikan format SQL">
                Format SQL
              </button>
              <select
                aria-label="Row limit"
                value={rowLimit}
                onChange={e => {
                  const next = Number(e.target.value) || 1000;
                  setRowLimit(next);
                  if (selectedTable) loadPage(selectedTable, 0, next);
                }}
              >
                <option value={100}>Limit to 100 rows</option>
                <option value={500}>Limit to 500 rows</option>
                <option value={1000}>Limit to 1000 rows</option>
              </select>
              {!readOnly && resultSource === 'table' && selectedTable?.kind === 'table' && (
                <button
                  type="button"
                  onClick={() => {
                    const draft = {};
                    for (const c of selectedTable.columns) draft[c.name] = '';
                    setNewRowDraft(draft);
                  }}
                >
                  <Plus size={14} /> Baris
                </button>
              )}
              {stagedEdits.length > 0 && (
                <>
                  <button type="button" className="primary" onClick={applyStagedEdits} disabled={applyingEdits}>
                    <Check size={14} /> Apply ({stagedEdits.length})
                  </button>
                  <button type="button" onClick={() => setStagedEdits([])}>
                    <RotateCcw size={14} /> Revert
                  </button>
                </>
              )}
            </div>

            {errorMsg && <div className="db-banner error">{errorMsg}</div>}

            {/* SQL Editor with line numbers */}
            <div className="wb-editor-wrap">
              <div className="wb-gutter" aria-hidden="true">
                {Array.from({ length: sqlLineCount }, (_, i) => (
                  <div key={i}>{i + 1}</div>
                ))}
              </div>
              <textarea
                className="wb-sql-textarea"
                spellCheck={false}
                wrap="off"
                placeholder="Tulis query SQL di sini (Ctrl+Enter untuk menjalankan), atau klik tabel di Navigator…"
                value={sqlText}
                onChange={e => setSqlText(e.target.value)}
                onKeyDown={e => {
                  if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
                    e.preventDefault();
                    handleRunSql();
                  }
                }}
              />
            </div>

            {/* Middle Result Grid or DDL */}
            {resultSource === 'ddl' && selectedTable ? (
              <div className="wb-result-pane">
                <div className="wb-result-head">
                  <strong>DDL: {selectedTable.schema}.{selectedTable.name}</strong>
                  <button
                    type="button"
                    onClick={() => {
                      navigator.clipboard?.writeText(ddlText).then(() => {
                        setCopiedDdl(true);
                        setTimeout(() => setCopiedDdl(false), 1500);
                      });
                    }}
                  >
                    {copiedDdl ? <Check size={13} /> : <Copy size={13} />}
                    {copiedDdl ? 'Tersalin' : 'Salin DDL'}
                  </button>
                </div>
                <pre className="db-ddl-code">{ddlText}</pre>
              </div>
            ) : activeResult?.columns?.length > 0 ? (
              <div className="wb-result-pane">
                <div className="wb-result-head">
                  <span>
                    <strong>Result Grid</strong>
                    <small> · {activeResult.rows?.length ?? 0} / {activeResult.totalRows ?? 0} baris ({activeResult.durationMs} ms)</small>
                  </span>
                  {resultSource === 'table' && selectedTable && (
                    <div className="db-grid-actions">
                      <button
                        type="button"
                        disabled={pageOffset === 0 || loadingData}
                        onClick={() => loadPage(selectedTable, Math.max(0, pageOffset - rowLimit), rowLimit)}
                      >
                        Prev
                      </button>
                      <button
                        type="button"
                        disabled={loadingData || pageOffset + (activeResult.rows?.length || 0) >= (activeResult.totalRows || 0)}
                        onClick={() => loadPage(selectedTable, pageOffset + rowLimit, rowLimit)}
                      >
                        Next
                      </button>
                    </div>
                  )}
                </div>

                {newRowDraft && selectedTable && (
                  <form
                    className="db-insert-bar"
                    onSubmit={e => {
                      e.preventDefault();
                      const values = {};
                      for (const [k, v] of Object.entries(newRowDraft)) {
                        if (String(v).trim() !== '') values[k] = v;
                      }
                      setStagedEdits(prev => [...prev, { kind: 'insert', values }]);
                      setNewRowDraft(null);
                    }}
                  >
                    {selectedTable.columns.map(col => (
                      <input
                        key={col.name}
                        placeholder={`${col.name}${col.pk ? ' (PK)' : ''}`}
                        value={newRowDraft[col.name] ?? ''}
                        onChange={e => setNewRowDraft(d => ({ ...d, [col.name]: e.target.value }))}
                      />
                    ))}
                    <button type="submit" className="primary">Stage Insert</button>
                    <button type="button" onClick={() => setNewRowDraft(null)}>Batal</button>
                  </form>
                )}

                <DbResultGrid
                  result={activeResult}
                  isTable={resultSource === 'table'}
                  editable={!readOnly && resultSource === 'table' && Boolean(pkColumn)}
                  pkColumn={pkColumn}
                  stagedEdits={stagedEdits}
                  actionsRef={gridActionsRef}
                />
              </div>
            ) : null}

            {/* Bottom Action Output Panel */}
            <div className="wb-output-pane">
              <div className="wb-output-head">
                <span>Action Output</span>
                {actionLog.length > 0 && (
                  <button type="button" className="icon-btn" onClick={() => setActionLog([])} title="Clear output">
                    <Trash2 size={12} />
                  </button>
                )}
              </div>
              <div className="wb-output-scroll">
                <table className="wb-output-table">
                  <thead>
                    <tr>
                      <th style={{ width: 38 }}>#</th>
                      <th style={{ width: 82 }}>Time</th>
                      <th>Action</th>
                      <th>Message</th>
                      <th style={{ width: 96 }}>Duration</th>
                    </tr>
                  </thead>
                  <tbody>
                    {actionLog.map(item => (
                      <tr key={item.id} className={item.isError ? 'err' : ''}>
                        <td>{item.id}</td>
                        <td>{item.time}</td>
                        <td>{item.action}</td>
                        <td>{item.message}</td>
                        <td>{item.duration}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </div>
          </div>
        </div>
      )}
    </section>
  );
}
