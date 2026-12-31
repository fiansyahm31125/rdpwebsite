import React, { useCallback, useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { Channel, invoke, isTauri } from '@tauri-apps/api/core';
import { getVersion } from '@tauri-apps/api/app';
import { Download, ExternalLink, RefreshCw, X } from 'lucide-react';
import pkg from '../package.json';
import { GRACE_MS, RECHECK_MS, updateGate } from './updateGate';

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

/** Covers the whole app until the update is installed. Open sessions keep running behind it. */
function RequiredUpdate({ version, current, status, busy, failed, onInstall, onReleases }) {
  const modal = useRef(null);
  useEffect(() => { modal.current.showModal(); }, []);
  return createPortal(
    <dialog
      ref={modal}
      className="update-lock"
      aria-labelledby="update-lock-title"
      onCancel={event => event.preventDefault()}
      onClose={() => modal.current?.showModal()} // a second Escape closes a dialog regardless
    >
      <Download size={30} aria-hidden="true" />
      <h2 id="update-lock-title">Pembaruan wajib</h2>
      <p>ShellCrab v{version} sudah tersedia, sedangkan yang terpasang v{current}. Perbarui dulu untuk melanjutkan.</p>
      {status && <p role="status" className={'update-status' + (failed ? ' failed' : '')}>{status}</p>}
      <button type="button" className="primary" disabled={busy} onClick={onInstall} autoFocus>
        {busy ? <RefreshCw size={15} className="spin" /> : <Download size={15} />}
        <span>{busy ? 'Memperbarui…' : failed ? 'Coba lagi' : 'Update & restart'}</span>
      </button>
      {failed && <button type="button" onClick={onReleases}><ExternalLink size={15} /><span>Unduh dan pasang manual</span></button>}
    </dialog>,
    document.body,
  );
}

export function UpdateNotice({ sessionCount = 0 }) {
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
  // Only the desktop app can install an update itself, so only there it is required.
  const [foundAt, setFoundAt] = useState(null);
  const [now, setNow] = useState(() => Date.now());
  const [locked, setLocked] = useState(false);
  const [failed, setFailed] = useState(false);
  const [graceHidden, setGraceHidden] = useState(false);
  const gate = updateGate({ foundAt, sessionCount, locked, now });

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
          setStatus(`ShellCrab v${latest.version} tersedia di GitHub.`);
          setOpen(true);
        } else {
          setAvailable(null);
          setCheckState('up_to_date');
          setReleasesUrl(GITHUB_RELEASES_URL);
          setStatus('ShellCrab sudah versi terbaru.');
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
        setStatus(`ShellCrab v${normalizeVersion(result.version)} tersedia.`);
        setNow(Date.now());
        setFoundAt(previous => previous ?? Date.now());
        if (showResult) setOpen(true);
      } else if (result?.status === 'error' || result?.status === 'auth_error') {
        // A check that fails later says nothing about an update that was already found.
        setCheckState('error');
        setStatus(result.message || 'Gagal memeriksa pembaruan.');
        if (showResult) setOpen(true);
      } else {
        setAvailable(null);
        setFoundAt(null);
        setLocked(false);
        setCheckState('up_to_date');
        setStatus(result?.message || 'ShellCrab sudah versi terbaru.');
        if (showResult) setOpen(true);
      }
    } catch (error) {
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
    setFailed(false);
    setStatus('Mengunduh pembaruan…');
    try {
      // A failed attempt uses up the update that was found, so look it up again.
      const latest = await invoke('check_app_update');
      if (latest?.status === 'up_to_date') {
        await checkUpdate(false);
        return;
      }
      if (latest?.status !== 'available') throw new Error(latest?.message || 'server pembaruan tidak dapat dihubungi.');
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
      setFailed(true);
      setBusy(false);
    }
  }, [desktopUpdater, available, checkUpdate]);

  // The app can stay open for days. Not while installing: a check would replace its progress.
  useEffect(() => {
    if (!desktopUpdater || busy || foundAt !== null) return undefined;
    const timer = setTimeout(() => checkUpdate(false), RECHECK_MS);
    return () => clearTimeout(timer);
  }, [desktopUpdater, busy, foundAt, checkUpdate]);

  useEffect(() => {
    if (gate === 'locked') setLocked(true);
    if (gate !== 'grace') return undefined;
    const timer = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(timer);
  }, [gate]);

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
      {gate === 'locked' && (
        <RequiredUpdate
          version={availableVersion}
          current={version || pkg.version}
          status={busy || failed ? status : ''}
          busy={busy}
          failed={failed}
          onInstall={install}
          onReleases={openReleases}
        />
      )}
      {gate === 'grace' && !graceHidden && createPortal(
        <div role="status" className="update-grace">
          <span>
            Pembaruan wajib v{availableVersion}. Selesaikan pekerjaan Anda: ShellCrab terkunci pukul{' '}
            {new Date(foundAt + GRACE_MS).toLocaleTimeString('id-ID', { hour: '2-digit', minute: '2-digit' })}.
            {failed && ` ${status}`}
          </span>
          <button type="button" className="primary" disabled={busy} onClick={install}>{busy ? 'Memperbarui…' : 'Update & restart'}</button>
          <button type="button" className="icon-btn" aria-label="Sembunyikan" onClick={() => setGraceHidden(true)}><X size={15} /></button>
        </div>,
        document.body,
      )}
      <button
        type="button"
        className={'sidebar-toggle update-pill' + (available ? ' has-update' : '')}
        onClick={() => {
          setOpen(true);
          checkUpdate(true);
        }}
        title={
          availableVersion
            ? `ShellCrab v${availableVersion} tersedia — klik untuk memperbarui`
            : `ShellCrab v${version || '…'} · Klik untuk cek pembaruan`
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
              <strong>ShellCrab v{version || '…'}</strong>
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

          <p className="update-status">{status || `ShellCrab v${version || '…'}`}</p>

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
