use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, OwnedSemaphorePermit};

use crate::{
    SshTunnelFailure,
    ftp_client::{FtpSecurity, FtpSession},
    normalize_host,
    s3_client::{S3Session, normalize_s3_key, normalize_s3_prefix},
    sanitize_remote_filename,
    sftp_client::{SftpSession, join_posix_path, normalize_posix_path},
    webdav_client::WebDavSession,
};

pub(crate) const MAX_FILE_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;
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
}

pub(crate) enum FileSessionBackend {
    Sftp(SftpSession),
    Ftp(FtpSession),
    WebDav(WebDavSession),
    S3(S3Session),
}

pub(crate) struct ActiveFileSession {
    pub backend: Arc<Mutex<FileSessionBackend>>,
    pub last_used: Instant,
    pub _permit: OwnedSemaphorePermit,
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

    pub(crate) async fn download(&mut self, path: &str) -> Result<Vec<u8>> {
        match self {
            Self::Sftp(sftp) => sftp.download(path, MAX_FILE_DOWNLOAD_BYTES).await,
            Self::Ftp(ftp) => ftp.download(path, MAX_FILE_DOWNLOAD_BYTES).await,
            Self::WebDav(dav) => dav.download(path, MAX_FILE_DOWNLOAD_BYTES).await,
            Self::S3(s3) => s3.download(path, MAX_FILE_DOWNLOAD_BYTES).await,
        }
    }

    pub(crate) async fn upload(&mut self, dir: &str, file_name: &str, data: &[u8]) -> Result<String> {
        match self {
            Self::Sftp(sftp) => sftp.upload(dir, file_name, data).await,
            Self::Ftp(ftp) => ftp.upload(dir, file_name, data).await,
            Self::WebDav(dav) => dav.upload(dir, file_name, data).await,
            Self::S3(s3) => s3.upload(dir, file_name, data).await,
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
}
