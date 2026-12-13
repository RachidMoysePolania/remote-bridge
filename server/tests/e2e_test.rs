use anyhow::Result;
use dashmap::DashMap;
use dav_server::{fakels::FakeLs, localfs::LocalFs, DavHandler};
use hyper::service::service_fn;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
};
use protocol::{
    AudioPacket, CameraPacket, ClientInfo, ClientStreamRequest, ClipboardMessage, ControlMessage,
    DirtyTile, FileDownloadMeta, FileEntry, FileListResponse, FileUploadAck, InputEvent, MouseBtn,
    PowerCommand, SpecialKey, StreamRequest, SystemTelemetry, TerminalInput, TerminalOutput,
    VideoFrame, PROTOCOL_VERSION,
};
use quinn::{ClientConfig, Connection, Endpoint, ServerConfig};
use std::{convert::Infallible, net::SocketAddr, sync::Arc, time::Duration};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use uuid::Uuid;

struct TestClientSession {
    _info: ClientInfo,
    conn: Connection,
    socks_addr: SocketAddr,
    webdav_addr: SocketAddr,
}

type TestRegistry = Arc<DashMap<Uuid, TestClientSession>>;

async fn spawn_test_server() -> Result<(SocketAddr, TestRegistry)> {
    let _ = rustls::crypto::ring::default_provider().install_default();

    let cert_der = protocol::SERVER_CERT_DER.to_vec();
    let key_der = include_bytes!("../certs/key.der").to_vec();
    let priv_key = rustls::pki_types::PrivatePkcs8KeyDer::from(key_der);

    let server_config = ServerConfig::with_single_cert(
        vec![rustls::pki_types::CertificateDer::from(cert_der)],
        priv_key.into(),
    )?;

    let endpoint = Endpoint::server(server_config, "127.0.0.1:0".parse()?)?;
    let server_addr = endpoint.local_addr()?;
    let registry: TestRegistry = Arc::new(DashMap::new());
    let reg_clone = registry.clone();

    tokio::spawn(async move {
        while let Some(incoming) = endpoint.accept().await {
            let reg = reg_clone.clone();
            tokio::spawn(async move {
                if let Ok(conn) = incoming.await {
                    let _ = run_server_session(conn, reg).await;
                }
            });
        }
    });

    Ok((server_addr, registry))
}

const TEST_TOKEN: &str = "RB-TEST-1234-ABCD";

async fn run_server_session(conn: Connection, registry: TestRegistry) -> Result<()> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let buf = recv.read_to_end(4096).await?;
    let msg: ControlMessage = bincode::deserialize(&buf)?;

    let (client_info, client_ver, tok) = match msg {
        ControlMessage::RegisterV2 {
            protocol_version,
            info,
            token,
        } => (info, protocol_version, token),
        ControlMessage::Register(info) => (info, 1, None),
        ControlMessage::RegisterWithToken { info, token } => (info, 1, token),
        _ => anyhow::bail!("Primer mensaje inválido"),
    };

    if client_ver != PROTOCOL_VERSION || tok.as_deref() != Some(TEST_TOKEN) {
        let rej = bincode::serialize(&ControlMessage::Rejected {
            reason: "version mismatch or invalid token".to_string(),
        })?;
        send.write_all(&rej).await?;
        send.finish()?;
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        return Ok(());
    }

    let client_id = client_info.id;
    let ack = bincode::serialize(&ControlMessage::Registered {
        assigned_session: 1,
    })?;
    send.write_all(&ack).await?;
    send.finish()?;

    let socks_listener = TcpListener::bind("127.0.0.1:0").await?;
    let webdav_listener = TcpListener::bind("127.0.0.1:0").await?;
    let socks_addr = socks_listener.local_addr()?;
    let webdav_addr = webdav_listener.local_addr()?;

    registry.insert(
        client_id,
        TestClientSession {
            _info: client_info,
            conn: conn.clone(),
            socks_addr,
            webdav_addr,
        },
    );

    let conn_socks = conn.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = socks_listener.accept().await {
            let c = conn_socks.clone();
            tokio::spawn(async move {
                let mut head = [0u8; 3];
                let _ = socket.read_exact(&mut head).await;
                let _ = socket.write_all(&[0x05, 0x00]).await;

                let mut req = [0u8; 4];
                let _ = socket.read_exact(&mut req).await;
                let mut ip = [0u8; 4];
                let _ = socket.read_exact(&mut ip).await;
                let host = std::net::Ipv4Addr::from(ip).to_string();
                let mut port_b = [0u8; 2];
                let _ = socket.read_exact(&mut port_b).await;
                let port = u16::from_be_bytes(port_b);

                if let Ok((mut s, mut r)) = c.open_bi().await {
                    let encoded =
                        bincode::serialize(&StreamRequest::SocksConnect { host, port }).unwrap();
                    let _ = s.write_all(&(encoded.len() as u32).to_be_bytes()).await;
                    let _ = s.write_all(&encoded).await;

                    let mut st = [0u8; 1];
                    if r.read_exact(&mut st).await.is_ok() && st[0] == 0x00 {
                        let _ = socket
                            .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                            .await;
                        let mut q = tokio::io::join(r, s);
                        let _ = tokio::io::copy_bidirectional(&mut socket, &mut q).await;
                    }
                }
            });
        }
    });

    let conn_dav = conn.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = webdav_listener.accept().await {
            let c = conn_dav.clone();
            tokio::spawn(async move {
                if let Ok((mut s, r)) = c.open_bi().await {
                    let encoded = bincode::serialize(&StreamRequest::FileSystem).unwrap();
                    let _ = s.write_all(&(encoded.len() as u32).to_be_bytes()).await;
                    let _ = s.write_all(&encoded).await;
                    let mut q = tokio::io::join(r, s);
                    let _ = tokio::io::copy_bidirectional(&mut socket, &mut q).await;
                }
            });
        }
    });

    let _ = conn.closed().await;
    registry.remove(&client_id);
    Ok(())
}

