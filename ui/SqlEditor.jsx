import React, { memo, useEffect, useImperativeHandle, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { ChevronDown, ChevronUp, X } from 'lucide-react';
import { completions, toggleComment, tokenizeSql } from './sqlTools';

// Colouring rebuilds the whole text; beyond this it would make typing lag.
const COLOUR_LIMIT = 60_000;

const Line = memo(function Line({ parts, number, starts }) {
  return <div className={'sql-line' + (starts ? ' starts' : '')} data-n={number}>
    {parts.map(([type, text], i) => (type ? <span key={i} className={'sql-' + type}>{text}</span> : text))}
    {'\n'}
  </div>;
}, (a, b) => a.number === b.number && a.starts === b.starts && a.parts.length === b.parts.length
  && a.parts.every((part, i) => part[0] === b.parts[i][0] && part[1] === b.parts[i][1]));

/** One [type, text] list per line. */
function colourLines(text, engine) {
  const lines = [[]];
  for (const { type, start, end } of tokenizeSql(text, engine)) {
    const shown = ['space', 'symbol', 'word'].includes(type) ? '' : type;
    text.slice(start, end).split('\n').forEach((piece, i) => {
      if (i) lines.push([]);
      if (piece) lines.at(-1).push([shown, piece]);
    });
  }
  return lines;
}

function findMatches(text, query, matchCase) {
  if (!query) return [];
  const pattern = new RegExp(query.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'), matchCase ? 'g' : 'gi');
  return [...text.matchAll(pattern)].map(match => match.index);
}

/**
 * SQL text area with colours, line numbers, find and replace, and suggestions. The textarea does
 * the editing; the coloured text lies behind it and must keep exactly the same metrics.
 */
export const SqlEditor = memo(function SqlEditor({ ref, value, onChange, engine, statements, catalog, wrap, finding, onCloseFind, actionsRef }) {
  const area = useRef(null);
  const layer = useRef(null);
  const leaveOnTab = useRef(false);
  const [suggest, setSuggest] = useState(null);
  const [query, setQuery] = useState('');
  const [replacement, setReplacement] = useState('');
  const [matchCase, setMatchCase] = useState(false);
  const [current, setCurrent] = useState(0);
  const coloured = value.length <= COLOUR_LIMIT;
  const lines = useMemo(() => (coloured ? colourLines(value, engine) : null), [value, engine, coloured]);
  const starts = useMemo(() => {
    const found = new Set();
    if (!coloured) return found;
    let line = 1;
    let at = 0;
    for (const { start } of statements) {
      for (; at < start; at += 1) if (value[at] === '\n') line += 1;
      found.add(line);
    }
    return found;
  }, [statements, value, coloured]);
  const matches = useMemo(() => (finding ? findMatches(value, query, matchCase) : []), [finding, value, query, matchCase]);
  const active = matches.length ? Math.min(current, matches.length - 1) : -1;

  // Goes through the browser's own editing, so Ctrl+Z also undoes what a button changed.
  const replaceRange = (from, to, text, select = false) => {
    const el = area.current;
    el.focus();
    el.setSelectionRange(from, to);
    const done = text ? document.execCommand('insertText', false, text) : document.execCommand('delete');
    if (!done && from !== to + (text ? 0 : 1)) {
      el.setRangeText(text, from, to, 'end');
      onChange(el.value);
    }
    if (select) el.setSelectionRange(from, from + text.length);
  };

  useImperativeHandle(ref, () => ({
    selection: () => ({ start: area.current.selectionStart, end: area.current.selectionEnd }),
    /** Rewrites the selected text, or everything when nothing is selected. */
    transform(change) {
      const el = area.current;
      const all = el.selectionStart === el.selectionEnd;
      const from = all ? 0 : el.selectionStart;
      const to = all ? el.value.length : el.selectionEnd;
      const next = change(el.value.slice(from, to));
      if (next !== el.value.slice(from, to)) replaceRange(from, to, next, !all);
    },
    comment() {
      const el = area.current;
      const from = el.value.lastIndexOf('\n', el.selectionStart - 1) + 1;
      const newline = el.value.indexOf('\n', Math.max(el.selectionStart, el.selectionEnd - 1));
      const to = newline < 0 ? el.value.length : newline;
      replaceRange(from, to, toggleComment(el.value.slice(from, to)), true);
    },
    insert: text => replaceRange(area.current.selectionStart, area.current.selectionEnd, text),
    focus: () => area.current.focus(),
  }));

  const suggestAt = (text, position, forced) => {
    const word = /[\p{L}_][\p{L}\p{N}_$]*$/u.exec(text.slice(0, position))?.[0] ?? '';
    if (!coloured || (!forced && word.length < 2 && text[position - word.length - 1] !== '.')) return setSuggest(null);
    const found = completions(text, position, catalog, engine);
    if (!found?.items.length) return setSuggest(null);
    const before = text.slice(0, found.from).split('\n');
    const line = layer.current?.children[before.length - 1];
    return setSuggest({
      ...found, index: 0, position,
      top: (line?.offsetTop ?? 0) + 20,
      left: before.at(-1).replaceAll('\t', '    ').length,
    });
  };

  const accept = (item) => {
    const plain = item.kind === 'keyword' || item.kind === 'alias' || /^[a-z_][a-z0-9_]*$/.test(item.label)
      || (engine !== 'postgres' && /^[A-Za-z_][A-Za-z0-9_]*$/.test(item.label));
    const mark = engine === 'mysql' ? '`' : '"';
    replaceRange(suggest.from, suggest.position, plain ? item.label : mark + item.label.replaceAll(mark, mark + mark) + mark);
    setSuggest(null);
  };

  const onKeyDown = (e) => {
    const command = e.ctrlKey || e.metaKey;
    if (suggest) {
      const step = { ArrowDown: 1, ArrowUp: -1 }[e.key];
      if (step) {
        e.preventDefault();
        setSuggest(s => ({ ...s, index: (s.index + step + s.items.length) % s.items.length }));
        return;
      }
      if ((e.key === 'Enter' && !command) || e.key === 'Tab') {
        e.preventDefault();
        accept(suggest.items[suggest.index]);
        return;
      }
      if (e.key === 'Escape') {
        e.preventDefault();
        setSuggest(null);
        return;
      }
      if (['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(e.key)) setSuggest(null);
    }
    if (command && e.code === 'Space') {
      e.preventDefault();
      suggestAt(value, area.current.selectionStart, true);
    } else if (command && !e.altKey) {
      const action = {
        Enter: e.shiftKey ? 'executeAll' : 'executeCurrent',
        b: 'beautify', '/': 'comment', f: 'find', s: 'save', o: 'open', t: 'newTab',
      }[e.key.length === 1 ? e.key.toLowerCase() : e.key];
      if (action) {
        e.preventDefault();
        setSuggest(null);
        actionsRef.current[action]();
      }
    } else if (e.key === 'Escape') {
      leaveOnTab.current = true; // the next Tab moves on, for those without a mouse
      return;
    } else if (e.key === 'Tab' && !e.shiftKey && !leaveOnTab.current) {
      e.preventDefault();
      actionsRef.current.insertText('    ');
    }
    leaveOnTab.current = false;
  };

  useLayoutEffect(() => {
    if (active >= 0) layer.current?.parentElement.querySelector('mark.current')?.scrollIntoView({ block: 'nearest', inline: 'nearest' });
  }, [active, matches]);

  useEffect(() => { if (!finding) setCurrent(0); }, [finding]);

  const replaceOne = () => {
    if (active < 0) return;
    const input = document.activeElement;
    replaceRange(matches[active], matches[active] + query.length, replacement);
    input?.focus();
  };
  const replaceAll = () => {
    if (!matches.length) return;
    let text = '';
    let last = 0;
    for (const at of matches) {
      text += value.slice(last, at) + replacement;
      last = at + query.length;
    }
    replaceRange(0, value.length, text + value.slice(last));
  };
  const step = by => setCurrent(matches.length ? (active + by + matches.length) % matches.length : 0);

  return <div className="sql-editor">
    {finding && <div className="sql-find" onKeyDown={e => { if (e.key === 'Escape') { onCloseFind(); area.current.focus(); } }}>
      <input autoFocus aria-label="Cari" placeholder="Cari" value={query} onChange={e => { setQuery(e.target.value); setCurrent(0); }} onKeyDown={e => { if (e.key === 'Enter') step(e.shiftKey ? -1 : 1); }} />
      <small>{matches.length ? `${active + 1}/${matches.length}` : '0'}</small>
      <button type="button" className="icon-btn" title="Sebelumnya" aria-label="Sebelumnya" onClick={() => step(-1)}><ChevronUp size={14} /></button>
      <button type="button" className="icon-btn" title="Berikutnya" aria-label="Berikutnya" onClick={() => step(1)}><ChevronDown size={14} /></button>
      <input aria-label="Ganti dengan" placeholder="Ganti dengan" value={replacement} onChange={e => setReplacement(e.target.value)} />
      <button type="button" onClick={replaceOne} disabled={active < 0}>Ganti</button>
      <button type="button" onClick={replaceAll} disabled={!matches.length}>Semua</button>
      <label title="Bedakan huruf besar dan kecil"><input type="checkbox" checked={matchCase} onChange={e => setMatchCase(e.target.checked)} /> Aa</label>
      <button type="button" className="icon-btn" title="Tutup" aria-label="Tutup pencarian" onClick={() => { onCloseFind(); area.current.focus(); }}><X size={14} /></button>
    </div>}
    <div className="sql-scroll" onMouseDown={e => { if (e.target === e.currentTarget) { e.preventDefault(); area.current.focus(); } }}>
      <div className={'sql-stack' + (wrap ? ' wrap' : '') + (coloured ? '' : ' plain')}>
        <pre className="sql-layer" ref={layer} aria-hidden="true">
          {lines ? lines.map((parts, i) => <Line key={i} parts={parts} number={i + 1} starts={starts.has(i + 1)} />) : `${value}\n`}
        </pre>
        {matches.length > 0 && matches.length < 2000 && <pre className="sql-layer sql-marks" aria-hidden="true">
          {matches.map((at, i) => <React.Fragment key={at}>
            {value.slice(i ? matches[i - 1] + query.length : 0, at)}
            <mark className={i === active ? 'current' : ''}>{value.slice(at, at + query.length)}</mark>
          </React.Fragment>)}
        </pre>}
        <textarea
          ref={area}
          className="sql-area"
          aria-label="Editor SQL"
          spellCheck={false}
          autoCapitalize="off"
          autoCorrect="off"
          wrap={wrap ? 'soft' : 'off'}
          placeholder="Tulis SQL di sini. Ctrl+Enter menjalankan pernyataan di kursor, Ctrl+Shift+Enter semuanya."
          value={value}
          onChange={e => {
            onChange(e.target.value);
            if (e.nativeEvent.inputType === 'insertText' && e.nativeEvent.data?.length === 1) suggestAt(e.target.value, e.target.selectionStart, false);
            else if (suggest && e.nativeEvent.inputType === 'deleteContentBackward') suggestAt(e.target.value, e.target.selectionStart, false);
            else setSuggest(null);
          }}
          onKeyDown={onKeyDown}
          onMouseDown={() => setSuggest(null)}
          onBlur={() => setSuggest(null)}
        />
        {suggest && <ul className="sql-suggest" role="listbox" style={{ top: suggest.top, left: `calc(var(--sql-pad) + ${suggest.left}ch)` }}>
          {suggest.items.map((item, i) => <li key={item.label} role="option" aria-selected={i === suggest.index} ref={i === suggest.index ? el => el?.scrollIntoView({ block: 'nearest' }) : null}
            onMouseDown={(e) => { e.preventDefault(); accept(item); }}>
            <b className={'kind-' + item.kind}>{item.label}</b><small>{item.detail || item.kind}</small>
          </li>)}
        </ul>}
      </div>
    </div>
  </div>;
});
