// Pure helpers behind the MCP bridge: key names, coordinates and the password guard.

// AI models charge one token per 28×28 pixels of a picture, whatever its quality.
export const TILE = 28;
// Long edge of a full picture: clear enough to aim with, at 1,100 tokens for a 16:9 screen.
export const MAX_CAPTURE_EDGE = 44 * TILE;
// Pieces smaller than this are hard for a model to read.
const MIN_PART_TILES = 8;
const MAX_PARTS = 3;

const key = (code, scancode, keysym) => ({ code, scancode, keysym });

const NAMED_KEYS = {
  ctrl: key('ControlLeft', 0x1d, 0xffe3),
  alt: key('AltLeft', 0x38, 0xffe9),
  shift: key('ShiftLeft', 0x2a, 0xffe1),
  win: key('MetaLeft', 0xe05b, 0xffeb),
  enter: key('Enter', 0x1c, 0xff0d),
  esc: key('Escape', 0x01, 0xff1b),
  backspace: key('Backspace', 0x0e, 0xff08),
  tab: key('Tab', 0x0f, 0xff09),
  space: key('Space', 0x39, 0x20),
  capslock: key('CapsLock', 0x3a, 0xffe5),
  insert: key('Insert', 0xe052, 0xff63),
  delete: key('Delete', 0xe053, 0xffff),
  home: key('Home', 0xe047, 0xff50),
  end: key('End', 0xe04f, 0xff57),
  pageup: key('PageUp', 0xe049, 0xff55),
  pagedown: key('PageDown', 0xe051, 0xff56),
  up: key('ArrowUp', 0xe048, 0xff52),
  down: key('ArrowDown', 0xe050, 0xff54),
  left: key('ArrowLeft', 0xe04b, 0xff51),
  right: key('ArrowRight', 0xe04d, 0xff53),
  menu: key('ContextMenu', 0xe05d, 0xff67),
};

const ALIASES = {
  control: 'ctrl', option: 'alt', meta: 'win', super: 'win', cmd: 'win', windows: 'win',
  return: 'enter', escape: 'esc', del: 'delete', ins: 'insert', pgup: 'pageup', pgdn: 'pagedown',
  page_up: 'pageup', page_down: 'pagedown', arrowup: 'up', arrowdown: 'down', arrowleft: 'left',
  arrowright: 'right', plus: '=', minus: '-',
};

const CHARACTER_KEYS = {};
[
  [0x02, '1234567890'],
  [0x10, 'qwertyuiop'],
  [0x1e, 'asdfghjkl'],
  [0x2c, 'zxcvbnm'],
].forEach(([first, characters]) => [...characters].forEach((character, index) => {
  const code = /\d/.test(character) ? `Digit${character}` : `Key${character.toUpperCase()}`;
  CHARACTER_KEYS[character] = key(code, first + index, character.charCodeAt(0));
}));
Object.entries({
  '-': ['Minus', 0x0c], '=': ['Equal', 0x0d], '[': ['BracketLeft', 0x1a], ']': ['BracketRight', 0x1b],
  ';': ['Semicolon', 0x27], "'": ['Quote', 0x28], '`': ['Backquote', 0x29], '\\': ['Backslash', 0x2b],
  ',': ['Comma', 0x33], '.': ['Period', 0x34], '/': ['Slash', 0x35],
}).forEach(([character, [code, scancode]]) => {
  CHARACTER_KEYS[character] = key(code, scancode, character.charCodeAt(0));
});
for (let index = 1; index <= 12; index += 1) {
  NAMED_KEYS[`f${index}`] = key(`F${index}`, index <= 10 ? 0x3a + index : 0x4c + index, 0xffbd + index);
}

/** "ctrl+shift+esc" → keys in press order, or null when a name is unknown. */
export function parseKeys(combination) {
  const names = String(combination || '').trim().toLowerCase().split('+').map(name => name.trim());
  if (names.length > 5) return null;
  const keys = names.map(name => {
    const known = ALIASES[name] || name;
    return NAMED_KEYS[known] || CHARACTER_KEYS[known];
  });
  return keys.every(Boolean) ? keys : null;
}

export function charKeysym(character) {
  if (character === '\n') return 0xff0d;
  if (character === '\t') return 0xff09;
  const point = character.codePointAt(0);
  return (point >= 0x20 && point <= 0x7e) || (point >= 0xa0 && point <= 0xff) ? point : 0x01000000 | point;
}

