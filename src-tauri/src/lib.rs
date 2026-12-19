#[cfg(not(mobile))]
mod desktop {
    use std::{
        collections::HashMap,
        net::{SocketAddr, TcpListener},
        path::PathBuf,
        sync::Arc,
        time::Duration,
    };

    use axum::{
        Router,
        extract::{ConnectInfo, Request, State},
        http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
        middleware::{self, Next},
        response::{IntoResponse, Response},
    };
    use serde::{Deserialize, Serialize};
    use tauri::{
        AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder,
        ipc::Channel,
        window::{ProgressBarState, ProgressBarStatus},
    };
    use tauri_plugin_updater::{Update, UpdaterExt};
    use tokio::{
        sync::{Mutex, watch},
        task::JoinHandle,
    };

    const DEFAULT_WEB_MODE_PORT: u16 = 4175;
    const FALLBACK_PORT_SPAN: u16 = 20;
    const GITHUB_REPO: &str = "fiansyahm31125/rdpwebsite-releases";
    const GITHUB_RELEASES_URL: &str =
        "https://github.com/fiansyahm31125/rdpwebsite-releases/releases";
    const GITHUB_LATEST_API_URL: &str =
        "https://api.github.com/repos/fiansyahm31125/rdpwebsite-releases/releases/latest";

    #[derive(Clone, Serialize)]
    pub(crate) struct WebModeStatus {
        enabled: bool,
        port: Option<u16>,
        url: Option<String>,
        bind_address: &'static str,
    }

    impl WebModeStatus {
        fn inactive() -> Self {
            Self {
                enabled: false,
                port: None,
                url: None,
                bind_address: "127.0.0.1",
            }
        }

        fn active(port: u16) -> Self {
            Self {
                enabled: true,
                port: Some(port),
                url: Some(format!("http://localhost:{port}")),
                bind_address: "127.0.0.1",
            }
        }
    }

    struct RunningWebMode {
        port: u16,
        shutdown_tx: watch::Sender<bool>,
        tasks: Vec<JoinHandle<()>>,
    }

    pub(crate) struct WebModeManager {
        store: Arc<rdpwebsite::WorkspaceStore>,
        running: Mutex<Option<RunningWebMode>>,
    }

    impl WebModeManager {
        pub(crate) fn new(store: Arc<rdpwebsite::WorkspaceStore>) -> Self {
            Self {
                store,
                running: Mutex::new(None),
            }
        }

        pub(crate) async fn status(&self) -> WebModeStatus {
            let guard = self.running.lock().await;
            match guard.as_ref() {
                Some(active) => WebModeStatus::active(active.port),
                None => WebModeStatus::inactive(),
            }
        }

        pub(crate) async fn start(&self, app: &AppHandle) -> Result<WebModeStatus, String> {
            let mut guard = self.running.lock().await;
            if let Some(active) = guard.as_ref() {
                return Ok(WebModeStatus::active(active.port));
            }

            let preferred_port = std::env::var("RDPWEBSITE_PORT")
                .ok()
                .and_then(|value| value.parse::<u16>().ok())
                .filter(|port| *port > 0)
                .unwrap_or(DEFAULT_WEB_MODE_PORT);

            let (v4_std, v6_std, port) = bind_loopback_listeners(preferred_port)
                .map_err(|error| format!("Gagal menjalankan Web Mode lokal: {error}"))?;

            let v4_listener = tokio::net::TcpListener::from_std(v4_std)
                .map_err(|error| format!("Gagal menginisialisasi listener lokal: {error}"))?;
            let v6_listener =
                v6_std.and_then(|listener| tokio::net::TcpListener::from_std(listener).ok());

            let address = SocketAddr::from(([127, 0, 0, 1], port));
            let asset_router = Router::new()
                .fallback(serve_web_mode_asset)
                .with_state(WebAssetState {
                    app: app.clone(),
                    port,
                });
            let router =
                rdpwebsite::gateway_router_with_store(address, Vec::new(), self.store.clone())
                    .fallback_service(asset_router)
                    .layer(middleware::from_fn(require_loopback_peer));

            let (shutdown_tx, shutdown_rx) = watch::channel(false);
            let mut tasks = Vec::new();

            let v4_router = router.clone();
            let mut v4_shutdown = shutdown_rx.clone();
            tasks.push(tokio::spawn(async move {
                let service = v4_router.into_make_service_with_connect_info::<SocketAddr>();
                if let Err(error) = axum::serve(v4_listener, service)
                    .with_graceful_shutdown(async move {
                        let _ = v4_shutdown.wait_for(|stopped| *stopped).await;
                    })
                    .await
                {
                    eprintln!("Web Mode (IPv4 loopback) error: {error:#}");
                }
            }));

            if let Some(v6_listener) = v6_listener {
                let mut v6_shutdown = shutdown_rx;
                tasks.push(tokio::spawn(async move {
                    let service = router.into_make_service_with_connect_info::<SocketAddr>();
                    if let Err(error) = axum::serve(v6_listener, service)
                        .with_graceful_shutdown(async move {
                            let _ = v6_shutdown.wait_for(|stopped| *stopped).await;
                        })
                        .await
                    {
                        eprintln!("Web Mode (IPv6 loopback) error: {error:#}");
                    }
                }));
            }

            *guard = Some(RunningWebMode {
                port,
                shutdown_tx,
                tasks,
            });
            Ok(WebModeStatus::active(port))
        }

