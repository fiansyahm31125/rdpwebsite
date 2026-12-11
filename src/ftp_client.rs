use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use chrono::NaiveDateTime;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::timeout,
};

use crate::{
    remote_files::{DownloadProgress, DownloadSink, RemoteFileEntry},
    sftp_client::{join_posix_path, normalize_posix_path},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FtpSecurity {
    Plain,
    ExplicitTls,
    ImplicitTls,
}

impl FtpSecurity {
    pub(crate) fn from_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "explicit" | "ftps-explicit" | "ftpes" => Self::ExplicitTls,
            "implicit" | "ftps-implicit" | "ftps" => Self::ImplicitTls,
            _ => Self::Plain,
        }
    }
}

enum FtpStream {
    Plain(BufReader<TcpStream>),
    Tls(Box<BufReader<tokio_rustls::client::TlsStream<TcpStream>>>),
}

impl FtpStream {
    fn from_plain(tcp: TcpStream) -> Self {
        Self::Plain(BufReader::new(tcp))
    }

    fn from_tls(tls: tokio_rustls::client::TlsStream<TcpStream>) -> Self {
        Self::Tls(Box::new(BufReader::new(tls)))
    }

    async fn read_line_bytes(&mut self, buf: &mut Vec<u8>) -> Result<usize> {
        buf.clear();
        let res = match self {
            Self::Plain(reader) => reader.read_until(b'\n', buf).await,
            Self::Tls(reader) => reader.read_until(b'\n', buf).await,
        };
        Ok(res?)
    }

    async fn write_command(&mut self, cmd: &str) -> Result<()> {
        let line = format!("{cmd}\r\n");
        match self {
            Self::Plain(reader) => {
                reader.get_mut().write_all(line.as_bytes()).await?;
                reader.get_mut().flush().await?;
            }
            Self::Tls(reader) => {
                reader.get_mut().write_all(line.as_bytes()).await?;
                reader.get_mut().flush().await?;
            }
        }
        Ok(())
    }

    fn into_plain_tcp(self) -> Result<TcpStream> {
        match self {
            Self::Plain(reader) => Ok(reader.into_inner()),
            Self::Tls(_) => bail!("Koneksi FTP sudah menggunakan TLS."),
        }
    }
}

enum FtpDataStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl FtpDataStream {
    async fn read_all(
        self,
        max_bytes: usize,
        progress: Option<&DownloadProgress>,
    ) -> Result<Vec<u8>> {
        let mut sink = DownloadSink::memory(max_bytes);
        self.read_into_sink(&mut sink, progress).await?;
        Ok(match sink {
            DownloadSink::Memory { data, .. } => data,
            DownloadSink::PartFile { .. } => Vec::new(),
        })
    }

    async fn read_into_sink(
        mut self,
        sink: &mut DownloadSink,
        progress: Option<&DownloadProgress>,
    ) -> Result<()> {
        let mut buf = [0u8; 32 * 1024];
        loop {
            let read_res = timeout(Duration::from_secs(60), async {
                match &mut self {
                    Self::Plain(s) => s.read(&mut buf).await,
                    Self::Tls(s) => s.read(&mut buf).await,
                }
            })
            .await;
            let n = match read_res {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => n,
                Ok(Err(err)) => {
                    let _ = sink.flush().await;
                    return Err(err).context("Koneksi data FTP terputus saat mengunduh.");
                }
                Err(_) => {
                    let _ = sink.flush().await;
                    bail!("Timeout membaca data FTP (koneksi terhenti).");
                }
            };
            if let Err(err) = sink.write_chunk(&buf[..n]).await {
                let _ = sink.flush().await;
                return Err(err);
            }
            if let Some(p) = progress {
                p.add_bytes(n);
            }
        }
        sink.flush().await?;
        Ok(())
    }

    async fn write_all_and_close(
        mut self,
        data: &[u8],
        progress: Option<&DownloadProgress>,
    ) -> Result<()> {
        for chunk in data.chunks(32 * 1024) {
            let res = timeout(Duration::from_secs(60), async {
                match &mut self {
                    Self::Plain(s) => s.write_all(chunk).await,
                    Self::Tls(s) => s.write_all(chunk).await,
                }
            })
            .await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(err)) => return Err(err).context("Koneksi data FTP terputus saat mengunggah."),
                Err(_) => bail!("Timeout mengirim data ke server FTP."),
            }
            if let Some(p) = progress {
                p.add_bytes(chunk.len());
            }
        }
        match &mut self {
            Self::Plain(s) => {
                s.flush().await?;
                s.shutdown().await?;
            }
            Self::Tls(s) => {
                s.flush().await?;
                s.shutdown().await?;
            }
        }
        Ok(())
    }
}

