import React, { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { ArrowDown, ArrowUp } from 'lucide-react';
import { DB_ROW_HEIGHT, columnWidths, visibleRowRange } from './rowWindow';

export function formatCell(value) {
  if (value === null || value === undefined) return 'NULL';
  if (typeof value === 'object') return JSON.stringify(value);
  return String(value);
}

/** The gateway names binary values instead of sending them, so they cannot be edited as text. */
export const isBinary = value => typeof value === 'string' && /^<blob \d+ bytes>$/.test(value);

export function parseCellInput(raw, original) {
  if (original === null && (raw === '' || raw.toUpperCase() === 'NULL')) return null;
  if (typeof original === 'number' && raw.trim() !== '') {
    const number = Number(raw);
    if (String(number) === raw.trim()) return number;
  }
  if (typeof original === 'boolean' && /^(true|false)$/i.test(raw)) return raw.toLowerCase() === 'true';
  return raw;
}

const DbGridRow = memo(function DbGridRow({ row, rowId, number, columns, changes, state, selected, editable, actionsRef }) {
  const [editing, setEditing] = useState(null);
  const closed = useRef(true);

  useEffect(() => {
    closed.current = true;
    setEditing(null);
  }, [row, editable]);

  const close = (commit) => {
    if (closed.current) return;
    closed.current = true;
    if (commit) actionsRef.current.changeCell(rowId, editing.column, parseCellInput(editing.value, row[editing.column]));
    setEditing(null);
  };

  return (
    <tr data-number={number} className={[number % 2 ? '' : 'alt', state, selected ? 'is-selected' : ''].filter(Boolean).join(' ')}>
      <th scope="row" className="db-row-head" onClick={e => actionsRef.current.selectRow(rowId, e)} onContextMenu={e => actionsRef.current.menu(e, rowId, -1)}>{state === 'new-row' ? '*' : number}</th>
      {row.map((cell, column) => {
        const changed = Boolean(changes && columns[column] in changes);
        const shown = changed ? changes[columns[column]] : cell;
        return (
          <td
            key={column}
            className={(shown === null ? 'is-null ' : '') + (changed ? 'is-dirty' : '')}
            onClick={e => actionsRef.current.selectRow(rowId, e, column)}
            onContextMenu={e => actionsRef.current.menu(e, rowId, column)}
            onDoubleClick={() => {
              // A one-line field would drop the line breaks.
              if (!editable || isBinary(shown) || /[\r\n]/.test(formatCell(shown))) {
                actionsRef.current.viewCell(rowId, column);
                return;
              }
              closed.current = false;
              setEditing({ column, value: shown === null ? '' : formatCell(shown) });
            }}
          >
            {editing?.column === column ? (
              <input
                autoFocus
                aria-label={columns[column]}
                value={editing.value}
                onChange={e => setEditing({ column, value: e.target.value })}
                onBlur={() => close(true)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') close(true);
                  if (e.key === 'Escape') close(false);
                }}
              />
            ) : formatCell(shown).slice(0, 300)}
          </td>
        );
      })}
    </tr>
  );
});

/**
 * Rows of a result. `view` lists what is shown: [{id, row, changes, state}], already filtered and
 * sorted. Memoized and windowed: only rows near the viewport are in the DOM, because laying out
 * thousands of them would slow down every keystroke in the app.
 */
export const DbGrid = memo(function DbGrid({ columns, rows, view, sort, selected, editable, actionsRef }) {
  const scroller = useRef(null);
  const [range, setRange] = useState(() => visibleRowRange(0, 600, view.length));
  const widths = useMemo(() => columnWidths(columns, rows, formatCell), [columns, rows]);
  const totalWidth = widths.reduce((sum, width) => sum + width, 52);

  const syncRange = useCallback(() => {
    const el = scroller.current;
    if (!el || el.clientHeight === 0) return;
    const next = visibleRowRange(el.scrollTop, el.clientHeight, view.length);
    // A cell being edited is about to leave the DOM: blur it first so its value is kept.
    const active = document.activeElement;
    if (active?.tagName === 'INPUT' && el.contains(active)) {
      const index = Number(active.closest('tr')?.dataset.number) - 1;
      if (index < next.start || index >= next.end) active.blur();
    }
    setRange(prev => (prev.start === next.start && prev.end === next.end ? prev : next));
  }, [view.length]);

  useLayoutEffect(() => {
    if (scroller.current) scroller.current.scrollTop = 0;
  }, [rows]);
  useLayoutEffect(syncRange, [rows, syncRange]);

  useEffect(() => {
    const observer = new ResizeObserver(syncRange);
    observer.observe(scroller.current);
    return () => observer.disconnect();
  }, [syncRange]);

  const start = Math.min(range.start, view.length);
  const end = Math.min(range.end, view.length);

  return (
    <div className="db-table-scroll" ref={scroller} onScroll={syncRange}>
      <table className="db-grid-table" style={{ width: totalWidth }} aria-rowcount={view.length + 1}>
        <colgroup>
          <col style={{ width: 52 }} />
          {widths.map((width, i) => <col key={i} style={{ width }} />)}
        </colgroup>
        <thead>
          <tr>
            <th className="db-row-head" aria-label="Baris" />
            {columns.map((column, i) => (
              <th key={i} title={column} aria-sort={sort?.column === i ? (sort.down ? 'descending' : 'ascending') : 'none'}>
                <button type="button" onClick={() => actionsRef.current.sortBy(i)}>
                  <span>{column}</span>
                  {sort?.column === i && (sort.down ? <ArrowDown size={11} /> : <ArrowUp size={11} />)}
                </button>
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {start > 0 && <tr aria-hidden="true" style={{ height: start * DB_ROW_HEIGHT }} />}
          {view.slice(start, end).map(({ id, row, changes, state }, offset) => (
            <DbGridRow
              key={id}
              row={row}
              rowId={id}
              number={start + offset + 1}
              columns={columns}
              changes={changes}
              state={state}
              selected={selected.has(id)}
              editable={editable}
              actionsRef={actionsRef}
            />
          ))}
          {end < view.length && <tr aria-hidden="true" style={{ height: (view.length - end) * DB_ROW_HEIGHT }} />}
        </tbody>
      </table>
    </div>
  );
});