        pub(crate) async fn stop(&self) -> WebModeStatus {
            let active = {
                let mut guard = self.running.lock().await;
                guard.take()
            };
            if let Some(active) = active {
                let _ = active.shutdown_tx.send(true);
                for mut task in active.tasks {
                    if tokio::time::timeout(Duration::from_millis(250), &mut task)
                        .await
                        .is_err()
                    {
                        task.abort();
                    }
                }
            }
            WebModeStatus::inactive()
        }
    }

    #[derive(Default)]
    pub(crate) struct UpdaterState {
        pending: Mutex<Option<Update>>,
    }

    #[derive(Clone, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub(crate) struct UpdateCheckResult {
        status: &'static str,
        current_version: String,
        version: Option<String>,
        body: Option<String>,
        date: Option<String>,
        releases_url: String,
        has_token: bool,
        message: Option<String>,
    }

    #[derive(Clone, Serialize)]
    #[serde(tag = "event", content = "data")]
    pub(crate) enum UpdateDownloadEvent {
        Started {
            #[serde(rename = "contentLength")]
            content_length: Option<u64>,
        },
        Progress {
            #[serde(rename = "chunkLength")]
            chunk_length: usize,
        },
        Finished,
    }

    #[derive(Deserialize)]
    struct GithubRelease {
        #[serde(default)]
        draft: bool,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        published_at: Option<String>,
        #[serde(default)]
        html_url: Option<String>,
        #[serde(default)]
        assets: Vec<GithubAsset>,
    }

    #[derive(Deserialize)]
    struct GithubAsset {
        name: String,
        url: String,
    }

    fn updater_token_path() -> PathBuf {
        rdpwebsite::default_data_dir().join("updater-token.txt")
    }

    fn read_updater_token() -> Option<String> {
        if let Ok(env_token) = std::env::var("RDPWEBSITE_GITHUB_TOKEN") {
            let trimmed = env_token.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
        let raw = std::fs::read_to_string(updater_token_path()).ok()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    fn write_updater_token(token: &str) -> Result<bool, String> {
        let trimmed = token.trim();
        let path = updater_token_path();
        if trimmed.is_empty() {
            let _ = std::fs::remove_file(&path);
            return Ok(false);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("Gagal membuat folder konfigurasi: {error}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        std::fs::write(&path, trimmed)
            .map_err(|error| format!("Gagal menyimpan GitHub Token: {error}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(true)
    }

    fn github_client() -> Result<reqwest::Client, String> {
        reqwest::Client::builder()
            .user_agent("rdp-workspace-updater")
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|error| format!("Gagal menginisialisasi HTTP client: {error}"))
    }

    fn normalize_asset_lookup_key(name: &str) -> String {
        name.trim().replace(' ', ".").to_ascii_lowercase()
    }

    fn rewrite_manifest_urls_for_github_api(
        manifest: &mut serde_json::Value,
        assets: &[GithubAsset],
        release_body: Option<&str>,
        published_at: Option<&str>,
    ) {
        let mut exact_map: HashMap<String, &str> = HashMap::new();
        let mut normalized_map: HashMap<String, &str> = HashMap::new();
        for asset in assets {
            exact_map.insert(asset.name.clone(), asset.url.as_str());
            normalized_map.insert(normalize_asset_lookup_key(&asset.name), asset.url.as_str());
        }

        if let Some(platforms) = manifest
            .get_mut("platforms")
            .and_then(|value| value.as_object_mut())
        {
            for entry in platforms.values_mut() {
                let Some(raw_url) = entry.get("url").and_then(|value| value.as_str()) else {
                    continue;
                };
                let file_name = raw_url.rsplit('/').next().unwrap_or("");
                let decoded_name = file_name.replace("%20", " ");
                let matched = exact_map
                    .get(file_name)
                    .or_else(|| exact_map.get(&decoded_name))
                    .or_else(|| normalized_map.get(&normalize_asset_lookup_key(&decoded_name)));
                if let Some(api_url) = matched {
                    entry["url"] = serde_json::Value::String((*api_url).to_string());
                }
            }
        }

        if manifest.get("notes").is_none()
            && let Some(body) = release_body
            && !body.trim().is_empty()
        {
            manifest["notes"] = serde_json::Value::String(body.to_string());
        }
        if manifest.get("pub_date").is_none()
            && let Some(date) = published_at
            && !date.trim().is_empty()
        {
            manifest["pub_date"] = serde_json::Value::String(date.to_string());
        }
    }

    async fn check_update_with_github_token(
        app: &AppHandle,
        token: &str,
        current_version: &str,
    ) -> Result<(Option<Update>, UpdateCheckResult), String> {
        let client = github_client()?;
        let release_resp = client
            .get(GITHUB_LATEST_API_URL)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
            .map_err(|error| format!("Tidak dapat menghubungi GitHub: {error}"))?;

        if release_resp.status() == reqwest::StatusCode::UNAUTHORIZED
            || release_resp.status() == reqwest::StatusCode::FORBIDDEN
        {
            return Ok((
                None,
                UpdateCheckResult {
                    status: "auth_error",
                    current_version: current_version.to_string(),
                    version: None,
                    body: None,
                    date: None,
                    releases_url: GITHUB_RELEASES_URL.to_string(),
                    has_token: true,
                    message: Some(
                        "GitHub Token ditolak atau tidak memiliki izin membaca repository ini."
                            .to_string(),
                    ),
                },
            ));
        }

        if release_resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok((
                None,
                UpdateCheckResult {
                    status: "auth_error",
                    current_version: current_version.to_string(),
                    version: None,
                    body: None,
                    date: None,
                    releases_url: GITHUB_RELEASES_URL.to_string(),
                    has_token: true,
                    message: Some(format!(
                        "Release tidak ditemukan untuk {GITHUB_REPO}. Pastikan token memiliki izin Contents: Read."
                    )),
                },
            ));
        }

        if !release_resp.status().is_success() {
            return Err(format!(
                "GitHub API mengembalikan status HTTP {}.",
                release_resp.status()
            ));
        }

        let release: GithubRelease = release_resp
            .json()
            .await
            .map_err(|error| format!("Gagal membaca metadata rilis GitHub: {error}"))?;

        let releases_url = release
            .html_url
            .clone()
            .unwrap_or_else(|| GITHUB_RELEASES_URL.to_string());

        if release.draft {
            return Ok((
                None,
                UpdateCheckResult {
                    status: "up_to_date",
                    current_version: current_version.to_string(),
                    version: None,
                    body: None,
                    date: None,
                    releases_url,
                    has_token: true,
                    message: None,
                },
            ));
        }

        let Some(latest_asset) = release.assets.iter().find(|asset| asset.name == "latest.json")
        else {
            return Err("File manifest latest.json tidak ditemukan pada rilis terbaru.".to_string());
        };

        let manifest_resp = client
            .get(&latest_asset.url)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::ACCEPT, "application/octet-stream")
            .send()
            .await
            .map_err(|error| format!("Gagal mengunduh latest.json: {error}"))?;

        if !manifest_resp.status().is_success() {
            return Err(format!(
                "Gagal mengunduh latest.json (HTTP {}).",
                manifest_resp.status()
            ));
        }

        let mut manifest: serde_json::Value = manifest_resp
            .json()
            .await
            .map_err(|error| format!("Format latest.json tidak valid: {error}"))?;

        rewrite_manifest_urls_for_github_api(
            &mut manifest,
            &release.assets,
            release.body.as_deref(),
            release.published_at.as_deref(),
        );

        let updater = app
            .updater_builder()
            .header("Authorization", format!("Bearer {token}"))
            .map_err(|error| format!("Header token tidak valid: {error}"))?
            .build()
            .map_err(|error| format!("Gagal menyiapkan updater: {error}"))?;

        let update = updater
            .restore_update(manifest)
            .map_err(|error| format!("Gagal memverifikasi manifest rilis: {error}"))?;

        if let Some(update) = update {
            let result = UpdateCheckResult {
                status: "available",
                current_version: current_version.to_string(),
                version: Some(update.version.clone()),
                body: update.body.clone().or(release.body),
                date: update
                    .date
                    .map(|date| date.to_string())
                    .or(release.published_at),
                releases_url,
                has_token: true,
                message: None,
            };
            Ok((Some(update), result))
        } else {
            Ok((
                None,
                UpdateCheckResult {
                    status: "up_to_date",
                    current_version: current_version.to_string(),
                    version: None,
                    body: None,
                    date: None,
                    releases_url,
                    has_token: true,
                    message: None,
                },
            ))
        }
    }

    #[derive(Clone)]
    struct WebAssetState {
        app: AppHandle,
        port: u16,
    }

    fn bind_loopback_listeners(
        preferred_port: u16,
    ) -> std::io::Result<(TcpListener, Option<TcpListener>, u16)> {
        let mut last_error = None;
        let mut candidates = Vec::with_capacity(FALLBACK_PORT_SPAN as usize + 2);
        if preferred_port > 0 {
            for offset in 0..=FALLBACK_PORT_SPAN {
                if let Some(port) = preferred_port.checked_add(offset) {
                    candidates.push(port);
                }
            }
        }
        candidates.push(0);

        for candidate in candidates {
            match TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], candidate))) {
                Ok(v4) => {
                    v4.set_nonblocking(true)?;
                    let port = v4.local_addr()?.port();
                    let v6 =
                        TcpListener::bind(SocketAddr::from(([0u16, 0, 0, 0, 0, 0, 0, 1], port)))
                            .ok()
                            .and_then(|listener| {
                                listener.set_nonblocking(true).ok().map(|()| listener)
                            });
                    return Ok((v4, v6, port));
                }
                Err(error) => last_error = Some(error),
            }
        }

        Err(last_error.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                "Tidak ada port lokal yang tersedia",
            )
        }))
    }

    async fn require_loopback_peer(
        ConnectInfo(peer): ConnectInfo<SocketAddr>,
        request: Request,
        next: Next,
    ) -> Response {
        if !peer.ip().is_loopback() {
            return StatusCode::FORBIDDEN.into_response();
        }
        next.run(request).await
    }

    fn resolve_mime_type<'a>(path: &str, detected: &'a str) -> &'a str {
        if path.ends_with(".wasm") {
            "application/wasm"
        } else if path.ends_with(".js") || path.ends_with(".mjs") {
            "text/javascript; charset=utf-8"
        } else if path.ends_with(".css") {
            "text/css; charset=utf-8"
        } else if path.ends_with(".html") {
            "text/html; charset=utf-8"
        } else if !detected.is_empty() {
            detected
        } else {
            "application/octet-stream"
        }
    }

    fn sanitize_asset_path(raw_path: &str) -> Option<&str> {
        let trimmed = raw_path.trim_start_matches('/');
        let path = if trimmed.is_empty() {
            "index.html"
        } else {
            trimmed
        };
        if path.contains("..") || path.contains('\\') || path.contains('\0') {
            return None;
        }
        Some(path)
    }

    async fn serve_web_mode_asset(
        State(state): State<WebAssetState>,
        method: Method,
        headers: HeaderMap,
        uri: Uri,
    ) -> Response {
        if method != Method::GET && method != Method::HEAD {
            return StatusCode::METHOD_NOT_ALLOWED.into_response();
        }

        let Some(host) = headers.get(header::HOST).and_then(|value| value.to_str().ok()) else {
            return StatusCode::FORBIDDEN.into_response();
        };
        if !rdpwebsite::is_allowed_loopback_host(host, state.port) {
            return StatusCode::FORBIDDEN.into_response();
        }

        let Some(path) = sanitize_asset_path(uri.path()) else {
            return StatusCode::NOT_FOUND.into_response();
        };

        let Some(asset) = state.app.asset_resolver().get(path.to_string()) else {
            return StatusCode::NOT_FOUND.into_response();
        };

        let mime = resolve_mime_type(path, &asset.mime_type);
        let cache = if path == "index.html" {
            "no-cache"
        } else {
            "public, max-age=31536000, immutable"
        };

        let mut response = (StatusCode::OK, asset.bytes).into_response();
        let response_headers = response.headers_mut();
        if let Ok(content_type) = HeaderValue::from_str(mime) {
            response_headers.insert(header::CONTENT_TYPE, content_type);
        }
        response_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
        response_headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        response
    }

    fn open_url_in_browser(url: &str) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            std::process::Command::new("cmd")
                .args(["/C", "start", "", url])
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|error| format!("Gagal membuka browser: {error}"))?;
            return Ok(());
        }
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("open")
                .arg(url)
                .spawn()
                .map_err(|error| format!("Gagal membuka browser: {error}"))?;
            return Ok(());
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            std::process::Command::new("xdg-open")
                .arg(url)
                .spawn()
                .map_err(|error| format!("Gagal membuka browser: {error}"))?;
            return Ok(());
        }
    }

    #[tauri::command]
    pub(crate) async fn get_web_mode_status(
        state: tauri::State<'_, WebModeManager>,
    ) -> Result<WebModeStatus, String> {
        Ok(state.status().await)
    }

    fn parse_bool_flag(raw: &str) -> Option<bool> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => None,
        }
    }

    fn should_autostart_web_mode(
        persisted: bool,
        env_override: Option<&str>,
        has_cli_flag: bool,
    ) -> bool {
        if let Some(value) = env_override.and_then(parse_bool_flag) {
            return value;
        }
        has_cli_flag || persisted
    }

    #[tauri::command]
    pub(crate) async fn set_web_mode(
        app: AppHandle,
        state: tauri::State<'_, WebModeManager>,
        enabled: bool,
    ) -> Result<WebModeStatus, String> {
        if enabled {
            let status = state.start(&app).await?;
            let _ = state.store.set_web_mode(true).await;
            Ok(status)
        } else {
            let status = state.stop().await;
            let _ = state.store.set_web_mode(false).await;
            Ok(status)
        }
    }

    #[tauri::command]
    pub(crate) async fn open_web_mode_url(
        state: tauri::State<'_, WebModeManager>,
    ) -> Result<(), String> {
        let status = state.status().await;
        let Some(url) = status.url else {
            return Err("Web Mode belum diaktifkan.".to_string());
        };
        open_url_in_browser(&url)
    }

    #[tauri::command]
    pub(crate) async fn open_releases_page() -> Result<(), String> {
        open_url_in_browser(GITHUB_RELEASES_URL)
    }

    #[tauri::command]
    pub(crate) fn set_taskbar_progress(
        window: tauri::Window,
        status: String,
        progress: Option<u64>,
    ) -> Result<(), String> {
        let parsed = match status.trim().to_ascii_lowercase().as_str() {
            "normal" => ProgressBarStatus::Normal,
            "indeterminate" => ProgressBarStatus::Indeterminate,
            "paused" => ProgressBarStatus::Paused,
            "error" => ProgressBarStatus::Error,
            _ => ProgressBarStatus::None,
        };
        window
            .set_progress_bar(ProgressBarState {
                status: Some(parsed),
                progress: progress.map(|value| value.min(100)),
            })
            .map_err(|error| format!("Gagal memperbarui progres taskbar: {error}"))
    }

    #[tauri::command]
    pub(crate) async fn set_updater_token(
        state: tauri::State<'_, UpdaterState>,
        token: String,
    ) -> Result<bool, String> {
        let has_token = write_updater_token(&token)?;
        *state.pending.lock().await = None;
        Ok(has_token)
    }

    #[tauri::command]
    pub(crate) async fn check_app_update(
        app: AppHandle,
        state: tauri::State<'_, UpdaterState>,
    ) -> Result<UpdateCheckResult, String> {
        let current_version = app.package_info().version.to_string();
        let token = read_updater_token();

        if let Some(token) = token {
            let (pending, result) =
                check_update_with_github_token(&app, &token, &current_version).await?;
            *state.pending.lock().await = pending;
            return Ok(result);
        }

        let updater = app
            .updater_builder()
            .build()
            .map_err(|error| format!("Gagal menyiapkan updater: {error}"))?;

        match updater.check().await {
            Ok(Some(update)) => {
                let result = UpdateCheckResult {
                    status: "available",
                    current_version,
                    version: Some(update.version.clone()),
                    body: update.body.clone(),
                    date: update.date.map(|date| date.to_string()),
                    releases_url: GITHUB_RELEASES_URL.to_string(),
                    has_token: false,
                    message: None,
                };
                *state.pending.lock().await = Some(update);
                Ok(result)
            }
            Ok(None) => {
                *state.pending.lock().await = None;
                Ok(UpdateCheckResult {
                    status: "up_to_date",
                    current_version,
                    version: None,
                    body: None,
                    date: None,
                    releases_url: GITHUB_RELEASES_URL.to_string(),
                    has_token: false,
                    message: None,
                })
            }
            Err(tauri_plugin_updater::Error::ReleaseNotFound) => {
                *state.pending.lock().await = None;
                Ok(UpdateCheckResult {
                    status: "up_to_date",
                    current_version,
                    version: None,
                    body: None,
                    date: None,
                    releases_url: GITHUB_RELEASES_URL.to_string(),
                    has_token: false,
                    message: Some(
                        "Belum ada rilis publik yang lebih baru. Silakan cek halaman Releases jika diperlukan."
                            .to_string(),
                    ),
                })
            }
            Err(error) => {
                *state.pending.lock().await = None;
                Ok(UpdateCheckResult {
                    status: "error",
                    current_version,
                    version: None,
                    body: None,
                    date: None,
                    releases_url: GITHUB_RELEASES_URL.to_string(),
                    has_token: false,
                    message: Some(format!("Gagal memeriksa pembaruan: {error}")),
                })
            }
        }
    }

    #[tauri::command]
    pub(crate) async fn install_app_update(
        app: AppHandle,
        state: tauri::State<'_, UpdaterState>,
        on_event: Channel<UpdateDownloadEvent>,
    ) -> Result<(), String> {
        let update = state.pending.lock().await.take();
        let Some(update) = update else {
            return Err(
                "Tidak ada pembaruan siap dipasang. Silakan cek pembaruan ulang.".to_string(),
            );
        };

        let mut started = false;
        update
            .download_and_install(
                |chunk_length, content_length| {
                    if !started {
                        started = true;
                        let _ = on_event.send(UpdateDownloadEvent::Started { content_length });
                    }
                    let _ = on_event.send(UpdateDownloadEvent::Progress { chunk_length });
                },
                || {
                    let _ = on_event.send(UpdateDownloadEvent::Finished);
                },
            )
            .await
            .map_err(|error| format!("Pembaruan gagal dipasang: {error}"))?;

        app.restart();
    }

    pub(crate) fn run_desktop() {
        let shared_store = rdpwebsite::WorkspaceStore::open_default();
        let web_mode_manager = WebModeManager::new(shared_store.clone());

        let app = tauri::Builder::default()
            .manage(web_mode_manager)
            .manage(UpdaterState::default())
            .plugin(tauri_plugin_updater::Builder::new().build())
            .plugin(tauri_plugin_process::init())
            .on_window_event(|window, event| {
                if matches!(
                    event,
                    tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Focused(_)
                ) {
                    let minimized = window.is_minimized().unwrap_or(false);
                    if let Some(webview) = window.app_handle().get_webview_window(window.label()) {
                        set_webview_memory_target(&webview, minimized);
                    }
                }
            })
            .invoke_handler(tauri::generate_handler![
                get_web_mode_status,
                set_web_mode,
                open_web_mode_url,
                open_releases_page,
                set_taskbar_progress,
                set_updater_token,
                check_app_update,
                install_app_update,
            ])
            .setup(move |app| {
                let std_listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
                std_listener.set_nonblocking(true)?;
                let address = std_listener.local_addr()?;

                let allowed_origins = vec![
                    "http://tauri.localhost".to_string(),
                    "https://tauri.localhost".to_string(),
                    "tauri://localhost".to_string(),
                ];
                let store = shared_store.clone();

                tauri::async_runtime::spawn(async move {
                    match tokio::net::TcpListener::from_std(std_listener) {
                        Ok(listener) => {
                            if let Err(error) =
                                rdpwebsite::serve_gateway(listener, allowed_origins, store).await
                            {
                                eprintln!("RDP gateway error: {error:#}");
                            }
                        }
                        Err(error) => {
                            eprintln!("RDP gateway listener error: {error:#}");
                        }
                    }
                });

                let persisted_web_mode = tauri::async_runtime::block_on(shared_store.web_mode());
                let env_web_mode = std::env::var("SHELLCRAB_WEB_MODE")
                    .ok()
                    .or_else(|| std::env::var("RDPWEBSITE_WEB_MODE").ok());
                let has_web_flag = std::env::args().any(|arg| arg == "--web-mode");
                if should_autostart_web_mode(
                    persisted_web_mode,
                    env_web_mode.as_deref(),
                    has_web_flag,
                ) {
                    let manager = app.state::<WebModeManager>();
                    if let Err(error) = tauri::async_runtime::block_on(manager.start(app.handle()))
                    {
                        eprintln!("Gagal mengaktifkan Web Mode otomatis: {error}");
                    }
                }

                WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                    .title("ShellCrab")
                    .inner_size(980.0, 620.0)
                    .min_inner_size(480.0, 360.0)
                    .center()
                    .initialization_script(&format!(
                        "window.__RDP_GATEWAY__ = 'http://{address}';"
                    ))
                    .build()?;

                Ok(())
            })
            .build(tauri::generate_context!())
            .expect("error while building ShellCrab");

        app.run(|app_handle, event| {
            if let RunEvent::Exit = event {
                let manager = app_handle.state::<WebModeManager>();
                tauri::async_runtime::block_on(manager.stop());
            }
        });
    }

    /// Ask WebView2 to give back memory while the window is minimized and restore normal
    /// behaviour once it is visible again. WebView2 then trims caches and lets the browser
    /// processes swap out, which is what makes `msedgewebview2` shrink in Task Manager.
    #[cfg(target_os = "windows")]
    fn set_webview_memory_target(webview: &tauri::WebviewWindow, low: bool) {
        use std::sync::atomic::{AtomicU8, Ordering};
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
            ICoreWebView2_19,
        };
        use windows_core::Interface;

        // 0 = unknown, 1 = normal, 2 = low. Resize events fire often; only call on change.
        static CURRENT: AtomicU8 = AtomicU8::new(0);
        let wanted = if low { 2 } else { 1 };
        if CURRENT.swap(wanted, Ordering::Relaxed) == wanted {
            return;
        }
        let _ = webview.with_webview(move |platform| unsafe {
            let Ok(core) = platform.controller().CoreWebView2() else {
                return;
            };
            if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
                let level = if low {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                } else {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                };
                let _ = core19.SetMemoryUsageTargetLevel(level);
            }
        });
    }

    #[cfg(not(target_os = "windows"))]
    fn set_webview_memory_target(_webview: &tauri::WebviewWindow, _low: bool) {}

    #[cfg(test)]
    mod desktop_tests {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};

        use super::{
            GithubAsset, bind_loopback_listeners, resolve_mime_type,
            rewrite_manifest_urls_for_github_api, sanitize_asset_path, should_autostart_web_mode,
        };

        #[test]
        fn autostart_web_mode_respects_env_cli_and_persisted_state() {
            assert!(!should_autostart_web_mode(false, None, false));
            assert!(should_autostart_web_mode(true, None, false));
            assert!(should_autostart_web_mode(false, None, true));
            assert!(should_autostart_web_mode(false, Some("1"), false));
            assert!(should_autostart_web_mode(false, Some("true"), false));
            assert!(!should_autostart_web_mode(true, Some("0"), true));
            assert!(!should_autostart_web_mode(true, Some("false"), true));
            assert!(should_autostart_web_mode(true, Some("invalid"), false));
        }

        #[test]
        fn loopback_binding_uses_only_loopback_and_falls_back_when_busy() {
            let blocker = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
            let busy_port = blocker.local_addr().unwrap().port();

            let (v4, v6, bound_port) = bind_loopback_listeners(busy_port).unwrap();
            assert_ne!(bound_port, busy_port);
            assert_eq!(v4.local_addr().unwrap().ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
            if let Some(v6_listener) = v6 {
                assert!(v6_listener.local_addr().unwrap().ip().is_loopback());
                assert_eq!(v6_listener.local_addr().unwrap().port(), bound_port);
            }
            drop(blocker);
        }

        #[test]
        fn sanitize_asset_path_blocks_traversal() {
            assert_eq!(sanitize_asset_path("/"), Some("index.html"));
            assert_eq!(sanitize_asset_path(""), Some("index.html"));
            assert_eq!(sanitize_asset_path("/assets/app.js"), Some("assets/app.js"));
            assert_eq!(sanitize_asset_path("/../secret"), None);
            assert_eq!(sanitize_asset_path("/assets\\app.js"), None);
        }

        #[test]
        fn resolve_mime_type_prioritizes_wasm_and_web_assets() {
            assert_eq!(
                resolve_mime_type("assets/ironrdp.wasm", "application/octet-stream"),
                "application/wasm"
            );
            assert_eq!(
                resolve_mime_type("assets/app.js", ""),
                "text/javascript; charset=utf-8"
            );
            assert_eq!(
                resolve_mime_type("index.html", "text/html"),
                "text/html; charset=utf-8"
            );
        }

        #[test]
        fn rewrite_manifest_urls_matches_exact_and_space_sanitized_github_assets() {
            let mut manifest = serde_json::json!({
                "version": "0.1.2",
                "platforms": {
                    "windows-x86_64": {
                        "signature": "sig-win",
                        "url": "https://github.com/fiansyahm31125/rdpwebsite/releases/download/v0.1.2/update-windows-x86_64-RDP Workspace_0.1.2_x64-setup.exe"
                    },
                    "linux-x86_64": {
                        "signature": "sig-lin",
                        "url": "https://github.com/fiansyahm31125/rdpwebsite/releases/download/v0.1.2/update-linux-x86_64-RDP-Workspace_0.1.2_amd64.AppImage"
                    }
                }
            });
            let assets = vec![
                GithubAsset {
                    name: "update-windows-x86_64-RDP.Workspace_0.1.2_x64-setup.exe".to_string(),
                    url: "https://api.github.com/repos/fiansyahm31125/rdpwebsite/releases/assets/101"
                        .to_string(),
                },
                GithubAsset {
                    name: "update-linux-x86_64-RDP-Workspace_0.1.2_amd64.AppImage".to_string(),
                    url: "https://api.github.com/repos/fiansyahm31125/rdpwebsite/releases/assets/102"
                        .to_string(),
                },
            ];

            rewrite_manifest_urls_for_github_api(
                &mut manifest,
                &assets,
                Some("Release notes"),
                Some("2026-12-09T00:00:00Z"),
            );

            assert_eq!(
                manifest["platforms"]["windows-x86_64"]["url"],
                "https://api.github.com/repos/fiansyahm31125/rdpwebsite/releases/assets/101"
            );
            assert_eq!(
                manifest["platforms"]["linux-x86_64"]["url"],
                "https://api.github.com/repos/fiansyahm31125/rdpwebsite/releases/assets/102"
            );
            assert_eq!(manifest["notes"], "Release notes");
            assert_eq!(manifest["pub_date"], "2026-12-09T00:00:00Z");
        }
    }
}

