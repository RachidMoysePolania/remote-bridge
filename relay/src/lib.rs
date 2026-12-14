use anyhow::Result;
use dashmap::DashMap;
use protocol::relay::{
    generate_tunnel_slug, is_valid_slug, FRAME_DATA, FRAME_PING, FRAME_PONG, MAX_RELAY_DATAGRAM,
    RELAY_UPGRADE_PROTOCOL,
};
use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};

const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug)]
pub struct RelayConfig {
    pub base_domain: String,
    pub public_scheme: String,
    pub public_port: Option<u16>,
    pub auth_secret: Option<String>,
}

impl RelayConfig {
    pub fn public_url_for_slug(&self, slug: &str) -> String {
        let port_suffix = match (self.public_scheme.as_str(), self.public_port) {
            ("https", Some(443)) | ("http", Some(80)) | (_, None) => String::new(),
            (_, Some(p)) => format!(":{}", p),
        };
        let is_raw_ip = self.base_domain.parse::<IpAddr>().is_ok()
            || self.base_domain.eq_ignore_ascii_case("localhost");
        if is_raw_ip {
            format!(
                "{}://{}{}/{}",
                self.public_scheme, self.base_domain, port_suffix, slug
            )
        } else {
            format!(
                "{}://{}.{}{}",
                self.public_scheme, slug, self.base_domain, port_suffix
            )
        }
    }
}

struct HostTunnel {
    tx_to_host: mpsc::Sender<(u32, Vec<u8>)>,
    clients: Arc<DashMap<u32, mpsc::Sender<Vec<u8>>>>,
    next_slot: AtomicU32,
}

type TunnelRegistry = Arc<DashMap<String, Arc<HostTunnel>>>;

struct ParsedHttpRequest {
    path: String,
    headers: HashMap<String, String>,
}

async fn read_http_request(stream: &mut TcpStream) -> Result<ParsedHttpRequest> {
    let mut buf = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            anyhow::bail!("Conexión cerrada antes de completar cabeceras HTTP");
        }
        buf.push(byte[0]);
        if buf.len() >= 4 && &buf[buf.len() - 4..] == b"\r\n\r\n" {
            break;
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            anyhow::bail!("Cabeceras HTTP demasiado grandes");
        }
    }

    let raw = String::from_utf8_lossy(&buf);
    let mut lines = raw.split("\r\n");
    let first_line = lines
        .next()
        .ok_or_else(|| anyhow::anyhow!("Solicitud HTTP vacía"))?;
    let mut parts = first_line.split_whitespace();
    let _method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/").to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    Ok(ParsedHttpRequest { path, headers })
}

fn extract_subdomain_slug(host_header: &str, base_domain: &str) -> Option<String> {
    let host_only = host_header
        .split(':')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let base = base_domain.trim().to_ascii_lowercase();
    let suffix = format!(".{}", base);
    let prefix = host_only.strip_suffix(&suffix)?;
    if !prefix.contains('.') && is_valid_slug(prefix) {
        Some(prefix.to_string())
    } else {
        None
    }
}

