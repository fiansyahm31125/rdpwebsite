import React, { useCallback, useEffect, useState } from 'react';
import { invoke, isTauri } from '@tauri-apps/api/core';
import { ExternalLink, Globe, X } from 'lucide-react';

const INACTIVE = { enabled: false, port: null, url: null, bind_address: '127.0.0.1' };

export function WebModeControl() {
  const desktop = isTauri();
  const mobile = Boolean(window.__RDP_MOBILE__) || /Android/i.test(navigator.userAgent);
  const showWebMode = desktop && !mobile;
  const [status, setStatus] = useState(INACTIVE);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    if (!showWebMode) return;
    let cancelled = false;
    invoke('get_web_mode_status')
      .then((next) => {
        if (!cancelled && next) setStatus(next);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [showWebMode]);

  const toggle = useCallback(async () => {
    if (busy) return;
    setBusy(true);
    setError('');
    try {
      const next = await invoke('set_web_mode', { enabled: !status.enabled });
      setStatus(next || INACTIVE);
    } catch (failure) {
      setError(String(failure?.message || failure || 'Gagal mengubah status Web Mode.'));
    } finally {
      setBusy(false);
    }
  }, [busy, status.enabled]);

  const openInBrowser = useCallback(async () => {
    if (!status.enabled || !status.port) return;
    setError('');
    try {
      await invoke('open_web_mode_url');
    } catch (failure) {
      setError(String(failure?.message || failure || 'Gagal membuka browser lokal.'));
    }
  }, [status.enabled, status.port]);

  if (!showWebMode) return null;

  return (
    <div className="web-mode-control">
      <button
        type="button"
        className={'sidebar-toggle web-mode-toggle' + (status.enabled ? ' active' : '')}
        aria-pressed={status.enabled}
        disabled={busy}
        onClick={toggle}
        title={
          status.enabled && status.port
            ? `Nonaktifkan Web Mode (aktif di 127.0.0.1:${status.port}, hanya akses lokal)`
            : 'Aktifkan Web Mode agar bisa diakses lewat browser lokal (khusus 127.0.0.1, tidak bisa diakses dari luar)'
        }
      >
        <Globe size={15} aria-hidden="true" />
        <span>Web Mode</span>
        {status.enabled && <i className="web-mode-dot" aria-hidden="true" />}
      </button>

      {status.enabled && status.port && (
        <button
          type="button"
          className="web-mode-port"
          onClick={openInBrowser}
          title={`Port ${status.port} · Klik untuk buka http://localhost:${status.port} di browser (khusus lokal 127.0.0.1, tidak dapat diakses dari luar)`}
          aria-label={`Buka Web Mode di http://localhost:${status.port}`}
        >
          <span className="web-mode-port-text">
            <span className="web-mode-port-host">localhost:</span>
            <strong>{status.port}</strong>
          </span>
          <ExternalLink size={12} aria-hidden="true" />
        </button>
      )}

      {error && (
        <div role="alert" className="web-mode-error">
          <span>{error}</span>
          <button
            type="button"
            className="icon-btn"
            aria-label="Tutup pesan error Web Mode"
            onClick={() => setError('')}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
      )}
    </div>
  );
}