#[cfg(mobile)]
fn run_mobile() {
    use std::net::{SocketAddr, TcpListener};
    use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

    let app = tauri::Builder::default()
        .setup(|app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| rdpwebsite::default_data_dir());
            let shared_store = rdpwebsite::WorkspaceStore::open(data_dir.join("workspace.json"));

            let std_listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
            std_listener.set_nonblocking(true)?;
            let address = std_listener.local_addr()?;

            let allowed_origins = vec![
                "http://tauri.localhost".to_string(),
                "https://tauri.localhost".to_string(),
                "tauri://localhost".to_string(),
            ];

            tauri::async_runtime::spawn(async move {
                match tokio::net::TcpListener::from_std(std_listener) {
                    Ok(listener) => {
                        if let Err(error) =
                            rdpwebsite::serve_gateway(listener, allowed_origins, shared_store).await
                        {
                            eprintln!("RDP mobile gateway error: {error:#}");
                        }
                    }
                    Err(error) => {
                        eprintln!("RDP mobile gateway listener error: {error:#}");
                    }
                }
            });

            WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .initialization_script(&format!(
                    "window.__RDP_GATEWAY__ = 'http://{address}'; window.__RDP_MOBILE__ = true;"
                ))
                .build()?;

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building ShellCrab mobile");

    app.run(|_, _| {});
}

#[allow(deprecated)]
fn install_rustls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    install_rustls_provider();

    #[cfg(not(mobile))]
    desktop::run_desktop();

    #[cfg(mobile)]
    run_mobile();
}

#[cfg(test)]
mod tests {
    #[test]
    fn csp_allows_ironrdp_wasm_data_fetch_and_local_gateway() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json"))
                .expect("tauri.conf.json should parse as JSON");
        let csp = config["app"]["security"]["csp"]
            .as_str()
            .expect("app.security.csp should be configured");
        let connect_src = csp
            .split(';')
            .map(str::trim)
            .find(|directive| directive.starts_with("connect-src "))
            .expect("CSP should define connect-src");
        let tokens: Vec<&str> = connect_src.split_whitespace().collect();

        assert!(tokens.contains(&"data:"));
        assert!(tokens.contains(&"blob:"));
        assert!(tokens.contains(&"http://127.0.0.1:*"));
        assert!(tokens.contains(&"ws://127.0.0.1:*"));
        assert!(tokens.contains(&"https://ipc.localhost"));
    }
}
