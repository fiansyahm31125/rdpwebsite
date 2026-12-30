const LETTERS = 'abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ';
const DIGITS = '23456789';
const SYMBOLS = '!@#$%^&*-_=+?';

function randomBelow(limit) {
  const values = new Uint32Array(1);
  const fair = Math.floor(2 ** 32 / limit) * limit;
  do crypto.getRandomValues(values); while (values[0] >= fair);
  return values[0] % limit;
}

/** A random password with every chosen kind of character, without look-alikes such as l and 1. */
export function generatePassword(length, { digits = true, symbols = true } = {}) {
  const kinds = [LETTERS, ...(digits ? [DIGITS] : []), ...(symbols ? [SYMBOLS] : [])];
  const all = kinds.join('');
  const size = Math.max(kinds.length, Math.min(128, Math.floor(length) || 0));
  for (;;) {
    const password = Array.from({ length: size }, () => all[randomBelow(all.length)]).join('');
    if (kinds.every(kind => [...kind].some(character => password.includes(character)))) return password;
  }
}

/** Entries in a section ("all", "favorite", "ai" or "folder:…") that match the search. */
export function filterEntries(entries, section, query) {
  const wanted = query.trim().toLowerCase();
  return entries.filter((entry) => {
    if (section === 'favorite' && !entry.favorite) return false;
    if (section === 'ai' && !entry.aiAllowed) return false;
    if (section.startsWith('folder:') && entry.folder !== section.slice(7)) return false;
    return !wanted || [entry.name, entry.username, entry.uri].some(text => text.toLowerCase().includes(wanted));
  });
}

/** Address to open for a saved site, or null when it is not a web address. */
export function siteUrl(uri) {
  try {
    const url = new URL(uri.includes('://') ? uri : `https://${uri}`);
    return ['http:', 'https:'].includes(url.protocol) ? url.href : null;
  } catch {
    return null;
  }
}
