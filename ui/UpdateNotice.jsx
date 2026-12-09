import React, { useCallback, useEffect, useState } from 'react';
import { Channel, invoke, isTauri } from '@tauri-apps/api/core';
import { getVersion } from '@tauri-apps/api/app';
import { Download, ExternalLink, RefreshCw, X } from 'lucide-react';
import pkg from '../package.json';

const GITHUB_RELEASES_URL = 'https://github.com/fiansyahm31125/rdpwebsite-releases/releases';
const GITHUB_RELEASES_API = 'https://api.github.com/repos/fiansyahm31125/rdpwebsite-releases/releases/latest';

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
    url: data.html_url || GITHUB_RELEASES_URL,
    date: data.published_at || '',
  };
}

export function UpdateNotice() {
  const desktop = isTauri();
  const mobile = Boolean(window.__RDP_MOBILE__) || /Android/i.test(navigator.userAgent);
  const desktopUpdater = desktop && !mobile;
  const [version, setVersion] = useState(() => (desktop ? '' : pkg.version));
  const [checkState, setCheckState] = useState('idle'); // idle | up_to_date | available | error
  const [available, setAvailable] = useState(null);
  const [releasesUrl, setReleasesUrl] = useState(GITHUB_RELEASES_URL);
  const [status, setStatus] = useState('');
  const [busy, setBusy] = useState(false);
  const [open, setOpen] = useState(false);

  const checkUpdate = useCallback(async (showResult) => {
    setBusy(true);
    setStatus('Memeriksa pembaruan…');
    try {
      if (!desktopUpdater) {
        const latest = await fetchLatestGitHubRelease().catch(() => null);
        const currentVer = version || pkg.version;
        if (latest && isNewerVersion(latest.version, currentVer)) {
          setAvailable(latest);
          setCheckState('available');
          setReleasesUrl(latest.url || GITHUB_RELEASES_URL);
          setStatus(`RDP Workspace v${latest.version} tersedia di GitHub.`);
          setOpen(true);
        } else {
          setAvailable(null);
          setCheckState('up_to_date');
          setReleasesUrl(GITHUB_RELEASES_URL);
          setStatus('RDP Workspace sudah versi terbaru.');
          if (showResult) setOpen(true);
        }
        return;
      }

      const result = await invoke('check_app_update');
      if (result?.currentVersion) setVersion(result.currentVersion);
      setReleasesUrl(result?.releasesUrl || GITHUB_RELEASES_URL);

      if (result?.status === 'available' && result.version) {
        setAvailable({
          version: normalizeVersion(result.version),
          body: result.body || '',
          date: result.date || '',
          url: result.releasesUrl || GITHUB_RELEASES_URL,
          canInstall: true,
        });
        setCheckState('available');
        setStatus(`RDP Workspace v${normalizeVersion(result.version)} tersedia.`);
        setOpen(true);
      } else if (result?.status === 'error' || result?.status === 'auth_error') {
        setAvailable(null);
        setCheckState('error');
        setStatus(result.message || 'Gagal memeriksa pembaruan.');
        if (showResult) setOpen(true);
      } else {
        setAvailable(null);
        setCheckState('up_to_date');
        setStatus(result?.message || 'RDP Workspace sudah versi terbaru.');
        if (showResult) setOpen(true);
      }
    } catch (error) {
      setAvailable(null);
      setCheckState('error');
      setStatus(`Gagal memeriksa pembaruan: ${String(error?.message || error)}`);
      if (showResult) setOpen(true);
    } finally {
      setBusy(false);
    }
  }, [desktopUpdater, version]);

  useEffect(() => {
    if (desktop) {
      getVersion().then(setVersion).catch(() => setVersion(pkg.version));
    } else {
      setVersion(pkg.version);
    }
    checkUpdate(false);
  }, [desktop, checkUpdate]);

  const install = useCallback(async () => {
    if (!desktopUpdater || !available?.canInstall) return;
    setBusy(true);
    setStatus('Mengunduh pembaruan…');
    try {
      let downloaded = 0;
      let total = 0;
      const onEvent = new Channel();
      onEvent.onmessage = (event) => {
        if (event?.event === 'Started') {
          total = event.data?.contentLength || 0;
        } else if (event?.event === 'Progress') {
          downloaded += event.data?.chunkLength || 0;
          if (total > 0) {
            const pct = Math.min(100, Math.round((downloaded / total) * 100));
            setStatus(`Mengunduh pembaruan… ${pct}%`);
          }
        } else if (event?.event === 'Finished') {
          setStatus('Memasang pembaruan…');
        }
      };
      await invoke('install_app_update', { onEvent });
    } catch (error) {
      setStatus(`Pembaruan gagal: ${String(error?.message || error)}`);
      setBusy(false);
    }
  }, [desktopUpdater, available]);

  const openReleases = useCallback(() => {
    if (desktopUpdater) {
      invoke('open_releases_page').catch(() => {});
    }
  }, [desktopUpdater]);

  const availableVersion = available ? normalizeVersion(available.version) : '';
  const buttonLabel = availableVersion ? `Update v${availableVersion}` : `v${version || '…'}`;
  const badgeText = availableVersion
    ? `v${availableVersion} tersedia`
    : checkState === 'error'
      ? 'Gagal cek'
      : 'Terbaru';
  const badgeClass =
    'update-badge' +
    (availableVersion ? ' has-update' : checkState === 'error' ? ' warn' : '');

  return (
    <div className="update-anchor">
      <button
        type="button"
        className={'sidebar-toggle update-pill' + (available ? ' has-update' : '')}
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
              <span className={badgeClass}>{badgeText}</span>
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
            <div className="update-actions-left">
              <button
                type="button"
                disabled={busy}
                onClick={() => checkUpdate(true)}
              >
                <RefreshCw size={13} className={busy ? 'spin' : ''} />
                <span>Cek ulang</span>
              </button>
            </div>

            <div className="update-actions-right">
              {desktopUpdater && available?.canInstall && (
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
              {!available?.canInstall && (
                desktopUpdater ? (
                  <button type="button" className="primary" onClick={openReleases}>
                    <ExternalLink size={13} />
                    <span>Buka Releases</span>
                  </button>
                ) : (
                  <a
                    className="update-link primary"
                    href={available?.url || releasesUrl}
                    target="_blank"
                    rel="noreferrer"
                  >
                    <ExternalLink size={13} />
                    <span>Buka Releases</span>
                  </a>
                )
              )}
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
