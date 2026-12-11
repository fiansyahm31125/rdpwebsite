use std::{
    collections::HashMap,
    io::SeekFrom,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncSeekExt, AsyncWriteExt},
    sync::{Mutex, OwnedSemaphorePermit},
};

use crate::{
    SshTunnelFailure,
    ftp_client::{FtpSecurity, FtpSession},
    normalize_host,
    s3_client::{S3Session, normalize_s3_key, normalize_s3_prefix},
    sanitize_remote_filename,
    sftp_client::{SftpSession, join_posix_path, normalize_posix_path},
    webdav_client::WebDavSession,
};

#[cfg(target_pointer_width = "64")]
pub(crate) const MAX_FILE_DOWNLOAD_BYTES: usize = 1024 * 1024 * 1024;
#[cfg(not(target_pointer_width = "64"))]
pub(crate) const MAX_FILE_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;
pub(crate) const MAX_DISK_DOWNLOAD_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const FILE_SESSION_TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteFileEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    pub modified_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteListResponse {
    pub path: String,
    pub truncated: bool,
    pub entries: Vec<RemoteFileEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileConnectRequest {
    pub protocol: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub private_key: String,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub initial_path: String,
    #[serde(default)]
    pub ftp_security: String,
    #[serde(default)]
    pub insecure_tls: bool,
    #[serde(default)]
    pub webdav_url: String,
    #[serde(default)]
    pub s3_bucket: String,
    #[serde(default)]
    pub s3_region: String,
    #[serde(default)]
    pub s3_endpoint: String,
    #[serde(default)]
    pub s3_access_key: String,
    #[serde(default)]
    pub s3_session_token: String,
    #[serde(default)]
    pub s3_path_style: bool,
    #[serde(default)]
    pub s3_prefix: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileConnectResponse {
    pub token: String,
    pub protocol: String,
    pub root_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileUploadMeta {
    pub token: String,
    #[serde(default)]
    pub path: String,
    pub file_name: String,
    #[serde(default)]
    pub resume: bool,
}

pub(crate) enum FileSessionBackend {
    Sftp(SftpSession),
    Ftp(FtpSession),
    WebDav(WebDavSession),
    S3(S3Session),
}

pub(crate) struct ActiveFileSession {
    pub backend: Arc<Mutex<FileSessionBackend>>,
    pub download_progress: Arc<DownloadProgress>,
    pub last_used: Instant,
    pub _permit: OwnedSemaphorePermit,
}

#[derive(Debug, Default)]
pub(crate) struct DownloadProgress {
    active: AtomicBool,
    loaded_bytes: AtomicU64,
    total_bytes: AtomicU64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DownloadProgressSnapshot {
    pub active: bool,
    pub loaded_bytes: u64,
    pub total_bytes: u64,
}

impl DownloadProgress {
    pub(crate) fn start(&self, total_bytes: u64) {
        self.start_at(0, total_bytes);
    }

    pub(crate) fn start_at(&self, loaded_bytes: u64, total_bytes: u64) {
        self.loaded_bytes.store(loaded_bytes, Ordering::Release);
        self.total_bytes.store(total_bytes, Ordering::Release);
        self.active.store(true, Ordering::Release);
    }

    pub(crate) fn set_loaded(&self, loaded_bytes: u64) {
        self.loaded_bytes.store(loaded_bytes, Ordering::Release);
    }

    pub(crate) fn set_total_if_unset(&self, total_bytes: u64) {
        if total_bytes > 0 {
            let _ = self.total_bytes.compare_exchange(
                0,
                total_bytes,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }

    pub(crate) fn add_bytes(&self, bytes: usize) {
        if bytes > 0 {
            self.loaded_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        }
    }

    pub(crate) fn finish(&self) {
        self.active.store(false, Ordering::Release);
    }

    pub(crate) fn snapshot(&self) -> DownloadProgressSnapshot {
        DownloadProgressSnapshot {
            active: self.active.load(Ordering::Acquire),
            loaded_bytes: self.loaded_bytes.load(Ordering::Acquire),
            total_bytes: self.total_bytes.load(Ordering::Acquire),
        }
    }
}

pub(crate) enum DownloadSink {
    Memory {
        data: Vec<u8>,
        max_bytes: usize,
    },
    PartFile {
        file: tokio::fs::File,
        written: u64,
        max_bytes: u64,
    },
}

impl DownloadSink {
    pub(crate) fn memory(max_bytes: usize) -> Self {
        Self::Memory {
            data: Vec::new(),
            max_bytes,
        }
    }

    pub(crate) fn max_bytes(&self) -> u64 {
        match self {
            Self::Memory { max_bytes, .. } => *max_bytes as u64,
            Self::PartFile { max_bytes, .. } => *max_bytes,
        }
    }

    pub(crate) async fn open_part(path: &Path, existing_len: u64, max_bytes: u64) -> Result<Self> {
        ensure!(
            existing_len <= max_bytes,
            "Ukuran file parsial melebihi batas maksimum ({max_bytes} byte)."
        );
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("Gagal membuat folder sementara {}", parent.display()))?;
        }
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .open(path)
            .await
            .with_context(|| format!("Gagal membuka file sementara {}", path.display()))?;
        file.seek(SeekFrom::Start(existing_len))
            .await
            .context("Gagal mengatur posisi file sementara.")?;
        Ok(Self::PartFile {
            file,
            written: existing_len,
            max_bytes,
        })
    }

    pub(crate) async fn reset_to_zero(&mut self) -> Result<()> {
        match self {
            Self::Memory { data, .. } => {
                data.clear();
                Ok(())
            }
            Self::PartFile { file, written, .. } => {
                file.set_len(0).await.context("Gagal mereset file parsial.")?;
                file.seek(SeekFrom::Start(0))
                    .await
                    .context("Gagal mereset posisi file parsial.")?;
                *written = 0;
                Ok(())
            }
        }
    }

    pub(crate) async fn write_chunk(&mut self, chunk: &[u8]) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        match self {
            Self::Memory { data, max_bytes } => {
                ensure!(
                    data.len().saturating_add(chunk.len()) <= *max_bytes,
                    "Ukuran data melebihi batas maksimum ({max_bytes} byte)."
                );
                data.extend_from_slice(chunk);
                Ok(())
            }
            Self::PartFile {
                file,
                written,
                max_bytes,
            } => {
                let next_written = written.saturating_add(chunk.len() as u64);
                ensure!(
                    next_written <= *max_bytes,
                    "Ukuran file melebihi batas unduhan ({max_bytes} byte)."
                );
                file.write_all(chunk)
                    .await
                    .context("Gagal menulis potongan file unduhan ke disk.")?;
                *written = next_written;
                Ok(())
            }
        }
    }

    pub(crate) async fn flush(&mut self) -> Result<()> {
        if let Self::PartFile { file, .. } = self {
            file.flush()
                .await
                .context("Gagal menyimpan buffer file unduhan.")?;
        }
        Ok(())
    }

    pub(crate) fn written_bytes(&self) -> u64 {
        match self {
            Self::Memory { data, .. } => data.len() as u64,
            Self::PartFile { written, .. } => *written,
        }
    }

    #[cfg(test)]
    pub(crate) fn into_memory_vec(self) -> Vec<u8> {
        match self {
            Self::Memory { data, .. } => data,
            Self::PartFile { .. } => Vec::new(),
        }
    }
}

pub(crate) async fn read_reqwest_body_into_sink(
    mut resp: reqwest::Response,
    max_bytes: u64,
    progress: Option<&DownloadProgress>,
    sink: &mut DownloadSink,
    context_msg: &str,
) -> Result<()> {
    if let Some(len) = resp.content_length() {
        let total = sink.written_bytes().saturating_add(len);
        anyhow::ensure!(
            total <= max_bytes,
            "Ukuran file melebihi batas unduhan ({max_bytes} byte)."
        );
        if let Some(p) = progress {
            p.set_total_if_unset(total);
        }
    }
    loop {
        let chunk = match tokio::time::timeout(Duration::from_secs(60), resp.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => break,
            Ok(Err(err)) => {
                let _ = sink.flush().await;
                return Err(err).context(context_msg.to_string());
            }
            Err(_) => {
                let _ = sink.flush().await;
                anyhow::bail!("Koneksi melambat/terhenti saat mengunduh data ({context_msg}).");
            }
        };
        sink.write_chunk(&chunk).await?;
        if let Some(p) = progress {
            p.add_bytes(chunk.len());
        }
    }
    sink.flush().await?;
    Ok(())
}

#[allow(dead_code)]
pub(crate) async fn read_reqwest_body_with_progress(
    resp: reqwest::Response,
    max_bytes: usize,
    progress: Option<&DownloadProgress>,
    context_msg: &str,
) -> Result<Vec<u8>> {
    let mut sink = DownloadSink::memory(max_bytes);
    read_reqwest_body_into_sink(resp, max_bytes as u64, progress, &mut sink, context_msg).await?;
    match sink {
        DownloadSink::Memory { data, .. } => Ok(data),
        DownloadSink::PartFile { .. } => Ok(Vec::new()),
    }
}

impl FileSessionBackend {
    pub(crate) async fn connect(req: FileConnectRequest) -> Result<(Self, String, String, Option<String>)> {
        let proto = req.protocol.trim().to_ascii_lowercase();
        match proto.as_str() {
            "sftp" => {
                let host = normalize_host(&req.host)
                    .context("Host atau IP SFTP tidak valid.")?
                    .to_owned();
                let username = req.username.trim();
                ensure!(req.port > 0 && !username.is_empty(), "Port dan username SFTP wajib diisi.");
                let session = SftpSession::connect(
                    &host,
                    req.port,
                    username,
                    &req.password,
                    &req.private_key,
                    &req.fingerprint,
                    &req.initial_path,
                )
                .await?;
                let root = session.root_path.clone();
                let fp = (!session.fingerprint.is_empty()).then(|| session.fingerprint.clone());
                Ok((Self::Sftp(session), "sftp".to_string(), root, fp))
            }
            "ftp" => {
                let host = normalize_host(&req.host)
                    .context("Host atau IP FTP tidak valid.")?
                    .to_owned();
                ensure!(req.port > 0, "Port FTP wajib diisi.");
                let security = FtpSecurity::from_str(&req.ftp_security);
                let session = FtpSession::connect(
                    &host,
                    req.port,
                    &req.username,
                    &req.password,
                    security,
                    req.insecure_tls,
                    &req.initial_path,
                )
                .await?;
                let root = session.root_path.clone();
                Ok((Self::Ftp(session), "ftp".to_string(), root, None))
            }
            "webdav" => {
                let session = WebDavSession::connect(
                    &req.webdav_url,
                    &req.username,
                    &req.password,
                    req.insecure_tls,
                )
                .await?;
                let root = session.root_path.clone();
                Ok((Self::WebDav(session), "webdav".to_string(), root, None))
            }
            "s3" => {
                let initial = if !req.s3_prefix.trim().is_empty() {
                    req.s3_prefix.as_str()
                } else {
                    req.initial_path.as_str()
                };
                let session = S3Session::connect(
                    req.s3_bucket,
                    req.s3_region,
                    req.s3_endpoint,
                    req.s3_access_key,
                    req.password,
                    req.s3_session_token,
                    req.s3_path_style,
                    req.insecure_tls,
                    initial,
                )
                .await?;
                let root = session.root_path.clone();
                Ok((Self::S3(session), "s3".to_string(), root, None))
            }
            _ => anyhow::bail!("Protokol file manager tidak dikenal: {}", req.protocol),
        }
    }

    pub(crate) async fn list(&mut self, path: &str) -> Result<RemoteListResponse> {
        match self {
            Self::Sftp(sftp) => {
                let (resolved, entries) = sftp.list(path).await?;
                Ok(RemoteListResponse {
                    path: resolved,
                    truncated: false,
                    entries,
                })
            }
            Self::Ftp(ftp) => {
                let (resolved, entries) = ftp.list(path).await?;
                Ok(RemoteListResponse {
                    path: resolved,
                    truncated: false,
                    entries,
                })
            }
            Self::WebDav(dav) => {
                let (resolved, entries) = dav.list(path).await?;
                Ok(RemoteListResponse {
                    path: resolved,
                    truncated: false,
                    entries,
                })
            }
            Self::S3(s3) => {
                let (resolved, entries, truncated) = s3.list(path).await?;
                Ok(RemoteListResponse {
                    path: resolved,
                    truncated,
                    entries,
                })
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) async fn download(&mut self, path: &str) -> Result<Vec<u8>> {
        self.download_with_progress(path, None).await
    }

    #[allow(dead_code)]
    pub(crate) async fn download_with_progress(
        &mut self,
        path: &str,
        progress: Option<&DownloadProgress>,
    ) -> Result<Vec<u8>> {
        let mut sink = DownloadSink::memory(MAX_FILE_DOWNLOAD_BYTES);
        self.download_into_sink(path, 0, progress, &mut sink).await?;
        match sink {
            DownloadSink::Memory { data, .. } => Ok(data),
            DownloadSink::PartFile { .. } => Ok(Vec::new()),
        }
    }

    pub(crate) async fn download_into_sink(
        &mut self,
        path: &str,
        offset: u64,
        progress: Option<&DownloadProgress>,
        sink: &mut DownloadSink,
    ) -> Result<()> {
        match self {
            Self::Sftp(sftp) => sftp.download_into_sink(path, offset, progress, sink).await,
            Self::Ftp(ftp) => ftp.download_into_sink(path, offset, progress, sink).await,
            Self::WebDav(dav) => dav.download_into_sink(path, offset, progress, sink).await,
            Self::S3(s3) => s3.download_into_sink(path, offset, progress, sink).await,
        }
    }

    #[allow(dead_code)]
    pub(crate) async fn upload(&mut self, dir: &str, file_name: &str, data: &[u8]) -> Result<String> {
        self.upload_with_resume(dir, file_name, data, false, None).await
    }

    pub(crate) async fn upload_with_resume(
        &mut self,
        dir: &str,
        file_name: &str,
        data: &[u8],
        resume: bool,
        progress: Option<&DownloadProgress>,
    ) -> Result<String> {
        match self {
            Self::Sftp(sftp) => sftp.upload_with_resume(dir, file_name, data, resume, progress).await,
            Self::Ftp(ftp) => ftp.upload_with_resume(dir, file_name, data, resume, progress).await,
            Self::WebDav(dav) => dav.upload_with_progress(dir, file_name, data, progress).await,
            Self::S3(s3) => s3.upload_with_progress(dir, file_name, data, progress).await,
        }
    }

    pub(crate) async fn mkdir(&mut self, parent_dir: &str, folder_name: &str) -> Result<String> {
        let safe = sanitize_remote_filename(folder_name)
            .context("Nama folder baru tidak valid.")?;
        match self {
            Self::Sftp(sftp) => {
                let target = join_posix_path(&normalize_posix_path(parent_dir), &safe);
                sftp.mkdir(&target).await?;
                Ok(target)
            }
            Self::Ftp(ftp) => {
                let target = join_posix_path(&normalize_posix_path(parent_dir), &safe);
                ftp.mkdir(&target).await?;
                Ok(target)
            }
            Self::WebDav(dav) => {
                let target = join_posix_path(&normalize_posix_path(parent_dir), &safe);
                dav.mkdir(&target).await?;
                Ok(target)
            }
            Self::S3(s3) => {
                let clean_parent = normalize_s3_prefix(parent_dir);
                let target = format!("{clean_parent}{safe}/");
                s3.mkdir(&target).await?;
                Ok(target)
            }
        }
    }

    pub(crate) async fn rename(&mut self, from: &str, new_name: &str, is_dir: bool) -> Result<String> {
        let safe = sanitize_remote_filename(new_name)
            .context("Nama baru tidak valid.")?;
        match self {
            Self::Sftp(sftp) => {
                let from_clean = normalize_posix_path(from);
                let parent = from_clean.rsplit_once('/').map(|(p, _)| if p.is_empty() { "/" } else { p }).unwrap_or("/");
                let to_clean = join_posix_path(parent, &safe);
                sftp.rename(&from_clean, &to_clean).await?;
                Ok(to_clean)
            }
            Self::Ftp(ftp) => {
                let from_clean = normalize_posix_path(from);
                let parent = from_clean.rsplit_once('/').map(|(p, _)| if p.is_empty() { "/" } else { p }).unwrap_or("/");
                let to_clean = join_posix_path(parent, &safe);
                ftp.rename(&from_clean, &to_clean).await?;
                Ok(to_clean)
            }
            Self::WebDav(dav) => {
                let from_clean = normalize_posix_path(from);
                let parent = from_clean.rsplit_once('/').map(|(p, _)| if p.is_empty() { "/" } else { p }).unwrap_or("/");
                let to_clean = join_posix_path(parent, &safe);
                dav.rename(&from_clean, &to_clean, is_dir).await?;
                Ok(to_clean)
            }
            Self::S3(s3) => {
                let target = if is_dir {
                    let clean_from = normalize_s3_prefix(from);
                    let trimmed = clean_from.trim_end_matches('/');
                    let parent = trimmed.rsplit_once('/').map(|(p, _)| format!("{p}/")).unwrap_or_default();
                    format!("{parent}{safe}/")
                } else {
                    let clean_from = normalize_s3_key(from);
                    let parent = clean_from.rsplit_once('/').map(|(p, _)| format!("{p}/")).unwrap_or_default();
                    format!("{parent}{safe}")
                };
                s3.rename(from, &target, is_dir).await?;
                Ok(target)
            }
        }
    }

    pub(crate) async fn delete(&mut self, path: &str, is_dir: bool) -> Result<()> {
        match self {
            Self::Sftp(sftp) => sftp.delete(path, is_dir).await,
            Self::Ftp(ftp) => ftp.delete(path, is_dir).await,
            Self::WebDav(dav) => dav.delete(path, is_dir).await,
            Self::S3(s3) => s3.delete(path, is_dir).await,
        }
    }

    pub(crate) async fn close(self) {
        match self {
            Self::Sftp(sftp) => sftp.disconnect().await,
            Self::Ftp(ftp) => ftp.disconnect().await,
            Self::WebDav(_) | Self::S3(_) => {}
        }
    }
}

pub(crate) fn default_downloads_dir() -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    {
        return None;
    }
    #[cfg(target_os = "windows")]
    {
        let home = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty())?;
        let downloads = PathBuf::from(&home).join("Downloads");
        if downloads.is_dir() {
            return Some(downloads);
        }
        return Some(PathBuf::from(home));
    }
    #[cfg(all(unix, not(target_os = "android")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DOWNLOAD_DIR").filter(|v| !v.is_empty()) {
            let p = PathBuf::from(xdg);
            if p.is_dir() {
                return Some(p);
            }
        }
        let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
        let downloads = PathBuf::from(&home).join("Downloads");
        if downloads.is_dir() {
            return Some(downloads);
        }
        Some(PathBuf::from(home))
    }
}

pub(crate) fn sanitize_transfer_id(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
        .take(48)
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

pub(crate) fn partial_transfers_dir() -> PathBuf {
    crate::default_data_dir().join("partial-transfers")
}

pub(crate) fn resolve_download_part_path(
    save_dir: Option<&Path>,
    transfer_id: &str,
) -> Option<PathBuf> {
    let safe_id = sanitize_transfer_id(transfer_id)?;
    let short_id = &safe_id[..safe_id.len().min(24)];
    Some(match save_dir {
        Some(dir) => dir.join(format!(".shellcrab-{short_id}.part")),
        None => partial_transfers_dir().join(format!("{safe_id}.part")),
    })
}

pub(crate) async fn sweep_stale_partial_transfers() {
    let dir = partial_transfers_dir();
    let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(24 * 60 * 60))
        .unwrap_or(SystemTime::UNIX_EPOCH);
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        if meta.is_file()
            && meta.modified().map(|m| m < cutoff).unwrap_or(false)
        {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

pub(crate) fn resolve_unique_save_path(dir: &Path, file_name: &str) -> PathBuf {
    let candidate = dir.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let path_obj = Path::new(file_name);
    let stem = path_obj
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("file");
    let ext = path_obj.extension().and_then(|s| s.to_str());
    for index in 1..10_000 {
        let numbered = match ext {
            Some(ext) if !ext.is_empty() => format!("{stem} ({index}).{ext}"),
            _ => format!("{stem} ({index})"),
        };
        let next = dir.join(numbered);
        if !next.exists() {
            return next;
        }
    }
    candidate
}

pub(crate) fn parse_file_upload_envelope(body: &[u8]) -> Result<(FileUploadMeta, &[u8])> {
    ensure!(body.len() >= 4, "Payload upload tidak lengkap.");
    let meta_len = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) as usize;
    ensure!(meta_len > 0 && meta_len <= 64 * 1024, "Header upload tidak valid.");
    ensure!(body.len() >= 4 + meta_len, "Payload upload terpotong.");
    let meta: FileUploadMeta =
        serde_json::from_slice(&body[4..4 + meta_len]).context("Metadata upload tidak valid.")?;
    Ok((meta, &body[4 + meta_len..]))
}

pub(crate) async fn sweep_stale_file_sessions(sessions: &Arc<Mutex<HashMap<String, ActiveFileSession>>>) {
    let expired: Vec<ActiveFileSession> = {
        let mut guard = sessions.lock().await;
        let now = Instant::now();
        let keys: Vec<String> = guard
            .iter()
            .filter(|(_, s)| now.duration_since(s.last_used) > FILE_SESSION_TTL)
            .map(|(k, _)| k.clone())
            .collect();
        keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
    };
    if !expired.is_empty() {
        tokio::spawn(async move {
            for session in expired {
                let backend = session.backend;
                if let Ok(inner) = Arc::try_unwrap(backend) {
                    inner.into_inner().close().await;
                }
            }
        });
    }
}

pub(crate) fn map_connect_error(error: &anyhow::Error) -> (axum::http::StatusCode, String) {
    if let Some(failure) = error.chain().find_map(|cause| cause.downcast_ref::<SshTunnelFailure>()) {
        let (status, msg) = failure.status_and_message();
        return (status, msg.to_string());
    }
    (axum::http::StatusCode::BAD_GATEWAY, format!("{error:#}"))
}

#[cfg(test)]
mod tests {
    use super::parse_file_upload_envelope;

    #[test]
    fn parses_file_upload_envelope_correctly() {
        let meta = br#"{"token":"abc123","path":"/uploads","fileName":"report.csv"}"#;
        let mut buf = Vec::new();
        buf.extend_from_slice(&(meta.len() as u32).to_be_bytes());
        buf.extend_from_slice(meta);
        buf.extend_from_slice(b"col1,col2\n1,2\n");
        let (parsed, payload) = parse_file_upload_envelope(&buf).unwrap();
        assert_eq!(parsed.token, "abc123");
        assert_eq!(parsed.path, "/uploads");
        assert_eq!(parsed.file_name, "report.csv");
        assert_eq!(payload, b"col1,col2\n1,2\n");
    }

    #[test]
    fn download_progress_tracks_bytes_and_resets_cleanly() {
        let progress = super::DownloadProgress::default();
        assert!(!progress.snapshot().active);
        progress.start(0);
        progress.set_total_if_unset(4096);
        progress.add_bytes(1024);
        progress.add_bytes(512);
        assert_eq!(
            progress.snapshot(),
            super::DownloadProgressSnapshot {
                active: true,
                loaded_bytes: 1536,
                total_bytes: 4096,
            }
        );
        progress.finish();
        assert_eq!(progress.snapshot().active, false);
        assert_eq!(progress.snapshot().loaded_bytes, 1536);
    }

    #[test]
    fn resolve_unique_save_path_avoids_overwrite_collisions() {
        let dir = std::env::temp_dir().join(format!(
            "shellcrab-save-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let first = super::resolve_unique_save_path(&dir, "report.csv");
        assert_eq!(first, dir.join("report.csv"));
        std::fs::write(&first, b"a").unwrap();

        let second = super::resolve_unique_save_path(&dir, "report.csv");
        assert_eq!(second, dir.join("report (1).csv"));
        std::fs::write(&second, b"b").unwrap();

        let third = super::resolve_unique_save_path(&dir, "report.csv");
        assert_eq!(third, dir.join("report (2).csv"));

        let no_ext = super::resolve_unique_save_path(&dir, "README");
        std::fs::write(&no_ext, b"c").unwrap();
        assert_eq!(
            super::resolve_unique_save_path(&dir, "README"),
            dir.join("README (1)")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_transfer_id_and_part_path_reject_traversal() {
        assert_eq!(super::sanitize_transfer_id("../abc_123"), Some("abc_123".into()));
        assert_eq!(super::sanitize_transfer_id("///"), None);
        assert_eq!(super::sanitize_transfer_id("tr-9f8e-7d6c"), Some("tr-9f8e-7d6c".into()));

        let folder = std::path::Path::new("D:\\Downloads");
        let p = super::resolve_download_part_path(Some(folder), "tr_001").unwrap();
        assert_eq!(p, folder.join(".shellcrab-tr_001.part"));
        assert!(super::resolve_download_part_path(Some(folder), "!!").is_none());
    }

    #[tokio::test]
    async fn part_file_sink_supports_multi_gb_disk_limits_and_resume() {
        let dir = std::env::temp_dir().join(format!(
            "shellcrab-part-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let part = dir.join(".shellcrab-large.part");
        let mut sink = super::DownloadSink::open_part(&part, 0, super::MAX_DISK_DOWNLOAD_BYTES)
            .await
            .unwrap();
        assert_eq!(sink.max_bytes(), 16 * 1024 * 1024 * 1024);
        sink.write_chunk(b"hello-").await.unwrap();
        sink.flush().await.unwrap();
        drop(sink);

        let existing = tokio::fs::metadata(&part).await.unwrap().len();
        assert_eq!(existing, 6);
        let mut resumed =
            super::DownloadSink::open_part(&part, existing, super::MAX_DISK_DOWNLOAD_BYTES)
                .await
                .unwrap();
        resumed.write_chunk(b"world").await.unwrap();
        resumed.flush().await.unwrap();
        assert_eq!(resumed.written_bytes(), 11);
        drop(resumed);

        assert_eq!(tokio::fs::read(&part).await.unwrap(), b"hello-world");
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
