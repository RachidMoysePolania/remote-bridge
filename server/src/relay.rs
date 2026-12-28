use crate::{
    auth::AuthStore,
    net::handle_client_session,
    state::{
        ActivityLevel, ActivityLog, ClientRegistry, PeerBridgeManager, PendingRegistry,
        ReverseTargetMap, SettingsStore,
    },
    tls::ServerTlsIdentity,
};
use anyhow::Result;
use noq::{
    udp::{RecvMeta, Transmit},
    AsyncUdpSocket, Endpoint, EndpointConfig, TokioRuntime, UdpSender,
};
use protocol::relay::{
    slot_to_virtual_addr, virtual_addr_to_slot, RelayEndpointSpec, FRAME_DATA, FRAME_PING,
    FRAME_PONG, MAX_RELAY_DATAGRAM, RELAY_UPGRADE_PROTOCOL,
};
use rustls::pki_types::ServerName;
use std::{
    collections::HashMap,
    fmt,
    io::{self, IoSliceMut},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, watch},
};
use tokio_rustls::TlsConnector;

#[derive(Clone, Default)]
pub struct RelayStatusSnapshot {
    pub active: bool,
    pub connecting: bool,
    pub public_url: Option<String>,
    pub slug: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Clone)]
pub struct RelayManager {
    status: Arc<Mutex<RelayStatusSnapshot>>,
    shutdown: Arc<Mutex<Option<watch::Sender<bool>>>>,
    ui_dirty: Arc<AtomicBool>,
}

impl RelayManager {
    pub fn new(ui_dirty: Arc<AtomicBool>) -> Self {
        Self {
            status: Arc::new(Mutex::new(RelayStatusSnapshot::default())),
            shutdown: Arc::new(Mutex::new(None)),
            ui_dirty,
        }
    }

    pub fn snapshot(&self) -> RelayStatusSnapshot {
        self.status
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn stop(&self, activity: &ActivityLog) {
        if let Ok(mut guard) = self.shutdown.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(true);
            }
        }
        if let Ok(mut st) = self.status.lock() {
            st.active = false;
            st.connecting = false;
            st.public_url = None;
            st.slug = None;
            st.last_error = None;
        }
        activity.push(ActivityLevel::Info, "Túnel global (Relay) detenido.");
        self.ui_dirty.store(true, Ordering::Release);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &self,
        relay_url: String,
        relay_secret: String,
        tls_identity: Arc<ServerTlsIdentity>,
        registry: ClientRegistry,
        pending_approvals: PendingRegistry,
        reverse_targets: ReverseTargetMap,
        peer_bridges: PeerBridgeManager,
        auth_store: Arc<AuthStore>,
        settings_store: Arc<SettingsStore>,
        activity: ActivityLog,
        tokio_handle: tokio::runtime::Handle,
    ) -> Result<()> {
        let spec = RelayEndpointSpec::parse(&relay_url).map_err(|e| anyhow::anyhow!(e))?;
        self.stop(&activity);

        let (stop_tx, stop_rx) = watch::channel(false);
        if let Ok(mut guard) = self.shutdown.lock() {
            *guard = Some(stop_tx);
        }
        if let Ok(mut st) = self.status.lock() {
            st.connecting = true;
            st.active = false;
            st.last_error = None;
        }
        self.ui_dirty.store(true, Ordering::Release);

        let status_ref = self.status.clone();
        let dirty_ref = self.ui_dirty.clone();
        let handle_for_sessions = tokio_handle.clone();
        tokio_handle.spawn(async move {
            let mut preferred_slug: Option<String> = None;
            let mut stop = stop_rx;

            loop {
                if *stop.borrow() {
                    break;
                }
                if let Ok(mut st) = status_ref.lock() {
                    st.connecting = true;
                }
                dirty_ref.store(true, Ordering::Release);

                let res = run_relay_host_once(
                    &spec,
                    &relay_secret,
                    &mut preferred_slug,
                    &status_ref,
                    &dirty_ref,
                    &tls_identity,
                    &registry,
                    &pending_approvals,
                    &reverse_targets,
                    &peer_bridges,
                    &auth_store,
                    &settings_store,
                    &activity,
                    &handle_for_sessions,
                    stop.clone(),
                )
                .await;

                if *stop.borrow() {
                    break;
                }

                if let Err(e) = res {
                    let msg = format!("Relay desconectado ({}). Reintentando en 5s...", e);
                    activity.push(ActivityLevel::Warn, msg.clone());
                    if let Ok(mut st) = status_ref.lock() {
                        st.active = false;
                        st.connecting = false;
                        st.last_error = Some(e.to_string());
                    }
                    dirty_ref.store(true, Ordering::Release);
                }

                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {}
                    _ = stop.changed() => break,
                }
            }

            if let Ok(mut st) = status_ref.lock() {
                st.active = false;
                st.connecting = false;
                st.public_url = None;
                st.slug = None;
            }
            dirty_ref.store(true, Ordering::Release);
        });

        Ok(())
    }
}

