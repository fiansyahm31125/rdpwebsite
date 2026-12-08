import React from 'react';
import { RotateCcw, ZoomIn, ZoomOut } from 'lucide-react';
import { DEFAULT_ZOOM, MAX_ZOOM, MIN_ZOOM, ZOOM_LEVELS, normalizeZoom, stepZoom } from './zoom';

export function ZoomControl({ zoom, onChange, disabled }) {
  const level = normalizeZoom(zoom);
  const isZoomed = level !== DEFAULT_ZOOM;

  return (
    <div className={'zoom-control' + (isZoomed ? ' zoomed' : '')} role="group" aria-label="Pengaturan zoom layar">
      <button
        type="button"
        className="zoom-btn"
        disabled={disabled || level <= MIN_ZOOM}
        onClick={() => onChange(stepZoom(level, -1))}
        title="Perkecil tampilan (Zoom out)"
        aria-label="Perkecil tampilan"
      >
        <ZoomOut size={15} aria-hidden="true" />
      </button>
      <select
        className="zoom-select"
        aria-label="Tingkat zoom"
        title="Pilih tingkat zoom tampilan"
        disabled={disabled}
        value={level}
        onChange={(event) => onChange(normalizeZoom(event.target.value))}
      >
        {ZOOM_LEVELS.map((step) => (
          <option key={step} value={step}>{step}%</option>
        ))}
      </select>
      <button
        type="button"
        className="zoom-btn"
        disabled={disabled || level >= MAX_ZOOM}
        onClick={() => onChange(stepZoom(level, 1))}
        title="Perbesar tampilan (Zoom in)"
        aria-label="Perbesar tampilan"
      >
        <ZoomIn size={15} aria-hidden="true" />
      </button>
      {isZoomed && (
        <button
          type="button"
          className="zoom-btn zoom-reset"
          disabled={disabled}
          onClick={() => onChange(DEFAULT_ZOOM)}
          title="Kembalikan zoom ke 100%"
          aria-label="Reset zoom ke 100%"
        >
          <RotateCcw size={13} aria-hidden="true" />
        </button>
      )}
    </div>
  );
}
