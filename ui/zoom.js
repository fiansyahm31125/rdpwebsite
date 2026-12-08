export const ZOOM_LEVELS = [50, 67, 75, 80, 90, 100, 110, 125, 150, 175, 200];
export const DEFAULT_ZOOM = 100;
export const MIN_ZOOM = ZOOM_LEVELS[0];
export const MAX_ZOOM = ZOOM_LEVELS[ZOOM_LEVELS.length - 1];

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
