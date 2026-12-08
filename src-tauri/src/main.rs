#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::net::{SocketAddr, TcpListener};

use tauri::{WebviewUrl, WebviewWindowBuilder};

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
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
        .run(tauri::generate_context!())
        .expect("error while running RDP Workspace");
}
