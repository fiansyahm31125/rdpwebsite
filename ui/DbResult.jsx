import React, { memo, useEffect, useMemo, useRef, useState } from 'react';
import { Check, ChevronLeft, ChevronRight, Download, Minus, Plus, RefreshCw, RotateCcw } from 'lucide-react';
import { DbGrid, formatCell, isBinary, parseCellInput } from './DbGrid';
import { resultText } from './dbCatalog';

export function downloadText(name, text, type = 'text/plain') {
  const link = document.createElement('a');
  link.href = URL.createObjectURL(new Blob(Array.isArray(text) ? text : [text], { type: `${type};charset=utf-8` }));
  link.download = name;
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 60_000);
}

const NO_EDITS = { changes: {}, removed: [], added: [] };

export const hasEdits = ({ edits }) => Boolean(edits && (Object.keys(edits.changes).length || edits.removed.length || edits.added.length));

/** What the gateway needs to save the edits of a result. */
export function editList({ data, edits, keys }) {
  const keyOf = (id) => {
    const row = data.rows[id];
    return Object.fromEntries(keys.map(name => [name, row[data.columns.indexOf(name)]]));
  };
  return [
    ...edits.removed.map(id => ({ kind: 'delete', key: keyOf(id) })),
    ...Object.entries(edits.changes)
      .filter(([id]) => !edits.removed.includes(Number(id)))
      .map(([id, changes]) => ({ kind: 'update', key: keyOf(id), changes })),
    ...edits.added.map(({ values }) => ({ kind: 'insert', values })),
  ];
}

const collator = new Intl.Collator(undefined, { numeric: true });
function compare(a, b) {
  if (a === null || b === null) return a === b ? 0 : a === null ? -1 : 1;
  const x = Number(a);
  const y = Number(b);
  if (a !== '' && b !== '' && !Number.isNaN(x) && !Number.isNaN(y)) return x - y;
  return collator.compare(formatCell(a), formatCell(b));
}

/**
 * One result: grid, form or field types, with filter, sorting, export and, for rows of a table
 * with a primary key, editing. `result` is {id, data, source, keys, page, edits}.
 */
