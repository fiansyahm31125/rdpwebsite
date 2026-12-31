mod app_window;
mod chrome_cdp;
mod db_client;
mod ftp_client;
mod mcp;
mod remote_files;
mod s3_client;
mod sftp_client;
mod ssh_terminal;
mod tls_util;
mod vault;
mod virtual_clipboard;
mod webdav_client;
mod win_folder_picker;
mod xml_util;

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, Query, State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ironrdp_rdcleanpath::{
    RDCleanPathPdu, TARGET_UNREACHABLE_ERROR_CODE, TLS_HANDSHAKE_FAILED_ERROR_CODE,
};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::{Mutex, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};
use tower_http::set_header::SetResponseHeaderLayer;

const CERTIFICATE_PIN_MISMATCH: u16 = 0x4000;

#[derive(Debug)]
struct GatewayError(u16);

impl std::fmt::Display for GatewayError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Gateway error {}", self.0)
    }
}

#[derive(Debug)]
struct NegotiationRejected(Vec<u8>);

impl std::fmt::Display for NegotiationRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("The server rejected RDP security negotiation")
    }
}

impl std::error::Error for NegotiationRejected {}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkspaceData {
    #[serde(default)]
    pub profiles: Vec<serde_json::Value>,
    #[serde(default)]
    pub appearance: Option<serde_json::Value>,
    #[serde(default)]
    pub web_mode: bool,
    #[serde(default)]
    pub mcp_enabled: bool,
    #[serde(default)]
    pub mcp_token: String,
}

pub fn default_data_dir() -> PathBuf {
    if let Some(custom) = std::env::var_os("RDPWEBSITE_DATA_DIR")
        && !custom.is_empty()
    {
        return PathBuf::from(custom);
    }
    #[cfg(target_os = "windows")]
    if let Some(appdata) = std::env::var_os("APPDATA")
        && !appdata.is_empty()
    {
        return PathBuf::from(appdata).join("com.rdpworkspace.desktop");
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("com.rdpworkspace.desktop");
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
            && !xdg.is_empty()
        {
            return PathBuf::from(xdg).join("com.rdpworkspace.desktop");
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home)
                .join(".config")
                .join("com.rdpworkspace.desktop");
        }
    }
    std::env::temp_dir().join("com.rdpworkspace.desktop")
}

pub struct WorkspaceStore {
    path: PathBuf,
    data: Mutex<WorkspaceData>,
    /// Shared by every gateway of this process, since a session can be open in any of them.
    mcp: Arc<mcp::McpHub>,
    vault: Arc<vault::Vault>,
}

impl WorkspaceStore {
    pub fn open_default() -> Arc<Self> {
        Self::open(default_data_dir().join("workspace.json"))
    }

    pub fn open(path: PathBuf) -> Arc<Self> {
        let initial = match std::fs::read_to_string(&path) {
            Ok(raw) => serde_json::from_str::<WorkspaceData>(&raw).unwrap_or_else(|error| {
                eprintln!(
                    "Gagal membaca {}: {error}; menggunakan konfigurasi kosong.",
                    path.display()
                );
                WorkspaceData::default()
            }),
            Err(_) => WorkspaceData::default(),
        };
        let vault = Arc::new(vault::Vault::new(path.with_file_name("vault.json")));
        Arc::new(Self {
            path,
            data: Mutex::new(initial),
            mcp: Arc::new(mcp::McpHub::new(Arc::clone(&vault))),
            vault,
        })
    }

    pub async fn profiles(&self) -> Vec<serde_json::Value> {
        self.data.lock().await.profiles.clone()
    }

    pub async fn set_profiles(&self, profiles: Vec<serde_json::Value>) -> Result<()> {
        let mut guard = self.data.lock().await;
        guard.profiles = profiles;
        write_workspace_file(&self.path, &guard)
    }

    pub async fn appearance(&self) -> Option<serde_json::Value> {
        self.data.lock().await.appearance.clone()
    }

    pub async fn set_appearance(&self, appearance: Option<serde_json::Value>) -> Result<()> {
        let mut guard = self.data.lock().await;
        guard.appearance = appearance;
        write_workspace_file(&self.path, &guard)
    }

    pub async fn web_mode(&self) -> bool {
        self.data.lock().await.web_mode
    }

    pub async fn set_web_mode(&self, enabled: bool) -> Result<()> {
        let mut guard = self.data.lock().await;
        guard.web_mode = enabled;
        write_workspace_file(&self.path, &guard)
    }

    /// Starts MCP if the user left it on.
    async fn resume_mcp(&self) {
        let (enabled, token) = {
            let data = self.data.lock().await;
            (data.mcp_enabled, data.mcp_token.clone())
        };
        if enabled
            && !token.is_empty()
            && let Err(error) = self.mcp.start(token).await
        {
            eprintln!("Gagal menjalankan MCP: {error:#}");
        }
    }

    async fn set_mcp(&self, enabled: bool, renew_token: bool) -> Result<()> {
        let mut guard = self.data.lock().await;
        if enabled && (renew_token || guard.mcp_token.is_empty()) {
            guard.mcp_token = mcp::new_token();
        }
        if enabled {
            self.mcp.start(guard.mcp_token.clone()).await?;
        } else {
            self.mcp.stop().await;
        }
        guard.mcp_enabled = enabled;
        write_workspace_file(&self.path, &guard)
    }
}

fn write_workspace_file(path: &Path, data: &WorkspaceData) -> Result<()> {
    write_private_file(path, &serde_json::to_vec_pretty(data)?)
}

/// Replaces a file as a whole, readable only by the user where the system supports that.
fn write_private_file(path: &Path, payload: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let tmp_path = path.with_extension("json.tmp");
    std::fs::write(&tmp_path, payload)
        .with_context(|| format!("Failed to write temporary store {}", tmp_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600));
    }
    if let Err(rename_err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp_path, path)
            .with_context(|| format!("Failed to replace {}: {rename_err}", path.display()))?;
    }
    Ok(())
}

struct StagedRemoteClipboard {
    dir: PathBuf,
    sequence: Option<String>,
    bytes_written: u64,
    created_at: Instant,
}

#[derive(Clone)]
struct AppState {
    address: SocketAddr,
    allowed_origins: Arc<Vec<String>>,
    sessions: Arc<Semaphore>,
    file_permits: Arc<Semaphore>,
    tunnels: Arc<Mutex<HashMap<String, PendingTunnel>>>,
    ssh_sessions: Arc<Mutex<HashMap<String, ActiveSshSession>>>,
    ssh_terminals: Arc<Mutex<HashMap<String, ssh_terminal::PendingSshTerminal>>>,
    file_sessions: Arc<Mutex<HashMap<String, remote_files::ActiveFileSession>>>,
    chrome_pool: Arc<chrome_cdp::ChromeBrowserPool>,
    db_sessions: Arc<db_client::DbSessions>,
    store: Arc<WorkspaceStore>,
    clipboard_snapshot: Arc<Mutex<Option<ClipboardSnapshot>>>,
    remote_staging: Arc<Mutex<HashMap<String, StagedRemoteClipboard>>>,
    active_remote_clipboard: Arc<Mutex<Option<StagedRemoteClipboard>>>,
    active_virtual_sequence: Arc<Mutex<Option<String>>>,
}

struct ClipboardSnapshot {
    token: String,
    paths: Vec<Option<PathBuf>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ClipboardFileEntry {
    index: usize,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    size: u64,
    last_modified: u64,
    is_directory: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalClipboardResponse {
    sequence: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    total_bytes: u64,
    truncated: bool,
    files: Vec<ClipboardFileEntry>,
}

#[derive(Deserialize)]
struct ClipboardFileQuery {
    token: String,
    index: usize,
}

enum OsClipboardContent {
    Empty { sequence: String },
    Text { sequence: String, text: String },
    Files { sequence: String, paths: Vec<PathBuf> },
}

const MAX_CLIPBOARD_TEXT_BYTES: usize = 2 * 1024 * 1024;
const MAX_CLIPBOARD_FILE_ENTRIES: usize = 500;
const MAX_CLIPBOARD_DIR_DEPTH: usize = 12;
const MAX_CLIPBOARD_SINGLE_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_REMOTE_CLIPBOARD_BATCH_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_REMOTE_CLIPBOARD_CHUNK_BYTES: usize = 16 * 1024 * 1024;
const MAX_CLIPBOARD_IMAGE_BYTES: usize = 24 * 1024 * 1024;
const STAGED_REMOTE_TTL_SECS: u64 = 600;

fn bmp_to_dib(bmp: &[u8]) -> Option<&[u8]> {
    if bmp.len() > 54 && &bmp[0..2] == b"BM" {
        Some(&bmp[14..])
    } else {
        None
    }
}

fn is_valid_png(bytes: &[u8]) -> bool {
    bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n"
}

fn remote_clipboard_staging_root() -> PathBuf {
    std::env::temp_dir().join("rdp-workspace-clipboard")
}

fn normalized_path_parts(path: &Path) -> Vec<String> {
    let raw = path.to_string_lossy();
    let trimmed = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
        .unwrap_or(&raw);
    trimmed
        .split(['\\', '/'])
        .filter(|part| !part.is_empty() && *part != ".")
        .map(|part| {
            if cfg!(windows) {
                part.to_ascii_lowercase()
            } else {
                part.to_string()
            }
        })
        .collect()
}

fn is_path_inside_dir(path: &Path, root: &Path) -> bool {
    let path_parts = normalized_path_parts(path);
    let root_parts = normalized_path_parts(root);
    !root_parts.is_empty()
        && path_parts.len() >= root_parts.len()
        && path_parts[..root_parts.len()] == root_parts[..]
}

fn sanitize_relative_clipboard_path(raw: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    let mut count = 0usize;
    for seg in raw.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        if seg == "."
            || seg == ".."
            || seg.chars().any(|ch| {
                ch == '\0' || ch.is_control() || matches!(ch, ':' | '<' | '>' | '"' | '|' | '?' | '*')
            })
        {
            return None;
        }
        count += 1;
        if count > 16 {
            return None;
        }
        out.push(seg);
    }
    if count == 0 { None } else { Some(out) }
}

fn build_windows_dropfiles_payload(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + paths.len() * 64);
    out.extend_from_slice(&20u32.to_le_bytes()); // pFiles
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    out.extend_from_slice(&0u32.to_le_bytes()); // fNC
    out.extend_from_slice(&1u32.to_le_bytes()); // fWide = TRUE (UTF-16LE)
    for path in paths {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            for unit in path.as_os_str().encode_wide() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
        }
        #[cfg(not(windows))]
        {
            for unit in path.to_string_lossy().encode_utf16() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
        }
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[allow(dead_code)]
fn percent_encode_uri_path(path: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(path.len() + 16);
    for byte in path.as_bytes() {
        let safe = matches!(
            *byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/'
        );
        if safe {
            out.push(*byte as char);
        } else {
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

fn parse_remote_uri_list(raw: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut first_line = true;
    for line in raw.lines() {
        let trimmed = line.trim();
        if first_line {
            first_line = false;
            if trimmed == "copy" || trimmed == "cut" {
                continue;
            }
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("file://localhost")
            .or_else(|| trimmed.strip_prefix("file://"))
        {
            let decoded = percent_decode_uri_path(rest);
            if decoded.starts_with('/')
                && !decoded.contains('\0')
                && !decoded.contains('\n')
                && !decoded.contains('\r')
                && !paths.contains(&decoded)
            {
                paths.push(decoded);
            }
        }
    }
    paths
}

fn collect_top_level_staged_entries(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = Vec::new();
    for item in std::fs::read_dir(dir)? {
        let entry = item?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        entries.push(entry.path());
    }
    entries.sort();
    Ok(entries)
}

#[cfg(target_os = "windows")]
mod os_clipboard {
    use std::{
        ffi::{OsString, c_void},
        os::windows::ffi::OsStringExt,
        path::PathBuf,
        ptr::null_mut,
        time::Duration,
    };

    use anyhow::{Result, ensure};

    use super::{MAX_CLIPBOARD_TEXT_BYTES, OsClipboardContent, build_windows_dropfiles_payload};

    const CF_DIB: u32 = 8;
    const CF_UNICODETEXT: u32 = 13;
    const CF_HDROP: u32 = 15;
    const GHND: u32 = 0x0042;
    const DROPEFFECT_COPY: u32 = 1;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(h_wnd_new_owner: *mut c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn IsClipboardFormatAvailable(format: u32) -> i32;
        fn GetClipboardData(u_format: u32) -> *mut c_void;
        fn SetClipboardData(u_format: u32, h_mem: *mut c_void) -> *mut c_void;
        fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
        fn GetClipboardSequenceNumber() -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut c_void;
        fn GlobalFree(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
    }

    unsafe fn alloc_clipboard_mem(bytes: &[u8]) -> Result<*mut c_void> {
        let h_mem = unsafe { GlobalAlloc(GHND, bytes.len()) };
        ensure!(!h_mem.is_null(), "GlobalAlloc gagal untuk clipboard file.");
        let ptr = unsafe { GlobalLock(h_mem) } as *mut u8;
        if ptr.is_null() {
            unsafe {
                GlobalFree(h_mem);
            }
            anyhow::bail!("GlobalLock gagal untuk clipboard file.");
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            GlobalUnlock(h_mem);
        }
        Ok(h_mem)
    }

    pub fn write_os_clipboard_files(paths: &[PathBuf]) -> Result<String> {
        ensure!(!paths.is_empty(), "Tidak ada file untuk disalin ke clipboard.");
        let dropfiles = build_windows_dropfiles_payload(paths);
        let h_drop = unsafe { alloc_clipboard_mem(&dropfiles) }?;

        let fmt_name: Vec<u16> = "Preferred DropEffect\0".encode_utf16().collect();
        let drop_effect_fmt = unsafe { RegisterClipboardFormatW(fmt_name.as_ptr()) };

        let mut opened = false;
        for _ in 0..5 {
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            unsafe {
                GlobalFree(h_drop);
            }
            anyhow::bail!("Gagal membuka clipboard Windows.");
        }

        {
            let _guard = ClipboardGuard;
            if unsafe { EmptyClipboard() } == 0 {
                unsafe {
                    GlobalFree(h_drop);
                }
                anyhow::bail!("Gagal mengosongkan clipboard Windows.");
            }
            let set_res = unsafe { SetClipboardData(CF_HDROP, h_drop) };
            if set_res.is_null() {
                unsafe {
                    GlobalFree(h_drop);
                }
                anyhow::bail!("Gagal menulis CF_HDROP ke clipboard Windows.");
            }
            if drop_effect_fmt != 0
                && let Ok(h_effect) = unsafe { alloc_clipboard_mem(&DROPEFFECT_COPY.to_le_bytes()) }
            {
                let res = unsafe { SetClipboardData(drop_effect_fmt, h_effect) };
                if res.is_null() {
                    unsafe {
                        GlobalFree(h_effect);
                    }
                }
            }
        }

        Ok(unsafe { GetClipboardSequenceNumber() }.to_string())
    }

    pub fn write_os_clipboard_image(png_bytes: &[u8], bmp_bytes: Option<&[u8]>) -> Result<String> {
        ensure!(!png_bytes.is_empty(), "Data gambar clipboard kosong.");
        let png_fmt_name: Vec<u16> = "PNG\0".encode_utf16().collect();
        let png_fmt = unsafe { RegisterClipboardFormatW(png_fmt_name.as_ptr()) };
        ensure!(png_fmt != 0, "Gagal mendaftarkan format clipboard PNG Windows.");

        let h_png = unsafe { alloc_clipboard_mem(png_bytes) }?;
        let dib_slice = bmp_bytes.and_then(super::bmp_to_dib);
        let h_dib = match dib_slice {
            Some(dib) => unsafe { alloc_clipboard_mem(dib) }.ok(),
            None => None,
        };

        let mut opened = false;
        for _ in 0..5 {
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            unsafe {
                GlobalFree(h_png);
                if let Some(h) = h_dib {
                    GlobalFree(h);
                }
            }
            anyhow::bail!("Gagal membuka clipboard Windows.");
        }

        {
            let _guard = ClipboardGuard;
            if unsafe { EmptyClipboard() } == 0 {
                unsafe {
                    GlobalFree(h_png);
                    if let Some(h) = h_dib {
                        GlobalFree(h);
                    }
                }
                anyhow::bail!("Gagal mengosongkan clipboard Windows.");
            }
            let set_png = unsafe { SetClipboardData(png_fmt, h_png) };
            if set_png.is_null() {
                unsafe {
                    GlobalFree(h_png);
                    if let Some(h) = h_dib {
                        GlobalFree(h);
                    }
                }
                anyhow::bail!("Gagal menulis gambar PNG ke clipboard Windows.");
            }
            if let Some(h) = h_dib {
                let set_dib = unsafe { SetClipboardData(CF_DIB, h) };
                if set_dib.is_null() {
                    unsafe {
                        GlobalFree(h);
                    }
                }
            }
        }

        Ok(unsafe { GetClipboardSequenceNumber() }.to_string())
    }

    /// Replaces the clipboard with text that Windows keeps out of its history and cloud sync.
    pub fn write_os_clipboard_secret(text: &str) -> Result<()> {
        // Emptying waits for the program that filled the clipboard. When that one hangs, Windows
        // gives up after some seconds and refuses what follows; the next attempt goes through.
        try_write_os_clipboard_secret(text)
            .or_else(|_| try_write_os_clipboard_secret(text))
            .or_else(|_| try_write_os_clipboard_secret(text))
    }

    fn try_write_os_clipboard_secret(text: &str) -> Result<()> {
        let mut opened = false;
        for _ in 0..20 {
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        ensure!(opened, "Gagal membuka clipboard Windows.");
        let _guard = ClipboardGuard;
        ensure!(
            unsafe { EmptyClipboard() } != 0,
            "Gagal mengosongkan clipboard Windows."
        );
        if text.is_empty() {
            return Ok(());
        }
        let set = |format: u32, bytes: &[u8]| -> Result<()> {
            ensure!(format != 0, "Gagal mendaftarkan format clipboard Windows.");
            let memory = unsafe { alloc_clipboard_mem(bytes) }?;
            if unsafe { SetClipboardData(format, memory) }.is_null() {
                unsafe {
                    GlobalFree(memory);
                }
                anyhow::bail!("Gagal menulis clipboard Windows.");
            }
            Ok(())
        };
        // The markers go first, so that the text is never there without them.
        for name in [
            "ExcludeClipboardContentFromMonitorProcessing\0",
            "CanIncludeInClipboardHistory\0",
            "CanUploadToCloudClipboard\0",
        ] {
            let name: Vec<u16> = name.encode_utf16().collect();
            set(unsafe { RegisterClipboardFormatW(name.as_ptr()) }, &[0; 4])?;
        }
        let units: Vec<u8> = text
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        set(CF_UNICODETEXT, &units)
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn DragQueryFileW(h_drop: *mut c_void, i_file: u32, lpsz_file: *mut u16, cch: u32) -> u32;
    }

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }

    pub fn read_os_clipboard() -> OsClipboardContent {
        let sequence = unsafe { GetClipboardSequenceNumber() }.to_string();
        let mut opened = false;
        for _ in 0..5 {
            if unsafe { OpenClipboard(null_mut()) } != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            return OsClipboardContent::Empty { sequence };
        }
        let _guard = ClipboardGuard;

        if unsafe { IsClipboardFormatAvailable(CF_HDROP) } != 0 {
            let handle = unsafe { GetClipboardData(CF_HDROP) };
            if !handle.is_null() {
                let count = unsafe { DragQueryFileW(handle, u32::MAX, null_mut(), 0) };
                let mut paths = Vec::with_capacity(count as usize);
                for i in 0..count {
                    let len = unsafe { DragQueryFileW(handle, i, null_mut(), 0) };
                    if len == 0 || len > 32_768 {
                        continue;
                    }
                    let mut buf = vec![0u16; (len as usize) + 1];
                    let written =
                        unsafe { DragQueryFileW(handle, i, buf.as_mut_ptr(), buf.len() as u32) };
                    if written > 0 {
                        buf.truncate(written as usize);
                        paths.push(PathBuf::from(OsString::from_wide(&buf)));
                    }
                }
                if !paths.is_empty() {
                    return OsClipboardContent::Files { sequence, paths };
                }
            }
        }

        if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT) } != 0 {
            let handle = unsafe { GetClipboardData(CF_UNICODETEXT) };
            if !handle.is_null() {
                let ptr = unsafe { GlobalLock(handle) } as *const u16;
                if !ptr.is_null() {
                    let max_units = MAX_CLIPBOARD_TEXT_BYTES / 2;
                    let mut len = 0usize;
                    while len < max_units {
                        if unsafe { *ptr.add(len) } == 0 {
                            break;
                        }
                        len += 1;
                    }
                    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
                    let text = String::from_utf16_lossy(slice);
                    unsafe {
                        GlobalUnlock(handle);
                    }
                    if !text.is_empty() {
                        return OsClipboardContent::Text { sequence, text };
                    }
                }
            }
        }

        OsClipboardContent::Empty { sequence }
    }
}

#[cfg(target_os = "macos")]
mod os_clipboard {
    use std::{path::PathBuf, process::Command};

    use anyhow::{Context, Result, ensure};

    use super::{MAX_CLIPBOARD_TEXT_BYTES, OsClipboardContent};

    pub fn write_os_clipboard_files(paths: &[PathBuf]) -> Result<String> {
        ensure!(!paths.is_empty(), "Tidak ada file untuk disalin ke clipboard.");
        let raw_paths: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let json_paths = serde_json::to_string(&raw_paths)?;
        let jxa = r#"
ObjC.import('AppKit');
const raw = $.NSProcessInfo.processInfo.environment.objectForKey('RDPW_CLIP_PATHS');
const paths = JSON.parse(ObjC.unwrap(raw));
const urls = $.NSMutableArray.array();
for (const p of paths) {
  urls.addObject($.NSURL.fileURLWithPath(p));
}
const pb = $.NSPasteboard.generalPasteboard;
pb.clearContents;
const ok = pb.writeObjects(urls);
JSON.stringify({ ok: Boolean(ok), sequence: String(pb.changeCount) });
"#;
        let output = Command::new("osascript")
            .env("RDPW_CLIP_PATHS", json_paths)
            .args(["-l", "JavaScript", "-e", jxa])
            .output()
            .context("Gagal menjalankan osascript untuk menyalin file ke clipboard macOS.")?;
        ensure!(
            output.status.success(),
            "Gagal menulis file ke NSPasteboard macOS."
        );
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)
            .context("Output NSPasteboard macOS tidak valid.")?;
        ensure!(
            parsed["ok"].as_bool().unwrap_or(false),
            "macOS menolak menulis file ke clipboard."
        );
        Ok(parsed["sequence"].as_str().unwrap_or("0").to_string())
    }

    pub fn write_os_clipboard_image(png_bytes: &[u8], _bmp_bytes: Option<&[u8]>) -> Result<String> {
        ensure!(!png_bytes.is_empty(), "Data gambar clipboard kosong.");
        let temp_path = std::env::temp_dir().join(format!(
            "shellcrab-clip-{:016x}.png",
            rand::random::<u64>()
        ));
        std::fs::write(&temp_path, png_bytes)
            .context("Gagal menyimpan gambar sementara untuk clipboard macOS.")?;
        let jxa = r#"
ObjC.import('AppKit');
const p = ObjC.unwrap($.NSProcessInfo.processInfo.environment.objectForKey('RDPW_CLIP_IMAGE'));
const data = $.NSData.dataWithContentsOfFile(p);
const pb = $.NSPasteboard.generalPasteboard;
pb.clearContents;
const ok = data && pb.setDataForType(data, $.NSPasteboardTypePNG);
JSON.stringify({ ok: Boolean(ok), sequence: String(pb.changeCount) });
"#;
        let output = Command::new("osascript")
            .env("RDPW_CLIP_IMAGE", temp_path.to_string_lossy().as_ref())
            .args(["-l", "JavaScript", "-e", jxa])
            .output();
        let _ = std::fs::remove_file(&temp_path);
        let output =
            output.context("Gagal menjalankan osascript untuk menyalin gambar ke clipboard macOS.")?;
        ensure!(
            output.status.success(),
            "Gagal menulis gambar ke NSPasteboard macOS."
        );
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)
            .context("Output NSPasteboard macOS tidak valid.")?;
        ensure!(
            parsed["ok"].as_bool().unwrap_or(false),
            "macOS menolak menulis gambar ke clipboard."
        );
        Ok(parsed["sequence"].as_str().unwrap_or("0").to_string())
    }

    pub fn read_os_clipboard() -> OsClipboardContent {
        let jxa = r#"
ObjC.import('AppKit');
const pb = $.NSPasteboard.generalPasteboard;
const seq = String(pb.changeCount);
const classes = $.NSArray.arrayWithObject($.NSURL);
const urls = pb.readObjectsForClassesOptions(classes, $.NSDictionary.dictionaryWithObjectForKey(true, $.NSPasteboardURLReadingFileURLsOnlyKey));
const files = [];
if (urls && urls.count > 0) {
  for (let i = 0; i < urls.count; i++) {
    const p = ObjC.unwrap(urls.objectAtIndex(i).path);
    if (p) files.push(p);
  }
}
if (files.length > 0) {
  JSON.stringify({ sequence: seq, kind: 'files', files });
} else {
  const txt = pb.stringForType($.NSPasteboardTypeString);
  const str = txt ? ObjC.unwrap(txt) : '';
  JSON.stringify({ sequence: seq, kind: str ? 'text' : 'empty', text: str });
}
"#;
        if let Ok(output) = Command::new("osascript")
            .args(["-l", "JavaScript", "-e", jxa])
            .output()
            && output.status.success()
            && let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&output.stdout)
        {
            let sequence = parsed["sequence"]
                .as_str()
                .unwrap_or("0")
                .to_string();
            match parsed["kind"].as_str() {
                Some("files") => {
                    let paths: Vec<PathBuf> = parsed["files"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str().map(PathBuf::from))
                        .collect();
                    if !paths.is_empty() {
                        return OsClipboardContent::Files { sequence, paths };
                    }
                }
                Some("text") => {
                    if let Some(text) = parsed["text"].as_str()
                        && !text.is_empty()
                    {
                        let clipped = text.chars().take(MAX_CLIPBOARD_TEXT_BYTES).collect();
                        return OsClipboardContent::Text {
                            sequence,
                            text: clipped,
                        };
                    }
                }
                _ => return OsClipboardContent::Empty { sequence },
            }
        }
        OsClipboardContent::Empty {
            sequence: "0".to_string(),
        }
    }
}

#[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
mod os_clipboard {
    use std::{
        io::Write,
        path::PathBuf,
        process::{Command, Stdio},
    };

