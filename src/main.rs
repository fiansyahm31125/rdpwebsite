use std::net::SocketAddr;

use anyhow::Result;
use tower_http::services::ServeDir;

#[tokio::main]
async fn main() -> Result<()> {
    let port = std::env::var("RDPWEBSITE_PORT")
        .unwrap_or_else(|_| "4175".into())
        .parse()?;
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))).await?;
    let address = listener.local_addr()?;
    let app = rdpwebsite::gateway_router(address, Vec::new()).fallback_service(ServeDir::new("dist"));
    println!("RDP Workspace · http://{address}");
    axum::serve(listener, app).await?;
    Ok(())
}
