import { isDatabaseProtocol, protocolOf } from './protocols.js';

/** What the gateway needs to open the database of a session. */
export function connectRequest({ profile, password, sshPassword }) {
  const engine = protocolOf(profile);
  return {
    engine,
    host: String(profile.host || '127.0.0.1').trim(),
    port: Number(profile.port) || (engine === 'postgres' ? 5432 : 3306),
    database: String(profile.database || (engine === 'sqlite' ? ':memory:' : '')).trim(),
    username: String(profile.username || '').trim(),
    password: String(password || ''),
    readOnly: Boolean(profile.readOnly),
    useSsh: Boolean(profile.useSsh),
    sshHost: String(profile.sshHost || '').trim(),
    sshPort: Number(profile.sshPort || 22) || 22,
    sshUsername: String(profile.sshUsername || '').trim(),
    sshPassword: String(sshPassword || ''),
    sshFingerprint: String(profile.sshFingerprint || '').trim(),
  };
}

/**
 * An open tab keeps the profile it was started with. This gives the session with the profile as
 * it is saved now, or the same session when nothing changed that matters to the connection.
 */
export function refreshedSession(session, saved) {
  if (!saved || !isDatabaseProtocol(protocolOf(saved))) return session;
  const next = {
    ...session,
    profile: saved,
    // Passwords that are not saved with the profile are only known from when the tab was opened.
    password: saved.savePassword ? saved.savedPassword || '' : session.password,
    sshPassword: saved.savePassword ? saved.savedSshPassword || '' : session.sshPassword,
  };
  const same = saved.name === session.profile.name
    && JSON.stringify(connectRequest(next)) === JSON.stringify(connectRequest(session));
  return same ? session : next;
}
