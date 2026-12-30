import { useEffect, useMemo, useSyncExternalStore } from 'react';
import { captureSize, changedAreas, changedTiles, charKeysym, collectSecrets, holdsSecret, parseKeys, scrubSecrets, toRemotePoint } from './mcpInput';
import { protocolOf } from './protocols';

const RETRY_MS = 2000;
const ACTIVITY_MS = 4000;
// A little longer than a copied password stays on the clipboard (CLIPBOARD_LIFETIME in src/vault.rs).
const COPIED_MS = 40_000;
const MAX_REGION_EDGE = 1092;
const MIN_REGION_EDGE = 224;
const MAX_FRAMES = 12;

// Until the gateway answers, assume MCP is on so that nothing slips through.
let state = { enabled: true, known: false, activeSession: null };
let secrets = new Set();
// Saved passwords an agent has put on the clipboard.
const copied = new Map();
let activityTimer = null;
const link = { socket: null, report: '' };
const listeners = new Set();
const remotes = new Map();
// Screens as last seen, by session and agent: "seen" is what it was sent, "moved" the last check.
const frames = new Map();

function setState(patch) {
  state = { ...state, ...patch };
  listeners.forEach(listener => listener());
}

function subscribe(listener) {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useMcpState() {
  return useSyncExternalStore(subscribe, () => state);
}

const isSecret = text => holdsSecret(text, secrets) || holdsSecret(text, copied.keys());

function guardCopied(text) {
  clearTimeout(copied.get(text));
  copied.set(text, setTimeout(() => copied.delete(text), COPIED_MS));
}

/** While MCP is on, an agent could paste the clipboard on the remote and read it there. */
export function isGuardedText(text) {
  return state.enabled && isSecret(text);
}

export const GUARDED_CLIPBOARD_MESSAGE = 'Clipboard berisi password, jadi tidak dikirim ke remote selama MCP aktif.';

/**
 * Puts the guard in front of everything that sends a clipboard to an RDP session, including the
 * library's own monitoring. Returns a function that stops watching.
 */
export function guardRdpClipboard(session, ClipboardData, onBlocked) {
  const send = session.onClipboardPaste.bind(session);
  let sentSecret = false;
  const texts = data => data.items().map(item => item.value()).filter(value => typeof value === 'string');
  session.onClipboardPaste = (data) => {
    const secret = texts(data).some(isSecret);
    if (secret && state.enabled) {
      onBlocked();
      return send(new ClipboardData());
    }
    sentSecret = secret;
    return send(data);
  };
  return subscribe(() => {
    if (!state.enabled || !sentSecret) return;
    sentSecret = false;
    send(new ClipboardData()).catch(() => {});
  });
}

/** Calls back when MCP turns on after a password had already reached the remote clipboard. */
export function watchSentText(clear) {
  let sentSecret = false;
  const stop = subscribe(() => {
    if (!state.enabled || !sentSecret) return;
    sentSecret = false;
    clear();
  });
  return { stop, sent(text) { sentSecret = isSecret(text); } };
}

function remember(key, frame) {
  frames.delete(key);
  frames.set(key, frame);
  if (frames.size > MAX_FRAMES) frames.delete(frames.keys().next().value);
}

const pictures = {};

/** Draws part of the remote screen; a kept canvas is reused by the frequent checks. */
function draw(canvas, source, width, height, kept) {
  const picture = (kept && pictures[kept]) || document.createElement('canvas');
  if (kept) pictures[kept] = picture;
  if (picture.width !== width) picture.width = width;
  if (picture.height !== height) picture.height = height;
  const context = picture.getContext('2d', { alpha: false, willReadFrequently: true });
  context.imageSmoothingQuality = 'high';
  context.drawImage(canvas, ...source, 0, 0, width, height);
  return { picture, context };
}

const encode = picture => picture.toDataURL('image/jpeg', 0.88).split(',')[1];

function screen(canvas) {
  const size = captureSize(canvas.width, canvas.height);
  const { picture, context } = draw(canvas, [0, 0, canvas.width, canvas.height], size.width, size.height, 'screen');
  return { ...size, picture, pixels: context.getImageData(0, 0, size.width, size.height).data };
}

function difference(before, now) {
  return before?.width === now.width && before.height === now.height
    ? changedTiles(before.pixels, now.pixels, now.width, now.height)
    : null;
}

const frameOf = ({ width, height, pixels }) => ({ width, height, pixels });

/** How many tiles changed since the last check. */
function moved(canvas, key) {
  const now = screen(canvas);
  const change = difference(frames.get(key), now);
  remember(key, frameOf(now));
  return change ? change.tiles.reduce((sum, tile) => sum + tile, 0) : now.width * now.height;
}

/** A region at the remote's own resolution, as that is all the detail there is. */
function captureRegion(canvas, region) {
  const seen = captureSize(canvas.width, canvas.height);
  const area = [
    Math.max(0, Math.floor(region[0])), Math.max(0, Math.floor(region[1])),
    Math.min(seen.width, Math.ceil(region[2])), Math.min(seen.height, Math.ceil(region[3])),
  ];
  const [left, top, right, bottom] = area;
  if (!(right > left && bottom > top)) return null;
  const ratio = canvas.width / seen.width;
  const source = [left, top, right - left, bottom - top].map(value => value * ratio);
  const edge = Math.max(source[2], source[3]);
  const scale = Math.min(Math.max(1, MIN_REGION_EDGE / edge), MAX_REGION_EDGE / edge);
  const { picture } = draw(canvas, source, Math.max(1, Math.round(source[2] * scale)), Math.max(1, Math.round(source[3] * scale)));
  return { ...seen, parts: [{ image: encode(picture), area }] };
}

function captureScreen(canvas, key, onlyChanges) {
  const now = screen(canvas);
  const change = onlyChanges ? difference(frames.get(key), now) : null;
  const areas = change
    ? changedAreas(change, now.width, now.height)
    : [[0, 0, now.width, now.height]];
  remember(key, frameOf(now));
  return {
    width: now.width,
    height: now.height,
    parts: areas.map((area) => {
      const [left, top, right, bottom] = area;
      const size = [right - left, bottom - top];
      return { image: encode(draw(now.picture, [left, top, ...size], ...size).picture), area };
    }),
  };
}

/**
 * Errors are fixed sentences: details of a failure could carry connection data. Function results
 * are scrubbed of credential values before they leave, whatever the session put in them.
 */
async function run(remote, op, session) {
  if (op.kind === 'call') {
    if (typeof remote.call !== 'function') {
      return { error: 'Sesi ini tidak punya fungsi yang bisa dipanggil. Gunakan screenshot dan act.' };
    }
    try {
      const data = await remote.call(op.function, op.args || {});
      return { data: scrubSecrets(data, secrets) };
    } catch (error) {
      const message = scrubSecrets(String(error?.message || error || 'Fungsi gagal dijalankan.'), secrets);
      return { error: message.slice(0, 500) || 'Fungsi gagal dijalankan.' };
    }
  }
  if (op.kind === 'secret') {
    // Sessions that can tell where the text would land refuse anything but a password field.
    if (remote.secret) {
      try {
        await remote.secret(op.text, op);
      } catch (error) {
        return { error: scrubSecrets(String(error?.message || 'Sandi gagal diketik.'), new Set([op.text])) };
      }
    } else {
      remote.text([...op.text]);
    }
    return { data: null };
  }
  const canvas = remote.canvas?.();
  if (!canvas?.width || !canvas.height) return { error: 'Layar remote belum tampil.' };
  if (op.kind === 'capture') {
    const data = op.region
      ? captureRegion(canvas, op.region)
      : captureScreen(canvas, `seen ${session} ${op.viewer}`, op.changes);
    return data ? { data } : { error: 'region berada di luar layar.' };
  }
  if (op.kind === 'moved') return { data: moved(canvas, `moved ${session} ${op.viewer}`) };
  if (op.kind === 'pointer' || op.kind === 'wheel') {
    const point = toRemotePoint(op.x, op.y, canvas);
    if (!point) return { error: 'Koordinat berada di luar layar. Ambil screenshot baru.' };
    if (op.kind === 'wheel') remote.wheel(op.direction, point);
    else remote.pointer(op.action, op.button, point);
    return { data: null };
  }
  if (op.kind === 'text') {
    remote.text([...op.text]);
    return { data: null };
  }
  if (op.kind === 'keys') {
    const keys = parseKeys(op.keys);
    if (!keys) return { error: 'Nama tombol tidak dikenal. Contoh: enter, ctrl+c, win+r, f5.' };
    remote.keys(keys);
    return { data: null };
  }
  return { error: 'Perintah tidak dikenal.' };
}

const BUTTONS = { left: 0, middle: 1, right: 2 };

/** Input goes straight to the RDP engine, so the tab may be hidden and the user's mouse stays free. */
export function rdpRemote({ canvas, session, backend }) {
  const { DeviceEvent, InputTransaction } = backend;
  const send = (events) => {
    const transaction = new InputTransaction();
    events.forEach(event => transaction.addEvent(event));
    session.applyInputs(transaction);
  };
  return {
    canvas,
    pointer(action, button, { x, y }) {
      const events = [DeviceEvent.mouseMove(x, y)];
      if (action === 'down') events.push(DeviceEvent.mouseButtonPressed(BUTTONS[button]));
      if (action === 'up') events.push(DeviceEvent.mouseButtonReleased(BUTTONS[button]));
      send(events);
    },
    wheel(direction, { x, y }) {
      const vertical = direction === 'up' || direction === 'down';
      const amount = direction === 'up' || direction === 'left' ? 120 : -120;
      send([DeviceEvent.mouseMove(x, y), DeviceEvent.wheelRotations(vertical, amount, 0)]);
    },
    text(characters) {
      send(characters.flatMap((character) => {
        const scancode = { '\n': 0x1c, '\t': 0x0f }[character];
        return scancode
          ? [DeviceEvent.keyPressed(scancode), DeviceEvent.keyReleased(scancode)]
          : [DeviceEvent.unicodePressed(character), DeviceEvent.unicodeReleased(character)];
      }));
    },
    keys(keys) {
      send([
        ...keys.map(({ scancode }) => DeviceEvent.keyPressed(scancode)),
        ...keys.toReversed().map(({ scancode }) => DeviceEvent.keyReleased(scancode)),
      ]);
    },
  };
}

const VNC_BUTTONS = { left: 1, middle: 2, right: 4 };
const VNC_WHEEL = { up: 8, down: 16, left: 32, right: 64 };

export function vncRemote({ canvas, rfb, RFB }) {
  let held = 0;
  const pointer = ({ x, y }, mask) => RFB.messages.pointerEvent(rfb._sock, x, y, mask);
  return {
    canvas,
    pointer(action, button, point) {
      if (action === 'down') held |= VNC_BUTTONS[button];
      if (action === 'up') held &= ~VNC_BUTTONS[button];
      pointer(point, held);
    },
    wheel(direction, point) {
      pointer(point, held | VNC_WHEEL[direction]);
      pointer(point, held);
    },
    text(characters) {
      characters.forEach(character => rfb.sendKey(charKeysym(character), null));
    },
    keys(keys) {
      keys.forEach(({ keysym, code }) => rfb.sendKey(keysym, code, true));
      keys.toReversed().forEach(({ keysym, code }) => rfb.sendKey(keysym, code, false));
    },
  };
}

/** Offers a live session to the bridge; returns a function that withdraws it. */
export function offerRemote(sessionId, remote) {
  remotes.set(sessionId, remote);
  return () => {
    if (remotes.get(sessionId) !== remote) return;
    remotes.delete(sessionId);
    [...frames.keys()].filter(key => key.includes(sessionId)).forEach(key => frames.delete(key));
  };
}

const VISUAL_PROTOCOLS = new Set(['rdp', 'vnc', 'chrome', 'app']);

/**
 * The only description of the sessions that leaves the UI for MCP: id, name, protocol, flags.
 * Never a host, username or password — those stay inside the session components, which is also
 * why the agent reaches those sessions only by calling their functions.
 */
function describe(sessions, statuses) {
  return sessions.map(({ id, profile }) => {
    const protocol = protocolOf(profile);
    return {
      id,
      name: holdsSecret(profile.name, secrets) ? 'Tanpa nama' : String(profile.name || ''),
      protocol,
      connected: statuses[id] === 'Terhubung',
      viewOnly: Boolean(profile.viewOnly),
      readOnly: Boolean(profile.readOnly),
      visual: VISUAL_PROTOCOLS.has(protocol),
    };
  });
}

export function useMcpBridge({ url, active, profiles, sessions, statuses }) {
  useMemo(() => {
    secrets = collectSecrets([...profiles, ...sessions, ...sessions.map(session => session.profile)]);
  }, [profiles, sessions]);
  const report = JSON.stringify({ type: 'sessions', sessions: describe(sessions, statuses) });

  useEffect(() => {
    link.report = report;
    if (link.socket?.readyState === WebSocket.OPEN) link.socket.send(report);
  }, [report]);

  useEffect(() => {
    if (!active) {
      setState({ enabled: false, known: true });
      return undefined;
    }
    let closed = false;
    let retry = null;
    const connect = () => {
      const socket = new WebSocket(url);
      link.socket = socket;
      socket.onopen = () => socket.send(link.report);
      socket.onmessage = async ({ data }) => {
        const message = JSON.parse(data);
        if (message.type === 'state') {
          setState({ enabled: Boolean(message.enabled), known: true });
        } else if (message.type === 'guard') {
          guardCopied(message.text.trim());
        } else if (message.type === 'command') {
          let result = { error: 'Perintah gagal dijalankan pada sesi ini.' };
          try {
            const remote = remotes.get(message.session);
            result = remote
              ? await run(remote, message.op, message.session)
              : { error: 'Sesi belum terhubung.' };
          } catch {}
          socket.send(JSON.stringify({ type: 'result', id: message.id, ...result }));
          clearTimeout(activityTimer);
          activityTimer = setTimeout(() => setState({ activeSession: null }), ACTIVITY_MS);
          if (state.activeSession !== message.session) setState({ activeSession: message.session });
        }
      };
      socket.onclose = () => {
        if (!closed) retry = setTimeout(connect, RETRY_MS);
      };
    };
    connect();
    return () => {
      closed = true;
      clearTimeout(retry);
      link.socket?.close();
    };
  }, [url, active]);
}