/** Size of the full picture the agent sees, whose pixels are also its coordinates. */
export function captureSize(width, height) {
  const scale = Math.min(1, MAX_CAPTURE_EDGE / Math.max(width, height, 1));
  return { width: Math.round(width * scale), height: Math.round(height * scale) };
}

/** Agent coordinates → remote pixels, or null when they are off the screen. */
export function toRemotePoint(x, y, remote) {
  const seen = captureSize(remote.width, remote.height);
  if (!(x >= 0 && y >= 0 && x <= seen.width && y <= seen.height)) return null;
  return {
    x: Math.min(remote.width - 1, Math.floor(x * remote.width / seen.width)),
    y: Math.min(remote.height - 1, Math.floor(y * remote.height / seen.height)),
  };
}

const SECRET_FIELDS = [
  'savedPassword', 'savedSshPassword', 'savedSessionToken', 'privateKey',
  'password', 'sshPassword', 'sessionToken',
];
const normalize = text => String(text ?? '').replace(/\r\n?/g, '\n').trim();

/** Every credential held by saved profiles and open sessions. */
export function collectSecrets(items) {
  const secrets = new Set();
  for (const item of items) {
    for (const field of SECRET_FIELDS) {
      const secret = normalize(item?.[field]);
      if (secret) secrets.add(secret);
    }
  }
  return secrets;
}

/** Short secrets only count when they are the whole text, or ordinary words would match. */
export function holdsSecret(text, secrets) {
  const value = normalize(text);
  if (!value) return false;
  for (const secret of secrets) {
    if (value === secret || (secret.length >= 4 && value.includes(secret))) return true;
  }
  return false;
}

const SECRET_KEY_SET = new Set(SECRET_FIELDS.map(field => field.toLowerCase()));

/**
 * Replaces credential values anywhere in a function result before it leaves for the agent:
 * a terminal echoing the password it was handed, a database row holding one, a download path.
 * Values under credential-shaped keys are dropped wholesale; longer secrets are replaced inside
 * longer texts, while a short secret only counts when it is the whole value.
 */
export function scrubSecrets(value, secrets) {
  if (!secrets?.size) return value;
  const long = [...secrets].filter(secret => secret.length >= 4).sort((a, b) => b.length - a.length);
  const scrubText = (text) => {
    let out = text;
    for (const secret of long) out = out.split(secret).join('•••');
    return secrets.has(normalize(out)) ? '•••' : out;
  };
  const walk = (item) => {
    if (typeof item === 'string') return scrubText(item);
    if (Array.isArray(item)) return item.map(walk);
    if (item && typeof item === 'object') {
      return Object.fromEntries(Object.entries(item).map(([key, entry]) => [
        key,
        SECRET_KEY_SET.has(key.toLowerCase()) ? '•••' : walk(entry),
      ]));
    }
    return item;
  };
  return walk(value);
}

const READ_ONLY_SQL = new Set(['select', 'with', 'explain', 'pragma', 'show', 'describe', 'desc']);

/** First keyword decides, skipping leading `--`/`/*` comments. The gateway enforces read-only too. */
export function looksReadOnlySql(sql) {
  let rest = String(sql || '').trim();
  for (;;) {
    rest = rest.trimStart();
    if (rest.startsWith('--')) {
      const at = rest.indexOf('\n');
      if (at < 0) return false;
      rest = rest.slice(at + 1);
    } else if (rest.startsWith('/*')) {
      const at = rest.indexOf('*/');
      if (at < 0) return false;
      rest = rest.slice(at + 2);
    } else break;
  }
  const first = rest.split(/[^A-Za-z0-9_]/, 1)[0].toLowerCase();
  return READ_ONLY_SQL.has(first);
}