async fn connect_rustls(
    host: &str,
    tcp: TcpStream,
    insecure: bool,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>> {
    let connector = crate::tls_util::build_tokio_tls_connector(insecure)?;
    let server_name = crate::tls_util::server_name_for_host(host)?;
    Ok(connector.connect(server_name, tcp).await?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FtpReply {
    code: u16,
    text: String,
}

async fn read_ftp_reply(stream: &mut FtpStream) -> Result<FtpReply> {
    let mut line_buf = Vec::with_capacity(256);
    let n = timeout(Duration::from_secs(15), stream.read_line_bytes(&mut line_buf))
        .await
        .context("Server FTP tidak merespons (timeout).")??;
    ensure!(n > 0, "Server FTP menutup koneksi.");
    let first = String::from_utf8_lossy(&line_buf)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    let bytes = first.as_bytes();
    ensure!(
        bytes.len() >= 3 && bytes[0..3].iter().all(|b| b.is_ascii_digit()),
        "Respons FTP tidak valid: {first}"
    );
    let code: u16 = first[0..3].parse()?;
    let mut lines = vec![first.clone()];
    if bytes.get(3) == Some(&b'-') {
        let terminator_prefix = format!("{code:03} ");
        for _ in 0..200 {
            let m = timeout(Duration::from_secs(15), stream.read_line_bytes(&mut line_buf))
                .await
                .context("Timeout membaca respons multi-baris FTP.")??;
            if m == 0 {
                break;
            }
            let next_line = String::from_utf8_lossy(&line_buf)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            let done = next_line.starts_with(&terminator_prefix)
                || (next_line.len() == 3 && next_line == format!("{code:03}"));
            lines.push(next_line);
            if done {
                break;
            }
        }
    }
    Ok(FtpReply {
        code,
        text: lines.join("\n"),
    })
}

fn ensure_valid_ftp_arg(arg: &str) -> Result<()> {
    ensure!(
        !arg.contains(['\r', '\n', '\0']),
        "Parameter FTP mengandung karakter terlarang."
    );
    Ok(())
}

pub(crate) fn parse_epsv_port(text: &str) -> Option<u16> {
    let start = text.find('(')?;
    let end = text[start + 1..].find(')')? + start + 1;
    let inner = &text[start + 1..end];
    let mut chars = inner.chars();
    let delim = chars.next()?;
    let parts: Vec<&str> = inner.split(delim).collect();
    if parts.len() >= 5 {
        return parts[3].trim().parse::<u16>().ok().filter(|p| *p > 0);
    }
    None
}

pub(crate) fn parse_pasv_port(text: &str) -> Option<u16> {
    let start = text.find('(')?;
    let end = text[start + 1..].find(')')? + start + 1;
    let nums: Vec<u16> = text[start + 1..end]
        .split(',')
        .filter_map(|part| part.trim().parse::<u16>().ok())
        .collect();
    if nums.len() == 6 && nums.iter().all(|n| *n <= 255) {
        let port = (nums[4] << 8) | nums[5];
        return (port > 0).then_some(port);
    }
    None
}

fn parse_pwd_path(text: &str) -> Option<String> {
    let first = text.find('"')?;
    let rest = &text[first + 1..];
    let second = rest.find('"')?;
    Some(rest[..second].replace("\"\"", "\""))
}

fn parse_mlsd_timestamp(raw: &str) -> (Option<String>, u64) {
    let digits = raw.split('.').next().unwrap_or(raw).trim();
    if digits.len() >= 14
        && let Ok(naive) = NaiveDateTime::parse_from_str(&digits[..14], "%Y%m%d%H%M%S")
    {
        let dt = naive.and_utc();
        let ms = dt.timestamp_millis().max(0) as u64;
        return (Some(dt.format("%Y-%m-%d %H:%M UTC").to_string()), ms);
    }
    (None, 0)
}

pub(crate) fn parse_mlsd_listing(raw: &str, base_dir: &str) -> Vec<RemoteFileEntry> {
    let clean_base = normalize_posix_path(base_dir);
    let mut entries = Vec::new();
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        let Some((facts_str, name)) = line.split_once(' ') else {
            continue;
        };
        let name = name.trim_start_matches(' ');
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        let mut kind = "";
        let mut size: u64 = 0;
        let mut modify = "";
        for fact in facts_str.split(';') {
            if let Some((k, v)) = fact.split_once('=') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "type" => kind = v.trim(),
                    "size" | "sizd" => size = v.trim().parse::<u64>().unwrap_or(0),
                    "modify" => modify = v.trim(),
                    _ => {}
                }
            }
        }
        if kind.eq_ignore_ascii_case("cdir") || kind.eq_ignore_ascii_case("pdir") {
            continue;
        }
        let is_dir = kind.eq_ignore_ascii_case("dir");
        let (modified, modified_ms) = if modify.is_empty() {
            (None, 0)
        } else {
            parse_mlsd_timestamp(modify)
        };
        entries.push(RemoteFileEntry {
            name: name.to_string(),
            path: join_posix_path(&clean_base, name),
            is_dir,
            size: if is_dir { 0 } else { size },
            modified,
            modified_ms,
            permissions: None,
        });
    }
    entries
}