pub async fn serve_relay(listener: TcpListener, config: RelayConfig) -> Result<()> {
    let config = Arc::new(config);
    let registry: TunnelRegistry = Arc::new(DashMap::new());

    loop {
        let (stream, peer) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let cfg = config.clone();
        let reg = registry.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_connection(stream, cfg, reg).await {
                eprintln!("[relay] {}: {}", peer, e);
            }
        });
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    config: Arc<RelayConfig>,
    registry: TunnelRegistry,
) -> Result<()> {
    let req = tokio::time::timeout(Duration::from_secs(15), read_http_request(&mut stream))
        .await
        .map_err(|_| anyhow::anyhow!("Timeout leyendo solicitud HTTP"))??;

    let clean_path = req.path.split('?').next().unwrap_or("/");

    if clean_path == "/healthz" {
        let resp = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    let is_upgrade = req
        .headers
        .get("upgrade")
        .map(|v| v.eq_ignore_ascii_case(RELAY_UPGRADE_PROTOCOL))
        .unwrap_or(false);

    if is_upgrade && clean_path == "/_rb/host" {
        return handle_host_tunnel(stream, req, config, registry).await;
    }

    if is_upgrade {
        let slug = clean_path
            .strip_prefix("/_rb/client/")
            .map(|s| s.trim_matches('/').to_ascii_lowercase())
            .filter(|s| is_valid_slug(s))
            .or_else(|| {
                req.headers
                    .get("host")
                    .and_then(|h| extract_subdomain_slug(h, &config.base_domain))
            });

        if let Some(slug) = slug {
            return handle_client_tunnel(stream, slug, registry).await;
        }

        let resp = "HTTP/1.1 400 Bad Request\r\nContent-Length: 20\r\nConnection: close\r\n\r\nMissing tunnel slug\n";
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    // Visita normal desde navegador web -> página de estado informativa
    let host_slug = req
        .headers
        .get("host")
        .and_then(|h| extract_subdomain_slug(h, &config.base_domain))
        .or_else(|| {
            let trimmed = clean_path.trim_matches('/').to_ascii_lowercase();
            if is_valid_slug(&trimmed) {
                Some(trimmed)
            } else {
                None
            }
        });

    let active_tunnels = registry.len();
    let (status_code, html) = match host_slug {
        Some(slug) => {
            let online = registry.contains_key(&slug);
            let public_url = config.public_url_for_slug(&slug);
            let badge_color = if online { "#22c55e" } else { "#ef4444" };
            let badge_text = if online {
                "ONLINE — Túnel activo"
            } else {
                "OFFLINE — Servidor desconectado"
            };
            let body = format!(
                "<!doctype html><html><head><meta charset=\"utf-8\"><title>Remote Bridge — {slug}</title>\
                 <style>body{{margin:0;font-family:system-ui,-apple-system,sans-serif;background:#09090b;color:#f4f4f5;display:flex;align-items:center;justify-content:center;min-height:100vh;padding:24px}}\
                 .card{{max-width:560px;width:100%;background:#141418;border:1px solid #27272a;border-radius:16px;padding:28px}}\
                 .pill{{display:inline-block;padding:4px 12px;border-radius:999px;font-size:12px;font-weight:700;background:#18181b;border:1px solid {badge_color};color:{badge_color}}}\
                 pre{{background:#09090b;border:1px solid #27272a;border-radius:10px;padding:14px;overflow-x:auto;color:#38bdf8;font-size:13px}}\
                 p{{color:#a1a1aa;font-size:14px;line-height:1.6}}</style></head>\
                 <body><div class=\"card\"><span class=\"pill\">{badge_text}</span><h1>Remote Bridge Tunnel</h1>\
                 <p>Conecta cualquier equipo cliente (macOS, Windows o Linux) a este servidor desde cualquier parte del mundo:</p>\
                 <pre>./client --token TU_TOKEN {public_url} /ruta/carpeta</pre>\
                 <p>Cifrado de extremo a extremo con QUIC / TLS 1.3. Este relay únicamente reenvía datagramas cifrados.</p>\
                 </div></body></html>"
            );
            (if online { "200 OK" } else { "404 Not Found" }, body)
        }
        None => {
            let body = format!(
                "<!doctype html><html><head><meta charset=\"utf-8\"><title>Remote Bridge Relay</title>\
                 <style>body{{margin:0;font-family:system-ui,-apple-system,sans-serif;background:#09090b;color:#f4f4f5;display:flex;align-items:center;justify-content:center;min-height:100vh;padding:24px}}\
                 .card{{max-width:540px;width:100%;background:#141418;border:1px solid #27272a;border-radius:16px;padding:28px}}\
                 p{{color:#a1a1aa;font-size:14px;line-height:1.6}}code{{color:#38bdf8}}</style></head>\
                 <body><div class=\"card\"><h1>Remote Bridge Global Relay</h1>\
                 <p>Estado: <strong style=\"color:#22c55e\">Operativo</strong> &bull; Túneles activos: <strong>{active_tunnels}</strong></p>\
                 <p>Configura esta URL en tu aplicación <code>Remote Bridge Server</code> para publicar tu equipo con una URL pública instantánea.</p>\
                 </div></body></html>"
            );
            ("200 OK", body)
        }
    };

    let resp = format!(
        "HTTP/1.1 {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status_code,
        html.len(),
        html
    );
    stream.write_all(resp.as_bytes()).await?;
    Ok(())
}

async fn handle_host_tunnel(
    mut stream: TcpStream,
    req: ParsedHttpRequest,
    config: Arc<RelayConfig>,
    registry: TunnelRegistry,
) -> Result<()> {
    if let Some(ref expected) = config.auth_secret {
        let provided = req.headers.get("x-rb-secret").map(|s| s.as_str()).unwrap_or("");
        if provided != expected {
            let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 21\r\nConnection: close\r\n\r\nInvalid relay secret\n";
            stream.write_all(resp.as_bytes()).await?;
            return Ok(());
        }
    }

    let preferred = req
        .headers
        .get("x-rb-preferred-slug")
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| is_valid_slug(s));

    let slug = match preferred {
        Some(p) if !registry.contains_key(&p) => p,
        _ => {
            let mut candidate = generate_tunnel_slug();
            while registry.contains_key(&candidate) {
                candidate = generate_tunnel_slug();
            }
            candidate
        }
    };

    let public_url = config.public_url_for_slug(&slug);
    let (tx_to_host, mut rx_to_host) = mpsc::channel::<(u32, Vec<u8>)>(512);
    let clients: Arc<DashMap<u32, mpsc::Sender<Vec<u8>>>> = Arc::new(DashMap::new());
    let host_entry = Arc::new(HostTunnel {
        tx_to_host,
        clients: clients.clone(),
        next_slot: AtomicU32::new(1),
    });

    registry.insert(slug.clone(), host_entry);

    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: {}\r\n\
         Connection: Upgrade\r\n\
         X-RB-Slug: {}\r\n\
         X-RB-Public-Url: {}\r\n\r\n",
        RELAY_UPGRADE_PROTOCOL, slug, public_url
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await?;
    println!("🌐 Túnel publicado: {} -> {}", slug, public_url);

    let (mut reader, mut writer) = stream.into_split();

    let writer_task = tokio::spawn(async move {
        let mut ping_interval = tokio::time::interval(Duration::from_secs(25));
        ping_interval.tick().await;
        loop {
            tokio::select! {
                item = rx_to_host.recv() => {
                    let Some((slot, payload)) = item else { break };
                    if payload.len() > MAX_RELAY_DATAGRAM {
                        continue;
                    }
                    let mut hdr = [0u8; 7];
                    hdr[0] = FRAME_DATA;
                    hdr[1..5].copy_from_slice(&slot.to_be_bytes());
                    hdr[5..7].copy_from_slice(&(payload.len() as u16).to_be_bytes());
                    if writer.write_all(&hdr).await.is_err() || writer.write_all(&payload).await.is_err() {
                        break;
                    }
                }
                _ = ping_interval.tick() => {
                    if writer.write_all(&[FRAME_PING]).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let clients_for_rx = clients.clone();
    let reader_task = tokio::spawn(async move {
        loop {
            let mut kind = [0u8; 1];
            if reader.read_exact(&mut kind).await.is_err() {
                break;
            }
            match kind[0] {
                FRAME_DATA => {
                    let mut meta = [0u8; 6];
                    if reader.read_exact(&mut meta).await.is_err() {
                        break;
                    }
                    let slot = u32::from_be_bytes([meta[0], meta[1], meta[2], meta[3]]);
                    let len = u16::from_be_bytes([meta[4], meta[5]]) as usize;
                    let mut payload = vec![0u8; len];
                    if reader.read_exact(&mut payload).await.is_err() {
                        break;
                    }
                    if let Some(client_tx) = clients_for_rx.get(&slot) {
                        let _ = client_tx.try_send(payload);
                    }
                }
                FRAME_PING | FRAME_PONG => {}
                _ => break,
            }
        }
    });

    tokio::select! {
        _ = writer_task => {},
        _ = reader_task => {},
    }

    registry.remove(&slug);
    clients.clear();
    println!("🔌 Túnel cerrado: {}", slug);
    Ok(())
}

async fn handle_client_tunnel(
    mut stream: TcpStream,
    slug: String,
    registry: TunnelRegistry,
) -> Result<()> {
    let Some(host) = registry.get(&slug).map(|e| e.value().clone()) else {
        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 17\r\nConnection: close\r\n\r\nTunnel not found\n";
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    };

    let slot = host.next_slot.fetch_add(1, Ordering::Relaxed);
    let (tx_to_client, mut rx_to_client) = mpsc::channel::<Vec<u8>>(256);
    host.clients.insert(slot, tx_to_client);

    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: {}\r\n\
         Connection: Upgrade\r\n\
         X-RB-Client-Slot: {}\r\n\r\n",
        RELAY_UPGRADE_PROTOCOL, slot
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await?;

    let (mut reader, mut writer) = stream.into_split();
    let tx_to_host = host.tx_to_host.clone();

    let writer_task = tokio::spawn(async move {
        let mut ping_interval = tokio::time::interval(Duration::from_secs(25));
        ping_interval.tick().await;
        loop {
            tokio::select! {
                item = rx_to_client.recv() => {
                    let Some(payload) = item else { break };
                    if payload.len() > MAX_RELAY_DATAGRAM {
                        continue;
                    }
                    let mut hdr = [0u8; 3];
                    hdr[0] = FRAME_DATA;
                    hdr[1..3].copy_from_slice(&(payload.len() as u16).to_be_bytes());
                    if writer.write_all(&hdr).await.is_err() || writer.write_all(&payload).await.is_err() {
                        break;
                    }
                }
                _ = ping_interval.tick() => {
                    if writer.write_all(&[FRAME_PING]).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let reader_task = tokio::spawn(async move {
        loop {
            let mut kind = [0u8; 1];
            if reader.read_exact(&mut kind).await.is_err() {
                break;
            }
            match kind[0] {
                FRAME_DATA => {
                    let mut len_b = [0u8; 2];
                    if reader.read_exact(&mut len_b).await.is_err() {
                        break;
                    }
                    let len = u16::from_be_bytes(len_b) as usize;
                    let mut payload = vec![0u8; len];
                    if reader.read_exact(&mut payload).await.is_err() {
                        break;
                    }
                    if matches!(
                        tx_to_host.try_send((slot, payload)),
                        Err(mpsc::error::TrySendError::Closed(_))
                    ) {
                        break;
                    }
                }
                FRAME_PING | FRAME_PONG => {}
                _ => break,
            }
        }
    });

    tokio::select! {
        _ = writer_task => {},
        _ = reader_task => {},
    }

    host.clients.remove(&slot);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_subdomain_and_ip_public_urls() {
        let domain_cfg = RelayConfig {
            base_domain: "bridge.example.com".to_string(),
            public_scheme: "https".to_string(),
            public_port: Some(443),
            auth_secret: None,
        };
        assert_eq!(
            domain_cfg.public_url_for_slug("amber-falcon-4821"),
            "https://amber-falcon-4821.bridge.example.com"
        );

        let ip_cfg = RelayConfig {
            base_domain: "127.0.0.1".to_string(),
            public_scheme: "http".to_string(),
            public_port: Some(8080),
            auth_secret: None,
        };
        assert_eq!(
            ip_cfg.public_url_for_slug("amber-falcon-4821"),
            "http://127.0.0.1:8080/amber-falcon-4821"
        );
    }

    #[test]
    fn extracts_subdomain_slug_from_host_header() {
        assert_eq!(
            extract_subdomain_slug("amber-falcon-4821.bridge.example.com:443", "bridge.example.com"),
            Some("amber-falcon-4821".to_string())
        );
        assert_eq!(
            extract_subdomain_slug("bridge.example.com", "bridge.example.com"),
            None
        );
    }
}
