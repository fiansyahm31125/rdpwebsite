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
  { value: '1024x768', label: '1024 × 768 (Ringan)' },
  { value: '800x600', label: '800 × 600 (Hemat)' },
  { value: '2560x1440', label: '2560 × 1440 (2K)' },
  { value: 'server', label: 'Bawaan server' },
];

export const RDP_RESOLUTIONS = [
  { value: 'auto', label: 'Auto Penuh (HD)' },
  { value: 'auto-fhd', label: 'Auto Penuh (Full HD)' },
  { value: 'exact', label: 'Ikuti Kotak' },
  { value: '1920x1080', label: '1920 × 1080 (Full HD)' },
  { value: '1600x900', label: '1600 × 900 (HD+)' },
  { value: '1366x768', label: '1366 × 768' },
  { value: '1280x720', label: '1280 × 720 (HD)' },
  { value: '1024x768', label: '1024 × 768 (Ringan)' },
  { value: '800x600', label: '800 × 600 (Hemat)' },
  { value: '2560x1440', label: '2560 × 1440 (2K QHD)' },
  { value: '3840x2160', label: '3840 × 2160 (4K UHD)' },
];

export const RDP_SCALE_STEPS = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

export function nearestRdpScalePercent(dpr) {
  const target = Math.max(100, Math.min(500, Math.round((Number(dpr) || 1) * 100)));
  return RDP_SCALE_STEPS.reduce((best, step) =>
    Math.abs(step - target) < Math.abs(best - target) ? step : best, 100);
}

function clampEvenDesktopSize(rawW, rawH, maxW = 3840, maxH = 2160) {
  let w = Math.max(320, Number(rawW) || 1280);
  let h = Math.max(240, Number(rawH) || 720);
  if (w > maxW || h > maxH) {
    const down = Math.min(maxW / w, maxH / h);
    w *= down;
    h *= down;
  }
  return {
    width: Math.max(320, Math.min(maxW, Math.round(w) & ~1)),
    height: Math.max(240, Math.min(maxH, Math.round(h) & ~1)),
  };
}

export function computeRdpTargetResolution(resolution, viewportWidth, viewportHeight, dpr = 1, liteMode = false) {
  const mode = String(resolution || 'auto').trim();
  if (mode !== 'auto' && mode !== 'auto-fhd' && mode !== 'exact') {
    const [rawW, rawH] = mode.split('x').map(Number);
    if (Number.isFinite(rawW) && Number.isFinite(rawH) && rawW >= 320 && rawH >= 240) {
      return {
        width: Math.max(320, Math.min(8192, Math.round(rawW) & ~1)),
        height: Math.max(240, Math.min(8192, Math.round(rawH) & ~1)),
        scaleFactor: 100,
      };
    }
  }

  const rawCssW = Number(viewportWidth);
  const rawCssH = Number(viewportHeight);
  const cssW = Number.isFinite(rawCssW) && rawCssW >= 200 ? rawCssW : 1280;
  const cssH = Number.isFinite(rawCssH) && rawCssH >= 200 ? rawCssH : 720;
  const safeDpr = liteMode ? 1 : Math.max(1, Math.min(3, Number(dpr) || 1));

  if (mode === 'exact') {
    return {
      width: Math.max(320, Math.min(8192, Math.round(cssW * safeDpr) & ~1)),
      height: Math.max(240, Math.min(8192, Math.round(cssH * safeDpr) & ~1)),
      scaleFactor: nearestRdpScalePercent(safeDpr),
    };
  }

  if (liteMode) {
    const maxLiteW = cssW < 650 ? 800 : 1024;
    const maxLiteH = cssW < 650 ? 600 : 768;
    const scaleUp = Math.max(1, 640 / cssW, 480 / cssH);
    const size = clampEvenDesktopSize(cssW * scaleUp, cssH * scaleUp, maxLiteW, maxLiteH);
    return {
      width: size.width,
      height: size.height,
      scaleFactor: 100,
    };
  }

  const minW = mode === 'auto-fhd' ? 1920 : 1280;
  const minH = mode === 'auto-fhd' ? 1080 : 720;
  if (cssW >= minW && cssH >= minH) {
    return {
      width: Math.max(320, Math.min(8192, Math.round(cssW * safeDpr) & ~1)),
      height: Math.max(240, Math.min(8192, Math.round(cssH * safeDpr) & ~1)),
      scaleFactor: nearestRdpScalePercent(safeDpr),
    };
  }

  const scaleUp = Math.max(1, minW / cssW, minH / cssH);
  const size = clampEvenDesktopSize(cssW * scaleUp, cssH * scaleUp);
  return {
    width: size.width,
    height: size.height,
    scaleFactor: 100,
  };
}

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

export function computeVncTargetResolution(resolution, viewportWidth, viewportHeight, liteMode = false) {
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
  if (liteMode) {
    const maxLiteW = vpW < 650 ? 800 : 1024;
    const maxLiteH = vpW < 650 ? 600 : 768;
    const scaleUp = Math.max(1, 640 / vpW, 480 / vpH);
    return clampEvenDesktopSize(vpW * scaleUp, vpH * scaleUp, maxLiteW, maxLiteH);
  }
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
