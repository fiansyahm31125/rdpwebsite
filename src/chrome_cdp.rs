use std::{
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    extract::ws::{CloseFrame, Message as AxumMessage, WebSocket},
    http::HeaderValue,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        client::IntoClientRequest,
        protocol::{Message as TungMessage, WebSocketConfig},
    },
};

const CDP_HTTP_TIMEOUT: Duration = Duration::from_secs(6);
const CDP_WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const CDP_MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeEndpointRequest {
    #[serde(default = "default_cdp_host")]
    pub host: String,
    #[serde(default = "default_cdp_port")]
    pub port: u16,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeNewTabRequest {
    #[serde(default = "default_cdp_host")]
    pub host: String,
    #[serde(default = "default_cdp_port")]
    pub port: u16,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeTargetActionRequest {
    #[serde(default = "default_cdp_host")]
    pub host: String,
    #[serde(default = "default_cdp_port")]
    pub port: u16,
    pub target_id: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeLaunchRequest {
    #[serde(default = "default_cdp_port")]
    pub port: u16,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeWsQuery {
    #[serde(default = "default_cdp_host")]
    pub host: String,
    #[serde(default = "default_cdp_port")]
    pub port: u16,
    pub target_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeTargetInfo {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, rename = "type")]
    pub target_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favicon_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_socket_debugger_url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeTargetsResponse {
    pub host: String,
    pub port: u16,
    pub browser: String,
    pub protocol_version: String,
    pub targets: Vec<ChromeTargetInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeLaunchResponse {
    pub launched: bool,
    pub already_running: bool,
    pub executable: String,
    pub port: u16,
    pub user_data_dir: String,
}

fn default_cdp_host() -> String {
    "127.0.0.1".to_string()
}

fn default_cdp_port() -> u16 {
    9222
}

pub fn validate_target_id(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(
        !trimmed.is_empty()
            && trimmed.len() <= 128
            && trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
        "ID tab Chrome tidak valid."
    );
    Ok(trimmed.to_string())
}

pub fn normalize_cdp_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "about:blank".to_string();
    }
    if trimmed.contains("://")
        || trimmed.starts_with("about:")
        || trimmed.starts_with("chrome:")
        || trimmed.starts_with("edge:")
        || trimmed.starts_with("brave:")
    {
        return trimmed.to_string();
    }
    format!("https://{trimmed}")
}

fn build_http_base(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

fn build_ws_base(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("ws://[{host}]:{port}")
    } else {
        format!("ws://{host}:{port}")
    }
}

fn cdp_host_header(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

fn build_cdp_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(CDP_HTTP_TIMEOUT)
        .no_proxy()
        .build()
        .context("Gagal membuat HTTP client untuk Chrome CDP.")
}

pub async fn fetch_targets(host: &str, port: u16) -> Result<ChromeTargetsResponse> {
    ensure!(port > 0, "Port Chrome CDP tidak valid.");
    let client = build_cdp_http_client()?;
    let base = build_http_base(host, port);
    let host_header = cdp_host_header(port);

    let version_resp = client
        .get(format!("{base}/json/version"))
        .header(reqwest::header::HOST, &host_header)
        .send()
        .await
        .with_context(|| {
            format!(
                "Chrome CDP tidak terjangkau di {host}:{port}. Pastikan Chrome sudah dibuka dengan --remote-debugging-port={port}."
            )
        })?;

    if !version_resp.status().is_success() {
        bail!(
            "Chrome CDP di {host}:{port} mengembalikan HTTP {}.",
            version_resp.status().as_u16()
        );
    }

    let version_bytes = version_resp
        .bytes()
        .await
        .context("Gagal membaca respons /json/version dari Chrome CDP.")?;
    let version_json: serde_json::Value = serde_json::from_slice(&version_bytes)
        .context("Respons /json/version dari Chrome CDP tidak valid.")?;

    let browser = version_json
        .get("Browser")
        .and_then(|v| v.as_str())
        .unwrap_or("Chrome")
        .to_string();
    let protocol_version = version_json
        .get("Protocol-Version")
        .and_then(|v| v.as_str())
        .unwrap_or("1.3")
        .to_string();

    let list_resp = client
        .get(format!("{base}/json/list"))
        .header(reqwest::header::HOST, &host_header)
        .send()
        .await
        .with_context(|| format!("Gagal mengambil daftar tab Chrome dari {host}:{port}."))?;

    if !list_resp.status().is_success() {
        bail!(
            "Gagal membaca daftar tab Chrome (HTTP {}).",
            list_resp.status().as_u16()
        );
    }

    let list_bytes = list_resp
        .bytes()
        .await
        .context("Gagal membaca daftar tab Chrome CDP.")?;
    let raw_targets: Vec<ChromeTargetInfo> = serde_json::from_slice(&list_bytes)
        .context("Daftar tab Chrome CDP bukan JSON valid.")?;

    let targets = raw_targets
        .into_iter()
        .filter(|t| t.target_type == "page")
        .collect();

    Ok(ChromeTargetsResponse {
        host: host.to_string(),
        port,
        browser,
        protocol_version,
        targets,
    })
}

pub async fn open_new_tab(host: &str, port: u16, raw_url: &str) -> Result<ChromeTargetInfo> {
    ensure!(port > 0, "Port Chrome CDP tidak valid.");
    let client = build_cdp_http_client()?;
    let base = build_http_base(host, port);
    let host_header = cdp_host_header(port);
    let target_url = normalize_cdp_url(raw_url);
    let encoded = url::form_urlencoded::byte_serialize(target_url.as_bytes()).collect::<String>();
    let endpoint = format!("{base}/json/new?{encoded}");

    let mut resp = client
        .put(&endpoint)
        .header(reqwest::header::HOST, &host_header)
        .send()
        .await
        .with_context(|| format!("Gagal membuka tab baru di Chrome {host}:{port}."))?;

    if resp.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
        resp = client
            .get(&endpoint)
            .header(reqwest::header::HOST, &host_header)
            .send()
            .await
            .with_context(|| format!("Gagal membuka tab baru di Chrome {host}:{port}."))?;
    }

    if !resp.status().is_success() {
        bail!("Chrome menolak permintaan tab baru (HTTP {}).", resp.status().as_u16());
    }

    let body = resp
        .bytes()
        .await
        .context("Gagal membaca respons tab baru Chrome.")?;
    serde_json::from_slice::<ChromeTargetInfo>(&body)
        .context("Respons tab baru Chrome tidak valid.")
}

pub async fn close_tab(host: &str, port: u16, target_id: &str) -> Result<()> {
    ensure!(port > 0, "Port Chrome CDP tidak valid.");
    let id = validate_target_id(target_id)?;
    let client = build_cdp_http_client()?;
    let base = build_http_base(host, port);
    let host_header = cdp_host_header(port);
    let endpoint = format!("{base}/json/close/{id}");

    let resp = client
        .get(&endpoint)
        .header(reqwest::header::HOST, &host_header)
        .send()
        .await
        .with_context(|| format!("Gagal menutup tab Chrome di {host}:{port}."))?;

    if !resp.status().is_success() {
        bail!("Gagal menutup tab Chrome (HTTP {}).", resp.status().as_u16());
    }
    Ok(())
}

pub async fn activate_tab(host: &str, port: u16, target_id: &str) -> Result<()> {
    ensure!(port > 0, "Port Chrome CDP tidak valid.");
    let id = validate_target_id(target_id)?;
    let client = build_cdp_http_client()?;
    let base = build_http_base(host, port);
    let host_header = cdp_host_header(port);
    let endpoint = format!("{base}/json/activate/{id}");

    let resp = client
        .get(&endpoint)
        .header(reqwest::header::HOST, &host_header)
        .send()
        .await
        .with_context(|| format!("Gagal mengaktifkan tab Chrome di {host}:{port}."))?;

    if !resp.status().is_success() {
        bail!("Gagal mengaktifkan tab Chrome (HTTP {}).", resp.status().as_u16());
    }
    Ok(())
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn find_chrome_executable() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let mut candidates: Vec<PathBuf> = Vec::new();
        for env_key in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
            if let Some(root) = std::env::var_os(env_key) {
                let base = PathBuf::from(root);
                candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
                candidates.push(base.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
                candidates.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
                candidates.push(base.join(r"Chromium\Application\chrome.exe"));
            }
        }
        return candidates.into_iter().find(|path| path.is_file());
    }

    #[cfg(target_os = "macos")]
    {
        let candidates = [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ];
        return candidates
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.is_file());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let candidates = [
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/brave-browser",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/snap/bin/chromium",
            "/usr/bin/microsoft-edge",
        ];
        for path in candidates {
            let p = PathBuf::from(path);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Some(path_env) = std::env::var_os("PATH") {
            for name in [
                "google-chrome",
                "google-chrome-stable",
                "brave-browser",
                "chromium",
                "chromium-browser",
                "microsoft-edge",
            ] {
                for dir in std::env::split_paths(&path_env) {
                    let candidate = dir.join(name);
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
            }
        }
        None
    }
}

pub async fn launch_local_chrome(port: u16, raw_url: &str, data_dir: PathBuf) -> Result<ChromeLaunchResponse> {
    ensure!(port > 0, "Port Chrome CDP tidak valid.");

    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (raw_url, data_dir);
        bail!("Meluncurkan Chrome lokal hanya didukung di perangkat desktop (Windows, Linux, macOS).");
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let profile_dir = data_dir.join(format!("chrome-cdp-profile-{port}"));

        if fetch_targets("127.0.0.1", port).await.is_ok() {
            return Ok(ChromeLaunchResponse {
                launched: false,
                already_running: true,
                executable: String::new(),
                port,
                user_data_dir: profile_dir.to_string_lossy().into_owned(),
            });
        }

        let executable = find_chrome_executable().ok_or_else(|| {
            anyhow::anyhow!(
                "Browser berbasis Chromium (Google Chrome, Brave, atau Edge) tidak ditemukan di komputer ini."
            )
        })?;

        std::fs::create_dir_all(&profile_dir).with_context(|| {
            format!(
                "Gagal membuat direktori profil Chrome CDP di {}",
                profile_dir.display()
            )
        })?;

        let start_url = if raw_url.trim().is_empty() {
            "https://www.google.com".to_string()
        } else {
            normalize_cdp_url(raw_url)
        };

        let mut cmd = std::process::Command::new(&executable);
        cmd.arg(format!("--remote-debugging-port={port}"))
            .arg("--remote-debugging-address=127.0.0.1")
            .arg(format!("--user-data-dir={}", profile_dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg(&start_url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }

        cmd.spawn()
            .with_context(|| format!("Gagal menjalankan {}", executable.display()))?;

        for _ in 0..24 {
            sleep(Duration::from_millis(250)).await;
            if fetch_targets("127.0.0.1", port).await.is_ok() {
                return Ok(ChromeLaunchResponse {
                    launched: true,
                    already_running: false,
                    executable: executable.to_string_lossy().into_owned(),
                    port,
                    user_data_dir: profile_dir.to_string_lossy().into_owned(),
                });
            }
        }

        bail!(
            "Chrome sudah dijalankan ({}), tetapi port CDP 127.0.0.1:{port} belum merespons dalam 6 detik. Coba tekan 'Coba Lagi'.",
            executable.display()
        );
    }
}

pub async fn relay_cdp_websocket(
    client_socket: WebSocket,
    host: String,
    port: u16,
    target_id: String,
) {
    let target_id = match validate_target_id(&target_id) {
        Ok(id) => id,
        Err(error) => {
            let mut ws = client_socket;
            let _ = ws
                .send(AxumMessage::Close(Some(CloseFrame {
                    code: 1008,
                    reason: error.to_string().into(),
                })))
                .await;
            return;
        }
    };

    let ws_url = format!("{}/devtools/page/{target_id}", build_ws_base(&host, port));
    let mut request = match ws_url.into_client_request() {
        Ok(req) => req,
        Err(error) => {
            let mut ws = client_socket;
            let _ = ws
                .send(AxumMessage::Close(Some(CloseFrame {
                    code: 1011,
                    reason: format!("URL WebSocket CDP tidak valid: {error}").into(),
                })))
                .await;
            return;
        }
    };

    if let Ok(hv) = HeaderValue::from_str(&cdp_host_header(port)) {
        request.headers_mut().insert("Host", hv);
    }

    let mut ws_config = WebSocketConfig::default();
    ws_config.max_message_size = Some(CDP_MAX_MESSAGE_BYTES);
    ws_config.max_frame_size = Some(CDP_MAX_MESSAGE_BYTES);

    let upstream = match timeout(
        CDP_WS_CONNECT_TIMEOUT,
        connect_async_with_config(request, Some(ws_config), false),
    )
    .await
    {
        Ok(Ok((stream, _))) => stream,
        Ok(Err(error)) => {
            let mut ws = client_socket;
            let _ = ws
                .send(AxumMessage::Close(Some(CloseFrame {
                    code: 1011,
                    reason: format!("Gagal terhubung ke tab Chrome CDP: {error}").into(),
                })))
                .await;
            return;
        }
        Err(_) => {
            let mut ws = client_socket;
            let _ = ws
                .send(AxumMessage::Close(Some(CloseFrame {
                    code: 1011,
                    reason: "Timeout saat menghubungkan WebSocket Chrome CDP.".into(),
                })))
                .await;
            return;
        }
    };

    let (mut client_tx, mut client_rx) = client_socket.split();
    let (mut upstream_tx, mut upstream_rx) = upstream.split();

    let client_to_upstream = async {
        while let Some(Ok(msg)) = client_rx.next().await {
            let mapped = match msg {
                AxumMessage::Text(text) => TungMessage::Text(text.to_string().into()),
                AxumMessage::Binary(bytes) => TungMessage::Binary(bytes),
                AxumMessage::Ping(bytes) => TungMessage::Ping(bytes),
                AxumMessage::Pong(bytes) => TungMessage::Pong(bytes),
                AxumMessage::Close(_) => {
                    let _ = upstream_tx.send(TungMessage::Close(None)).await;
                    break;
                }
            };
            if upstream_tx.send(mapped).await.is_err() {
                break;
            }
        }
    };

    let upstream_to_client = async {
        while let Some(Ok(msg)) = upstream_rx.next().await {
            let mapped = match msg {
                TungMessage::Text(text) => AxumMessage::Text(text.to_string().into()),
                TungMessage::Binary(bytes) => AxumMessage::Binary(bytes),
                TungMessage::Ping(bytes) => AxumMessage::Ping(bytes),
                TungMessage::Pong(bytes) => AxumMessage::Pong(bytes),
                TungMessage::Close(_) => {
                    let _ = client_tx.send(AxumMessage::Close(None)).await;
                    break;
                }
                TungMessage::Frame(_) => continue,
            };
            if client_tx.send(mapped).await.is_err() {
                break;
            }
        }
    };

    tokio::select! {
        _ = client_to_upstream => {}
        _ = upstream_to_client => {}
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_cdp_url, validate_target_id};

    #[test]
    fn validates_chrome_target_ids_safely() {
        assert_eq!(
            validate_target_id("ABCDEF0123456789_page-1").unwrap(),
            "ABCDEF0123456789_page-1"
        );
        assert!(validate_target_id("").is_err());
        assert!(validate_target_id("../etc/passwd").is_err());
        assert!(validate_target_id("abc/def").is_err());
        assert!(validate_target_id("abc?foo=bar").is_err());
    }

    #[test]
    fn normalizes_navigation_urls() {
        assert_eq!(normalize_cdp_url(""), "about:blank");
        assert_eq!(normalize_cdp_url("example.com"), "https://example.com");
        assert_eq!(normalize_cdp_url("http://localhost:3000"), "http://localhost:3000");
        assert_eq!(normalize_cdp_url("chrome://settings"), "chrome://settings");
    }
}