/** Marks the tiles that differ between two RGBA pictures, ignoring faint compression noise. */
export function changedTiles(before, after, width, height) {
  const columns = Math.ceil(width / TILE);
  const rows = Math.ceil(height / TILE);
  const tiles = new Uint8Array(columns * rows);
  for (let y = 0; y < height; y += 1) {
    const row = Math.floor(y / TILE) * columns;
    for (let x = 0; x < width; x += 1) {
      const tile = row + Math.floor(x / TILE);
      if (tiles[tile]) {
        x = (Math.floor(x / TILE) + 1) * TILE - 1;
        continue;
      }
      const at = (y * width + x) * 4;
      const difference = Math.abs(before[at] - after[at])
        + Math.abs(before[at + 1] - after[at + 1])
        + Math.abs(before[at + 2] - after[at + 2]);
      if (difference > 36) tiles[tile] = 1;
    }
  }
  return { tiles, columns, rows };
}

const union = (a, b) => [Math.min(a[0], b[0]), Math.min(a[1], b[1]), Math.max(a[2], b[2]), Math.max(a[3], b[3])];

/** Joins boxes that lie within `gap` tiles of each other. */
function joinBoxes(boxes, gap) {
  const joined = [];
  for (let box of boxes) {
    for (let index = 0; index < joined.length; index += 1) {
      const other = joined[index];
      if (box[0] < other[2] + gap && other[0] < box[2] + gap && box[1] < other[3] + gap && other[1] < box[3] + gap) {
        box = union(box, other);
        joined.splice(index, 1);
        index = -1;
      }
    }
    joined.push(box);
  }
  return joined;
}

function widen(start, end, limit) {
  const size = Math.min(limit, Math.max(end - start + 2, MIN_PART_TILES));
  const first = Math.max(0, Math.min(limit - size, Math.round((start + end - size) / 2)));
  return [first, first + size];
}

/**
 * Pixel areas worth sending for a set of changed tiles: none when nothing changed, and the
 * whole picture when pieces would hardly be cheaper.
 */
export function changedAreas({ tiles, columns, rows }, width, height) {
  const changed = [];
  tiles.forEach((value, index) => {
    const x = index % columns;
    const y = Math.floor(index / columns);
    if (value) changed.push([x, y, x + 1, y + 1]);
  });
  if (changed.length === 0) return [];
  let boxes = joinBoxes(changed, 2).map(([left, top, right, bottom]) => {
    const [x1, x2] = widen(left, right, columns);
    const [y1, y2] = widen(top, bottom, rows);
    return [x1, y1, x2, y2];
  });
  boxes = joinBoxes(boxes, 0);
  if (boxes.length > MAX_PARTS) boxes = [boxes.reduce(union)];
  const cost = boxes.reduce((sum, [x1, y1, x2, y2]) => sum + (x2 - x1) * (y2 - y1), 0);
  if (cost > columns * rows * 0.7) return [[0, 0, width, height]];
  return boxes.map(([x1, y1, x2, y2]) => [
    x1 * TILE, y1 * TILE, Math.min(width, x2 * TILE), Math.min(height, y2 * TILE),
  ]);
}

/**
 * Whether a terminal's last line asks for a password, which it then does not show. Git names the
 * address in quotes: Password for 'https://user@github.com':
 */
export function isPasswordPrompt(text) {
  const last = String(text ?? '').trimEnd().split('\n').at(-1) || '';
  return /(password|passphrase|passcode|kata sandi|sandi|\bpin)\b( for '[^']*')?[^:]*:$/i.test(last.trim());
}

/**
 * Runs in the page: where typed text would go, looking through frames and shadow roots. A frame of
 * another site cannot be looked into.
 */
export const FOCUSED_FIELD = `(() => {
  let field = document.activeElement;
  for (;;) {
    if (field?.shadowRoot?.activeElement) field = field.shadowRoot.activeElement;
    else if (field?.tagName === 'IFRAME' || field?.tagName === 'FRAME') {
      let inner = null;
      try { inner = field.contentDocument; } catch {}
      if (!inner) return { kind: 'frame' };
      field = inner.activeElement;
    } else break;
  }
  return {
    kind: field?.tagName === 'INPUT' && field.type === 'password' ? 'password' : 'other',
    host: field?.ownerDocument.location.hostname || location.hostname,
    page: performance.timeOrigin,
  };
})()`;

/** Whether a page belongs to the site a password was saved for: the same host or one below it. */
export function isHostOf(pageHost, savedHost) {
  const page = String(pageHost || '').toLowerCase();
  const saved = String(savedHost || '').toLowerCase().replace(/^www\./, '');
  return Boolean(saved) && (page === saved || page.endsWith(`.${saved}`));
}