export const DbResult = memo(function DbResult({ engine, result, busy, onEdit, onApply, onReload, onPage, onMenu, onView }) {
  const { data, source, keys, page } = result;
  const { columns, rows } = data;
  const edits = result.edits ?? NO_EDITS;
  const editable = Boolean(keys) && !busy;
  const [mode, setMode] = useState('grid');
  const [filter, setFilter] = useState('');
  const [sort, setSort] = useState(null);
  const [selected, setSelected] = useState(() => new Set());
  const [record, setRecord] = useState(0);
  const lastSelected = useRef(null);

  const view = useMemo(() => {
    const wanted = filter.trim().toLowerCase();
    let ids = rows.map((_, id) => id);
    if (wanted) ids = ids.filter(id => rows[id].some(value => formatCell(value).toLowerCase().includes(wanted)));
    if (sort) ids.sort((a, b) => compare(rows[a][sort.column], rows[b][sort.column]) * (sort.down ? -1 : 1));
    const removed = new Set(edits.removed);
    return [
      ...ids.map(id => ({ id, row: rows[id], changes: edits.changes[id], state: removed.has(id) ? 'deleted-row' : '' })),
      ...edits.added.map(({ id, values }) => ({ id, row: columns.map(name => values[name] ?? null), changes: undefined, state: 'new-row' })),
    ];
  }, [rows, columns, filter, sort, edits]);

  const edit = change => onEdit(result.id, previous => change(previous ?? NO_EDITS));
  const valueAt = ({ row, changes }, column) => (changes && columns[column] in changes ? changes[columns[column]] : row[column]);

  const changeCell = (id, column, value) => {
    const name = columns[column];
    edit((previous) => {
      if (typeof id === 'string') {
        return { ...previous, added: previous.added.map(row => (row.id === id ? { ...row, values: { ...row.values, [name]: value } } : row)) };
      }
      const changes = { ...previous.changes };
      const row = { ...changes[id] };
      if (value === rows[id][column]) delete row[name]; // typed back to what it was
      else row[name] = value;
      if (Object.keys(row).length) changes[id] = row;
      else delete changes[id];
      return { ...previous, changes };
    });
  };
  const removeRows = (ids) => {
    edit(previous => ({
      ...previous,
      added: previous.added.filter(row => !ids.includes(row.id)),
      removed: [...new Set([...previous.removed, ...ids.filter(id => typeof id === 'number')])],
    }));
    setSelected(new Set());
  };
  const addRow = () => {
    edit(previous => ({ ...previous, added: [...previous.added, { id: `new-${Date.now()}-${previous.added.length}`, values: {} }] }));
    setRecord(view.length);
  };
  const root = useRef(null);
  useEffect(() => {
    const scroller = root.current?.querySelector('.db-table-scroll');
    if (edits.added.length && scroller) scroller.scrollTop = scroller.scrollHeight;
  }, [edits.added.length]);
  const chosen = view.filter(item => selected.has(item.id));
  const shownRows = items => items.map(item => columns.map((_, i) => valueAt(item, i)));
  const asText = (format, items) => resultText(engine, format, { columns, rows: shownRows(items), name: source });

  const actionsRef = useRef(null);
  actionsRef.current = {
    changeCell,
    sortBy: column => setSort(previous => (previous?.column !== column ? { column, down: false } : previous.down ? null : { column, down: true })),
    selectRow(id, event) {
      const at = view.findIndex(item => item.id === id);
      const from = view.findIndex(item => item.id === lastSelected.current);
      setRecord(at);
      if (event.shiftKey && from >= 0) {
        setSelected(new Set(view.slice(Math.min(at, from), Math.max(at, from) + 1).map(item => item.id)));
        return;
      }
      lastSelected.current = id;
      setSelected((previous) => {
        if (!event.ctrlKey && !event.metaKey) return new Set([id]);
        const next = new Set(previous);
        if (!next.delete(id)) next.add(id);
        return next;
      });
    },
    viewCell(id, column) {
      const item = view.find(entry => entry.id === id);
      const value = valueAt(item, column);
      onView({
        title: columns[column], value,
        save: editable && !isBinary(value) ? text => changeCell(id, column, parseCellInput(text, item.row[column])) : null,
      });
    },
    menu(event, id, column) {
      const item = view.find(entry => entry.id === id);
      const items = selected.has(id) ? chosen : [item];
      if (!selected.has(id)) setSelected(new Set([id]));
      const copy = text => navigator.clipboard?.writeText(text).catch(() => {});
      onMenu(event, [
        column >= 0 && { label: 'Salin nilai', run: () => copy(formatCell(valueAt(item, column))) },
        column >= 0 && { label: 'Buka nilai', run: () => actionsRef.current.viewCell(id, column) },
        { label: `Salin baris (${items.length})`, run: () => copy(shownRows(items).map(row => row.map(formatCell).join('\t')).join('\n')) },
        { label: 'Salin sebagai INSERT', run: () => copy(asText('sql', items)) },
        { label: 'Salin sebagai JSON', run: () => copy(asText('json', items)) },
        editable && column >= 0 && !isBinary(valueAt(item, column)) && '-',
        editable && column >= 0 && !isBinary(valueAt(item, column)) && { label: 'Isi dengan NULL', run: () => changeCell(id, column, null) },
        editable && { label: `Hapus baris (${items.length})`, danger: true, run: () => removeRows(items.map(entry => entry.id)) },
      ]);
    },
  };

  const save = (format) => {
    const type = { csv: 'text/csv', json: 'application/json', sql: 'application/sql' }[format];
    // The mark makes Excel read the file as UTF-8.
    downloadText(`${source?.name || 'hasil'}.${format}`, [format === 'csv' ? '\ufeff' : '', asText(format, view)], type);
  };
  const shown = view[Math.min(record, view.length - 1)];
  const dirty = hasEdits(result);
  const count = Object.keys(edits.changes).length + edits.removed.length + edits.added.length;

  return <div className="db-result" ref={root}>
    <div className="db-result-bar">
      <div className="db-view-tabs" role="group" aria-label="Tampilan hasil">
        {[['grid', 'Result Grid'], ['form', 'Form Editor'], ['types', 'Field Types']].map(([id, label]) => (
          <button key={id} type="button" className={mode === id ? 'active' : ''} aria-pressed={mode === id} onClick={() => setMode(id)}>{label}</button>
        ))}
      </div>
      <input type="search" aria-label="Filter baris" placeholder="Filter baris" value={filter} onChange={e => setFilter(e.target.value)} />
      {editable && <>
        <button type="button" className="icon-btn" onClick={addRow} title="Tambah baris" aria-label="Tambah baris"><Plus size={14} /></button>
        <button type="button" className="icon-btn" onClick={() => removeRows([...selected])} disabled={!selected.size} title="Hapus baris terpilih" aria-label="Hapus baris terpilih"><Minus size={14} /></button>
      </>}
      <button type="button" className="icon-btn" onClick={() => onReload(result.id)} disabled={busy} title="Muat ulang" aria-label="Muat ulang"><RefreshCw size={13} /></button>
      <button type="button" className="icon-btn" title="Ekspor baris yang tampil" aria-label="Ekspor baris yang tampil"
        onClick={e => onMenu(e, [['csv', 'CSV'], ['json', 'JSON'], ['sql', 'SQL INSERT']].map(([format, label]) => ({ label: `Ekspor ke ${label}`, run: () => save(format) })))}><Download size={14} /></button>
      <span className="db-result-count">
        {filter ? `${view.length} dari ` : ''}{page ? `${page.offset + (rows.length ? 1 : 0)}–${page.offset + rows.length} dari ${data.totalRows ?? '?'}` : rows.length} baris · {data.durationMs} ms
        {data.truncated && ' · terpotong'}
      </span>
      {page && <>
        <button type="button" className="icon-btn" aria-label="Halaman sebelumnya" title="Halaman sebelumnya" disabled={busy || page.offset === 0} onClick={() => onPage(result.id, Math.max(0, page.offset - page.limit))}><ChevronLeft size={14} /></button>
        <button type="button" className="icon-btn" aria-label="Halaman berikutnya" title="Halaman berikutnya" disabled={busy || page.offset + rows.length >= (data.totalRows ?? 0)} onClick={() => onPage(result.id, page.offset + page.limit)}><ChevronRight size={14} /></button>
      </>}
    </div>
    {mode === 'grid' && <DbGrid columns={columns} rows={rows} view={view} sort={sort} selected={selected} editable={editable} actionsRef={actionsRef} />}
    {mode === 'types' && <div className="db-table-scroll"><table className="wb-output-table">
      <thead><tr><th>#</th><th>Field</th><th>Type</th><th>Key</th></tr></thead>
      <tbody>{columns.map((name, i) => <tr key={i}><td>{i + 1}</td><td>{name}</td><td>{data.columnTypes?.[i] || source?.columns?.find(c => c.name === name)?.dataType || '-'}</td><td>{source?.columns?.find(c => c.name === name)?.pk ? 'PK' : ''}</td></tr>)}</tbody>
    </table></div>}
    {mode === 'form' && <div className="db-form">
      {!shown ? <p className="db-empty-hint">Tidak ada baris.</p> : <>
        <div className="db-form-nav">
          <button type="button" disabled={record <= 0} onClick={() => setRecord(r => Math.max(0, r - 1))}><ChevronLeft size={14} /> Sebelumnya</button>
          <span>{Math.min(record, view.length - 1) + 1} / {view.length}</span>
          <button type="button" disabled={record >= view.length - 1} onClick={() => setRecord(r => r + 1)}>Berikutnya <ChevronRight size={14} /></button>
        </div>
        {columns.map((name, i) => {
          const value = valueAt(shown, i);
          // A textarea turns every line break into \n, which must not count as a change.
          const text = value === null ? '' : formatCell(value).replace(/\r\n?/g, '\n');
          return <label key={`${shown.id}-${i}`}><span>{name}</span>
            <textarea rows={Math.min(8, text.split('\n').length)} defaultValue={text} key={text} placeholder={value === null ? 'NULL' : ''} readOnly={!editable || isBinary(value)}
              onBlur={e => { if (e.target.value !== text) changeCell(shown.id, i, parseCellInput(e.target.value, shown.row[i])); }} />
          </label>;
        })}
      </>}
    </div>}
    <div className="db-result-foot">
      <span>{keys ? (dirty ? `${count} baris berubah, belum disimpan` : 'Klik dua kali sel untuk mengubah') : result.lockedReason || 'Hanya baca'}</span>
      {dirty && <>
        <button type="button" onClick={() => onEdit(result.id, () => null)} disabled={busy}><RotateCcw size={13} /> Revert</button>
        <button type="button" className="primary" onClick={() => onApply(result.id)} disabled={busy}><Check size={13} /> Apply</button>
      </>}
    </div>
  </div>;
});
