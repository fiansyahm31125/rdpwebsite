import React, { memo, useEffect, useMemo, useState } from 'react';
import { Activity, ChevronDown, ChevronRight, Database, Download, Eye, Folder, FunctionSquare, Info, MoreHorizontal, Play, RefreshCw, Rows3, Settings2, Table2, Upload, Users } from 'lucide-react';
import { adminPages } from './dbCatalog';

const PAGE_ICONS = { status: Activity, connections: Rows3, users: Users };

function Group({ open, onToggle, icon: Icon = Folder, label, children }) {
  return <>
    <button type="button" className="wb-tree-row wb-group-label" aria-expanded={open} onClick={onToggle}>
      {open ? <ChevronDown size={12} /> : <ChevronRight size={12} />}<Icon size={12} /> <span>{label}</span>
    </button>
    {open && <div className="wb-schema-children">{children}</div>}
  </>;
}

// Loads when it appears, so also when a refresh empties a part of the tree that stays open.
function Loading({ load }) {
  useEffect(() => { load(); }, []);
  return <p className="wb-tree-note">Memuat…</p>;
}

function Names({ parts, empty = 'Tidak ada' }) {
  if (!parts) return <p className="wb-tree-note">Memuat…</p>;
  if (!parts.length) return <p className="wb-tree-note">{empty}</p>;
  return parts.map(({ name, detail }) => <div className="wb-col-row" key={name} title={detail}><span>{name}</span><small>{detail}</small></div>);
}

function TableNode({ table, open, isOpen, toggle, selected, details, actions }) {
  const key = `${table.schema}.${table.name}`;
  const Icon = table.kind === 'view' ? Eye : Table2;
  const parts = details[key];
  useEffect(() => { if (open && !parts) actions.loadDetails(table); }, [open, parts, table, actions]);
  return <div>
    <div className={'wb-tree-row wb-table-row' + (selected ? ' selected' : '')} onContextMenu={e => actions.tableMenu(e, table)}>
      <button type="button" className="wb-caret-btn" aria-expanded={open} aria-label={`Rincian ${table.name}`} onClick={() => toggle(key)}>
        {open ? <ChevronDown size={12} /> : <ChevronRight size={12} />}
      </button>
      <button type="button" className="wb-table-select" onClick={() => actions.selectTable(table)} onDoubleClick={() => actions.openTable(table)}
        onKeyDown={(e) => { if (e.key === 'Enter') { e.preventDefault(); actions.openTable(table); } }} title={`${key}. Klik dua kali untuk membuka barisnya`}>
        <Icon size={12} /><span className="wb-tree-label">{table.name}</span>{table.kind !== 'view' && <small>{table.rows}</small>}
      </button>
      <span className="wb-row-tools">
        <button type="button" className="icon-btn" title="Table Inspector" aria-label={`Inspector ${table.name}`} onClick={() => actions.inspect(table)}><Info size={12} /></button>
        <button type="button" className="icon-btn" title="Buka baris" aria-label={`Buka baris ${table.name}`} onClick={() => actions.openTable(table)}><Rows3 size={12} /></button>
        <button type="button" className="icon-btn" title="Menu" aria-label={`Menu ${table.name}`} onClick={e => actions.tableMenu(e, table)}><MoreHorizontal size={12} /></button>
      </span>
    </div>
    {open && <div className="wb-col-tree">
      <Group open={isOpen(`${key}/columns`, true)} onToggle={() => toggle(`${key}/columns`, true)} label={`Columns (${table.columns.length})`}>
        {table.columns.map(column => <div className="wb-col-row" key={column.name}>
          {column.pk && <em className="db-pk">PK</em>}
          {column.fk && <em className="db-fk" title={`FK → ${column.fk}`}>FK</em>}
          <span>{column.name}</span><small>{column.dataType}</small>
        </div>)}
      </Group>
      {table.kind !== 'view' && [['indexes', 'Indexes'], ['foreignKeys', 'Foreign Keys'], ['triggers', 'Triggers']].map(([id, label]) => (
        <Group key={id} open={isOpen(`${key}/${id}`)} onToggle={() => toggle(`${key}/${id}`)} label={`${label}${parts ? ` (${parts[id].length})` : ''}`}>
          <Names parts={parts?.[id]} />
        </Group>
      ))}
    </div>}
  </div>;
}

