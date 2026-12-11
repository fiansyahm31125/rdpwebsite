use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

use crate::{
    SshClientHandler, SshTunnelFailure, open_ssh_client_with_key,
    remote_files::{DownloadProgress, DownloadSink, MAX_FILE_DOWNLOAD_BYTES, RemoteFileEntry},
};

const SSH_FXP_INIT: u8 = 1;
const SSH_FXP_VERSION: u8 = 2;
const SSH_FXP_OPEN: u8 = 3;
const SSH_FXP_CLOSE: u8 = 4;
const SSH_FXP_READ: u8 = 5;
const SSH_FXP_WRITE: u8 = 6;
const SSH_FXP_OPENDIR: u8 = 11;
const SSH_FXP_READDIR: u8 = 12;
const SSH_FXP_REMOVE: u8 = 13;
const SSH_FXP_MKDIR: u8 = 14;
const SSH_FXP_RMDIR: u8 = 15;
const SSH_FXP_REALPATH: u8 = 16;
const SSH_FXP_STAT: u8 = 17;
const SSH_FXP_RENAME: u8 = 18;
const SSH_FXP_STATUS: u8 = 101;
const SSH_FXP_HANDLE: u8 = 102;
const SSH_FXP_DATA: u8 = 103;
const SSH_FXP_NAME: u8 = 104;
const SSH_FXP_ATTRS: u8 = 105;

const SSH_FX_OK: u32 = 0;
const SSH_FX_EOF: u32 = 1;

const SSH_FXF_READ: u32 = 0x0000_0001;
const SSH_FXF_WRITE: u32 = 0x0000_0002;
const SSH_FXF_CREAT: u32 = 0x0000_0008;
const SSH_FXF_TRUNC: u32 = 0x0000_0010;

const SSH_FILEXFER_ATTR_SIZE: u32 = 0x0000_0001;
const SSH_FILEXFER_ATTR_UIDGID: u32 = 0x0000_0002;
const SSH_FILEXFER_ATTR_PERMISSIONS: u32 = 0x0000_0004;
const SSH_FILEXFER_ATTR_ACMODTIME: u32 = 0x0000_0008;
const SSH_FILEXFER_ATTR_EXTENDED: u32 = 0x8000_0000;

const MAX_PACKET_BYTES: usize = 8 * 1024 * 1024;
const CHUNK_SIZE: usize = 32 * 1024;

#[derive(Debug, Clone, Default)]
struct SftpAttrs {
    size: u64,
    permissions: Option<u32>,
    mtime: Option<u32>,
}

impl SftpAttrs {
    fn is_dir(&self) -> bool {
        self.permissions
            .is_some_and(|mode| (mode & 0o170000) == 0o040000)
    }

    fn is_symlink(&self) -> bool {
        self.permissions
            .is_some_and(|mode| (mode & 0o170000) == 0o120000)
    }
}

pub(crate) fn format_unix_mode(mode: u32) -> String {
    let ftype = match mode & 0o170000 {
        0o040000 => 'd',
        0o120000 => 'l',
        0o100000 => '-',
        0o020000 => 'c',
        0o060000 => 'b',
        0o010000 => 'p',
        0o140000 => 's',
        _ => '-',
    };
    let bit = |mask: u32, ch: char| if mode & mask != 0 { ch } else { '-' };
    format!(
        "{}{}{}{}{}{}{}{}{}{}",
        ftype,
        bit(0o400, 'r'),
        bit(0o200, 'w'),
        bit(0o100, 'x'),
        bit(0o040, 'r'),
        bit(0o020, 'w'),
        bit(0o010, 'x'),
        bit(0o004, 'r'),
        bit(0o002, 'w'),
        bit(0o001, 'x')
    )
}

pub(crate) fn normalize_posix_path(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return "/".to_string();
    }
    let is_abs = trimmed.starts_with('/');
    let mut stack: Vec<&str> = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            stack.pop();
        } else {
            stack.push(seg);
        }
    }
    if stack.is_empty() {
        "/".to_string()
    } else if is_abs {
        format!("/{}", stack.join("/"))
    } else {
        stack.join("/")
    }
}

pub(crate) fn join_posix_path(dir: &str, name: &str) -> String {
    let base = dir.trim_end_matches('/');
    let clean_name = name.trim_matches('/');
    if base.is_empty() {
        format!("/{clean_name}")
    } else {
        format!("{base}/{clean_name}")
    }
}

fn format_sftp_status_error(code: u32, message: &str) -> anyhow::Error {
    let translated = match code {
        2 => "File atau folder tidak ditemukan.",
        3 => "Izin ditolak oleh server SFTP.",
        4 => "Operasi SFTP gagal dijalankan.",
        5 => "Format permintaan SFTP tidak valid.",
        6 => "Koneksi atau handle SFTP terputus.",
        7 => "Koneksi SFTP terputus.",
        8 => "Operasi tidak didukung server SFTP.",
        _ => "Terjadi kesalahan SFTP.",
    };
    let trimmed = message.trim();
    if trimmed.is_empty() {
        anyhow::anyhow!("{translated} (kode {code})")
    } else {
        anyhow::anyhow!("{translated} ({trimmed})")
    }
}

