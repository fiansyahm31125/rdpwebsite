import React, { useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { ChevronRight, Folder, FolderOpen, Pencil, Trash2 } from 'lucide-react';
import { folderNameError, groupByFolder } from './folders';

const CLOSED_KEY = 'rdpworkspace.folders.closed.v1';
const DRAG_START_PX = 6;
const LONG_PRESS_MS = 350;
const EDGE_PX = 28;

function readClosed() {
  try { return new Set(JSON.parse(localStorage.getItem(CLOSED_KEY)) || []); } catch { return new Set(); }
}

/**
 * The saved connections in their folders. Dragging uses pointer events: the desktop window keeps
 * the browser's own drag and drop for files.
 */
export function ConnectionList({ profiles, folders, query, matches, renderProfile, onMove, onEditFolder, onDeleteFolder }) {
  const listRef = useRef(null);
  const dragRef = useRef(null);
  // The list can be synchronised during a drag, so drop on the newest one.
  const onMoveRef = useRef(onMove);
  onMoveRef.current = onMove;
  const suppressClickRef = useRef(false);
  const [closed, setClosed] = useState(readClosed);
  const [drag, setDrag] = useState(null); // { profile, x, y, over }

  useEffect(() => () => dragRef.current?.(), []);

  const toggle = (id) => setClosed((previous) => {
    const next = new Set(previous);
    if (!next.delete(id)) next.add(id);
    try { localStorage.setItem(CLOSED_KEY, JSON.stringify([...next])); } catch {}
    return next;
  });

  const startDrag = (event, profile) => {
    const touch = event.pointerType === 'touch';
    if (event.button !== 0 || event.target.closest('.edit')) return;
    dragRef.current?.();
    suppressClickRef.current = false;
    const { pointerId, clientX: startX, clientY: startY } = event;
    let active = false;
    let over = null;
    let last = { x: startX, y: startY };
    let scrollTimer = 0;

    const track = () => {
      const spot = document.elementFromPoint(last.x, last.y)?.closest('[data-folder-drop]');
      over = spot && listRef.current?.contains(spot) ? spot.dataset.folderDrop : null;
      setDrag({ profile, ...last, over });
    };
    const activate = () => {
      active = true;
      suppressClickRef.current = true;
      scrollTimer = setInterval(() => {
        const box = listRef.current?.getBoundingClientRect();
        if (!box) return;
        const step = last.y < box.top + EDGE_PX ? -8 : last.y > box.bottom - EDGE_PX ? 8 : 0;
        if (!step) return;
        listRef.current.scrollTop += step;
        track();
      }, 30);
      track();
    };
    const pressTimer = touch ? setTimeout(activate, LONG_PRESS_MS) : 0;
    const finish = (drop) => {
      clearTimeout(pressTimer);
      clearInterval(scrollTimer);
      window.removeEventListener('pointermove', onMovePointer);
      window.removeEventListener('pointerup', onUp);
      window.removeEventListener('pointercancel', onCancel);
      window.removeEventListener('touchmove', onTouchMove);
      window.removeEventListener('contextmenu', onContextMenu);
      window.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('blur', onCancel);
      dragRef.current = null;
      if (!active) return;
      setDrag(null);
      // The click that follows a drop must not open the connection.
      setTimeout(() => { suppressClickRef.current = false; }, 50);
      if (drop && over !== null) onMoveRef.current(profile.id, over);
    };
    const onMovePointer = (move) => {
      if (move.pointerId !== pointerId) return;
      last = { x: move.clientX, y: move.clientY };
      if (active) { track(); return; }
      if (Math.hypot(last.x - startX, last.y - startY) < DRAG_START_PX) return;
      if (touch) finish(false); // moved before the long press: the user is scrolling
      else activate();
    };
    const onUp = (up) => { if (up.pointerId === pointerId) finish(true); };
    const onCancel = () => finish(false);
    const onTouchMove = (move) => { if (active) move.preventDefault(); };
    const onContextMenu = (menu) => { if (active) menu.preventDefault(); };
    const onKeyDown = (key) => { if (key.key === 'Escape') finish(false); };
    window.addEventListener('pointermove', onMovePointer);
    window.addEventListener('pointerup', onUp);
    window.addEventListener('pointercancel', onCancel);
    window.addEventListener('touchmove', onTouchMove, { passive: false });
    window.addEventListener('contextmenu', onContextMenu);
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('blur', onCancel);
    dragRef.current = onCancel;
  };

  const searching = Boolean(query.trim());
  const named = folder => folder.name.toLowerCase().includes(query.trim().toLowerCase());
  const { groups, loose } = groupByFolder(profiles, folders);
  const row = profile => (
    <div
      key={profile.id}
      className={'profile' + (drag?.profile.id === profile.id ? ' dragging' : '')}
      onPointerDown={event => startDrag(event, profile)}
    >{renderProfile(profile)}</div>
  );
  const shownLoose = loose.filter(matches);
  const shownGroups = groups
    .map(group => ({ ...group, shown: searching && named(group.folder) ? group.profiles : group.profiles.filter(matches) }))
    .filter(group => !searching || group.shown.length > 0 || named(group.folder));
  const dropClass = id => (drag?.over === id && (drag.profile.folderId || '') !== id ? ' drop' : '');
  const inFolder = drag && groups.some(group => group.folder.id === drag.profile.folderId);

  return <>
    <div
      ref={listRef}
      className={'profiles' + (drag ? ' is-dragging' : '')}
      onClickCapture={(event) => {
        if (!suppressClickRef.current) return;
        event.preventDefault();
        event.stopPropagation();
      }}
    >
      {shownGroups.map(({ folder, profiles: children, shown }) => {
        const open = searching || !closed.has(folder.id);
        return <div key={folder.id} data-folder-drop={folder.id} className={'conn-folder' + dropClass(folder.id)}>
          <div className="conn-folder-head">
            <button type="button" className="conn-folder-toggle" aria-expanded={open} title={folder.name} onClick={() => toggle(folder.id)}>
              <ChevronRight size={13} className={open ? 'open' : ''} aria-hidden="true"/>
              {open ? <FolderOpen size={15} aria-hidden="true"/> : <Folder size={15} aria-hidden="true"/>}
              <span>{folder.name}</span>
              <small>{children.length}</small>
            </button>
            <button type="button" className="icon-btn edit" title="Ganti nama folder" aria-label={'Ganti nama folder ' + folder.name} onClick={() => onEditFolder(folder)}><Pencil size={13}/></button>
            <button type="button" className="icon-btn edit" title="Hapus folder" aria-label={'Hapus folder ' + folder.name} onClick={() => onDeleteFolder(folder, children)}><Trash2 size={13}/></button>
          </div>
          {open && <div className="conn-folder-items">
            {shown.map(row)}
            {children.length === 0 && <p className="conn-folder-empty">Seret koneksi ke sini.</p>}
          </div>}
        </div>;
      })}
      <div data-folder-drop="" className={'conn-loose' + dropClass('')}>
        {shownLoose.map(row)}
        {inFolder && <p className="conn-drop-out">Lepas di sini untuk keluar dari folder</p>}
      </div>
    </div>
    {drag && createPortal(
      <div className="conn-drag-ghost" style={{ left: drag.x + 12, top: drag.y + 10 }}>{drag.profile.name}</div>,
      document.body,
    )}
  </>;
}

export function FolderForm({ Dialog, folder, folders, save, close }) {
  const [name, setName] = useState(folder?.name || '');
  const [error, setError] = useState('');
  return <Dialog title={folder ? 'Ganti nama folder' : 'Folder baru'} subtitle="Folder mengelompokkan koneksi di panel kiri." close={close}>
    <form onSubmit={(event) => {
      event.preventDefault();
      const problem = folderNameError(name, folders, folder?.id);
      if (problem) setError(problem);
      else save(name.trim());
    }}>
      <label>Nama folder<input autoFocus maxLength={80} placeholder="VPS Klien" value={name} onChange={(event) => { setName(event.target.value); setError(''); }}/></label>
      {error && <p role="alert" className="form-error">{error}</p>}
      <footer><button type="button" onClick={close}>Batal</button><button type="submit" className="primary">Simpan folder</button></footer>
    </form>
  </Dialog>;
}

export function FolderNotEmpty({ Dialog, folder, names, close }) {
  return <Dialog title="Folder belum kosong" subtitle={`"${folder.name}" masih berisi ${names.length} koneksi.`} close={close}>
    <p>Hapus koneksi di dalamnya dulu, atau seret ke folder lain. Setelah kosong, folder bisa dihapus.</p>
    <ul className="conn-folder-names">{names.map((name, index) => <li key={index}>{name}</li>)}</ul>
    <footer><button type="button" className="primary" autoFocus onClick={close}>Mengerti</button></footer>
  </Dialog>;
}
