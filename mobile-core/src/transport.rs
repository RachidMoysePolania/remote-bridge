use anyhow::Result;
use protocol::{
    cert_fingerprint_sha256,
    relay::{
        RelayClientUrl, FRAME_DATA, FRAME_PING, FRAME_PONG, MAX_RELAY_DATAGRAM,
        RELAY_UPGRADE_PROTOCOL,
    },
    LanDiscoveryReply, DISCOVERY_MAGIC, DISCOVERY_PORT,
};
use quinn::{
    udp::{RecvMeta, Transmit},
    AsyncUdpSocket, ClientConfig, Connection, Endpoint, EndpointConfig, TokioRuntime, UdpPoller,
};
use rustls::{
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{verify_tls12_signature, verify_tls13_signature, WebPkiSupportedAlgorithms},
    pki_types::{CertificateDer, ServerName, UnixTime},
    DigitallySignedStruct, Error as RustlsError, SignatureScheme,
};
use std::{
    collections::BTreeMap,
    fmt, fs,
    io::{self, IoSliceMut},
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, watch},
};
use tokio_rustls::TlsConnector;

#[derive(Debug)]
struct MobileTofuVerifier {
    server_key: String,
    expected_fingerprint: Option<String>,
    trust_new_cert: bool,
    known_servers_path: PathBuf,
    last_seen_fp: Arc<Mutex<Option<String>>>,
    supported_algs: WebPkiSupportedAlgorithms,
    lock: Mutex<()>,
}

impl MobileTofuVerifier {
    fn normalize_fp(raw: &str) -> String {
        raw.trim().to_uppercase().replace(['-', ' '], ":")
    }

    fn load_map(path: &PathBuf) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        if let Ok(raw) = fs::read_to_string(path) {
            for line in raw.lines() {
                if let Some((k, v)) = line.trim().split_once('=') {
                    let k = k.trim();
                    let v = Self::normalize_fp(v);
                    if !k.is_empty() && !v.is_empty() {
                        map.insert(k.to_string(), v);
                    }
                }
            }
        }
        map
    }

    fn save_map(path: &PathBuf, map: &BTreeMap<String, String>) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let body = map
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("\n");
        let _ = fs::write(path, body + "\n");
    }
}

impl ServerCertVerifier for MobileTofuVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        let presented = cert_fingerprint_sha256(end_entity.as_ref());
        if let Ok(mut g) = self.last_seen_fp.lock() {
            *g = Some(presented.clone());
        }

        if let Some(ref exp) = self.expected_fingerprint {
            let norm = Self::normalize_fp(exp);
            if presented == norm {
                return Ok(ServerCertVerified::assertion());
            }
            return Err(RustlsError::General(format!(
                "TLS fingerprint mismatch: expected {}, got {}",
                norm, presented
            )));
        }

        if end_entity.as_ref() == protocol::SERVER_CERT_DER {
            return Ok(ServerCertVerified::assertion());
        }

        let _guard = self.lock.lock().ok();
        let mut map = Self::load_map(&self.known_servers_path);
        if let Some(pinned) = map.get(&self.server_key) {
            if pinned == &presented {
                return Ok(ServerCertVerified::assertion());
            }
            if self.trust_new_cert {
                map.insert(self.server_key.clone(), presented);
                Self::save_map(&self.known_servers_path, &map);
                return Ok(ServerCertVerified::assertion());
            }
            return Err(RustlsError::General(format!(
                "Server TLS certificate changed for {} (expected {}, got {}). Enable Trust New Cert to update.",
                self.server_key, pinned, presented
            )));
        }

        map.insert(self.server_key.clone(), presented);
        Self::save_map(&self.known_servers_path, &map);
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls12_signature(message, cert, dss, &self.supported_algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        verify_tls13_signature(message, cert, dss, &self.supported_algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported_algs.supported_schemes()
    }
}

pub fn build_client_config(
    server_key: String,
    expected_fingerprint: Option<String>,
    trust_new_cert: bool,
    known_servers_path: PathBuf,
    last_seen_fp: Arc<Mutex<Option<String>>>,
) -> Result<ClientConfig> {
    let provider = rustls::crypto::ring::default_provider();
    let verifier = Arc::new(MobileTofuVerifier {
        server_key,
        expected_fingerprint,
        trust_new_cert,
        known_servers_path,
        last_seen_fp,
        supported_algs: provider.signature_verification_algorithms,
        lock: Mutex::new(()),
    });

    let tls_cfg = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls_cfg)?;
    let mut cfg = ClientConfig::new(Arc::new(quic_crypto));

    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_concurrent_bidi_streams(256u32.into());
    cfg.transport_config(Arc::new(transport));
    Ok(cfg)
}