fn push_string(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_u32(&mut self) -> Result<u32> {
        ensure!(self.pos + 4 <= self.data.len(), "Paket SFTP terpotong (u32).");
        let v = u32::from_be_bytes(self.data[self.pos..self.pos + 4].try_into()?);
        self.pos += 4;
        Ok(v)
    }

    fn read_u64(&mut self) -> Result<u64> {
        ensure!(self.pos + 8 <= self.data.len(), "Paket SFTP terpotong (u64).");
        let v = u64::from_be_bytes(self.data[self.pos..self.pos + 8].try_into()?);
        self.pos += 8;
        Ok(v)
    }

    fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.read_u32()? as usize;
        ensure!(
            self.pos + len <= self.data.len(),
            "Paket SFTP terpotong (bytes)."
        );
        let slice = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    fn read_string(&mut self) -> Result<String> {
        let bytes = self.read_bytes()?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }

    fn read_attrs(&mut self) -> Result<SftpAttrs> {
        let flags = self.read_u32()?;
        let mut attrs = SftpAttrs::default();
        if flags & SSH_FILEXFER_ATTR_SIZE != 0 {
            attrs.size = self.read_u64()?;
        }
        if flags & SSH_FILEXFER_ATTR_UIDGID != 0 {
            let _uid = self.read_u32()?;
            let _gid = self.read_u32()?;
        }
        if flags & SSH_FILEXFER_ATTR_PERMISSIONS != 0 {
            attrs.permissions = Some(self.read_u32()?);
        }
        if flags & SSH_FILEXFER_ATTR_ACMODTIME != 0 {
            let _atime = self.read_u32()?;
            attrs.mtime = Some(self.read_u32()?);
        }
        if flags & SSH_FILEXFER_ATTR_EXTENDED != 0 {
            let count = self.read_u32()?;
            for _ in 0..count.min(64) {
                let _ = self.read_bytes()?;
                let _ = self.read_bytes()?;
            }
        }
        Ok(attrs)
    }
}

pub(crate) struct SftpTransport<S> {
    stream: S,
    next_id: u32,
}

impl<S> SftpTransport<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pub(crate) fn new(stream: S) -> Self {
        Self { stream, next_id: 1 }
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    async fn write_packet(&mut self, pkt_type: u8, body: &[u8]) -> Result<()> {
        let total_len = 1 + body.len();
        ensure!(total_len <= MAX_PACKET_BYTES, "Paket SFTP terlalu besar.");
        let mut frame = Vec::with_capacity(4 + total_len);
        frame.extend_from_slice(&(total_len as u32).to_be_bytes());
        frame.push(pkt_type);
        frame.extend_from_slice(body);
        timeout(Duration::from_secs(30), self.stream.write_all(&frame))
            .await
            .context("Timeout mengirim perintah ke server SFTP.")??;
        timeout(Duration::from_secs(30), self.stream.flush())
            .await
            .context("Timeout flush data SFTP.")??;
        Ok(())
    }

    async fn read_packet(&mut self) -> Result<(u8, Vec<u8>)> {
        let mut len_buf = [0u8; 4];
        timeout(Duration::from_secs(30), self.stream.read_exact(&mut len_buf))
            .await
            .context("Timeout menunggu respons dari server SFTP.")??;
        let len = u32::from_be_bytes(len_buf) as usize;
        ensure!(
            len >= 1 && len <= MAX_PACKET_BYTES,
            "Ukuran paket SFTP tidak valid ({len} byte)."
        );
        let mut buf = vec![0u8; len];
        timeout(Duration::from_secs(60), self.stream.read_exact(&mut buf))
            .await
            .context("Timeout membaca respons dari server SFTP.")??;
        let pkt_type = buf.remove(0);
        Ok((pkt_type, buf))
    }

    pub(crate) async fn init(&mut self) -> Result<u32> {
        self.write_packet(SSH_FXP_INIT, &3u32.to_be_bytes()).await?;
        let (pkt_type, payload) = self.read_packet().await?;
        ensure!(
            pkt_type == SSH_FXP_VERSION,
            "Server tidak mengembalikan SSH_FXP_VERSION (diterima tipe {pkt_type})."
        );
        let mut cur = Cursor::new(&payload);
        cur.read_u32()
    }

    async fn request_expect_status(&mut self, pkt_type: u8, payload: Vec<u8>) -> Result<(u32, String)> {
        let id = self.alloc_id();
        let mut body = Vec::with_capacity(4 + payload.len());
        body.extend_from_slice(&id.to_be_bytes());
        body.extend_from_slice(&payload);
        self.write_packet(pkt_type, &body).await?;
        let (resp_type, resp_body) = self.read_packet().await?;
        let mut cur = Cursor::new(&resp_body);
        let resp_id = cur.read_u32()?;
        ensure!(resp_id == id, "ID paket SFTP tidak cocok.");
        ensure!(
            resp_type == SSH_FXP_STATUS,
            "Respons SFTP tidak terduga (tipe {resp_type})."
        );
        let code = cur.read_u32()?;
        let msg = cur.read_string().unwrap_or_default();
        Ok((code, msg))
    }

    async fn expect_ok(&mut self, pkt_type: u8, payload: Vec<u8>) -> Result<()> {
        let (code, msg) = self.request_expect_status(pkt_type, payload).await?;
        if code != SSH_FX_OK {
            return Err(format_sftp_status_error(code, &msg));
        }
        Ok(())
    }

    pub(crate) async fn realpath(&mut self, path: &str) -> Result<String> {
        let id = self.alloc_id();
        let mut body = Vec::with_capacity(8 + path.len());
        body.extend_from_slice(&id.to_be_bytes());
        push_string(&mut body, path.as_bytes());
        self.write_packet(SSH_FXP_REALPATH, &body).await?;
        let (resp_type, resp_body) = self.read_packet().await?;
        let mut cur = Cursor::new(&resp_body);
        let resp_id = cur.read_u32()?;
        ensure!(resp_id == id, "ID paket SFTP tidak cocok.");
        match resp_type {
            SSH_FXP_NAME => {
                let count = cur.read_u32()?;
                ensure!(count >= 1, "REALPATH SFTP mengembalikan hasil kosong.");
                cur.read_string()
            }
            SSH_FXP_STATUS => {
                let code = cur.read_u32()?;
                let msg = cur.read_string().unwrap_or_default();
                Err(format_sftp_status_error(code, &msg))
            }
            other => bail!("Respons REALPATH SFTP tidak terduga ({other})."),
        }
    }

