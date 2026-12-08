use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{
        Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use ironrdp_rdcleanpath::{
    RDCleanPathPdu, TARGET_UNREACHABLE_ERROR_CODE, TLS_HANDSHAKE_FAILED_ERROR_CODE,
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::Semaphore,
    time::timeout,
};
use tower_http::{services::ServeDir, set_header::SetResponseHeaderLayer};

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

#[derive(Clone)]
struct AppState {
    address: SocketAddr,
    sessions: Arc<Semaphore>,
}

#[derive(Deserialize)]
struct GatewayOptions {
    #[serde(default)]
    fingerprint: String,
}

#[tokio::main]
async fn main() -> Result<()> {
    let port = std::env::var("RDPWEBSITE_PORT")
        .unwrap_or_else(|_| "4175".into())
        .parse()?;
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
    let address = listener.local_addr()?;
    let app = Router::new()
        .route("/gateway", get(upgrade))
        .route("/api/fingerprint", post(fingerprint))
        .fallback_service(ServeDir::new("dist"))
        .layer(SetResponseHeaderLayer::overriding(
            axum::http::header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .with_state(AppState {
            address,
            sessions: Arc::new(Semaphore::new(12)),
        });
    println!("RDP Workspace · http://{address}");
    axum::serve(listener, app).await?;
    Ok(())
}

fn is_local_origin(state: &AppState, headers: &HeaderMap) -> bool {
    let host = state.address.to_string();
    let origin = format!("http://{host}");
    headers.get("host").and_then(|value| value.to_str().ok()) == Some(&host)
        && headers.get("origin").and_then(|value| value.to_str().ok()) == Some(&origin)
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
    if !is_local_origin(&state, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let host = request.host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    if host.is_empty()
        || host.len() > 253
        || request.port == 0
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-_%:".contains(&byte))
    {
        return (StatusCode::BAD_REQUEST, "Host atau port RDP tidak valid.").into_response();
    }
    let Ok(_permit) = state.sessions.try_acquire_owned() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "Gateway sedang sibuk.").into_response();
    };
    // Request TLS, CredSSP and CredSSP Extended. Stop before RDP authentication.
    const X224_REQUEST: [u8; 19] = [
        3, 0, 0, 19, 14, 0xe0, 0, 0, 0, 0, 0, 1, 0, 8, 0, 0x0b, 0, 0, 0,
    ];
    match timeout(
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
    }
}

async fn upgrade(
    State(state): State<AppState>,
    Query(options): Query<GatewayOptions>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !is_local_origin(&state, &headers) {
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
