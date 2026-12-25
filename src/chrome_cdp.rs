use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use axum::{
    extract::ws::{CloseFrame, Message as AxumMessage, WebSocket},
    http::HeaderValue,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, mpsc, oneshot},
    time::timeout,
};
use tokio_tungstenite::{
    connect_async_with_config,
    tungstenite::{
        Error as TungError,
        client::IntoClientRequest,
        protocol::{Message as TungMessage, WebSocketConfig},
    },
};

const CDP_HTTP_TIMEOUT: Duration = Duration::from_secs(4);
/// Long enough for the user to notice and answer Chrome's "Allow remote debugging?" prompt.
/// Giving up early would only make the next attempt show a second prompt.
const CDP_WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(120);
const CDP_RPC_TIMEOUT: Duration = Duration::from_secs(15);
const CDP_MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeEndpointRequest {
    #[serde(default = "default_cdp_host")]
    pub host: String,
    #[serde(default = "default_cdp_port")]
    pub port: u16,
    #[serde(default)]
    pub browser: String,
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
    #[serde(default)]
    pub browser: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeTargetActionRequest {
    #[serde(default = "default_cdp_host")]
    pub host: String,
    #[serde(default = "default_cdp_port")]
    pub port: u16,
    pub target_id: String,
    #[serde(default)]
    pub browser: String,
    /// Activate only: show the tab for this long, then put the browser window back where it was.
    #[serde(default)]
    pub glimpse_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeLaunchRequest {
    #[serde(default = "default_cdp_port")]
    pub port: u16,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub browser: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeWsQuery {
    #[serde(default = "default_cdp_host")]
    pub host: String,
    #[serde(default = "default_cdp_port")]
    pub port: u16,
    pub target_id: String,
    #[serde(default)]
    pub browser: String,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_state: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ChromeWindowInfo {
    pub window_id: i64,
    pub tab_count: usize,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_state: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeTargetsResponse {
    pub host: String,
    pub port: u16,
    pub browser: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_agent: String,
    pub protocol_version: String,
    pub mode: String,
    pub windows: Vec<ChromeWindowInfo>,
    pub targets: Vec<ChromeTargetInfo>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChromeLaunchResponse {
    pub launched: bool,
    pub already_running: bool,
    pub needs_remote_debug_toggle: bool,
    pub executable: String,
    pub port: u16,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevToolsActivePortInfo {
    pub port: u16,
    pub ws_path: String,
    pub browser_label: String,
}

/// Persistent browser-level CDP WebSocket manager so Chrome 136+ main-profile
/// debugging (`chrome://inspect/#remote-debugging` / `DevToolsActivePort`)
/// reuses a single approved WebSocket across tab polls and attached screencasts.
#[derive(Default)]
pub struct ChromeBrowserPool {
    slots: Mutex<HashMap<u16, Arc<Mutex<PoolSlot>>>>,
}

/// Held locked while connecting, so callers that arrive meanwhile share that attempt.
#[derive(Default)]
struct PoolSlot {
    conn: Option<Arc<BrowserWsConn>>,
    last_failure: Option<(Instant, String, ConnectFailure)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectFailure {
    /// Chrome's permission prompt was declined or left unanswered. Retrying shows it again.
    NotAllowed(String),
    Unreachable(String),
}

impl std::fmt::Display for ConnectFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Self::NotAllowed(message) | Self::Unreachable(message)) = self;
        f.write_str(message)
    }
}

impl std::error::Error for ConnectFailure {}

pub fn needs_user_approval(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ConnectFailure>(),
        Some(ConnectFailure::NotAllowed(_))
    )
}

struct BrowserWsConn {
    next_id: AtomicU64,
    outbound_tx: mpsc::UnboundedSender<String>,
    pending_rpc: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value>>>>>,
    session_routes: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<String>>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

impl BrowserWsConn {
    async fn connect(ws_url: String, port: u16) -> Result<Arc<Self>, ConnectFailure> {
        let unreachable = || {
            ConnectFailure::Unreachable(format!(
                "Gagal terhubung ke Browser WebSocket Chrome di 127.0.0.1:{port}."
            ))
        };
        if !is_local_port_open(port).await {
            return Err(unreachable());
        }
        let mut request = ws_url.as_str().into_client_request().map_err(|_| {
            ConnectFailure::Unreachable("URL Browser WebSocket Chrome CDP tidak valid.".into())
        })?;
        if let Ok(hv) = HeaderValue::from_str(&cdp_host_header(port)) {
            request.headers_mut().insert("Host", hv);
        }

        let mut ws_config = WebSocketConfig::default();
        ws_config.max_message_size = Some(CDP_MAX_MESSAGE_BYTES);
        ws_config.max_frame_size = Some(CDP_MAX_MESSAGE_BYTES);

        let (stream, _) = timeout(
            CDP_WS_CONNECT_TIMEOUT,
            connect_async_with_config(request, Some(ws_config), false),
        )
        .await
        .map_err(|_| {
            ConnectFailure::NotAllowed(
                "Izin debugging di Chrome belum dijawab. Klik 'Hubungkan sekarang', lalu 'Allow' di Chrome.".into(),
            )
        })?
        .map_err(|error| match error {
            TungError::Http(response) if response.status() == 403 => ConnectFailure::NotAllowed(
                "Chrome menolak izin debugging. Klik 'Hubungkan sekarang', lalu 'Allow' di Chrome.".into(),
            ),
            _ => unreachable(),
        })?;

        let (mut ws_tx, mut ws_rx) = stream.split();
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<String>();
        let pending_rpc: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let session_routes: Arc<Mutex<HashMap<String, mpsc::UnboundedSender<String>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let pending_writer = Arc::clone(&pending_rpc);
        let routes_writer = Arc::clone(&session_routes);
        let closed_writer = Arc::clone(&closed);

        tokio::spawn(async move {
            while let Some(text) = outbound_rx.recv().await {
                if ws_tx.send(TungMessage::Text(text.into())).await.is_err() {
                    break;
                }
            }
            closed_writer.store(true, Ordering::SeqCst);
            let mut waiters = pending_writer.lock().await;
            for (_, tx) in waiters.drain() {
                let _ = tx.send(Err(anyhow::anyhow!("Koneksi Chrome CDP terputus.")));
            }
            routes_writer.lock().await.clear();
        });

        let pending_reader = Arc::clone(&pending_rpc);
        let routes_reader = Arc::clone(&session_routes);
        let closed_reader = Arc::clone(&closed);

        tokio::spawn(async move {
            while let Some(Ok(msg)) = ws_rx.next().await {
                let text = match msg {
                    TungMessage::Text(t) => t.to_string(),
                    TungMessage::Close(_) => break,
                    _ => continue,
                };
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };

                // Route messages belonging to an attached flat session first
                if let Some(session_id) = val.get("sessionId").and_then(|v| v.as_str()) {
                    let tx_opt = routes_reader.lock().await.get(session_id).cloned();
                    if let Some(tx) = tx_opt {
                        let _ = tx.send(text);
                        continue;
                    }
                }

                // The tab was closed or replaced: dropping its route ends the relay, so the UI
                // reconnects instead of showing a frozen page.
                if val.get("method").and_then(|v| v.as_str()) == Some("Target.detachedFromTarget") {
                    if let Some(session_id) =
                        val.pointer("/params/sessionId").and_then(|v| v.as_str())
                    {
                        routes_reader.lock().await.remove(session_id);
                    }
                    continue;
                }

                // Otherwise resolve browser-level RPC waiter by `id`
                if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                    if let Some(waiter) = pending_reader.lock().await.remove(&id) {
                        if let Some(err) = val.get("error") {
                            let msg = err
                                .get("message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("Perintah CDP ditolak oleh Chrome.");
                            let _ = waiter.send(Err(anyhow::anyhow!("{msg}")));
                        } else {
                            let result = val
                                .get("result")
                                .cloned()
                                .unwrap_or(serde_json::Value::Object(Default::default()));
                            let _ = waiter.send(Ok(result));
                        }
                    }
                }
            }

            closed_reader.store(true, Ordering::SeqCst);
            let mut waiters = pending_reader.lock().await;
            for (_, tx) in waiters.drain() {
                let _ = tx.send(Err(anyhow::anyhow!("Koneksi Chrome CDP berakhir.")));
            }
            routes_reader.lock().await.clear();
        });

        Ok(Arc::new(Self {
            next_id: AtomicU64::new(100_000),
            outbound_tx,
            pending_rpc,
            session_routes,
            closed,
        }))
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    async fn call(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        ensure!(!self.is_closed(), "Koneksi Chrome CDP sudah tertutup.");
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending_rpc.lock().await.insert(id, tx);

        let payload = serde_json::json!({
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();

        if self.outbound_tx.send(payload).is_err() {
            self.pending_rpc.lock().await.remove(&id);
            bail!("Gagal mengirim perintah ke Chrome CDP.");
        }

        match timeout(CDP_RPC_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => bail!("Koneksi Chrome CDP terputus saat menunggu respons."),
            Err(_) => {
                self.pending_rpc.lock().await.remove(&id);
                bail!(
                    "Timeout menunggu respons dari Chrome. Jika muncul dialog izin debugging di Chrome, klik 'Allow'."
                );
            }
        }
    }

    async fn register_session(&self, session_id: String, tx: mpsc::UnboundedSender<String>) {
        self.session_routes.lock().await.insert(session_id, tx);
    }

    async fn unregister_session(&self, session_id: &str) {
        self.session_routes.lock().await.remove(session_id);
    }

    fn send_raw(&self, text: String) -> Result<()> {
        ensure!(!self.is_closed(), "Koneksi Chrome CDP sudah tertutup.");
        self.outbound_tx
            .send(text)
            .map_err(|_| anyhow::anyhow!("Gagal meneruskan pesan ke Chrome CDP."))
    }
}

impl ChromeBrowserPool {
    async fn slot(&self, port: u16) -> Arc<Mutex<PoolSlot>> {
        Arc::clone(self.slots.lock().await.entry(port).or_default())
    }

    /// One connection attempt at a time per port: each one can make Chrome ask the user for
    /// permission. The attempt runs in its own task so a caller that goes away does not cancel
    /// a prompt the user is about to accept.
    async fn get_or_connect(&self, port: u16, ws_path: &str) -> Result<Arc<BrowserWsConn>> {
        let ws_url = format!("{}{}", build_ws_base("127.0.0.1", port), ws_path);
        let slot = self.slot(port).await;
        let asked_at = Instant::now();
        let mut guard = slot.lock_owned().await;
        // The path is not compared: right after a restart DevToolsActivePort can still hold the
        // previous one, and an open connection to this port is always the current browser.
        if let Some(existing) = &guard.conn
            && !existing.is_closed()
        {
            return Ok(Arc::clone(existing));
        }
        if let Some((failed_at, failed_url, failure)) = &guard.last_failure
            && *failed_at >= asked_at
            && *failed_url == ws_url
        {
            return Err(failure.clone().into());
        }
        let attempt = tokio::spawn(async move {
            let result = BrowserWsConn::connect(ws_url.clone(), port).await;
            match &result {
                Ok(conn) => {
                    guard.conn = Some(Arc::clone(conn));
                    guard.last_failure = None;
                }
                Err(failure) => {
                    guard.conn = None;
                    guard.last_failure = Some((Instant::now(), ws_url, failure.clone()));
                }
            }
            result
        });
        Ok(attempt.await.context("Koneksi Chrome CDP dibatalkan.")??)
    }

    /// The open connection for this browser, without ever starting a new one. Waits for an
    /// attempt that is already under way.
    async fn open_connection(&self, port: u16) -> Option<Arc<BrowserWsConn>> {
        let slot = self.slot(port).await;
        let guard = slot.lock().await;
        let conn = guard.conn.as_ref()?;
        (!conn.is_closed()).then(|| Arc::clone(conn))
    }
}

fn default_cdp_host() -> String {
    "127.0.0.1".to_string()
}

fn default_cdp_port() -> u16 {
    9222
}

pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim().to_ascii_lowercase();
    trimmed == "127.0.0.1" || trimmed == "localhost" || trimmed == "::1" || trimmed == "[::1]"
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

pub fn parse_devtools_active_port(raw: &str, browser_label: &str) -> Option<DevToolsActivePortInfo> {
    let mut lines = raw.lines().map(str::trim).filter(|line| !line.is_empty());
    let port: u16 = lines.next()?.parse().ok()?;
    let ws_path = lines.next()?;
    if port == 0 || !ws_path.starts_with("/devtools/browser/") {
        return None;
    }
    Some(DevToolsActivePortInfo {
        port,
        ws_path: ws_path.to_string(),
        browser_label: browser_label.to_string(),
    })
}

fn default_browser_user_data_dirs() -> Vec<(&'static str, PathBuf)> {
    let mut out = Vec::new();
    #[cfg(target_os = "windows")]
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let base = PathBuf::from(local_app_data);
        out.push(("Chrome", base.join(r"Google\Chrome\User Data")));
        out.push(("Brave", base.join(r"BraveSoftware\Brave-Browser\User Data")));
        out.push(("Edge", base.join(r"Microsoft\Edge\User Data")));
        out.push(("Chromium", base.join(r"Chromium\User Data")));
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        let base = PathBuf::from(home).join("Library/Application Support");
        out.push(("Chrome", base.join("Google/Chrome")));
        out.push(("Brave", base.join("BraveSoftware/Brave-Browser")));
        out.push(("Edge", base.join("Microsoft Edge")));
        out.push(("Chromium", base.join("Chromium")));
    }
    #[cfg(all(unix, not(target_os = "macos"), not(target_os = "android")))]
    if let Some(home) = std::env::var_os("HOME") {
        let base = PathBuf::from(home).join(".config");
        out.push(("Chrome", base.join("google-chrome")));
        out.push(("Brave", base.join("BraveSoftware/Brave-Browser")));
        out.push(("Chromium", base.join("chromium")));
        out.push(("Edge", base.join("microsoft-edge")));
    }
    out
}

pub fn normalize_browser_kind(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "chrome" | "google-chrome" => "chrome",
        "brave" | "brave-browser" => "brave",
        "electron" => "electron",
        _ => "auto",
    }
}

pub fn browser_display_name(kind: &str) -> &'static str {
    match normalize_browser_kind(kind) {
        "chrome" => "Chrome",
        "brave" => "Brave",
        "electron" => "Electron",
        _ => "Browser",
    }
}

fn matches_browser_label(label: &str, browser_kind: &str) -> bool {
    match normalize_browser_kind(browser_kind) {
        "chrome" => label.eq_ignore_ascii_case("Chrome"),
        "brave" => label.eq_ignore_ascii_case("Brave"),
        "electron" => false,
        _ => true,
    }
}

pub fn discover_devtools_active_port(
    requested_port: u16,
    browser_kind: &str,
) -> Option<DevToolsActivePortInfo> {
    if normalize_browser_kind(browser_kind) == "electron" {
        return None;
    }
    let mut fallback = None;
    for (label, dir) in default_browser_user_data_dirs() {
        if !matches_browser_label(label, browser_kind) {
            continue;
        }
        let file = dir.join("DevToolsActivePort");
        let Ok(raw) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Some(info) = parse_devtools_active_port(&raw, label) else {
            continue;
        };
        if info.port == requested_port {
            return Some(info);
        }
        if fallback.is_none() {
            fallback = Some(info);
        }
    }
    fallback.filter(|info| requested_port == 9222 || info.port == requested_port)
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

/// Windows retries a refused loopback connection for about 2 seconds before reporting it.
async fn is_local_port_open(port: u16) -> bool {
    timeout(
        Duration::from_millis(500),
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    .is_ok_and(|result| result.is_ok())
}

fn build_cdp_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(CDP_HTTP_TIMEOUT)
        .no_proxy()
        .build()
        .context("Gagal membuat HTTP client untuk Chrome CDP.")
}

fn summarize_windows(targets: &[ChromeTargetInfo]) -> Vec<ChromeWindowInfo> {
    let mut order: Vec<i64> = Vec::new();
    let mut grouped: HashMap<i64, (usize, String, Option<String>)> = HashMap::new();
    for target in targets {
        let Some(wid) = target.window_id else {
            continue;
        };
        let entry = grouped.entry(wid).or_insert_with(|| {
            order.push(wid);
            (0, String::new(), target.window_state.clone())
        });
        entry.0 += 1;
        if entry.1.is_empty() {
            let candidate = target.title.trim();
            if !candidate.is_empty() {
                entry.1 = candidate.to_string();
            } else if !target.url.trim().is_empty() {
                entry.1 = target.url.trim().to_string();
            }
        }
        if entry.2.is_none() && target.window_state.is_some() {
            entry.2 = target.window_state.clone();
        }
    }
    order
        .into_iter()
        .filter_map(|wid| {
            let (tab_count, title, window_state) = grouped.remove(&wid)?;
            Some(ChromeWindowInfo {
                window_id: wid,
                tab_count,
                title,
                window_state,
            })
        })
        .collect()
}

async fn enrich_targets_with_windows(
    conn: &BrowserWsConn,
    targets: &mut [ChromeTargetInfo],
) -> Vec<ChromeWindowInfo> {
    if targets.is_empty() {
        return Vec::new();
    }
    let lookups = targets.iter().map(|target| {
        let id = target.id.clone();
        async move {
            conn.call(
                "Browser.getWindowForTarget",
                serde_json::json!({ "targetId": id }),
            )
            .await
            .ok()
        }
    });
    let results = futures_util::future::join_all(lookups).await;
    for (target, res) in targets.iter_mut().zip(results) {
        if let Some(val) = res {
            target.window_id = val.get("windowId").and_then(|v| v.as_i64());
            target.window_state = val
                .get("bounds")
                .and_then(|b| b.get("windowState"))
                .and_then(|s| s.as_str())
                .map(str::to_string);
        }
    }
    summarize_windows(targets)
}

async fn fetch_targets_via_http(
    pool: &ChromeBrowserPool,
    host: &str,
    port: u16,
) -> Result<ChromeTargetsResponse> {
    if host == "127.0.0.1" && !is_local_port_open(port).await {
        bail!("Browser belum menerima koneksi di {host}:{port}.");
    }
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
                "Chrome CDP tidak terjangkau di {host}:{port}. Aktifkan chrome://inspect/#remote-debugging di Chrome utama."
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
    let user_agent = version_json
        .get("User-Agent")
        .and_then(|v| v.as_str())
        .unwrap_or("")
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

    let mut targets: Vec<ChromeTargetInfo> = raw_targets
        .into_iter()
        .filter(|t| t.target_type == "page")
        .collect();

    let mut windows = Vec::new();
    if is_loopback_host(host)
        && let Some(ws_url) = version_json
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
        && let Ok(parsed) = url::Url::parse(ws_url)
        && parsed.path().starts_with("/devtools/browser/")
        && let Ok(conn) = pool.get_or_connect(port, parsed.path()).await
    {
        windows = enrich_targets_with_windows(&conn, &mut targets).await;
    }

    Ok(ChromeTargetsResponse {
        host: host.to_string(),
        port,
        browser,
        user_agent,
        protocol_version,
        mode: "http".to_string(),
        windows,
        targets,
    })
}

async fn fetch_targets_via_browser_ws(
    pool: &ChromeBrowserPool,
    active: &DevToolsActivePortInfo,
) -> Result<ChromeTargetsResponse> {
    let conn = pool.get_or_connect(active.port, &active.ws_path).await?;
    // Keep the connection when Chrome is merely slow to answer: replacing it would show the
    // permission prompt again. A dead one is already marked closed.
    let version_res = conn
        .call("Browser.getVersion", serde_json::json!({}))
        .await?;
    let targets_res = conn
        .call("Target.getTargets", serde_json::json!({}))
        .await?;

    let browser = version_res
        .get("product")
        .and_then(|v| v.as_str())
        .unwrap_or(&active.browser_label)
        .to_string();
    let protocol_version = version_res
        .get("protocolVersion")
        .and_then(|v| v.as_str())
        .unwrap_or("1.3")
        .to_string();

    let mut targets = Vec::new();
    if let Some(items) = targets_res.get("targetInfos").and_then(|v| v.as_array()) {
        for item in items {
            let target_type = item
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if target_type != "page" {
                continue;
            }
            let Some(id) = item.get("targetId").and_then(|v| v.as_str()) else {
                continue;
            };
            targets.push(ChromeTargetInfo {
                id: id.to_string(),
                title: item
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                url: item
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                target_type: target_type.to_string(),
                favicon_url: None,
                web_socket_debugger_url: None,
                window_id: None,
                window_state: None,
            });
        }
    }

    let windows = enrich_targets_with_windows(&conn, &mut targets).await;

    Ok(ChromeTargetsResponse {
        host: "127.0.0.1".to_string(),
        port: active.port,
        browser,
        user_agent: String::new(),
        protocol_version,
        mode: "main-profile".to_string(),
        windows,
        targets,
    })
}

pub async fn fetch_targets(
    pool: &ChromeBrowserPool,
    host: &str,
    port: u16,
    browser_kind: &str,
) -> Result<ChromeTargetsResponse> {
    ensure!(port > 0, "Port Chrome CDP tidak valid.");
    match fetch_targets_via_http(pool, host, port).await {
        Ok(resp) => Ok(resp),
        Err(http_err) => {
            if normalize_browser_kind(browser_kind) == "electron" {
                bail!(
                    "CDP aplikasi Electron tidak terjangkau di {host}:{port}. Tutup lalu jalankan ulang aplikasi Electron dengan flag --remote-debugging-port={port} (pastikan port tidak bentrok dengan proses lain)."
                );
            }
            if is_loopback_host(host) {
                if let Some(active) = discover_devtools_active_port(port, browser_kind) {
                    return fetch_targets_via_browser_ws(pool, &active).await;
                }
            }
            Err(http_err)
        }
    }
}

pub async fn open_new_tab(
    pool: &ChromeBrowserPool,
    host: &str,
    port: u16,
    raw_url: &str,
    browser_kind: &str,
) -> Result<ChromeTargetInfo> {
    ensure!(port > 0, "Port Chrome CDP tidak valid.");
    let target_url = normalize_cdp_url(raw_url);

    let client = build_cdp_http_client()?;
    let base = build_http_base(host, port);
    let host_header = cdp_host_header(port);
    let encoded = url::form_urlencoded::byte_serialize(target_url.as_bytes()).collect::<String>();
    let endpoint = format!("{base}/json/new?{encoded}");

    let http_attempt = async {
        let mut resp = client
            .put(&endpoint)
            .header(reqwest::header::HOST, &host_header)
            .send()
            .await?;
        if resp.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            resp = client
                .get(&endpoint)
                .header(reqwest::header::HOST, &host_header)
                .send()
                .await?;
        }
        if !resp.status().is_success() {
            bail!("HTTP {}", resp.status().as_u16());
        }
        let body = resp.bytes().await?;
        Ok::<ChromeTargetInfo, anyhow::Error>(serde_json::from_slice(&body)?)
    }
    .await;

    match http_attempt {
        Ok(tab) => Ok(tab),
        Err(http_err) => {
            if is_loopback_host(host) {
                if let Some(active) = discover_devtools_active_port(port, browser_kind) {
                    let conn = pool.get_or_connect(active.port, &active.ws_path).await?;
                    let res = conn
                        .call("Target.createTarget", serde_json::json!({ "url": target_url }))
                        .await?;
                    let id = res
                        .get("targetId")
                        .and_then(|v| v.as_str())
                        .ok_or_else(|| anyhow::anyhow!("Chrome tidak mengembalikan ID tab baru."))?;
                    return Ok(ChromeTargetInfo {
                        id: id.to_string(),
                        title: String::new(),
                        url: target_url,
                        target_type: "page".to_string(),
                        favicon_url: None,
                        web_socket_debugger_url: None,
                        window_id: None,
                        window_state: None,
                    });
                }
            }
            Err(http_err).context(format!("Gagal membuka tab baru di Chrome {host}:{port}."))
        }
    }
}

pub async fn close_tab(
    pool: &ChromeBrowserPool,
    host: &str,
    port: u16,
    target_id: &str,
    browser_kind: &str,
) -> Result<()> {
    ensure!(port > 0, "Port Chrome CDP tidak valid.");
    let id = validate_target_id(target_id)?;
    let client = build_cdp_http_client()?;
    let base = build_http_base(host, port);
    let host_header = cdp_host_header(port);
    let endpoint = format!("{base}/json/close/{id}");

    let ok = client
        .get(&endpoint)
        .header(reqwest::header::HOST, &host_header)
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false);
    if ok {
        return Ok(());
    }

    if is_loopback_host(host) {
        if let Some(active) = discover_devtools_active_port(port, browser_kind) {
            let conn = pool.get_or_connect(active.port, &active.ws_path).await?;
            conn.call("Target.closeTarget", serde_json::json!({ "targetId": id }))
                .await?;
            return Ok(());
        }
    }
    bail!("Gagal menutup tab Chrome di {host}:{port}.");
}

/// Keep Chrome painting while other windows cover it. Without these a covered window counts as
/// hidden: it sends no screencast frames and each click takes seconds. Only applies when
/// ShellCrab starts the browser; a browser that is already running ignores them.
const PAINT_WHEN_COVERED_ARGS: [&str; 2] = [
    "--disable-features=CalculateNativeWinOcclusion",
    "--disable-backgrounding-occluded-windows",
];

/// Chrome does not draw a tab it never displayed (opened in the background, or unloaded by
/// Memory Saver) and answers no screenshot of it. Displaying it for a moment is enough, so do
/// that and move the window back behind whatever the user was working in.
pub async fn glimpse_tab(
    pool: &ChromeBrowserPool,
    host: &str,
    port: u16,
    target_id: &str,
    browser_kind: &str,
    hold: Duration,
) -> Result<()> {
    let before = crate::app_window::window_order();
    activate_tab(pool, host, port, target_id, browser_kind).await?;
    if !is_loopback_host(host) {
        return Ok(());
    }
    tokio::time::sleep(hold.min(Duration::from_secs(2))).await;
    // The window comes forward a moment after Chrome confirms the command.
    for _ in 0..20 {
        if crate::app_window::send_browser_back(&before) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    Ok(())
}

pub async fn activate_tab(
    pool: &ChromeBrowserPool,
    host: &str,
    port: u16,
    target_id: &str,
    browser_kind: &str,
) -> Result<()> {
    ensure!(port > 0, "Port Chrome CDP tidak valid.");
    let id = validate_target_id(target_id)?;
    let client = build_cdp_http_client()?;
    let base = build_http_base(host, port);
    let host_header = cdp_host_header(port);
    let endpoint = format!("{base}/json/activate/{id}");

    let ok = client
        .get(&endpoint)
        .header(reqwest::header::HOST, &host_header)
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false);
    if ok {
        return Ok(());
    }

    if is_loopback_host(host) {
        if let Some(active) = discover_devtools_active_port(port, browser_kind) {
            let conn = pool.get_or_connect(active.port, &active.ws_path).await?;
            conn.call(
                "Target.activateTarget",
                serde_json::json!({ "targetId": id }),
            )
            .await?;
            return Ok(());
        }
    }
    bail!("Gagal mengaktifkan tab Chrome di {host}:{port}.");
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn find_browser_executable(browser_kind: &str) -> Option<PathBuf> {
    let kind = normalize_browser_kind(browser_kind);
    #[cfg(target_os = "windows")]
    {
        let mut candidates: Vec<PathBuf> = Vec::new();
        for env_key in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
            if let Some(root) = std::env::var_os(env_key) {
                let base = PathBuf::from(root);
                if kind == "chrome" {
                    candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
                } else if kind == "brave" {
                    candidates.push(base.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
                } else {
                    candidates.push(base.join(r"Google\Chrome\Application\chrome.exe"));
                    candidates.push(base.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
                    candidates.push(base.join(r"Microsoft\Edge\Application\msedge.exe"));
                    candidates.push(base.join(r"Chromium\Application\chrome.exe"));
                }
            }
        }
        return candidates.into_iter().find(|path| path.is_file());
    }

    #[cfg(target_os = "macos")]
    {
        let candidates: Vec<&str> = match kind {
            "chrome" => vec!["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"],
            "brave" => vec!["/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"],
            _ => vec![
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
                "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
            ],
        };
        return candidates
            .into_iter()
            .map(PathBuf::from)
            .find(|path| path.is_file());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let (abs_candidates, path_names): (Vec<&str>, Vec<&str>) = match kind {
            "chrome" => (
                vec!["/usr/bin/google-chrome", "/usr/bin/google-chrome-stable"],
                vec!["google-chrome", "google-chrome-stable"],
            ),
            "brave" => (
                vec!["/usr/bin/brave-browser", "/usr/bin/brave"],
                vec!["brave-browser", "brave"],
            ),
            _ => (
                vec![
                    "/usr/bin/google-chrome",
                    "/usr/bin/google-chrome-stable",
                    "/usr/bin/brave-browser",
                    "/usr/bin/chromium",
                    "/usr/bin/chromium-browser",
                    "/snap/bin/chromium",
                    "/usr/bin/microsoft-edge",
                ],
                vec![
                    "google-chrome",
                    "google-chrome-stable",
                    "brave-browser",
                    "chromium",
                    "chromium-browser",
                    "microsoft-edge",
                ],
            ),
        };
        for path in abs_candidates {
            let p = PathBuf::from(path);
            if p.is_file() {
                return Some(p);
            }
        }
        if let Some(path_env) = std::env::var_os("PATH") {
            for name in path_names {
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

fn browser_label_of(executable: &std::path::Path) -> &'static str {
    let path = executable.to_string_lossy().to_ascii_lowercase();
    if is_google_chrome(executable) {
        "Chrome"
    } else if path.contains("brave") {
        "Brave"
    } else if path.contains("edge") {
        "Edge"
    } else {
        "Chromium"
    }
}

/// Whether a browser currently runs on this profile directory.
fn is_profile_in_use(user_data_dir: &std::path::Path) -> bool {
    // Windows: the browser deletes this file when it exits, even after a crash.
    #[cfg(windows)]
    {
        user_data_dir.join("lockfile").exists()
    }
    // Elsewhere: a link to "<host>-<pid>" that a crash can leave behind.
    #[cfg(not(windows))]
    {
        std::fs::read_link(user_data_dir.join("SingletonLock"))
            .ok()
            .and_then(|link| {
                let link = link.to_string_lossy().into_owned();
                link.rsplit('-').next()?.parse::<u32>().ok()
            })
            .is_some_and(|pid| {
                std::process::Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
            })
    }
}

/// The "Allow remote debugging for this browser instance" checkbox.
fn is_remote_debugging_enabled(user_data_dir: &std::path::Path) -> bool {
    std::fs::read(user_data_dir.join("Local State"))
        .ok()
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .and_then(|state| {
            state
                .pointer("/devtools/remote_debugging/user-enabled")?
                .as_bool()
        })
        .unwrap_or(false)
}

fn is_google_chrome(executable: &std::path::Path) -> bool {
    let path = executable.to_string_lossy().to_ascii_lowercase().replace('\\', "/");
    ["google/chrome", "google chrome", "google-chrome"]
        .iter()
        .any(|name| path.contains(name))
}

pub async fn launch_local_chrome(
    pool: &ChromeBrowserPool,
    port: u16,
    raw_url: &str,
    browser_kind: &str,
) -> Result<ChromeLaunchResponse> {
    let kind = normalize_browser_kind(browser_kind);
    let label = browser_display_name(kind);
    ensure!(port > 0, "Port Browser CDP tidak valid.");

    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (pool, raw_url, kind, label);
        bail!("Meluncurkan browser lokal hanya didukung di perangkat desktop (Windows, Linux, macOS).");
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        if fetch_targets(pool, "127.0.0.1", port, kind).await.is_ok() {
            return Ok(ChromeLaunchResponse {
                launched: false,
                already_running: true,
                needs_remote_debug_toggle: false,
                executable: String::new(),
                port,
                message: format!("{label} profil utama sudah aktif di port {port}."),
            });
        }

        let executable = find_browser_executable(kind).ok_or_else(|| {
            let msg = match kind {
                "chrome" => "Google Chrome tidak ditemukan di komputer ini.",
                "brave" => "Brave Browser tidak ditemukan di komputer ini.",
                _ => "Browser berbasis Chromium (Google Chrome, Brave, atau Edge) tidak ditemukan di komputer ini.",
            };
            anyhow::anyhow!(msg)
        })?;

        let browser = browser_label_of(&executable);
        let user_data_dir = default_browser_user_data_dirs()
            .into_iter()
            .find(|(name, _)| *name == browser)
            .map(|(_, dir)| dir);
        let running = user_data_dir.as_deref().is_some_and(is_profile_in_use);
        let debugging_enabled = user_data_dir.as_deref().is_some_and(is_remote_debugging_enabled);
        if running && debugging_enabled {
            // It is about to accept connections, or it was started with a port switch that
            // blocks the server. Opening another window would help neither.
            return Ok(ChromeLaunchResponse {
                launched: false,
                already_running: true,
                needs_remote_debug_toggle: false,
                executable: executable.to_string_lossy().into_owned(),
                port,
                message: format!(
                    "{browser} terbuka tetapi belum menerima koneksi. Jika tetap begini, tutup {browser} sepenuhnya; ShellCrab akan membukanya lagi."
                ),
            });
        }

        let takes_port_switch = !is_google_chrome(&executable);
        let needs_toggle = !debugging_enabled && (running || !takes_port_switch);
        let inspect_url = if browser == "Brave" {
            "brave://inspect/#remote-debugging"
        } else {
            "chrome://inspect/#remote-debugging"
        };

        // Launch using the user's MAIN browser profile (no separate --user-data-dir).
        // Brave and Chromium take --remote-debugging-port there. Google Chrome 136+ does not, and
        // the switch also stops the server enabled at inspect/#remote-debugging, so leave it out.
        let mut cmd = std::process::Command::new(&executable);
        if takes_port_switch {
            cmd.arg(format!("--remote-debugging-port={port}"));
        }
        if !raw_url.trim().is_empty() {
            cmd.arg(normalize_cdp_url(raw_url));
        } else if needs_toggle {
            cmd.arg(inspect_url);
        }
        cmd.args(PAINT_WHEN_COVERED_ARGS)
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

        // The caller keeps retrying the connection, so there is no need to wait here.
        Ok(ChromeLaunchResponse {
            launched: true,
            already_running: running,
            needs_remote_debug_toggle: needs_toggle,
            executable: executable.to_string_lossy().into_owned(),
            port,
            message: if needs_toggle {
                format!(
                    "Sekali saja: di {browser}, buka {inspect_url} lalu centang 'Allow remote debugging for this browser instance'."
                )
            } else {
                format!("Membuka {browser}…")
            },
        })
    }
}

pub async fn relay_cdp_websocket(
    pool: Arc<ChromeBrowserPool>,
    client_socket: WebSocket,
    host: String,
    port: u16,
    target_id: String,
    browser_kind: String,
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

    // The main profile only has the browser-level connection; trying the page-level one first
    // costs time and may ask the user for permission again.
    let main_profile = if is_loopback_host(&host)
        && let Some(active) = discover_devtools_active_port(port, &browser_kind)
    {
        pool.open_connection(active.port).await.is_some()
    } else {
        false
    };

    // Otherwise try direct page-level WebSocket (/devtools/page/<targetId>) for classic CDP.
    let page_ws_url = format!("{}/devtools/page/{target_id}", build_ws_base(&host, port));
    let mut ws_config = WebSocketConfig::default();
    ws_config.max_message_size = Some(CDP_MAX_MESSAGE_BYTES);
    ws_config.max_frame_size = Some(CDP_MAX_MESSAGE_BYTES);

    let direct_upstream = if main_profile {
        None
    } else if let Ok(mut request) = page_ws_url.into_client_request() {
        if let Ok(hv) = HeaderValue::from_str(&cdp_host_header(port)) {
            request.headers_mut().insert("Host", hv);
        }
        timeout(
            Duration::from_secs(3),
            connect_async_with_config(request, Some(ws_config), false),
        )
        .await
        .ok()
        .and_then(|res| res.ok())
        .map(|(stream, _)| stream)
    } else {
        None
    };

    if let Some(upstream) = direct_upstream {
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
        return;
    }

    // Fallback: Chrome 136+ main-profile Browser-level CDP via DevToolsActivePort (flatten session).
    if !is_loopback_host(&host) {
        let mut ws = client_socket;
        let _ = ws
            .send(AxumMessage::Close(Some(CloseFrame {
                code: 1011,
                reason: format!("Gagal terhubung ke tab Chrome CDP di {host}:{port}.").into(),
            })))
            .await;
        return;
    }

    let Some(active) = discover_devtools_active_port(port, &browser_kind) else {
        let mut ws = client_socket;
        let _ = ws
            .send(AxumMessage::Close(Some(CloseFrame {
                code: 1011,
                reason: "DevToolsActivePort tidak ditemukan. Aktifkan chrome://inspect/#remote-debugging di Chrome utama.".into(),
            })))
            .await;
        return;
    };

    let conn = match pool.get_or_connect(active.port, &active.ws_path).await {
        Ok(c) => c,
        Err(error) => {
            let mut ws = client_socket;
            let _ = ws
                .send(AxumMessage::Close(Some(CloseFrame {
                    code: 1011,
                    reason: error.to_string().into(),
                })))
                .await;
            return;
        }
    };

    let attach_res = match conn
        .call(
            "Target.attachToTarget",
            serde_json::json!({ "targetId": target_id, "flatten": true }),
        )
        .await
    {
        Ok(v) => v,
        Err(error) => {
            let mut ws = client_socket;
            let _ = ws
                .send(AxumMessage::Close(Some(CloseFrame {
                    code: 1011,
                    reason: format!("Gagal attach ke tab Chrome: {error}").into(),
                })))
                .await;
            return;
        }
    };

    let Some(session_id) = attach_res
        .get("sessionId")
        .and_then(|v| v.as_str())
        .map(str::to_string)
    else {
        let mut ws = client_socket;
        let _ = ws
            .send(AxumMessage::Close(Some(CloseFrame {
                code: 1011,
                reason: "Chrome tidak mengembalikan sessionId saat attach tab.".into(),
            })))
            .await;
        return;
    };

    let (session_tx, mut session_rx) = mpsc::unbounded_channel::<String>();
    conn.register_session(session_id.clone(), session_tx).await;

    let (mut client_tx, mut client_rx) = client_socket.split();
    let conn_in = Arc::clone(&conn);
    let sid_in = session_id.clone();

    let client_to_browser = async move {
        while let Some(Ok(msg)) = client_rx.next().await {
            match msg {
                AxumMessage::Text(text) => {
                    if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(text.as_str()) {
                        if let Some(obj) = json.as_object_mut() {
                            obj.insert(
                                "sessionId".to_string(),
                                serde_json::Value::String(sid_in.clone()),
                            );
                            if conn_in.send_raw(json.to_string()).is_err() {
                                break;
                            }
                        }
                    }
                }
                AxumMessage::Close(_) => break,
                _ => {}
            }
        }
    };

    let browser_to_client = async move {
        while let Some(text) = session_rx.recv().await {
            if client_tx.send(AxumMessage::Text(text.into())).await.is_err() {
                break;
            }
        }
    };

    tokio::select! {
        _ = client_to_browser => {}
        _ = browser_to_client => {}
    }

    conn.unregister_session(&session_id).await;
    let _ = conn
        .call(
            "Target.detachFromTarget",
            serde_json::json!({ "sessionId": session_id }),
        )
        .await;
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_google_chrome_is_launched_without_the_port_switch() {
        let chrome = |path: &str| super::is_google_chrome(std::path::Path::new(path));
        assert!(chrome(r"C:\Program Files\Google\Chrome\Application\chrome.exe"));
        assert!(chrome("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"));
        assert!(chrome("/usr/bin/google-chrome-stable"));
        assert!(!chrome(r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe"));
        assert!(!chrome("/usr/bin/chromium-browser"));
    }

    use super::{
        ChromeTargetInfo, browser_display_name, is_loopback_host, matches_browser_label,
        normalize_browser_kind, normalize_cdp_url, parse_devtools_active_port, summarize_windows,
        validate_target_id,
    };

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
        assert_eq!(
            normalize_cdp_url("http://localhost:3000"),
            "http://localhost:3000"
        );
        assert_eq!(normalize_cdp_url("chrome://settings"), "chrome://settings");
    }

    #[test]
    fn parses_devtools_active_port_file() {
        let sample = "9222\n/devtools/browser/96d341f0-345e-4205-8cd6-410fa83ac30f\n";
        let info = parse_devtools_active_port(sample, "Chrome").unwrap();
        assert_eq!(info.port, 9222);
        assert_eq!(
            info.ws_path,
            "/devtools/browser/96d341f0-345e-4205-8cd6-410fa83ac30f"
        );
        assert_eq!(info.browser_label, "Chrome");
        assert!(parse_devtools_active_port("invalid\n/foo", "Chrome").is_none());
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("localhost"));
        assert!(!is_loopback_host("192.168.1.5"));

        assert_eq!(normalize_browser_kind("Brave"), "brave");
        assert_eq!(normalize_browser_kind("google-chrome"), "chrome");
        assert_eq!(normalize_browser_kind(""), "auto");
        assert_eq!(browser_display_name("brave"), "Brave");
        assert_eq!(browser_display_name("chrome"), "Chrome");
        assert!(matches_browser_label("Brave", "brave"));
        assert!(!matches_browser_label("Chrome", "brave"));
        assert!(matches_browser_label("Brave", "auto"));
    }

    #[test]
    fn groups_targets_into_windows_preserving_order() {
        let targets = vec![
            ChromeTargetInfo {
                id: "t1".into(),
                title: "Shopee".into(),
                url: "https://seller.shopee.co.id/".into(),
                target_type: "page".into(),
                favicon_url: None,
                web_socket_debugger_url: None,
                window_id: Some(101),
                window_state: Some("normal".into()),
            },
            ChromeTargetInfo {
                id: "t2".into(),
                title: "WhatsApp".into(),
                url: "https://web.whatsapp.com/".into(),
                target_type: "page".into(),
                favicon_url: None,
                web_socket_debugger_url: None,
                window_id: Some(202),
                window_state: Some("maximized".into()),
            },
            ChromeTargetInfo {
                id: "t3".into(),
                title: "Repliz".into(),
                url: "https://repliz.com/".into(),
                target_type: "page".into(),
                favicon_url: None,
                web_socket_debugger_url: None,
                window_id: Some(101),
                window_state: Some("normal".into()),
            },
        ];
        let windows = summarize_windows(&targets);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].window_id, 101);
        assert_eq!(windows[0].tab_count, 2);
        assert_eq!(windows[0].title, "Shopee");
        assert_eq!(windows[1].window_id, 202);
        assert_eq!(windows[1].tab_count, 1);
        assert_eq!(windows[1].title, "WhatsApp");
    }

    async fn fake_browser(
        reject: bool,
    ) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>, tokio::task::JoinHandle<()>) {
        use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let prompts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = prompts.clone();
        let server = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                let mut first = [0_u8; 1];
                if stream.peek(&mut first).await.unwrap_or(0) == 0 {
                    continue; // only probing whether the port is open
                }
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // The user takes a moment to answer the prompt.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                #[allow(clippy::result_large_err)]
                let answer = |_: &Request, response: Response| {
                    if reject {
                        let mut denied = ErrorResponse::new(None);
                        *denied.status_mut() = axum::http::StatusCode::FORBIDDEN;
                        Err(denied)
                    } else {
                        Ok(response)
                    }
                };
                if let Ok(ws) = tokio_tungstenite::accept_hdr_async(stream, answer).await {
                    open.push(ws);
                }
            }
        });
        (port, prompts, server)
    }

    #[tokio::test]
    async fn simultaneous_callers_share_one_permission_prompt() {
        let (port, prompts, _server) = fake_browser(false).await;
        let pool = super::ChromeBrowserPool::default();
        let path = "/devtools/browser/x";
        let (a, b, c) = tokio::join!(
            pool.get_or_connect(port, path),
            pool.get_or_connect(port, path),
            pool.get_or_connect(port, path),
        );
        assert!(a.is_ok() && b.is_ok() && c.is_ok());
        assert_eq!(prompts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_open_connection_survives_a_changed_browser_path() {
        let (port, prompts, _server) = fake_browser(false).await;
        let pool = super::ChromeBrowserPool::default();
        assert!(pool.get_or_connect(port, "/devtools/browser/old").await.is_ok());
        assert!(pool.get_or_connect(port, "/devtools/browser/new").await.is_ok());
        assert_eq!(prompts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_caller_that_leaves_does_not_cancel_the_prompt() {
        let (port, prompts, _server) = fake_browser(false).await;
        let pool = super::ChromeBrowserPool::default();
        let path = "/devtools/browser/x";
        let left = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            pool.get_or_connect(port, path),
        );
        assert!(left.await.is_err());
        assert!(pool.get_or_connect(port, path).await.is_ok());
        assert_eq!(prompts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_declined_prompt_is_reported_once_to_everyone_waiting() {
        let (port, prompts, _server) = fake_browser(true).await;
        let pool = super::ChromeBrowserPool::default();
        let path = "/devtools/browser/x";
        let (a, b) = tokio::join!(pool.get_or_connect(port, path), pool.get_or_connect(port, path));
        assert!(super::needs_user_approval(&a.err().unwrap()));
        assert!(super::needs_user_approval(&b.err().unwrap()));
        assert_eq!(prompts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