    async fn stat(&mut self, path: &str) -> Result<SftpAttrs> {
        let id = self.alloc_id();
        let mut body = Vec::with_capacity(8 + path.len());
        body.extend_from_slice(&id.to_be_bytes());
        push_string(&mut body, path.as_bytes());
        self.write_packet(SSH_FXP_STAT, &body).await?;
        let (resp_type, resp_body) = self.read_packet().await?;
        let mut cur = Cursor::new(&resp_body);
        let resp_id = cur.read_u32()?;
        ensure!(resp_id == id, "ID paket SFTP tidak cocok.");
        match resp_type {
            SSH_FXP_ATTRS => cur.read_attrs(),
            SSH_FXP_STATUS => {
                let code = cur.read_u32()?;
                let msg = cur.read_string().unwrap_or_default();
                Err(format_sftp_status_error(code, &msg))
            }
            other => bail!("Respons STAT SFTP tidak terduga ({other})."),
        }
    }

    async fn opendir(&mut self, path: &str) -> Result<Vec<u8>> {
        let id = self.alloc_id();
        let mut body = Vec::with_capacity(8 + path.len());
        body.extend_from_slice(&id.to_be_bytes());
        push_string(&mut body, path.as_bytes());
        self.write_packet(SSH_FXP_OPENDIR, &body).await?;
        let (resp_type, resp_body) = self.read_packet().await?;
        let mut cur = Cursor::new(&resp_body);
        let resp_id = cur.read_u32()?;
        ensure!(resp_id == id, "ID paket SFTP tidak cocok.");
        match resp_type {
            SSH_FXP_HANDLE => Ok(cur.read_bytes()?.to_vec()),
            SSH_FXP_STATUS => {
                let code = cur.read_u32()?;
                let msg = cur.read_string().unwrap_or_default();
                Err(format_sftp_status_error(code, &msg))
            }
            other => bail!("Respons OPENDIR SFTP tidak terduga ({other})."),
        }
    }

    async fn close_handle(&mut self, handle: &[u8]) {
        let mut payload = Vec::with_capacity(4 + handle.len());
        push_string(&mut payload, handle);
        let _ = self.request_expect_status(SSH_FXP_CLOSE, payload).await;
    }

