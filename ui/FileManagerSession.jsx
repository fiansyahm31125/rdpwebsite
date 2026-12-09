import React, { useEffect, useId, useMemo, useRef, useState } from 'react';
import {
  ArrowUp,
  ArrowUpDown,
  ChevronDown,
  ChevronUp,
  Download,
  File as FileIcon,
  Folder,
  FolderPlus,
  Maximize2,
  Minimize2,
  Pencil,
  RefreshCw,
  Search,
  Trash2,
  Upload,
  X,
} from 'lucide-react';
import {
  breadcrumbSegments,
  destination,
  formatBytes,
  formatModifiedDate,
  joinRemotePath,
  normalizeRemotePath,
  parentRemotePath,
  protocolBadge,
  protocolOf,
  sortFileEntries,
  validateRemoteEntryName,
} from './protocols';

function gatewayUrl(path) {
  return new URL(path, window.__RDP_GATEWAY__ || location.href);
}

async function postFileUpload(token, remoteDir, file) {
  const meta = {
    token,
    path: remoteDir,
    fileName: file.name || 'file.bin',
  };
  const metaBytes = new TextEncoder().encode(JSON.stringify(meta));
  const prefix = new Uint8Array(4);
  new DataView(prefix.buffer).setUint32(0, metaBytes.length, false);
  const body = new Blob([prefix, metaBytes, file]);
  const resp = await fetch(gatewayUrl('/api/files/upload'), {
    method: 'POST',
    headers: { 'Content-Type': 'application/octet-stream' },
    body,
  });
  if (!resp.ok) {
    throw new Error((await resp.text()).trim() || `Gagal mengunggah ${file.name}`);
  }
  return resp.json();
}

function ModalDialog({ title, subtitle, close, children }) {
  const ref = useRef(null);
  const titleId = useId();
  useEffect(() => {
    ref.current?.showModal();
  }, []);
  return <dialog ref={ref} onCancel={e => { e.preventDefault(); close(); }} aria-labelledby={titleId}>
    <div className="dialog-head">
      <div><h2 id={titleId}>{title}</h2>{subtitle && <p>{subtitle}</p>}</div>
      <button type="button" className="icon-btn" aria-label="Tutup dialog" onClick={close}><X size={18}/></button>
    </div>
    {children}
  </dialog>;
}