pub fn discover_lan_server(timeout: Duration) -> Option<(SocketAddr, LanDiscoveryReply)> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    let _ = sock.set_broadcast(true);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(250)));

    let targets: [SocketAddr; 2] = [
        ([255, 255, 255, 255], DISCOVERY_PORT).into(),
        ([127, 0, 0, 1], DISCOVERY_PORT).into(),
    ];

    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline {
        for t in &targets {
            let _ = sock.send_to(DISCOVERY_MAGIC, t);
        }
        if let Ok((n, src)) = sock.recv_from(&mut buf) {
            if let Ok(reply) = bincode::deserialize::<LanDiscoveryReply>(&buf[..n]) {
                return Some((SocketAddr::new(src.ip(), reply.quic_port), reply));
            }
        }
    }
    None
}

trait AsyncByteStream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> AsyncByteStream for T {}

async fn open_relay_stream(url: &RelayClientUrl) -> Result<Box<dyn AsyncByteStream>> {
    let tcp = TcpStream::connect(url.connect_addr()).await?;
    let _ = tcp.set_nodelay(true);
    if !url.use_tls {
        return Ok(Box::new(tcp));
    }

    let mut roots = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = roots.add(cert);
    }
    let tls_cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(tls_cfg));
    let server_name = ServerName::try_from(url.host.clone())
        .map_err(|_| anyhow::anyhow!("Invalid TLS host: {}", url.host))?;
    let tls_stream = connector.connect(server_name, tcp).await?;
    Ok(Box::new(tls_stream))
}

async fn read_http_status(stream: &mut (impl AsyncRead + Unpin)) -> Result<u16> {
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            anyhow::bail!("Relay closed connection during HTTP upgrade");
        }
        buf.push(byte[0]);
        if buf.len() >= 4 && &buf[buf.len() - 4..] == b"\r\n\r\n" {
            break;
        }
        if buf.len() > 16 * 1024 {
            anyhow::bail!("HTTP response headers too large");
        }
    }
    let raw = String::from_utf8_lossy(&buf);
    let code = raw
        .split("\r\n")
        .next()
        .unwrap_or("")
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Ok(code)
}

struct ReadyPoller;
impl fmt::Debug for ReadyPoller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReadyPoller")
    }
}
impl UdpPoller for ReadyPoller {
    fn poll_writable(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

struct MobileRelaySocket {
    local_addr: SocketAddr,
    remote_addr: SocketAddr,
    out_tx: mpsc::Sender<Vec<u8>>,
    in_rx: Mutex<mpsc::Receiver<Vec<u8>>>,
}
impl fmt::Debug for MobileRelaySocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MobileRelaySocket")
    }
}
impl AsyncUdpSocket for MobileRelaySocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(ReadyPoller)
    }
    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        let _ = self.out_tx.try_send(transmit.contents.to_vec());
        Ok(())
    }
    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let Ok(mut rx) = self.in_rx.lock() else {
            return Poll::Pending;
        };
        match rx.poll_recv(cx) {
            Poll::Ready(Some(data)) => {
                if bufs.is_empty() || meta.is_empty() {
                    return Poll::Ready(Ok(0));
                }
                let n = data.len().min(bufs[0].len());
                bufs[0][..n].copy_from_slice(&data[..n]);
                meta[0] = RecvMeta {
                    addr: self.remote_addr,
                    len: n,
                    stride: n,
                    ecn: None,
                    dst_ip: None,
                };
                Poll::Ready(Ok(1))
            }
            Poll::Ready(None) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "Relay disconnected",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local_addr)
    }
    fn may_fragment(&self) -> bool {
        true
    }
}

pub struct QuicLink {
    pub endpoint: Endpoint,
    pub conn: Connection,
    pub resolved_target: String,
    relay_stop: Option<watch::Sender<bool>>,
}

impl Drop for QuicLink {
    fn drop(&mut self) {
        if let Some(tx) = self.relay_stop.take() {
            let _ = tx.send(true);
        }
        self.endpoint.close(0u32.into(), b"mobile disconnect");
    }
}

