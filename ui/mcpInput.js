// Pure helpers behind the MCP bridge: key names, coordinates and the password guard.

// Long edge of the pictures sent to the agent; larger ones are scaled down by AI models anyway.
export const MAX_CAPTURE_EDGE = 1568;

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
