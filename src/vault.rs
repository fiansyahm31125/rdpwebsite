//! A password vault in the manner of Bitwarden, whose passwords can be used without being shown.
//!
//! Everything is encrypted with a random key. That key is stored twice: locked with the master
//! password, and locked with the user's Windows account. The second copy is what makes it possible
//! to turn the master password off, or to reset a forgotten one without losing the contents. So the
//! master password keeps out people and agents that go through ShellCrab, but not a program that
//! runs under the same Windows account and goes after the file. Every reset is written to a log
//! that can be read without the master password.
//!
//! While the vault is open the key lives in memory only. The gateway puts passwords on the
//! clipboard or types them into a session itself; the UI gets to see one only in return for the
//! master password. A window can use the vault only with the token it was given for unlocking.
//!
//! The file is read again for every operation, because the desktop app and a separate gateway may
//! share it.

use std::{
    num::NonZeroU32,
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    pbkdf2,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::{OsClipboardContent, os_clipboard};

const ITERATIONS: u32 = if cfg!(test) { 1_000 } else { 600_000 };
const MIN_MASTER_CHARS: usize = 8;
/// What a reset sets the master password to. The UI shows it and urges to change it.
pub const DEFAULT_MASTER: &str = "shellcrab123";
const MAX_LOG_LINES: usize = 1_000;
/// Marks a key stored on a system without a built-in way to encrypt it for the user.
const PLAIN_PREFIX: &str = "plain:";
const MAX_ENTRIES: usize = 2_000;
const MAX_LINE_CHARS: usize = 300;
const MAX_NOTES_CHARS: usize = 5_000;
/// Shorter ones would match ordinary text everywhere.
const MIN_SCRUB_CHARS: usize = 4;
const CLIPBOARD_LIFETIME: Duration = Duration::from_secs(30);
const DEFAULT_LOCK_MINUTES: u32 = 15;
const MAX_LOCK_MINUTES: u32 = 24 * 60;

#[derive(Debug)]
pub struct Locked;

impl std::fmt::Display for Locked {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Brankas sandi terkunci. Minta pengguna membukanya lewat tombol Sandi di ShellCrab.")
    }
}

impl std::error::Error for Locked {}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Entry {
    /// Empty for a new entry.
    pub id: String,
    pub name: String,
    pub username: String,
    /// Empty in a change keeps the present password; always empty towards the UI.
    pub password: String,
    pub uri: String,
    pub notes: String,
    pub folder: String,
    pub favorite: bool,
    pub ai_allowed: bool,
}

impl std::fmt::Debug for Entry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Entry({})", self.name)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Contents {
    lock_minutes: u32,
    entries: Vec<Entry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Box64 {
    nonce: String,
    data: String,
}

/// How to get at the key of the contents.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Access {
    iterations: u32,
    /// New with every change of access, which is how other ShellCrabs notice one.
    salt: String,
    /// The key locked with the master password; missing while that is turned off.
    master: Option<Box64>,
    /// The key locked with the user's account on this computer.
    recovery: String,
    #[serde(default)]
    default_master: bool,
}

