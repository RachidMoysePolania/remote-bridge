use anyhow::Result;
use dialer::{DialError, DialRequest, Dialer, Expectation, PinStore, Target, Trust};
use protocol::relay::{
    RelayClientUrl, FRAME_DATA, FRAME_PING, FRAME_PONG, MAX_RELAY_DATAGRAM, RELAY_UPGRADE_PROTOCOL,
};
use quinn::{
    udp::{RecvMeta, Transmit},
    AsyncUdpSocket, Connection, Endpoint, EndpointConfig, TokioRuntime, UdpPoller,
};
use rustls::pki_types::ServerName;
use std::{
    fmt,
    io::{self, IoSliceMut},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, watch},
};
use tokio_rustls::TlsConnector;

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
    pub fingerprint: String,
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

/// Connects to an IP or host name (port optional), to a server found on the LAN (`auto` or empty),
/// or through a public URL (`https://`, `http://`, `rb://`).
pub async fn connect_quic_target(
    raw_target: &str,
    expected_fp: Option<String>,
    trust_new_cert: bool,
    known_servers_path: PathBuf,
) -> Result<QuicLink> {
    let trimmed = raw_target.trim();
    let pins = PinStore::new(Some(known_servers_path));

    if trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("rb://")
        || trimmed.starts_with("rb+http://")
    {
        let parsed = RelayClientUrl::parse(trimmed).map_err(|e| anyhow::anyhow!(e))?;
        let expectation = match expected_fp {
            Some(fp) => Expectation::Exactly(fp),
            None => Expectation::PinOrFirstUse {
                replace_changed: trust_new_cert,
            },
        };
        let (client_cfg, report) =
            dialer::build_client_config(&parsed.original_url, expectation, &pins)?;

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
        let fingerprint = report
            .lock()
            .ok()
            .and_then(|r| r.presented.clone())
            .unwrap_or_default();

        return Ok(QuicLink {
            endpoint,
            conn,
            resolved_target: parsed.original_url,
            fingerprint,
            relay_stop: Some(stop_tx),
        });
    }

    let target = if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        Target::Auto { last_known: None }
    } else {
        Target::Address(trimmed.parse().map_err(|_| {
            anyhow::anyhow!(
                "Invalid server address (use an IP, a host name, auto, or https://...): {}",
                trimmed
            )
        })?)
    };
    let request = DialRequest {
        target,
        fingerprint: expected_fp,
        trust: if trust_new_cert {
            Trust::ChangedCertificate
        } else {
            Trust::KnownOnly
        },
    };
    let endpoint = Endpoint::client("0.0.0.0:0".parse()?)?;
    // Phones do not let apps list the tailnet, so there is no peer lister here.
    let mut dialer = Dialer::new(pins, None);
    if !tailnet::interface_active() {
        // A Tailscale address cannot answer now, so move on to the local network sooner.
        dialer.attempt_timeout = Duration::from_secs(4);
    }
    let link = dialer
        .dial(&endpoint, &request, &|_| {})
        .await
        .map_err(|e| match e {
            DialError::UnknownServer { .. } | DialError::FingerprintMismatch { .. } => {
                anyhow::anyhow!(
                    "{e}. The token was not sent. If this is your server, turn on \"Trust new or changed certificate\" and connect again."
                )
            }
            other => other.into(),
        })?;

    Ok(QuicLink {
        endpoint,
        conn: link.conn,
        resolved_target: link.address,
        fingerprint: link.fingerprint,
        relay_stop: None,
    })
}
