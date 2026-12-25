// Chrome only sends screencast frames while it is painting the page. A tab that is not the
// active one, or whose window is minimized or covered, stays silent after a click, so the
// session also takes screenshots on its own.

// After input: take a screenshot at these moments unless a screencast frame arrived first.
export const AFTER_INPUT_DELAYS_MS = [120, 1200, 4000];

// A screenshot waiting in a hidden tab delays the next click, so the periodic poll stays out of
// the way while the user is interacting.
export const IDLE_AFTER_INPUT_MS = 8000;

export function needsSnapshot(lastFrameAt, since) {
  return lastFrameAt < since;
}

// Screenshots come at device resolution; keep them the size the screencast would have sent.
export function fitWithin(width, height, maxWidth, maxHeight) {
  const scale = Math.min(1, maxWidth / width, maxHeight / height);
  return { width: Math.round(width * scale), height: Math.round(height * scale) };
}

// First retry right away, since most drops are brief, then slow down.
export function reconnectDelayMs(attempts) {
  return [300, 1000, 2000, 3000][attempts] ?? 5000;
}
