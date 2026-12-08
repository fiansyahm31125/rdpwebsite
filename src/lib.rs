use std::{
    collections::HashMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{
        Query, State, WebSocketUpgrade,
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
        Arc::new(Self {
            path,
            data: Mutex::new(initial),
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
}

fn write_workspace_file(path: &Path, data: &WorkspaceData) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let payload = serde_json::to_vec_pretty(data)?;
    let tmp_path = path.with_extension("json.tmp");
    std::fs::write(&tmp_path, &payload)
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

#[derive(Clone)]
struct AppState {
    address: SocketAddr,
    allowed_origins: Arc<Vec<String>>,
    sessions: Arc<Semaphore>,
    tunnels: Arc<Mutex<HashMap<String, PendingTunnel>>>,
    store: Arc<WorkspaceStore>,
}

struct PendingTunnel {
    handle: russh::client::Handle<SshClientHandler>,
    channel: russh::Channel<russh::client::Msg>,
    permit: OwnedSemaphorePermit,
    created_at: Instant,
}

struct SshClientHandler {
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
enum SshTunnelFailure {
    AuthFailed(&'static str),
    HostKeyMismatch(&'static str),
    Timeout(&'static str),
    BadGateway(&'static str),
}

impl SshTunnelFailure {
    fn status_and_message(&self) -> (StatusCode, &'static str) {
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

pub fn gateway_router_with_store(
    address: SocketAddr,
    allowed_origins: Vec<String>,
    store: Arc<WorkspaceStore>,
) -> Router {
    Router::new()
        .route("/gateway", get(upgrade))
        .route("/vnc", get(vnc_upgrade))
        .route(
            "/api/vnc-tunnel",
            post(vnc_tunnel).options(api_preflight),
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
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .with_state(AppState {
            address,
            allowed_origins: Arc::new(allowed_origins),
            sessions: Arc::new(Semaphore::new(12)),
            tunnels: Arc::new(Mutex::new(HashMap::new())),
            store,
        })
}

fn normalize_host(raw: &str) -> Option<&str> {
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

async fn api_preflight(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(origin) = validated_origin(&state, &headers) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    with_cors(StatusCode::NO_CONTENT.into_response(), origin)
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

    let auth_ok = timeout(Duration::from_secs(15), async {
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
                russh::client::KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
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
    .await;

    match auth_ok {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
            return Err(anyhow::Error::new(SshTunnelFailure::AuthFailed(
                "Autentikasi SSH gagal. Periksa username dan password SSH.",
            )));
        }
        Ok(Err(error)) => {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
            return Err(anyhow::Error::new(error).context(SshTunnelFailure::AuthFailed(
                "Autentikasi SSH gagal. Periksa username dan password SSH.",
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

    let fingerprint = observed
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_default();

    Ok((handle, channel, fingerprint))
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
                handle,
                channel,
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
        return ws
            .protocols(["binary"])
            .max_message_size(4 * 1024 * 1024)
            .on_upgrade(move |mut socket| async move {
                let _permit = pending.permit;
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
) -> Result<tokio_native_tls::TlsStream<TcpStream>> {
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
    stream: tokio_native_tls::TlsStream<TcpStream>,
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

    let connector = native_tls::TlsConnector::builder()
        .danger_accept_invalid_certs(inspect_certificate)
        .danger_accept_invalid_hostnames(inspect_certificate)
        .min_protocol_version(Some(native_tls::Protocol::Tlsv12))
        .build()?;
    let tls = tokio_native_tls::TlsConnector::from(connector)
        .connect(host, tcp)
        .await
        .context("RDP TLS or certificate validation failed")
        .context(GatewayError(TLS_HANDSHAKE_FAILED_ERROR_CODE))?;
    let certificate = tls
        .get_ref()
        .peer_certificate()?
        .context("RDP host provided no certificate")?
        .to_der()?;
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
        AppState, WorkspaceStore, fingerprint_matches, is_allowed_loopback_host, normalize_host,
        open_ssh_vnc_tunnel, validated_origin, validated_read_origin,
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
            tunnels: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            store: WorkspaceStore::open(temp_store_path),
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

        let reopened = WorkspaceStore::open(file.clone());
        assert_eq!(reopened.profiles().await, profiles);
        assert_eq!(
            reopened.appearance().await,
            Some(serde_json::json!({ "mode": "dark", "style": "terminal" }))
        );
        let _ = std::fs::remove_dir_all(&dir);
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

    struct MockSshServer;

    impl russh::server::Server for MockSshServer {
        type Handler = MockSshSession;

        fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
            MockSshSession
        }
    }

    struct MockSshSession;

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
        tokio::spawn(async move {
            use russh::server::Server as _;
            let _ = MockSshServer.run_on_socket(ssh_config, &ssh_listener).await;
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

        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
    }
}