    use anyhow::{Result, ensure};
    use sha2::{Digest, Sha256};

    use super::{
        MAX_CLIPBOARD_TEXT_BYTES, OsClipboardContent, parse_file_uri_list, percent_encode_uri_path,
    };

    pub fn write_os_clipboard_files(paths: &[PathBuf]) -> Result<String> {
        ensure!(!paths.is_empty(), "Tidak ada file untuk disalin ke clipboard.");
        let mut uri_list = String::new();
        for path in paths {
            let encoded = percent_encode_uri_path(&path.to_string_lossy());
            uri_list.push_str("file://");
            uri_list.push_str(&encoded);
            uri_list.push_str("\r\n");
        }

        let prefer_wayland =
            std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty());
        let candidates: &[(&str, &[&str])] = if prefer_wayland {
            &[
                ("wl-copy", &["-t", "text/uri-list"]),
                ("xclip", &["-selection", "clipboard", "-t", "text/uri-list", "-i"]),
            ]
        } else {
            &[
                ("xclip", &["-selection", "clipboard", "-t", "text/uri-list", "-i"]),
                ("wl-copy", &["-t", "text/uri-list"]),
            ]
        };

        for (bin, args) in candidates {
            let Ok(mut child) = Command::new(bin)
                .args(*args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(uri_list.as_bytes());
            }
            if let Ok(status) = child.wait()
                && status.success()
            {
                return Ok(hash_sequence("files:", uri_list.as_bytes()));
            }
        }

        anyhow::bail!(
            "Tidak ditemukan xclip atau wl-copy untuk menyalin file ke clipboard Linux."
        )
    }

    pub fn write_os_clipboard_image(png_bytes: &[u8], _bmp_bytes: Option<&[u8]>) -> Result<String> {
        ensure!(!png_bytes.is_empty(), "Data gambar clipboard kosong.");
        let prefer_wayland =
            std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty());
        let candidates: &[(&str, &[&str])] = if prefer_wayland {
            &[
                ("wl-copy", &["-t", "image/png"]),
                ("xclip", &["-selection", "clipboard", "-t", "image/png", "-i"]),
            ]
        } else {
            &[
                ("xclip", &["-selection", "clipboard", "-t", "image/png", "-i"]),
                ("wl-copy", &["-t", "image/png"]),
            ]
        };

        for (bin, args) in candidates {
            let Ok(mut child) = Command::new(bin)
                .args(*args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(png_bytes);
            }
            if let Ok(status) = child.wait()
                && status.success()
            {
                return Ok(hash_sequence("image:", png_bytes));
            }
        }

        anyhow::bail!(
            "Tidak ditemukan xclip atau wl-copy untuk menyalin gambar ke clipboard Linux."
        )
    }

    fn run_clip_cmd(cmd: &str, args: &[&str]) -> Option<Vec<u8>> {
        let output = Command::new(cmd).args(args).output().ok()?;
        if output.status.success() && !output.stdout.is_empty() {
            Some(output.stdout)
        } else {
            None
        }
    }

    fn hash_sequence(prefix: &str, bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(prefix.as_bytes());
        hasher.update(bytes);
        let digest = hasher.finalize();
        format!("{:x}", digest)[..16].to_string()
    }

    pub fn read_os_clipboard() -> OsClipboardContent {
        let uri_bytes = run_clip_cmd("wl-paste", &["-t", "text/uri-list"])
            .or_else(|| run_clip_cmd("xclip", &["-o", "-selection", "clipboard", "-t", "text/uri-list"]));
        if let Some(raw) = uri_bytes {
            let text = String::from_utf8_lossy(&raw);
            let paths = parse_file_uri_list(&text);
            if !paths.is_empty() {
                return OsClipboardContent::Files {
                    sequence: hash_sequence("files:", &raw),
                    paths,
                };
            }
        }

        let text_bytes = run_clip_cmd("wl-paste", &["--no-newline"])
            .or_else(|| run_clip_cmd("xclip", &["-o", "-selection", "clipboard"]))
            .or_else(|| run_clip_cmd("xsel", &["-ob"]));
        if let Some(raw) = text_bytes {
            let limited = &raw[..raw.len().min(MAX_CLIPBOARD_TEXT_BYTES)];
            let text = String::from_utf8_lossy(limited).into_owned();
            if !text.is_empty() {
                return OsClipboardContent::Text {
                    sequence: hash_sequence("text:", limited),
                    text,
                };
            }
        }

        OsClipboardContent::Empty {
            sequence: "empty".to_string(),
        }
    }
}

#[cfg(target_os = "android")]
mod os_clipboard {
    use std::path::PathBuf;

    use anyhow::{Result, bail};

    use super::OsClipboardContent;

    pub fn write_os_clipboard_files(_paths: &[PathBuf]) -> Result<String> {
        bail!("Clipboard file OS langsung hanya tersedia di desktop; gunakan unduh atau salin teks.")
    }

    pub fn write_os_clipboard_image(_png_bytes: &[u8], _bmp_bytes: Option<&[u8]>) -> Result<String> {
        bail!("Clipboard gambar OS langsung hanya tersedia di desktop.")
    }

    pub fn read_os_clipboard() -> OsClipboardContent {
        OsClipboardContent::Empty {
            sequence: "android".to_string(),
        }
    }
}

#[allow(dead_code)]
fn percent_decode_uri_path(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[allow(dead_code)]
fn parse_file_uri_list(raw: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("file://localhost")
            .or_else(|| trimmed.strip_prefix("file://"))
        {
            let decoded = percent_decode_uri_path(rest);
            if !decoded.is_empty() {
                paths.push(PathBuf::from(decoded));
            }
        }
    }
    paths
}

fn modified_millis(metadata: &std::fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn expand_clipboard_paths(
    roots: &[PathBuf],
) -> (Vec<ClipboardFileEntry>, Vec<Option<PathBuf>>, u64, bool) {
    let mut entries = Vec::new();
    let mut paths = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut truncated = false;

    fn visit(
        path: &Path,
        rel_dir: Option<&str>,
        depth: usize,
        entries: &mut Vec<ClipboardFileEntry>,
        paths: &mut Vec<Option<PathBuf>>,
        total_bytes: &mut u64,
        truncated: &mut bool,
    ) {
        if entries.len() >= MAX_CLIPBOARD_FILE_ENTRIES || depth > MAX_CLIPBOARD_DIR_DEPTH {
            *truncated = true;
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        let Some(name_os) = path.file_name() else {
            return;
        };
        let name = name_os.to_string_lossy().into_owned();
        if name.is_empty() {
            return;
        }
        let last_modified = modified_millis(&meta);
        if meta.is_dir() {
            let index = entries.len();
            entries.push(ClipboardFileEntry {
                index,
                name: name.clone(),
                path: rel_dir.map(str::to_owned),
                size: 0,
                last_modified,
                is_directory: true,
            });
            paths.push(None);

            let child_rel = match rel_dir {
                Some(parent) => format!("{parent}\\{name}"),
                None => name,
            };
            if let Ok(read_dir) = std::fs::read_dir(path) {
                let mut children: Vec<PathBuf> = read_dir
                    .filter_map(|entry| entry.ok().map(|e| e.path()))
                    .collect();
                children.sort();
                for child in children {
                    visit(
                        &child,
                        Some(&child_rel),
                        depth + 1,
                        entries,
                        paths,
                        total_bytes,
                        truncated,
                    );
                }
            }
        } else if meta.is_file() {
            let size = meta.len();
            let index = entries.len();
            entries.push(ClipboardFileEntry {
                index,
                name,
                path: rel_dir.map(str::to_owned),
                size,
                last_modified,
                is_directory: false,
            });
            paths.push(Some(path.to_path_buf()));
            *total_bytes = total_bytes.saturating_add(size);
        }
    }

    for root in roots {
        visit(
            root,
            None,
            0,
            &mut entries,
            &mut paths,
            &mut total_bytes,
            &mut truncated,
        );
    }

    (entries, paths, total_bytes, truncated)
}

struct PendingTunnel {
    handle: Arc<russh::client::Handle<SshClientHandler>>,
    channel: russh::Channel<russh::client::Msg>,
    vnc_port: u16,
    permit: OwnedSemaphorePermit,
    created_at: Instant,
}

#[derive(Clone)]
struct ActiveSshSession {
    handle: Arc<russh::client::Handle<SshClientHandler>>,
    vnc_port: u16,
}

pub(crate) struct SshClientHandler {
    expected_fingerprint: Option<String>,
    observed_fingerprint: Arc<std::sync::Mutex<Option<String>>>,
}

impl russh::client::Handler for SshClientHandler {
    type Error = russh::Error;

    fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> impl std::future::Future<Output = std::result::Result<bool, Self::Error>> + Send {
        let actual = server_public_key
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();
        if let Ok(mut slot) = self.observed_fingerprint.lock() {
            *slot = Some(actual.clone());
        }
        let matches = match &self.expected_fingerprint {
            Some(expected) => fingerprint_matches(expected, &actual),
            None => true,
        };
        std::future::ready(Ok(matches))
    }
}

#[derive(Debug)]
pub(crate) enum SshTunnelFailure {
    AuthFailed(&'static str),
    HostKeyMismatch(&'static str),
    Timeout(&'static str),
    BadGateway(&'static str),
}

impl SshTunnelFailure {
    pub(crate) fn status_and_message(&self) -> (StatusCode, &'static str) {
        match *self {
            Self::AuthFailed(msg) => (StatusCode::UNAUTHORIZED, msg),
            Self::HostKeyMismatch(msg) => (StatusCode::FORBIDDEN, msg),
            Self::Timeout(msg) => (StatusCode::GATEWAY_TIMEOUT, msg),
            Self::BadGateway(msg) => (StatusCode::BAD_GATEWAY, msg),
        }
    }
}

impl std::fmt::Display for SshTunnelFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.status_and_message().1)
    }
}

impl std::error::Error for SshTunnelFailure {}

fn strip_sha256_prefix(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("sha256:") {
        trimmed[7..].trim()
    } else {
        trimmed
    }
}

fn fingerprint_matches(expected: &str, actual: &str) -> bool {
    let expected = strip_sha256_prefix(expected);
    let actual = strip_sha256_prefix(actual);
    !expected.is_empty() && expected == actual
}

#[derive(Deserialize)]
struct GatewayOptions {
    #[serde(default)]
    fingerprint: String,
}

#[derive(Deserialize)]
struct VncOptions {
    #[serde(default)]
    host: String,
    #[serde(default)]
    port: u16,
    #[serde(default)]
    token: String,
}

pub fn gateway_router(address: SocketAddr, allowed_origins: Vec<String>) -> Router {
    gateway_router_with_store(address, allowed_origins, WorkspaceStore::open_default())
}

pub async fn serve_gateway(
    listener: tokio::net::TcpListener,
    allowed_origins: Vec<String>,
    store: Arc<WorkspaceStore>,
) -> Result<()> {
    let address = listener.local_addr()?;
    let router = gateway_router_with_store(address, allowed_origins, store);
    axum::serve(listener, router).await?;
    Ok(())
}

pub fn gateway_router_with_store(
    address: SocketAddr,
    allowed_origins: Vec<String>,
    store: Arc<WorkspaceStore>,
) -> Router {
    ensure_rustls_provider();
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        let store = Arc::clone(&store);
        runtime.spawn(async move { store.resume_mcp().await });
    }
    Router::new()
        .route("/gateway", get(upgrade))
        .route(
            "/api/mcp",
            get(get_mcp).post(post_mcp).options(api_preflight),
        )
        .route("/api/mcp/bridge", get(mcp_bridge_upgrade))
        .route(
            "/api/vault",
            get(get_vault).post(post_vault).options(api_preflight),
        )
        .route("/vnc", get(vnc_upgrade))
        .route(
            "/api/ssh/terminal/connect",
            post(ssh_terminal_connect).options(api_preflight),
        )
        .route("/api/ssh/terminal", get(ssh_terminal_upgrade))
        .route(
            "/api/chrome/targets",
            post(chrome_targets_handler).options(api_preflight),
        )
        .route(
            "/api/chrome/tab/new",
            post(chrome_new_tab_handler).options(api_preflight),
        )
        .route(
            "/api/chrome/tab/close",
            post(chrome_close_tab_handler).options(api_preflight),
        )
        .route(
            "/api/chrome/tab/activate",
            post(chrome_activate_tab_handler).options(api_preflight),
        )
        .route(
            "/api/chrome/launch",
            post(chrome_launch_handler).options(api_preflight),
        )
        .route("/api/chrome/ws", get(chrome_ws_upgrade))
        .route(
            "/api/files/connect",
            post(files_connect).options(api_preflight),
        )
        .route(
            "/api/files/disconnect",
            post(files_disconnect).options(api_preflight),
        )
        .route("/api/files/list", post(files_list).options(api_preflight))
        .route(
            "/api/files/download",
            post(files_download).options(api_preflight),
        )
        .route(
            "/api/files/download/discard",
            post(files_discard_download).options(api_preflight),
        )
        .route(
            "/api/files/default-download-dir",
            get(files_default_download_dir).options(api_preflight),
        )
        .route(
            "/api/files/pick-download-dir",
            post(files_pick_download_dir).options(api_preflight),
        )
        .route(
            "/api/files/reveal",
            post(files_reveal_path).options(api_preflight),
        )
        .route(
            "/api/files/progress",
            post(files_progress).options(api_preflight),
        )
        .route(
            "/api/files/upload",
            post(files_upload)
                .options(api_preflight)
                .layer(DefaultBodyLimit::max(remote_files::MAX_FILE_DOWNLOAD_BYTES)),
        )
        .route("/api/files/mkdir", post(files_mkdir).options(api_preflight))
        .route(
            "/api/files/rename",
            post(files_rename).options(api_preflight),
        )
        .route(
            "/api/files/delete",
            post(files_delete).options(api_preflight),
        )
        .route(
            "/api/vnc-tunnel",
            post(vnc_tunnel).options(api_preflight),
        )
        .route(
            "/api/vnc-ssh-clipboard",
            post(vnc_ssh_clipboard)
                .options(api_preflight)
                .layer(DefaultBodyLimit::max(4 * 1024 * 1024)),
        )
        .route(
            "/api/ssh-upload",
            post(ssh_upload)
                .options(api_preflight)
                .layer(DefaultBodyLimit::max(100 * 1024 * 1024)),
        )
        .route(
            "/api/fingerprint",
            post(fingerprint).options(api_preflight),
        )
        .route(
            "/api/profiles",
            get(get_profiles).put(put_profiles).options(api_preflight),
        )
        .route(
            "/api/appearance",
            get(get_appearance)
                .put(put_appearance)
                .options(api_preflight),
        )
        .route(
            "/api/clipboard/local",
            get(get_local_clipboard).options(api_preflight),
        )
        .route(
            "/api/clipboard/file",
            get(get_local_clipboard_file).options(api_preflight),
        )
        .route(
            "/api/clipboard/remote/begin",
            post(remote_clipboard_begin).options(api_preflight),
        )
        .route(
            "/api/clipboard/remote/chunk",
            post(remote_clipboard_chunk)
                .options(api_preflight)
                .layer(DefaultBodyLimit::max(MAX_REMOTE_CLIPBOARD_CHUNK_BYTES)),
        )
        .route(
            "/api/clipboard/remote/commit",
            post(remote_clipboard_commit).options(api_preflight),
        )
        .route(
            "/api/clipboard/remote/abort",
            post(remote_clipboard_abort).options(api_preflight),
        )
        .route(
            "/api/clipboard/remote/image",
            post(remote_clipboard_image)
                .options(api_preflight)
                .layer(DefaultBodyLimit::max(MAX_CLIPBOARD_IMAGE_BYTES)),
        )
        .route(
            "/api/clipboard/remote/channel",
            get(remote_clipboard_channel_upgrade),
        )
        .route(
            "/api/vnc-ssh-clipboard-pull",
            post(vnc_ssh_clipboard_pull).options(api_preflight),
        )
        .route("/api/db/test", post(db_test_handler).options(api_preflight))
        .route("/api/db/connect", post(db_connect_handler).options(api_preflight))
        .route("/api/db/disconnect", post(db_disconnect_handler).options(api_preflight))
        .route("/api/db/tables", post(db_tables_handler).options(api_preflight))
        .route("/api/db/use-schema", post(db_use_schema_handler).options(api_preflight))
        .route("/api/db/page", post(db_page_handler).options(api_preflight))
        .route("/api/db/query", post(db_query_handler).options(api_preflight))
        .route("/api/db/apply", post(db_apply_handler).options(api_preflight))
        .route("/api/db/cancel", post(db_cancel_handler).options(api_preflight))
        .route(
            "/api/db/transaction",
            post(db_transaction_handler).options(api_preflight),
        )
        .route("/api/app/windows", get(app_windows_handler).options(api_preflight))
        .route("/api/app/restore", post(app_restore_handler).options(api_preflight))
        .route("/api/app/restart-cdp", post(app_restart_cdp_handler).options(api_preflight))
        .route("/api/app/ws", get(app_ws_upgrade))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .with_state(AppState {
            address,
            allowed_origins: Arc::new(allowed_origins),
            sessions: Arc::new(Semaphore::new(12)),
            file_permits: Arc::new(Semaphore::new(24)),
            tunnels: Arc::new(Mutex::new(HashMap::new())),
            ssh_sessions: Arc::new(Mutex::new(HashMap::new())),
            ssh_terminals: Arc::new(Mutex::new(HashMap::new())),
            file_sessions: Arc::new(Mutex::new(HashMap::new())),
            chrome_pool: Arc::new(crate::chrome_cdp::ChromeBrowserPool::default()),
            db_sessions: Arc::new(crate::db_client::DbSessions::default()),
            store,
            clipboard_snapshot: Arc::new(Mutex::new(None)),
            remote_staging: Arc::new(Mutex::new(HashMap::new())),
            active_remote_clipboard: Arc::new(Mutex::new(None)),
            active_virtual_sequence: Arc::new(Mutex::new(None)),
        })
}

#[allow(deprecated)]
pub(crate) fn ensure_rustls_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub(crate) fn normalize_host(raw: &str) -> Option<&str> {
    let host = raw.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if host.is_empty()
        || host.len() > 253
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-_%:".contains(&byte))
    {
        return None;
    }
    Some(host)
}

pub fn is_allowed_loopback_host(host: &str, port: u16) -> bool {
    let expected = [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ];
    if expected
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(host))
    {
        return true;
    }
    port == 80
        && (host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]")
}

fn is_allowed_origin_value(state: &AppState, origin: &str) -> bool {
    let port = state.address.port();
    let is_local_origin = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("HTTP://"))
        .is_some_and(|origin_host| is_allowed_loopback_host(origin_host, port));
    is_local_origin || state.allowed_origins.iter().any(|allowed| allowed == origin)
}

fn validated_origin<'a>(state: &AppState, headers: &'a HeaderMap) -> Option<&'a str> {
    let port = state.address.port();
    let host = headers.get("host").and_then(|value| value.to_str().ok())?;
    if !is_allowed_loopback_host(host, port) {
        return None;
    }
    let origin = headers.get("origin").and_then(|value| value.to_str().ok())?;
    if is_allowed_origin_value(state, origin) {
        Some(origin)
    } else {
        None
    }
}

