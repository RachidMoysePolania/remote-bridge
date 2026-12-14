use anyhow::Result;
use relay::{serve_relay, RelayConfig};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<()> {
    let bind_addr = std::env::var("RELAY_BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8080".to_string());
    let base_domain =
        std::env::var("RELAY_BASE_DOMAIN").unwrap_or_else(|_| "127.0.0.1".to_string());
    let public_scheme = std::env::var("RELAY_PUBLIC_SCHEME").unwrap_or_else(|_| {
        if base_domain.parse::<std::net::IpAddr>().is_ok() || base_domain == "localhost" {
            "http".to_string()
        } else {
            "https".to_string()
        }
    });
    let public_port = std::env::var("RELAY_PUBLIC_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok());
    let auth_secret = std::env::var("RELAY_AUTH_SECRET")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let listener = TcpListener::bind(&bind_addr).await?;
    println!(
        "🚀 Remote Bridge Relay activo en {} (base: {}://{})",
        listener.local_addr()?,
        public_scheme,
        base_domain
    );

    serve_relay(
        listener,
        RelayConfig {
            base_domain,
            public_scheme,
            public_port,
            auth_secret,
        },
    )
    .await
}