#[derive(Serialize, Deserialize)]
struct Sealed {
    version: u32,
    access: Access,
    contents: Box64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LogLine {
    /// Seconds since 1970.
    time: u64,
    kind: String,
    text: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    exists: bool,
    /// Whether the master password is turned on.
    protected: bool,
    default_master: bool,
}

struct Unlocked {
    key: [u8; 32],
    access: Access,
    /// One for every window that supplied the master password.
    tokens: Vec<String>,
    used: Instant,
    lock_after: Option<Duration>,
}

#[derive(Default)]
struct State {
    unlocked: Option<Unlocked>,
    /// Typed for agents since the start; hidden from them even after the vault locked.
    given: Vec<String>,
}

#[derive(Default)]
pub struct Vault {
    /// Without a path the vault does not exist.
    path: Option<PathBuf>,
    state: Mutex<State>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Listing {
    lock_minutes: u32,
    entries: Vec<Entry>,
}

/// What an agent may know of an entry.
pub struct AgentEntry {
    pub name: String,
    pub username: String,
    pub uri: String,
}

pub enum AgentView {
    Missing,
    Locked,
    Open(Vec<AgentEntry>),
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Field {
    Username,
    #[default]
    Password,
}

fn random<const N: usize>() -> [u8; N]
where
    [u8; N]: AsMut<[u8]>,
{
    let mut bytes = [0; N];
    rand::Rng::fill_bytes(&mut rand::rng(), &mut bytes[..]);
    bytes
}

async fn derive(master: &str, salt: &str, iterations: u32) -> Result<[u8; 32]> {
    let salt = STANDARD.decode(salt).context("Berkas brankas rusak.")?;
    let rounds = NonZeroU32::new(iterations).context("Berkas brankas rusak.")?;
    let master = master.to_owned();
    // Slow on purpose, so off the async threads.
    Ok(tokio::task::spawn_blocking(move || {
        let mut key = [0; 32];
        pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, rounds, &salt, master.as_bytes(), &mut key);
        key
    })
    .await?)
}

fn cipher(key: &[u8; 32]) -> Result<LessSafeKey> {
    let key = UnboundKey::new(&AES_256_GCM, key).ok().context("Kunci brankas tidak valid.")?;
    Ok(LessSafeKey::new(key))
}

fn seal(key: &[u8; 32], mut data: Vec<u8>) -> Result<Box64> {
    let nonce = random::<12>();
    cipher(key)?
        .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut data)
        .ok()
        .context("Brankas gagal dienkripsi.")?;
    Ok(Box64 {
        nonce: STANDARD.encode(nonce),
        data: STANDARD.encode(data),
    })
}

/// `None` when the key does not fit.
fn unseal(key: &[u8; 32], sealed: &Box64) -> Result<Option<Vec<u8>>> {
    let decode = |text: &str| STANDARD.decode(text).context("Berkas brankas rusak.");
    let nonce = Nonce::try_assume_unique_for_key(&decode(&sealed.nonce)?)
        .ok()
        .context("Berkas brankas rusak.")?;
    let mut data = decode(&sealed.data)?;
    Ok(cipher(key)?
        .open_in_place(nonce, Aad::empty(), &mut data)
        .ok()
        .map(|plain| plain.to_vec()))
}

fn as_key(bytes: Vec<u8>) -> Result<[u8; 32]> {
    bytes.try_into().ok().context("Berkas brankas rusak.")
}

impl Access {
    /// Locks the key with a master password, or only with the user's account when there is none.
    async fn new(key: &[u8; 32], master: Option<&str>) -> Result<Self> {
        let salt = STANDARD.encode(random::<16>());
        let locked = match master {
            Some(master) => {
                ensure!(
                    master.chars().count() >= MIN_MASTER_CHARS,
                    "Sandi utama minimal {MIN_MASTER_CHARS} karakter."
                );
                Some(seal(&derive(master, &salt, ITERATIONS).await?, key.to_vec())?)
            }
            None => None,
        };
        Ok(Self {
            iterations: ITERATIONS,
            salt,
            master: locked,
            recovery: protect(key)?,
            default_master: master == Some(DEFAULT_MASTER),
        })
    }

    /// The key, for the right master password or while that is turned off.
    async fn open(&self, master: &str) -> Result<[u8; 32]> {
        match &self.master {
            Some(locked) => {
                let key = derive(master, &self.salt, self.iterations).await?;
                as_key(unseal(&key, locked)?.ok_or(WrongMaster)?)
            }
            None => self.recover(),
        }
    }

    fn recover(&self) -> Result<[u8; 32]> {
        as_key(unprotect(&self.recovery)?)
    }
}

#[derive(Debug)]
struct WrongMaster;

impl std::fmt::Display for WrongMaster {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Sandi utama salah.")
    }
}

impl std::error::Error for WrongMaster {}

impl Sealed {
    fn contents(&self, key: &[u8; 32]) -> Result<Option<Contents>> {
        unseal(key, &self.contents)?
            .map(|plain| serde_json::from_slice(&plain).context("Berkas brankas rusak."))
            .transpose()
    }
}

impl Unlocked {
    fn new(key: [u8; 32], access: Access, tokens: Vec<String>, minutes: u32) -> Self {
        // There is nothing to ask for while the master password is off.
        let lock_after = access.master.as_ref().and_then(|_| lock_after(minutes));
        Self {
            key,
            access,
            tokens,
            used: Instant::now(),
            lock_after,
        }
    }
}

fn lock_after(minutes: u32) -> Option<Duration> {
    (minutes > 0).then(|| Duration::from_secs(u64::from(minutes) * 60))
}

impl State {
    fn expire(&mut self) {
        let expired = |open: &mut Unlocked| open.lock_after.is_some_and(|limit| open.used.elapsed() >= limit);
        self.unlocked.take_if(expired);
    }
}