pub(crate) fn parse_list_listing(raw: &str, base_dir: &str) -> Vec<RemoteFileEntry> {
    let clean_base = normalize_posix_path(base_dir);
    let mut entries = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("total ") {
            continue;
        }
        if let Some(entry) = parse_unix_list_line(trimmed, &clean_base)
            .or_else(|| parse_windows_list_line(trimmed, &clean_base))
        {
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            entries.push(entry);
        }
    }
    entries
}

fn parse_unix_list_line(line: &str, base_dir: &str) -> Option<RemoteFileEntry> {
    let first = line.chars().next()?;
    if !matches!(first, '-' | 'd' | 'l' | 'c' | 'b' | 'p' | 's') || line.len() < 20 {
        return None;
    }
    let mut parts = Vec::new();
    let mut rest = line;
    for _ in 0..8 {
        rest = rest.trim_start();
        if rest.is_empty() {
            return None;
        }
        let next_ws = rest.find(char::is_whitespace)?;
        parts.push(&rest[..next_ws]);
        rest = &rest[next_ws..];
    }
    let name_raw = rest.trim_start();
    if name_raw.is_empty() {
        return None;
    }
    let perms = parts[0];
    let is_dir = perms.starts_with('d');
    let name = if perms.starts_with('l') {
        name_raw
            .split_once(" -> ")
            .map(|(n, _)| n)
            .unwrap_or(name_raw)
    } else {
        name_raw
    };
    let size = if is_dir {
        0
    } else {
        parts[4].parse::<u64>().unwrap_or(0)
    };
    let date_label = format!("{} {} {}", parts[5], parts[6], parts[7]);
    Some(RemoteFileEntry {
        name: name.to_string(),
        path: join_posix_path(base_dir, name),
        is_dir,
        size,
        modified: Some(date_label),
        modified_ms: 0,
        permissions: Some(perms.to_string()),
    })
}

fn parse_windows_list_line(line: &str, base_dir: &str) -> Option<RemoteFileEntry> {
    let mut tokens = line.split_whitespace();
    let date = tokens.next()?;
    if !date.contains('-') && !date.contains('/') {
        return None;
    }
    let time_part = tokens.next()?;
    let size_or_dir = tokens.next()?;
    let after_size = line.find(size_or_dir)? + size_or_dir.len();
    let name = line[after_size..].trim();
    if name.is_empty() {
        return None;
    }
    let is_dir = size_or_dir.eq_ignore_ascii_case("<DIR>");
    let size = if is_dir {
        0
    } else {
        size_or_dir.parse::<u64>().unwrap_or(0)
    };
    Some(RemoteFileEntry {
        name: name.to_string(),
        path: join_posix_path(base_dir, name),
        is_dir,
        size,
        modified: Some(format!("{date} {time_part}")),
        modified_ms: 0,
        permissions: None,
    })
}

pub(crate) struct FtpSession {
    host: String,
    security: FtpSecurity,
    insecure_tls: bool,
    control: FtpStream,
    pub(crate) root_path: String,
}