    pub(crate) async fn list(&mut self, dir_path: &str) -> Result<Vec<RemoteFileEntry>> {
        let clean_dir = normalize_posix_path(dir_path);
        let handle = self.opendir(&clean_dir).await?;
        let mut raw_entries: Vec<(String, SftpAttrs)> = Vec::new();
        let mut list_err: Option<anyhow::Error> = None;

        loop {
            let id = self.alloc_id();
            let mut body = Vec::with_capacity(8 + handle.len());
            body.extend_from_slice(&id.to_be_bytes());
            push_string(&mut body, &handle);
            if let Err(err) = self.write_packet(SSH_FXP_READDIR, &body).await {
                list_err = Some(err);
                break;
            }
            let (resp_type, resp_body) = match self.read_packet().await {
                Ok(pkt) => pkt,
                Err(err) => {
                    list_err = Some(err);
                    break;
                }
            };
            let mut cur = Cursor::new(&resp_body);
            let Ok(resp_id) = cur.read_u32() else {
                list_err = Some(anyhow::anyhow!("Respons READDIR SFTP tidak valid."));
                break;
            };
            if resp_id != id {
                list_err = Some(anyhow::anyhow!("ID paket READDIR SFTP tidak cocok."));
                break;
            }
            match resp_type {
                SSH_FXP_NAME => {
                    let count = cur.read_u32().unwrap_or(0);
                    if count == 0 {
                        break;
                    }
                    for _ in 0..count {
                        let name = match cur.read_string() {
                            Ok(v) => v,
                            Err(err) => {
                                list_err = Some(err);
                                break;
                            }
                        };
                        let _longname = match cur.read_string() {
                            Ok(v) => v,
                            Err(err) => {
                                list_err = Some(err);
                                break;
                            }
                        };
                        let attrs = match cur.read_attrs() {
                            Ok(v) => v,
                            Err(err) => {
                                list_err = Some(err);
                                break;
                            }
                        };
                        raw_entries.push((name, attrs));
                    }
                    if list_err.is_some() {
                        break;
                    }
                }
                SSH_FXP_STATUS => {
                    let code = cur.read_u32().unwrap_or(4);
                    let msg = cur.read_string().unwrap_or_default();
                    if code == SSH_FX_EOF {
                        break;
                    }
                    list_err = Some(format_sftp_status_error(code, &msg));
                    break;
                }
                other => {
                    list_err = Some(anyhow::anyhow!("Respons READDIR tidak terduga ({other})."));
                    break;
                }
            }
        }

        self.close_handle(&handle).await;
        if let Some(err) = list_err {
            return Err(err);
        }

        let mut out = Vec::with_capacity(raw_entries.len());
        for (name, mut attrs) in raw_entries {
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }
            let full_path = join_posix_path(&clean_dir, &name);
            if attrs.is_symlink()
                && let Ok(target_attrs) = self.stat(&full_path).await
            {
                attrs = target_attrs;
            }
            let is_dir = attrs.is_dir();
            let modified_ms = attrs
                .mtime
                .map(|secs| u64::from(secs) * 1000)
                .unwrap_or(0);
            let modified = attrs.mtime.and_then(|secs| {
                DateTime::<Utc>::from_timestamp(i64::from(secs), 0)
                    .map(|dt| dt.format("%Y-%m-%d %H:%M UTC").to_string())
            });
            let permissions = attrs.permissions.map(format_unix_mode);
            out.push(RemoteFileEntry {
                name,
                path: full_path,
                is_dir,
                size: if is_dir { 0 } else { attrs.size },
                modified,
                modified_ms,
                permissions,
            });
        }
        Ok(out)
    }

    async fn open_file(&mut self, path: &str, pflags: u32) -> Result<Vec<u8>> {
        let id = self.alloc_id();
        let mut body = Vec::with_capacity(16 + path.len());
        body.extend_from_slice(&id.to_be_bytes());
        push_string(&mut body, path.as_bytes());
        body.extend_from_slice(&pflags.to_be_bytes());
        body.extend_from_slice(&0u32.to_be_bytes()); // empty attrs flags
        self.write_packet(SSH_FXP_OPEN, &body).await?;
        let (resp_type, resp_body) = self.read_packet().await?;
        let mut cur = Cursor::new(&resp_body);
        let resp_id = cur.read_u32()?;
        ensure!(resp_id == id, "ID paket OPEN SFTP tidak cocok.");
        match resp_type {
            SSH_FXP_HANDLE => Ok(cur.read_bytes()?.to_vec()),
            SSH_FXP_STATUS => {
                let code = cur.read_u32()?;
                let msg = cur.read_string().unwrap_or_default();
                Err(format_sftp_status_error(code, &msg))
            }
            other => bail!("Respons OPEN SFTP tidak terduga ({other})."),
        }
    }

    #[cfg(test)]
    pub(crate) async fn download(&mut self, path: &str, max_bytes: usize) -> Result<Vec<u8>> {
        self.download_with_progress(path, max_bytes, None).await
    }

    #[cfg(test)]
    pub(crate) async fn download_with_progress(
        &mut self,
        path: &str,
        max_bytes: usize,
        progress: Option<&DownloadProgress>,
    ) -> Result<Vec<u8>> {
        let mut sink = DownloadSink::memory(max_bytes);
        self.download_into_sink(path, 0, progress, &mut sink).await?;
        Ok(sink.into_memory_vec())
    }

    pub(crate) async fn download_into_sink(
        &mut self,
        path: &str,
        start_offset: u64,
        progress: Option<&DownloadProgress>,
        sink: &mut DownloadSink,
    ) -> Result<()> {
        let clean = normalize_posix_path(path);
        let handle = self.open_file(&clean, SSH_FXF_READ).await?;
        let mut offset: u64 = start_offset;
        let mut err_slot: Option<anyhow::Error> = None;

        loop {
            let id = self.alloc_id();
            let mut body = Vec::with_capacity(20 + handle.len());
            body.extend_from_slice(&id.to_be_bytes());
            push_string(&mut body, &handle);
            body.extend_from_slice(&offset.to_be_bytes());
            body.extend_from_slice(&(CHUNK_SIZE as u32).to_be_bytes());
            if let Err(err) = self.write_packet(SSH_FXP_READ, &body).await {
                err_slot = Some(err);
                break;
            }
            let (resp_type, resp_body) = match self.read_packet().await {
                Ok(pkt) => pkt,
                Err(err) => {
                    err_slot = Some(err);
                    break;
                }
            };
            let mut cur = Cursor::new(&resp_body);
            let Ok(resp_id) = cur.read_u32() else {
                err_slot = Some(anyhow::anyhow!("Respons READ SFTP tidak valid."));
                break;
            };
            if resp_id != id {
                err_slot = Some(anyhow::anyhow!("ID paket READ SFTP tidak cocok."));
                break;
            }
            match resp_type {
                SSH_FXP_DATA => {
                    let chunk = match cur.read_bytes() {
                        Ok(c) => c,
                        Err(err) => {
                            err_slot = Some(err);
                            break;
                        }
                    };
                    if chunk.is_empty() {
                        break;
                    }
                    if let Err(err) = sink.write_chunk(chunk).await {
                        err_slot = Some(err);
                        break;
                    }
                    offset = offset.saturating_add(chunk.len() as u64);
                    if let Some(p) = progress {
                        p.add_bytes(chunk.len());
                    }
                }
                SSH_FXP_STATUS => {
                    let code = cur.read_u32().unwrap_or(4);
                    let msg = cur.read_string().unwrap_or_default();
                    if code == SSH_FX_EOF {
                        break;
                    }
                    err_slot = Some(format_sftp_status_error(code, &msg));
                    break;
                }
                other => {
                    err_slot = Some(anyhow::anyhow!("Respons READ SFTP tidak terduga ({other})."));
                    break;
                }
            }
        }

        let flush_res = sink.flush().await;
        self.close_handle(&handle).await;
        if let Some(err) = err_slot {
            return Err(err);
        }
        flush_res?;
        Ok(())
    }

    #[cfg(test)]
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
        let full_path = join_posix_path(&normalize_posix_path(dir), file_name);
        let mut start_offset = 0usize;
        if resume
            && let Ok(attrs) = self.stat(&full_path).await
            && !attrs.is_dir()
        {
            if attrs.size == data.len() as u64 {
                if let Some(p) = progress {
                    p.set_loaded(attrs.size);
                }
                return Ok(full_path);
            }
            if attrs.size > 0 && (attrs.size as usize) < data.len() {
                start_offset = attrs.size as usize;
                if let Some(p) = progress {
                    p.set_loaded(attrs.size);
                }
            }
        }

        let pflags = if start_offset > 0 {
            SSH_FXF_WRITE | SSH_FXF_CREAT
        } else {
            SSH_FXF_WRITE | SSH_FXF_CREAT | SSH_FXF_TRUNC
        };
        let handle = self.open_file(&full_path, pflags).await?;
        let mut offset: u64 = start_offset as u64;
        let mut write_err: Option<anyhow::Error> = None;

        for chunk in data[start_offset..].chunks(CHUNK_SIZE) {
            let mut payload = Vec::with_capacity(16 + handle.len() + chunk.len());
            push_string(&mut payload, &handle);
            payload.extend_from_slice(&offset.to_be_bytes());
            push_string(&mut payload, chunk);
            if let Err(err) = self.expect_ok(SSH_FXP_WRITE, payload).await {
                write_err = Some(err);
                break;
            }
            offset = offset.saturating_add(chunk.len() as u64);
            if let Some(p) = progress {
                p.add_bytes(chunk.len());
            }
        }

        self.close_handle(&handle).await;
        if let Some(err) = write_err {
            return Err(err);
        }
        Ok(full_path)
    }

    pub(crate) async fn mkdir(&mut self, path: &str) -> Result<()> {
        let clean = normalize_posix_path(path);
        let mut payload = Vec::with_capacity(8 + clean.len());
        push_string(&mut payload, clean.as_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes()); // empty attrs
        self.expect_ok(SSH_FXP_MKDIR, payload).await
    }

    pub(crate) async fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let from_clean = normalize_posix_path(from);
        let to_clean = normalize_posix_path(to);
        let mut payload = Vec::with_capacity(8 + from_clean.len() + to_clean.len());
        push_string(&mut payload, from_clean.as_bytes());
        push_string(&mut payload, to_clean.as_bytes());
        self.expect_ok(SSH_FXP_RENAME, payload).await
    }

    pub(crate) async fn delete(&mut self, path: &str, is_dir: bool) -> Result<()> {
        let clean = normalize_posix_path(path);
        let mut payload = Vec::with_capacity(4 + clean.len());
        push_string(&mut payload, clean.as_bytes());
        let pkt = if is_dir {
            SSH_FXP_RMDIR
        } else {
            SSH_FXP_REMOVE
        };
        self.expect_ok(pkt, payload).await
    }
}