/** Left panel: Administration | Schemas, and information about what is selected. */
export const DbNavigator = memo(function DbNavigator({ engine, readOnly, schemas, tables, activeSchema, selectedTable, details, routines, session, actions }) {
  const [side, setSide] = useState('schemas');
  const [info, setInfo] = useState('object');
  const [filter, setFilter] = useState('');
  // Only what differs from its default: schemas open when active, all else as `isOpen` is told.
  const [toggled, setToggled] = useState({});
  const isOpen = (key, preset = false) => toggled[key] ?? preset;
  const toggle = (key, preset = false) => setToggled(previous => ({ ...previous, [key]: !(previous[key] ?? preset) }));
  const wanted = filter.trim().toLowerCase();

  const tree = useMemo(() => {
    const bySchema = new Map(schemas.map(name => [name, []]));
    for (const table of tables) {
      if (wanted && !table.name.toLowerCase().includes(wanted) && !table.schema.toLowerCase().includes(wanted)) continue;
      if (!bySchema.has(table.schema)) bySchema.set(table.schema, []);
      bySchema.get(table.schema).push(table);
    }
    return [...bySchema].filter(([name, list]) => !wanted || list.length || name.toLowerCase().includes(wanted));
  }, [schemas, tables, wanted]);

  return <aside className="wb-navigator">
    <div className="wb-nav-title">
      <span>Navigator</span>
      <button type="button" className="icon-btn" onClick={actions.refresh} title="Refresh All" aria-label="Muat ulang semua"><RefreshCw size={13} /></button>
    </div>
    <div className="wb-side-tabs" role="tablist">
      {[['admin', 'Administration'], ['schemas', 'Schemas']].map(([id, label]) => <button key={id} type="button" role="tab" aria-selected={side === id} onClick={() => setSide(id)}>{label}</button>)}
    </div>
    {side === 'admin' ? <div className="wb-tree">
      <p className="wb-nav-subhead">Management</p>
      {adminPages(engine).map(({ id, title }) => {
        const Icon = PAGE_ICONS[id] ?? Settings2;
        return <button key={id} type="button" className="wb-tree-row" onClick={() => actions.openAdmin(id, title)}><Icon size={13} /> <span className="wb-tree-label">{title}</span></button>;
      })}
      <button type="button" className="wb-tree-row" onClick={() => actions.openExport()}><Download size={13} /> <span className="wb-tree-label">Data Export</span></button>
      <button type="button" className="wb-tree-row" onClick={actions.openImport} disabled={readOnly}><Upload size={13} /> <span className="wb-tree-label">Data Import / Run SQL Script</span></button>
    </div> : <>
      <div className="wb-nav-filter"><input type="search" placeholder="Filter objects" aria-label="Filter objects" value={filter} onChange={e => setFilter(e.target.value)} /></div>
      <div className="wb-tree">
        {tree.map(([name, list]) => {
          const active = name === activeSchema;
          const open = wanted ? true : isOpen(`schema:${name}`, active);
          const base = list.filter(t => t.kind !== 'view');
          const views = list.filter(t => t.kind === 'view');
          const stored = routines[name];
          const node = table => <TableNode key={table.name} table={table} open={isOpen(`${name}.${table.name}`)} isOpen={isOpen} toggle={toggle}
            selected={selectedTable === table} details={details} actions={actions} />;
          return <div className="wb-schema-node" key={name}>
            <div className={'wb-tree-row wb-table-row' + (active ? ' active-schema' : '')} onContextMenu={e => actions.schemaMenu(e, name)}>
              <button type="button" className="wb-table-select" aria-expanded={open} title="Klik dua kali untuk menjadikannya schema aktif"
                onClick={() => toggle(`schema:${name}`, active)} onDoubleClick={() => actions.useSchema(name)}>
                {open ? <ChevronDown size={13} /> : <ChevronRight size={13} />}<Database size={13} />
                <span className="wb-tree-label">{name}</span><small>{list.length}</small>
              </button>
              <span className="wb-row-tools"><button type="button" className="icon-btn" title="Menu" aria-label={`Menu ${name}`} onClick={e => actions.schemaMenu(e, name)}><MoreHorizontal size={12} /></button></span>
            </div>
            {open && <div className="wb-schema-children">
              <Group open={isOpen(`${name}/tables`, true)} onToggle={() => toggle(`${name}/tables`, true)} label={`Tables (${base.length})`}>{base.map(node)}</Group>
              <Group open={isOpen(`${name}/views`, Boolean(wanted))} onToggle={() => toggle(`${name}/views`, Boolean(wanted))} icon={Eye} label={`Views (${views.length})`}>{views.map(node)}</Group>
              {engine !== 'sqlite' && [['procedure', 'Stored Procedures'], ['function', 'Functions']].map(([kind, label]) => {
                const mine = stored?.filter(r => r.kind === kind && (!wanted || r.name.toLowerCase().includes(wanted)));
                return <Group key={kind} open={isOpen(`${name}/${kind}`)} onToggle={() => toggle(`${name}/${kind}`)} icon={FunctionSquare} label={`${label}${mine ? ` (${mine.length})` : ''}`}>
                  {!mine ? <Loading load={() => actions.loadRoutines(name)} /> : !mine.length ? <p className="wb-tree-note">Tidak ada</p> : mine.map(routine => (
                    <button key={routine.ref} type="button" className="wb-tree-row" onDoubleClick={() => actions.openRoutine(routine)} onContextMenu={e => actions.routineMenu(e, routine)}
                      onKeyDown={(e) => { if (e.key === 'Enter') actions.openRoutine(routine); }} title={`${routine.name}. Klik dua kali untuk melihat isinya`}>
                      <Play size={11} /><span className="wb-tree-label">{routine.name}</span>
                    </button>
                  ))}
                </Group>;
              })}
            </div>}
          </div>;
        })}
      </div>
    </>}
    <div className="wb-info-box">
      <div className="wb-side-tabs" role="tablist">
        {[['object', 'Object Info'], ['session', 'Session']].map(([id, label]) => <button key={id} type="button" role="tab" aria-selected={info === id} onClick={() => setInfo(id)}>{label}</button>)}
      </div>
      <div className="wb-info-body">
        {info === 'session' ? <dl>{session.map(([label, value]) => <React.Fragment key={label}><dt>{label}</dt><dd>{value}</dd></React.Fragment>)}</dl>
          : selectedTable ? <>
            <strong>{selectedTable.kind === 'view' ? 'View' : 'Table'}: {selectedTable.name}</strong>
            <dl>{selectedTable.columns.map(c => <React.Fragment key={c.name}><dt>{c.name}{c.pk ? ' (PK)' : ''}</dt><dd>{c.dataType}</dd></React.Fragment>)}</dl>
          </> : <div>Schema: <strong className="wb-info-schema">{activeSchema || 'belum dipilih'}</strong></div>}
      </div>
    </div>
  </aside>;
});