async fn spawn_test_client(
    server_addr: SocketAddr,
    hostname: &str,
    workspace_dir: &std::path::Path,
) -> Result<(
    Uuid,
    mpsc::UnboundedReceiver<InputEvent>,
    mpsc::UnboundedReceiver<CameraPacket>,
    mpsc::UnboundedReceiver<AudioPacket>,
)> {
    let dav_listener = TcpListener::bind("127.0.0.1:0").await?;
    let dav_addr = dav_listener.local_addr()?;
    let dav_handler = DavHandler::builder()
        .filesystem(LocalFs::new(
            workspace_dir.to_path_buf(),
            false,
            false,
            false,
        ))
        .locksystem(FakeLs::new())
        .build_handler();

    tokio::spawn(async move {
        while let Ok((stream, _)) = dav_listener.accept().await {
            let io = TokioIo::new(stream);
            let dav = dav_handler.clone();
            tokio::spawn(async move {
                let svc = service_fn(move |req| {
                    let d = dav.clone();
                    async move { Ok::<_, Infallible>(d.handle(req).await) }
                });
                let _ = Builder::new(TokioExecutor::new())
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    let mut roots = rustls::RootCertStore::empty();
    roots.add(rustls::pki_types::CertificateDer::from(
        protocol::SERVER_CERT_DER.to_vec(),
    ))?;
    let client_config = ClientConfig::with_root_certificates(Arc::new(roots))?;
    let mut endpoint = Endpoint::client("127.0.0.1:0".parse()?)?;
    endpoint.set_default_client_config(client_config);

    let conn = endpoint.connect(server_addr, "localhost")?.await?;
    let client_id = Uuid::new_v4();

    let (mut send, mut recv) = conn.open_bi().await?;
    let reg_msg = bincode::serialize(&ControlMessage::RegisterV2 {
        protocol_version: PROTOCOL_VERSION,
        info: ClientInfo {
            id: client_id,
            hostname: hostname.to_string(),
            os: "macos".to_string(),
        },
        token: Some(TEST_TOKEN.to_string()),
    })?;
    send.write_all(&reg_msg).await?;
    send.finish()?;
    let reg_reply = recv.read_to_end(4096).await?;
    let reg_ack: ControlMessage = bincode::deserialize(&reg_reply)?;
    assert!(matches!(reg_ack, ControlMessage::Registered { .. }));

    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let (cam_tx, cam_rx) = mpsc::unbounded_channel();
    let (mic_tx, mic_rx) = mpsc::unbounded_channel();
    let root_dir = workspace_dir.to_path_buf();

    let conn_bi = conn.clone();
    tokio::spawn(async move {
        while let Ok((mut s, mut r)) = conn_bi.accept_bi().await {
            let in_tx = input_tx.clone();
            let dir = root_dir.clone();
            let c_outer = conn_bi.clone();
            tokio::spawn(async move {
                let mut len_b = [0u8; 4];
                r.read_exact(&mut len_b).await.unwrap();
                let mut h_buf = vec![0u8; u32::from_be_bytes(len_b) as usize];
                r.read_exact(&mut h_buf).await.unwrap();
                let req: StreamRequest = bincode::deserialize(&h_buf).unwrap();

                match req {
                    StreamRequest::SocksConnect { host, port } => {
                        if let Ok(mut tcp) = TcpStream::connect(format!("{}:{}", host, port)).await
                        {
                            let _ = s.write_all(&[0x00]).await;
                            let mut q = tokio::io::join(r, s);
                            let _ = tokio::io::copy_bidirectional(&mut q, &mut tcp).await;
                        }
                    }
                    StreamRequest::FileSystem => {
                        let mut dav_tcp = TcpStream::connect(dav_addr).await.unwrap();
                        let mut q = tokio::io::join(r, s);
                        let _ = tokio::io::copy_bidirectional(&mut q, &mut dav_tcp).await;
                    }
                    StreamRequest::RemoteDesktop => {
                        let fake_frame = VideoFrame {
                            width: 800,
                            height: 600,
                            monitor_index: 0,
                            monitor_count: 2,
                            jpeg_data: vec![0xFF, 0xD8, 0xFF, 0xD9],
                            tiles: vec![DirtyTile {
                                x: 0,
                                y: 0,
                                width: 128,
                                height: 128,
                                jpeg_data: vec![0xFF, 0xD8, 0xFF, 0xD9],
                            }],
                        };
                        let enc = bincode::serialize(&fake_frame).unwrap();
                        let _ = s.write_all(&(enc.len() as u32).to_be_bytes()).await;
                        let _ = s.write_all(&enc).await;

                        loop {
                            let mut l = [0u8; 4];
                            if r.read_exact(&mut l).await.is_err() {
                                break;
                            }
                            let mut b = vec![0u8; u32::from_be_bytes(l) as usize];
                            if r.read_exact(&mut b).await.is_err() {
                                break;
                            }
                            if let Ok(ev) = bincode::deserialize::<InputEvent>(&b) {
                                let _ = in_tx.send(ev);
                            }
                        }
                    }
                    StreamRequest::FileList { rel_path } => {
                        let resp = FileListResponse::Ok {
                            rel_path,
                            entries: vec![FileEntry {
                                name: "proyecto.rs".to_string(),
                                is_dir: false,
                                size: 32,
                                modified_secs: 1,
                            }],
                        };
                        let enc = bincode::serialize(&resp).unwrap();
                        let _ = s.write_all(&(enc.len() as u32).to_be_bytes()).await;
                        let _ = s.write_all(&enc).await;
                        let _ = s.finish();
                    }
                    StreamRequest::FileDownload { rel_path } => {
                        let bytes = tokio::fs::read(dir.join(&rel_path)).await.unwrap();
                        let meta = bincode::serialize(&FileDownloadMeta::Ok {
                            filename: rel_path,
                            size: bytes.len() as u64,
                        })
                        .unwrap();
                        let _ = s.write_all(&(meta.len() as u32).to_be_bytes()).await;
                        let _ = s.write_all(&meta).await;
                        let _ = s.write_all(&bytes).await;
                        let _ = s.finish();
                    }
                    StreamRequest::ReversePortForward { tunnel_id, .. } => {
                        let rev_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                        let bound = rev_listener.local_addr().unwrap().port();
                        let mut rep = [0u8; 3];
                        rep[0] = 0x00;
                        rep[1..3].copy_from_slice(&bound.to_be_bytes());
                        let _ = s.write_all(&rep).await;
                        if let Ok((mut tcp, _)) = rev_listener.accept().await {
                            let (mut cs, cr) = c_outer.open_bi().await.unwrap();
                            let chdr = bincode::serialize(&ClientStreamRequest::ReverseConnect {
                                tunnel_id,
                            })
                            .unwrap();
                            let _ = cs.write_all(&(chdr.len() as u32).to_be_bytes()).await;
                            let _ = cs.write_all(&chdr).await;
                            let mut q = tokio::io::join(cr, cs);
                            let _ = tokio::io::copy_bidirectional(&mut tcp, &mut q).await;
                        }
                    }
                    StreamRequest::RemoteAudio => {
                        let pkt = bincode::serialize(&AudioPacket {
                            sample_rate: 48000,
                            samples: vec![0.1, -0.1, 0.2],
                        })
                        .unwrap();
                        let _ = s.write_all(&(pkt.len() as u32).to_be_bytes()).await;
                        let _ = s.write_all(&pkt).await;
                        let _ = s.finish();
                    }
                    StreamRequest::Terminal => {
                        let ready = bincode::serialize(&TerminalOutput::Ready {
                            shell: "test-sh".to_string(),
                            cwd: "/workspace".to_string(),
                        })
                        .unwrap();
                        let _ = s.write_all(&(ready.len() as u32).to_be_bytes()).await;
                        let _ = s.write_all(&ready).await;

                        let mut l = [0u8; 4];
                        if r.read_exact(&mut l).await.is_ok() {
                            let mut b = vec![0u8; u32::from_be_bytes(l) as usize];
                            if r.read_exact(&mut b).await.is_ok() {
                                if let Ok(TerminalInput::Command(cmd)) = bincode::deserialize(&b) {
                                    let out = bincode::serialize(&TerminalOutput::Stdout(format!(
                                        "EXEC:{}\n",
                                        cmd
                                    )))
                                    .unwrap();
                                    let _ = s.write_all(&(out.len() as u32).to_be_bytes()).await;
                                    let _ = s.write_all(&out).await;
                                }
                            }
                        }
                    }
                    StreamRequest::FileUpload { filename, size } => {
                        let mut data = vec![0u8; size as usize];
                        r.read_exact(&mut data).await.unwrap();
                        let dest = dir.join(&filename);
                        tokio::fs::write(&dest, &data).await.unwrap();
                        let ack = bincode::serialize(&FileUploadAck::Ok {
                            saved_path: dest.display().to_string(),
                            bytes: size,
                        })
                        .unwrap();
                        let _ = s.write_all(&(ack.len() as u32).to_be_bytes()).await;
                        let _ = s.write_all(&ack).await;
                        let _ = s.finish();
                    }
                    StreamRequest::ClipboardSync => {
                        let mut l = [0u8; 4];
                        if r.read_exact(&mut l).await.is_ok() {
                            let mut b = vec![0u8; u32::from_be_bytes(l) as usize];
                            if r.read_exact(&mut b).await.is_ok() {
                                if let Ok(ClipboardMessage::Text(text)) = bincode::deserialize(&b) {
                                    let reply = bincode::serialize(&ClipboardMessage::Text(
                                        format!("ECHO:{}", text),
                                    ))
                                    .unwrap();
                                    let _ = s.write_all(&(reply.len() as u32).to_be_bytes()).await;
                                    let _ = s.write_all(&reply).await;
                                }
                            }
                        }
                    }
                    StreamRequest::Telemetry => {
                        let tel = bincode::serialize(&SystemTelemetry {
                            cpu_percent: 23.5,
                            mem_used_mb: 8192,
                            mem_total_mb: 16384,
                            disk_free_gb: 120,
                            disk_total_gb: 500,
                            battery_percent: Some(88),
                            charging: Some(true),
                        })
                        .unwrap();
                        let _ = s.write_all(&(tel.len() as u32).to_be_bytes()).await;
                        let _ = s.write_all(&tel).await;
                        let _ = s.finish();
                    }
                    StreamRequest::PowerAction(PowerCommand::WakeDisplay) => {
                        let _ = s.finish();
                    }
                    _ => {}
                }
            });
        }
    });

    let conn_uni = conn.clone();
    tokio::spawn(async move {
        while let Ok(mut r) = conn_uni.accept_uni().await {
            let c_tx = cam_tx.clone();
            let m_tx = mic_tx.clone();
            tokio::spawn(async move {
                let mut len_b = [0u8; 4];
                r.read_exact(&mut len_b).await.unwrap();
                let mut h_buf = vec![0u8; u32::from_be_bytes(len_b) as usize];
                r.read_exact(&mut h_buf).await.unwrap();
                let req: StreamRequest = bincode::deserialize(&h_buf).unwrap();

                let mut pkt_len = [0u8; 4];
                r.read_exact(&mut pkt_len).await.unwrap();
                let mut pkt_buf = vec![0u8; u32::from_be_bytes(pkt_len) as usize];
                r.read_exact(&mut pkt_buf).await.unwrap();

                match req {
                    StreamRequest::VirtualCamera => {
                        let pkt: CameraPacket = bincode::deserialize(&pkt_buf).unwrap();
                        let _ = c_tx.send(pkt);
                    }
                    StreamRequest::VirtualMicrophone => {
                        let pkt: AudioPacket = bincode::deserialize(&pkt_buf).unwrap();
                        let _ = m_tx.send(pkt);
                    }
                    _ => {}
                }
            });
        }
    });

    Ok((client_id, input_rx, cam_rx, mic_rx))
}

#[tokio::test]
async fn test_e2e_full_platform_workflow() -> Result<()> {
    let (server_addr, registry) = spawn_test_server().await?;

    let temp_dir_1 = TempDir::new()?;
    let temp_dir_2 = TempDir::new()?;
    std::fs::write(
        temp_dir_1.path().join("proyecto.rs"),
        "fn main() { println!(\"Hola\"); }",
    )?;

    let (client1_id, mut input_rx, mut cam_rx, mut mic_rx) =
        spawn_test_client(server_addr, "macbook-pro", temp_dir_1.path()).await?;
    let (client2_id, _, _, _) =
        spawn_test_client(server_addr, "mac-mini", temp_dir_2.path()).await?;

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(registry.len(), 2);
    assert!(registry.contains_key(&client1_id));
    assert!(registry.contains_key(&client2_id));

    let session1 = registry.get(&client1_id).unwrap();
    let socks_addr = session1.socks_addr;
    let webdav_addr = session1.webdav_addr;
    let conn1 = session1.conn.clone();
    drop(session1);

    // 1. Test SOCKS5
    let intranet_listener = TcpListener::bind("127.0.0.1:0").await?;
    let intranet_port = intranet_listener.local_addr()?.port();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = intranet_listener.accept().await {
            let mut buf = [0u8; 64];
            let n = s.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"PING_INTRANET");
            let _ = s.write_all(b"PONG_DESDE_VPN_CLIENTE").await;
        }
    });

    let mut proxy_client = TcpStream::connect(socks_addr).await?;
    proxy_client.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut auth_resp = [0u8; 2];
    proxy_client.read_exact(&mut auth_resp).await?;
    assert_eq!(auth_resp, [0x05, 0x00]);

    let mut req = vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1];
    req.extend_from_slice(&intranet_port.to_be_bytes());
    proxy_client.write_all(&req).await?;

    let mut conn_resp = [0u8; 10];
    proxy_client.read_exact(&mut conn_resp).await?;
    assert_eq!(conn_resp[1], 0x00);

    proxy_client.write_all(b"PING_INTRANET").await?;
    let mut reply = vec![0u8; 22];
    proxy_client.read_exact(&mut reply).await?;
    assert_eq!(&reply, b"PONG_DESDE_VPN_CLIENTE");

    // 2. Test WebDAV
    let mut dav_tcp = TcpStream::connect(webdav_addr).await?;
    let http_get = format!(
        "GET /proyecto.rs HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        webdav_addr
    );
    dav_tcp.write_all(http_get.as_bytes()).await?;
    let mut http_resp = String::new();
    dav_tcp.read_to_string(&mut http_resp).await?;
    assert!(http_resp.contains("200 OK") && http_resp.contains("fn main()"));

    // 3. Test Escritorio Remoto + Teclas Especiales
    let (mut rdp_send, mut rdp_recv) = conn1.open_bi().await?;
    let hdr = bincode::serialize(&StreamRequest::RemoteDesktop)?;
    rdp_send
        .write_all(&(hdr.len() as u32).to_be_bytes())
        .await?;
    rdp_send.write_all(&hdr).await?;

    let mut f_len = [0u8; 4];
    rdp_recv.read_exact(&mut f_len).await?;
    let mut f_buf = vec![0u8; u32::from_be_bytes(f_len) as usize];
    rdp_recv.read_exact(&mut f_buf).await?;
    let frame: VideoFrame = bincode::deserialize(&f_buf)?;
    assert_eq!((frame.width, frame.height), (800, 600));

    let events_to_send = vec![
        InputEvent::MouseDown {
            button: MouseBtn::Left,
        },
        InputEvent::SpecialKeyPress {
            key: SpecialKey::Backspace,
        },
        InputEvent::SpecialKeyPress {
            key: SpecialKey::Return,
        },
        InputEvent::SpecialKeyPress {
            key: SpecialKey::Up,
        },
    ];
    for ev in events_to_send {
        let enc = bincode::serialize(&ev)?;
        rdp_send
            .write_all(&(enc.len() as u32).to_be_bytes())
            .await?;
        rdp_send.write_all(&enc).await?;
    }

    assert!(matches!(
        input_rx.recv().await,
        Some(InputEvent::MouseDown { .. })
    ));
    assert!(matches!(
        input_rx.recv().await,
        Some(InputEvent::SpecialKeyPress {
            key: SpecialKey::Backspace
        })
    ));
    assert!(matches!(
        input_rx.recv().await,
        Some(InputEvent::SpecialKeyPress {
            key: SpecialKey::Return
        })
    ));
    assert!(matches!(
        input_rx.recv().await,
        Some(InputEvent::SpecialKeyPress {
            key: SpecialKey::Up
        })
    ));

    // 4. Test Cámara y Micrófono
    let mut cam_send = conn1.open_uni().await?;
    let cam_hdr = bincode::serialize(&StreamRequest::VirtualCamera)?;
    cam_send
        .write_all(&(cam_hdr.len() as u32).to_be_bytes())
        .await?;
    cam_send.write_all(&cam_hdr).await?;

    let cam_pkt = bincode::serialize(&CameraPacket {
        width: 640,
        height: 480,
        jpeg_data: vec![0xFF, 0xD8, 0xFF, 0xD9],
    })?;
    cam_send
        .write_all(&(cam_pkt.len() as u32).to_be_bytes())
        .await?;
    cam_send.write_all(&cam_pkt).await?;

    let received_cam = cam_rx.recv().await.unwrap();
    assert_eq!(received_cam.width, 640);

    let mut mic_send = conn1.open_uni().await?;
    let mic_hdr = bincode::serialize(&StreamRequest::VirtualMicrophone)?;
    mic_send
        .write_all(&(mic_hdr.len() as u32).to_be_bytes())
        .await?;
    mic_send.write_all(&mic_hdr).await?;

    let mic_pkt = bincode::serialize(&AudioPacket {
        sample_rate: 48000,
        samples: vec![0.25, -0.25, 0.5],
    })?;
    mic_send
        .write_all(&(mic_pkt.len() as u32).to_be_bytes())
        .await?;
    mic_send.write_all(&mic_pkt).await?;

    let received_mic = mic_rx.recv().await.unwrap();
    assert_eq!(received_mic.samples, vec![0.25, -0.25, 0.5]);

    // 5. Test Terminal Remota
    let (mut term_send, mut term_recv) = conn1.open_bi().await?;
    let term_hdr = bincode::serialize(&StreamRequest::Terminal)?;
    term_send
        .write_all(&(term_hdr.len() as u32).to_be_bytes())
        .await?;
    term_send.write_all(&term_hdr).await?;

    let mut t_len = [0u8; 4];
    term_recv.read_exact(&mut t_len).await?;
    let mut t_buf = vec![0u8; u32::from_be_bytes(t_len) as usize];
    term_recv.read_exact(&mut t_buf).await?;
    let ready_msg: TerminalOutput = bincode::deserialize(&t_buf)?;
    assert!(matches!(ready_msg, TerminalOutput::Ready { .. }));

    let cmd_pkt = bincode::serialize(&TerminalInput::Command("whoami".to_string()))?;
    term_send
        .write_all(&(cmd_pkt.len() as u32).to_be_bytes())
        .await?;
    term_send.write_all(&cmd_pkt).await?;

    term_recv.read_exact(&mut t_len).await?;
    let mut out_buf = vec![0u8; u32::from_be_bytes(t_len) as usize];
    term_recv.read_exact(&mut out_buf).await?;
    let out_msg: TerminalOutput = bincode::deserialize(&out_buf)?;
    assert!(matches!(out_msg, TerminalOutput::Stdout(s) if s == "EXEC:whoami\n"));

    // 6. Test Subida Directa de Archivo por QUIC
    let payload = b"contenido binario grande via QUIC directo 1234567890";
    let (mut up_send, mut up_recv) = conn1.open_bi().await?;
    let up_hdr = bincode::serialize(&StreamRequest::FileUpload {
        filename: "subido.txt".to_string(),
        size: payload.len() as u64,
    })?;
    up_send.write_all(&(up_hdr.len() as u32).to_be_bytes()).await?;
    up_send.write_all(&up_hdr).await?;
    up_send.write_all(payload).await?;
    up_send.finish()?;

    let mut ack_len = [0u8; 4];
    up_recv.read_exact(&mut ack_len).await?;
    let mut ack_buf = vec![0u8; u32::from_be_bytes(ack_len) as usize];
    up_recv.read_exact(&mut ack_buf).await?;
    let ack: FileUploadAck = bincode::deserialize(&ack_buf)?;
    assert!(matches!(ack, FileUploadAck::Ok { bytes, .. } if bytes == payload.len() as u64));
    assert_eq!(std::fs::read(temp_dir_1.path().join("subido.txt"))?, payload);

    // 7. Test Portapapeles Bidireccional
    let (mut clip_send, mut clip_recv) = conn1.open_bi().await?;
    let clip_hdr = bincode::serialize(&StreamRequest::ClipboardSync)?;
    clip_send.write_all(&(clip_hdr.len() as u32).to_be_bytes()).await?;
    clip_send.write_all(&clip_hdr).await?;
    let clip_pkt = bincode::serialize(&ClipboardMessage::Text("hola-clip".to_string()))?;
    clip_send.write_all(&(clip_pkt.len() as u32).to_be_bytes()).await?;
    clip_send.write_all(&clip_pkt).await?;

    let mut c_len = [0u8; 4];
    clip_recv.read_exact(&mut c_len).await?;
    let mut c_buf = vec![0u8; u32::from_be_bytes(c_len) as usize];
    clip_recv.read_exact(&mut c_buf).await?;
    let clip_msg: ClipboardMessage = bincode::deserialize(&c_buf)?;
    assert!(matches!(clip_msg, ClipboardMessage::Text(t) if t == "ECHO:hola-clip"));

    // 8. Test Telemetría del Cliente
    let (mut tel_send, mut tel_recv) = conn1.open_bi().await?;
    let tel_hdr = bincode::serialize(&StreamRequest::Telemetry)?;
    tel_send.write_all(&(tel_hdr.len() as u32).to_be_bytes()).await?;
    tel_send.write_all(&tel_hdr).await?;

    let mut tel_len = [0u8; 4];
    tel_recv.read_exact(&mut tel_len).await?;
    let mut tel_buf = vec![0u8; u32::from_be_bytes(tel_len) as usize];
    tel_recv.read_exact(&mut tel_buf).await?;
    let tel: SystemTelemetry = bincode::deserialize(&tel_buf)?;
    assert_eq!(tel.mem_total_mb, 16384);
    assert_eq!(tel.battery_percent, Some(88));

    // 9. Test Acción de Energía Remota
    let (mut pwr_send, _pwr_recv) = conn1.open_bi().await?;
    let pwr_hdr = bincode::serialize(&StreamRequest::PowerAction(PowerCommand::WakeDisplay))?;
    pwr_send.write_all(&(pwr_hdr.len() as u32).to_be_bytes()).await?;
    pwr_send.write_all(&pwr_hdr).await?;
    pwr_send.finish()?;

    // 10. Test Rechazo de Token Inválido
    let mut roots = rustls::RootCertStore::empty();
    roots.add(rustls::pki_types::CertificateDer::from(
        protocol::SERVER_CERT_DER.to_vec(),
    ))?;
    let client_config = ClientConfig::with_root_certificates(Arc::new(roots))?;
    let mut bad_ep = Endpoint::client("127.0.0.1:0".parse()?)?;
    bad_ep.set_default_client_config(client_config);
    let bad_conn = bad_ep.connect(server_addr, "localhost")?.await?;
    let (mut bs, mut br) = bad_conn.open_bi().await?;
    let bad_reg = bincode::serialize(&ControlMessage::RegisterWithToken {
        info: ClientInfo {
            id: Uuid::new_v4(),
            hostname: "untrusted-host".to_string(),
            os: "linux".to_string(),
        },
        token: Some("WRONG-TOKEN".to_string()),
    })?;
    bs.write_all(&bad_reg).await?;
    bs.finish()?;
    let bad_reply_buf = br.read_to_end(4096).await?;
    let bad_reply: ControlMessage = bincode::deserialize(&bad_reply_buf)?;
    assert!(matches!(bad_reply, ControlMessage::Rejected { .. }));

    // 11. Test Explorador QUIC (FileList) y Descarga Directa (FileDownload)
    let (mut fl_s, mut fl_r) = conn1.open_bi().await?;
    let fl_hdr = bincode::serialize(&StreamRequest::FileList {
        rel_path: String::new(),
    })?;
    fl_s.write_all(&(fl_hdr.len() as u32).to_be_bytes()).await?;
    fl_s.write_all(&fl_hdr).await?;
    fl_s.finish()?;
    let mut fl_len = [0u8; 4];
    fl_r.read_exact(&mut fl_len).await?;
    let mut fl_buf = vec![0u8; u32::from_be_bytes(fl_len) as usize];
    fl_r.read_exact(&mut fl_buf).await?;
    let list_resp: FileListResponse = bincode::deserialize(&fl_buf)?;
    assert!(matches!(list_resp, FileListResponse::Ok { entries, .. } if entries.len() == 1));

    let (mut dl_s, mut dl_r) = conn1.open_bi().await?;
    let dl_hdr = bincode::serialize(&StreamRequest::FileDownload {
        rel_path: "subido.txt".to_string(),
    })?;
    dl_s.write_all(&(dl_hdr.len() as u32).to_be_bytes()).await?;
    dl_s.write_all(&dl_hdr).await?;
    dl_s.finish()?;
    let mut dm_len = [0u8; 4];
    dl_r.read_exact(&mut dm_len).await?;
    let mut dm_buf = vec![0u8; u32::from_be_bytes(dm_len) as usize];
    dl_r.read_exact(&mut dm_buf).await?;
    let dl_meta: FileDownloadMeta = bincode::deserialize(&dm_buf)?;
    let dl_size = match dl_meta {
        FileDownloadMeta::Ok { size, .. } => size,
        FileDownloadMeta::Err(e) => panic!("download err: {}", e),
    };
    let mut downloaded = vec![0u8; dl_size as usize];
    dl_r.read_exact(&mut downloaded).await?;
    assert_eq!(downloaded, payload);

    // 12. Test Reenvío Reverso (Servidor → Cliente)
    let (mut rf_s, mut rf_r) = conn1.open_bi().await?;
    let rf_hdr = bincode::serialize(&StreamRequest::ReversePortForward {
        tunnel_id: 77,
        remote_listen_port: 0,
    })?;
    rf_s.write_all(&(rf_hdr.len() as u32).to_be_bytes()).await?;
    rf_s.write_all(&rf_hdr).await?;
    let mut rf_rep = [0u8; 3];
    rf_r.read_exact(&mut rf_rep).await?;
    assert_eq!(rf_rep[0], 0x00);
    let client_bound_port = u16::from_be_bytes([rf_rep[1], rf_rep[2]]);

    let rev_server_conn = conn1.clone();
    let rev_srv_task = tokio::spawn(async move {
        let (mut s, mut r) = rev_server_conn.accept_bi().await.unwrap();
        let mut l = [0u8; 4];
        r.read_exact(&mut l).await.unwrap();
        let mut hb = vec![0u8; u32::from_be_bytes(l) as usize];
        r.read_exact(&mut hb).await.unwrap();
        assert!(matches!(
            bincode::deserialize::<ClientStreamRequest>(&hb).unwrap(),
            ClientStreamRequest::ReverseConnect { tunnel_id: 77 }
        ));
        let mut msg = [0u8; 11];
        r.read_exact(&mut msg).await.unwrap();
        assert_eq!(&msg, b"HELLO_LOCAL");
        s.write_all(b"FROM_SERVER").await.unwrap();
        let _ = s.finish();
    });

    let mut rev_client_tcp = TcpStream::connect(("127.0.0.1", client_bound_port)).await?;
    rev_client_tcp.write_all(b"HELLO_LOCAL").await?;
    let mut rev_resp = [0u8; 11];
    rev_client_tcp.read_exact(&mut rev_resp).await?;
    assert_eq!(&rev_resp, b"FROM_SERVER");
    rev_srv_task.await?;

    // 13. Test Audio Remoto (Cliente → Servidor)
    let (mut ra_s, mut ra_r) = conn1.open_bi().await?;
    let ra_hdr = bincode::serialize(&StreamRequest::RemoteAudio)?;
    ra_s.write_all(&(ra_hdr.len() as u32).to_be_bytes()).await?;
    ra_s.write_all(&ra_hdr).await?;
    let mut ra_len = [0u8; 4];
    ra_r.read_exact(&mut ra_len).await?;
    let mut ra_buf = vec![0u8; u32::from_be_bytes(ra_len) as usize];
    ra_r.read_exact(&mut ra_buf).await?;
    let ra_pkt: AudioPacket = bincode::deserialize(&ra_buf)?;
    assert_eq!(ra_pkt.sample_rate, 48000);
    assert_eq!(ra_pkt.samples, vec![0.1, -0.1, 0.2]);

    Ok(())
}