impl FtpSession {
    pub(crate) async fn connect(
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        security: FtpSecurity,
        insecure_tls: bool,
        initial_path: &str,
    ) -> Result<Self> {
        ensure_valid_ftp_arg(username)?;
        ensure_valid_ftp_arg(password)?;

        let tcp = timeout(Duration::from_secs(15), TcpStream::connect((host, port)))
            .await
            .context("Koneksi ke server FTP timeout dalam 15 detik.")?
            .context("Tidak dapat menjangkau server FTP. Periksa host dan port.")?;
        tcp.set_nodelay(true)?;

        let mut control = if security == FtpSecurity::ImplicitTls {
            let tls = timeout(Duration::from_secs(15), connect_rustls(host, tcp, insecure_tls))
                .await
                .context("Handshake TLS FTPS timeout.")?
                .context("Handshake TLS FTPS gagal. Periksa sertifikat atau mode keamanan.")?;
            FtpStream::from_tls(tls)
        } else {
            FtpStream::from_plain(tcp)
        };

        let greeting = read_ftp_reply(&mut control).await?;
        ensure!(
            (200..400).contains(&greeting.code),
            "Server FTP menolak koneksi: {}",
            greeting.text
        );

        if security == FtpSecurity::ExplicitTls {
            control.write_command("AUTH TLS").await?;
            let auth_reply = read_ftp_reply(&mut control).await?;
            ensure!(
                auth_reply.code == 234,
                "Server FTP menolak AUTH TLS: {}",
                auth_reply.text
            );
            let raw_tcp = control.into_plain_tcp()?;
            let tls = timeout(
                Duration::from_secs(15),
                connect_rustls(host, raw_tcp, insecure_tls),
            )
            .await
            .context("Upgrade TLS FTP timeout.")?
            .context("Upgrade TLS FTP gagal.")?;
            control = FtpStream::from_tls(tls);
        }

        let user = if username.trim().is_empty() {
            "anonymous"
        } else {
            username.trim()
        };
        let pass = if user.eq_ignore_ascii_case("anonymous") && password.is_empty() {
            "anonymous@local"
        } else {
            password
        };

        control.write_command(&format!("USER {user}")).await?;
        let user_reply = read_ftp_reply(&mut control).await?;
        if user_reply.code == 331 || user_reply.code == 332 {
            control.write_command(&format!("PASS {pass}")).await?;
            let pass_reply = read_ftp_reply(&mut control).await?;
            ensure!(
                pass_reply.code == 230 || pass_reply.code == 202,
                "Autentikasi FTP gagal: {}",
                pass_reply.text
            );
        } else if user_reply.code != 230 {
            bail!("Autentikasi FTP ditolak: {}", user_reply.text);
        }

        if security != FtpSecurity::Plain {
            control.write_command("PBSZ 0").await?;
            let _ = read_ftp_reply(&mut control).await;
            control.write_command("PROT P").await?;
            let prot_reply = read_ftp_reply(&mut control).await?;
            ensure!(
                (200..300).contains(&prot_reply.code),
                "Server FTPS menolak proteksi kanal data (PROT P): {}",
                prot_reply.text
            );
        }

        control.write_command("TYPE I").await?;
        let _ = read_ftp_reply(&mut control).await;

        control.write_command("OPTS UTF8 ON").await?;
        let _ = read_ftp_reply(&mut control).await;

        let root_path = if !initial_path.trim().is_empty() {
            normalize_posix_path(initial_path)
        } else {
            control.write_command("PWD").await?;
            let pwd_reply = read_ftp_reply(&mut control).await?;
            if pwd_reply.code == 257 {
                normalize_posix_path(&parse_pwd_path(&pwd_reply.text).unwrap_or_else(|| "/".into()))
            } else {
                "/".to_string()
            }
        };

        Ok(Self {
            host: host.to_string(),
            security,
            insecure_tls,
            control,
            root_path,
        })
    }

    async fn open_data_stream(&mut self) -> Result<FtpDataStream> {
        self.control.write_command("EPSV").await?;
        let epsv = read_ftp_reply(&mut self.control).await?;
        let data_port = if epsv.code == 229
            && let Some(p) = parse_epsv_port(&epsv.text)
        {
            p
        } else {
            self.control.write_command("PASV").await?;
            let pasv = read_ftp_reply(&mut self.control).await?;
            ensure!(
                pasv.code == 227,
                "Server FTP gagal masuk mode pasif: {}",
                pasv.text
            );
            parse_pasv_port(&pasv.text).context("Port pasif FTP tidak dapat dibaca.")?
        };

        let tcp = timeout(
            Duration::from_secs(15),
            TcpStream::connect((self.host.as_str(), data_port)),
        )
        .await
        .context("Timeout membuka koneksi data FTP.")?
        .context("Gagal membuka koneksi data pasif FTP.")?;
        tcp.set_nodelay(true)?;

        if self.security == FtpSecurity::Plain {
            Ok(FtpDataStream::Plain(tcp))
        } else {
            let tls = timeout(
                Duration::from_secs(15),
                connect_rustls(self.host.as_str(), tcp, self.insecure_tls),
            )
            .await
            .context("Handshake TLS kanal data FTPS timeout.")?
            .context("Handshake TLS kanal data FTPS gagal.")?;
            Ok(FtpDataStream::Tls(Box::new(tls)))
        }
    }