impl Vault {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            state: Mutex::default(),
        }
    }

    /// An unreadable file is an error rather than a missing vault, or a new one would erase it.
    fn read(&self) -> Result<Option<Sealed>> {
        let Some(path) = &self.path else {
            return Ok(None);
        };
        match std::fs::read(path) {
            Ok(raw) => serde_json::from_slice(&raw).map(Some).context("Berkas brankas rusak."),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("Berkas brankas tidak dapat dibaca."),
        }
    }

    fn write(&self, open: &Unlocked, contents: &Contents) -> Result<()> {
        let path = self.path.as_ref().context("Brankas sandi tidak tersedia.")?;
        let sealed = Sealed {
            version: 1,
            access: open.access.clone(),
            contents: seal(&open.key, serde_json::to_vec(contents)?)?,
        };
        crate::write_private_file(path, &serde_json::to_vec_pretty(&sealed)?)
            .context("Brankas gagal disimpan.")
    }

    /// Never contains a password, and is readable while the vault is locked.
    pub async fn log(&self) -> Result<Vec<LogLine>> {
        let _state = self.state.lock().await;
        self.read_log()
    }

    fn read_log(&self) -> Result<Vec<LogLine>> {
        let Some(path) = &self.path else {
            return Ok(Vec::new());
        };
        match std::fs::read_to_string(path.with_file_name("vault-log.jsonl")) {
            // A damaged line does not hide the others.
            Ok(raw) => Ok(raw.lines().filter_map(|line| serde_json::from_str(line).ok()).collect()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error).context("Log brankas tidak dapat dibaca."),
        }
    }

    fn try_record(&self, kind: &str, text: String) -> Result<()> {
        let path = self.path.as_ref().context("Brankas sandi tidak tersedia.")?;
        let mut lines = self.read_log()?;
        lines.push(LogLine {
            time: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
            kind: kind.into(),
            text,
        });
        let skipped = lines.len().saturating_sub(MAX_LOG_LINES);
        let mut raw = String::new();
        for line in &lines[skipped..] {
            raw.push_str(&serde_json::to_string(line)?);
            raw.push('\n');
        }
        crate::write_private_file(&path.with_file_name("vault-log.jsonl"), raw.as_bytes())
            .context("Log brankas gagal ditulis.")
    }

    fn record(&self, kind: &str, text: impl Into<String>) {
        if let Err(error) = self.try_record(kind, text.into()) {
            eprintln!("{error:#}");
        }
    }

    fn contents(&self, state: &mut State) -> Result<Contents> {
        state.expire();
        let sealed = self.read()?.ok_or(Locked)?;
        // Another ShellCrab may have changed the access.
        if state.unlocked.as_ref().is_some_and(|open| open.access.salt != sealed.access.salt) {
            state.unlocked = None;
        }
        if state.unlocked.is_none() && sealed.access.master.is_none() {
            let key = sealed.access.recover()?;
            state.unlocked = Some(Unlocked::new(key, sealed.access.clone(), Vec::new(), 0));
        }
        let open = state.unlocked.as_ref().ok_or(Locked)?;
        sealed.contents(&open.key)?.context("Berkas brankas rusak.")
    }

    /// The contents for a window that unlocked the vault, which counts as using it.
    fn opened(&self, state: &mut State, token: &str) -> Result<Contents> {
        let contents = self.contents(state)?;
        let open = state.unlocked.as_mut().ok_or(Locked)?;
        ensure!(open.tokens.iter().any(|known| known == token), Locked);
        open.used = Instant::now();
        Ok(contents)
    }

    fn change(&self, state: &State, contents: &Contents) -> Result<()> {
        self.write(state.unlocked.as_ref().ok_or(Locked)?, contents)
    }

    pub async fn status(&self) -> Result<Status> {
        let access = self.read()?.map(|sealed| sealed.access);
        Ok(Status {
            exists: access.is_some(),
            protected: access.as_ref().is_some_and(|access| access.master.is_some()),
            default_master: access.is_some_and(|access| access.default_master),
        })
    }

    /// Creates an empty vault and returns the token for using it.
    pub async fn create(&self, master: &str) -> Result<String> {
        let mut state = self.state.lock().await;
        ensure!(self.read()?.is_none(), "Brankas sudah ada.");
        let key = random::<32>();
        let access = Access::new(&key, Some(master)).await?;
        let token = crate::mcp::new_token();
        let open = Unlocked::new(key, access, vec![token.clone()], DEFAULT_LOCK_MINUTES);
        self.write(
            &open,
            &Contents {
                lock_minutes: DEFAULT_LOCK_MINUTES,
                entries: Vec::new(),
            },
        )?;
        state.unlocked = Some(open);
        self.record("master", "Brankas dibuat dengan sandi utama.");
        Ok(token)
    }

    /// Checks the master password; wrong ones are logged.
    async fn verify(&self, master: &str) -> Result<(Access, [u8; 32], Contents)> {
        let sealed = self.read()?.context("Brankas belum dibuat.")?;
        let key = sealed.access.open(master).await.inspect_err(|error| {
            if error.is::<WrongMaster>() {
                self.record("fail", "Sandi utama yang dimasukkan salah.");
            }
        })?;
        let contents = sealed.contents(&key)?.context("Berkas brankas rusak.")?;
        Ok((sealed.access, key, contents))
    }

    /// Any password will do while the master password is turned off.
    pub async fn unlock(&self, master: &str) -> Result<String> {
        let mut state = self.state.lock().await;
        let (access, key, contents) = self.verify(master).await?;
        state.expire();
        let mut tokens = state
            .unlocked
            .take()
            .filter(|open| open.access.salt == access.salt)
            .map(|open| open.tokens)
            .unwrap_or_default();
        let token = crate::mcp::new_token();
        tokens.push(token.clone());
        if access.master.is_some() {
            self.record("unlock", "Brankas dibuka dengan sandi utama.");
        }
        state.unlocked = Some(Unlocked::new(key, access, tokens, contents.lock_minutes));
        Ok(token)
    }

    pub async fn lock(&self) {
        let mut state = self.state.lock().await;
        if state.unlocked.take().is_some_and(|open| open.access.master.is_some()) {
            self.record("lock", "Brankas dikunci.");
        }
    }

    /// Changes the master password, or turns it on or (without `next`) off.
    pub async fn set_master(&self, token: &str, current: &str, next: Option<&str>) -> Result<()> {
        let mut state = self.state.lock().await;
        self.opened(&mut state, token)?;
        let (before, key, contents) = self.verify(current).await?;
        let access = Access::new(&key, next).await?;
        // Only the window that did this stays open.
        let open = Unlocked::new(key, access, vec![token.into()], contents.lock_minutes);
        self.write(&open, &contents)?;
        state.unlocked = Some(open);
        self.record(
            "master",
            match (before.master.is_some(), next.is_some()) {
                (true, true) => "Sandi utama diganti.",
                (false, true) => "Sandi utama dinyalakan.",
                (_, false) => "Sandi utama dimatikan: brankas terbuka tanpa sandi.",
            },
        );
        Ok(())
    }

    /// For a forgotten master password: sets the default one and keeps the contents.
    pub async fn reset_master(&self) -> Result<()> {
        let mut state = self.state.lock().await;
        let sealed = self.read()?.context("Brankas belum dibuat.")?;
        let key = sealed.access.recover()?;
        let contents = sealed.contents(&key)?.context("Berkas brankas rusak.")?;
        let access = Access::new(&key, Some(DEFAULT_MASTER)).await?;
        // No reset without a trace.
        self.try_record("reset", "Sandi utama direset ke sandi default, tanpa sandi lama.".into())?;
        self.write(&Unlocked::new(key, access, Vec::new(), contents.lock_minutes), &contents)?;
        state.unlocked = None;
        Ok(())
    }

    pub async fn set_lock_minutes(&self, token: &str, minutes: u32) -> Result<()> {
        ensure!(minutes <= MAX_LOCK_MINUTES, "Waktu kunci otomatis terlalu lama.");
        let mut state = self.state.lock().await;
        let mut contents = self.opened(&mut state, token)?;
        contents.lock_minutes = minutes;
        self.change(&state, &contents)?;
        if let Some(open) = &mut state.unlocked {
            open.lock_after = open.access.master.as_ref().and_then(|_| lock_after(minutes));
        }
        Ok(())
    }

    /// Everything but the passwords.
    pub async fn list(&self, token: &str) -> Result<Listing> {
        let mut state = self.state.lock().await;
        let mut contents = self.opened(&mut state, token)?;
        for entry in &mut contents.entries {
            entry.password.clear();
        }
        contents.entries.sort_by_key(|entry| entry.name.to_lowercase());
        Ok(Listing {
            lock_minutes: contents.lock_minutes,
            entries: contents.entries,
        })
    }

    /// Adds or changes an entry and returns its id.
    pub async fn save(&self, token: &str, mut entry: Entry) -> Result<String> {
        for text in [&mut entry.name, &mut entry.username, &mut entry.uri, &mut entry.folder] {
            *text = text.trim().to_string();
        }
        ensure!(!entry.name.is_empty(), "Nama wajib diisi.");
        ensure!(
            [&entry.name, &entry.username, &entry.password, &entry.uri, &entry.folder]
                .iter()
                .all(|text| {
                    text.chars().count() <= MAX_LINE_CHARS && !text.chars().any(char::is_control)
                }),
            "Setiap kolom maksimal {MAX_LINE_CHARS} karakter dalam satu baris."
        );
        ensure!(
            entry.notes.chars().count() <= MAX_NOTES_CHARS,
            "Catatan maksimal {MAX_NOTES_CHARS} karakter."
        );
        ensure!(
            entry.uri.is_empty() || uri_host(&entry.uri).is_some(),
            "Alamat situs tidak valid. Contoh: https://contoh.com"
        );
        let mut state = self.state.lock().await;
        let mut contents = self.opened(&mut state, token)?;
        // An agent asks for a password by name.
        ensure!(
            !contents
                .entries
                .iter()
                .any(|other| other.id != entry.id && same_name(&other.name, &entry.name)),
            "Nama itu sudah dipakai sandi lain."
        );
        let existing = contents.entries.iter_mut().find(|other| other.id == entry.id);
        let name = entry.name.clone();
        let changed = existing.is_some();
        let id = match existing {
            Some(existing) => {
                if entry.password.is_empty() {
                    entry.password = std::mem::take(&mut existing.password);
                }
                *existing = entry;
                existing.id.clone()
            }
            None => {
                ensure!(!entry.password.is_empty(), "Sandi wajib diisi.");
                ensure!(contents.entries.len() < MAX_ENTRIES, "Brankas sudah penuh.");
                entry.id = random::<16>().iter().map(|byte| format!("{byte:02x}")).collect();
                let id = entry.id.clone();
                contents.entries.push(entry);
                id
            }
        };
        self.change(&state, &contents)?;
        let what = if changed { "diubah" } else { "ditambahkan" };
        self.record("entry", format!("Sandi \"{name}\" {what}."));
        Ok(id)
    }

    pub async fn delete(&self, token: &str, id: &str) -> Result<()> {
        let mut state = self.state.lock().await;
        let mut contents = self.opened(&mut state, token)?;
        let Some(index) = contents.entries.iter().position(|entry| entry.id == id) else {
            return Ok(());
        };
        let name = contents.entries.remove(index).name;
        self.change(&state, &contents)?;
        self.record("entry", format!("Sandi \"{name}\" dihapus."));
        Ok(())
    }

    /// Puts a field on this computer's clipboard; a password is taken off again after a while.
    pub async fn copy(&self, token: &str, id: &str, field: Field) -> Result<()> {
        let entry = {
            let mut state = self.state.lock().await;
            let entry = find(self.opened(&mut state, token)?, id)?;
            if matches!(field, Field::Password) {
                self.record("use", format!("Sandi \"{}\" disalin.", entry.name));
            }
            entry
        };
        match field {
            Field::Username => {
                tokio::task::spawn_blocking(move || write_clipboard(&entry.username)).await?
            }
            Field::Password => self.lend_clipboard(entry.password).await,
        }
    }

    /// Puts a password on the clipboard and takes it off again after a while.
    pub async fn lend_clipboard(&self, text: String) -> Result<()> {
        let copied = text.clone();
        tokio::task::spawn_blocking(move || write_clipboard(&copied)).await??;
        tokio::spawn(async move {
            tokio::time::sleep(CLIPBOARD_LIFETIME).await;
            let cleared = tokio::task::spawn_blocking(move || {
                // Whatever was copied since then stays.
                match os_clipboard::read_os_clipboard() {
                    OsClipboardContent::Text { text: now, .. } if now.trim_end() == text.trim_end() => {
                        write_clipboard("")
                    }
                    _ => Ok(()),
                }
            });
            if !matches!(cleared.await, Ok(Ok(()))) {
                eprintln!("Clipboard berisi sandi gagal dikosongkan.");
            }
        });
        Ok(())
    }

    /// Shows a password to whoever knows the master password, which an agent in the UI does not.
    pub async fn reveal(&self, token: &str, id: &str, master: &str) -> Result<String> {
        let mut state = self.state.lock().await;
        self.opened(&mut state, token)?;
        let (.., contents) = self.verify(master).await?;
        let entry = find(contents, id)?;
        self.record("use", format!("Sandi \"{}\" ditampilkan.", entry.name));
        Ok(entry.password)
    }

    pub async fn agent_view(&self) -> AgentView {
        let mut state = self.state.lock().await;
        match self.contents(&mut state) {
            Ok(contents) => AgentView::Open(
                contents
                    .entries
                    .into_iter()
                    .filter(|entry| entry.ai_allowed)
                    .map(|entry| AgentEntry {
                        name: entry.name,
                        username: entry.username,
                        uri: entry.uri,
                    })
                    .collect(),
            ),
            Err(_) if matches!(self.read(), Ok(None)) => AgentView::Missing,
            Err(_) => AgentView::Locked,
        }
    }

    /// The entry behind a name, if the user lets agents use it. Never for an answer.
    pub async fn for_agent(&self, name: &str) -> Result<Entry> {
        let mut state = self.state.lock().await;
        let entry = self
            .contents(&mut state)?
            .entries
            .into_iter()
            .find(|entry| entry.ai_allowed && same_name(&entry.name, name.trim()))
            .context("Sandi dengan nama itu tidak ada atau tidak diizinkan untuk AI. Lihat list_sessions.")?;
        if let Some(open) = &mut state.unlocked {
            open.used = Instant::now();
        }
        if !state.given.contains(&entry.password) {
            state.given.push(entry.password.clone());
        }
        Ok(entry)
    }

    /// Logs what became of a password an agent asked to type, or to copy when there is no session.
    pub async fn record_agent(&self, name: &str, session: Option<&str>, done: bool) {
        let _state = self.state.lock().await;
        self.record(
            "ai",
            match (session, done) {
                (Some(session), true) => format!("AI memakai sandi \"{name}\" di sesi \"{session}\"."),
                (Some(session), false) => {
                    format!("AI mencoba memakai sandi \"{name}\" di sesi \"{session}\", tetapi ditolak.")
                }
                (None, true) => format!("AI menyalin sandi \"{name}\" ke clipboard."),
                (None, false) => format!("AI mencoba menyalin sandi \"{name}\", tetapi gagal."),
            },
        );
    }

    /// Hides passwords that turned up in text on its way to an agent: all of them while the vault
    /// is open, and the ones agents have used at any time.
    pub async fn scrub(&self, text: &str) -> String {
        let mut state = self.state.lock().await;
        let mut passwords = state.given.clone();
        if let Ok(contents) = self.contents(&mut state) {
            passwords.extend(contents.entries.into_iter().map(|entry| entry.password));
        }
        drop(state);
        let mut passwords = passwords
            .into_iter()
            .filter(|password| password.chars().count() >= MIN_SCRUB_CHARS)
            .flat_map(|password| {
                // Results may be JSON, where quotes and backslashes look different.
                let quoted = serde_json::to_string(&password).unwrap_or_default();
                let escaped = quoted.get(1..quoted.len().saturating_sub(1)).unwrap_or_default();
                [escaped.to_string(), password]
            })
            .filter(|password| !password.is_empty())
            .collect::<Vec<_>>();
        passwords.sort_by_key(|password| std::cmp::Reverse(password.len()));
        passwords
            .iter()
            .fold(text.to_string(), |text, password| text.replace(password, "•••"))
    }
}