fn validated_read_origin<'a>(
    state: &AppState,
    headers: &'a HeaderMap,
) -> std::result::Result<Option<&'a str>, StatusCode> {
    let port = state.address.port();
    let Some(host) = headers.get("host").and_then(|value| value.to_str().ok()) else {
        return Err(StatusCode::FORBIDDEN);
    };
    if !is_allowed_loopback_host(host, port) {
        return Err(StatusCode::FORBIDDEN);
    }
    if let Some(origin) = headers.get("origin").and_then(|value| value.to_str().ok()) {
        if is_allowed_origin_value(state, origin) {
            return Ok(Some(origin));
        }
        return Err(StatusCode::FORBIDDEN);
    }
    if headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|site| site.eq_ignore_ascii_case("cross-site"))
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(None)
}

fn with_cors(mut response: Response, origin: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(origin) {
        let headers = response.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, PUT, OPTIONS"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Content-Type"),
        );
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("Content-Disposition"),
        );
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    response
}

fn with_no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

async fn get_profiles(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let origin = match validated_read_origin(&state, &headers) {
        Ok(origin) => origin.map(str::to_owned),
        Err(status) => return status.into_response(),
    };
    let profiles = state.store.profiles().await;
    let response = with_no_store(Json(profiles).into_response());
    match origin {
        Some(origin) => with_cors(response, &origin),
        None => response,
    }
}

async fn put_profiles(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(profiles): Json<Vec<serde_json::Value>>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let response = match state.store.set_profiles(profiles).await {
        Ok(()) => with_no_store(StatusCode::NO_CONTENT.into_response()),
        Err(error) => {
            eprintln!("Failed to persist profiles: {error:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Gagal menyimpan daftar koneksi di perangkat lokal.",
            )
                .into_response()
        }
    };
    with_cors(response, &origin)
}

