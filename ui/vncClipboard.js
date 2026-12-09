const EXTENDED_CLIPBOARD_FORMAT_TEXT = 1;
const EXTENDED_CLIPBOARD_ACTION_NOTIFY = 1 << 27;

export const VNC_RFB_PASTE_DELAY_MS = 180;
export const VNC_SSH_PASTE_DELAY_MS = 25;
export const VNC_CLIPBOARD_ECHO_WINDOW_MS = 3000;

export function normalizeVncNewlines(text) {
  return String(text ?? '').replace(/\r\n|\r/g, '\n');
}

export function parseX11Display(desktopName, vncPort) {
  const name = String(desktopName || '');
  const match = name.match(/:(\d{1,3}(?:\.\d{1,2})?)(?=\s|\)|$)/);
  if (match) {
    return `:${match[1]}`;
  }
  const port = Number(vncPort);
  if (Number.isInteger(port) && port >= 5900 && port <= 5999) {
    return `:${port - 5900}`;
  }
  return '';
}

export function supportsExtendedClipboard(rfb) {
  return Boolean(
    rfb?._clipboardServerCapabilitiesFormats?.[EXTENDED_CLIPBOARD_FORMAT_TEXT] &&
    rfb?._clipboardServerCapabilitiesActions?.[EXTENDED_CLIPBOARD_ACTION_NOTIFY]
  );
}

const LEGACY_ISO8859_1_REPLACEMENTS = new Map([
  ['\u2026', '...'],
  ['\u2022', '*'],
  ['\u25e6', '*'],
  ['\u25aa', '*'],
  ['\u2013', '-'],
  ['\u2014', '-'],
  ['\u2212', '-'],
  ['\u201c', '"'],
  ['\u201d', '"'],
  ['\u201e', '"'],
  ['\u2018', "'"],
  ['\u2019', "'"],
  ['\u201a', "'"],
  ['\u00a0', ' '],
  ['\u202f', ' '],
  ['\u2009', ' '],
  ['\u200b', ''],
  ['\u200c', ''],
  ['\u200d', ''],
  ['\ufeff', ''],
]);

export function prepareLegacyClientCutText(text) {
  const normalized = normalizeVncNewlines(text);
  let out = '';
  for (const ch of normalized) {
    const mapped = LEGACY_ISO8859_1_REPLACEMENTS.get(ch);
    out += mapped !== undefined ? mapped : ch;
  }
  return out;
}

export function prepareVncClipboardText(text, rfb) {
  const normalized = normalizeVncNewlines(text);
  if (supportsExtendedClipboard(rfb)) {
    return normalized;
  }
  return prepareLegacyClientCutText(normalized);
}

export function isVncPasteShortcut(event) {
  if (!event) return false;
  if (!(event.ctrlKey || event.metaKey)) return false;
  if (event.altKey) return false;
  if (typeof event.getModifierState === 'function' && event.getModifierState('AltGraph')) {
    return false;
  }
  return event.code === 'KeyV' || String(event.key || '').toLowerCase() === 'v';
}

export function sendVncPasteKeys(rfb, { withShift = false } = {}) {
  if (!rfb) return;
  try {
    rfb.focus();
    const kb = rfb._keyboard;
    kb?._interruptAltGrSequence?.();
    const downList = kb?._keyDownList || {};
    const ctrlAlreadyDown = Boolean(downList.ControlLeft || downList.ControlRight);
    const shiftAlreadyDown = Boolean(downList.ShiftLeft || downList.ShiftRight);

    if (!ctrlAlreadyDown) {
      rfb.sendKey(0xffe3, 'ControlLeft', true);
    }
    if (withShift && !shiftAlreadyDown) {
      rfb.sendKey(0xffe1, 'ShiftLeft', true);
    }
    const vKeysym = withShift ? 0x0056 : 0x0076;
    rfb.sendKey(vKeysym, 'KeyV', true);
    rfb.sendKey(vKeysym, 'KeyV', false);
    if (withShift && !shiftAlreadyDown) {
      rfb.sendKey(0xffe1, 'ShiftLeft', false);
    }
    if (!ctrlAlreadyDown) {
      rfb.sendKey(0xffe3, 'ControlLeft', false);
    }
  } catch {}
}