    pub(crate) async fn list(&mut self, path: &str) -> Result<(String, Vec<RemoteFileEntry>)> {
        let dir = normalize_posix_path(path);
        ensure_valid_ftp_arg(&dir)?;

        // Try MLSD first, then fallback to CWD + LIST
        if let Ok(mlsd_entries) = self.try_mlsd(&dir).await {
            return Ok((dir, mlsd_entries));
        }

        self.control.write_command(&format!("CWD {dir}")).await?;
        let cwd_reply = read_ftp_reply(&mut self.control).await?;
        ensure!(
            (200..300).contains(&cwd_reply.code),
            "Gagal membuka direktori FTP {dir}: {}",
            cwd_reply.text
        );

        let data_stream = self.open_data_stream().await?;
        self.control.write_command("LIST").await?;
        let start = read_ftp_reply(&mut self.control).await?;
        ensure!(
            start.code == 150 || start.code == 125,
            "Server FTP menolak LIST: {}",
            start.text
        );
        let raw_bytes = timeout(Duration::from_secs(60), data_stream.read_all(8 * 1024 * 1024, None))
            .await
            .context("Timeout membaca daftar file FTP.")??;
        let done = read_ftp_reply(&mut self.control).await?;
        ensure!(
            (200..300).contains(&done.code),
            "Gagal menyelesaikan LIST FTP: {}",
            done.text
        );
        let text = String::from_utf8_lossy(&raw_bytes);
        Ok((dir.clone(), parse_list_listing(&text, &dir)))
    }

    async fn try_mlsd(&mut self, dir: &str) -> Result<Vec<RemoteFileEntry>> {
        let data_stream = self.open_data_stream().await?;
        self.control.write_command(&format!("MLSD {dir}")).await?;
        let start = read_ftp_reply(&mut self.control).await?;
        if start.code != 150 && start.code != 125 {
            drop(data_stream);
            bail!("MLSD tidak didukung: {}", start.text);
        }
        let raw_bytes = timeout(Duration::from_secs(60), data_stream.read_all(8 * 1024 * 1024, None))
            .await
            .context("Timeout membaca MLSD FTP.")??;
        let done = read_ftp_reply(&mut self.control).await?;
        ensure!(
            (200..300).contains(&done.code),
            "MLSD gagal diselesaikan: {}",
            done.text
        );
        let text = String::from_utf8_lossy(&raw_bytes);
        Ok(parse_mlsd_listing(&text, dir))
    }

    #[allow(dead_code)]
    pub(crate) async fn download(&mut self, path: &str, max_bytes: usize) -> Result<Vec<u8>> {
        self.download_with_progress(path, max_bytes, None).await
    }