async fn get_mcp(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let origin = match validated_read_origin(&state, &headers) {
        Ok(origin) => origin.map(str::to_owned),
        Err(status) => return status.into_response(),
    };
    let response = with_no_store(Json(state.store.mcp.status().await).into_response());
    match origin {
        Some(origin) => with_cors(response, &origin),
        None => response,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpRequest {
    enabled: bool,
    #[serde(default)]
    renew_token: bool,
}

async fn post_mcp(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<McpRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let response = match state.store.set_mcp(request.enabled, request.renew_token).await {
        Ok(()) => with_no_store(Json(state.store.mcp.status().await).into_response()),
        Err(error) => {
            eprintln!("Failed to change MCP: {error:#}");
            (StatusCode::INTERNAL_SERVER_ERROR, "Gagal mengubah status MCP.").into_response()
        }
    };
    with_cors(response, origin)
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
enum VaultAction {
    Create { master: String },
    Unlock { master: String },
    Lock,
    List,
    Save { entry: vault::Entry },
    Delete { id: String },
    Copy { id: String, field: vault::Field },
    Reveal { id: String, master: String },
    /// Without `next` the master password is turned off.
    SetMaster { current: String, next: Option<String> },
    ResetMaster,
    Log,
    SetLock { minutes: u32 },
}

#[derive(Deserialize)]
struct VaultRequest {
    /// Given to a window in return for the master password.
    #[serde(default)]
    token: String,
    #[serde(flatten)]
    action: VaultAction,
}

async fn run_vault_action(
    vault: &vault::Vault,
    VaultRequest { token, action }: VaultRequest,
) -> Result<serde_json::Value> {
    let done = serde_json::json!({});
    Ok(match action {
        VaultAction::Create { master } => serde_json::json!({ "token": vault.create(&master).await? }),
        VaultAction::Unlock { master } => serde_json::json!({ "token": vault.unlock(&master).await? }),
        VaultAction::Lock => {
            vault.lock().await;
            done
        }
        VaultAction::List => serde_json::to_value(vault.list(&token).await?)?,
        VaultAction::Save { entry } => serde_json::json!({ "id": vault.save(&token, entry).await? }),
        VaultAction::Delete { id } => {
            vault.delete(&token, &id).await?;
            done
        }
        VaultAction::Copy { id, field } => {
            vault.copy(&token, &id, field).await?;
            done
        }
        VaultAction::Reveal { id, master } => {
            serde_json::json!({ "password": vault.reveal(&token, &id, &master).await? })
        }
        VaultAction::SetMaster { current, next } => {
            vault.set_master(&token, &current, next.as_deref()).await?;
            done
        }
        VaultAction::ResetMaster => {
            vault.reset_master().await?;
            serde_json::json!({ "master": vault::DEFAULT_MASTER })
        }
        VaultAction::Log => serde_json::to_value(vault.log().await?)?,
        VaultAction::SetLock { minutes } => {
            vault.set_lock_minutes(&token, minutes).await?;
            done
        }
    })
}

fn vault_response(result: Result<serde_json::Value>) -> Response {
    with_no_store(match result {
        Ok(value) => Json(value).into_response(),
        Err(error) if error.is::<vault::Locked>() => {
            (StatusCode::LOCKED, "Brankas terkunci.").into_response()
        }
        // The vault's own messages are written for the user and never quote a password.
        Err(error) => (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
    })
}

async fn get_vault(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let origin = match validated_read_origin(&state, &headers) {
        Ok(origin) => origin.map(str::to_owned),
        Err(status) => return status.into_response(),
    };
    let status = state.store.vault.status().await;
    let response =
        vault_response(status.and_then(|status| Ok(serde_json::to_value(status)?)));
    match origin {
        Some(origin) => with_cors(response, &origin),
        None => response,
    }
}

async fn post_vault(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<VaultRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    with_cors(
        vault_response(run_vault_action(&state.store.vault, request).await),
        origin,
    )
}

async fn mcp_bridge_upgrade(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if validated_origin(&state, &headers).is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let hub = Arc::clone(&state.store.mcp);
    ws.on_upgrade(move |socket| hub.serve_bridge(socket))
}

async fn get_appearance(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let origin = match validated_read_origin(&state, &headers) {
        Ok(origin) => origin.map(str::to_owned),
        Err(status) => return status.into_response(),
    };
    let appearance = state.store.appearance().await;
    let response = with_no_store(Json(appearance).into_response());
    match origin {
        Some(origin) => with_cors(response, &origin),
        None => response,
    }
}

async fn put_appearance(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(appearance): Json<serde_json::Value>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let response = match state.store.set_appearance(Some(appearance)).await {
        Ok(()) => with_no_store(StatusCode::NO_CONTENT.into_response()),
        Err(error) => {
            eprintln!("Failed to persist appearance: {error:#}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Gagal menyimpan tema tampilan di perangkat lokal.",
            )
                .into_response()
        }
    };
    with_cors(response, &origin)
}

async fn get_local_clipboard(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let origin = match validated_read_origin(&state, &headers) {
        Ok(origin) => origin.map(str::to_owned),
        Err(status) => return status.into_response(),
    };

    let content = tokio::task::spawn_blocking(os_clipboard::read_os_clipboard)
        .await
        .unwrap_or_else(|_| OsClipboardContent::Empty {
            sequence: "0".to_string(),
        });

    let payload = match content {
        OsClipboardContent::Files { sequence, paths } => {
            let staging_root = remote_clipboard_staging_root();
            let active_seq = state
                .active_remote_clipboard
                .lock()
                .await
                .as_ref()
                .and_then(|entry| entry.sequence.clone());
            let active_virt = state.active_virtual_sequence.lock().await.clone();
            let from_remote = active_seq.as_deref() == Some(sequence.as_str())
                || active_virt.as_deref() == Some(sequence.as_str())
                || (!paths.is_empty()
                    && paths
                        .iter()
                        .all(|path| is_path_inside_dir(path, &staging_root)));
            if from_remote {
                *state.clipboard_snapshot.lock().await = None;
                LocalClipboardResponse {
                    sequence,
                    kind: "remote",
                    text: None,
                    token: None,
                    total_bytes: 0,
                    truncated: false,
                    files: Vec::new(),
                }
            } else {
                let expanded = tokio::task::spawn_blocking(move || expand_clipboard_paths(&paths))
                    .await
                    .unwrap_or_else(|_| (Vec::new(), Vec::new(), 0, false));
                let (files, file_paths, total_bytes, truncated) = expanded;
                if files.is_empty() {
                    *state.clipboard_snapshot.lock().await = None;
                    LocalClipboardResponse {
                        sequence,
                        kind: "empty",
                        text: None,
                        token: None,
                        total_bytes: 0,
                        truncated: false,
                        files: Vec::new(),
                    }
                } else {
                    let token = format!(
                        "{:016x}{:016x}",
                        rand::random::<u64>(),
                        rand::random::<u64>()
                    );
                    *state.clipboard_snapshot.lock().await = Some(ClipboardSnapshot {
                        token: token.clone(),
                        paths: file_paths,
                    });
                    LocalClipboardResponse {
                        sequence,
                        kind: "files",
                        text: None,
                        token: Some(token),
                        total_bytes,
                        truncated,
                        files,
                    }
                }
            }
        }
        OsClipboardContent::Text { sequence, text } => {
            *state.clipboard_snapshot.lock().await = None;
            LocalClipboardResponse {
                sequence,
                kind: "text",
                text: Some(text),
                token: None,
                total_bytes: 0,
                truncated: false,
                files: Vec::new(),
            }
        }
        OsClipboardContent::Empty { sequence } => {
            *state.clipboard_snapshot.lock().await = None;
            LocalClipboardResponse {
                sequence,
                kind: "empty",
                text: None,
                token: None,
                total_bytes: 0,
                truncated: false,
                files: Vec::new(),
            }
        }
    };

    let response = with_no_store(Json(payload).into_response());
    match origin {
        Some(origin) => with_cors(response, &origin),
        None => response,
    }
}

async fn get_local_clipboard_file(
    State(state): State<AppState>,
    Query(query): Query<ClipboardFileQuery>,
    headers: HeaderMap,
) -> Response {
    let origin = match validated_read_origin(&state, &headers) {
        Ok(origin) => origin.map(str::to_owned),
        Err(status) => return status.into_response(),
    };

    let path = {
        let guard = state.clipboard_snapshot.lock().await;
        match guard.as_ref() {
            Some(snapshot) if snapshot.token == query.token => {
                snapshot.paths.get(query.index).cloned().flatten()
            }
            _ => None,
        }
    };

    let Some(path) = path else {
        let resp = StatusCode::NOT_FOUND.into_response();
        return match origin {
            Some(origin) => with_cors(resp, &origin),
            None => resp,
        };
    };

    let read_result = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
        let meta = std::fs::metadata(&path)?;
        ensure!(
            meta.len() <= MAX_CLIPBOARD_SINGLE_FILE_BYTES,
            "File terlalu besar untuk transfer clipboard (> 256 MB)"
        );
        Ok(std::fs::read(&path)?)
    })
    .await;

    let response = match read_result {
        Ok(Ok(bytes)) => {
            let mut resp = with_no_store((StatusCode::OK, bytes).into_response());
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            resp
        }
        Ok(Err(error)) => (StatusCode::BAD_REQUEST, format!("{error:#}")).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    match origin {
        Some(origin) => with_cors(response, &origin),
        None => response,
    }
}

async fn api_preflight(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    with_cors(StatusCode::NO_CONTENT.into_response(), origin)
}

#[derive(Deserialize)]
struct RemoteClipboardBeginRequest {
    #[serde(default)]
    directories: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoteClipboardBeginResponse {
    batch_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteClipboardChunkQuery {
    batch_id: String,
    path: String,
    #[serde(default)]
    append: bool,
}

#[derive(Serialize)]
struct RemoteClipboardChunkResponse {
    written: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteClipboardBatchRequest {
    batch_id: String,
}

#[derive(Serialize)]
struct RemoteClipboardCommitResponse {
    ok: bool,
    count: usize,
    sequence: String,
}

fn is_valid_batch_id(batch_id: &str) -> bool {
    !batch_id.is_empty()
        && batch_id.len() <= 64
        && batch_id.bytes().all(|b| b.is_ascii_hexdigit())
}

fn cleanup_orphaned_staging_dirs(keep_dirs: &[PathBuf]) {
    let root = remote_clipboard_staging_root();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && !keep_dirs.iter().any(|kept| kept == &path) {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn write_staged_clipboard_chunk(
    batch_dir: &Path,
    rel_path: &Path,
    data: &[u8],
    append: bool,
) -> Result<()> {
    use std::io::Write;
    let dest = batch_dir.join(rel_path);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(!append)
        .append(append)
        .open(&dest)?;
    if !data.is_empty() {
        file.write_all(data)?;
    }
    Ok(())
}

fn commit_staged_clipboard_dir(dir: &Path) -> Result<(usize, String)> {
    let top_level = collect_top_level_staged_entries(dir)?;
    ensure!(
        !top_level.is_empty(),
        "Tidak ada file yang disalin dari sesi remote."
    );
    let count = top_level.len();
    let sequence = os_clipboard::write_os_clipboard_files(&top_level)?;
    Ok((count, sequence))
}

async fn sweep_stale_remote_batches(state: &AppState) {
    let expired: Vec<PathBuf> = {
        let mut guard = state.remote_staging.lock().await;
        let now = Instant::now();
        let keys: Vec<String> = guard
            .iter()
            .filter(|(_, batch)| now.duration_since(batch.created_at).as_secs() > STAGED_REMOTE_TTL_SECS)
            .map(|(k, _)| k.clone())
            .collect();
        keys.into_iter()
            .filter_map(|k| guard.remove(&k).map(|b| b.dir))
            .collect()
    };
    let mut keep_dirs: Vec<PathBuf> = {
        let staging = state.remote_staging.lock().await;
        staging.values().map(|b| b.dir.clone()).collect()
    };
    if let Some(active) = state.active_remote_clipboard.lock().await.as_ref() {
        keep_dirs.push(active.dir.clone());
    }
    let _ = tokio::task::spawn_blocking(move || {
        for dir in expired {
            let _ = std::fs::remove_dir_all(dir);
        }
        cleanup_orphaned_staging_dirs(&keep_dirs);
    })
    .await;
}

async fn remote_clipboard_begin(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<RemoteClipboardBeginRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();

    sweep_stale_remote_batches(&state).await;

    let batch_id = format!(
        "{:016x}{:016x}",
        rand::random::<u64>(),
        rand::random::<u64>()
    );
    let batch_dir = remote_clipboard_staging_root().join(&batch_id);
    let dirs_to_create: Vec<PathBuf> = request
        .directories
        .iter()
        .take(MAX_CLIPBOARD_FILE_ENTRIES)
        .filter_map(|raw| sanitize_relative_clipboard_path(raw))
        .collect();

    let dir_clone = batch_dir.clone();
    let prep = tokio::task::spawn_blocking(move || -> Result<()> {
        std::fs::create_dir_all(&dir_clone)?;
        for rel in dirs_to_create {
            std::fs::create_dir_all(dir_clone.join(rel))?;
        }
        Ok(())
    })
    .await;

    if !matches!(prep, Ok(Ok(()))) {
        return with_cors(
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Gagal menyiapkan folder sementara clipboard.",
            )
                .into_response(),
            &origin,
        );
    }

    state.remote_staging.lock().await.insert(
        batch_id.clone(),
        StagedRemoteClipboard {
            dir: batch_dir,
            sequence: None,
            bytes_written: 0,
            created_at: Instant::now(),
        },
    );

    with_cors(
        with_no_store(Json(RemoteClipboardBeginResponse { batch_id }).into_response()),
        &origin,
    )
}

async fn remote_clipboard_chunk(
    State(state): State<AppState>,
    Query(query): Query<RemoteClipboardChunkQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();

    if !is_valid_batch_id(&query.batch_id) {
        return with_cors((StatusCode::BAD_REQUEST, "Batch clipboard tidak valid.").into_response(), &origin);
    }
    let Some(rel_path) = sanitize_relative_clipboard_path(&query.path) else {
        return with_cors((StatusCode::BAD_REQUEST, "Path file clipboard tidak valid.").into_response(), &origin);
    };

    let (batch_dir, written_total) = {
        let mut guard = state.remote_staging.lock().await;
        let Some(batch) = guard.get_mut(&query.batch_id) else {
            return with_cors((StatusCode::NOT_FOUND, "Batch clipboard tidak ditemukan.").into_response(), &origin);
        };
        let next_total = batch.bytes_written.saturating_add(body.len() as u64);
        if next_total > MAX_REMOTE_CLIPBOARD_BATCH_BYTES {
            return with_cors(
                (StatusCode::PAYLOAD_TOO_LARGE, "Total ukuran file clipboard melebihi batas 1 GB.").into_response(),
                &origin,
            );
        }
        batch.bytes_written = next_total;
        (batch.dir.clone(), next_total)
    };

    let append = query.append;
    let write_res = tokio::task::spawn_blocking(move || {
        write_staged_clipboard_chunk(&batch_dir, &rel_path, &body, append)
    })
    .await;

    let response = match write_res {
        Ok(Ok(())) => with_no_store(Json(RemoteClipboardChunkResponse { written: written_total }).into_response()),
        Ok(Err(error)) => (StatusCode::INTERNAL_SERVER_ERROR, format!("Gagal menyimpan file clipboard: {error}")).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    with_cors(response, &origin)
}

async fn remote_clipboard_commit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<RemoteClipboardBatchRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();

    if !is_valid_batch_id(&request.batch_id) {
        return with_cors((StatusCode::BAD_REQUEST, "Batch clipboard tidak valid.").into_response(), &origin);
    }

    let Some(batch) = state.remote_staging.lock().await.remove(&request.batch_id) else {
        return with_cors((StatusCode::NOT_FOUND, "Batch clipboard tidak ditemukan.").into_response(), &origin);
    };

    let dir_clone = batch.dir.clone();
    let commit_res = tokio::task::spawn_blocking(move || commit_staged_clipboard_dir(&dir_clone)).await;

    match commit_res {
        Ok(Ok((count, sequence))) => {
            *state.active_virtual_sequence.lock().await = None;
            let prev_dir = {
                let mut active = state.active_remote_clipboard.lock().await;
                let prev = active.take().map(|old| old.dir);
                *active = Some(StagedRemoteClipboard {
                    dir: batch.dir,
                    sequence: Some(sequence.clone()),
                    bytes_written: batch.bytes_written,
                    created_at: batch.created_at,
                });
                prev
            };
            if let Some(old_dir) = prev_dir {
                tokio::task::spawn_blocking(move || {
                    let _ = std::fs::remove_dir_all(old_dir);
                });
            }
            with_cors(
                with_no_store(
                    Json(RemoteClipboardCommitResponse {
                        ok: true,
                        count,
                        sequence,
                    })
                    .into_response(),
                ),
                &origin,
            )
        }
        Ok(Err(error)) => {
            let cleanup_dir = batch.dir;
            tokio::task::spawn_blocking(move || {
                let _ = std::fs::remove_dir_all(cleanup_dir);
            });
            with_cors((StatusCode::BAD_REQUEST, format!("{error:#}")).into_response(), &origin)
        }
        Err(_) => {
            let cleanup_dir = batch.dir;
            tokio::task::spawn_blocking(move || {
                let _ = std::fs::remove_dir_all(cleanup_dir);
            });
            with_cors(StatusCode::INTERNAL_SERVER_ERROR.into_response(), &origin)
        }
    }
}

async fn remote_clipboard_abort(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<RemoteClipboardBatchRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();

    if let Some(batch) = state.remote_staging.lock().await.remove(&request.batch_id) {
        let dir = batch.dir;
        tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_dir_all(dir);
        });
    }

    with_cors(with_no_store(StatusCode::NO_CONTENT.into_response()), &origin)
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum RemoteClipboardClientMsg {
    Offer {
        #[serde(rename = "offerId")]
        offer_id: u64,
        files: Vec<OfferedRemoteFile>,
    },
    End {
        #[serde(rename = "transferId")]
        transfer_id: u32,
    },
    Error {
        #[serde(rename = "transferId")]
        transfer_id: u32,
        #[serde(default)]
        message: String,
    },
}

async fn remote_clipboard_image(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    if !is_valid_png(&body) {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Payload gambar bukan PNG yang valid.").into_response(),
            &origin,
        );
    }
    match os_clipboard::write_os_clipboard_image(&body, None) {
        Ok(sequence) => {
            clear_staged_clipboard(&state, sequence.clone()).await;
            with_cors(
                Json(serde_json::json!({
                    "sequence": sequence,
                    "bytes": body.len(),
                }))
                .into_response(),
                &origin,
            )
        }
        Err(error) => with_cors(
            (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response(),
            &origin,
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OfferedRemoteFile {
    index: usize,
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    last_modified: u64,
    #[serde(default)]
    is_directory: bool,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum RemoteClipboardServerMsg<'a> {
    Hello {
        mode: &'static str,
    },
    Offered {
        #[serde(rename = "offerId")]
        offer_id: u64,
        sequence: String,
        count: usize,
    },
    Fetch {
        #[serde(rename = "offerId")]
        offer_id: u64,
        #[serde(rename = "transferId")]
        transfer_id: u32,
        #[serde(rename = "fileIndex")]
        file_index: usize,
    },
    Cancel {
        #[serde(rename = "transferId")]
        transfer_id: u32,
    },
    OfferError {
        #[serde(rename = "offerId")]
        offer_id: u64,
        message: &'a str,
    },
}

struct WsVirtualBridge {
    outgoing_tx: tokio::sync::mpsc::UnboundedSender<Message>,
    transfers: std::sync::Mutex<HashMap<u32, tokio::sync::mpsc::Sender<virtual_clipboard::StreamChunk>>>,
    next_transfer_id: AtomicU32,
    current_offer_id: AtomicU64,
}

impl WsVirtualBridge {
    fn new(outgoing_tx: tokio::sync::mpsc::UnboundedSender<Message>) -> Self {
        Self {
            outgoing_tx,
            transfers: std::sync::Mutex::new(HashMap::new()),
            next_transfer_id: AtomicU32::new(1),
            current_offer_id: AtomicU64::new(0),
        }
    }

    fn send_json(&self, msg: &RemoteClipboardServerMsg<'_>) {
        if let Ok(text) = serde_json::to_string(msg) {
            let _ = self.outgoing_tx.send(Message::Text(text.into()));
        }
    }

    fn fail_all(&self, reason: &str) {
        let senders: Vec<_> = {
            let Ok(mut guard) = self.transfers.lock() else {
                return;
            };
            guard.drain().map(|(_, tx)| tx).collect()
        };
        for tx in senders {
            let _ = tx.try_send(virtual_clipboard::StreamChunk::Error(reason.to_string()));
        }
    }
}

struct WsOfferProvider {
    bridge: Arc<WsVirtualBridge>,
    offer_id: u64,
    rdp_indices: Vec<usize>,
}

impl virtual_clipboard::VirtualFileProvider for WsOfferProvider {
    fn open_stream(&self, desc_index: usize) -> Result<virtual_clipboard::VirtualFileStreamHandle> {
        let rdp_index = *self
            .rdp_indices
            .get(desc_index)
            .context("Indeks file RDP tidak valid.")?;
        ensure!(
            self.bridge.current_offer_id.load(Ordering::Acquire) == self.offer_id,
            "Daftar file clipboard sudah diperbarui."
        );
        let transfer_id = self.bridge.next_transfer_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        {
            let mut guard = self
                .bridge
                .transfers
                .lock()
                .map_err(|_| anyhow::anyhow!("Lock bridge clipboard terganggu."))?;
            guard.insert(transfer_id, tx);
        }
        self.bridge.send_json(&RemoteClipboardServerMsg::Fetch {
            offer_id: self.offer_id,
            transfer_id,
            file_index: rdp_index,
        });

        let bridge = Arc::clone(&self.bridge);
        let cancel = Box::new(move || {
            if let Ok(mut guard) = bridge.transfers.lock() {
                guard.remove(&transfer_id);
            }
            bridge.send_json(&RemoteClipboardServerMsg::Cancel { transfer_id });
        });
        Ok(virtual_clipboard::VirtualFileStreamHandle {
            rx,
            cancel: Some(cancel),
        })
    }
}

async fn send_ws_or_reserve_chunk(
    socket: &mut WebSocket,
    outgoing_rx: &mut tokio::sync::mpsc::UnboundedReceiver<Message>,
    tx: tokio::sync::mpsc::Sender<virtual_clipboard::StreamChunk>,
    payload: Vec<u8>,
) -> bool {
    match tx.try_send(virtual_clipboard::StreamChunk::Data(payload)) {
        Ok(()) => true,
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => true,
        Err(tokio::sync::mpsc::error::TrySendError::Full(chunk)) => loop {
            tokio::select! {
                biased;
                Some(out) = outgoing_rx.recv() => {
                    if socket.send(out).await.is_err() {
                        return false;
                    }
                }
                permit_res = tx.reserve() => {
                    if let Ok(permit) = permit_res {
                        permit.send(chunk);
                    }
                    return true;
                }
            }
        },
    }
}

async fn clear_staged_clipboard(state: &AppState, new_virtual_sequence: String) {
    *state.active_virtual_sequence.lock().await = Some(new_virtual_sequence);
    let prev_dir = {
        let mut active = state.active_remote_clipboard.lock().await;
        active.take().map(|old| old.dir)
    };
    if let Some(dir) = prev_dir {
        tokio::task::spawn_blocking(move || {
            let _ = std::fs::remove_dir_all(dir);
        });
    }
}

async fn remote_clipboard_channel_upgrade(
    State(state): State<AppState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if validated_origin(&state, &headers).is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.max_message_size(16 * 1024 * 1024)
        .on_upgrade(move |socket| handle_remote_clipboard_channel(socket, state))
}

async fn handle_remote_clipboard_channel(mut socket: WebSocket, state: AppState) {
    let (outgoing_tx, mut outgoing_rx) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let bridge = Arc::new(WsVirtualBridge::new(outgoing_tx));

    let mode = if virtual_clipboard::is_supported() {
        "virtual"
    } else {
        "staged"
    };
    bridge.send_json(&RemoteClipboardServerMsg::Hello { mode });

    loop {
        tokio::select! {
            biased;
            Some(out) = outgoing_rx.recv() => {
                if socket.send(out).await.is_err() {
                    break;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(parsed) = serde_json::from_str::<RemoteClipboardClientMsg>(&text) else {
                            continue;
                        };
                        match parsed {
                            RemoteClipboardClientMsg::Offer { offer_id, files } => {
                                if !virtual_clipboard::is_supported() {
                                    continue;
                                }
                                let mut entries = Vec::with_capacity(files.len());
                                let mut rdp_indices = Vec::with_capacity(files.len());
                                for file in files.into_iter().take(MAX_CLIPBOARD_FILE_ENTRIES) {
                                    let joined = if file.path.trim().is_empty() {
                                        file.name
                                    } else {
                                        format!("{}\\{}", file.path, file.name)
                                    };
                                    let Some(clean_rel) = sanitize_relative_clipboard_path(&joined) else {
                                        continue;
                                    };
                                    let rel_path = clean_rel.to_string_lossy().replace('/', "\\");
                                    entries.push(virtual_clipboard::VirtualClipboardEntry {
                                        rel_path,
                                        size: file.size,
                                        last_modified_ms: file.last_modified,
                                        is_directory: file.is_directory,
                                    });
                                    rdp_indices.push(file.index);
                                }
                                if entries.is_empty() {
                                    continue;
                                }
                                let count = entries.iter().filter(|e| !e.is_directory).count().max(entries.len());
                                bridge.current_offer_id.store(offer_id, Ordering::Release);
                                bridge.fail_all("Daftar file clipboard diperbarui.");
                                let provider: Arc<dyn virtual_clipboard::VirtualFileProvider> = Arc::new(WsOfferProvider {
                                    bridge: Arc::clone(&bridge),
                                    offer_id,
                                    rdp_indices,
                                });
                                match virtual_clipboard::set_virtual_clipboard_files(entries, provider) {
                                    Ok(sequence) => {
                                        clear_staged_clipboard(&state, sequence.clone()).await;
                                        bridge.send_json(&RemoteClipboardServerMsg::Offered {
                                            offer_id,
                                            sequence,
                                            count,
                                        });
                                    }
                                    Err(error) => {
                                        eprintln!("Virtual RDP clipboard error: {error:#}");
                                        bridge.send_json(&RemoteClipboardServerMsg::OfferError {
                                            offer_id,
                                            message: "Gagal menyiapkan clipboard virtual RDP.",
                                        });
                                    }
                                }
                            }
                            RemoteClipboardClientMsg::End { transfer_id } => {
                                let sender = bridge
                                    .transfers
                                    .lock()
                                    .ok()
                                    .and_then(|mut guard| guard.remove(&transfer_id));
                                if let Some(tx) = sender {
                                    let _ = tx.send(virtual_clipboard::StreamChunk::Eof).await;
                                }
                            }
                            RemoteClipboardClientMsg::Error { transfer_id, message } => {
                                let sender = bridge
                                    .transfers
                                    .lock()
                                    .ok()
                                    .and_then(|mut guard| guard.remove(&transfer_id));
                                if let Some(tx) = sender {
                                    let msg = if message.trim().is_empty() {
                                        "Transfer file dari RDP gagal.".to_string()
                                    } else {
                                        message
                                    };
                                    let _ = tx.send(virtual_clipboard::StreamChunk::Error(msg)).await;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        if bytes.len() < 4 {
                            continue;
                        }
                        let transfer_id = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                        let payload = bytes[4..].to_vec();
                        let sender = bridge
                            .transfers
                            .lock()
                            .ok()
                            .and_then(|guard| guard.get(&transfer_id).cloned());
                        if let Some(tx) = sender
                            && !send_ws_or_reserve_chunk(&mut socket, &mut outgoing_rx, tx, payload).await
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if socket.send(Message::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }

    bridge.fail_all("Koneksi RDP terputus.");
}

fn default_loopback() -> String {
    "127.0.0.1".to_string()
}

#[derive(Deserialize)]
struct VncTunnelRequest {
    ssh_host: String,
    ssh_port: u16,
    ssh_username: String,
    ssh_password: String,
    #[serde(default)]
    ssh_fingerprint: String,
    #[serde(default = "default_loopback")]
    vnc_host: String,
    vnc_port: u16,
}

#[derive(Serialize)]
struct VncTunnelResponse {
    token: String,
    ssh_fingerprint: String,
}

async fn sweep_expired_tunnels(state: &AppState) {
    let expired: Vec<PendingTunnel> = {
        let mut tunnels = state.tunnels.lock().await;
        let now = Instant::now();
        let keys: Vec<String> = tunnels
            .iter()
            .filter(|(_, entry)| now.duration_since(entry.created_at) > Duration::from_secs(30))
            .map(|(token, _)| token.clone())
            .collect();
        keys.into_iter()
            .filter_map(|key| tunnels.remove(&key))
            .collect()
    };
    if !expired.is_empty() {
        tokio::spawn(async move {
            for entry in expired {
                let _ = entry
                    .handle
                    .disconnect(russh::Disconnect::ByApplication, "", "en")
                    .await;
            }
        });
    }
}

#[derive(Deserialize)]
struct SshUploadMeta {
    ssh_host: String,
    ssh_port: u16,
    ssh_username: String,
    ssh_password: String,
    #[serde(default)]
    ssh_fingerprint: String,
    file_name: String,
}

#[derive(Serialize)]
struct SshUploadResponse {
    remote_path: String,
    size: usize,
}

fn sanitize_remote_filename(raw: &str) -> Option<String> {
    let base = raw
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let cleaned: String = base
        .chars()
        .filter(|ch| !ch.is_control() && *ch != '\0' && *ch != '/' && *ch != '\\')
        .take(200)
        .collect();
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return None;
    }
    Some(cleaned)
}

fn shell_single_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn parse_ssh_upload_envelope(body: &[u8]) -> Result<(SshUploadMeta, &[u8])> {
    ensure!(body.len() >= 4, "Payload upload tidak lengkap.");
    let meta_len = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
    ensure!(meta_len > 0 && meta_len <= 64 * 1024, "Header upload tidak valid.");
    ensure!(body.len() >= 4 + meta_len, "Payload upload terpotong.");
    let meta: SshUploadMeta =
        serde_json::from_slice(&body[4..4 + meta_len]).context("Metadata upload tidak valid.")?;
    Ok((meta, &body[4 + meta_len..]))
}

pub(crate) async fn open_ssh_client_with_key(
    ssh_host: &str,
    ssh_port: u16,
    ssh_username: &str,
    ssh_password: &str,
    ssh_private_key: &str,
    ssh_fingerprint: &str,
) -> Result<(russh::client::Handle<SshClientHandler>, String)> {
    let private_key_pem = ssh_private_key.trim();
    let decoded_key = if private_key_pem.is_empty() {
        None
    } else {
        let passphrase = (!ssh_password.is_empty()).then_some(ssh_password);
        let key = russh::keys::decode_secret_key(private_key_pem, passphrase).map_err(|error| {
            anyhow::Error::new(error).context(SshTunnelFailure::AuthFailed(
                "Private key SSH tidak valid atau passphrase salah.",
            ))
        })?;
        Some(key)
    };

    let expected = strip_sha256_prefix(ssh_fingerprint);
    let expected_fingerprint = (!expected.is_empty()).then(|| expected.to_string());
    let observed = Arc::new(std::sync::Mutex::new(None));
    let handler = SshClientHandler {
        expected_fingerprint: expected_fingerprint.clone(),
        observed_fingerprint: Arc::clone(&observed),
    };
    let config = Arc::new(russh::client::Config {
        nodelay: true,
        inactivity_timeout: None,
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        ..Default::default()
    });

    let mut handle = match timeout(
        Duration::from_secs(15),
        russh::client::connect(config, (ssh_host, ssh_port), handler),
    )
    .await
    {
        Ok(Ok(handle)) => handle,
        Ok(Err(error)) => {
            if let (Some(exp), Ok(guard)) = (expected_fingerprint.as_deref(), observed.lock())
                && let Some(actual) = guard.as_deref()
                && !fingerprint_matches(exp, actual)
            {
                return Err(anyhow::Error::new(SshTunnelFailure::HostKeyMismatch(
                    "Host key SSH tidak cocok dengan fingerprint yang tersimpan.",
                )));
            }
            return Err(anyhow::Error::new(error).context(SshTunnelFailure::BadGateway(
                "Tidak dapat terhubung ke server SSH. Periksa IP/host dan port SSH.",
            )));
        }
        Err(_) => {
            return Err(anyhow::Error::new(SshTunnelFailure::Timeout(
                "Koneksi ke server SSH timeout dalam 15 detik.",
            )));
        }
    };

    let auth_ok = if let Some(key) = decoded_key {
        let is_rsa = key.algorithm().is_rsa();
        let key_arc = Arc::new(key);
        let rsa_hash = if is_rsa {
            match timeout(Duration::from_secs(2), handle.best_supported_rsa_hash()).await {
                Ok(Ok(Some(Some(alg)))) => Some(alg),
                _ => Some(russh::keys::HashAlg::Sha256),
            }
        } else {
            None
        };
        let pub_auth = timeout(
            Duration::from_secs(15),
            handle.authenticate_publickey(
                ssh_username,
                russh::keys::PrivateKeyWithHashAlg::new(key_arc, rsa_hash),
            ),
        )
        .await;
        match pub_auth {
            Ok(Ok(result)) => Ok(Ok(matches!(result, russh::client::AuthResult::Success))),
            Ok(Err(err)) => Ok(Err(err)),
            Err(elapsed) => Err(elapsed),
        }
    } else {
        timeout(Duration::from_secs(15), async {
            let result = handle
                .authenticate_password(ssh_username, ssh_password)
                .await?;
            if matches!(result, russh::client::AuthResult::Success) {
                return Ok::<bool, russh::Error>(true);
            }
            let mut response = handle
                .authenticate_keyboard_interactive_start(ssh_username, None::<String>)
                .await?;
            for _ in 0..5 {
                match response {
                    russh::client::KeyboardInteractiveAuthResponse::Success => return Ok(true),
                    russh::client::KeyboardInteractiveAuthResponse::Failure { .. } => {
                        return Ok(false);
                    }
                    russh::client::KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                        let answers = prompts
                            .into_iter()
                            .map(|_| ssh_password.to_string())
                            .collect();
                        response = handle
                            .authenticate_keyboard_interactive_respond(answers)
                            .await?;
                    }
                }
            }
            Ok(false)
        })
        .await
    };

    match auth_ok {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
            return Err(anyhow::Error::new(SshTunnelFailure::AuthFailed(
                "Autentikasi SSH gagal. Periksa username, password, atau private key SSH.",
            )));
        }
        Ok(Err(error)) => {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
            return Err(anyhow::Error::new(error).context(SshTunnelFailure::AuthFailed(
                "Autentikasi SSH gagal. Periksa username, password, atau private key SSH.",
            )));
        }
        Err(_) => {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
            return Err(anyhow::Error::new(SshTunnelFailure::Timeout(
                "Autentikasi SSH timeout dalam 15 detik.",
            )));
        }
    }

    let fingerprint = observed
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_default();

    Ok((handle, fingerprint))
}

pub(crate) async fn open_ssh_client(
    ssh_host: &str,
    ssh_port: u16,
    ssh_username: &str,
    ssh_password: &str,
    ssh_fingerprint: &str,
) -> Result<(russh::client::Handle<SshClientHandler>, String)> {
    open_ssh_client_with_key(
        ssh_host,
        ssh_port,
        ssh_username,
        ssh_password,
        "",
        ssh_fingerprint,
    )
    .await
}

async fn open_ssh_vnc_tunnel(
    ssh_host: &str,
    ssh_port: u16,
    ssh_username: &str,
    ssh_password: &str,
    ssh_fingerprint: &str,
    vnc_host: &str,
    vnc_port: u16,
) -> Result<(
    russh::client::Handle<SshClientHandler>,
    russh::Channel<russh::client::Msg>,
    String,
)> {
    let (handle, fingerprint) = open_ssh_client(
        ssh_host,
        ssh_port,
        ssh_username,
        ssh_password,
        ssh_fingerprint,
    )
    .await?;

    let channel = match timeout(
        Duration::from_secs(12),
        handle.channel_open_direct_tcpip(vnc_host, u32::from(vnc_port), "127.0.0.1", 0),
    )
    .await
    {
        Ok(Ok(channel)) => channel,
        Ok(Err(error)) => {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
            return Err(anyhow::Error::new(error).context(SshTunnelFailure::BadGateway(
                "SSH terhubung, tetapi port VNC di server tujuan tidak dapat dibuka. Pastikan layanan VNC aktif di port tersebut.",
            )));
        }
        Err(_) => {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
            return Err(anyhow::Error::new(SshTunnelFailure::Timeout(
                "Membuka port VNC melalui SSH timeout dalam 12 detik.",
            )));
        }
    };

    Ok((handle, channel, fingerprint))
}

async fn upload_file_over_ssh(
    ssh_host: &str,
    ssh_port: u16,
    ssh_username: &str,
    ssh_password: &str,
    ssh_fingerprint: &str,
    safe_name: &str,
    data: &[u8],
) -> Result<String> {
    let (handle, _) = open_ssh_client(
        ssh_host,
        ssh_port,
        ssh_username,
        ssh_password,
        ssh_fingerprint,
    )
    .await?;

    let result = async {
        let mut channel = timeout(Duration::from_secs(12), handle.channel_open_session())
            .await
            .map_err(|_| {
                anyhow::Error::new(SshTunnelFailure::Timeout(
                    "Membuka sesi SSH untuk upload file timeout.",
                ))
            })?
            .map_err(|error| {
                anyhow::Error::new(error).context(SshTunnelFailure::BadGateway(
                    "Gagal membuka channel SSH untuk mengirim file.",
                ))
            })?;

        let quoted = shell_single_quote(safe_name);
        let cmd = format!("mkdir -p \"$HOME/Downloads\" && cat > \"$HOME/Downloads/\"{quoted}");
        channel.exec(true, cmd).await.map_err(|error| {
            anyhow::Error::new(error).context(SshTunnelFailure::BadGateway(
                "Gagal memulai perintah upload file di server SSH.",
            ))
        })?;

        for chunk in data.chunks(64 * 1024) {
            channel.data(chunk).await.map_err(|error| {
                anyhow::Error::new(error).context(SshTunnelFailure::BadGateway(
                    "Pengiriman data file lewat SSH terputus.",
                ))
            })?;
        }
        channel.eof().await.map_err(|error| {
            anyhow::Error::new(error).context(SshTunnelFailure::BadGateway(
                "Gagal menyelesaikan stream upload SSH.",
            ))
        })?;

        let mut exit_status: Option<u32> = None;
        let wait_result = timeout(Duration::from_secs(30), async {
            while let Some(msg) = channel.wait().await {
                if let russh::ChannelMsg::ExitStatus { exit_status: code } = msg {
                    exit_status = Some(code);
                    break;
                }
            }
        })
        .await;

        if wait_result.is_err() {
            return Err(anyhow::Error::new(SshTunnelFailure::Timeout(
                "Menunggu konfirmasi penyimpanan file di VPS timeout.",
            )));
        }
        if exit_status.unwrap_or(1) != 0 {
            return Err(anyhow::Error::new(SshTunnelFailure::BadGateway(
                "Server VPS menolak atau gagal menyimpan file di ~/Downloads.",
            )));
        }

        Ok(format!("~/Downloads/{safe_name}"))
    }
    .await;

    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;

    result
}

async fn ssh_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();

    let (meta, file_bytes) = match parse_ssh_upload_envelope(&body) {
        Ok(parsed) => parsed,
        Err(error) => {
            return with_cors(
                (StatusCode::BAD_REQUEST, format!("{error:#}")).into_response(),
                &origin,
            );
        }
    };

    let Some(ssh_host) = normalize_host(&meta.ssh_host).map(str::to_owned) else {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Host SSH tidak valid.").into_response(),
            &origin,
        );
    };
    let ssh_username = meta.ssh_username.trim();
    if meta.ssh_port == 0 || ssh_username.is_empty() {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Username atau port SSH tidak valid.").into_response(),
            &origin,
        );
    }
    let Some(safe_name) = sanitize_remote_filename(&meta.file_name) else {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Nama file tidak valid.").into_response(),
            &origin,
        );
    };

    let response = match upload_file_over_ssh(
        &ssh_host,
        meta.ssh_port,
        ssh_username,
        &meta.ssh_password,
        &meta.ssh_fingerprint,
        &safe_name,
        file_bytes,
    )
    .await
    {
        Ok(remote_path) => Json(SshUploadResponse {
            remote_path,
            size: file_bytes.len(),
        })
        .into_response(),
        Err(error) => {
            eprintln!("SSH file upload failed for {ssh_host}:{}: {error:#}", meta.ssh_port);
            if let Some(failure) = error.downcast_ref::<SshTunnelFailure>() {
                let (status, message) = failure.status_and_message();
                (status, message).into_response()
            } else {
                (StatusCode::BAD_GATEWAY, "Gagal mengirim file lewat SSH.").into_response()
            }
        }
    };

    with_cors(response, &origin)
}

#[derive(Deserialize)]
struct VncSshClipboardRequest {
    token: String,
    text: String,
    #[serde(default)]
    display: String,
}

#[derive(Serialize)]
struct VncSshClipboardResponse {
    ok: bool,
    method: &'static str,
}

fn is_valid_x11_display(value: &str) -> bool {
    let Some(rest) = value.strip_prefix(':') else {
        return false;
    };
    let mut parts = rest.split('.');
    let Some(display_num) = parts.next() else {
        return false;
    };
    if display_num.is_empty()
        || display_num.len() > 3
        || !display_num.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    match parts.next() {
        None => true,
        Some(screen_num) => {
            !screen_num.is_empty()
                && screen_num.len() <= 2
                && screen_num.bytes().all(|b| b.is_ascii_digit())
                && parts.next().is_none()
        }
    }
}

fn resolve_x11_display(requested: &str, vnc_port: u16) -> Option<String> {
    let trimmed = requested.trim();
    if !trimmed.is_empty() {
        return is_valid_x11_display(trimmed).then(|| trimmed.to_string());
    }
    if (5900..=5999).contains(&vnc_port) {
        return Some(format!(":{}", vnc_port - 5900));
    }
    None
}

fn normalize_unix_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn build_x11_clipboard_command(display: &str) -> String {
    debug_assert!(is_valid_x11_display(display));
    format!(
        "d='{display}'; \
         if [ \"${{LC_ALL:-}}\" = \"C\" ] || [ \"${{LC_ALL:-}}\" = \"POSIX\" ]; then unset LC_ALL; fi; \
         export LANG=\"${{LANG:-C.UTF-8}}\"; \
         export LC_CTYPE=\"C.UTF-8\"; \
         [ -z \"${{XAUTHORITY:-}}\" ] && [ -f \"$HOME/.Xauthority\" ] && export XAUTHORITY=\"$HOME/.Xauthority\"; \
         umask 077; \
         tmp=$(mktemp /tmp/rdpw-clip.XXXXXX) || exit 1; \
         trap 'rm -f \"$tmp\"' EXIT; \
         cat > \"$tmp\" || exit 1; \
         if command -v xclip >/dev/null 2>&1 && DISPLAY=\"$d\" xclip -selection clipboard -i <\"$tmp\" >/dev/null 2>&1; then \
           DISPLAY=\"$d\" xclip -selection primary -i <\"$tmp\" >/dev/null 2>&1 || true; \
           printf 'xclip'; \
         elif command -v xsel >/dev/null 2>&1 && DISPLAY=\"$d\" xsel --clipboard --input <\"$tmp\" >/dev/null 2>&1; then \
           DISPLAY=\"$d\" xsel --primary --input <\"$tmp\" >/dev/null 2>&1 || true; \
           printf 'xsel'; \
         elif command -v wl-copy >/dev/null 2>&1 && wl-copy <\"$tmp\" >/dev/null 2>&1; then \
           printf 'wl-copy'; \
         else \
           printf 'none'; \
         fi"
    )
}

async fn set_x11_clipboard_over_ssh(
    handle: &russh::client::Handle<SshClientHandler>,
    display: &str,
    text: &str,
) -> Result<&'static str> {
    ensure!(is_valid_x11_display(display), "Display X11 tidak valid.");
    let normalized = normalize_unix_newlines(text);
    let mut channel = timeout(Duration::from_secs(5), handle.channel_open_session())
        .await
        .context("Membuka sesi SSH clipboard timeout.")?
        .context("Gagal membuka channel SSH untuk clipboard.")?;

    let cmd = build_x11_clipboard_command(display);
    channel
        .exec(true, cmd)
        .await
        .context("Gagal menjalankan perintah clipboard di server SSH.")?;

    for chunk in normalized.as_bytes().chunks(32 * 1024) {
        channel
            .data(chunk)
            .await
            .context("Pengiriman teks clipboard lewat SSH terputus.")?;
    }
    channel
        .eof()
        .await
        .context("Gagal menutup stream clipboard SSH.")?;

    let mut stdout = Vec::with_capacity(32);
    let mut exit_code: Option<u32> = None;
    let wait_res = timeout(Duration::from_secs(5), async {
        while let Some(msg) = channel.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } => {
                    if stdout.len() < 64 {
                        let remaining = 64 - stdout.len();
                        stdout.extend_from_slice(&data[..data.len().min(remaining)]);
                    }
                }
                russh::ChannelMsg::ExitStatus { exit_status } => {
                    exit_code = Some(exit_status);
                }
                russh::ChannelMsg::Close => break,
                _ => {}
            }
        }
    })
    .await;

    if wait_res.is_err() || exit_code.unwrap_or(0) != 0 {
        return Ok("none");
    }

    let method = match std::str::from_utf8(&stdout).map(str::trim) {
        Ok("xclip") => "xclip",
        Ok("xsel") => "xsel",
        Ok("wl-copy") => "wl-copy",
        _ => "none",
    };
    Ok(method)
}

async fn vnc_ssh_clipboard(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<VncSshClipboardRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();

    if request.token.trim().is_empty()
        || request.text.is_empty()
        || request.text.len() > MAX_CLIPBOARD_TEXT_BYTES
    {
        return with_cors(
            with_no_store(
                Json(VncSshClipboardResponse {
                    ok: false,
                    method: "none",
                })
                .into_response(),
            ),
            &origin,
        );
    }

    let session = state
        .ssh_sessions
        .lock()
        .await
        .get(request.token.trim())
        .cloned();
    let Some(session) = session else {
        return with_cors(
            with_no_store(
                Json(VncSshClipboardResponse {
                    ok: false,
                    method: "none",
                })
                .into_response(),
            ),
            &origin,
        );
    };

    let Some(display) = resolve_x11_display(&request.display, session.vnc_port) else {
        return with_cors(
            with_no_store(
                Json(VncSshClipboardResponse {
                    ok: false,
                    method: "none",
                })
                .into_response(),
            ),
            &origin,
        );
    };

    let method = set_x11_clipboard_over_ssh(&session.handle, &display, &request.text)
        .await
        .unwrap_or("none");

    with_cors(
        with_no_store(
            Json(VncSshClipboardResponse {
                ok: method != "none",
                method,
            })
            .into_response(),
        ),
        &origin,
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VncSshClipboardPullRequest {
    token: String,
    #[serde(default)]
    display: String,
    #[serde(default)]
    last_signature: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VncSshClipboardPullResponse {
    kind: &'static str,
    mode: &'static str,
    count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sequence: Option<String>,
}

fn build_x11_clipboard_files_read_command(display: &str) -> String {
    debug_assert!(is_valid_x11_display(display));
    format!(
        "d='{display}'; \
         if [ \"${{LC_ALL:-}}\" = \"C\" ] || [ \"${{LC_ALL:-}}\" = \"POSIX\" ]; then unset LC_ALL; fi; \
         export LANG=\"${{LANG:-C.UTF-8}}\"; \
         export LC_CTYPE=\"C.UTF-8\"; \
         [ -z \"${{XAUTHORITY:-}}\" ] && [ -f \"$HOME/.Xauthority\" ] && export XAUTHORITY=\"$HOME/.Xauthority\"; \
         if command -v xclip >/dev/null 2>&1; then \
           t=$(DISPLAY=\"$d\" xclip -o -selection clipboard -t TARGETS 2>/dev/null || true); \
           if printf '%s\\n' \"$t\" | grep -qxF 'x-special/gnome-copied-files'; then \
             DISPLAY=\"$d\" xclip -o -selection clipboard -t x-special/gnome-copied-files 2>/dev/null || true; \
           elif printf '%s\\n' \"$t\" | grep -qxF 'text/uri-list'; then \
             DISPLAY=\"$d\" xclip -o -selection clipboard -t text/uri-list 2>/dev/null || true; \
           fi; \
         elif command -v wl-paste >/dev/null 2>&1; then \
           t=$(wl-paste --list-types 2>/dev/null || true); \
           if printf '%s\\n' \"$t\" | grep -qxF 'x-special/gnome-copied-files'; then \
             wl-paste -t x-special/gnome-copied-files 2>/dev/null || true; \
           elif printf '%s\\n' \"$t\" | grep -qxF 'text/uri-list'; then \
             wl-paste -t text/uri-list 2>/dev/null || true; \
           fi; \
         fi"
    )
}

fn split_posix_path(remote_path: &str) -> Option<(&str, &str)> {
    let trimmed = remote_path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rsplit_once('/') {
        Some(("", base)) => Some(("/", base)),
        Some((parent, base)) => Some((parent, base)),
        None => None,
    }
}

async fn run_ssh_exec_capture(
    handle: &russh::client::Handle<SshClientHandler>,
    cmd: &str,
    wait_timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let mut channel = timeout(Duration::from_secs(8), handle.channel_open_session())
        .await
        .context("Membuka sesi SSH timeout.")?
        .context("Gagal membuka channel SSH.")?;
    channel
        .exec(true, cmd)
        .await
        .context("Gagal menjalankan perintah di server SSH.")?;
    let mut out = Vec::new();
    let _ = timeout(wait_timeout, async {
        while let Some(msg) = channel.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } => {
                    if out.len() < max_bytes {
                        let room = max_bytes - out.len();
                        out.extend_from_slice(&data[..data.len().min(room)]);
                    }
                }
                russh::ChannelMsg::Close => break,
                _ => {}
            }
        }
    })
    .await;
    Ok(out)
}

async fn stream_ssh_remote_file(
    handle: &russh::client::Handle<SshClientHandler>,
    remote_path: &str,
    dest_path: &Path,
    remaining_budget: u64,
) -> Result<u64> {
    use std::io::Write;
    let mut channel = timeout(Duration::from_secs(10), handle.channel_open_session())
        .await
        .context("Membuka sesi SSH untuk menyalin file timeout.")?
        .context("Gagal membuka channel SSH untuk menyalin file.")?;
    let cmd = format!("cat -- {}", shell_single_quote(remote_path));
    channel
        .exec(true, cmd)
        .await
        .context("Gagal membaca file remote lewat SSH.")?;

    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = std::fs::File::create(dest_path)?;
    let mut written = 0u64;
    let mut exit_code: Option<u32> = None;

    let res = timeout(Duration::from_secs(120), async {
        while let Some(msg) = channel.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } => {
                    let next = written.saturating_add(data.len() as u64);
                    ensure!(
                        next <= remaining_budget,
                        "Ukuran file dari VNC melebihi batas clipboard (1 GB)."
                    );
                    file.write_all(&data)?;
                    written = next;
                }
                russh::ChannelMsg::ExitStatus { exit_status } => {
                    exit_code = Some(exit_status);
                }
                russh::ChannelMsg::Close => break,
                _ => {}
            }
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("Timeout saat menyalin file dari VNC lewat SSH.")?;
    res?;
    file.flush()?;
    ensure!(
        exit_code.unwrap_or(0) == 0,
        "Gagal membaca file di server VNC."
    );
    Ok(written)
}

struct SshVirtualFileProvider {
    handle: Arc<russh::client::Handle<SshClientHandler>>,
    runtime: tokio::runtime::Handle,
    remote_paths: Vec<Option<String>>,
}

impl virtual_clipboard::VirtualFileProvider for SshVirtualFileProvider {
    fn open_stream(&self, index: usize) -> Result<virtual_clipboard::VirtualFileStreamHandle> {
        let remote_path = self
            .remote_paths
            .get(index)
            .and_then(|p| p.as_ref())
            .cloned()
            .context("File VNC tidak ditemukan.")?;

        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = Arc::clone(&self.handle);

        self.runtime.spawn(async move {
            let open_res = async {
                let channel = timeout(Duration::from_secs(10), handle.channel_open_session())
                    .await
                    .context("Membuka sesi SSH untuk membaca file timeout.")?
                    .context("Gagal membuka channel SSH untuk membaca file.")?;
                let cmd = format!("cat -- {}", shell_single_quote(&remote_path));
                channel
                    .exec(true, cmd)
                    .await
                    .context("Gagal membaca file di server VNC.")?;
                Ok::<_, anyhow::Error>(channel)
            }
            .await;

            let mut channel = match open_res {
                Ok(ch) => ch,
                Err(error) => {
                    let _ = tx
                        .send(virtual_clipboard::StreamChunk::Error(format!("{error:#}")))
                        .await;
                    return;
                }
            };

            let mut exit_code: Option<u32> = None;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut cancel_rx => {
                        let _ = channel.close().await;
                        return;
                    }
                    msg = channel.wait() => {
                        match msg {
                            Some(russh::ChannelMsg::Data { data }) => {
                                if tx
                                    .send(virtual_clipboard::StreamChunk::Data(data.to_vec()))
                                    .await
                                    .is_err()
                                {
                                    let _ = channel.close().await;
                                    return;
                                }
                            }
                            Some(russh::ChannelMsg::ExitStatus { exit_status }) => {
                                exit_code = Some(exit_status);
                            }
                            Some(russh::ChannelMsg::Close) | None => break,
                            _ => {}
                        }
                    }
                }
            }

            if exit_code.unwrap_or(0) == 0 {
                let _ = tx.send(virtual_clipboard::StreamChunk::Eof).await;
            } else {
                let _ = tx
                    .send(virtual_clipboard::StreamChunk::Error(
                        "Gagal membaca isi file dari server VNC.".to_string(),
                    ))
                    .await;
            }
        });

        Ok(virtual_clipboard::VirtualFileStreamHandle {
            rx,
            cancel: Some(Box::new(move || {
                let _ = cancel_tx.send(());
            })),
        })
    }
}

async fn pull_vnc_files_virtual(
    state: &AppState,
    handle: &Arc<russh::client::Handle<SshClientHandler>>,
    remote_paths: &[String],
    signature: String,
) -> Result<VncSshClipboardPullResponse> {
    let mut entries = Vec::new();
    let mut mapped_remote_paths = Vec::new();

    for remote_root in remote_paths {
        if entries.len() >= MAX_CLIPBOARD_FILE_ENTRIES {
            break;
        }
        let Some((parent, base)) = split_posix_path(remote_root) else {
            continue;
        };
        let q_root = shell_single_quote(remote_root);
        let q_parent = shell_single_quote(parent);
        let q_base = shell_single_quote(base);
        let list_cmd = format!(
            "if [ -d {q_root} ]; then cd {q_parent} && find {q_base} -maxdepth {MAX_CLIPBOARD_DIR_DEPTH} \\( \
             -type d -exec sh -c 'for p; do m=$(stat -c %Y -- \"$p\" 2>/dev/null || echo 0); printf \"D\\t0\\t%s\\t%s\\0\" \"$m\" \"$p\"; done' _ '{{}}' + \
             -o -type f -exec sh -c 'for p; do meta=$(stat -c \"%s\\t%Y\" -- \"$p\" 2>/dev/null || printf \"0\\t0\"); printf \"F\\t%s\\t%s\\0\" \"$meta\" \"$p\"; done' _ '{{}}' + \\); \
             elif [ -f {q_root} ]; then meta=$(stat -c \"%s\\t%Y\" -- {q_root} 2>/dev/null || printf \"0\\t0\"); printf 'R\\t%s\\t%s\\0' \"$meta\" {q_base}; fi"
        );
        let listing = run_ssh_exec_capture(
            handle,
            &list_cmd,
            Duration::from_secs(10),
            512 * 1024,
        )
        .await?;

        let parent_prefix = if parent == "/" { "" } else { parent };
        for record in listing.split(|b| *b == 0) {
            if record.is_empty() || entries.len() >= MAX_CLIPBOARD_FILE_ENTRIES {
                continue;
            }
            let line = String::from_utf8_lossy(record);
            let mut parts = line.splitn(4, '\t');
            let (Some(tag), Some(size_s), Some(mtime_s), Some(rel_str)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let Some(clean_rel) = sanitize_relative_clipboard_path(rel_str) else {
                continue;
            };
            let rel_path = clean_rel.to_string_lossy().replace('/', "\\");
            let size = size_s.trim().parse::<u64>().unwrap_or(0);
            let mtime_ms = mtime_s
                .trim()
                .parse::<u64>()
                .unwrap_or(0)
                .saturating_mul(1000);
            match tag {
                "D" => {
                    entries.push(virtual_clipboard::VirtualClipboardEntry {
                        rel_path,
                        size: 0,
                        last_modified_ms: mtime_ms,
                        is_directory: true,
                    });
                    mapped_remote_paths.push(None);
                }
                "R" => {
                    entries.push(virtual_clipboard::VirtualClipboardEntry {
                        rel_path,
                        size,
                        last_modified_ms: mtime_ms,
                        is_directory: false,
                    });
                    mapped_remote_paths.push(Some(remote_root.to_string()));
                }
                "F" => {
                    entries.push(virtual_clipboard::VirtualClipboardEntry {
                        rel_path,
                        size,
                        last_modified_ms: mtime_ms,
                        is_directory: false,
                    });
                    mapped_remote_paths.push(Some(format!("{parent_prefix}/{rel_str}")));
                }
                _ => {}
            }
        }
    }

    if entries.is_empty() {
        return Ok(VncSshClipboardPullResponse {
            kind: "none",
            mode: "virtual",
            count: 0,
            signature: None,
            sequence: None,
        });
    }

    let count = entries
        .iter()
        .filter(|e| !e.is_directory)
        .count()
        .max(entries.len());
    let provider: Arc<dyn virtual_clipboard::VirtualFileProvider> = Arc::new(SshVirtualFileProvider {
        handle: Arc::clone(handle),
        runtime: tokio::runtime::Handle::current(),
        remote_paths: mapped_remote_paths,
    });
    let sequence = virtual_clipboard::set_virtual_clipboard_files(entries, provider)?;
    clear_staged_clipboard(state, sequence.clone()).await;

    Ok(VncSshClipboardPullResponse {
        kind: "files",
        mode: "virtual",
        count,
        signature: Some(signature),
        sequence: Some(sequence),
    })
}

fn build_x11_clipboard_image_targets_command(display: &str) -> String {
    debug_assert!(is_valid_x11_display(display));
    format!(
        "d='{display}'; \
         [ -z \"${{XAUTHORITY:-}}\" ] && [ -f \"$HOME/.Xauthority\" ] && export XAUTHORITY=\"$HOME/.Xauthority\"; \
         if command -v xclip >/dev/null 2>&1; then \
           DISPLAY=\"$d\" xclip -o -selection clipboard -t TARGETS 2>/dev/null || true; \
         elif command -v wl-paste >/dev/null 2>&1; then \
           wl-paste --list-types 2>/dev/null || true; \
         fi"
    )
}

fn build_x11_clipboard_mime_read_command(display: &str, mime: &str) -> String {
    debug_assert!(is_valid_x11_display(display));
    debug_assert!(matches!(mime, "image/png" | "image/bmp"));
    format!(
        "d='{display}'; \
         [ -z \"${{XAUTHORITY:-}}\" ] && [ -f \"$HOME/.Xauthority\" ] && export XAUTHORITY=\"$HOME/.Xauthority\"; \
         if command -v xclip >/dev/null 2>&1; then \
           DISPLAY=\"$d\" xclip -o -selection clipboard -t '{mime}' 2>/dev/null || true; \
         elif command -v wl-paste >/dev/null 2>&1; then \
           wl-paste -t '{mime}' 2>/dev/null || true; \
         fi"
    )
}

async fn pull_vnc_image_over_ssh(
    state: &AppState,
    handle: &Arc<russh::client::Handle<SshClientHandler>>,
    display: &str,
    last_signature: &str,
) -> Result<Option<VncSshClipboardPullResponse>> {
    let raw_targets = run_ssh_exec_capture(
        handle,
        &build_x11_clipboard_image_targets_command(display),
        Duration::from_secs(4),
        64 * 1024,
    )
    .await?;
    let targets_text = String::from_utf8_lossy(&raw_targets);
    let has_png = targets_text.lines().any(|line| line.trim() == "image/png");
    if !has_png {
        return Ok(None);
    }
    let has_bmp = targets_text.lines().any(|line| line.trim() == "image/bmp");

    let png_bytes = run_ssh_exec_capture(
        handle,
        &build_x11_clipboard_mime_read_command(display, "image/png"),
        Duration::from_secs(12),
        MAX_CLIPBOARD_IMAGE_BYTES,
    )
    .await?;
    if !is_valid_png(&png_bytes) {
        return Ok(None);
    }

    let mut hasher = Sha256::new();
    hasher.update(b"img:");
    hasher.update(&png_bytes);
    let signature = format!("img:{:x}", hasher.finalize());
    if last_signature == signature {
        return Ok(Some(VncSshClipboardPullResponse {
            kind: "unchanged",
            mode: "image",
            count: 0,
            signature: Some(signature),
            sequence: None,
        }));
    }

    let bmp_bytes = if cfg!(target_os = "windows") && has_bmp {
        run_ssh_exec_capture(
            handle,
            &build_x11_clipboard_mime_read_command(display, "image/bmp"),
            Duration::from_secs(12),
            MAX_CLIPBOARD_IMAGE_BYTES + 8 * 1024 * 1024,
        )
        .await
        .ok()
        .filter(|b| bmp_to_dib(b).is_some())
    } else {
        None
    };

    let sequence = os_clipboard::write_os_clipboard_image(&png_bytes, bmp_bytes.as_deref())?;
    clear_staged_clipboard(state, sequence.clone()).await;

    Ok(Some(VncSshClipboardPullResponse {
        kind: "image",
        mode: "image",
        count: 1,
        signature: Some(signature),
        sequence: Some(sequence),
    }))
}

async fn pull_vnc_files_over_ssh(
    state: &AppState,
    handle: &Arc<russh::client::Handle<SshClientHandler>>,
    display: &str,
    last_signature: &str,
) -> Result<VncSshClipboardPullResponse> {
    let raw_uris = run_ssh_exec_capture(
        handle,
        &build_x11_clipboard_files_read_command(display),
        Duration::from_secs(5),
        256 * 1024,
    )
    .await?;
    let uri_text = String::from_utf8_lossy(&raw_uris);
    let remote_paths = parse_remote_uri_list(&uri_text);
    if remote_paths.is_empty() {
        if let Some(image_resp) =
            pull_vnc_image_over_ssh(state, handle, display, last_signature).await?
        {
            return Ok(image_resp);
        }
        return Ok(VncSshClipboardPullResponse {
            kind: "none",
            mode: if virtual_clipboard::is_supported() {
                "virtual"
            } else {
                "staged"
            },
            count: 0,
            signature: None,
            sequence: None,
        });
    }

    let mut hasher = Sha256::new();
    for path in &remote_paths {
        hasher.update(path.as_bytes());
        hasher.update(b"\n");
    }
    let signature = format!("{:x}", hasher.finalize());
    if last_signature == signature {
        return Ok(VncSshClipboardPullResponse {
            kind: "unchanged",
            mode: if virtual_clipboard::is_supported() {
                "virtual"
            } else {
                "staged"
            },
            count: 0,
            signature: Some(signature),
            sequence: None,
        });
    }

    if virtual_clipboard::is_supported() {
        return pull_vnc_files_virtual(state, handle, &remote_paths, signature).await;
    }

    sweep_stale_remote_batches(state).await;

    let batch_id = format!(
        "{:016x}{:016x}",
        rand::random::<u64>(),
        rand::random::<u64>()
    );
    let batch_dir = remote_clipboard_staging_root().join(&batch_id);
    std::fs::create_dir_all(&batch_dir)?;

    let stage_result = async {
        let mut total_entries = 0usize;
        let mut total_bytes = 0u64;

        for remote_root in &remote_paths {
            if total_entries >= MAX_CLIPBOARD_FILE_ENTRIES {
                break;
            }
            let Some((parent, base)) = split_posix_path(remote_root) else {
                continue;
            };
            let q_root = shell_single_quote(remote_root);
            let q_parent = shell_single_quote(parent);
            let q_base = shell_single_quote(base);
            let list_cmd = format!(
                "if [ -d {q_root} ]; then cd {q_parent} && find {q_base} -maxdepth {MAX_CLIPBOARD_DIR_DEPTH} \\( -type d -exec printf 'D\\t%s\\0' '{{}}' \\; -o -type f -exec printf 'F\\t%s\\0' '{{}}' \\; \\); elif [ -f {q_root} ]; then printf 'R\\t%s\\0' {q_base}; fi"
            );
            let listing = run_ssh_exec_capture(
                handle,
                &list_cmd,
                Duration::from_secs(10),
                512 * 1024,
            )
            .await?;

            let parent_prefix = if parent == "/" { "" } else { parent };
            for record in listing.split(|b| *b == 0) {
                if record.is_empty() || total_entries >= MAX_CLIPBOARD_FILE_ENTRIES {
                    continue;
                }
                let line = String::from_utf8_lossy(record);
                let Some((tag, rel_str)) = line.split_once('\t') else {
                    continue;
                };
                let Some(safe_rel) = sanitize_relative_clipboard_path(rel_str) else {
                    continue;
                };
                total_entries += 1;
                match tag {
                    "D" => {
                        std::fs::create_dir_all(batch_dir.join(safe_rel))?;
                    }
                    "R" => {
                        let remaining = MAX_REMOTE_CLIPBOARD_BATCH_BYTES.saturating_sub(total_bytes);
                        let written = stream_ssh_remote_file(
                            handle,
                            remote_root,
                            &batch_dir.join(safe_rel),
                            remaining,
                        )
                        .await?;
                        total_bytes = total_bytes.saturating_add(written);
                    }
                    "F" => {
                        let full_remote = format!("{parent_prefix}/{rel_str}");
                        let remaining = MAX_REMOTE_CLIPBOARD_BATCH_BYTES.saturating_sub(total_bytes);
                        let written = stream_ssh_remote_file(
                            handle,
                            &full_remote,
                            &batch_dir.join(safe_rel),
                            remaining,
                        )
                        .await?;
                        total_bytes = total_bytes.saturating_add(written);
                    }
                    _ => {}
                }
            }
        }

        let dir_clone = batch_dir.clone();
        tokio::task::spawn_blocking(move || commit_staged_clipboard_dir(&dir_clone))
            .await
            .context("Task clipboard VNC terhenti.")?
    }
    .await;

    match stage_result {
        Ok((count, sequence)) => {
            let committed = StagedRemoteClipboard {
                dir: batch_dir,
                sequence: Some(sequence.clone()),
                bytes_written: 0,
                created_at: Instant::now(),
            };
            let prev_dir = {
                let mut active = state.active_remote_clipboard.lock().await;
                let prev = active.take().map(|old| old.dir);
                *active = Some(committed);
                prev
            };
            if let Some(old_dir) = prev_dir {
                tokio::task::spawn_blocking(move || {
                    let _ = std::fs::remove_dir_all(old_dir);
                });
            }
            Ok(VncSshClipboardPullResponse {
                kind: "files",
                mode: "staged",
                count,
                signature: Some(signature),
                sequence: Some(sequence),
            })
        }
        Err(error) => {
            let cleanup_dir = batch_dir;
            tokio::task::spawn_blocking(move || {
                let _ = std::fs::remove_dir_all(cleanup_dir);
            });
            Err(error)
        }
    }
}

async fn vnc_ssh_clipboard_pull(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<VncSshClipboardPullRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();

    let empty_resp = || {
        with_cors(
            with_no_store(
                Json(VncSshClipboardPullResponse {
                    kind: "none",
                    mode: if virtual_clipboard::is_supported() {
                        "virtual"
                    } else {
                        "staged"
                    },
                    count: 0,
                    signature: None,
                    sequence: None,
                })
                .into_response(),
            ),
            &origin,
        )
    };

    if request.token.trim().is_empty() {
        return empty_resp();
    }

    let session = state
        .ssh_sessions
        .lock()
        .await
        .get(request.token.trim())
        .cloned();
    let Some(session) = session else {
        return empty_resp();
    };

    let Some(display) = resolve_x11_display(&request.display, session.vnc_port) else {
        return empty_resp();
    };

    match pull_vnc_files_over_ssh(&state, &session.handle, &display, &request.last_signature).await {
        Ok(payload) => with_cors(with_no_store(Json(payload).into_response()), &origin),
        Err(error) => {
            eprintln!("Failed to pull VNC clipboard files over SSH: {error:#}");
            with_cors(
                (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
                &origin,
            )
        }
    }
}

async fn vnc_tunnel(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<VncTunnelRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();

    let Some(ssh_host) = normalize_host(&request.ssh_host).map(str::to_owned) else {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Host atau port SSH tidak valid.").into_response(),
            &origin,
        );
    };
    let Some(vnc_host) = normalize_host(&request.vnc_host).map(str::to_owned) else {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Host tujuan VNC tidak valid.").into_response(),
            &origin,
        );
    };
    let ssh_username = request.ssh_username.trim();
    if request.ssh_port == 0 || request.vnc_port == 0 || ssh_username.is_empty() {
        return with_cors(
            (
                StatusCode::BAD_REQUEST,
                "Username SSH, port SSH, dan port VNC harus diisi dengan benar.",
            )
                .into_response(),
            &origin,
        );
    }

    sweep_expired_tunnels(&state).await;

    let Ok(permit) = state.sessions.clone().try_acquire_owned() else {
        return with_cors(
            (StatusCode::SERVICE_UNAVAILABLE, "Gateway sedang sibuk.").into_response(),
            &origin,
        );
    };

    let (handle, channel, ssh_fingerprint) = match open_ssh_vnc_tunnel(
        &ssh_host,
        request.ssh_port,
        ssh_username,
        &request.ssh_password,
        &request.ssh_fingerprint,
        &vnc_host,
        request.vnc_port,
    )
    .await
    {
        Ok(result) => result,
        Err(error) => {
            eprintln!("VNC SSH tunnel: {error:#}");
            let (status, message) = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<SshTunnelFailure>())
                .map_or(
                    (StatusCode::BAD_GATEWAY, "Gagal membuat SSH tunnel VNC."),
                    SshTunnelFailure::status_and_message,
                );
            return with_cors((status, message).into_response(), &origin);
        }
    };

    let mut random_bytes = [0u8; 24];
    rand::rng().fill_bytes(&mut random_bytes);
    let token: String = random_bytes.iter().map(|b| format!("{b:02x}")).collect();

    {
        let mut tunnels = state.tunnels.lock().await;
        tunnels.insert(
            token.clone(),
            PendingTunnel {
                handle: Arc::new(handle),
                channel,
                vnc_port: request.vnc_port,
                permit,
                created_at: Instant::now(),
            },
        );
    }

    let tunnels = Arc::clone(&state.tunnels);
    let cleanup_token = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let stale = tunnels.lock().await.remove(&cleanup_token);
        if let Some(entry) = stale {
            let _ = entry
                .handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
        }
    });

    with_cors(
        Json(VncTunnelResponse {
            token,
            ssh_fingerprint,
        })
        .into_response(),
        &origin,
    )
}

