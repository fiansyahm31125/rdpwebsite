export const APPEARANCE_KEY = 'rdpworkspace.appearance.v1';

export const COLOR_MODES = [
  { value: 'system', label: 'Sistem' },
  { value: 'dark', label: 'Gelap' },
  { value: 'light', label: 'Terang' },
];

export const STYLES = [
  { value: 'minimalism', label: 'Minimalism', defaultMode: 'dark' },
  { value: 'liquid-glass', label: 'Liquid Glass', defaultMode: 'dark' },
  { value: 'material-you', label: 'Material You', defaultMode: 'light' },
  { value: 'terminal', label: 'Terminal', defaultMode: 'dark' },
  { value: 'hand-drawn', label: 'Hand-drawn', defaultMode: 'light' },
  { value: 'y2k-chrome', label: 'Y2K Chrome', defaultMode: 'light' },
  { value: 'bauhaus', label: 'Bauhaus', defaultMode: 'light' },
  { value: 'pixel-art', label: 'Pixel Art', defaultMode: 'dark' },
  { value: 'aurora-gradient', label: 'Aurora Gradient', defaultMode: 'dark' },
  { value: 'vaporwave', label: 'Vaporwave', defaultMode: 'dark' },
  { value: 'manga', label: 'Manga', defaultMode: 'light' },
];

export function resolveAppearance(saved) {
  const style = STYLES.find(option => option.value === saved?.style);
  const mode = COLOR_MODES.find(option => option.value === saved?.mode);
  return {
    mode: mode?.value ?? style?.defaultMode ?? 'dark',
    style: style?.value ?? 'minimalism',
    liteMode: Boolean(saved?.liteMode),
  };
}

export function loadAppearance() {
  try {
    const raw = localStorage.getItem(APPEARANCE_KEY);
    return resolveAppearance(raw ? JSON.parse(raw) : undefined);
  } catch {
    return resolveAppearance();
  }
}

export function saveAppearance(appearance) {
  try {
    localStorage.setItem(APPEARANCE_KEY, JSON.stringify(resolveAppearance(appearance)));
  } catch {}
}

export function getSystemMode() {
  if (typeof window === 'undefined' || !window.matchMedia) return 'dark';
  return window.matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light';
}

export function resolveEffectiveMode(mode) {
  return mode === 'system' ? getSystemMode() : mode;
}

export function applyAppearance(appearance) {
  const resolved = resolveAppearance(appearance);
  const effective = resolveEffectiveMode(resolved.mode);
  const root = document.documentElement;
  root.dataset.mode = effective;
  root.dataset.style = resolved.style;
  root.dataset.lite = resolved.liteMode ? 'true' : 'false';
  const meta = document.querySelector('meta[name="color-scheme"]');
  if (meta) {
    meta.setAttribute('content', resolved.mode === 'system' ? 'light dark' : resolved.mode);
  }
}
