import React, { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Check,
  Code2,
  Copy,
  Database,
  Download,
  Expand,
  Play,
  Plus,
  RefreshCw,
  RotateCcw,
  Table2,
  Trash2,
} from 'lucide-react';
import { protocolBadge, protocolOf } from './protocols';

const PAGE_SIZE = 50;

function gatewayUrl(path) {
  return new URL(path, window.__RDP_GATEWAY__ || location.href);
}

function quoteSqlId(name) {
  return `"${String(name || '').replace(/"/g, '""')}"`;
}

function generateTableDdl(table) {
  if (!table) return '';
  const full =
    table.schema && table.schema !== 'main'
      ? `${quoteSqlId(table.schema)}.${quoteSqlId(table.name)}`
      : quoteSqlId(table.name);
  if (table.kind === 'view') {
    const cols = (table.columns || [])
      .map(c => `  ${quoteSqlId(c.name)} -- ${c.dataType || 'text'}`)
      .join(',\n');
    return `-- View: ${table.schema}.${table.name}\nCREATE OR REPLACE VIEW ${full} AS\nSELECT\n${cols}\nFROM ...;\n`;
  }
  const cols = table.columns || [];
  const pks = cols.filter(c => c.pk);
  const fks = cols.filter(c => Boolean(c.fk));
  const lines = cols.map(col => {
    const parts = [`  ${quoteSqlId(col.name)} ${col.dataType || 'text'}`];
    if (!col.nullable || col.pk) parts.push('NOT NULL');
    if (col.defaultValue) parts.push(`DEFAULT ${col.defaultValue}`);
    if (col.pk && pks.length === 1) parts.push('PRIMARY KEY');
    return parts.join(' ');
  });
  if (pks.length > 1) {
    lines.push(`  PRIMARY KEY (${pks.map(c => quoteSqlId(c.name)).join(', ')})`);
  }
  for (const col of fks) {
    const fk = String(col.fk || '');
    const dot = fk.lastIndexOf('.');
    const refTable = dot > 0 ? fk.slice(0, dot) : fk;
    const refCol = dot > 0 ? fk.slice(dot + 1) : 'id';
    const refFull =
      table.schema && table.schema !== 'main' && !refTable.includes('.')
        ? `${quoteSqlId(table.schema)}.${quoteSqlId(refTable)}`
        : quoteSqlId(refTable);
    lines.push(
      `  CONSTRAINT ${quoteSqlId(`fk_${table.name}_${col.name}`)} FOREIGN KEY (${quoteSqlId(col.name)}) REFERENCES ${refFull} (${quoteSqlId(refCol)})`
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

export function DbSession({ session, visible, update, focusMode, onToggleFocus }) {
  const profile = session.profile;
  const proto = protocolOf(profile);
  const badge = protocolBadge(profile);
  const readOnly = Boolean(profile.readOnly);

  const [status, setStatus] = useState('Menghubungkan');
  const [errorMsg, setErrorMsg] = useState('');
  const [tables, setTables] = useState([]);
  const [tableFilter, setTableFilter] = useState('');
  const [selectedTableKey, setSelectedTableKey] = useState('');
  const [activeView, setActiveView] = useState('grid'); // 'grid' | 'sql' | 'ddl'
  const [pageOffset, setPageOffset] = useState(0);
  const [gridResult, setGridResult] = useState(null);
  const [gridLoading, setGridLoading] = useState(false);

  const [sqlText, setSqlText] = useState('');
  const [sqlResult, setSqlResult] = useState(null);
  const [sqlRunning, setSqlRunning] = useState(false);

  const [editingCell, setEditingCell] = useState(null); // { rowIndex, colName, value }
  const [stagedEdits, setStagedEdits] = useState([]);
  const [applyingEdits, setApplyingEdits] = useState(false);
  const [newRowDraft, setNewRowDraft] = useState(null);
  const [banner, setBanner] = useState('');
  const [copiedDdl, setCopiedDdl] = useState(false);

  const connectedRef = useRef(false);

  const selectedTable = useMemo(
    () => tables.find(t => `${t.schema}.${t.name}` === selectedTableKey) || null,
    [tables, selectedTableKey]
  );

  const filteredTables = useMemo(() => {
    const q = tableFilter.trim().toLowerCase();
    if (!q) return tables;
    return tables.filter(
      t => t.name.toLowerCase().includes(q) || t.schema.toLowerCase().includes(q)
    );
  }, [tables, tableFilter]);

  const loadPage = useCallback(async (tbl, offset) => {
    if (!tbl) return;
    setGridLoading(true);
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
          limit: PAGE_SIZE,
        }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal memuat tabel.');
      const data = await resp.json();
      setGridResult(data);
      setPageOffset(offset);
    } catch (err) {
      setErrorMsg(err?.message || 'Gagal memuat data tabel.');
    } finally {
      setGridLoading(false);
    }
  }, [session.id]);

  const refreshTables = useCallback(async () => {
    const resp = await fetch(gatewayUrl('/api/db/tables'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ sessionId: session.id }),
    });
    if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal membaca skema.');
    const data = await resp.json();
    const list = Array.isArray(data.tables) ? data.tables : [];
    setTables(list);
    return list;
  }, [session.id]);

  const connectDb = useCallback(async () => {
    setStatus('Menghubungkan');
    setErrorMsg('');
    update(session.id, { state: 'connecting' });
    try {
      const resp = await fetch(gatewayUrl('/api/db/connect'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          sessionId: session.id,
          engine: proto === 'sqlite' ? 'sqlite' : 'postgres',
          host: String(profile.host || '127.0.0.1').trim(),
          port: Number(profile.port || 5432) || 5432,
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
      const list = Array.isArray(data.tables) ? data.tables : [];
      connectedRef.current = true;
      setTables(list);
      setStatus('Terhubung');
      update(session.id, { state: 'connected' });
      if (list.length > 0) {
        const first = list[0];
        const key = `${first.schema}.${first.name}`;
        setSelectedTableKey(key);
        setSqlText(
          first.schema && first.schema !== 'main'
            ? `SELECT * FROM ${quoteSqlId(first.schema)}.${quoteSqlId(first.name)} LIMIT 50;`
            : `SELECT * FROM ${quoteSqlId(first.name)} LIMIT 50;`
        );
        loadPage(first, 0);
      } else {
        setActiveView('sql');
      }
    } catch (err) {
      setStatus('Gagal terhubung');
      setErrorMsg(err?.message || 'Gagal menghubungkan ke database.');
      update(session.id, { state: 'error' });
    }
  }, [loadPage, profile, proto, readOnly, session.id, session.password, session.sshPassword, update]);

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

  const handleSelectTable = (tbl) => {
    const key = `${tbl.schema}.${tbl.name}`;
    setSelectedTableKey(key);
    setStagedEdits([]);
    setEditingCell(null);
    setNewRowDraft(null);
    setActiveView('grid');
    setSqlText(
      tbl.schema && tbl.schema !== 'main'
        ? `SELECT * FROM ${quoteSqlId(tbl.schema)}.${quoteSqlId(tbl.name)} LIMIT 50;`
        : `SELECT * FROM ${quoteSqlId(tbl.name)} LIMIT 50;`
    );
    loadPage(tbl, 0);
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
      setSqlResult(data);
      setActiveView('sql');
      if (data.message && data.columns?.length === 0) {
        const refreshed = await refreshTables().catch(() => null);
        if (refreshed && !selectedTable && refreshed.length > 0) {
          setSelectedTableKey(`${refreshed[0].schema}.${refreshed[0].name}`);
        }
      }
    } catch (err) {
      setErrorMsg(err?.message || 'Query gagal dijalankan.');
    } finally {
      setSqlRunning(false);
    }
  };

  const pkColumn = useMemo(
    () => selectedTable?.columns?.find(c => c.pk)?.name || '',
    [selectedTable]
  );

  const stageCellUpdate = (rowIndex, colName, nextRaw) => {
    if (!gridResult || !pkColumn || readOnly) return;
    const pkIndex = gridResult.columns.indexOf(pkColumn);
    const colIndex = gridResult.columns.indexOf(colName);
    if (pkIndex < 0 || colIndex < 0) return;
    const row = gridResult.rows[rowIndex];
    const pkVal = row[pkIndex];
    const origVal = row[colIndex];
    const nextVal = parseCellInput(nextRaw, origVal);
    if (nextVal === origVal) {
      setEditingCell(null);
      return;
    }
    setStagedEdits(prev => {
      const idx = prev.findIndex(e => e.kind === 'update' && e.pkVal === pkVal);
      if (idx >= 0) {
        const copy = [...prev];
        copy[idx] = {
          ...copy[idx],
          changes: { ...copy[idx].changes, [colName]: nextVal },
        };
        return copy;
      }
      return [
        ...prev,
        { kind: 'update', pkCol: pkColumn, pkVal, changes: { [colName]: nextVal } },
      ];
    });
    setEditingCell(null);
  };

  const stageRowDelete = (rowIndex) => {
    if (!gridResult || !pkColumn || readOnly) return;
    const pkIndex = gridResult.columns.indexOf(pkColumn);
    if (pkIndex < 0) return;
    const pkVal = gridResult.rows[rowIndex][pkIndex];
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
      setBanner(`${data.affected ?? 0} perubahan berhasil disimpan.`);
      setTimeout(() => setBanner(''), 3000);
      await refreshTables().catch(() => {});
      await loadPage(selectedTable, pageOffset);
    } catch (err) {
      setErrorMsg(err?.message || 'Gagal menerapkan perubahan.');
    } finally {
      setApplyingEdits(false);
    }
  };

  const exportCsv = () => {
    const res = activeView === 'sql' ? sqlResult : gridResult;
    if (!res || !res.columns?.length) return;
    const escapeCsv = v => {
      const s = v === null || v === undefined ? '' : String(v);
      return /[",\n]/.test(s) ? `"${s.replace(/"/g, '""')}"` : s;
    };
    const lines = [
      res.columns.map(escapeCsv).join(','),
      ...(res.rows || []).map(r => r.map(escapeCsv).join(',')),
    ];
    const blob = new Blob([lines.join('\n')], { type: 'text/csv;charset=utf-8' });
    const a = document.createElement('a');
    a.href = URL.createObjectURL(blob);
    a.download = `${selectedTable?.name || 'query'}.csv`;
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 1000);
  };

  const ddlText = useMemo(() => generateTableDdl(selectedTable), [selectedTable]);

  return (
    <section className="session db-session" style={{ display: visible ? 'flex' : 'none' }}>
      <div className="session-bar">
        <strong>
          {profile.name} <span className="proto-badge db">{badge}</span>
          {readOnly && <span className="db-ro-badge">Read-Only</span>}
        </strong>
        <div className="session-controls">
          <div className="db-view-tabs">
            <button
              type="button"
              className={activeView === 'grid' ? 'active' : ''}
              onClick={() => setActiveView('grid')}
              disabled={!selectedTable}
            >
              <Table2 size={14} /> Data
            </button>
            <button
              type="button"
              className={activeView === 'sql' ? 'active' : ''}
              onClick={() => setActiveView('sql')}
            >
              <Code2 size={14} /> SQL Editor
            </button>
            <button
              type="button"
              className={activeView === 'ddl' ? 'active' : ''}
              onClick={() => setActiveView('ddl')}
              disabled={!selectedTable}
            >
              DDL
            </button>
          </div>
          <button type="button" onClick={exportCsv} title="Unduh hasil sebagai CSV" disabled={!(activeView === 'sql' ? sqlResult?.columns?.length : gridResult?.columns?.length)}>
            <Download size={14} /> CSV
          </button>
          <button type="button" onClick={() => refreshTables().catch(() => {})} title="Muat ulang daftar tabel">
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
        <div className="db-body">
          <aside className="db-schema-side">
            <div className="db-schema-head">
              <input
                type="search"
                placeholder="Cari tabel…"
                value={tableFilter}
                onChange={e => setTableFilter(e.target.value)}
              />
            </div>
            <div className="db-table-list">
              {filteredTables.length === 0 && (
                <p className="db-empty-hint">
                  {tables.length === 0 ? 'Belum ada tabel. Buat lewat SQL Editor.' : 'Tabel tidak ditemukan.'}
                </p>
              )}
              {filteredTables.map(tbl => {
                const key = `${tbl.schema}.${tbl.name}`;
                const active = key === selectedTableKey;
                return (
                  <button
                    key={key}
                    type="button"
                    className={'db-table-item' + (active ? ' active' : '')}
                    onClick={() => handleSelectTable(tbl)}
                    title={`${key} (${tbl.rows} baris)`}
                  >
                    <Table2 size={14} />
                    <span className="db-table-name">
                      {tbl.schema !== 'main' && tbl.schema !== 'public' ? `${tbl.schema}.` : ''}
                      {tbl.name}
                    </span>
                    <small>{tbl.rows}</small>
                  </button>
                );
              })}
            </div>
            {selectedTable && (
              <div className="db-col-list">
                <div className="db-col-title">Kolom ({selectedTable.columns.length})</div>
                {selectedTable.columns.map(col => (
                  <div className="db-col-item" key={col.name}>
                    <span className="db-col-name">
                      {col.pk && <em className="db-pk">PK</em>}
                      {col.fk && <em className="db-fk" title={`FK → ${col.fk}`}>FK</em>}
                      {col.name}
                    </span>
                    <small>{col.dataType || 'text'}</small>
                  </div>
                ))}
              </div>
            )}
          </aside>

          <div className="db-main">
            {errorMsg && <div className="db-banner error">{errorMsg}</div>}
            {banner && <div className="db-banner ok">{banner}</div>}

            {activeView === 'grid' && selectedTable && (
              <div className="db-grid-wrap">
                <div className="db-grid-toolbar">
                  <span>
                    <strong>{selectedTable.name}</strong>
                    {gridResult && (
                      <small>
                        {' '}· {gridResult.totalRows ?? 0} baris ({gridResult.durationMs} ms)
                      </small>
                    )}
                  </span>
                  <div className="db-grid-actions">
                    {!readOnly && selectedTable.kind === 'table' && (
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
                          <Check size={14} /> Simpan ({stagedEdits.length})
                        </button>
                        <button type="button" onClick={() => setStagedEdits([])}>
                          <RotateCcw size={14} /> Batal
                        </button>
                      </>
                    )}
                    <button
                      type="button"
                      disabled={pageOffset === 0 || gridLoading}
                      onClick={() => loadPage(selectedTable, Math.max(0, pageOffset - PAGE_SIZE))}
                    >
                      Prev
                    </button>
                    <button
                      type="button"
                      disabled={
                        gridLoading ||
                        !gridResult ||
                        pageOffset + (gridResult.rows?.length || 0) >= (gridResult.totalRows || 0)
                      }
                      onClick={() => loadPage(selectedTable, pageOffset + PAGE_SIZE)}
                    >
                      Next
                    </button>
                  </div>
                </div>

                {newRowDraft && (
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

                <div className="db-table-scroll">
                  <table className="db-grid-table">
                    <thead>
                      <tr>
                        {!readOnly && pkColumn && <th style={{ width: 42 }}>#</th>}
                        {(gridResult?.columns || []).map(col => (
                          <th key={col}>{col}</th>
                        ))}
                      </tr>
                    </thead>
                    <tbody>
                      {(gridResult?.rows || []).map((row, rIdx) => {
                        const pkIdx = pkColumn ? gridResult.columns.indexOf(pkColumn) : -1;
                        const pkVal = pkIdx >= 0 ? row[pkIdx] : null;
                        const isDeleted =
                          pkIdx >= 0 && stagedEdits.some(e => e.kind === 'delete' && e.pkVal === pkVal);
                        const stagedUpdate =
                          pkIdx >= 0 ? stagedEdits.find(e => e.kind === 'update' && e.pkVal === pkVal) : null;
                        return (
                          <tr key={rIdx} className={isDeleted ? 'deleted-row' : ''}>
                            {!readOnly && pkColumn && (
                              <td>
                                <button
                                  type="button"
                                  className="icon-btn"
                                  title="Tandai hapus baris"
                                  onClick={() => stageRowDelete(rIdx)}
                                >
                                  <Trash2 size={13} />
                                </button>
                              </td>
                            )}
                            {row.map((cell, cIdx) => {
                              const colName = gridResult.columns[cIdx];
                              const hasChange = stagedUpdate && colName in stagedUpdate.changes;
                              const shown = hasChange ? stagedUpdate.changes[colName] : cell;
                              const isEditing =
                                editingCell && editingCell.rowIndex === rIdx && editingCell.colName === colName;
                              return (
                                <td
                                  key={colName}
                                  className={(shown === null ? 'is-null ' : '') + (hasChange ? 'is-dirty' : '')}
                                  onDoubleClick={() => {
                                    if (!readOnly && pkColumn) {
                                      setEditingCell({
                                        rowIndex: rIdx,
                                        colName,
                                        value: shown === null ? '' : String(shown),
                                      });
                                    }
                                  }}
                                >
                                  {isEditing ? (
                                    <input
                                      autoFocus
                                      value={editingCell.value}
                                      onChange={e => setEditingCell(c => ({ ...c, value: e.target.value }))}
                                      onBlur={() => stageCellUpdate(rIdx, colName, editingCell.value)}
                                      onKeyDown={e => {
                                        if (e.key === 'Enter') stageCellUpdate(rIdx, colName, editingCell.value);
                                        if (e.key === 'Escape') setEditingCell(null);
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
                      })}
                    </tbody>
                  </table>
                </div>
              </div>
            )}

            {activeView === 'sql' && (
              <div className="db-sql-wrap">
                <div className="db-sql-bar">
                  <button type="button" className="primary" onClick={handleRunSql} disabled={sqlRunning}>
                    <Play size={14} /> {sqlRunning ? 'Menjalankan…' : 'Jalankan SQL'}
                  </button>
                  <button type="button" onClick={() => setSqlText(t => formatSqlQuick(t))}>
                    Format SQL
                  </button>
                  {sqlResult && (
                    <small>
                      {sqlResult.durationMs} ms · {sqlResult.totalRows ?? 0} baris
                      {sqlResult.message ? ` · ${sqlResult.message}` : ''}
                    </small>
                  )}
                </div>
                <textarea
                  className="db-sql-editor"
                  spellCheck={false}
                  placeholder="Tulis query SQL di sini (Ctrl+Enter untuk menjalankan)…"
                  value={sqlText}
                  onChange={e => setSqlText(e.target.value)}
                  onKeyDown={e => {
                    if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
                      e.preventDefault();
                      handleRunSql();
                    }
                  }}
                />
                {sqlResult && sqlResult.columns?.length > 0 && (
                  <div className="db-table-scroll">
                    <table className="db-grid-table">
                      <thead>
                        <tr>
                          {sqlResult.columns.map(col => (
                            <th key={col}>{col}</th>
                          ))}
                        </tr>
                      </thead>
                      <tbody>
                        {sqlResult.rows.map((row, idx) => (
                          <tr key={idx}>
                            {row.map((cell, cIdx) => (
                              <td key={cIdx} className={cell === null ? 'is-null' : ''}>
                                {formatCell(cell)}
                              </td>
                            ))}
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  </div>
                )}
              </div>
            )}

            {activeView === 'ddl' && selectedTable && (
              <div className="db-ddl-wrap">
                <div className="db-sql-bar">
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
                    {copiedDdl ? <Check size={14} /> : <Copy size={14} />}
                    {copiedDdl ? 'Tersalin' : 'Salin DDL'}
                  </button>
                </div>
                <pre className="db-ddl-code">{ddlText}</pre>
              </div>
            )}
          </div>
        </div>
      )}
    </section>
  );
}