#[derive(Deserialize)]
struct SshTerminalWsQuery {
    #[serde(default)]
    token: String,
}

async fn ssh_terminal_connect(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ssh_terminal::SshTerminalConnectRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();

    let Some(ssh_host) = normalize_host(&request.host).map(str::to_owned) else {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Host atau port SSH tidak valid.").into_response(),
            &origin,
        );
    };
    let ssh_username = request.username.trim();
    if request.port == 0 || ssh_username.is_empty() {
        return with_cors(
            (
                StatusCode::BAD_REQUEST,
                "Username SSH dan port SSH wajib diisi dengan benar.",
            )
                .into_response(),
            &origin,
        );
    }

    // Sweep expired pending terminal handshakes (> 30s)
    {
        let mut guard = state.ssh_terminals.lock().await;
        let now = Instant::now();
        let expired: Vec<String> = guard
            .iter()
            .filter(|(_, item)| now.duration_since(item.created_at) > Duration::from_secs(30))
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            if let Some(entry) = guard.remove(&key) {
                tokio::spawn(async move {
                    let _ = entry
                        .handle
                        .disconnect(russh::Disconnect::ByApplication, "", "en")
                        .await;
                });
            }
        }
    }

    let Ok(permit) = state.sessions.clone().try_acquire_owned() else {
        return with_cors(
            (StatusCode::SERVICE_UNAVAILABLE, "Gateway sedang sibuk.").into_response(),
            &origin,
        );
    };

    let (handle, channel, fingerprint) = match ssh_terminal::open_terminal_verified(
        &ssh_host,
        request.port,
        ssh_username,
        &request.password,
        &request.private_key,
        &request.fingerprint,
        request.cols,
        request.rows,
    )
    .await
    {
        Ok(res) => res,
        Err(error) => {
            eprintln!("SSH terminal connect failed: {error:#}");
            let (status, message) = ssh_terminal::context_map_ssh_err(&error);
            return with_cors((status, message).into_response(), &origin);
        }
    };

    let mut random_bytes = [0u8; 24];
    rand::rng().fill_bytes(&mut random_bytes);
    let token: String = random_bytes.iter().map(|b| format!("{b:02x}")).collect();

    state.ssh_terminals.lock().await.insert(
        token.clone(),
        ssh_terminal::PendingSshTerminal {
            handle: Arc::new(handle),
            channel,
            permit,
            created_at: Instant::now(),
        },
    );

    let terminals = Arc::clone(&state.ssh_terminals);
    let cleanup_token = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(30)).await;
        if let Some(stale) = terminals.lock().await.remove(&cleanup_token) {
            let _ = stale
                .handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
        }
    });

    with_cors(
        with_no_store(
            Json(ssh_terminal::SshTerminalConnectResponse { token, fingerprint }).into_response(),
        ),
        &origin,
    )
}