/// Connects via Direct IP:PORT, LAN `auto` discovery, OR Global Public URL (`https://`, `http://`, `rb://`)
pub async fn connect_quic_target(
    raw_target: &str,
    expected_fp: Option<String>,
    trust_new_cert: bool,
    known_servers_path: PathBuf,
    last_seen_fp: Arc<Mutex<Option<String>>>,
) -> Result<QuicLink> {
    let trimmed = raw_target.trim();

    if trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("rb://")
        || trimmed.starts_with("rb+http://")
    {
        let parsed = RelayClientUrl::parse(trimmed).map_err(|e| anyhow::anyhow!(e))?;
        let client_cfg = build_client_config(
            parsed.original_url.clone(),
            expected_fp,
            trust_new_cert,
            known_servers_path,
            last_seen_fp,
        )?;

        let mut stream = tokio::time::timeout(Duration::from_secs(15), open_relay_stream(&parsed))
            .await
            .map_err(|_| anyhow::anyhow!("Timeout connecting to Relay {}", parsed.original_url))??;

        let req = format!(
            "GET /_rb/client/{} HTTP/1.1\r\nHost: {}\r\nUpgrade: {}\r\nConnection: Upgrade\r\n\r\n",
            parsed.slug,
            parsed.host_header(),
            RELAY_UPGRADE_PROTOCOL
        );
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;

        let status = tokio::time::timeout(Duration::from_secs(15), read_http_status(&mut stream))
            .await
            .map_err(|_| anyhow::anyhow!("Timeout waiting for Relay handshake"))??;
        if status == 404 {
            anyhow::bail!("Tunnel '{}' is offline or not found", parsed.slug);
        }
        if status != 101 {
            anyhow::bail!("Relay rejected tunnel (HTTP {})", status);
        }

        let (mut reader, mut writer) = tokio::io::split(stream);
        let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(512);
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(512);
        let (stop_tx, mut stop_rx_w) = watch::channel(false);
        let mut stop_rx_r = stop_tx.subscribe();

        let stop_w = stop_tx.clone();
        tokio::spawn(async move {
            let mut ping = tokio::time::interval(Duration::from_secs(25));
            ping.tick().await;
            loop {
                tokio::select! {
                    item = out_rx.recv() => {
                        let Some(payload) = item else { break };
                        if payload.len() > MAX_RELAY_DATAGRAM { continue; }
                        let mut hdr = [0u8; 3];
                        hdr[0] = FRAME_DATA;
                        hdr[1..3].copy_from_slice(&(payload.len() as u16).to_be_bytes());
                        if writer.write_all(&hdr).await.is_err() || writer.write_all(&payload).await.is_err() {
                            break;
                        }
                    }
                    _ = ping.tick() => {
                        if writer.write_all(&[FRAME_PING]).await.is_err() { break; }
                    }
                    _ = stop_rx_w.changed() => break,
                }
            }
            let _ = stop_w.send(true);
        });

        let stop_r = stop_tx.clone();
        tokio::spawn(async move {
            loop {
                let mut kind = [0u8; 1];
                let r = tokio::select! {
                    res = reader.read_exact(&mut kind) => res,
                    _ = stop_rx_r.changed() => break,
                };
                if r.is_err() {
                    break;
                }
                match kind[0] {
                    FRAME_DATA => {
                        let mut lb = [0u8; 2];
                        if reader.read_exact(&mut lb).await.is_err() {
                            break;
                        }
                        let len = u16::from_be_bytes(lb) as usize;
                        let mut payload = vec![0u8; len];
                        if reader.read_exact(&mut payload).await.is_err() {
                            break;
                        }
                        let _ = in_tx.try_send(payload);
                    }
                    FRAME_PING | FRAME_PONG => {}
                    _ => break,
                }
            }
            let _ = stop_r.send(true);
        });

        let remote_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 200, 0, 1)), 4433);
        let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 200, 0, 2)), 44331);
        let socket = Arc::new(MobileRelaySocket {
            local_addr,
            remote_addr,
            out_tx,
            in_rx: Mutex::new(in_rx),
        });
        let endpoint = Endpoint::new_with_abstract_socket(
            EndpointConfig::default(),
            None,
            socket,
            Arc::new(TokioRuntime),
        )?;
        let conn = endpoint
            .connect_with(client_cfg, remote_addr, "localhost")?
            .await?;

        return Ok(QuicLink {
            endpoint,
            conn,
            resolved_target: parsed.original_url,
            relay_stop: Some(stop_tx),
        });
    }

    let addr: SocketAddr = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        let discovered =
            tokio::task::spawn_blocking(|| discover_lan_server(Duration::from_secs(3)))
                .await
                .ok()
                .flatten()
                .ok_or_else(|| anyhow::anyhow!("No Remote Bridge server discovered on LAN"))?;
        discovered.0
    } else {
        trimmed
            .parse()
            .map_err(|_| anyhow::anyhow!("Invalid server address (use IP:PORT, auto, or https://...): {}", trimmed))?
    };

    let client_cfg = build_client_config(
        addr.to_string(),
        expected_fp,
        trust_new_cert,
        known_servers_path,
        last_seen_fp,
    )?;
    let endpoint = Endpoint::client("0.0.0.0:0".parse()?)?;
    let conn = endpoint.connect_with(client_cfg, addr, "localhost")?.await?;

    Ok(QuicLink {
        endpoint,
        conn,
        resolved_target: addr.to_string(),
        relay_stop: None,
    })
}
