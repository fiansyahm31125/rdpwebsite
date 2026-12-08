export const ZOOM_LEVELS = [50, 67, 75, 80, 90, 100, 110, 125, 150, 175, 200];
export const DEFAULT_ZOOM = 100;
export const MIN_ZOOM = ZOOM_LEVELS[0];
export const MAX_ZOOM = ZOOM_LEVELS[ZOOM_LEVELS.length - 1];

export const VNC_RESOLUTIONS = [
  { value: 'auto', label: 'Resolusi Auto' },
  { value: '1920x1080', label: '1920 × 1080 (Full HD)' },
  { value: '1600x900', label: '1600 × 900 (HD+)' },
  { value: '1366x768', label: '1366 × 768' },
  { value: '1280x720', label: '1280 × 720 (HD)' },
  { value: '2560x1440', label: '2560 × 1440 (2K)' },
  { value: 'server', label: 'Bawaan server' },
];

export function normalizeZoom(raw) {
  const num = Number(raw);
  if (!Number.isFinite(num)) return DEFAULT_ZOOM;
  const clamped = Math.max(MIN_ZOOM, Math.min(MAX_ZOOM, Math.round(num)));
  return ZOOM_LEVELS.reduce((best, step) =>
    Math.abs(step - clamped) < Math.abs(best - clamped) ? step : best, DEFAULT_ZOOM);
}

export function stepZoom(current, direction) {
  const level = normalizeZoom(current);
  const index = ZOOM_LEVELS.indexOf(level);
  const nextIndex = Math.max(0, Math.min(ZOOM_LEVELS.length - 1, index + (direction >= 0 ? 1 : -1)));
  return ZOOM_LEVELS[nextIndex];
}

export function computeVncTargetResolution(resolution, viewportWidth, viewportHeight) {
  const mode = String(resolution || 'auto').trim();
  if (mode === 'server') return null;

  if (mode !== 'auto') {
    const [rawW, rawH] = mode.split('x').map(Number);
    if (Number.isFinite(rawW) && Number.isFinite(rawH) && rawW >= 640 && rawH >= 480) {
      return { width: Math.round(rawW) & ~1, height: Math.round(rawH) & ~1 };
    }
  }

  const vpW = Math.max(320, Number(viewportWidth) || 1280);
  const vpH = Math.max(240, Number(viewportHeight) || 720);
  const minW = 1280;
  const minH = 720;
  const scaleUp = Math.max(1, minW / vpW, minH / vpH);
  const width = Math.max(640, Math.min(3840, Math.round(vpW * scaleUp) & ~1));
  const height = Math.max(480, Math.min(2160, Math.round(vpH * scaleUp) & ~1));
  return { width, height };
}

export function computeZoomedSize({ viewportWidth, viewportHeight, contentWidth, contentHeight, scaleMode, zoom }) {
  const vpW = Math.max(1, Number(viewportWidth) || 0);
  const vpH = Math.max(1, Number(viewportHeight) || 0);
  const fbW = Number(contentWidth) > 0 ? Number(contentWidth) : vpW;
  const fbH = Number(contentHeight) > 0 ? Number(contentHeight) : vpH;
  const factor = normalizeZoom(zoom) / 100;

  let baseW;
  let baseH;
  if (scaleMode === 'real') {
    baseW = fbW;
    baseH = fbH;
  } else {
    const fitRatio = Math.min(vpW / fbW, vpH / fbH);
    baseW = fbW * fitRatio;
    baseH = fbH * fitRatio;
  }

  return {
    width: Math.max(1, Math.round(baseW * factor)),
    height: Math.max(1, Math.round(baseH * factor)),
  };
}
