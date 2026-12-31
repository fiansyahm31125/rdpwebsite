/** Time to finish work in open sessions when an update appears while the app is in use. */
export const GRACE_MS = 10 * 60_000;
export const RECHECK_MS = 30 * 60_000;

/**
 * Whether a found update is only announced or already locks the app. foundAt is when it was
 * first seen, or null when there is none. Without open sessions there is nothing to finish.
 */
export function updateGate({ foundAt, sessionCount, locked = false, now }) {
  if (foundAt === null) return 'open';
  if (locked || sessionCount === 0 || now >= foundAt + GRACE_MS) return 'locked';
  return 'grace';
}