export function FileManagerSession({ session, visible, update, focusMode, onToggleFocus }) {
  const proto = protocolOf(session.profile);
  const badge = protocolBadge(session.profile);
  const tokenRef = useRef('');
  const fileInputRef = useRef(null);
  const dragDepthRef = useRef(0);
  const bannerTimerRef = useRef(null);
  const captionId = useId();

  const [status, setStatus] = useState('Menghubungkan');
  const [detail, setDetail] = useState('');
  const [currentPath, setCurrentPath] = useState(() => (proto === 's3' ? normalizeRemotePath(session.profile.s3Prefix || '', 's3') : '/'));
  const [pathInput, setPathInput] = useState('/');
  const [entries, setEntries] = useState([]);
  const [truncated, setTruncated] = useState(false);
  const [loading, setLoading] = useState(false);
  const [filterText, setFilterText] = useState('');
  const [sortCol, setSortCol] = useState('name');
  const [sortDir, setSortDir] = useState('ascending');
  const [banner, setBanner] = useState(null);
  const [liveStatus, setLiveStatus] = useState('');
  const [dragOver, setDragOver] = useState(false);
  const [actionModal, setActionModal] = useState(null);
  const [modalValue, setModalValue] = useState('');
  const [modalError, setModalError] = useState('');
  const [reconnectTick, setReconnectTick] = useState(0);

  const live = status === 'Terhubung';

  const showBanner = React.useCallback((next, autoHideMs = 0) => {
    clearTimeout(bannerTimerRef.current);
    setBanner(next);
    if (autoHideMs > 0) {
      bannerTimerRef.current = setTimeout(() => setBanner(null), autoHideMs);
    }
  }, []);

  const loadDirectory = React.useCallback(async (targetPath, tokenOverride) => {
    const token = tokenOverride || tokenRef.current;
    if (!token) return;
    setLoading(true);
    try {
      const resp = await fetch(gatewayUrl('/api/files/list'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token, path: targetPath }),
      });
      if (!resp.ok) {
        throw new Error((await resp.text()).trim() || 'Gagal membuka folder.');
      }
      const data = await resp.json();
      const resolved = data.path ?? targetPath;
      setCurrentPath(resolved);
      setPathInput(proto === 's3' ? `/${resolved}` : resolved);
      setEntries(Array.isArray(data.entries) ? data.entries : []);
      setTruncated(Boolean(data.truncated));
      setLiveStatus(`Menampilkan ${Array.isArray(data.entries) ? data.entries.length : 0} item di ${resolved || '/'}`);
    } catch (error) {
      showBanner({ kind: 'error', text: String(error?.message || error) }, 6000);
    } finally {
      setLoading(false);
    }
  }, [proto, showBanner]);

  useEffect(() => {
    let cancelled = false;
    const controller = new AbortController();

    const show = (next, message = '') => {
      if (cancelled) return;
      setStatus(next);
      setDetail(message);
      update(session.id, next);
    };

    async function connectAndLoad() {
      show('Menghubungkan', `Membuka koneksi ${badge} ke ${destination(session.profile)}…`);
      try {
        const resp = await fetch(gatewayUrl('/api/files/connect'), {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            protocol: proto,
            host: session.profile.host || '',
            port: Number(session.profile.port || 22),
            username: session.profile.username || '',
            password: session.password || '',
            privateKey: session.privateKey || session.profile.privateKey || '',
            fingerprint: session.profile.sshFingerprint || session.profile.fingerprint || '',
            initialPath: session.profile.initialPath || '',
            ftpSecurity: session.profile.ftpSecurity || 'plain',
            insecureTls: Boolean(session.profile.insecureTls),
            webdavUrl: session.profile.webdavUrl || '',
            s3Bucket: session.profile.s3Bucket || '',
            s3Region: session.profile.s3Region || 'us-east-1',
            s3Endpoint: session.profile.s3Endpoint || '',
            s3AccessKey: session.profile.s3AccessKey || '',
            s3SessionToken: session.sessionToken || session.profile.savedSessionToken || '',
            s3PathStyle: Boolean(session.profile.s3PathStyle),
            s3Prefix: session.profile.s3Prefix || '',
          }),
          signal: controller.signal,
        });
        if (!resp.ok) {
          const msg = (await resp.text()).trim() || `Gagal terhubung ke ${badge}.`;
          show('Gagal terhubung', msg);
          return;
        }
        const data = await resp.json();
        if (cancelled) {
          fetch(gatewayUrl('/api/files/disconnect'), {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ token: data.token }),
            keepalive: true,
          }).catch(() => {});
          return;
        }
        tokenRef.current = data.token;
        show('Terhubung');
        await loadDirectory(data.rootPath || (proto === 's3' ? '' : '/'), data.token);
      } catch (error) {
        if (cancelled || error?.name === 'AbortError') return;
        show('Gagal terhubung', String(error?.message || error));
      }
    }

    connectAndLoad();

    return () => {
      cancelled = true;
      clearTimeout(bannerTimerRef.current);
      controller.abort();
      const activeToken = tokenRef.current;
      tokenRef.current = '';
      if (activeToken) {
        fetch(gatewayUrl('/api/files/disconnect'), {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ token: activeToken }),
          keepalive: true,
        }).catch(() => {});
      }
    };
  }, [session, proto, badge, reconnectTick, update, loadDirectory]);

  const sortedEntries = useMemo(() => {
    const q = filterText.trim().toLowerCase();
    const visibleItems = q
      ? entries.filter(item => (item.name || '').toLowerCase().includes(q))
      : entries;
    return sortFileEntries(visibleItems, sortCol, sortDir);
  }, [entries, filterText, sortCol, sortDir]);

  const toggleSort = (col) => {
    const nextDir = sortCol === col && sortDir === 'ascending' ? 'descending' : 'ascending';
    setSortCol(col);
    setSortDir(nextDir);
    setLiveStatus(`Diurutkan berdasarkan ${col}, ${nextDir}, ${sortedEntries.length} baris`);
  };

  const handleDownload = async (entry) => {
    const token = tokenRef.current;
    if (!token || entry.isDir) return;
    try {
      showBanner({ kind: 'progress', text: `Mengunduh ${entry.name}…` });
      const resp = await fetch(gatewayUrl('/api/files/download'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token, path: entry.path }),
      });
      if (!resp.ok) {
        throw new Error((await resp.text()).trim() || `Gagal mengunduh ${entry.name}`);
      }
      const blob = await resp.blob();
      const objUrl = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = objUrl;
      a.download = entry.name;
      document.body.appendChild(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(objUrl), 5000);
      showBanner({ kind: 'done', text: `Berhasil mengunduh ${entry.name} (${formatBytes(blob.size)}).` }, 3200);
    } catch (error) {
      showBanner({ kind: 'error', text: String(error?.message || error) }, 6000);
    }
  };

  const handleUploadFiles = async (fileList) => {
    const token = tokenRef.current;
    const files = Array.from(fileList || []).filter(Boolean);
    if (!token || files.length === 0) return;
    try {
      for (let i = 0; i < files.length; i += 1) {
        const file = files[i];
        showBanner({
          kind: 'progress',
          text: `Mengunggah ${file.name} (${i + 1}/${files.length})…`,
        });
        await postFileUpload(token, currentPath, file);
      }
      showBanner({
        kind: 'done',
        text: files.length === 1
          ? `Berhasil mengunggah ${files[0].name}.`
          : `${files.length} file berhasil diunggah.`,
      }, 3200);
      await loadDirectory(currentPath);
    } catch (error) {
      showBanner({ kind: 'error', text: String(error?.message || error) }, 6000);
    }
  };

  const handleCreateFolder = async (event) => {
    event.preventDefault();
    const safe = validateRemoteEntryName(modalValue);
    if (!safe) {
      setModalError('Nama folder tidak valid.');
      return;
    }
    const token = tokenRef.current;
    if (!token) return;
    try {
      const resp = await fetch(gatewayUrl('/api/files/mkdir'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token, path: currentPath, name: safe }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal membuat folder.');
      setActionModal(null);
      showBanner({ kind: 'done', text: `Folder "${safe}" dibuat.` }, 2800);
      await loadDirectory(currentPath);
    } catch (error) {
      setModalError(String(error?.message || error));
    }
  };

  const handleRenameSubmit = async (event) => {
    event.preventDefault();
    const entry = actionModal?.entry;
    const safe = validateRemoteEntryName(modalValue);
    if (!entry || !safe) {
      setModalError('Nama baru tidak valid.');
      return;
    }
    const token = tokenRef.current;
    if (!token) return;
    try {
      const resp = await fetch(gatewayUrl('/api/files/rename'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          token,
          from: entry.path,
          newName: safe,
          isDir: Boolean(entry.isDir),
        }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal mengubah nama.');
      setActionModal(null);
      showBanner({ kind: 'done', text: `Diubah menjadi "${safe}".` }, 2800);
      await loadDirectory(currentPath);
    } catch (error) {
      setModalError(String(error?.message || error));
    }
  };

  const handleDeleteConfirm = async () => {
    const entry = actionModal?.entry;
    const token = tokenRef.current;
    if (!entry || !token) return;
    try {
      const resp = await fetch(gatewayUrl('/api/files/delete'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ token, path: entry.path, isDir: Boolean(entry.isDir) }),
      });
      if (!resp.ok) throw new Error((await resp.text()).trim() || 'Gagal menghapus item.');
      setActionModal(null);
      showBanner({ kind: 'done', text: `"${entry.name}" dihapus.` }, 2800);
      await loadDirectory(currentPath);
    } catch (error) {
      setModalError(String(error?.message || error));
    }
  };

  const breadcrumbs = useMemo(() => breadcrumbSegments(currentPath, proto), [currentPath, proto]);
  const canGoUp = proto === 's3' ? currentPath !== '' : currentPath !== '/';

  const sortIcon = (col) => {
    if (sortCol !== col) return <ArrowUpDown size={13} aria-hidden="true" className="sort-icon muted"/>;
    return sortDir === 'ascending'
      ? <ChevronUp size={13} aria-hidden="true" className="sort-icon"/>
      : <ChevronDown size={13} aria-hidden="true" className="sort-icon"/>;
  };

  const badgeClass = proto === 'ftp' && (session.profile.ftpSecurity === 'explicit' || session.profile.ftpSecurity === 'implicit')
    ? 'ftp'
    : proto;

  return <section className="session" hidden={!visible}>
    <div className="session-bar">
      <div className="session-meta" title={destination(session.profile)}>
        <strong>{session.profile.name} <span className={'proto-badge ' + badgeClass}>{badge}</span></strong>
        <span>{destination(session.profile)} · {proto === 's3' ? (currentPath || 'Bucket Root') : currentPath}</span>
      </div>
      <div className="actions">
        <button type="button" disabled={!live || loading} onClick={() => loadDirectory(currentPath)} title="Muat ulang isi folder">
          <RefreshCw size={15} className={loading ? 'spin' : ''}/> <span>Muat ulang</span>
        </button>
        <button type="button" disabled={!live} onClick={() => { setModalValue(''); setModalError(''); setActionModal({ type: 'mkdir' }); }} title="Buat folder baru">
          <FolderPlus size={15}/> <span>Folder baru</span>
        </button>
        <input
          ref={fileInputRef}
          type="file"
          multiple
          hidden
          onChange={(event) => {
            const picked = Array.from(event.target.files || []);
            event.target.value = '';
            if (picked.length > 0) handleUploadFiles(picked);
          }}
        />
        <button type="button" disabled={!live} onClick={() => fileInputRef.current?.click()} title="Unggah file ke folder ini">
          <Upload size={15}/> <span>Unggah</span>
        </button>
        {!live && status === 'Terputus' && (
          <button type="button" className="primary" onClick={() => setReconnectTick(t => t + 1)}>
            <RefreshCw size={15}/> <span>Hubungkan ulang</span>
          </button>
        )}
        <button type="button" className={focusMode ? 'active-btn' : ''} onClick={onToggleFocus} aria-pressed={focusMode} aria-label={focusMode ? 'Keluar mode fokus' : 'Mode fokus penuh'} title={focusMode ? 'Tampilkan header dan tab' : 'Mode fokus'}>
          {focusMode ? <Minimize2 size={15}/> : <Maximize2 size={15}/>}
        </button>
      </div>
    </div>

    {live && (
      <div className="fm-toolbar">
        <button
          type="button"
          className="fm-up-btn"
          disabled={!canGoUp || loading}
          onClick={() => loadDirectory(parentRemotePath(currentPath, proto))}
          title="Naik ke folder induk"
        >
          <ArrowUp size={15}/> <span>Naik</span>
        </button>
        <nav className="fm-breadcrumbs" aria-label="Lokasi folder">
          {breadcrumbs.map((seg, idx) => (
            <React.Fragment key={seg.path || 'root'}>
              {idx > 0 && <span className="fm-sep" aria-hidden="true">/</span>}
              <button
                type="button"
                className={idx === breadcrumbs.length - 1 ? 'current' : ''}
                onClick={() => loadDirectory(seg.path)}
              >
                {seg.label}
              </button>
            </React.Fragment>
          ))}
        </nav>
        <form
          className="fm-path-form"
          onSubmit={(event) => {
            event.preventDefault();
            const target = normalizeRemotePath(pathInput, proto);
            loadDirectory(target);
          }}
        >
          <input
            aria-label="Path direktori"
            value={pathInput}
            onChange={event => setPathInput(event.target.value)}
            placeholder={proto === 's3' ? '/prefix/' : '/path/folder'}
          />
        </form>
        <label className="fm-filter">
          <Search size={14}/>
          <input
            aria-label="Filter file"
            placeholder="Filter…"
            value={filterText}
            onChange={event => setFilterText(event.target.value)}
          />
        </label>
      </div>
    )}

    {banner && (
      <div className={'transfer-bar ' + banner.kind} role="status">
        <span>{banner.text}</span>
        <div className="transfer-bar-actions">
          <button type="button" className="icon-btn" aria-label="Tutup notifikasi" onClick={() => setBanner(null)}>
            <X size={14}/>
          </button>
        </div>
      </div>
    )}

    {truncated && (
      <div className="transfer-bar ready" role="status">
        <span>Menampilkan 1.000 objek pertama di prefix ini. Gunakan filter atau subfolder untuk mempersempit hasil.</span>
      </div>
    )}

    <div
      className={'fm-workspace' + (dragOver ? ' drag-over' : '')}
      onDragEnter={(e) => {
        if (!live) return;
        if (e.dataTransfer?.types && !Array.from(e.dataTransfer.types).includes('Files')) return;
        e.preventDefault();
        dragDepthRef.current += 1;
        setDragOver(true);
      }}
      onDragOver={(e) => { if (live) e.preventDefault(); }}
      onDragLeave={() => {
        dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
        if (dragDepthRef.current === 0) setDragOver(false);
      }}
      onDrop={(e) => {
        dragDepthRef.current = 0;
        setDragOver(false);
        if (!live) return;
        e.preventDefault();
        if (e.dataTransfer?.files?.length) {
          handleUploadFiles(e.dataTransfer.files);
        }
      }}
    >
      <div className="sr-only" role="status">{liveStatus}</div>
      {live && (
        <div className="fm-table-wrap" tabIndex={0} role="region" aria-labelledby={captionId}>
          <table className="fm-table">
            <caption id={captionId} className="sr-only">
              Daftar file {badge} di {currentPath || '/'}
            </caption>
            <thead>
              <tr>
                <th scope="col" aria-sort={sortCol === 'name' ? sortDir : undefined}>
                  <button type="button" aria-description="Sortable" onClick={() => toggleSort('name')}>
                    <span>Nama</span> {sortIcon('name')}
                  </button>
                </th>
                <th scope="col" className="col-size" aria-sort={sortCol === 'size' ? sortDir : undefined}>
                  <button type="button" aria-description="Sortable" onClick={() => toggleSort('size')}>
                    <span>Ukuran</span> {sortIcon('size')}
                  </button>
                </th>
                <th scope="col" className="col-modified" aria-sort={sortCol === 'modified' ? sortDir : undefined}>
                  <button type="button" aria-description="Sortable" onClick={() => toggleSort('modified')}>
                    <span>Diubah</span> {sortIcon('modified')}
                  </button>
                </th>
                <th scope="col" className="col-actions">Aksi</th>
              </tr>
            </thead>
            <tbody>
              {sortedEntries.length === 0 ? (
                <tr className="fm-empty-row">
                  <td colSpan={4}>
                    {loading ? 'Memuat daftar file…' : filterText ? 'Tidak ada item yang cocok dengan filter.' : 'Folder ini kosong.'}
                  </td>
                </tr>
              ) : sortedEntries.map(entry => (
                <tr
                  key={entry.path}
                  className={entry.isDir ? 'is-dir' : 'is-file'}
                  onDoubleClick={() => {
                    if (entry.isDir) {
                      loadDirectory(entry.path);
                    } else {
                      handleDownload(entry);
                    }
                  }}
                >
                  <th scope="row" className="fm-name-cell">
                    <button
                      type="button"
                      className="fm-entry-link"
                      onClick={() => {
                        if (entry.isDir) {
                          loadDirectory(entry.path);
                        } else {
                          handleDownload(entry);
                        }
                      }}
                      title={entry.isDir ? `Buka folder ${entry.name}` : `Unduh ${entry.name}`}
                    >
                      {entry.isDir
                        ? <Folder size={16} className="fm-icon-dir" aria-hidden="true"/>
                        : <FileIcon size={16} className="fm-icon-file" aria-hidden="true"/>}
                      <span>{entry.name}</span>
                      {entry.permissions && <code className="fm-perm">{entry.permissions}</code>}
                    </button>
                  </th>
                  <td className="col-size" data-value={entry.size}>
                    {entry.isDir ? 'Folder' : formatBytes(entry.size)}
                  </td>
                  <td className="col-modified" data-value={entry.modifiedMs || 0}>
                    {formatModifiedDate(entry.modified, entry.modifiedMs)}
                  </td>
                  <td className="col-actions">
                    <div className="fm-row-actions">
                      {!entry.isDir && (
                        <button type="button" className="icon-btn" title="Unduh" aria-label={`Unduh ${entry.name}`} onClick={() => handleDownload(entry)}>
                          <Download size={14}/>
                        </button>
                      )}
                      <button
                        type="button"
                        className="icon-btn"
                        title="Ubah nama"
                        aria-label={`Ubah nama ${entry.name}`}
                        onClick={() => {
                          setModalValue(entry.name);
                          setModalError('');
                          setActionModal({ type: 'rename', entry });
                        }}
                      >
                        <Pencil size={14}/>
                      </button>
                      <button
                        type="button"
                        className="icon-btn danger-icon"
                        title="Hapus"
                        aria-label={`Hapus ${entry.name}`}
                        onClick={() => {
                          setModalError('');
                          setActionModal({ type: 'delete', entry });
                        }}
                      >
                        <Trash2 size={14}/>
                      </button>
                    </div>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      {dragOver && (
        <div className="drop-overlay" aria-hidden="true">
          <Upload size={34}/>
          <strong>Lepaskan file untuk diunggah ke {currentPath || '/'}</strong>
          <span>File akan dikirim langsung melalui {badge}.</span>
        </div>
      )}

      {!live && (
        <div className="session-message overlay">
          <Folder size={28}/>
          <h2>{status}</h2>
          <p>{detail || `Menyiapkan koneksi ${badge}…`}</p>
          {status === 'Gagal terhubung' && (
            <button type="button" className="primary" onClick={() => setReconnectTick(t => t + 1)}>
              <RefreshCw size={15}/> Coba lagi
            </button>
          )}
        </div>
      )}
    </div>

    {actionModal?.type === 'mkdir' && (
      <ModalDialog title="Folder baru" subtitle={`Buat di ${currentPath || '/'}`} close={() => setActionModal(null)}>
        <form onSubmit={handleCreateFolder}>
          <label>
            Nama folder
            <input autoFocus required placeholder="backup-baru" value={modalValue} onChange={e => setModalValue(e.target.value)}/>
          </label>
          {modalError && <p role="alert" className="form-error">{modalError}</p>}
          <footer>
            <button type="button" onClick={() => setActionModal(null)}>Batal</button>
            <button type="submit" className="primary">Buat folder</button>
          </footer>
        </form>
      </ModalDialog>
    )}

    {actionModal?.type === 'rename' && (
      <ModalDialog title="Ubah nama" subtitle={actionModal.entry.name} close={() => setActionModal(null)}>
        <form onSubmit={handleRenameSubmit}>
          <label>
            Nama baru
            <input autoFocus required value={modalValue} onChange={e => setModalValue(e.target.value)}/>
          </label>
          {modalError && <p role="alert" className="form-error">{modalError}</p>}
          <footer>
            <button type="button" onClick={() => setActionModal(null)}>Batal</button>
            <button type="submit" className="primary">Simpan</button>
          </footer>
        </form>
      </ModalDialog>
    )}

    {actionModal?.type === 'delete' && (
      <ModalDialog
        title={actionModal.entry.isDir ? 'Hapus folder?' : 'Hapus file?'}
        subtitle={`Item "${actionModal.entry.name}" akan dihapus permanen dari server.`}
        close={() => setActionModal(null)}
      >
        {modalError && <p role="alert" className="form-error">{modalError}</p>}
        <footer>
          <button type="button" onClick={() => setActionModal(null)}>Batal</button>
          <button type="button" className="danger primary" onClick={handleDeleteConfirm}>
            <Trash2 size={15}/> Hapus permanen
          </button>
        </footer>
      </ModalDialog>
    )}
  </section>;
}