async fn ssh_terminal_upgrade(
    State(state): State<AppState>,
    Query(query): Query<SshTerminalWsQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if validated_origin(&state, &headers).is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(pending) = state.ssh_terminals.lock().await.remove(query.token.trim()) else {
        return (
            StatusCode::UNAUTHORIZED,
            "Token terminal SSH tidak valid atau kedaluwarsa.",
        )
            .into_response();
    };
    if pending.created_at.elapsed() > Duration::from_secs(30) {
        tokio::spawn(async move {
            let _ = pending
                .handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
        });
        return (
            StatusCode::UNAUTHORIZED,
            "Token terminal SSH kedaluwarsa.",
        )
            .into_response();
    }
    ws.max_message_size(2 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            let _permit = pending.permit;
            ssh_terminal::relay_ssh_terminal(socket, pending.channel, pending.handle).await;
        })
}

async fn chrome_targets_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<chrome_cdp::ChromeEndpointRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Some(host) = normalize_host(&req.host).map(str::to_string) else {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Host Chrome CDP tidak valid.").into_response(),
            &origin,
        );
    };
    match chrome_cdp::fetch_targets(&state.chrome_pool, &host, req.port, &req.browser).await {
        Ok(data) => with_cors(Json(data).into_response(), &origin),
        // The UI stops retrying on this one, so Chrome does not keep prompting.
        Err(error) if chrome_cdp::needs_user_approval(&error) => with_cors(
            (StatusCode::FORBIDDEN, error.to_string()).into_response(),
            &origin,
        ),
        Err(error) => with_cors(
            (StatusCode::BAD_GATEWAY, error.to_string()).into_response(),
            &origin,
        ),
    }
}

async fn chrome_new_tab_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<chrome_cdp::ChromeNewTabRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Some(host) = normalize_host(&req.host).map(str::to_string) else {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Host Chrome CDP tidak valid.").into_response(),
            &origin,
        );
    };
    match chrome_cdp::open_new_tab(&state.chrome_pool, &host, req.port, &req.url, &req.browser).await {
        Ok(target) => with_cors(Json(target).into_response(), &origin),
        Err(error) => with_cors(
            (StatusCode::BAD_GATEWAY, error.to_string()).into_response(),
            &origin,
        ),
    }
}

async fn chrome_close_tab_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<chrome_cdp::ChromeTargetActionRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Some(host) = normalize_host(&req.host).map(str::to_string) else {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Host Chrome CDP tidak valid.").into_response(),
            &origin,
        );
    };
    match chrome_cdp::close_tab(
        &state.chrome_pool,
        &host,
        req.port,
        &req.target_id,
        &req.browser,
    )
    .await {
        Ok(()) => with_cors(Json(serde_json::json!({ "ok": true })).into_response(), &origin),
        Err(error) => with_cors(
            (StatusCode::BAD_GATEWAY, error.to_string()).into_response(),
            &origin,
        ),
    }
}

async fn chrome_activate_tab_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<chrome_cdp::ChromeTargetActionRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let Some(host) = normalize_host(&req.host).map(str::to_string) else {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Host Chrome CDP tidak valid.").into_response(),
            &origin,
        );
    };
    let result = if let Some(hold_ms) = req.glimpse_ms {
        chrome_cdp::glimpse_tab(
            &state.chrome_pool,
            &host,
            req.port,
            &req.target_id,
            &req.browser,
            std::time::Duration::from_millis(hold_ms),
        )
        .await
    } else {
        chrome_cdp::activate_tab(
            &state.chrome_pool,
            &host,
            req.port,
            &req.target_id,
            &req.browser,
        )
        .await
    };
    match result {
        Ok(()) => with_cors(Json(serde_json::json!({ "ok": true })).into_response(), &origin),
        Err(error) => with_cors(
            (StatusCode::BAD_GATEWAY, error.to_string()).into_response(),
            &origin,
        ),
    }
}

async fn chrome_launch_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<chrome_cdp::ChromeLaunchRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match chrome_cdp::launch_local_chrome(&state.chrome_pool, req.port, &req.url, &req.browser).await {
        Ok(result) => with_cors(Json(result).into_response(), &origin),
        Err(error) => with_cors(
            (StatusCode::BAD_GATEWAY, error.to_string()).into_response(),
            &origin,
        ),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DbSessionIdRequest {
    session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DbPageRequest {
    session_id: String,
    #[serde(default)]
    schema: String,
    table: String,
    #[serde(default)]
    offset: i64,
    #[serde(default = "default_db_page_limit")]
    limit: i64,
}

fn default_db_page_limit() -> i64 {
    50
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DbQueryRequest {
    session_id: String,
    sql: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DbApplyRequest {
    session_id: String,
    #[serde(default)]
    schema: String,
    table: String,
    #[serde(default)]
    edits: Vec<db_client::StagedEdit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DbUseSchemaRequest {
    session_id: String,
    schema: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DbTransactionRequest {
    session_id: String,
    action: db_client::TransactionAction,
}

async fn db_cancel_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DbSessionIdRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let response = match state.db_sessions.cancel(&req.session_id).await {
        Ok(()) => Json(serde_json::json!({ "ok": true })).into_response(),
        Err(error) => (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
    };
    with_cors(response, &origin)
}

async fn db_transaction_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DbTransactionRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let response = match state.db_sessions.transaction(&req.session_id, req.action).await {
        Ok(manual) => Json(serde_json::json!({ "manualCommit": manual })).into_response(),
        Err(error) => (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
    };
    with_cors(response, &origin)
}

async fn db_test_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<db_client::DbConnectRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match state.db_sessions.test_connection(&req).await {
        Ok(res) => with_cors(Json(res).into_response(), &origin),
        Err(error) => with_cors(
            (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
            &origin,
        ),
    }
}

async fn db_connect_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<db_client::DbConnectRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match state.db_sessions.connect(&req).await {
        Ok(snap) => with_cors(Json(snap).into_response(), &origin),
        Err(error) => with_cors(
            (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
            &origin,
        ),
    }
}

async fn db_disconnect_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DbSessionIdRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    state.db_sessions.disconnect(&req.session_id).await;
    with_cors(Json(serde_json::json!({ "ok": true })).into_response(), &origin)
}

async fn db_tables_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DbSessionIdRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match state.db_sessions.list_tables(&req.session_id).await {
        Ok(snap) => with_cors(Json(snap).into_response(), &origin),
        Err(error) => with_cors(
            (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
            &origin,
        ),
    }
}

async fn db_use_schema_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DbUseSchemaRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match state.db_sessions.use_schema(&req.session_id, &req.schema).await {
        Ok(active_schema) => with_cors(
            Json(serde_json::json!({ "activeSchema": active_schema })).into_response(),
            &origin,
        ),
        Err(error) => with_cors(
            (StatusCode::BAD_REQUEST, format!("{error:#}")).into_response(),
            &origin,
        ),
    }
}

async fn db_page_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DbPageRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match state
        .db_sessions
        .fetch_page(&req.session_id, &req.schema, &req.table, req.offset, req.limit)
        .await
    {
        Ok(result) => with_cors(Json(result).into_response(), &origin),
        Err(error) => with_cors(
            (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
            &origin,
        ),
    }
}

async fn db_query_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DbQueryRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match state.db_sessions.run_query(&req.session_id, &req.sql).await {
        Ok(result) => with_cors(Json(result).into_response(), &origin),
        Err(error) => with_cors(
            (StatusCode::BAD_REQUEST, format!("{error:#}")).into_response(),
            &origin,
        ),
    }
}

async fn db_apply_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<DbApplyRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match state
        .db_sessions
        .apply_edits(&req.session_id, &req.schema, &req.table, req.edits)
        .await
    {
        Ok(affected) => with_cors(
            Json(serde_json::json!({ "affected": affected })).into_response(),
            &origin,
        ),
        Err(error) => with_cors(
            (StatusCode::BAD_REQUEST, format!("{error:#}")).into_response(),
            &origin,
        ),
    }
}

async fn chrome_ws_upgrade(
    State(state): State<AppState>,
    Query(query): Query<chrome_cdp::ChromeWsQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if validated_origin(&state, &headers).is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(host) = normalize_host(&query.host).map(str::to_string) else {
        return (StatusCode::BAD_REQUEST, "Host Chrome CDP tidak valid.").into_response();
    };
    if query.port == 0 {
        return (StatusCode::BAD_REQUEST, "Port Chrome CDP tidak valid.").into_response();
    }
    let target_id = match chrome_cdp::validate_target_id(&query.target_id) {
        Ok(id) => id,
        Err(error) => return (StatusCode::BAD_REQUEST, error.to_string()).into_response(),
    };
    let Ok(permit) = Arc::clone(&state.sessions).try_acquire_owned() else {
        return (StatusCode::TOO_MANY_REQUESTS, "Terlalu banyak sesi aktif.").into_response();
    };
    let pool = Arc::clone(&state.chrome_pool);
    let browser = query.browser.clone();
    ws.max_message_size(32 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            chrome_cdp::relay_cdp_websocket(pool, socket, host, query.port, target_id, browser)
                .await;
        })
}

async fn app_windows_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let origin = match validated_read_origin(&state, &headers) {
        Ok(origin) => origin.map(str::to_owned),
        Err(status) => return status.into_response(),
    };
    let resp = tokio::task::spawn_blocking(app_window::list_windows)
        .await
        .unwrap_or_else(|err| app_window::AppWindowsResponse {
            supported: false,
            windows: Vec::new(),
            message: Some(err.to_string()),
        });
    let response = Json(resp).into_response();
    match origin {
        Some(origin) => with_cors(response, &origin),
        None => response,
    }
}

async fn app_restore_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<app_window::AppRestoreRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    match app_window::restore_window(&req.hwnd) {
        Ok(()) => with_cors(Json(serde_json::json!({ "ok": true })).into_response(), &origin),
        Err(err) => with_cors(
            (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
            &origin,
        ),
    }
}

async fn app_restart_cdp_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<app_window::AppRestartCdpRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers).map(str::to_string) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let hwnd = req.hwnd;
    let port = req.port;
    let result = tokio::task::spawn_blocking(move || app_window::restart_electron_with_cdp(&hwnd, port))
        .await
        .map_err(|err| anyhow::anyhow!(err.to_string()))
        .and_then(|inner| inner);
    match result {
        Ok(res) => with_cors(Json(res).into_response(), &origin),
        Err(err) => with_cors(
            (StatusCode::BAD_REQUEST, err.to_string()).into_response(),
            &origin,
        ),
    }
}

async fn app_ws_upgrade(
    State(state): State<AppState>,
    Query(query): Query<app_window::AppWsQuery>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if validated_origin(&state, &headers).is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Err(err) = app_window::parse_hwnd(&query.hwnd) {
        return (StatusCode::BAD_REQUEST, err.to_string()).into_response();
    }
    let Ok(permit) = Arc::clone(&state.sessions).try_acquire_owned() else {
        return (StatusCode::TOO_MANY_REQUESTS, "Terlalu banyak sesi aktif.").into_response();
    };
    let hwnd = query.hwnd;
    let mode = query.mode;
    let fps = query.fps;
    ws.max_message_size(16 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            app_window::relay_window_session(socket, hwnd, mode, fps).await;
        })
}

