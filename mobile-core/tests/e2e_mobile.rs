use mobile_core::engine::{MobileBridgeEngine, MobileRemoteInput};
use protocol::{
    ClipboardMessage, ControlMessage, ControllerRequest, ControllerResponse, FileDownloadMeta,
    FileEntry, FileListResponse, FileUploadAck, InputEvent, MouseBtn, PowerCommand,
    RemoteClientSummary, StreamRequest, SystemTelemetry, TerminalInput, TerminalOutput, VideoFrame,
    PROTOCOL_VERSION,
};
use quinn::{Endpoint, ServerConfig};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use uuid::Uuid;

fn make_test_server_endpoint() -> (Endpoint, SocketAddr, String) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert_der = CertificateDer::from(cert.cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(cert.key_pair.serialize_der()));
    let fp = protocol::cert_fingerprint_sha256(cert_der.as_ref());

    let tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .unwrap();
    let server_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
    let server_cfg = ServerConfig::with_crypto(Arc::new(server_crypto));

    let ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = ep.local_addr().unwrap();
    (ep, addr, fp)
}

#[test]
fn mobile_client_and_controller_e2e_roundtrip() {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    let (ep, addr, fp) = rt.block_on(async { make_test_server_endpoint() });
    let dummy_pc_id = Uuid::new_v4();
    let expected_token = "secret-mobile-token".to_string();

    // Prepare temp workspace for mobile-core
    let tmp = std::env::temp_dir().join(format!("rb_mobile_e2e_{}", Uuid::new_v4()));
    let data_dir = tmp.join("data");
    let shared_dir = tmp.join("shared");
    std::fs::create_dir_all(&shared_dir).unwrap();
    std::fs::write(shared_dir.join("phone_note.txt"), b"hello-from-phone").unwrap();

    // Spawn mock Remote Bridge Server handling BOTH Mobile Client & Mobile Controller connections
    let srv_token = expected_token.clone();
    let server_task = rt.spawn(async move {
        let mut client_checked = false;
        let mut controller_checked = false;

        for _ in 0..2 {
            let Some(inc) = ep.accept().await else { break };
            let conn = inc.await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let mb = recv.read_to_end(4096).await.unwrap();
            let msg: ControlMessage = bincode::deserialize(&mb).unwrap();

            match msg {
                ControlMessage::RegisterV2 { protocol_version, info, token } => {
                    assert_eq!(protocol_version, PROTOCOL_VERSION);
                    assert_eq!(info.os, "android");
                    assert_eq!(token.as_deref(), Some(srv_token.as_str()));
                    let ok = bincode::serialize(&ControlMessage::Registered { assigned_session: 1 }).unwrap();
                    send.write_all(&ok).await.unwrap();
                    send.finish().unwrap();

                    // 1) Request Telemetry from phone
                    {
                        let (mut s, mut r) = conn.open_bi().await.unwrap();
                        let req = bincode::serialize(&StreamRequest::Telemetry).unwrap();
                        s.write_all(&(req.len() as u32).to_be_bytes()).await.unwrap();
                        s.write_all(&req).await.unwrap();
                        s.finish().unwrap();
                        let mut l = [0u8; 4];
                        r.read_exact(&mut l).await.unwrap();
                        let mut b = vec![0u8; u32::from_be_bytes(l) as usize];
                        r.read_exact(&mut b).await.unwrap();
                        let tel: SystemTelemetry = bincode::deserialize(&b).unwrap();
                        assert_eq!(tel.battery_percent, Some(87));
                        assert_eq!(tel.charging, Some(true));
                    }

                    // 2) Request FileList from phone shared folder
                    {
                        let (mut s, mut r) = conn.open_bi().await.unwrap();
                        let req = bincode::serialize(&StreamRequest::FileList {
                            rel_path: String::new(),
                        })
                        .unwrap();
                        s.write_all(&(req.len() as u32).to_be_bytes()).await.unwrap();
                        s.write_all(&req).await.unwrap();
                        s.finish().unwrap();
                        let mut l = [0u8; 4];
                        r.read_exact(&mut l).await.unwrap();
                        let mut b = vec![0u8; u32::from_be_bytes(l) as usize];
                        r.read_exact(&mut b).await.unwrap();
                        match bincode::deserialize::<FileListResponse>(&b).unwrap() {
                            FileListResponse::Ok { entries, .. } => {
                                assert!(entries.iter().any(|e| e.name == "phone_note.txt"));
                            }
                            other => panic!("unexpected FileListResponse: {:?}", other),
                        }
                    }

                    // 3) Request FileDownload from phone
                    {
                        let (mut s, mut r) = conn.open_bi().await.unwrap();
                        let req = bincode::serialize(&StreamRequest::FileDownload {
                            rel_path: "phone_note.txt".to_string(),
                        })
                        .unwrap();
                        s.write_all(&(req.len() as u32).to_be_bytes()).await.unwrap();
                        s.write_all(&req).await.unwrap();
                        s.finish().unwrap();
                        let mut l = [0u8; 4];
                        r.read_exact(&mut l).await.unwrap();
                        let mut b = vec![0u8; u32::from_be_bytes(l) as usize];
                        r.read_exact(&mut b).await.unwrap();
                        match bincode::deserialize::<FileDownloadMeta>(&b).unwrap() {
                            FileDownloadMeta::Ok { size, .. } => assert_eq!(size, 16),
                            other => panic!("unexpected download meta: {:?}", other),
                        }
                        let data = r.read_to_end(1024).await.unwrap();
                        assert_eq!(&data, b"hello-from-phone");
                    }

                    // 4) Push clipboard to phone
                    {
                        let (mut s, _r) = conn.open_bi().await.unwrap();
                        let req = bincode::serialize(&StreamRequest::ClipboardSync).unwrap();
                        s.write_all(&(req.len() as u32).to_be_bytes()).await.unwrap();
                        s.write_all(&req).await.unwrap();
                        let cb = bincode::serialize(&ClipboardMessage::Text("from-pc".into())).unwrap();
                        s.write_all(&(cb.len() as u32).to_be_bytes()).await.unwrap();
                        s.write_all(&cb).await.unwrap();
                        let _ = s.finish();
                        let _ = s.stopped().await;
                    }

                    // 5) Server opens Remote Desktop to the phone & sends mouse + text input
                    {
                        let (mut s, mut r) = conn.open_bi().await.unwrap();
                        let req = bincode::serialize(&StreamRequest::RemoteDesktop).unwrap();
                        s.write_all(&(req.len() as u32).to_be_bytes()).await.unwrap();
                        s.write_all(&req).await.unwrap();

                        // Read the phone's pushed screen frame
                        let mut fl = [0u8; 4];
                        r.read_exact(&mut fl).await.unwrap();
                        let mut fb = vec![0u8; u32::from_be_bytes(fl) as usize];
                        r.read_exact(&mut fb).await.unwrap();
                        let vf: VideoFrame = bincode::deserialize(&fb).unwrap();
                        assert_eq!(vf.width, 540);
                        assert_eq!(vf.height, 960);
                        assert_eq!(vf.jpeg_data, vec![0xFF, 0xD8, 0xAA, 0xBB, 0xFF, 0xD9]);

                        // Send remote click + text input from Server -> Phone
                        for ev in [
                            InputEvent::MouseMove {
                                x_norm: 0.4,
                                y_norm: 0.7,
                            },
                            InputEvent::MouseDown {
                                button: MouseBtn::Left,
                            },
                            InputEvent::PasteText {
                                text: "hola-mobile".into(),
                            },
                        ] {
                            let enc = bincode::serialize(&ev).unwrap();
                            s.write_all(&(enc.len() as u32).to_be_bytes()).await.unwrap();
                            s.write_all(&enc).await.unwrap();
                        }
                        let _ = s.finish();
                        let _ = s.stopped().await;
                    }

                    client_checked = true;
                }
                ControlMessage::RegisterController { protocol_version, token, .. } => {
                    assert_eq!(protocol_version, PROTOCOL_VERSION);
                    assert_eq!(token, srv_token);
                    let ok = bincode::serialize(&ControlMessage::Registered { assigned_session: 1 }).unwrap();
                    send.write_all(&ok).await.unwrap();
                    send.finish().unwrap();

                    let c = conn.clone();
                    tokio::spawn(async move {
                        while let Ok((mut s, mut r)) = c.accept_bi().await {
                            let mut rl = [0u8; 4];
                            if r.read_exact(&mut rl).await.is_err() {
                                break;
                            }
                            let mut rb = vec![0u8; u32::from_be_bytes(rl) as usize];
                            r.read_exact(&mut rb).await.unwrap();
                            let req: ControllerRequest = bincode::deserialize(&rb).unwrap();

                            match req {
                                ControllerRequest::ListClients => {
                                    let resp = ControllerResponse::Clients(vec![RemoteClientSummary {
                                        id: dummy_pc_id,
                                        hostname: "Workstation-PC".into(),
                                        os: "windows".into(),
                                        rtt_ms: 12,
                                        telemetry: None,
                                        socks_active: false,
                                        clipboard_active: true,
                                    }]);
                                    let bytes = bincode::serialize(&resp).unwrap();
                                    s.write_all(&(bytes.len() as u32).to_be_bytes()).await.unwrap();
                                    s.write_all(&bytes).await.unwrap();
                                    let _ = s.finish();
                                }
                                ControllerRequest::Power { target_id, cmd } => {
                                    assert_eq!(target_id, dummy_pc_id);
                                    assert_eq!(cmd, PowerCommand::LockScreen);
                                    let resp = ControllerResponse::Ok("Locked".into());
                                    let bytes = bincode::serialize(&resp).unwrap();
                                    s.write_all(&(bytes.len() as u32).to_be_bytes()).await.unwrap();
                                    s.write_all(&bytes).await.unwrap();
                                    let _ = s.finish();
                                }
                                ControllerRequest::FileList { .. } => {
                                    let resp = ControllerResponse::FileList(FileListResponse::Ok {
                                        rel_path: String::new(),
                                        entries: vec![FileEntry {
                                            name: "report.pdf".into(),
                                            is_dir: false,
                                            size: 9,
                                            modified_secs: 100,
                                        }],
                                    });
                                    let bytes = bincode::serialize(&resp).unwrap();
                                    s.write_all(&(bytes.len() as u32).to_be_bytes()).await.unwrap();
                                    s.write_all(&bytes).await.unwrap();
                                    let _ = s.finish();
                                }
                                ControllerRequest::FileDownload { .. } => {
                                    let meta = bincode::serialize(&FileDownloadMeta::Ok {
                                        filename: "report.pdf".into(),
                                        size: 9,
                                    })
                                    .unwrap();
                                    s.write_all(&(meta.len() as u32).to_be_bytes()).await.unwrap();
                                    s.write_all(&meta).await.unwrap();
                                    s.write_all(b"PDF-BYTES").await.unwrap();
                                    let _ = s.finish();
                                }
                                ControllerRequest::FileUpload { filename, size, .. } => {
                                    let body = r.read_to_end(1024).await.unwrap();
                                    assert_eq!(body.len() as u64, size);
                                    let ack = bincode::serialize(&FileUploadAck::Ok {
                                        saved_path: filename,
                                        bytes: size,
                                    })
                                    .unwrap();
                                    s.write_all(&(ack.len() as u32).to_be_bytes()).await.unwrap();
                                    s.write_all(&ack).await.unwrap();
                                    let _ = s.finish();
                                }
                                ControllerRequest::Terminal { .. } => {
                                    let mut il = [0u8; 4];
                                    r.read_exact(&mut il).await.unwrap();
                                    let mut ib = vec![0u8; u32::from_be_bytes(il) as usize];
                                    r.read_exact(&mut ib).await.unwrap();
                                    if let TerminalInput::Command(cmd) = bincode::deserialize(&ib).unwrap() {
                                        let out = bincode::serialize(&TerminalOutput::Stdout(
                                            format!("ran:{}\n", cmd),
                                        ))
                                        .unwrap();
                                        s.write_all(&(out.len() as u32).to_be_bytes()).await.unwrap();
                                        s.write_all(&out).await.unwrap();
                                    }
                                }
                                ControllerRequest::RemoteDesktop { .. } => {
                                    let frame = VideoFrame {
                                        width: 4,
                                        height: 4,
                                        monitor_index: 0,
                                        monitor_count: 1,
                                        jpeg_data: vec![0xFF, 0xD8, 0xFF, 0xD9],
                                        tiles: vec![],
                                    };
                                    let fb = bincode::serialize(&frame).unwrap();
                                    s.write_all(&(fb.len() as u32).to_be_bytes()).await.unwrap();
                                    s.write_all(&fb).await.unwrap();
                                }
                                _ => {}
                            }
                        }
                    });
                    controller_checked = true;
                }
                other => panic!("unexpected control message: {:?}", other),
            }
        }
        (client_checked, controller_checked)
    });

    let engine = MobileBridgeEngine::new(
        data_dir,
        shared_dir.clone(),
        "Pixel Test".into(),
        "android".into(),
    )
    .unwrap();

    engine.update_telemetry(SystemTelemetry {
        cpu_percent: 12.0,
        mem_used_mb: 2048,
        mem_total_mb: 8192,
        disk_free_gb: 64,
        disk_total_gb: 128,
        battery_percent: Some(87),
        charging: Some(true),
    });

    // Pre-seed a phone screen capture frame so Server -> Phone Remote Desktop receives it immediately
    engine.push_screen_frame(540, 960, vec![0xFF, 0xD8, 0xAA, 0xBB, 0xFF, 0xD9]);

    engine
        .connect(
            &addr.to_string(),
            Some(&expected_token),
            Some(&fp),
            false,
            true,
            true,
        )
        .unwrap();

    // Verify Controller operations
    let clients = engine.list_clients().unwrap();
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].hostname, "Workstation-PC");

    assert_eq!(
        engine.send_power(dummy_pc_id, PowerCommand::LockScreen).unwrap(),
        "Locked"
    );

    match engine.list_remote_files(dummy_pc_id, String::new()).unwrap() {
        FileListResponse::Ok { entries, .. } => assert_eq!(entries[0].name, "report.pdf"),
        other => panic!("unexpected: {:?}", other),
    }

    let dl_dest = tmp.join("dl_report.pdf");
    assert_eq!(
        engine
            .download_remote_file(dummy_pc_id, "report.pdf".into(), dl_dest.clone())
            .unwrap(),
        9
    );
    assert_eq!(std::fs::read(&dl_dest).unwrap(), b"PDF-BYTES");

    let up_msg = engine
        .upload_remote_file(dummy_pc_id, String::new(), dl_dest)
        .unwrap();
    assert!(up_msg.contains("dl_report.pdf"));

    // Terminal round-trip
    engine.open_terminal(dummy_pc_id).unwrap();
    engine
        .send_terminal_input(TerminalInput::Command("whoami".into()))
        .unwrap();
    let mut term_out = String::new();
    for _ in 0..40 {
        if let Some(chunk) = engine.poll_terminal_output() {
            term_out.push_str(&chunk);
            if term_out.contains("ran:whoami") {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(term_out.contains("ran:whoami"), "got: {}", term_out);
    engine.close_terminal();

    // RDP frame round-trip
    engine.open_rdp(dummy_pc_id).unwrap();
    let mut got_jpeg = None;
    for _ in 0..40 {
        if let Some(j) = engine.poll_rdp_jpeg() {
            got_jpeg = Some(j);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(got_jpeg.unwrap(), vec![0xFF, 0xD8, 0xFF, 0xD9]);
    engine.close_rdp();

    // Wait for clipboard push from server to mobile client
    let mut got_cb = None;
    for _ in 0..40 {
        if let Some(cb) = engine.poll_incoming_clipboard() {
            got_cb = Some(cb);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(got_cb.as_deref(), Some("from-pc"));

    // Verify Server -> Phone remote input events arrived cleanly
    let mut received_inputs: Vec<MobileRemoteInput> = Vec::new();
    for _ in 0..40 {
        received_inputs.extend(engine.poll_incoming_rdp_inputs());
        if received_inputs.len() >= 3 {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        received_inputs.iter().any(|e| matches!(e, MobileRemoteInput::MouseDown { button: 0 })),
        "expected MouseDown event, got {:?}",
        received_inputs
    );
    assert!(
        received_inputs.iter().any(|e| matches!(e, MobileRemoteInput::PasteText { text } if text == "hola-mobile")),
        "expected PasteText event, got {:?}",
        received_inputs
    );

    let (client_ok, ctrl_ok) = rt.block_on(server_task).unwrap();
    assert!(client_ok && ctrl_ok);

    engine.disconnect();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn token_stays_on_the_phone_when_the_certificate_does_not_match() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (ep, addr, fp) = rt.block_on(async { make_test_server_endpoint() });
    let streams_opened = rt.spawn(async move {
        let mut opened = 0;
        while let Some(incoming) = ep.accept().await {
            if let Ok(conn) = incoming.await {
                opened += usize::from(conn.accept_bi().await.is_ok());
                break;
            }
        }
        opened
    });

    let tmp = std::env::temp_dir().join(format!("rb_mobile_pin_{}", Uuid::new_v4()));
    let engine = MobileBridgeEngine::new(
        tmp.join("data"),
        tmp.join("shared"),
        "Pixel".to_string(),
        "android".to_string(),
    )
    .unwrap();
    let by_name = format!("localhost:{}", addr.port());
    let wrong = "AA:".repeat(31) + "AA";
    let error = engine
        .connect(&by_name, Some("secret"), Some(&wrong), false, false, true)
        .unwrap_err()
        .to_string();
    assert!(error.contains(&fp) && error.contains("token was not sent"), "{error}");
    assert!(!engine.status().controller_connected);

    std::thread::sleep(Duration::from_millis(300));
    assert!(!streams_opened.is_finished(), "the refused server saw a connection");
    let _ = std::fs::remove_dir_all(tmp);
}

fn make_engine(name: &str) -> (Arc<MobileBridgeEngine>, std::path::PathBuf) {
    let tmp = std::env::temp_dir().join(format!("rb_mobile_{name}_{}", Uuid::new_v4()));
    let engine = MobileBridgeEngine::new(
        tmp.join("data"),
        tmp.join("shared"),
        "Pixel".to_string(),
        "android".to_string(),
    )
    .unwrap();
    (Arc::new(engine), tmp)
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_stopped_server_ends_the_session_in_every_mode() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for (client, controller) in [(true, false), (false, true), (true, true)] {
        let (ep, addr, fp) = rt.block_on(async { make_test_server_endpoint() });
        let server = ep.clone();
        rt.spawn(async move {
            while let Some(incoming) = server.accept().await {
                let conn = incoming.await.unwrap();
                let (mut send, mut recv) = conn.accept_bi().await.unwrap();
                recv.read_to_end(4096).await.unwrap();
                let ok = ControlMessage::Registered { assigned_session: 1 };
                send.write_all(&bincode::serialize(&ok).unwrap()).await.unwrap();
                send.finish().unwrap();
                tokio::spawn(async move { conn.closed().await });
            }
        });

        let (engine, tmp) = make_engine("lost");
        engine
            .connect(&addr.to_string(), Some("secret"), Some(&fp), false, client, controller)
            .unwrap();
        let status = engine.status();
        assert_eq!((status.client_connected, status.controller_connected), (client, controller));
        assert!(!status.connection_lost);

        ep.close(0u32.into(), b"server stopped");
        wait_until("the app notices", || engine.status().connection_lost);
        let status = engine.status();
        assert!(!status.client_connected && !status.controller_connected);

        engine.disconnect();
        assert!(!engine.status().connection_lost);
        let _ = std::fs::remove_dir_all(tmp);
    }
}

#[test]
fn waiting_for_approval_is_reported_and_can_be_cancelled() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (ep, addr, fp) = rt.block_on(async { make_test_server_endpoint() });
    let request_withdrawn = rt.spawn(async move {
        let conn = ep.accept().await.unwrap().await.unwrap();
        let (_send, mut recv) = conn.accept_bi().await.unwrap();
        recv.read_to_end(4096).await.unwrap();
        conn.closed().await;
    });

    let (engine, tmp) = make_engine("approval");
    let connecting = {
        let engine = engine.clone();
        std::thread::spawn(move || {
            engine.connect(&addr.to_string(), Some("typo"), Some(&fp), false, true, false)
        })
    };
    wait_until("approval is pending", || engine.status().awaiting_approval);
    engine.disconnect();
    let error = connecting.join().unwrap().unwrap_err().to_string();
    assert_eq!(error, "Connection cancelled");
    let status = engine.status();
    assert!(!status.awaiting_approval && !status.client_connected && !status.connection_lost);
    wait_until("the server sees it", || request_withdrawn.is_finished());
    let _ = std::fs::remove_dir_all(tmp);
}