pub trait AsyncByteStream: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> AsyncByteStream for T {}

async fn open_relay_stream(spec: &RelayEndpointSpec) -> Result<Box<dyn AsyncByteStream>> {
    let tcp = TcpStream::connect(spec.connect_addr()).await?;
    let _ = tcp.set_nodelay(true);

    if !spec.use_tls {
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
    let server_name = ServerName::try_from(spec.host.clone())
        .map_err(|_| anyhow::anyhow!("Nombre DNS/SNI inválido para TLS: {}", spec.host))?;
    let tls_stream = connector.connect(server_name, tcp).await?;
    Ok(Box::new(tls_stream))
}

async fn read_http_response(
    stream: &mut (impl AsyncRead + Unpin),
) -> Result<(u16, HashMap<String, String>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            anyhow::bail!("Relay cerró la conexión durante el handshake HTTP");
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
    let mut lines = raw.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    Ok((code, headers))
}

struct RelayHostSender(mpsc::Sender<(u32, Vec<u8>)>);
impl fmt::Debug for RelayHostSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RelayHostSender")
    }
}
impl UdpSender for RelayHostSender {
    fn poll_send(
        self: Pin<&mut Self>,
        transmit: &Transmit<'_>,
        _cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        if let Some(slot) = virtual_addr_to_slot(transmit.destination) {
            let _ = self.0.try_send((slot, transmit.contents.to_vec()));
        }
        Poll::Ready(Ok(()))
    }
}

struct RelayHostUdpSocket {
    local_addr: SocketAddr,
    out_tx: mpsc::Sender<(u32, Vec<u8>)>,
    in_rx: Mutex<mpsc::Receiver<(SocketAddr, Vec<u8>)>>,
}

impl fmt::Debug for RelayHostUdpSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayHostUdpSocket")
            .field("local_addr", &self.local_addr)
            .finish()
    }
}