#[derive(Deserialize)]
struct TokenOnlyRequest {
    token: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FilePathRequest {
    token: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    download_dir: String,
    #[serde(default)]
    transfer_id: String,
    #[serde(default)]
    resume: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DiscardDownloadRequest {
    transfer_id: String,
    #[serde(default)]
    download_dir: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PickDownloadDirRequest {
    #[serde(default)]
    initial_dir: String,
}

#[derive(Deserialize)]
struct RevealPathRequest {
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileMkdirRequest {
    token: String,
    #[serde(default)]
    path: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileRenameRequest {
    token: String,
    from: String,
    new_name: String,
    #[serde(default)]
    is_dir: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileDeleteRequest {
    token: String,
    path: String,
    #[serde(default)]
    is_dir: bool,
}

async fn get_file_session(
    state: &AppState,
    token: &str,
) -> Option<(
    Arc<Mutex<remote_files::FileSessionBackend>>,
    Arc<remote_files::DownloadProgress>,
)> {
    let mut guard = state.file_sessions.lock().await;
    let entry = guard.get_mut(token.trim())?;
    entry.last_used = Instant::now();
    Some((
        Arc::clone(&entry.backend),
        Arc::clone(&entry.download_progress),
    ))
}

async fn get_file_backend(
    state: &AppState,
    token: &str,
) -> Option<Arc<Mutex<remote_files::FileSessionBackend>>> {
    get_file_session(state, token)
        .await
        .map(|(backend, _)| backend)
}

async fn files_connect(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<remote_files::FileConnectRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();

    remote_files::sweep_stale_file_sessions(&state.file_sessions).await;

    let Ok(permit) = state.file_permits.clone().try_acquire_owned() else {
        return with_cors(
            (StatusCode::SERVICE_UNAVAILABLE, "Terlalu banyak sesi file manager aktif.").into_response(),
            &origin,
        );
    };

    let (backend, protocol, root_path, fingerprint) =
        match remote_files::FileSessionBackend::connect(request).await {
            Ok(res) => res,
            Err(error) => {
                let (status, msg) = remote_files::map_connect_error(&error);
                return with_cors((status, msg).into_response(), &origin);
            }
        };

    let mut random_bytes = [0u8; 24];
    rand::rng().fill_bytes(&mut random_bytes);
    let token: String = random_bytes.iter().map(|b| format!("{b:02x}")).collect();

    state.file_sessions.lock().await.insert(
        token.clone(),
        remote_files::ActiveFileSession {
            backend: Arc::new(Mutex::new(backend)),
            download_progress: Arc::new(remote_files::DownloadProgress::default()),
            last_used: Instant::now(),
            _permit: permit,
        },
    );

    with_cors(
        with_no_store(
            Json(remote_files::FileConnectResponse {
                token,
                protocol,
                root_path,
                fingerprint,
            })
            .into_response(),
        ),
        &origin,
    )
}

async fn files_disconnect(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<TokenOnlyRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    if let Some(session) = state.file_sessions.lock().await.remove(request.token.trim()) {
        tokio::spawn(async move {
            if let Ok(inner) = Arc::try_unwrap(session.backend) {
                inner.into_inner().close().await;
            }
        });
    }
    with_cors(with_no_store(StatusCode::NO_CONTENT.into_response()), &origin)
}

async fn files_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<FilePathRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let Some(backend) = get_file_backend(&state, &request.token).await else {
        return with_cors(
            (StatusCode::UNAUTHORIZED, "Sesi file manager berakhir. Hubungkan ulang.").into_response(),
            &origin,
        );
    };
    let mut guard = backend.lock().await;
    let resp = match guard.list(&request.path).await {
        Ok(list) => with_no_store(Json(list).into_response()),
        Err(error) => (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
    };
    with_cors(resp, &origin)
}

struct ResetDownloadProgress(Arc<remote_files::DownloadProgress>);

impl Drop for ResetDownloadProgress {
    fn drop(&mut self) {
        self.0.finish();
    }
}

async fn files_progress(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<TokenOnlyRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let Some((_, progress)) = get_file_session(&state, &request.token).await else {
        return with_cors(
            (StatusCode::UNAUTHORIZED, "Sesi file manager berakhir. Hubungkan ulang.").into_response(),
            &origin,
        );
    };
    with_cors(
        with_no_store(Json(progress.snapshot()).into_response()),
        &origin,
    )
}

async fn files_default_download_dir(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let default_dir = remote_files::default_downloads_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let can_pick_dir = !cfg!(target_os = "android");
    with_cors(
        with_no_store(
            Json(serde_json::json!({
                "defaultDir": default_dir,
                "canPickDir": can_pick_dir,
            }))
            .into_response(),
        ),
        &origin,
    )
}

async fn pick_folder_blocking(initial_dir: String) -> Result<Option<String>, String> {
    #[cfg(target_os = "windows")]
    {
        return tokio::task::spawn_blocking(move || win_folder_picker::pick_folder(&initial_dir))
            .await
            .map_err(|e| format!("Gagal membuka dialog folder: {e}"))?;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = initial_dir;
        let output = tokio::task::spawn_blocking(|| {
            std::process::Command::new("osascript")
                .args([
                    "-e",
                    "POSIX path of (choose folder with prompt \"Pilih folder tujuan unduhan ShellCrab\")",
                ])
                .output()
        })
        .await
        .map_err(|e| format!("Gagal membuka dialog folder: {e}"))?
        .map_err(|e| format!("Gagal menjalankan dialog folder: {e}"))?;
        if !output.status.success() {
            return Ok(None);
        }
        let chosen = String::from_utf8_lossy(&output.stdout)
            .trim()
            .trim_end_matches('/')
            .to_string();
        return Ok((!chosen.is_empty()).then_some(if chosen.is_empty() { "/".to_string() } else { chosen }));
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    {
        let output = tokio::task::spawn_blocking(move || {
            let mut cmd = std::process::Command::new("zenity");
            cmd.args([
                "--file-selection",
                "--directory",
                "--title=Pilih folder tujuan unduhan ShellCrab",
            ]);
            if !initial_dir.trim().is_empty() {
                cmd.arg(format!("--filename={}/", initial_dir.trim().trim_end_matches('/')));
            }
            match cmd.output() {
                Ok(out) => Ok(out),
                Err(_) => std::process::Command::new("kdialog")
                    .args(["--getexistingdirectory", if initial_dir.trim().is_empty() { "." } else { initial_dir.trim() }])
                    .output(),
            }
        })
        .await
        .map_err(|e| format!("Gagal membuka dialog folder: {e}"))?
        .map_err(|e| format!("Tidak ditemukan pemilih folder native (zenity/kdialog): {e}"))?;
        if !output.status.success() {
            return Ok(None);
        }
        let chosen = String::from_utf8_lossy(&output.stdout).trim().to_string();
        return Ok((!chosen.is_empty()).then_some(chosen));
    }
    #[cfg(target_os = "android")]
    {
        let _ = initial_dir;
        Err("Pemilih folder PC tidak tersedia di Android.".to_string())
    }
}

async fn files_pick_download_dir(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<PickDownloadDirRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let resp = match pick_folder_blocking(request.initial_dir).await {
        Ok(Some(path)) => with_no_store(
            Json(serde_json::json!({ "path": path, "cancelled": false })).into_response(),
        ),
        Ok(None) => with_no_store(
            Json(serde_json::json!({ "path": null, "cancelled": true })).into_response(),
        ),
        Err(msg) => (StatusCode::BAD_REQUEST, msg).into_response(),
    };
    with_cors(resp, &origin)
}

async fn files_reveal_path(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<RevealPathRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let raw = request.path.trim();
    if raw.is_empty() {
        return with_cors((StatusCode::BAD_REQUEST, "Path tidak valid.").into_response(), &origin);
    }
    let path = PathBuf::from(raw);
    if !path.exists() {
        return with_cors((StatusCode::NOT_FOUND, "File atau folder tidak ditemukan.").into_response(), &origin);
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("explorer.exe")
            .arg(if path.is_file() {
                format!("/select,{}", path.display())
            } else {
                path.display().to_string()
            })
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("open");
        if path.is_file() {
            cmd.arg("-R");
        }
        let _ = cmd.arg(&path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    {
        let target = if path.is_file() {
            path.parent().unwrap_or(&path)
        } else {
            path.as_path()
        };
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
    with_cors(with_no_store(StatusCode::NO_CONTENT.into_response()), &origin)
}

async fn files_discard_download(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<DiscardDownloadRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let trimmed_dir = request.download_dir.trim();
    let save_dir = (!trimmed_dir.is_empty()).then(|| PathBuf::from(trimmed_dir));
    if let Some(part_path) = remote_files::resolve_download_part_path(save_dir.as_deref(), &request.transfer_id) {
        let _ = tokio::fs::remove_file(part_path).await;
    }
    with_cors(with_no_store(StatusCode::NO_CONTENT.into_response()), &origin)
}

async fn files_download(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<FilePathRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let Some((backend, progress)) = get_file_session(&state, &request.token).await else {
        return with_cors(
            (StatusCode::UNAUTHORIZED, "Sesi file manager berakhir. Hubungkan ulang.").into_response(),
            &origin,
        );
    };
    let file_name = sanitize_remote_filename(&request.path).unwrap_or_else(|| "download.bin".into());
    let target_dir = request.download_dir.trim();
    let save_dir = if target_dir.is_empty() {
        None
    } else {
        let path = PathBuf::from(target_dir);
        if !path.is_dir() {
            return with_cors(
                (
                    StatusCode::BAD_REQUEST,
                    format!("Folder tujuan unduhan tidak ditemukan: {target_dir}"),
                )
                    .into_response(),
                &origin,
            );
        }
        Some(path)
    };

    remote_files::sweep_stale_partial_transfers().await;
    let part_path = remote_files::resolve_download_part_path(save_dir.as_deref(), &request.transfer_id);
    if !request.resume
        && let Some(part) = &part_path
    {
        let _ = tokio::fs::remove_file(part).await;
    }
    let existing_len = match (&part_path, request.resume) {
        (Some(part), true) => tokio::fs::metadata(part).await.map(|m| m.len()).unwrap_or(0),
        _ => 0,
    };

    let max_part_bytes = if save_dir.is_some() {
        remote_files::MAX_DISK_DOWNLOAD_BYTES
    } else {
        remote_files::MAX_FILE_DOWNLOAD_BYTES as u64
    };
    let mut sink = match &part_path {
        Some(part) => match remote_files::DownloadSink::open_part(
            part,
            existing_len,
            max_part_bytes,
        )
        .await
        {
            Ok(sink) => sink,
            Err(error) => {
                return with_cors(
                    (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
                    &origin,
                );
            }
        },
        None => remote_files::DownloadSink::memory(remote_files::MAX_FILE_DOWNLOAD_BYTES),
    };

    let mut guard = backend.lock().await;
    progress.start_at(existing_len, request.size);
    let _reset = ResetDownloadProgress(Arc::clone(&progress));

    let download_result = guard
        .download_into_sink(&request.path, existing_len, Some(&progress), &mut sink)
        .await;
    drop(guard);

    let resp = match download_result {
        Ok(()) => {
            if let Some(part) = part_path {
                drop(sink);
                if let Some(dir) = save_dir {
                    let target_path = remote_files::resolve_unique_save_path(&dir, &file_name);
                    let total_written = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
                    let moved = match tokio::fs::rename(&part, &target_path).await {
                        Ok(()) => Ok(()),
                        Err(_) => {
                            let res = tokio::fs::copy(&part, &target_path).await.map(|_| ());
                            let _ = tokio::fs::remove_file(&part).await;
                            res
                        }
                    };
                    match moved {
                        Ok(()) => {
                            let saved_name = target_path
                                .file_name()
                                .and_then(|s| s.to_str())
                                .unwrap_or(&file_name)
                                .to_string();
                            with_no_store(
                                Json(serde_json::json!({
                                    "saved": true,
                                    "path": target_path.to_string_lossy().to_string(),
                                    "fileName": saved_name,
                                    "size": total_written,
                                }))
                                .into_response(),
                            )
                        }
                        Err(error) => (
                            StatusCode::BAD_GATEWAY,
                            format!("Gagal memindahkan file ke {}: {error}", target_path.display()),
                        )
                            .into_response(),
                    }
                } else {
                    match tokio::fs::read(&part).await {
                        Ok(bytes) => {
                            let _ = tokio::fs::remove_file(&part).await;
                            let mut res = (StatusCode::OK, bytes).into_response();
                            res.headers_mut().insert(
                                header::CONTENT_TYPE,
                                HeaderValue::from_static("application/octet-stream"),
                            );
                            let safe_disp = file_name.replace('"', "_");
                            if let Ok(val) =
                                HeaderValue::from_str(&format!("attachment; filename=\"{safe_disp}\""))
                            {
                                res.headers_mut().insert(header::CONTENT_DISPOSITION, val);
                            }
                            with_no_store(res)
                        }
                        Err(error) => (
                            StatusCode::BAD_GATEWAY,
                            format!("Gagal membaca file unduhan sementara: {error}"),
                        )
                            .into_response(),
                    }
                }
            } else {
                let bytes = match sink {
                    remote_files::DownloadSink::Memory { data, .. } => data,
                    remote_files::DownloadSink::PartFile { .. } => Vec::new(),
                };
                let mut res = (StatusCode::OK, bytes).into_response();
                res.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/octet-stream"),
                );
                let safe_disp = file_name.replace('"', "_");
                if let Ok(val) =
                    HeaderValue::from_str(&format!("attachment; filename=\"{safe_disp}\""))
                {
                    res.headers_mut().insert(header::CONTENT_DISPOSITION, val);
                }
                with_no_store(res)
            }
        }
        Err(error) => {
            let loaded = sink.written_bytes();
            drop(sink);
            if part_path.is_some() {
                (
                    StatusCode::BAD_GATEWAY,
                    with_no_store(
                        Json(serde_json::json!({
                            "message": format!("{error:#}"),
                            "loadedBytes": loaded,
                            "resumable": true,
                        }))
                        .into_response(),
                    ),
                )
                    .into_response()
            } else {
                (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response()
            }
        }
    };
    with_cors(resp, &origin)
}

async fn files_upload(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let (meta, file_bytes) = match remote_files::parse_file_upload_envelope(&body) {
        Ok(parsed) => parsed,
        Err(error) => {
            return with_cors((StatusCode::BAD_REQUEST, format!("{error:#}")).into_response(), &origin);
        }
    };
    let Some(safe_name) = sanitize_remote_filename(&meta.file_name) else {
        return with_cors((StatusCode::BAD_REQUEST, "Nama file tidak valid.").into_response(), &origin);
    };
    let Some((backend, progress)) = get_file_session(&state, &meta.token).await else {
        return with_cors(
            (StatusCode::UNAUTHORIZED, "Sesi file manager berakhir. Hubungkan ulang.").into_response(),
            &origin,
        );
    };
    let mut guard = backend.lock().await;
    progress.start(file_bytes.len() as u64);
    let _reset = ResetDownloadProgress(Arc::clone(&progress));
    let resp = match guard
        .upload_with_resume(&meta.path, &safe_name, file_bytes, meta.resume, Some(&progress))
        .await
    {
        Ok(remote_path) => with_no_store(
            Json(serde_json::json!({ "ok": true, "path": remote_path, "size": file_bytes.len() }))
                .into_response(),
        ),
        Err(error) => {
            let loaded = progress.snapshot().loaded_bytes;
            (
                StatusCode::BAD_GATEWAY,
                with_no_store(
                    Json(serde_json::json!({
                        "message": format!("{error:#}"),
                        "loadedBytes": loaded,
                        "resumable": true,
                    }))
                    .into_response(),
                ),
            )
                .into_response()
        }
    };
    with_cors(resp, &origin)
}

async fn files_mkdir(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<FileMkdirRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let Some(backend) = get_file_backend(&state, &request.token).await else {
        return with_cors(
            (StatusCode::UNAUTHORIZED, "Sesi file manager berakhir. Hubungkan ulang.").into_response(),
            &origin,
        );
    };
    let mut guard = backend.lock().await;
    let resp = match guard.mkdir(&request.path, &request.name).await {
        Ok(created) => with_no_store(Json(serde_json::json!({ "ok": true, "path": created })).into_response()),
        Err(error) => (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
    };
    with_cors(resp, &origin)
}

async fn files_rename(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<FileRenameRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let Some(backend) = get_file_backend(&state, &request.token).await else {
        return with_cors(
            (StatusCode::UNAUTHORIZED, "Sesi file manager berakhir. Hubungkan ulang.").into_response(),
            &origin,
        );
    };
    let mut guard = backend.lock().await;
    let resp = match guard.rename(&request.from, &request.new_name, request.is_dir).await {
        Ok(target) => with_no_store(Json(serde_json::json!({ "ok": true, "path": target })).into_response()),
        Err(error) => (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
    };
    with_cors(resp, &origin)
}

async fn files_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<FileDeleteRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let Some(backend) = get_file_backend(&state, &request.token).await else {
        return with_cors(
            (StatusCode::UNAUTHORIZED, "Sesi file manager berakhir. Hubungkan ulang.").into_response(),
            &origin,
        );
    };
    let mut guard = backend.lock().await;
    let resp = match guard.delete(&request.path, request.is_dir).await {
        Ok(()) => with_no_store(Json(serde_json::json!({ "ok": true })).into_response()),
        Err(error) => (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
    };
    with_cors(resp, &origin)
}

#[derive(Deserialize)]
struct FingerprintRequest {
    host: String,
    port: u16,
}

#[derive(Serialize)]
struct FingerprintResponse {
    sha256: String,
}

async fn fingerprint(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<FingerprintRequest>,
) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = origin.to_owned();
    let Some(host) = normalize_host(&request.host) else {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Host atau port RDP tidak valid.").into_response(),
            &origin,
        );
    };
    if request.port == 0 {
        return with_cors(
            (StatusCode::BAD_REQUEST, "Host atau port RDP tidak valid.").into_response(),
            &origin,
        );
    }
    let Ok(_permit) = state.sessions.try_acquire_owned() else {
        return with_cors(
            (StatusCode::SERVICE_UNAVAILABLE, "Gateway sedang sibuk.").into_response(),
            &origin,
        );
    };
    // Request TLS, CredSSP and CredSSP Extended. Stop before RDP authentication.
    const X224_REQUEST: [u8; 19] = [
        3, 0, 0, 19, 14, 0xe0, 0, 0, 0, 0, 0, 1, 0, 8, 0, 0x0b, 0, 0, 0,
    ];
    let response = match timeout(
        Duration::from_secs(12),
        connect_tls(host, request.port, &X224_REQUEST, true),
    )
    .await
    {
        Ok(Ok(target)) => Json(FingerprintResponse {
            sha256: format!("{:x}", Sha256::digest(&target.certificate)),
        })
        .into_response(),
        Ok(Err(error)) => {
            eprintln!("RDP fingerprint: {error:#}");
            (
                StatusCode::BAD_GATEWAY,
                "Sertifikat RDP gagal dibaca. Periksa host, port, dan pengaturan TLS RDP.",
            )
                .into_response()
        }
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            "Host RDP tidak merespons dalam 12 detik.",
        )
            .into_response(),
    };
    with_cors(response, &origin)
}

async fn upgrade(
    State(state): State<AppState>,
    Query(options): Query<GatewayOptions>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if validated_origin(&state, &headers).is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    let pin = options
        .fingerprint
        .to_ascii_lowercase()
        .replace([':', ' '], "");
    if !pin.is_empty() && (pin.len() != 64 || !pin.bytes().all(|b| b.is_ascii_hexdigit())) {
        return (StatusCode::BAD_REQUEST, "Invalid SHA-256 fingerprint").into_response();
    }
    let Ok(permit) = state.sessions.try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.max_message_size(4 * 1024 * 1024)
        .on_upgrade(move |mut socket| async move {
            let _permit = permit;
            if let Err(error) = relay(&mut socket, &pin).await {
                eprintln!("RDP: {error:#}");
                let mut reply = error
                    .downcast_ref::<NegotiationRejected>()
                    .and_then(|failure| {
                        RDCleanPathPdu::new_negotiation_error(failure.0.clone()).ok()
                    })
                    .unwrap_or_else(RDCleanPathPdu::new_general_error);
                if let (Some(failure), Some(details)) =
                    (error.downcast_ref::<GatewayError>(), &mut reply.error)
                {
                    details.error_code = failure.0;
                }
                if let Ok(bytes) = reply.to_der() {
                    let _ = socket.send(Message::Binary(bytes.into())).await;
                }
            }
        })
}

async fn vnc_upgrade(
    State(state): State<AppState>,
    Query(options): Query<VncOptions>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if validated_origin(&state, &headers).is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }

    if !options.token.is_empty() {
        let pending = state.tunnels.lock().await.remove(&options.token);
        let Some(pending) = pending else {
            return (
                StatusCode::UNAUTHORIZED,
                "Token SSH tunnel tidak valid atau kedaluwarsa.",
            )
                .into_response();
        };
        if pending.created_at.elapsed() > Duration::from_secs(30) {
            tokio::spawn(async move {
                let _ = pending
                    .handle
                    .disconnect(russh::Disconnect::ByApplication, "", "en")
                    .await;
            });
            return (
                StatusCode::UNAUTHORIZED,
                "Token SSH tunnel tidak valid atau kedaluwarsa.",
            )
                .into_response();
        }
        let session_token = options.token.clone();
        let ssh_sessions = Arc::clone(&state.ssh_sessions);

        return ws
            .protocols(["binary"])
            .max_message_size(4 * 1024 * 1024)
            .on_upgrade(move |mut socket| async move {
                let _permit = pending.permit;
                ssh_sessions.lock().await.insert(
                    session_token.clone(),
                    ActiveSshSession {
                        handle: Arc::clone(&pending.handle),
                        vnc_port: pending.vnc_port,
                    },
                );
                if let Err(error) = relay_stream(&mut socket, pending.channel.into_stream()).await {
                    eprintln!("VNC SSH: {error:#}");
                    let reason: String = error.to_string().chars().take(120).collect();
                    let _ = socket
                        .send(Message::Close(Some(CloseFrame {
                            code: 1011,
                            reason: reason.into(),
                        })))
                        .await;
                }
                ssh_sessions.lock().await.remove(&session_token);
                let _ = pending
                    .handle
                    .disconnect(russh::Disconnect::ByApplication, "", "en")
                    .await;
            });
    }

    let Some(host) = normalize_host(&options.host).map(str::to_owned) else {
        return (StatusCode::BAD_REQUEST, "Host atau port VNC tidak valid.").into_response();
    };
    if options.port == 0 {
        return (StatusCode::BAD_REQUEST, "Host atau port VNC tidak valid.").into_response();
    }
    let Ok(permit) = state.sessions.clone().try_acquire_owned() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.protocols(["binary"])
        .max_message_size(4 * 1024 * 1024)
        .on_upgrade(move |mut socket| async move {
            let _permit = permit;
            if let Err(error) = relay_vnc(&mut socket, &host, options.port).await {
                eprintln!("VNC ({host}:{}): {error:#}", options.port);
                let reason: String = error.to_string().chars().take(120).collect();
                let _ = socket
                    .send(Message::Close(Some(CloseFrame {
                        code: 1011,
                        reason: reason.into(),
                    })))
                    .await;
            }
        })
}

async fn relay_vnc(socket: &mut WebSocket, host: &str, port: u16) -> Result<()> {
    let stream = timeout(Duration::from_secs(12), TcpStream::connect((host, port)))
        .await
        .context("VNC host timed out")?
        .context("Cannot reach VNC host")?;
    stream.set_nodelay(true)?;
    relay_stream(socket, stream).await
}

async fn relay_stream<S>(socket: &mut WebSocket, mut stream: S) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = tokio::io::split(&mut stream);
    let mut buffer = vec![0u8; 64 * 1024];

    loop {
        tokio::select! {
            message = socket.recv() => match message {
                Some(Ok(Message::Binary(data))) => writer.write_all(&data).await?,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                _ => break,
            },
            count = reader.read(&mut buffer) => {
                let count = count?;
                if count == 0 { break; }
                socket.send(Message::Binary(buffer[..count].to_vec().into())).await?;
            }
        }
    }
    let _ = socket.send(Message::Close(None)).await;
    Ok(())
}

async fn relay(socket: &mut WebSocket, pin: &str) -> Result<()> {
    let mut stream = timeout(Duration::from_secs(20), negotiate(socket, pin))
        .await
        .context("RDP handshake timed out")??;
    let (mut reader, mut writer) = tokio::io::split(&mut stream);
    let mut buffer = vec![0; 64 * 1024];

    loop {
        tokio::select! {
            message = socket.recv() => match message {
                Some(Ok(Message::Binary(data))) => writer.write_all(&data).await?,
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                _ => break,
            },
            count = reader.read(&mut buffer) => {
                let count = count?;
                if count == 0 { break; }
                socket.send(Message::Binary(buffer[..count].to_vec().into())).await?;
            }
        }
    }
    Ok(())
}

async fn negotiate(
    socket: &mut WebSocket,
    pin: &str,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let Some(Ok(Message::Binary(data))) = socket.recv().await else {
        anyhow::bail!("Expected an RDCleanPath request");
    };
    ensure!(data.len() <= 8192, "RDCleanPath request too large");
    let request = RDCleanPathPdu::from_der(&data)?;
    ensure!(
        request.error.is_none() && request.preconnection_blob.is_none(),
        "Unsupported gateway request"
    );
    let destination = request.destination.context("Missing RDP destination")?;
    let (host, port) = destination
        .rsplit_once(':')
        .context("Destination must include a port")?;
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let port: u16 = port.parse().context("Invalid RDP port")?;
    ensure!(!host.is_empty() && port > 0, "Invalid RDP destination");

    let pdu = request
        .x224_connection_pdu
        .context("Missing X.224 request")?;
    let pdu = pdu.as_bytes();
    ensure!(
        pdu.len() >= 19
            && pdu[0..2] == [3, 0]
            && pdu[5] == 0xe0
            && usize::from(u16::from_be_bytes([pdu[2], pdu[3]])) == pdu.len(),
        "Invalid X.224 request"
    );
    let target = connect_tls(host, port, pdu, !pin.is_empty()).await?;
    if !pin.is_empty() && format!("{:x}", Sha256::digest(&target.certificate)) != pin {
        return Err(
            anyhow::anyhow!("RDP certificate SHA-256 does not match this profile")
                .context(GatewayError(CERTIFICATE_PIN_MISMATCH)),
        );
    }
    let response =
        RDCleanPathPdu::new_response(target.peer.to_string(), target.reply, [target.certificate])?;
    socket
        .send(Message::Binary(response.to_der()?.into()))
        .await?;
    Ok(target.stream)
}

struct TlsTarget {
    stream: tokio_rustls::client::TlsStream<TcpStream>,
    peer: SocketAddr,
    reply: Vec<u8>,
    certificate: Vec<u8>,
}

async fn connect_tls(
    host: &str,
    port: u16,
    pdu: &[u8],
    inspect_certificate: bool,
) -> Result<TlsTarget> {
    let mut tcp = TcpStream::connect((host, port))
        .await
        .context("Cannot reach RDP host")
        .context(GatewayError(TARGET_UNREACHABLE_ERROR_CODE))?;
    let peer = tcp.peer_addr()?;
    tcp.set_nodelay(true)?;
    tcp.write_all(pdu).await?;

    let mut header = [0; 4];
    tcp.read_exact(&mut header).await?;
    let size = usize::from(u16::from_be_bytes([header[2], header[3]]));
    ensure!(
        header[..2] == [3, 0] && (19..=4096).contains(&size),
        "Invalid RDP negotiation response"
    );
    let mut reply = vec![0; size];
    reply[..4].copy_from_slice(&header);
    tcp.read_exact(&mut reply[4..]).await?;
    if reply[5] == 0xd0 && reply[11] == 3 {
        return Err(NegotiationRejected(reply).into());
    }
    ensure!(
        reply[5] == 0xd0
            && reply[11] == 2
            && matches!(u32::from_le_bytes(reply[15..19].try_into()?), 1 | 2 | 8),
        "RDP host did not negotiate TLS or NLA"
    );

    let connector = tls_util::build_tokio_tls_connector(inspect_certificate)?;
    let server_name = tls_util::server_name_for_host(host)?;
    let tls = connector
        .connect(server_name, tcp)
        .await
        .context("RDP TLS or certificate validation failed")
        .context(GatewayError(TLS_HANDSHAKE_FAILED_ERROR_CODE))?;
    let certificate = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first())
        .context("RDP host provided no certificate")?
        .as_ref()
        .to_vec();
    Ok(TlsTarget {
        stream: tls,
        peer,
        reply,
        certificate,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::{
        AppState, WorkspaceStore, build_windows_dropfiles_payload, build_x11_clipboard_command,
        collect_top_level_staged_entries, expand_clipboard_paths, fingerprint_matches,
        is_allowed_loopback_host, is_path_inside_dir, is_valid_x11_display, normalize_host,
        normalize_unix_newlines, open_ssh_vnc_tunnel, parse_file_uri_list,
        parse_remote_uri_list, parse_ssh_upload_envelope, resolve_x11_display,
        sanitize_relative_clipboard_path, sanitize_remote_filename, set_x11_clipboard_over_ssh,
        shell_single_quote, validated_origin, validated_read_origin, write_staged_clipboard_chunk,
    };

    #[test]
    fn loopback_host_and_origin_validation_blocks_external_hosts() {
        assert!(is_allowed_loopback_host("127.0.0.1:4175", 4175));
        assert!(is_allowed_loopback_host("localhost:4175", 4175));
        assert!(is_allowed_loopback_host("LOCALHOST:4175", 4175));
        assert!(is_allowed_loopback_host("[::1]:4175", 4175));
        assert!(!is_allowed_loopback_host("0.0.0.0:4175", 4175));
        assert!(!is_allowed_loopback_host("203.0.113.10:4175", 4175));
        assert!(!is_allowed_loopback_host("evil.example:4175", 4175));
        assert!(!is_allowed_loopback_host("localhost:4176", 4175));

        let temp_store_path = std::env::temp_dir().join(format!(
            "rdpwebsite-test-state-{}.json",
            rand::random::<u64>()
        ));
        let state = AppState {
            address: std::net::SocketAddr::from(([127, 0, 0, 1], 4175)),
            allowed_origins: Arc::new(vec!["http://tauri.localhost".to_string()]),
            sessions: Arc::new(tokio::sync::Semaphore::new(1)),
            file_permits: Arc::new(tokio::sync::Semaphore::new(1)),
            tunnels: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            ssh_sessions: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            ssh_terminals: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            file_sessions: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            chrome_pool: Arc::new(crate::chrome_cdp::ChromeBrowserPool::default()),
            db_sessions: Arc::new(crate::db_client::DbSessions::default()),
            store: WorkspaceStore::open(temp_store_path),
            clipboard_snapshot: Arc::new(tokio::sync::Mutex::new(None)),
            remote_staging: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            active_remote_clipboard: Arc::new(tokio::sync::Mutex::new(None)),
            active_virtual_sequence: Arc::new(tokio::sync::Mutex::new(None)),
        };

        let mut ok_localhost = axum::http::HeaderMap::new();
        ok_localhost.insert("host", "localhost:4175".parse().unwrap());
        ok_localhost.insert("origin", "http://localhost:4175".parse().unwrap());
        assert_eq!(
            validated_origin(&state, &ok_localhost),
            Some("http://localhost:4175")
        );

        let mut ok_ip = axum::http::HeaderMap::new();
        ok_ip.insert("host", "127.0.0.1:4175".parse().unwrap());
        ok_ip.insert("origin", "http://127.0.0.1:4175".parse().unwrap());
        assert_eq!(
            validated_origin(&state, &ok_ip),
            Some("http://127.0.0.1:4175")
        );

        let mut ok_tauri = axum::http::HeaderMap::new();
        ok_tauri.insert("host", "127.0.0.1:4175".parse().unwrap());
        ok_tauri.insert("origin", "http://tauri.localhost".parse().unwrap());
        assert_eq!(
            validated_origin(&state, &ok_tauri),
            Some("http://tauri.localhost")
        );

        let mut same_origin_get = axum::http::HeaderMap::new();
        same_origin_get.insert("host", "localhost:4175".parse().unwrap());
        same_origin_get.insert("sec-fetch-site", "same-origin".parse().unwrap());
        assert_eq!(validated_read_origin(&state, &same_origin_get), Ok(None));

        let mut cross_site_get = axum::http::HeaderMap::new();
        cross_site_get.insert("host", "localhost:4175".parse().unwrap());
        cross_site_get.insert("sec-fetch-site", "cross-site".parse().unwrap());
        assert!(validated_read_origin(&state, &cross_site_get).is_err());

        let mut bad_host = axum::http::HeaderMap::new();
        bad_host.insert("host", "203.0.113.10:4175".parse().unwrap());
        bad_host.insert("origin", "http://localhost:4175".parse().unwrap());
        assert_eq!(validated_origin(&state, &bad_host), None);

        let mut bad_origin = axum::http::HeaderMap::new();
        bad_origin.insert("host", "localhost:4175".parse().unwrap());
        bad_origin.insert("origin", "https://evil.example".parse().unwrap());
        assert_eq!(validated_origin(&state, &bad_origin), None);
    }

    #[tokio::test]
    async fn workspace_store_persists_profiles_and_appearance() {
        let dir = std::env::temp_dir().join(format!(
            "rdpwebsite-store-test-{}",
            rand::random::<u64>()
        ));
        let file = dir.join("workspace.json");
        let store = WorkspaceStore::open(file.clone());
        assert!(store.profiles().await.is_empty());

        let profiles = vec![
            serde_json::json!({ "id": "p1", "protocol": "rdp", "name": "PC 1", "host": "10.0.0.1", "port": "3389" }),
            serde_json::json!({ "id": "p2", "protocol": "vnc", "name": "VPS VNC", "host": "10.0.0.2", "port": "5901" }),
        ];
        store.set_profiles(profiles.clone()).await.unwrap();
        store
            .set_appearance(Some(serde_json::json!({ "mode": "dark", "style": "terminal" })))
            .await
            .unwrap();
        assert!(!store.web_mode().await);
        store.set_web_mode(true).await.unwrap();

        let reopened = WorkspaceStore::open(file.clone());
        assert_eq!(reopened.profiles().await, profiles);
        assert_eq!(
            reopened.appearance().await,
            Some(serde_json::json!({ "mode": "dark", "style": "terminal" }))
        );
        assert!(reopened.web_mode().await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clipboard_paths_expand_nested_files_and_decode_uris() {
        let dir = std::env::temp_dir().join(format!(
            "rdpwebsite-clip-test-{}",
            rand::random::<u64>()
        ));
        let sub = dir.join("docs").join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let root_file = dir.join("hello.txt");
        let nested_file = sub.join("note.txt");
        std::fs::write(&root_file, b"hello").unwrap();
        std::fs::write(&nested_file, b"nested-content").unwrap();

        let (entries, paths, total_bytes, truncated) =
            expand_clipboard_paths(&[root_file.clone(), dir.join("docs")]);
        assert!(!truncated);
        assert_eq!(total_bytes, 19);
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].name, "hello.txt");
        assert_eq!(entries[0].path, None);
        assert!(!entries[0].is_directory);
        assert_eq!(paths[0].as_deref(), Some(root_file.as_path()));
        assert_eq!(entries[1].name, "docs");
        assert!(entries[1].is_directory);
        assert_eq!(entries[2].name, "sub");
        assert_eq!(entries[2].path.as_deref(), Some("docs"));
        assert!(entries[2].is_directory);
        assert_eq!(entries[3].name, "note.txt");
        assert_eq!(entries[3].path.as_deref(), Some("docs\\sub"));
        assert_eq!(paths[3].as_deref(), Some(nested_file.as_path()));

        let decoded = parse_file_uri_list("# comment\nfile:///tmp/my%20file.txt\nfile://localhost/var/a.bin\n");
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0], std::path::PathBuf::from("/tmp/my file.txt"));
        assert_eq!(decoded[1], std::path::PathBuf::from("/var/a.bin"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ssh_upload_helpers_sanitize_filenames_and_parse_envelope() {
        assert_eq!(
            sanitize_remote_filename("C:\\Users\\test\\foto liburan.jpg").as_deref(),
            Some("foto liburan.jpg")
        );
        assert_eq!(sanitize_remote_filename("../../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(sanitize_remote_filename(".."), None);
        assert_eq!(sanitize_remote_filename("   "), None);
        assert_eq!(shell_single_quote("it's ok.txt"), "'it'\\''s ok.txt'");

        let meta_json = br#"{"ssh_host":"127.0.0.1","ssh_port":22,"ssh_username":"ubuntu","ssh_password":"pw","file_name":"a.txt"}"#;
        let mut buf = Vec::new();
        buf.extend_from_slice(&(meta_json.len() as u32).to_be_bytes());
        buf.extend_from_slice(meta_json);
        buf.extend_from_slice(b"hello-vps");
        let (meta, payload) = parse_ssh_upload_envelope(&buf).unwrap();
        assert_eq!(meta.file_name, "a.txt");
        assert_eq!(payload, b"hello-vps");
    }

    #[test]
    fn normalize_host_accepts_valid_targets() {
        assert_eq!(normalize_host("192.168.1.20"), Some("192.168.1.20"));
        assert_eq!(normalize_host("  vnc-host.local  "), Some("vnc-host.local"));
        assert_eq!(normalize_host("[::1]"), Some("::1"));
        assert_eq!(normalize_host("[fe80::1%eth0]"), Some("fe80::1%eth0"));
    }

    #[test]
    fn normalize_host_rejects_invalid_targets() {
        assert_eq!(normalize_host(""), None);
        assert_eq!(normalize_host("   "), None);
        assert_eq!(normalize_host("host with space"), None);
        assert_eq!(normalize_host("host/path"), None);
        assert_eq!(normalize_host("user@host"), None);
        let long_host = "a".repeat(254);
        assert_eq!(normalize_host(&long_host), None);
    }

    #[test]
    fn fingerprint_matches_normalizes_prefix() {
        assert!(fingerprint_matches("SHA256:abc123", "SHA256:abc123"));
        assert!(fingerprint_matches("sha256:abc123", "SHA256:abc123"));
        assert!(fingerprint_matches("  abc123  ", "SHA256:abc123"));
        assert!(!fingerprint_matches("abc124", "SHA256:abc123"));
        assert!(!fingerprint_matches("", "SHA256:abc123"));
    }

    #[test]
    fn x11_display_validation_and_clipboard_command_preserve_safety() {
        assert!(is_valid_x11_display(":0"));
        assert!(is_valid_x11_display(":1"));
        assert!(is_valid_x11_display(":12.0"));
        assert!(!is_valid_x11_display("1"));
        assert!(!is_valid_x11_display(":1; rm -rf /"));
        assert!(!is_valid_x11_display(":1'$(id)"));
        assert!(!is_valid_x11_display(":1000"));
        assert!(!is_valid_x11_display(":1."));

        assert_eq!(resolve_x11_display("", 5901).as_deref(), Some(":1"));
        assert_eq!(resolve_x11_display("", 5900).as_deref(), Some(":0"));
        assert_eq!(resolve_x11_display(" :2.0 ", 5901).as_deref(), Some(":2.0"));
        assert_eq!(resolve_x11_display(":1;id", 5901), None);
        assert_eq!(resolve_x11_display("", 8080), None);

        assert_eq!(
            normalize_unix_newlines("https://user.name@example.com:8080/a,b.c\r\nbar\rbaz"),
            "https://user.name@example.com:8080/a,b.c\nbar\nbaz"
        );

        let cmd = build_x11_clipboard_command(":1");
        assert!(cmd.contains("d=':1'"));
        assert!(cmd.contains("LC_CTYPE=\"C.UTF-8\""));
        assert!(cmd.contains("xclip -selection clipboard -i"));
        assert!(cmd.contains("xsel --clipboard --input"));
    }

    struct MockSshServer {
        captured_stdin: Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl russh::server::Server for MockSshServer {
        type Handler = MockSshSession;

        fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
            MockSshSession {
                captured_stdin: Arc::clone(&self.captured_stdin),
                exec_channel: None,
            }
        }
    }

    struct MockSshSession {
        captured_stdin: Arc<std::sync::Mutex<Vec<u8>>>,
        exec_channel: Option<russh::ChannelId>,
    }

    impl russh::server::Handler for MockSshSession {
        type Error = russh::Error;

        fn auth_password(
            &mut self,
            user: &str,
            password: &str,
        ) -> impl std::future::Future<Output = Result<russh::server::Auth, Self::Error>> + Send
        {
            let accepted = user == "tester" && password == "ssh-pass";
            std::future::ready(Ok(if accepted {
                russh::server::Auth::Accept
            } else {
                russh::server::Auth::reject()
            }))
        }

        fn channel_open_session(
            &mut self,
            _channel: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
            async move {
                reply.accept().await;
                Ok(())
            }
        }

        fn exec_request(
            &mut self,
            channel: russh::ChannelId,
            _data: &[u8],
            session: &mut russh::server::Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
            self.exec_channel = Some(channel);
            let _ = session.channel_success(channel);
            std::future::ready(Ok(()))
        }

        fn data(
            &mut self,
            channel: russh::ChannelId,
            data: &[u8],
            _session: &mut russh::server::Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
            if self.exec_channel == Some(channel)
                && let Ok(mut guard) = self.captured_stdin.lock()
            {
                guard.extend_from_slice(data);
            }
            std::future::ready(Ok(()))
        }

        fn channel_eof(
            &mut self,
            channel: russh::ChannelId,
            session: &mut russh::server::Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
            if self.exec_channel == Some(channel) {
                let _ = session.data(channel, b"xclip".as_slice());
                let _ = session.exit_status_request(channel, 0);
                let _ = session.eof(channel);
                let _ = session.close(channel);
            }
            std::future::ready(Ok(()))
        }

        fn channel_open_direct_tcpip(
            &mut self,
            channel: russh::Channel<russh::server::Msg>,
            host_to_connect: &str,
            port_to_connect: u32,
            _originator_address: &str,
            _originator_port: u32,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
            let target = format!("{host_to_connect}:{port_to_connect}");
            async move {
                reply.accept().await;
                let mut tcp = TcpStream::connect(target).await?;
                let mut ssh_stream = channel.into_stream();
                tokio::spawn(async move {
                    let _ = tokio::io::copy_bidirectional(&mut ssh_stream, &mut tcp).await;
                });
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn ssh_vnc_tunnel_relays_and_validates() {
        let vnc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let vnc_port = vnc_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = vnc_listener.accept().await {
                let _ = sock.write_all(b"RFB 003.008\n").await;
                let mut buf = [0u8; 32];
                if let Ok(n) = sock.read(&mut buf).await
                    && n > 0
                {
                    let _ = sock.write_all(&buf[..n]).await;
                }
            }
        });

        let host_key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let expected_fp = host_key
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();

        let ssh_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ssh_port = ssh_listener.local_addr().unwrap().port();
        let ssh_config = Arc::new(russh::server::Config {
            auth_rejection_time: std::time::Duration::from_millis(10),
            keys: vec![host_key],
            ..Default::default()
        });
        let captured_stdin = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server_captured = Arc::clone(&captured_stdin);
        tokio::spawn(async move {
            use russh::server::Server as _;
            let mut server = MockSshServer {
                captured_stdin: server_captured,
            };
            let _ = server.run_on_socket(ssh_config, &ssh_listener).await;
        });

        // 1. Wrong password fails with clear message
        let bad_auth = open_ssh_vnc_tunnel(
            "127.0.0.1",
            ssh_port,
            "tester",
            "wrong-pass",
            "",
            "127.0.0.1",
            vnc_port,
        )
        .await;
        let auth_err = format!("{:#}", bad_auth.err().unwrap());
        assert!(auth_err.contains("Autentikasi SSH gagal"), "got {auth_err}");

        // 2. Mismatched fingerprint fails with clear message
        let bad_fp = open_ssh_vnc_tunnel(
            "127.0.0.1",
            ssh_port,
            "tester",
            "ssh-pass",
            "SHA256:invalid",
            "127.0.0.1",
            vnc_port,
        )
        .await;
        let fp_err = format!("{:#}", bad_fp.err().unwrap());
        assert!(fp_err.contains("Host key SSH tidak cocok"), "got {fp_err}");

        // 3. Valid credentials + fingerprint opens direct-tcpip stream & relays RFB bytes
        let (handle, channel, observed_fp) = open_ssh_vnc_tunnel(
            "127.0.0.1",
            ssh_port,
            "tester",
            "ssh-pass",
            &expected_fp,
            "127.0.0.1",
            vnc_port,
        )
        .await
        .unwrap();
        assert_eq!(observed_fp, expected_fp);

        let mut stream = channel.into_stream();
        let mut greeting = [0u8; 12];
        stream.read_exact(&mut greeting).await.unwrap();
        assert_eq!(&greeting, b"RFB 003.008\n");

        stream.write_all(b"RFB 003.008\n").await.unwrap();
        let mut echoed = [0u8; 12];
        stream.read_exact(&mut echoed).await.unwrap();
        assert_eq!(&echoed, b"RFB 003.008\n");

        // 4. Lossless UTF-8 clipboard over existing SSH handle preserves all punctuation & symbols
        let sample = "https://user.name@example.com:8080/a,b.c?x=1&y=2#top\r\n'single' \"double\" $HOME \\path\\ • … — ✨";
        let method = set_x11_clipboard_over_ssh(&handle, ":1", sample)
            .await
            .unwrap();
        assert_eq!(method, "xclip");
        let received = String::from_utf8(captured_stdin.lock().unwrap().clone()).unwrap();
        assert_eq!(
            received,
            "https://user.name@example.com:8080/a,b.c?x=1&y=2#top\n'single' \"double\" $HOME \\path\\ • … — ✨"
        );

        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
    }

    #[test]
    fn windows_dropfiles_payload_encodes_header_and_double_null_utf16() {
        let mut fake_bmp = vec![0u8; 64];
        fake_bmp[0] = b'B';
        fake_bmp[1] = b'M';
        fake_bmp[14] = 40;
        assert_eq!(super::bmp_to_dib(&fake_bmp).map(|s| s.len()), Some(50));
        assert_eq!(super::bmp_to_dib(&fake_bmp).map(|s| s[0]), Some(40));
        assert!(super::bmp_to_dib(b"not-a-bmp").is_none());
        assert!(super::is_valid_png(b"\x89PNG\r\n\x1a\nrest"));
        assert!(!super::is_valid_png(b"hello"));
        let p1 = std::path::PathBuf::from(r"C:\Temp\a.txt");
        let p2 = std::path::PathBuf::from(r"C:\Temp\folder");
        let payload = build_windows_dropfiles_payload(&[p1.clone(), p2.clone()]);
        assert!(payload.len() > 24);
        assert_eq!(u32::from_le_bytes(payload[0..4].try_into().unwrap()), 20);
        assert_eq!(u32::from_le_bytes(payload[16..20].try_into().unwrap()), 1);

        let u16_units: Vec<u16> = payload[20..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let decoded = String::from_utf16(&u16_units).unwrap();
        let parts: Vec<&str> = decoded.split('\0').collect();
        assert_eq!(parts[0], p1.to_string_lossy());
        assert_eq!(parts[1], p2.to_string_lossy());
        assert_eq!(parts[2], "");
    }

    #[test]
    fn sanitize_relative_clipboard_path_blocks_traversal_and_preserves_subfolders() {
        assert_eq!(
            sanitize_relative_clipboard_path("docs\\sub/file.sql"),
            Some(std::path::PathBuf::from("docs").join("sub").join("file.sql"))
        );
        assert_eq!(
            sanitize_relative_clipboard_path("/report.txt"),
            Some(std::path::PathBuf::from("report.txt"))
        );
        assert_eq!(sanitize_relative_clipboard_path("../secret.txt"), None);
        assert_eq!(sanitize_relative_clipboard_path("docs\\..\\secret.txt"), None);
        assert_eq!(sanitize_relative_clipboard_path("C:\\Windows\\win.ini"), None);
        assert_eq!(sanitize_relative_clipboard_path("bad<name>.txt"), None);
        assert_eq!(sanitize_relative_clipboard_path("   "), Some(std::path::PathBuf::from("   ")));
        assert_eq!(sanitize_relative_clipboard_path(""), None);
    }

    #[test]
    fn parse_remote_uri_list_handles_gnome_copied_files_and_uri_list() {
        let gnome = "copy\nfile:///home/user/my%20file.sql\nfile://localhost/home/user/dir\n";
        assert_eq!(
            parse_remote_uri_list(gnome),
            vec![
                "/home/user/my file.sql".to_string(),
                "/home/user/dir".to_string(),
            ]
        );
        let uri_list = "# header\r\nfile:///var/log/syslog\r\nfile:///var/log/syslog\r\nhttps://example.com/skip\r\n";
        assert_eq!(parse_remote_uri_list(uri_list), vec!["/var/log/syslog".to_string()]);
    }

    #[test]
    fn remote_clipboard_staging_helpers_enforce_bounds_and_loop_detection() {
        let root = std::env::temp_dir().join(format!(
            "rdpwebsite-stage-test-{}",
            rand::random::<u64>()
        ));
        let batch_dir = root.join("batch1");
        std::fs::create_dir_all(&batch_dir).unwrap();

        let rel_nested = sanitize_relative_clipboard_path("backup/db.sql").unwrap();
        let rel_root = sanitize_relative_clipboard_path("notes.txt").unwrap();

        write_staged_clipboard_chunk(&batch_dir, &rel_nested, b"hello ", false).unwrap();
        write_staged_clipboard_chunk(&batch_dir, &rel_nested, b"world", true).unwrap();
        write_staged_clipboard_chunk(&batch_dir, &rel_root, b"top", false).unwrap();

        assert_eq!(std::fs::read(batch_dir.join(&rel_nested)).unwrap(), b"hello world");
        let top = collect_top_level_staged_entries(&batch_dir).unwrap();
        assert_eq!(top.len(), 2);
        assert!(top.contains(&batch_dir.join("backup")));
        assert!(top.contains(&batch_dir.join("notes.txt")));

        assert!(is_path_inside_dir(&batch_dir.join("notes.txt"), &root));
        assert!(!is_path_inside_dir(&std::path::PathBuf::from("D:\\other\\notes.txt"), &root));

        let _ = std::fs::remove_dir_all(&root);
    }
}
