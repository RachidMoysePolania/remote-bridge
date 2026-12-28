use anyhow::Result;
use noq::{
    udp::{RecvMeta, Transmit},
    AsyncUdpSocket, ClientConfig, Endpoint, EndpointConfig, ServerConfig, TokioRuntime, UdpSender,
};
use protocol::{
    relay::{
        slot_to_virtual_addr, virtual_addr_to_slot, RelayClientUrl, FRAME_DATA,
        RELAY_UPGRADE_PROTOCOL,
    },
    ClientInfo, ControlMessage, PROTOCOL_VERSION,
};
use relay::{serve_relay, RelayConfig};
use std::{
    fmt,
    io::{self, IoSliceMut},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use uuid::Uuid;

fn recv_meta(addr: SocketAddr, len: usize) -> RecvMeta {
    let mut meta = RecvMeta::default();
    meta.addr = addr;
    meta.len = len;
    meta.stride = len;
    meta
}

struct HostSender(mpsc::Sender<(u32, Vec<u8>)>);
impl fmt::Debug for HostSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HostSender")
    }
}
impl UdpSender for HostSender {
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

struct ClientSender(mpsc::Sender<Vec<u8>>);
impl fmt::Debug for ClientSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClientSender")
    }
}
impl UdpSender for ClientSender {
    fn poll_send(
        self: Pin<&mut Self>,
        transmit: &Transmit<'_>,
        _cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let _ = self.0.try_send(transmit.contents.to_vec());
        Poll::Ready(Ok(()))
    }
}

struct TestHostSocket {
    local_addr: SocketAddr,
    out_tx: mpsc::Sender<(u32, Vec<u8>)>,
    in_rx: Mutex<mpsc::Receiver<(SocketAddr, Vec<u8>)>>,
}
impl fmt::Debug for TestHostSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TestHostSocket")
    }
}
impl AsyncUdpSocket for TestHostSocket {
    fn create_sender(&self) -> Pin<Box<dyn UdpSender>> {
        Box::pin(HostSender(self.out_tx.clone()))
    }
    fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut rx = self.in_rx.lock().unwrap();
        match rx.poll_recv(cx) {
            Poll::Ready(Some((addr, data))) => {
                let n = data.len().min(bufs[0].len());
                bufs[0][..n].copy_from_slice(&data[..n]);
                meta[0] = recv_meta(addr, n);
                Poll::Ready(Ok(1))
            }
            Poll::Ready(None) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "closed",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local_addr)
    }
}

struct TestClientSocket {
    local_addr: SocketAddr,
    remote_addr: SocketAddr,
    out_tx: mpsc::Sender<Vec<u8>>,
    in_rx: Mutex<mpsc::Receiver<Vec<u8>>>,
}
impl fmt::Debug for TestClientSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TestClientSocket")
    }
}
impl AsyncUdpSocket for TestClientSocket {
    fn create_sender(&self) -> Pin<Box<dyn UdpSender>> {
        Box::pin(ClientSender(self.out_tx.clone()))
    }
    fn poll_recv(
        &mut self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut rx = self.in_rx.lock().unwrap();
        match rx.poll_recv(cx) {
            Poll::Ready(Some(data)) => {
                let n = data.len().min(bufs[0].len());
                bufs[0][..n].copy_from_slice(&data[..n]);
                meta[0] = recv_meta(self.remote_addr, n);
                Poll::Ready(Ok(1))
            }
            Poll::Ready(None) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "closed",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.local_addr)
    }
}

async fn read_headers(stream: &mut TcpStream) -> Result<String> {
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    loop {
        stream.read_exact(&mut b).await?;
        buf.push(b[0]);
        if buf.len() >= 4 && &buf[buf.len() - 4..] == b"\r\n\r\n" {
            return Ok(String::from_utf8_lossy(&buf).into_owned());
        }
    }
}

