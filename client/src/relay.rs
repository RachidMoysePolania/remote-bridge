use anyhow::Result;
use noq::{
    udp::{RecvMeta, Transmit},
    AsyncUdpSocket, ClientConfig, Connection, Endpoint, EndpointConfig, TokioRuntime, UdpSender,
};
use protocol::relay::{
    RelayClientUrl, FRAME_DATA, FRAME_PING, FRAME_PONG, MAX_RELAY_DATAGRAM, RELAY_UPGRADE_PROTOCOL,
};
use rustls::pki_types::ServerName;
use std::{
    fmt,
    io::{self, IoSliceMut},
    net::{IpAddr, Ipv4Addr, SocketAddr},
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
        .map_err(|_| anyhow::anyhow!("Nombre DNS/SNI inválido: {}", url.host))?;
    let tls_stream = connector.connect(server_name, tcp).await?;
    Ok(Box::new(tls_stream))
}

async fn read_http_status(stream: &mut (impl AsyncRead + Unpin)) -> Result<u16> {
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            anyhow::bail!("Relay cerró la conexión antes de responder");
        }
        buf.push(byte[0]);
        if buf.len() >= 4 && &buf[buf.len() - 4..] == b"\r\n\r\n" {
            break;
        }
        if buf.len() > 16 * 1024 {
            anyhow::bail!("Respuesta HTTP del Relay demasiado grande");
        }
    }
    let raw = String::from_utf8_lossy(&buf);
    let first_line = raw.split("\r\n").next().unwrap_or("");
    let code: u16 = first_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Ok(code)
}

struct RelayClientSender(mpsc::Sender<Vec<u8>>);
impl fmt::Debug for RelayClientSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RelayClientSender")
    }
}
impl UdpSender for RelayClientSender {
    fn poll_send(
        self: Pin<&mut Self>,
        transmit: &Transmit<'_>,
        _cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let _ = self.0.try_send(transmit.contents.to_vec());
        Poll::Ready(Ok(()))
    }
}

struct RelayClientUdpSocket {
    local_addr: SocketAddr,
    remote_addr: SocketAddr,
    out_tx: mpsc::Sender<Vec<u8>>,
    in_rx: Mutex<mpsc::Receiver<Vec<u8>>>,
}

impl fmt::Debug for RelayClientUdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayClientUdpSocket")
            .field("local_addr", &self.local_addr)
            .finish()
    }
}

impl AsyncUdpSocket for RelayClientUdpSocket {
    fn create_sender(&self) -> Pin<Box<dyn UdpSender>> {
        Box::pin(RelayClientSender(self.out_tx.clone()))
    }

    fn poll_recv(
        &mut self,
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
                let copy_len = data.len().min(bufs[0].len());
                bufs[0][..copy_len].copy_from_slice(&data[..copy_len]);
                let mut received = RecvMeta::default();
                received.addr = self.remote_addr;
                received.len = copy_len;
                received.stride = copy_len;
                meta[0] = received;
                Poll::Ready(Ok(1))
            }
            Poll::Ready(None) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "Relay connection closed",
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

pub struct RelayedQuicHandle {
    pub endpoint: Endpoint,
    pub conn: Connection,
    stop_tx: watch::Sender<bool>,
}

impl Drop for RelayedQuicHandle {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
        self.endpoint.close(0u32.into(), b"client relay closed");
    }
}

pub async fn connect_over_relay(
    url: &RelayClientUrl,
    client_config: ClientConfig,
) -> Result<RelayedQuicHandle> {
    let mut stream = tokio::time::timeout(Duration::from_secs(15), open_relay_stream(url))
        .await
        .map_err(|_| anyhow::anyhow!("Timeout conectando al Relay {}", url.original_url))??;

    let req = format!(
        "GET /_rb/client/{} HTTP/1.1\r\n\
         Host: {}\r\n\
         Upgrade: {}\r\n\
         Connection: Upgrade\r\n\r\n",
        url.slug,
        url.host_header(),
        RELAY_UPGRADE_PROTOCOL
    );
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let status = tokio::time::timeout(Duration::from_secs(15), read_http_status(&mut stream))
        .await
        .map_err(|_| anyhow::anyhow!("Timeout esperando respuesta del Relay"))??;

    if status == 404 {
        anyhow::bail!(
            "Túnel '{}' no encontrado en el Relay (el servidor no está publicado o está offline)",
            url.slug
        );
    }
    if status != 101 {
        anyhow::bail!("El Relay rechazó la conexión (HTTP {})", status);
    }

    let (mut reader, mut writer) = tokio::io::split(stream);
    let (out_tx, mut out_rx) = mpsc::channel::<Vec<u8>>(512);
    let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(512);
    let (stop_tx, mut stop_rx_w) = watch::channel(false);
    let mut stop_rx_r = stop_tx.subscribe();

    let stop_tx_w = stop_tx.clone();
    tokio::spawn(async move {
        let mut ping_interval = tokio::time::interval(Duration::from_secs(25));
        ping_interval.tick().await;
        loop {
            tokio::select! {
                item = out_rx.recv() => {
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
                _ = stop_rx_w.changed() => break,
            }
        }
        let _ = stop_tx_w.send(true);
    });

    let stop_tx_r = stop_tx.clone();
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
                    let mut len_b = [0u8; 2];
                    if reader.read_exact(&mut len_b).await.is_err() {
                        break;
                    }
                    let len = u16::from_be_bytes(len_b) as usize;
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
        let _ = stop_tx_r.send(true);
    });

    let remote_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 200, 0, 1)), 4433);
    let local_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 200, 0, 2)), 44330);
    let socket = Box::new(RelayClientUdpSocket {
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
        .connect_with(client_config, remote_addr, "localhost")?
        .await?;

    Ok(RelayedQuicHandle {
        endpoint,
        conn,
        stop_tx,
    })
}
