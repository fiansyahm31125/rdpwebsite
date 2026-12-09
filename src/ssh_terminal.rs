use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use serde::{Deserialize, Serialize};
use tokio::{sync::OwnedSemaphorePermit, time::timeout};

use crate::{SshClientHandler, SshTunnelFailure, open_ssh_client_with_key};

pub(crate) struct PendingSshTerminal {
    pub handle: Arc<russh::client::Handle<SshClientHandler>>,
    pub channel: russh::Channel<russh::client::Msg>,
    pub permit: OwnedSemaphorePermit,
    pub created_at: Instant,
}

#[derive(Deserialize)]
pub(crate) struct SshTerminalConnectRequest {
    pub host: String,
    pub port: u16,
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default, rename = "privateKey")]
    pub private_key: String,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default = "default_cols")]
    pub cols: u32,
    #[serde(default = "default_rows")]
    pub rows: u32,
}

fn default_cols() -> u32 {
    80
}

fn default_rows() -> u32 {
    24
}

#[derive(Serialize)]
pub(crate) struct SshTerminalConnectResponse {
    pub token: String,
    pub fingerprint: String,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ClientTerminalMsg {
    Input { data: String },
    Resize { cols: u32, rows: u32 },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ServerTerminalMsg {
    Exit { code: u32 },
}

pub(crate) async fn open_ssh_terminal(
    ssh_host: &str,
    ssh_port: u16,
    ssh_username: &str,
    ssh_password: &str,
    ssh_private_key: &str,
    ssh_fingerprint: &str,
    cols: u32,
    rows: u32,
) -> Result<(
    russh::client::Handle<SshClientHandler>,
    russh::Channel<russh::client::Msg>,
    String,
)> {
    let (handle, fingerprint) = open_ssh_client_with_key(
        ssh_host,
        ssh_port,
        ssh_username,
        ssh_password,
        ssh_private_key,
        ssh_fingerprint,
    )
    .await?;

    let open_res = async {
        let channel = timeout(Duration::from_secs(12), handle.channel_open_session())
            .await
            .map_err(|_| {
                anyhow::Error::new(SshTunnelFailure::Timeout(
                    "Membuka sesi terminal SSH timeout.",
                ))
            })?
            .map_err(|error| {
                anyhow::Error::new(error).context(SshTunnelFailure::BadGateway(
                    "Gagal membuka channel terminal SSH.",
                ))
            })?;

        let cols = cols.clamp(10, 500);
        let rows = rows.clamp(4, 200);
        timeout(
            Duration::from_secs(10),
            channel.request_pty(true, "xterm-256color", cols, rows, 0, 0, &[]),
        )
        .await
        .map_err(|_| {
            anyhow::Error::new(SshTunnelFailure::Timeout(
                "Permintaan PTY terminal SSH timeout.",
            ))
        })?
        .map_err(|error| {
            anyhow::Error::new(error).context(SshTunnelFailure::BadGateway(
                "Server SSH menolak permintaan PTY.",
            ))
        })?;

        timeout(Duration::from_secs(10), channel.request_shell(true))
            .await
            .map_err(|_| {
                anyhow::Error::new(SshTunnelFailure::Timeout(
                    "Permintaan shell SSH timeout.",
                ))
            })?
            .map_err(|error| {
                anyhow::Error::new(error).context(SshTunnelFailure::BadGateway(
                    "Server SSH gagal membuka shell interaktif.",
                ))
            })?;

        Ok::<russh::Channel<russh::client::Msg>, anyhow::Error>(channel)
    }
    .await;

    match open_res {
        Ok(channel) => Ok((handle, channel, fingerprint)),
        Err(error) => {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
            Err(error)
        }
    }
}

pub(crate) async fn relay_ssh_terminal(
    mut socket: WebSocket,
    mut channel: russh::Channel<russh::client::Msg>,
    handle: Arc<russh::client::Handle<SshClientHandler>>,
) {
    let mut exit_reason: Option<String> = None;

    loop {
        tokio::select! {
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Binary(bytes))) => {
                        if !bytes.is_empty() && channel.data(bytes.as_ref()).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(msg) = serde_json::from_str::<ClientTerminalMsg>(&text) {
                            match msg {
                                ClientTerminalMsg::Input { data } => {
                                    if !data.is_empty() && channel.data(data.as_bytes()).await.is_err() {
                                        break;
                                    }
                                }
                                ClientTerminalMsg::Resize { cols, rows } => {
                                    let _ = channel
                                        .window_change(cols.clamp(10, 500), rows.clamp(4, 200), 0, 0)
                                        .await;
                                }
                            }
                        } else if !text.is_empty() && channel.data(text.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Ping(data))) => {
                        if socket.send(Message::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
            channel_msg = channel.wait() => {
                match channel_msg {
                    Some(russh::ChannelMsg::Data { data })
                    | Some(russh::ChannelMsg::ExtendedData { data, .. }) => {
                        if !data.is_empty()
                            && socket.send(Message::Binary(data.to_vec().into())).await.is_err()
                        {
                            break;
                        }
                    }
                    Some(russh::ChannelMsg::ExitStatus { exit_status }) => {
                        exit_reason = Some(format!("Shell berakhir (kode {exit_status})."));
                        if let Ok(payload) = serde_json::to_string(&ServerTerminalMsg::Exit { code: exit_status }) {
                            let _ = socket.send(Message::Text(payload.into())).await;
                        }
                    }
                    Some(russh::ChannelMsg::Eof) | Some(russh::ChannelMsg::Close) | None => break,
                    _ => {}
                }
            }
        }
    }

    let _ = channel.close().await;
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
    let _ = socket
        .send(Message::Close(exit_reason.map(|reason| CloseFrame {
            code: 1000,
            reason: reason.chars().take(120).collect::<String>().into(),
        })))
        .await;
}

pub(crate) fn context_map_ssh_err(error: &anyhow::Error) -> (axum::http::StatusCode, &'static str) {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<SshTunnelFailure>())
        .map_or(
            (
                axum::http::StatusCode::BAD_GATEWAY,
                "Gagal terhubung ke terminal SSH.",
            ),
            SshTunnelFailure::status_and_message,
        )
}

pub(crate) async fn open_terminal_verified(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    private_key: &str,
    fingerprint: &str,
    cols: u32,
    rows: u32,
) -> Result<(
    russh::client::Handle<SshClientHandler>,
    russh::Channel<russh::client::Msg>,
    String,
)> {
    open_ssh_terminal(
        host,
        port,
        username,
        password,
        private_key,
        fingerprint,
        cols,
        rows,
    )
    .await
    .context("Gagal memulai sesi terminal SSH.")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::net::TcpListener;

    use super::open_ssh_terminal;

    #[derive(Clone, Default)]
    struct MockTermState {
        pty_dims: Arc<Mutex<Option<(u32, u32)>>>,
        win_change: Arc<Mutex<Option<(u32, u32)>>>,
        shell_requested: Arc<Mutex<bool>>,
    }

    struct MockTermServer {
        state: MockTermState,
    }

    impl russh::server::Server for MockTermServer {
        type Handler = MockTermSession;

        fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
            MockTermSession {
                state: self.state.clone(),
            }
        }
    }

    struct MockTermSession {
        state: MockTermState,
    }

    impl russh::server::Handler for MockTermSession {
        type Error = russh::Error;

        fn auth_password(
            &mut self,
            user: &str,
            password: &str,
        ) -> impl std::future::Future<Output = Result<russh::server::Auth, Self::Error>> + Send
        {
            let ok = user == "termuser" && password == "termpass";
            std::future::ready(Ok(if ok {
                russh::server::Auth::Accept
            } else {
                russh::server::Auth::reject()
            }))
        }

        fn channel_open_session(
            &mut self,
            _channel: russh::Channel<russh::server::Msg>,
            reply: russh::server::ChannelOpenHandle,
            _session: &mut russh::server::Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
            async move {
                reply.accept().await;
                Ok(())
            }
        }

        fn pty_request(
            &mut self,
            channel: russh::ChannelId,
            _term: &str,
            col_width: u32,
            row_height: u32,
            _pix_width: u32,
            _pix_height: u32,
            _modes: &[(russh::Pty, u32)],
            session: &mut russh::server::Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
            *self.state.pty_dims.lock().unwrap() = Some((col_width, row_height));
            let _ = session.channel_success(channel);
            std::future::ready(Ok(()))
        }

        fn shell_request(
            &mut self,
            channel: russh::ChannelId,
            session: &mut russh::server::Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
            *self.state.shell_requested.lock().unwrap() = true;
            let _ = session.channel_success(channel);
            let _ = session.data(channel, b"welcome$ ".as_slice());
            std::future::ready(Ok(()))
        }

        fn window_change_request(
            &mut self,
            _channel: russh::ChannelId,
            col_width: u32,
            row_height: u32,
            _pix_width: u32,
            _pix_height: u32,
            _session: &mut russh::server::Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
            *self.state.win_change.lock().unwrap() = Some((col_width, row_height));
            std::future::ready(Ok(()))
        }

        fn data(
            &mut self,
            channel: russh::ChannelId,
            data: &[u8],
            session: &mut russh::server::Session,
        ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send {
            let _ = session.data(channel, data.to_vec());
            if data == b"exit\n" {
                let _ = session.exit_status_request(channel, 0);
                let _ = session.eof(channel);
                let _ = session.close(channel);
            }
            std::future::ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn ssh_terminal_opens_pty_shell_resizes_and_echoes() {
        let host_key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();
        let expected_fp = host_key
            .public_key()
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = Arc::new(russh::server::Config {
            auth_rejection_time: std::time::Duration::from_millis(10),
            keys: vec![host_key],
            ..Default::default()
        });
        let state = MockTermState::default();
        let server_state = state.clone();
        tokio::spawn(async move {
            use russh::server::Server as _;
            let mut server = MockTermServer {
                state: server_state,
            };
            let _ = server.run_on_socket(config, &listener).await;
        });

        let (handle, mut channel, observed_fp) = open_ssh_terminal(
            "127.0.0.1",
            port,
            "termuser",
            "termpass",
            "",
            &expected_fp,
            120,
            40,
        )
        .await
        .unwrap();
        assert_eq!(observed_fp, expected_fp);

        async fn read_next_data(channel: &mut russh::Channel<russh::client::Msg>) -> Vec<u8> {
            while let Some(msg) = channel.wait().await {
                if let russh::ChannelMsg::Data { data } = msg {
                    return data.to_vec();
                }
            }
            panic!("channel closed before receiving expected Data");
        }

        let first = read_next_data(&mut channel).await;
        assert_eq!(&first, b"welcome$ ");

        channel.window_change(160, 50, 0, 0).await.unwrap();
        channel.data(b"uname -a\n".as_slice()).await.unwrap();
        let echo = read_next_data(&mut channel).await;
        assert_eq!(&echo, b"uname -a\n");

        assert_eq!(*state.pty_dims.lock().unwrap(), Some((120, 40)));
        assert_eq!(*state.win_change.lock().unwrap(), Some((160, 50)));
        assert!(*state.shell_requested.lock().unwrap());

        let _ = channel.close().await;
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
    }
}