fn find(contents: Contents, id: &str) -> Result<Entry> {
    contents
        .entries
        .into_iter()
        .find(|entry| entry.id == id)
        .context("Sandi tidak ditemukan.")
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The host of a web address, which may be given without `https://`.
pub fn uri_host(uri: &str) -> Option<String> {
    let full = if uri.contains("://") {
        uri.to_string()
    } else {
        format!("https://{uri}")
    };
    let url = reqwest::Url::parse(&full).ok()?;
    matches!(url.scheme(), "http" | "https")
        .then(|| url.host_str().map(str::to_lowercase))
        .flatten()
}

fn protect(key: &[u8]) -> Result<String> {
    #[cfg(windows)]
    return Ok(STANDARD.encode(dpapi::protect(key)?));
    #[cfg(not(windows))]
    Ok(format!("{PLAIN_PREFIX}{}", STANDARD.encode(key)))
}

fn unprotect(stored: &str) -> Result<Vec<u8>> {
    if let Some(plain) = stored.strip_prefix(PLAIN_PREFIX) {
        return STANDARD.decode(plain).context("Berkas brankas rusak.");
    }
    #[cfg(windows)]
    return dpapi::unprotect(&STANDARD.decode(stored).context("Berkas brankas rusak.")?);
    #[cfg(not(windows))]
    anyhow::bail!("Brankas ini dibuat di komputer lain.")
}

#[cfg(windows)]
fn write_clipboard(text: &str) -> Result<()> {
    os_clipboard::write_os_clipboard_secret(text)
}

#[cfg(not(windows))]
fn write_clipboard(text: &str) -> Result<()> {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let commands: &[&[&str]] = if cfg!(target_os = "macos") {
        &[&["pbcopy"]]
    } else {
        &[&["wl-copy"], &["xclip", "-selection", "clipboard"]]
    };
    for command in commands {
        let child = Command::new(command[0])
            .args(&command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut child) = child {
            let written = child
                .stdin
                .take()
                .is_some_and(|mut input| input.write_all(text.as_bytes()).is_ok());
            if child.wait()?.success() && written {
                return Ok(());
            }
        }
    }
    anyhow::bail!("Clipboard komputer ini tidak dapat ditulis.")
}

/// Windows encrypts with a key that belongs to the signed-in Windows account.
#[cfg(windows)]
mod dpapi {
    use std::{ffi::c_void, ptr::null_mut};

    use anyhow::{Result, ensure};

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 1;

    #[repr(C)]
    struct Blob {
        len: u32,
        data: *mut u8,
    }

    type Crypt = unsafe extern "system" fn(
        *const Blob,
        *mut c_void,
        *const Blob,
        *mut c_void,
        *mut c_void,
        u32,
        *mut Blob,
    ) -> i32;

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            input: *const Blob,
            description: *mut c_void,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
        fn CryptUnprotectData(
            input: *const Blob,
            description: *mut c_void,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    fn run(crypt: Crypt, bytes: &[u8]) -> Result<Vec<u8>> {
        let input = Blob {
            len: u32::try_from(bytes.len())?,
            data: bytes.as_ptr().cast_mut(),
        };
        let mut output = Blob {
            len: 0,
            data: null_mut(),
        };
        // SAFETY: the input outlives the call, and on success Windows returns a buffer of the
        // reported length, which the caller frees.
        unsafe {
            let done = crypt(
                &input,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            );
            ensure!(
                done != 0 && !output.data.is_null(),
                "Brankas ini hanya dapat dibuka oleh akun Windows yang membuatnya."
            );
            let result = std::slice::from_raw_parts(output.data, output.len as usize).to_vec();
            LocalFree(output.data.cast());
            Ok(result)
        }
    }

    pub fn protect(bytes: &[u8]) -> Result<Vec<u8>> {
        run(CryptProtectData, bytes)
    }

    pub fn unprotect(bytes: &[u8]) -> Result<Vec<u8>> {
        run(CryptUnprotectData, bytes)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const MASTER: &str = "kuda baterai staples";

    pub(crate) async fn temporary() -> (Vault, PathBuf, String) {
        let path = std::env::temp_dir()
            .join(format!("shellcrab-vault-{:x}", rand::random::<u64>()))
            .join("vault.json");
        let vault = Vault::new(path.clone());
        let token = vault.create(MASTER).await.unwrap();
        (vault, path, token)
    }

    pub(crate) fn entry(name: &str, password: &str, ai_allowed: bool) -> Entry {
        Entry {
            name: name.into(),
            username: "budi".into(),
            password: password.into(),
            ai_allowed,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn passwords_are_kept_but_never_listed() {
        let (vault, path, token) = temporary().await;
        let id = vault.save(&token, entry("Email", "Rahasia\"é-1", true)).await.unwrap();
        vault.save(&token, entry("Bank", "Rahasia-2", false)).await.unwrap();
        assert!(vault.save(&token, entry("email", "x", true)).await.is_err());
        assert!(vault.save(&token, entry("Kosong", "", true)).await.is_err());
        let bad = Entry { uri: "javascript:alert(1)".into(), ..entry("Situs", "x", true) };
        assert!(vault.save(&token, bad).await.is_err());

        let raw = std::fs::read_to_string(&path).unwrap();
        for hidden in ["Rahasia", "Email", "budi"] {
            assert!(!raw.contains(hidden));
        }
        let listed = serde_json::to_string(&vault.list(&token).await.unwrap()).unwrap();
        assert!(listed.contains("Bank") && !listed.contains("Rahasia"), "{listed}");

        assert_eq!(vault.for_agent(" EMAIL ").await.unwrap().password, "Rahasia\"é-1");
        assert!(vault.for_agent("Bank").await.is_err());

        // Editing without a password keeps it.
        vault.save(&token, Entry { id: id.clone(), ..entry("Surel", "", true) }).await.unwrap();
        assert_eq!(vault.for_agent("surel").await.unwrap().password, "Rahasia\"é-1");
        assert_eq!(vault.scrub("a Rahasia-2 b").await, "a ••• b");
        assert_eq!(vault.scrub(r#"{"v":"Rahasia\"é-1"}"#).await, r#"{"v":"•••"}"#);

        assert!(vault.reveal(&token, &id, "salah salah salah").await.is_err());
        assert_eq!(vault.reveal(&token, &id, MASTER).await.unwrap(), "Rahasia\"é-1");
        vault.delete(&token, &id).await.unwrap();
        assert_eq!(vault.list(&token).await.unwrap().entries.len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn only_the_master_password_opens_the_vault() {
        let (vault, path, token) = temporary().await;
        vault.save(&token, entry("Email", "Rahasia-1", true)).await.unwrap();
        vault.for_agent("Email").await.unwrap();
        assert!(vault.create("sandi utama lain").await.is_err());
        assert!(vault.list("").await.unwrap_err().is::<Locked>());

        vault.lock().await;
        assert!(vault.list(&token).await.unwrap_err().is::<Locked>());
        assert!(vault.for_agent("Email").await.unwrap_err().is::<Locked>());
        assert!(matches!(vault.agent_view().await, AgentView::Locked));
        // Still hidden, because an agent typed it earlier.
        assert_eq!(vault.scrub("Rahasia-1").await, "•••");

        assert!(vault.unlock("salah salah salah").await.is_err());
        let token = vault.unlock(MASTER).await.unwrap();
        assert_eq!(vault.list(&token).await.unwrap().entries.len(), 1);

        // A second ShellCrab notices the new master password and has to be unlocked again.
        let other = Vault::new(path.clone());
        let other_token = other.unlock(MASTER).await.unwrap();
        let next = "sandi utama baru";
        assert!(vault.set_master(&token, "salah salah salah", Some(next)).await.is_err());
        vault.set_master(&token, MASTER, Some(next)).await.unwrap();
        assert!(vault.list(&token).await.is_ok());
        assert!(other.list(&other_token).await.unwrap_err().is::<Locked>());
        assert!(other.unlock(MASTER).await.is_err());
        assert!(other.unlock(next).await.is_ok());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn the_master_password_can_be_turned_off_and_on() {
        let (vault, path, token) = temporary().await;
        vault.save(&token, entry("Email", "Rahasia-1", true)).await.unwrap();
        assert!(vault.set_master(&token, "salah salah", None).await.is_err());
        vault.set_master(&token, MASTER, None).await.unwrap();
        assert!(!vault.status().await.unwrap().protected);

        // After a restart nothing is asked for, neither of an agent nor of a window.
        let again = Vault::new(path.clone());
        assert_eq!(again.for_agent("Email").await.unwrap().password, "Rahasia-1");
        assert!(again.list("").await.unwrap_err().is::<Locked>());
        let token = again.unlock("").await.unwrap();
        assert_eq!(again.list(&token).await.unwrap().entries.len(), 1);

        again.set_master(&token, "", Some("sandi utama baru")).await.unwrap();
        let again = Vault::new(path.clone());
        assert!(again.for_agent("Email").await.is_err());
        assert!(again.unlock("").await.is_err());
        assert!(again.unlock("sandi utama baru").await.is_ok());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn a_reset_keeps_the_contents_and_leaves_a_trace() {
        let (vault, path, token) = temporary().await;
        vault.save(&token, entry("Email", "Rahasia-1", true)).await.unwrap();
        vault.reset_master().await.unwrap();
        assert!(vault.list(&token).await.unwrap_err().is::<Locked>());
        assert!(vault.for_agent("Email").await.is_err());
        assert!(vault.unlock(MASTER).await.is_err());
        assert!(vault.status().await.unwrap().default_master);

        // The log is readable while the vault is locked.
        let log = vault.log().await.unwrap();
        let kinds = log.iter().map(|line| line.kind.as_str()).collect::<Vec<_>>();
        assert_eq!(kinds, ["master", "entry", "reset", "fail"]);
        assert!(log.iter().all(|line| !line.text.contains("Rahasia") && line.time > 0));

        let token = vault.unlock(DEFAULT_MASTER).await.unwrap();
        assert_eq!(vault.for_agent("Email").await.unwrap().password, "Rahasia-1");
        vault.set_master(&token, DEFAULT_MASTER, Some(MASTER)).await.unwrap();
        assert!(!vault.status().await.unwrap().default_master);

        // Without a log there is no reset.
        let log = path.with_file_name("vault-log.jsonl");
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir(&log).unwrap();
        assert!(vault.reset_master().await.is_err());
        assert!(vault.unlock(MASTER).await.is_ok());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn an_unused_vault_locks_itself() {
        let (vault, path, token) = temporary().await;
        let rest = async |time| {
            vault.state.lock().await.unlocked.as_mut().unwrap().lock_after = time;
        };
        rest(Some(Duration::from_secs(60))).await;
        assert!(vault.list(&token).await.is_ok());
        rest(Some(Duration::ZERO)).await;
        assert!(vault.list(&token).await.unwrap_err().is::<Locked>());
        assert!(vault.state.lock().await.unlocked.is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn a_damaged_file_is_not_overwritten() {
        let (vault, path, _) = temporary().await;
        std::fs::write(&path, "rusak").unwrap();
        assert!(vault.create(MASTER).await.is_err());
        assert!(vault.unlock(MASTER).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "rusak");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