pub(crate) struct SftpSession {
    handle: Arc<russh::client::Handle<SshClientHandler>>,
    transport: SftpTransport<russh::ChannelStream<russh::client::Msg>>,
    pub(crate) root_path: String,
    pub(crate) fingerprint: String,
}

impl SftpSession {
    pub(crate) async fn connect(
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        private_key: &str,
        fingerprint: &str,
        initial_path: &str,
    ) -> Result<Self> {
        let (handle, observed_fp) = open_ssh_client_with_key(
            host,
            port,
            username,
            password,
            private_key,
            fingerprint,
        )
        .await?;

        let open_res = async {
            let channel = timeout(Duration::from_secs(12), handle.channel_open_session())
                .await
                .map_err(|_| {
                    anyhow::Error::new(SshTunnelFailure::Timeout("Membuka sesi SFTP timeout."))
                })?
                .map_err(|error| {
                    anyhow::Error::new(error).context(SshTunnelFailure::BadGateway(
                        "Gagal membuka channel SSH untuk SFTP.",
                    ))
                })?;

            timeout(Duration::from_secs(10), channel.request_subsystem(true, "sftp"))
                .await
                .map_err(|_| {
                    anyhow::Error::new(SshTunnelFailure::Timeout(
                        "Permintaan subsistem SFTP timeout.",
                    ))
                })?
                .map_err(|error| {
                    anyhow::Error::new(error).context(SshTunnelFailure::BadGateway(
                        "Server SSH menolak subsistem SFTP.",
                    ))
                })?;

            let mut transport = SftpTransport::new(channel.into_stream());
            let _version = transport.init().await?;
            let target = if initial_path.trim().is_empty() {
                "."
            } else {
                initial_path.trim()
            };
            let resolved = match transport.realpath(target).await {
                Ok(p) => normalize_posix_path(&p),
                Err(_) if target != "." => {
                    normalize_posix_path(&transport.realpath(".").await.unwrap_or_else(|_| "/".into()))
                }
                Err(err) => return Err(err),
            };
            Ok::<(SftpTransport<_>, String), anyhow::Error>((transport, resolved))
        }
        .await;

        match open_res {
            Ok((transport, root_path)) => Ok(Self {
                handle: Arc::new(handle),
                transport,
                root_path,
                fingerprint: observed_fp,
            }),
            Err(error) => {
                let _ = handle
                    .disconnect(russh::Disconnect::ByApplication, "", "en")
                    .await;
                Err(error)
            }
        }
    }

    pub(crate) async fn list(&mut self, path: &str) -> Result<(String, Vec<RemoteFileEntry>)> {
        let normalized = normalize_posix_path(path);
        let resolved = self
            .transport
            .realpath(&normalized)
            .await
            .map(|p| normalize_posix_path(&p))
            .unwrap_or(normalized);
        let entries = self.transport.list(&resolved).await?;
        Ok((resolved, entries))
    }

    pub(crate) async fn download_into_sink(
        &mut self,
        path: &str,
        offset: u64,
        progress: Option<&DownloadProgress>,
        sink: &mut DownloadSink,
    ) -> Result<()> {
        self.transport
            .download_into_sink(path, offset, progress, sink)
            .await
    }

