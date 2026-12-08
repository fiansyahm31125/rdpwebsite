#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    net::{SocketAddr, TcpListener},
    time::Duration,
};

use axum::{
    Router,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use serde::Serialize;
use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder};
use tokio::{
    sync::{Mutex, watch},
    task::JoinHandle,
};

const DEFAULT_WEB_MODE_PORT: u16 = 4175;
const FALLBACK_PORT_SPAN: u16 = 20;

#[derive(Clone, Serialize)]
struct WebModeStatus {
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

#[derive(Default)]
struct WebModeManager {
    running: Mutex<Option<RunningWebMode>>,
}

impl WebModeManager {
    async fn status(&self) -> WebModeStatus {
        let guard = self.running.lock().await;
        match guard.as_ref() {
            Some(active) => WebModeStatus::active(active.port),
            None => WebModeStatus::inactive(),
        }
    }

    async fn start(&self, app: &AppHandle) -> Result<WebModeStatus, String> {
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
        let v6_listener = v6_std.and_then(|listener| tokio::net::TcpListener::from_std(listener).ok());

        let address = SocketAddr::from(([127, 0, 0, 1], port));
        let asset_router = Router::new()
            .fallback(serve_web_mode_asset)
            .with_state(WebAssetState {
                app: app.clone(),
                port,
            });
        let router = rdpwebsite::gateway_router(address, Vec::new())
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

    async fn stop(&self) -> WebModeStatus {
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
                let v6 = TcpListener::bind(SocketAddr::from(([0u16, 0, 0, 0, 0, 0, 0, 1], port)))
                    .ok()
                    .and_then(|listener| listener.set_nonblocking(true).ok().map(|()| listener));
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
async fn get_web_mode_status(
    state: tauri::State<'_, WebModeManager>,
) -> Result<WebModeStatus, String> {
    Ok(state.status().await)
}

#[tauri::command]
async fn set_web_mode(
    app: AppHandle,
    state: tauri::State<'_, WebModeManager>,
    enabled: bool,
) -> Result<WebModeStatus, String> {
    if enabled {
        state.start(&app).await
    } else {
        Ok(state.stop().await)
    }
}

#[tauri::command]
async fn open_web_mode_url(state: tauri::State<'_, WebModeManager>) -> Result<(), String> {
    let status = state.status().await;
    let Some(url) = status.url else {
        return Err("Web Mode belum diaktifkan.".to_string());
    };
    open_url_in_browser(&url)
}

fn main() {
    let app = tauri::Builder::default()
        .manage(WebModeManager::default())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .invoke_handler(tauri::generate_handler![
            get_web_mode_status,
            set_web_mode,
            open_web_mode_url,
        ])
        .setup(|app| {
            let std_listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))?;
            std_listener.set_nonblocking(true)?;
            let address = std_listener.local_addr()?;

            let allowed_origins = vec![
                "http://tauri.localhost".to_string(),
                "https://tauri.localhost".to_string(),
                "tauri://localhost".to_string(),
            ];
            let router = rdpwebsite::gateway_router(address, allowed_origins);

            tauri::async_runtime::spawn(async move {
                match tokio::net::TcpListener::from_std(std_listener) {
                    Ok(listener) => {
                        if let Err(error) = axum::serve(listener, router).await {
                            eprintln!("RDP gateway error: {error:#}");
                        }
                    }
                    Err(error) => {
                        eprintln!("RDP gateway listener error: {error:#}");
                    }
                }
            });

            WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                .title("RDP Workspace")
                .inner_size(980.0, 620.0)
                .min_inner_size(480.0, 360.0)
                .center()
                .initialization_script(&format!("window.__RDP_GATEWAY__ = 'http://{address}';"))
                .build()?;

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building RDP Workspace");

    app.run(|app_handle, event| {
        if let RunEvent::Exit = event {
            let manager = app_handle.state::<WebModeManager>();
            tauri::async_runtime::block_on(manager.stop());
        }
    });
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};

    use super::{bind_loopback_listeners, resolve_mime_type, sanitize_asset_path};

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
}