impl AsyncUdpSocket for RelayHostUdpSocket {
    fn create_sender(&self) -> Pin<Box<dyn UdpSender>> {
        Box::pin(RelayHostSender(self.out_tx.clone()))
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
            Poll::Ready(Some((addr, data))) => {
                if bufs.is_empty() || meta.is_empty() {
                    return Poll::Ready(Ok(0));
                }
                let copy_len = data.len().min(bufs[0].len());
                bufs[0][..copy_len].copy_from_slice(&data[..copy_len]);
                let mut received = RecvMeta::default();
                received.addr = addr;
                received.len = copy_len;
                received.stride = copy_len;
                meta[0] = received;
                Poll::Ready(Ok(1))
            }
            Poll::Ready(None) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "Relay tunnel closed",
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

#[allow(clippy::too_many_arguments)]
async fn run_relay_host_once(
    spec: &RelayEndpointSpec,
    relay_secret: &str,
    preferred_slug: &mut Option<String>,
    status_ref: &Arc<Mutex<RelayStatusSnapshot>>,
    dirty_ref: &Arc<AtomicBool>,
    tls_identity: &Arc<ServerTlsIdentity>,
    registry: &ClientRegistry,
    pending_approvals: &PendingRegistry,
    reverse_targets: &ReverseTargetMap,
    peer_bridges: &PeerBridgeManager,
    auth_store: &Arc<AuthStore>,
    settings_store: &Arc<SettingsStore>,
    activity: &ActivityLog,
    tokio_handle: &tokio::runtime::Handle,
    mut stop_rx: watch::Receiver<bool>,
) -> Result<()> {
    let mut stream = tokio::time::timeout(Duration::from_secs(15), open_relay_stream(spec))
        .await
        .map_err(|_| anyhow::anyhow!("Timeout conectando al Relay {}", spec.display_url))??;

    let mut req = format!(
        "GET /_rb/host HTTP/1.1\r\n\
         Host: {}\r\n\
         Upgrade: {}\r\n\
         Connection: Upgrade\r\n",
        spec.host_header(),
        RELAY_UPGRADE_PROTOCOL
    );
    if !relay_secret.trim().is_empty() {
        req.push_str(&format!("X-RB-Secret: {}\r\n", relay_secret.trim()));
    }
    if let Some(ref slug) = preferred_slug {
        req.push_str(&format!("X-RB-Preferred-Slug: {}\r\n", slug));
    }
    req.push_str("\r\n");

    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let (code, headers) = tokio::time::timeout(Duration::from_secs(15), read_http_response(&mut stream))
        .await
        .map_err(|_| anyhow::anyhow!("Timeout esperando respuesta del Relay"))??;

    if code != 101 {
        anyhow::bail!("Relay rechazó el túnel (HTTP {})", code);
    }

    let slug = headers
        .get("x-rb-slug")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Relay no devolvió X-RB-Slug"))?;
    let public_url = headers
        .get("x-rb-public-url")
        .cloned()
        .unwrap_or_else(|| format!("{}/{}", spec.display_url, slug));

    *preferred_slug = Some(slug.clone());

    if let Ok(mut st) = status_ref.lock() {
        st.active = true;
        st.connecting = false;
        st.slug = Some(slug.clone());
        st.public_url = Some(public_url.clone());
        st.last_error = None;
    }
    activity.push(
        ActivityLevel::Success,
        format!("URL Pública Global activa: {}", public_url),
    );
    dirty_ref.store(true, Ordering::Release);

    let (mut reader, mut writer) = tokio::io::split(stream);
    let (out_tx, mut out_rx) = mpsc::channel::<(u32, Vec<u8>)>(512);
    let (in_tx, in_rx) = mpsc::channel::<(SocketAddr, Vec<u8>)>(512);

    let relay_socket = Box::new(RelayHostUdpSocket {
        local_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 200, 0, 1)), 4433),
        out_tx,
        in_rx: Mutex::new(in_rx),
    });

    let server_config = tls_identity.build_quic_config()?;
    let endpoint = Endpoint::new_with_abstract_socket(
        EndpointConfig::default(),
        Some(server_config),
        relay_socket,
        Arc::new(TokioRuntime),
    )?;

    let (io_stop_tx, mut io_stop_rx) = watch::channel(false);
    let io_stop_tx_w = io_stop_tx.clone();
    let writer_task = tokio::spawn(async move {
        let mut ping_interval = tokio::time::interval(Duration::from_secs(25));
        ping_interval.tick().await;
        loop {
            tokio::select! {
                item = out_rx.recv() => {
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
                _ = io_stop_rx.changed() => break,
            }
        }
        let _ = io_stop_tx_w.send(true);
    });

    let io_stop_tx_r = io_stop_tx.clone();
    let mut io_stop_rx_r = io_stop_tx.subscribe();
    let reader_task = tokio::spawn(async move {
        loop {
            let mut kind = [0u8; 1];
            let r = tokio::select! {
                res = reader.read_exact(&mut kind) => res,
                _ = io_stop_rx_r.changed() => break,
            };
            if r.is_err() {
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
                    let addr = slot_to_virtual_addr(slot);
                    let _ = in_tx.try_send((addr, payload));
                }
                FRAME_PING | FRAME_PONG => {}
                _ => break,
            }
        }
        let _ = io_stop_tx_r.send(true);
    });

    let mut accept_stop = io_stop_tx.subscribe();
    loop {
        let incoming = tokio::select! {
            inc = endpoint.accept() => match inc {
                Some(i) => i,
                None => break,
            },
            _ = accept_stop.changed() => break,
            _ = stop_rx.changed() => break,
        };
        let reg = registry.clone();
        let pend = pending_approvals.clone();
        let rev = reverse_targets.clone();
        let pb = peer_bridges.clone();
        let auth = auth_store.clone();
        let settings = settings_store.clone();
        let act = activity.clone();
        let dirty = dirty_ref.clone();
        let handle = tokio_handle.clone();
        tokio::spawn(async move {
            if let Ok(conn) = incoming.await {
                let _ = handle_client_session(
                    conn, reg, pend, rev, pb, auth, settings, act, dirty, handle,
                )
                .await;
            }
        });
    }

    let _ = io_stop_tx.send(true);
    endpoint.close(0u32.into(), b"relay tunnel closed");
    writer_task.abort();
    reader_task.abort();

    if *stop_rx.borrow() {
        Ok(())
    } else {
        anyhow::bail!("Se perdió la conexión con el Relay")
    }
}