    pub(crate) async fn size(&mut self, path: &str) -> Result<Option<u64>> {
        let clean = normalize_posix_path(path);
        ensure_valid_ftp_arg(&clean)?;
        self.control.write_command(&format!("SIZE {clean}")).await?;
        let reply = read_ftp_reply(&mut self.control).await?;
        if reply.code == 213 {
            let parsed = reply
                .text
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok());
            return Ok(parsed);
        }
        Ok(None)
    }

    #[allow(dead_code)]
    pub(crate) async fn download_with_progress(
        &mut self,
        path: &str,
        max_bytes: usize,
        progress: Option<&DownloadProgress>,
    ) -> Result<Vec<u8>> {
        let mut sink = DownloadSink::memory(max_bytes);
        self.download_into_sink(path, 0, progress, &mut sink).await?;
        Ok(match sink {
            DownloadSink::Memory { data, .. } => data,
            DownloadSink::PartFile { .. } => Vec::new(),
        })
    }

    pub(crate) async fn download_into_sink(
        &mut self,
        path: &str,
        offset: u64,
        progress: Option<&DownloadProgress>,
        sink: &mut DownloadSink,
    ) -> Result<()> {
        let clean = normalize_posix_path(path);
        ensure_valid_ftp_arg(&clean)?;
        let data_stream = self.open_data_stream().await?;
        if offset > 0 {
            self.control.write_command(&format!("REST {offset}")).await?;
            let rest_reply = read_ftp_reply(&mut self.control).await?;
            if rest_reply.code != 350 {
                sink.reset_to_zero().await?;
                if let Some(p) = progress {
                    p.set_loaded(0);
                }
            }
        }
        self.control.write_command(&format!("RETR {clean}")).await?;
        let start = read_ftp_reply(&mut self.control).await?;
        ensure!(
            start.code == 150 || start.code == 125,
            "Gagal mengunduh file FTP: {}",
            start.text
        );
        data_stream.read_into_sink(sink, progress).await?;
        let done = read_ftp_reply(&mut self.control).await?;
        ensure!(
            (200..300).contains(&done.code),
            "Transfer unduh FTP tidak lengkap: {}",
            done.text
        );
        Ok(())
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
        let clean_dir = normalize_posix_path(dir);
        let full_path = join_posix_path(&clean_dir, file_name);
        ensure_valid_ftp_arg(&full_path)?;

        let mut offset = 0usize;
        if resume
            && let Some(remote_len) = self.size(&full_path).await.ok().flatten()
        {
            if remote_len == data.len() as u64 {
                if let Some(p) = progress {
                    p.set_loaded(remote_len);
                }
                return Ok(full_path);
            }
            if remote_len > 0 && (remote_len as usize) < data.len() {
                offset = remote_len as usize;
                if let Some(p) = progress {
                    p.set_loaded(remote_len);
                }
            } else if let Some(p) = progress {
                p.set_loaded(0);
            }
        }

        let data_stream = self.open_data_stream().await?;
        let cmd = if offset > 0 {
            format!("APPE {full_path}")
        } else {
            format!("STOR {full_path}")
        };
        self.control.write_command(&cmd).await?;
        let start = read_ftp_reply(&mut self.control).await?;
        ensure!(
            start.code == 150 || start.code == 125,
            "Server FTP menolak upload: {}",
            start.text
        );
        data_stream
            .write_all_and_close(&data[offset..], progress)
            .await?;
        let done = read_ftp_reply(&mut self.control).await?;
        ensure!(
            (200..300).contains(&done.code),
            "Upload FTP tidak tersimpan: {}",
            done.text
        );
        Ok(full_path)
    }

    pub(crate) async fn mkdir(&mut self, path: &str) -> Result<()> {
        let clean = normalize_posix_path(path);
        ensure_valid_ftp_arg(&clean)?;
        self.control.write_command(&format!("MKD {clean}")).await?;
        let reply = read_ftp_reply(&mut self.control).await?;
        ensure!(
            (200..300).contains(&reply.code),
            "Gagal membuat folder FTP: {}",
            reply.text
        );
        Ok(())
    }

    pub(crate) async fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let from_clean = normalize_posix_path(from);
        let to_clean = normalize_posix_path(to);
        ensure_valid_ftp_arg(&from_clean)?;
        ensure_valid_ftp_arg(&to_clean)?;
        self.control
            .write_command(&format!("RNFR {from_clean}"))
            .await?;
        let r1 = read_ftp_reply(&mut self.control).await?;
        ensure!(
            r1.code == 350,
            "Server FTP menolak rename sumber: {}",
            r1.text
        );
        self.control
            .write_command(&format!("RNTO {to_clean}"))
            .await?;
        let r2 = read_ftp_reply(&mut self.control).await?;
        ensure!(
            (200..300).contains(&r2.code),
            "Server FTP menolak rename tujuan: {}",
            r2.text
        );
        Ok(())
    }

    pub(crate) async fn delete(&mut self, path: &str, is_dir: bool) -> Result<()> {
        let clean = normalize_posix_path(path);
        ensure_valid_ftp_arg(&clean)?;
        let cmd = if is_dir {
            format!("RMD {clean}")
        } else {
            format!("DELE {clean}")
        };
        self.control.write_command(&cmd).await?;
        let reply = read_ftp_reply(&mut self.control).await?;
        ensure!(
            (200..300).contains(&reply.code),
            "Gagal menghapus item FTP: {}",
            reply.text
        );
        Ok(())
    }

    pub(crate) async fn disconnect(mut self) {
        let _ = self.control.write_command("QUIT").await;
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::{
        FtpSecurity, FtpSession, parse_epsv_port, parse_list_listing, parse_mlsd_listing,
        parse_pasv_port,
    };

    #[test]
    fn parses_passive_ports_and_directory_listings() {
        assert_eq!(parse_epsv_port("229 Entering Extended Passive Mode (|||21210|)"), Some(21210));
        assert_eq!(parse_pasv_port("227 Entering Passive Mode (127,0,0,1,195,80)"), Some(50000));
        assert_eq!(parse_pasv_port("227 invalid"), None);

        let mlsd = "type=cdir;modify=20261201100000; .\r\n\
                    type=dir;modify=20261201112233; backups\r\n\
                    type=file;size=4096;modify=20261201120000; db dump.sql\r\n";
        let mlsd_items = parse_mlsd_listing(mlsd, "/var");
        assert_eq!(mlsd_items.len(), 2);
        assert!(mlsd_items[0].is_dir);
        assert_eq!(mlsd_items[0].path, "/var/backups");
        assert_eq!(mlsd_items[1].name, "db dump.sql");
        assert_eq!(mlsd_items[1].size, 4096);
        assert!(mlsd_items[1].modified_ms > 0);

        let unix_list = "total 8\r\n\
                         drwxr-xr-x 2 root root 4096 Dec 01 10:00 public_html\r\n\
                         -rw-r--r-- 1 root root 1280 Dec 01 12:34 readme.md\r\n";
        let unix_items = parse_list_listing(unix_list, "/");
        assert_eq!(unix_items.len(), 2);
        assert!(unix_items[0].is_dir);
        assert_eq!(unix_items[0].name, "public_html");
        assert_eq!(unix_items[1].size, 1280);
        assert_eq!(unix_items[1].permissions.as_deref(), Some("-rw-r--r--"));

        let win_list = "12-01-26  10:15AM       <DIR>          logs\r\n\
                        12-01-26  10:20AM               51200 backup.zip\r\n";
        let win_items = parse_list_listing(win_list, "/site");
        assert_eq!(win_items.len(), 2);
        assert!(win_items[0].is_dir);
        assert_eq!(win_items[1].size, 51200);
        assert_eq!(win_items[1].name, "backup.zip");
    }

    #[tokio::test]
    async fn ftp_session_completes_login_list_upload_download_and_file_ops() {
        let ctrl_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ctrl_port = ctrl_listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            let (sock, _) = ctrl_listener.accept().await.unwrap();
            let (rx, mut tx) = sock.into_split();
            let mut reader = BufReader::new(rx);
            tx.write_all(b"220-Mock FTP Ready\r\n220 Welcome\r\n")
                .await
                .unwrap();

            let mut data_listener: Option<TcpListener> = None;
            let mut stored = Vec::<u8>::new();
            let mut rest_offset: usize = 0;
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                let cmd = line.trim_end_matches(['\r', '\n']).to_string();
                line.clear();
                if cmd.starts_with("USER ") {
                    tx.write_all(b"331 Password required\r\n").await.unwrap();
                } else if cmd.starts_with("PASS ") {
                    if cmd == "PASS secret" {
                        tx.write_all(b"230 Logged in\r\n").await.unwrap();
                    } else {
                        tx.write_all(b"530 Login incorrect\r\n").await.unwrap();
                    }
                } else if cmd == "TYPE I" || cmd == "OPTS UTF8 ON" {
                    tx.write_all(b"200 OK\r\n").await.unwrap();
                } else if cmd == "PWD" {
                    tx.write_all(b"257 \"/srv/data\" is current directory\r\n")
                        .await
                        .unwrap();
                } else if cmd.starts_with("SIZE ") {
                    tx.write_all(format!("213 {}\r\n", stored.len()).as_bytes())
                        .await
                        .unwrap();
                } else if cmd.starts_with("REST ") {
                    rest_offset = cmd[5..].trim().parse::<usize>().unwrap_or(0);
                    tx.write_all(format!("350 Restarting at {rest_offset}\r\n").as_bytes())
                        .await
                        .unwrap();
                } else if cmd == "EPSV" {
                    let dl = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let dp = dl.local_addr().unwrap().port();
                    data_listener = Some(dl);
                    tx.write_all(format!("229 Entering Extended Passive Mode (|||{dp}|)\r\n").as_bytes())
                        .await
                        .unwrap();
                } else if cmd.starts_with("MLSD ") {
                    tx.write_all(b"150 Opening MLSD data connection\r\n")
                        .await
                        .unwrap();
                    let (mut ds, _) = data_listener.take().unwrap().accept().await.unwrap();
                    ds.write_all(
                        b"type=dir;modify=20261209010000; inbox\r\ntype=file;size=5;modify=20261209010100; a.txt\r\n",
                    )
                    .await
                    .unwrap();
                    drop(ds);
                    tx.write_all(b"226 Transfer complete\r\n").await.unwrap();
                } else if cmd.starts_with("STOR ") {
                    tx.write_all(b"150 Ok to send data\r\n").await.unwrap();
                    let (mut ds, _) = data_listener.take().unwrap().accept().await.unwrap();
                    stored.clear();
                    ds.read_to_end(&mut stored).await.unwrap();
                    tx.write_all(b"226 Store complete\r\n").await.unwrap();
                } else if cmd.starts_with("APPE ") {
                    tx.write_all(b"150 Ok to append data\r\n").await.unwrap();
                    let (mut ds, _) = data_listener.take().unwrap().accept().await.unwrap();
                    let mut extra = Vec::new();
                    ds.read_to_end(&mut extra).await.unwrap();
                    stored.extend_from_slice(&extra);
                    tx.write_all(b"226 Append complete\r\n").await.unwrap();
                } else if cmd.starts_with("RETR ") {
                    tx.write_all(b"150 Opening BINARY mode data connection\r\n")
                        .await
                        .unwrap();
                    let (mut ds, _) = data_listener.take().unwrap().accept().await.unwrap();
                    let off = rest_offset.min(stored.len());
                    rest_offset = 0;
                    ds.write_all(&stored[off..]).await.unwrap();
                    drop(ds);
                    tx.write_all(b"226 Transfer complete\r\n").await.unwrap();
                } else if cmd.starts_with("MKD ") {
                    tx.write_all(b"257 Directory created\r\n").await.unwrap();
                } else if cmd.starts_with("RNFR ") {
                    tx.write_all(b"350 Ready for RNTO\r\n").await.unwrap();
                } else if cmd.starts_with("RNTO ") {
                    tx.write_all(b"250 Renamed\r\n").await.unwrap();
                } else if cmd.starts_with("DELE ") || cmd.starts_with("RMD ") {
                    tx.write_all(b"250 Deleted\r\n").await.unwrap();
                } else if cmd == "QUIT" {
                    tx.write_all(b"221 Bye\r\n").await.unwrap();
                    break;
                }
            }
        });

        let mut ftp = FtpSession::connect(
            "127.0.0.1",
            ctrl_port,
            "ftpuser",
            "secret",
            FtpSecurity::Plain,
            false,
            "",
        )
        .await
        .unwrap();
        assert_eq!(ftp.root_path, "/srv/data");

        let (dir, entries) = ftp.list("/srv/data").await.unwrap();
        assert_eq!(dir, "/srv/data");
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().any(|e| e.name == "inbox" && e.is_dir));
        assert!(entries.iter().any(|e| e.name == "a.txt" && e.size == 5));

        ftp.upload("/srv/data", "up.txt", b"payload-123").await.unwrap();
        let progress = crate::remote_files::DownloadProgress::default();
        progress.start(11);
        let downloaded = ftp
            .download_with_progress("/srv/data/up.txt", 1024, Some(&progress))
            .await
            .unwrap();
        assert_eq!(&downloaded, b"payload-123");
        assert_eq!(progress.snapshot().loaded_bytes, 11);

        // Resume download from offset 8 ("123") via FTP REST
        let mut sink = crate::remote_files::DownloadSink::memory(1024);
        sink.write_chunk(b"payload-").await.unwrap();
        let dl_prog = crate::remote_files::DownloadProgress::default();
        dl_prog.start_at(8, 11);
        ftp.download_into_sink("/srv/data/up.txt", 8, Some(&dl_prog), &mut sink)
            .await
            .unwrap();
        assert_eq!(sink.into_memory_vec(), b"payload-123");
        assert_eq!(dl_prog.snapshot().loaded_bytes, 11);

        // Upload partial first ("part-"), then resume with full payload ("part-resumed") via SIZE + APPE
        ftp.upload("/srv/data", "partial.bin", b"part-").await.unwrap();
        let up_prog = crate::remote_files::DownloadProgress::default();
        up_prog.start(12);
        ftp.upload_with_resume("/srv/data", "partial.bin", b"part-resumed", true, Some(&up_prog))
            .await
            .unwrap();
        assert_eq!(up_prog.snapshot().loaded_bytes, 12);
        let full_resumed = ftp.download_with_progress("/srv/data/partial.bin", 1024, None).await.unwrap();
        assert_eq!(&full_resumed, b"part-resumed");
        ftp.delete("/srv/data/partial.bin", false).await.unwrap();

        ftp.mkdir("/srv/data/newdir").await.unwrap();
        ftp.rename("/srv/data/up.txt", "/srv/data/moved.txt").await.unwrap();
        ftp.delete("/srv/data/moved.txt", false).await.unwrap();
        ftp.disconnect().await;
    }
}