    pub(crate) async fn upload_with_resume(
        &mut self,
        dir: &str,
        file_name: &str,
        data: &[u8],
        resume: bool,
        progress: Option<&DownloadProgress>,
    ) -> Result<String> {
        let _ = MAX_FILE_DOWNLOAD_BYTES;
        self.transport
            .upload_with_resume(dir, file_name, data, resume, progress)
            .await
    }

    pub(crate) async fn mkdir(&mut self, path: &str) -> Result<()> {
        self.transport.mkdir(path).await
    }

    pub(crate) async fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        self.transport.rename(from, to).await
    }

    pub(crate) async fn delete(&mut self, path: &str, is_dir: bool) -> Result<()> {
        self.transport.delete(path, is_dir).await
    }

    pub(crate) async fn disconnect(self) {
        let _ = self
            .handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{
        Cursor, SSH_FILEXFER_ATTR_ACMODTIME, SSH_FILEXFER_ATTR_PERMISSIONS, SSH_FILEXFER_ATTR_SIZE,
        SSH_FX_EOF, SSH_FX_OK, SSH_FXP_ATTRS, SSH_FXP_CLOSE, SSH_FXP_DATA, SSH_FXP_HANDLE,
        SSH_FXP_INIT, SSH_FXP_MKDIR, SSH_FXP_NAME, SSH_FXP_OPEN, SSH_FXP_OPENDIR, SSH_FXP_READ,
        SSH_FXP_READDIR, SSH_FXP_REALPATH, SSH_FXP_REMOVE, SSH_FXP_RENAME, SSH_FXP_STAT,
        SSH_FXP_STATUS, SSH_FXP_VERSION, SSH_FXP_WRITE, format_unix_mode, join_posix_path, normalize_posix_path,
        push_string, SftpTransport,
    };

    const SSH_FX_NO_SUCH_FILE_LOCAL: u32 = 2;

    async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R) -> Option<(u8, Vec<u8>)> {
        let mut len = [0u8; 4];
        r.read_exact(&mut len).await.ok()?;
        let n = u32::from_be_bytes(len) as usize;
        let mut buf = vec![0u8; n];
        r.read_exact(&mut buf).await.ok()?;
        let t = buf.remove(0);
        Some((t, buf))
    }

    async fn send_frame<W: AsyncWriteExt + Unpin>(w: &mut W, t: u8, body: &[u8]) {
        let len = (1 + body.len()) as u32;
        w.write_all(&len.to_be_bytes()).await.unwrap();
        w.write_all(&[t]).await.unwrap();
        w.write_all(body).await.unwrap();
        w.flush().await.unwrap();
    }

    #[test]
    fn posix_paths_and_mode_formatting_work() {
        assert_eq!(normalize_posix_path(""), "/");
        assert_eq!(normalize_posix_path("/home/alice/../bob//docs/"), "/home/bob/docs");
        assert_eq!(normalize_posix_path("/../etc"), "/etc");
        assert_eq!(join_posix_path("/", "note.txt"), "/note.txt");
        assert_eq!(join_posix_path("/home/bob", "file.bin"), "/home/bob/file.bin");
        assert_eq!(format_unix_mode(0o040755), "drwxr-xr-x");
        assert_eq!(format_unix_mode(0o100644), "-rw-r--r--");
        let _ = SSH_FX_NO_SUCH_FILE_LOCAL;
    }

    #[tokio::test]
    async fn sftp_transport_roundtrips_all_operations_against_duplex_mock() {
        let (client_stream, mut server_stream) = tokio::io::duplex(64 * 1024);

        let server_task = tokio::spawn(async move {
            let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
            files.insert("/home/user/hello.txt".into(), b"hello-sftp".to_vec());
            let mut dirs: Vec<String> = vec!["/home/user/docs".into()];
            let mut readdir_done = false;
            let mut read_done = false;
            let mut write_buf: Option<(String, Vec<u8>, bool)> = None;

            while let Some((pkt, body)) = read_frame(&mut server_stream).await {
                let mut cur = Cursor::new(&body);
                match pkt {
                    SSH_FXP_INIT => {
                        send_frame(&mut server_stream, SSH_FXP_VERSION, &3u32.to_be_bytes()).await;
                    }
                    SSH_FXP_REALPATH => {
                        let id = cur.read_u32().unwrap();
                        let req = cur.read_string().unwrap();
                        let resolved = if req == "." {
                            "/home/user".to_string()
                        } else {
                            req
                        };
                        let mut out = Vec::new();
                        out.extend_from_slice(&id.to_be_bytes());
                        out.extend_from_slice(&1u32.to_be_bytes());
                        push_string(&mut out, resolved.as_bytes());
                        push_string(&mut out, resolved.as_bytes());
                        out.extend_from_slice(&0u32.to_be_bytes());
                        send_frame(&mut server_stream, SSH_FXP_NAME, &out).await;
                    }
                    SSH_FXP_OPENDIR => {
                        let id = cur.read_u32().unwrap();
                        readdir_done = false;
                        let mut out = Vec::new();
                        out.extend_from_slice(&id.to_be_bytes());
                        push_string(&mut out, b"dir-h");
                        send_frame(&mut server_stream, SSH_FXP_HANDLE, &out).await;
                    }
                    SSH_FXP_READDIR => {
                        let id = cur.read_u32().unwrap();
                        if !readdir_done {
                            readdir_done = true;
                            let mut out = Vec::new();
                            out.extend_from_slice(&id.to_be_bytes());
                            let total = files.len() + dirs.len();
                            out.extend_from_slice(&(total as u32).to_be_bytes());
                            for d in &dirs {
                                let name = d.rsplit('/').next().unwrap();
                                push_string(&mut out, name.as_bytes());
                                push_string(&mut out, name.as_bytes());
                                out.extend_from_slice(
                                    &(SSH_FILEXFER_ATTR_PERMISSIONS | SSH_FILEXFER_ATTR_ACMODTIME)
                                        .to_be_bytes(),
                                );
                                out.extend_from_slice(&0o040755u32.to_be_bytes());
                                out.extend_from_slice(&0u32.to_be_bytes());
                                out.extend_from_slice(&1_700_000_000u32.to_be_bytes());
                            }
                            for (p, data) in &files {
                                let name = p.rsplit('/').next().unwrap();
                                push_string(&mut out, name.as_bytes());
                                push_string(&mut out, name.as_bytes());
                                out.extend_from_slice(
                                    &(SSH_FILEXFER_ATTR_SIZE
                                        | SSH_FILEXFER_ATTR_PERMISSIONS
                                        | SSH_FILEXFER_ATTR_ACMODTIME)
                                        .to_be_bytes(),
                                );
                                out.extend_from_slice(&(data.len() as u64).to_be_bytes());
                                out.extend_from_slice(&0o100644u32.to_be_bytes());
                                out.extend_from_slice(&0u32.to_be_bytes());
                                out.extend_from_slice(&1_700_000_100u32.to_be_bytes());
                            }
                            send_frame(&mut server_stream, SSH_FXP_NAME, &out).await;
                        } else {
                            let mut out = Vec::new();
                            out.extend_from_slice(&id.to_be_bytes());
                            out.extend_from_slice(&SSH_FX_EOF.to_be_bytes());
                            push_string(&mut out, b"EOF");
                            push_string(&mut out, b"");
                            send_frame(&mut server_stream, SSH_FXP_STATUS, &out).await;
                        }
                    }
                    SSH_FXP_STAT => {
                        let id = cur.read_u32().unwrap();
                        let path = cur.read_string().unwrap();
                        if let Some(data) = files.get(&path) {
                            let mut out = Vec::new();
                            out.extend_from_slice(&id.to_be_bytes());
                            out.extend_from_slice(
                                &(SSH_FILEXFER_ATTR_SIZE | SSH_FILEXFER_ATTR_PERMISSIONS)
                                    .to_be_bytes(),
                            );
                            out.extend_from_slice(&(data.len() as u64).to_be_bytes());
                            out.extend_from_slice(&0o100644u32.to_be_bytes());
                            send_frame(&mut server_stream, SSH_FXP_ATTRS, &out).await;
                        } else {
                            let mut out = Vec::new();
                            out.extend_from_slice(&id.to_be_bytes());
                            out.extend_from_slice(&SSH_FX_NO_SUCH_FILE_LOCAL.to_be_bytes());
                            push_string(&mut out, b"missing");
                            push_string(&mut out, b"");
                            send_frame(&mut server_stream, SSH_FXP_STATUS, &out).await;
                        }
                    }
                    SSH_FXP_OPEN => {
                        let id = cur.read_u32().unwrap();
                        let path = cur.read_string().unwrap();
                        let pflags = cur.read_u32().unwrap();
                        read_done = false;
                        if pflags & super::SSH_FXF_WRITE != 0 {
                            let initial = if (pflags & super::SSH_FXF_TRUNC == 0)
                                && files.contains_key(&path)
                            {
                                files[&path].clone()
                            } else {
                                Vec::new()
                            };
                            write_buf = Some((path.clone(), initial, true));
                        } else if !files.contains_key(&path) {
                            let mut out = Vec::new();
                            out.extend_from_slice(&id.to_be_bytes());
                            out.extend_from_slice(&SSH_FX_NO_SUCH_FILE_LOCAL.to_be_bytes());
                            push_string(&mut out, b"missing");
                            push_string(&mut out, b"");
                            send_frame(&mut server_stream, SSH_FXP_STATUS, &out).await;
                            continue;
                        } else {
                            write_buf = Some((path.clone(), files[&path].clone(), false));
                        }
                        let mut out = Vec::new();
                        out.extend_from_slice(&id.to_be_bytes());
                        push_string(&mut out, b"file-h");
                        send_frame(&mut server_stream, SSH_FXP_HANDLE, &out).await;
                    }
                    SSH_FXP_READ => {
                        let id = cur.read_u32().unwrap();
                        let _h = cur.read_bytes().unwrap();
                        let off = cur.read_u64().unwrap() as usize;
                        let _len = cur.read_u32().unwrap();
                        if !read_done {
                            read_done = true;
                            let bytes = write_buf
                                .as_ref()
                                .map(|(_, b, _)| b.get(off..).unwrap_or(&[]).to_vec())
                                .unwrap_or_default();
                            let mut out = Vec::new();
                            out.extend_from_slice(&id.to_be_bytes());
                            push_string(&mut out, &bytes);
                            send_frame(&mut server_stream, SSH_FXP_DATA, &out).await;
                        } else {
                            let mut out = Vec::new();
                            out.extend_from_slice(&id.to_be_bytes());
                            out.extend_from_slice(&SSH_FX_EOF.to_be_bytes());
                            push_string(&mut out, b"EOF");
                            push_string(&mut out, b"");
                            send_frame(&mut server_stream, SSH_FXP_STATUS, &out).await;
                        }
                    }
                    SSH_FXP_WRITE => {
                        let id = cur.read_u32().unwrap();
                        let _h = cur.read_bytes().unwrap();
                        let off = cur.read_u64().unwrap() as usize;
                        let chunk = cur.read_bytes().unwrap();
                        if let Some((_, buf, true)) = &mut write_buf {
                            if off < buf.len() {
                                buf.truncate(off);
                            }
                            buf.extend_from_slice(chunk);
                        }
                        let mut out = Vec::new();
                        out.extend_from_slice(&id.to_be_bytes());
                        out.extend_from_slice(&SSH_FX_OK.to_be_bytes());
                        push_string(&mut out, b"");
                        push_string(&mut out, b"");
                        send_frame(&mut server_stream, SSH_FXP_STATUS, &out).await;
                    }
                    SSH_FXP_CLOSE => {
                        let id = cur.read_u32().unwrap();
                        let h = cur.read_bytes().unwrap();
                        if h == b"file-h"
                            && let Some((p, data, true)) = write_buf.take()
                        {
                            files.insert(p, data);
                        } else if h == b"file-h" {
                            write_buf.take();
                        }
                        let mut out = Vec::new();
                        out.extend_from_slice(&id.to_be_bytes());
                        out.extend_from_slice(&SSH_FX_OK.to_be_bytes());
                        push_string(&mut out, b"");
                        push_string(&mut out, b"");
                        send_frame(&mut server_stream, SSH_FXP_STATUS, &out).await;
                    }
                    SSH_FXP_MKDIR => {
                        let id = cur.read_u32().unwrap();
                        let path = cur.read_string().unwrap();
                        dirs.push(path);
                        let mut out = Vec::new();
                        out.extend_from_slice(&id.to_be_bytes());
                        out.extend_from_slice(&SSH_FX_OK.to_be_bytes());
                        push_string(&mut out, b"");
                        push_string(&mut out, b"");
                        send_frame(&mut server_stream, SSH_FXP_STATUS, &out).await;
                    }
                    SSH_FXP_RENAME => {
                        let id = cur.read_u32().unwrap();
                        let from = cur.read_string().unwrap();
                        let to = cur.read_string().unwrap();
                        if let Some(val) = files.remove(&from) {
                            files.insert(to, val);
                        }
                        let mut out = Vec::new();
                        out.extend_from_slice(&id.to_be_bytes());
                        out.extend_from_slice(&SSH_FX_OK.to_be_bytes());
                        push_string(&mut out, b"");
                        push_string(&mut out, b"");
                        send_frame(&mut server_stream, SSH_FXP_STATUS, &out).await;
                    }
                    SSH_FXP_REMOVE => {
                        let id = cur.read_u32().unwrap();
                        let path = cur.read_string().unwrap();
                        files.remove(&path);
                        let mut out = Vec::new();
                        out.extend_from_slice(&id.to_be_bytes());
                        out.extend_from_slice(&SSH_FX_OK.to_be_bytes());
                        push_string(&mut out, b"");
                        push_string(&mut out, b"");
                        send_frame(&mut server_stream, SSH_FXP_STATUS, &out).await;
                    }
                    _ => {
                        let id = cur.read_u32().unwrap();
                        let mut out = Vec::new();
                        out.extend_from_slice(&id.to_be_bytes());
                        out.extend_from_slice(&0u32.to_be_bytes());
                        send_frame(&mut server_stream, SSH_FXP_ATTRS, &out).await;
                    }
                }
            }
        });

        let mut transport = SftpTransport::new(client_stream);
        assert_eq!(transport.init().await.unwrap(), 3);
        let root = transport.realpath(".").await.unwrap();
        assert_eq!(root, "/home/user");

        let entries = transport.list("/home/user").await.unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|e| e.name == "docs" && e.is_dir));
        assert!(entries.iter().any(|e| e.name == "hello.txt" && !e.is_dir && e.size == 10));

        let bytes = transport.download("/home/user/hello.txt", 1024).await.unwrap();
        assert_eq!(&bytes, b"hello-sftp");

        transport.upload("/home/user", "new.txt", b"new-body").await.unwrap();
        let downloaded = transport.download("/home/user/new.txt", 1024).await.unwrap();
        assert_eq!(&downloaded, b"new-body");

        transport.mkdir("/home/user/sub").await.unwrap();
        transport.rename("/home/user/new.txt", "/home/user/renamed.txt").await.unwrap();
        transport.delete("/home/user/renamed.txt", false).await.unwrap();
        let err = transport.download("/home/user/renamed.txt", 1024).await.unwrap_err();
        assert!(err.to_string().contains("tidak ditemukan"));

        // Resume SFTP download from offset 6 on hello.txt ("hello-sftp" -> "sftp")
        let mut sink = crate::remote_files::DownloadSink::memory(1024);
        sink.write_chunk(b"hello-").await.unwrap();
        let dl_prog = crate::remote_files::DownloadProgress::default();
        dl_prog.start_at(6, 10);
        transport
            .download_into_sink("/home/user/hello.txt", 6, Some(&dl_prog), &mut sink)
            .await
            .unwrap();
        assert_eq!(sink.into_memory_vec(), b"hello-sftp");
        assert_eq!(dl_prog.snapshot().loaded_bytes, 10);

        // Resume SFTP upload from partial remote file without truncating
        transport.upload("/home/user", "resumable.bin", b"abc-").await.unwrap();
        let up_prog = crate::remote_files::DownloadProgress::default();
        up_prog.start(9);
        transport
            .upload_with_resume("/home/user", "resumable.bin", b"abc-12345", true, Some(&up_prog))
            .await
            .unwrap();
        assert_eq!(up_prog.snapshot().loaded_bytes, 9);
        let final_up = transport.download("/home/user/resumable.bin", 1024).await.unwrap();
        assert_eq!(&final_up, b"abc-12345");

        drop(transport);
        let _ = server_task.await;
    }
}
