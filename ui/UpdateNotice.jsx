import React, { useCallback, useEffect, useState } from 'react';
import { isTauri } from '@tauri-apps/api/core';
import { getVersion } from '@tauri-apps/api/app';
import { check } from '@tauri-apps/plugin-updater';
import { relaunch } from '@tauri-apps/plugin-process';
import { Download, ExternalLink, RefreshCw, X } from 'lucide-react';
import pkg from '../package.json';

const GITHUB_RELEASES_API = 'https://api.github.com/repos/fiansyahm31125/rdpwebsite/releases/latest';

function normalizeVersion(raw = '') {
  return String(raw).trim().replace(/^v/i, '');
}

function isNewerVersion(candidate, current) {
  const a = normalizeVersion(candidate);
  const b = normalizeVersion(current);
  if (!a || !b) return false;
  return a.localeCompare(b, undefined, { numeric: true }) > 0;
}

async function fetchLatestGitHubRelease() {
  const response = await fetch(GITHUB_RELEASES_API, {
    headers: { Accept: 'application/vnd.github+json' },
  });
  if (!response.ok) return null;
  const data = await response.json();
  if (!data || data.draft) return null;
  return {
    version: normalizeVersion(data.tag_name || ''),
    body: data.body || '',
    url: data.html_url || '',
    date: data.published_at || '',
  };
}

export function UpdateNotice() {
  const desktop = isTauri();
  const [version, setVersion] = useState(() => (desktop ? '' : pkg.version));
  const [update, setUpdate] = useState(null);
  const [webLatest, setWebLatest] = useState(null);
  const [status, setStatus] = useState('');
  const [busy, setBusy] = useState(false);
  const [open, setOpen] = useState(false);

  const checkUpdate = useCallback(async (showResult) => {
    setBusy(true);
    setStatus('Memeriksa pembaruan…');
    try {
      if (!desktop) {
        const latest = await fetchLatestGitHubRelease().catch(() => null);
        if (latest && isNewerVersion(latest.version, pkg.version)) {
          setWebLatest(latest);
          setStatus(`RDP Workspace v${latest.version} tersedia di GitHub.`);
          setOpen(true);
        } else {
          setWebLatest(null);
          setStatus('RDP Workspace sudah versi terbaru.');
          if (showResult) setOpen(true);
        }
        return;
      }

      const result = await check();
      setUpdate(result ?? null);
      if (result) {
        setStatus(`RDP Workspace v${result.version} tersedia.`);
        setOpen(true);
      } else {
        setStatus('RDP Workspace sudah versi terbaru.');
        if (showResult) setOpen(true);
      }
    } catch (error) {
      setStatus(`Gagal memeriksa pembaruan: ${String(error?.message || error)}`);
      if (showResult) setOpen(true);
    } finally {
      setBusy(false);
    }
  }, [desktop]);

  useEffect(() => {
    if (desktop) {
      getVersion().then(setVersion).catch(() => setVersion(pkg.version));
    } else {
      setVersion(pkg.version);
    }
    checkUpdate(false);
  }, [desktop, checkUpdate]);

  const install = useCallback(async () => {
    if (!update) return;
    setBusy(true);
    setStatus('Mengunduh pembaruan…');
    try {
      let downloaded = 0;
      let total = 0;
      await update.downloadAndInstall((event) => {
        if (event.event === 'Started') {
          total = event.data.contentLength || 0;
        } else if (event.event === 'Progress') {
          downloaded += event.data.chunkLength || 0;
          if (total > 0) {
            const pct = Math.min(100, Math.round((downloaded / total) * 100));
            setStatus(`Mengunduh pembaruan… ${pct}%`);
          }
        } else if (event.event === 'Finished') {
          setStatus('Memasang pembaruan…');
        }
      });
      setStatus('Memulai ulang RDP Workspace…');
      await relaunch();
    } catch (error) {
      setStatus(`Pembaruan gagal: ${String(error?.message || error)}`);
      setBusy(false);
    }
  }, [update]);

  const available = update || webLatest;
  const availableVersion = available ? normalizeVersion(available.version) : '';
  const buttonLabel = availableVersion ? `Update v${availableVersion}` : `v${version || '…'}`;

  return (
    <>
      <button
        type="button"
        className={'update-pill' + (available ? ' has-update' : '')}
        onClick={() => {
          setOpen(true);
          checkUpdate(true);
        }}
        title={
          availableVersion
            ? `RDP Workspace v${availableVersion} tersedia — klik untuk memperbarui`
            : `RDP Workspace v${version || '…'} · Klik untuk cek pembaruan`
        }
        aria-label="Periksa pembaruan aplikasi"
      >
        <span>{buttonLabel}</span>
        <i aria-hidden="true" className={available ? 'dot-accent' : 'dot-ok'} />
      </button>

      {open && (
        <div role="status" className="update-card">
          <div className="update-card-head">
            <div>
              <strong>RDP Workspace v{version || '…'}</strong>
              <span className={'update-badge' + (available ? ' has-update' : '')}>
                {availableVersion ? `v${availableVersion} tersedia` : 'Terbaru'}
              </span>
            </div>
            <button
              type="button"
              className="icon-btn"
              aria-label="Tutup panel pembaruan"
              onClick={() => setOpen(false)}
            >
              <X size={15} />
            </button>
          </div>

          <p className="update-status">{status || `RDP Workspace v${version || '…'}`}</p>

          {available?.body && (
            <div className="update-notes">
              <pre>{available.body}</pre>
            </div>
          )}

          <div className="update-actions">
            <button
              type="button"
              disabled={busy}
              onClick={() => checkUpdate(true)}
            >
              <RefreshCw size={13} className={busy ? 'spin' : ''} />
              <span>Cek ulang</span>
            </button>

            <div className="update-actions-right">
              {update && (
                <button
                  type="button"
                  className="primary"
                  disabled={busy}
                  onClick={install}
                >
                  <Download size={13} />
                  <span>{busy ? 'Memperbarui…' : 'Update & restart'}</span>
                </button>
              )}
              {!update && webLatest?.url && (
                <a
                  className="update-link primary"
                  href={webLatest.url}
                  target="_blank"
                  rel="noreferrer"
                >
                  <ExternalLink size={13} />
                  <span>Buka rilis</span>
                </a>
              )}
            </div>
          </div>
        </div>
      )}
    </>
  );
}