#[tokio::test]
async fn test_quic_end_to_end_over_public_relay() -> Result<()> {
    let _ = rustls::crypto::ring::default_provider().install_default();

    // 1. Start public Relay server
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let relay_addr = listener.local_addr()?;
    let relay_cfg = RelayConfig {
        base_domain: "127.0.0.1".to_string(),
        public_scheme: "http".to_string(),
        public_port: Some(relay_addr.port()),
        auth_secret: Some("super-secret".to_string()),
    };
    tokio::spawn(async move {
        let _ = serve_relay(listener, relay_cfg).await;
    });

    // 2. Verify /healthz endpoint
    let mut health = TcpStream::connect(relay_addr).await?;
    health
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
        .await?;
    let mut health_resp = String::new();
    health.read_to_string(&mut health_resp).await?;
    assert!(health_resp.contains("200 OK") && health_resp.ends_with("ok"));

    // 3. Connect Remote Bridge Server (outbound) to Relay & get public URL
    let mut host_tcp = TcpStream::connect(relay_addr).await?;
    host_tcp
        .write_all(
            format!(
                "GET /_rb/host HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: {}\r\nConnection: Upgrade\r\nX-RB-Secret: super-secret\r\n\r\n",
                RELAY_UPGRADE_PROTOCOL
            )
            .as_bytes(),
        )
        .await?;
    let host_headers = read_headers(&mut host_tcp).await?;
    assert!(host_headers.starts_with("HTTP/1.1 101"));
    let public_url = host_headers
        .lines()
        .find_map(|l| l.strip_prefix("X-RB-Public-Url:").map(|v| v.trim().to_string()))
        .expect("missing X-RB-Public-Url");
    let parsed_client_url = RelayClientUrl::parse(&public_url).unwrap();

    // Verify browser landing page reports ONLINE
    let mut browser = TcpStream::connect(relay_addr).await?;
    browser
        .write_all(
            format!(
                "GET /{} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                parsed_client_url.slug
            )
            .as_bytes(),
        )
        .await?;
    let mut page = String::new();
    browser.read_to_string(&mut page).await?;
    assert!(page.contains("200 OK") && page.contains("ONLINE"));

    // 4. Start real Quinn Server over RelayHostSocket
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
    let cert_der = certified.cert.der().to_vec();
    let key_der = certified.key_pair.serialize_der();
    let server_config = ServerConfig::with_single_cert(
        vec![rustls::pki_types::CertificateDer::from(cert_der.clone())],
        rustls::pki_types::PrivatePkcs8KeyDer::from(key_der).into(),
    )?;

    let (mut hr, mut hw) = host_tcp.into_split();
    let (h_out_tx, mut h_out_rx) = mpsc::channel::<(u32, Vec<u8>)>(128);
    let (h_in_tx, h_in_rx) = mpsc::channel::<(SocketAddr, Vec<u8>)>(128);
    tokio::spawn(async move {
        while let Some((slot, payload)) = h_out_rx.recv().await {
            let mut hdr = [0u8; 7];
            hdr[0] = FRAME_DATA;
            hdr[1..5].copy_from_slice(&slot.to_be_bytes());
            hdr[5..7].copy_from_slice(&(payload.len() as u16).to_be_bytes());
            if hw.write_all(&hdr).await.is_err() || hw.write_all(&payload).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        loop {
            let mut k = [0u8; 1];
            if hr.read_exact(&mut k).await.is_err() {
                break;
            }
            if k[0] == FRAME_DATA {
                let mut m = [0u8; 6];
                if hr.read_exact(&mut m).await.is_err() {
                    break;
                }
                let slot = u32::from_be_bytes([m[0], m[1], m[2], m[3]]);
                let len = u16::from_be_bytes([m[4], m[5]]) as usize;
                let mut payload = vec![0u8; len];
                if hr.read_exact(&mut payload).await.is_err() {
                    break;
                }
                let _ = h_in_tx.try_send((slot_to_virtual_addr(slot), payload));
            }
        }
    });

    let server_ep = Endpoint::new_with_abstract_socket(
        EndpointConfig::default(),
        Some(server_config),
        Box::new(TestHostSocket {
            local_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 200, 0, 1)), 4433),
            out_tx: h_out_tx,
            in_rx: Mutex::new(h_in_rx),
        }),
        Arc::new(TokioRuntime),
    )?;

    let srv_task = tokio::spawn(async move {
        let incoming = server_ep.accept().await.unwrap();
        let conn = incoming.await.unwrap();
        let (mut s, mut r) = conn.accept_bi().await.unwrap();
        let raw = r.read_to_end(4096).await.unwrap();
        let msg: ControlMessage = bincode::deserialize(&raw).unwrap();
        assert!(matches!(
            msg,
            ControlMessage::RegisterV2 {
                protocol_version: PROTOCOL_VERSION,
                ..
            }
        ));
        let ack = bincode::serialize(&ControlMessage::Registered {
            assigned_session: 42,
        })
        .unwrap();
        s.write_all(&ack).await.unwrap();
        s.finish().unwrap();
        let _ = conn.closed().await;
    });

    // 5. Connect Client through the public URL via Relay
    let mut cli_tcp = TcpStream::connect(parsed_client_url.connect_addr()).await?;
    cli_tcp
        .write_all(
            format!(
                "GET /_rb/client/{} HTTP/1.1\r\nHost: {}\r\nUpgrade: {}\r\nConnection: Upgrade\r\n\r\n",
                parsed_client_url.slug,
                parsed_client_url.host_header(),
                RELAY_UPGRADE_PROTOCOL
            )
            .as_bytes(),
        )
        .await?;
    let cli_headers = read_headers(&mut cli_tcp).await?;
    assert!(cli_headers.starts_with("HTTP/1.1 101"));

    let (mut cr, mut cw) = cli_tcp.into_split();
    let (c_out_tx, mut c_out_rx) = mpsc::channel::<Vec<u8>>(128);
    let (c_in_tx, c_in_rx) = mpsc::channel::<Vec<u8>>(128);
    tokio::spawn(async move {
        while let Some(payload) = c_out_rx.recv().await {
            let mut hdr = [0u8; 3];
            hdr[0] = FRAME_DATA;
            hdr[1..3].copy_from_slice(&(payload.len() as u16).to_be_bytes());
            if cw.write_all(&hdr).await.is_err() || cw.write_all(&payload).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        loop {
            let mut k = [0u8; 1];
            if cr.read_exact(&mut k).await.is_err() {
                break;
            }
            if k[0] == FRAME_DATA {
                let mut lb = [0u8; 2];
                if cr.read_exact(&mut lb).await.is_err() {
                    break;
                }
                let len = u16::from_be_bytes(lb) as usize;
                let mut payload = vec![0u8; len];
                if cr.read_exact(&mut payload).await.is_err() {
                    break;
                }
                let _ = c_in_tx.try_send(payload);
            }
        }
    });

    let mut roots = rustls::RootCertStore::empty();
    roots.add(rustls::pki_types::CertificateDer::from(cert_der))?;
    let client_config = ClientConfig::with_root_certificates(Arc::new(roots))?;
    let remote_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 200, 0, 1)), 4433);
    let client_ep = Endpoint::new_with_abstract_socket(
        EndpointConfig::default(),
        None,
        Box::new(TestClientSocket {
            local_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 200, 0, 2)), 44330),
            remote_addr,
            out_tx: c_out_tx,
            in_rx: Mutex::new(c_in_rx),
        }),
        Arc::new(TokioRuntime),
    )?;

    let conn = client_ep
        .connect_with(client_config, remote_addr, "localhost")?
        .await?;
    let (mut cs, mut cr_s) = conn.open_bi().await?;
    let reg = bincode::serialize(&ControlMessage::RegisterV2 {
        protocol_version: PROTOCOL_VERSION,
        info: ClientInfo {
            id: Uuid::new_v4(),
            hostname: "global-macbook".to_string(),
            os: "macos".to_string(),
        },
        token: None,
    })?;
    cs.write_all(&reg).await?;
    cs.finish()?;

    let reply_buf = cr_s.read_to_end(4096).await?;
    let reply: ControlMessage = bincode::deserialize(&reply_buf)?;
    assert!(matches!(
        reply,
        ControlMessage::Registered {
            assigned_session: 42
        }
    ));

    conn.close(0u32.into(), b"done");
    srv_task.await?;
    Ok(())
}
