use crate::{
    auth::AuthStore,
    os::unmount_webdav_os,
    state::{
        format_bytes, hash_str, ActivityLevel, ActivityLog, ClientRegistry, ClientSession,
        ClipboardSyncHandle, PendingApproval, PendingRegistry, ReverseTargetMap, SettingsStore,
        MAX_AUDIO_PACKET_BYTES, MAX_CLIPBOARD_BYTES, MAX_FILE_LIST_BYTES, MAX_TELEMETRY_BYTES,
        MAX_UPLOAD_ACK_BYTES, UPLOAD_CHUNK_SIZE,
    },
};
use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use image::codecs::jpeg::JpegEncoder;
use nokhwa::{
    pixel_format::RgbFormat,
    utils::{CameraIndex, RequestedFormat, RequestedFormatType, Resolution},
    Camera,
};
use protocol::{
    AudioPacket, CameraPacket, ClientStreamRequest, ClipboardMessage, ControlMessage,
    FileDownloadMeta, FileListResponse, FileUploadAck, LanDiscoveryReply, StreamRequest,
    SystemTelemetry, DISCOVERY_MAGIC, DISCOVERY_PORT, PROTOCOL_VERSION,
};
use quinn::Connection;
use std::{
    collections::VecDeque,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc, oneshot, watch},
};
use uuid::Uuid;

pub async fn send_stream_header(send: &mut quinn::SendStream, req: &StreamRequest) -> Result<()> {
    let encoded = bincode::serialize(req)?;
    let len = (encoded.len() as u32).to_be_bytes();
    send.write_all(&len).await?;
    send.write_all(&encoded).await?;
    Ok(())
}

/// Responde a sondas de autodescubrimiento LAN (UDP :4434)
pub fn spawn_lan_discovery_beacon(
    tokio_handle: &tokio::runtime::Handle,
    quic_port: u16,
    cert_fingerprint: String,
    activity: ActivityLog,
) {
    tokio_handle.spawn(async move {
        let bind_addr: SocketAddr = ([0, 0, 0, 0], DISCOVERY_PORT).into();
        let Ok(sock) = UdpSocket::bind(bind_addr).await else {
            return;
        };
        let hostname = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "RemoteBridge-Server".to_string());
        let reply = LanDiscoveryReply {
            hostname,
            quic_port,
            cert_fingerprint,
            protocol_version: PROTOCOL_VERSION,
        };
        let Ok(reply_bytes) = bincode::serialize(&reply) else {
            return;
        };
        activity.push(
            ActivityLevel::Info,
            format!("Autodescubrimiento LAN activo en UDP :{}", DISCOVERY_PORT),
        );

        let mut buf = [0u8; 256];
        while let Ok((n, peer)) = sock.recv_from(&mut buf).await {
            if n >= DISCOVERY_MAGIC.len() && &buf[..DISCOVERY_MAGIC.len()] == DISCOVERY_MAGIC {
                let _ = sock.send_to(&reply_bytes, peer).await;
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
pub async fn handle_client_session(
    conn: Connection,
    registry: ClientRegistry,
    pending_approvals: PendingRegistry,
    reverse_targets: ReverseTargetMap,
    auth_store: Arc<AuthStore>,
    settings_store: Arc<SettingsStore>,
    activity: ActivityLog,
    ui_dirty: Arc<AtomicBool>,
    tokio_handle: tokio::runtime::Handle,
) -> Result<()> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let buf = recv.read_to_end(4096).await?;
    let msg: ControlMessage = bincode::deserialize(&buf)?;

    let (client_info, provided_token, client_version) = match msg {
        ControlMessage::RegisterV2 {
            protocol_version,
            info,
            token,
        } => (info, token, protocol_version),
        ControlMessage::Register(info) => (info, None, 1),
        ControlMessage::RegisterWithToken { info, token } => (info, token, 1),
        _ => anyhow::bail!("Se esperaba mensaje de registro como primer mensaje"),
    };

    if client_version != PROTOCOL_VERSION {
        let reason = format!(
            "Versión de protocolo incompatible (cliente v{}, servidor v{}). Actualiza el binario del cliente.",
            client_version, PROTOCOL_VERSION
        );
        activity.push(
            ActivityLevel::Warn,
            format!("Cliente {} rechazado: v{} != v{}", client_info.hostname, client_version, PROTOCOL_VERSION),
        );
        let rej = bincode::serialize(&ControlMessage::Rejected { reason })?;
        let _ = send.write_all(&rej).await;
        let _ = send.finish();
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        return Ok(());
    }

    let client_id = client_info.id;
    let hostname = client_info.hostname.clone();

    if !auth_store.is_authorized(client_id, provided_token.as_deref()) {
        activity.push(
            ActivityLevel::Warn,
            format!("Solicitud pendiente de aprobación: {} ({})", hostname, client_info.os),
        );
        let (decision_tx, decision_rx) = oneshot::channel::<bool>();
        pending_approvals.insert(
            client_id,
            PendingApproval {
                info: client_info.clone(),
                decision_tx,
            },
        );
        ui_dirty.store(true, Ordering::Release);

        let approved = tokio::select! {
            res = decision_rx => res.unwrap_or(false),
            _ = conn.closed() => false,
            _ = tokio::time::sleep(Duration::from_secs(300)) => false,
        };

        pending_approvals.remove(&client_id);
        ui_dirty.store(true, Ordering::Release);

        if !approved {
            let reason = if provided_token.is_some() {
                "Token inválido y solicitud rechazada o expirada en el servidor.".to_string()
            } else {
                "Solicitud rechazada o expirada en el servidor.".to_string()
            };
            activity.push(
                ActivityLevel::Warn,
                format!("Acceso denegado a {}", hostname),
            );
            let rej = bincode::serialize(&ControlMessage::Rejected { reason })?;
            let _ = send.write_all(&rej).await;
            let _ = send.finish();
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            return Ok(());
        }
    }

    let ack = bincode::serialize(&ControlMessage::Registered {
        assigned_session: 1,
    })?;
    send.write_all(&ack).await?;
    send.finish()?;

    let webdav_listener = TcpListener::bind("127.0.0.1:0").await?;
    let webdav_addr = webdav_listener.local_addr()?;

    let settings = settings_store.get();
    let (socks_addr, socks_shutdown) = if settings.auto_start_socks {
        match start_socks5_tunnel(&tokio_handle, conn.clone(), None) {
            Ok((addr, tx)) => (Some(addr), Some(tx)),
            Err(_) => (None, None),
        }
    } else {
        (None, None)
    };

    registry.insert(
        client_id,
        ClientSession {
            info: client_info,
            conn: conn.clone(),
            socks_addr,
            last_socks_addr: socks_addr,
            socks_shutdown,
            webdav_addr,
            mounted_target: None,
            rtt_ms: conn.rtt().as_millis(),
            cam_shutdown: None,
            mic_shutdown: None,
            telemetry: None,
            port_forwards: Vec::new(),
            reverse_forwards: Vec::new(),
            clipboard_sync: None,
        },
    );
    activity.push(
        ActivityLevel::Success,
        format!("Cliente conectado: {} ({})", hostname, conn.remote_address()),
    );
    ui_dirty.store(true, Ordering::Release);

    if settings.auto_start_clipboard {
        let clip_handle = start_clipboard_sync(
            &tokio_handle,
            conn.clone(),
            0,
            registry.clone(),
            client_id,
            ui_dirty.clone(),
        );
        if let Some(mut entry) = registry.get_mut(&client_id) {
            entry.clipboard_sync = Some(clip_handle);
        }
    }

    let (session_stop_tx, mut session_stop_rx) = watch::channel(false);

    // 1. RTT monitor
    let reg_rtt = registry.clone();
    let conn_rtt = conn.clone();
    let dirty_rtt = ui_dirty.clone();
    let rtt_task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if let Some(mut entry) = reg_rtt.get_mut(&client_id) {
                let new_rtt = conn_rtt.rtt().as_millis();
                if entry.rtt_ms != new_rtt {
                    entry.rtt_ms = new_rtt;
                    dirty_rtt.store(true, Ordering::Release);
                }
            } else {
                break;
            }
        }
    });

    // 2. Live telemetry stream
    let reg_tel = registry.clone();
    let conn_tel = conn.clone();
    let dirty_tel = ui_dirty.clone();
    let tel_stop = session_stop_rx.clone();
    let telemetry_task = tokio::spawn(async move {
        let _ = stream_client_telemetry(conn_tel, client_id, reg_tel, dirty_tel, tel_stop).await;
    });

    // 3. Client-initiated streams (Reverse Port Forwarding connections)
    let conn_rev = conn.clone();
    let rev_map = reverse_targets.clone();
    let mut rev_stop = session_stop_rx.clone();
    let reverse_accept_task = tokio::spawn(async move {
        loop {
            let accept_res = tokio::select! {
                res = conn_rev.accept_bi() => res,
                _ = rev_stop.changed() => break,
            };
            let Ok((send, mut recv)) = accept_res else {
                break;
            };
            let targets = rev_map.clone();
            let mut stream_stop = rev_stop.clone();
            tokio::spawn(async move {
                let mut len_buf = [0u8; 4];
                if recv.read_exact(&mut len_buf).await.is_err() {
                    return;
                }
                let len = u32::from_be_bytes(len_buf) as usize;
                if len == 0 || len > 4096 {
                    return;
                }
                let mut hdr_buf = vec![0u8; len];
                if recv.read_exact(&mut hdr_buf).await.is_err() {
                    return;
                }
                if let Ok(ClientStreamRequest::ReverseConnect { tunnel_id }) =
                    bincode::deserialize(&hdr_buf)
                {
                    if let Some(local_port) = targets.get(&tunnel_id).map(|v| *v) {
                        if let Ok(mut local_tcp) =
                            TcpStream::connect(("127.0.0.1", local_port)).await
                        {
                            let mut quic_stream = tokio::io::join(recv, send);
                            let _ = tokio::select! {
                                res = tokio::io::copy_bidirectional(&mut local_tcp, &mut quic_stream) => res.ok(),
                                _ = stream_stop.changed() => None,
                            };
                        }
                    }
                }
            });
        }
    });

    // 4. WebDAV local TCP proxy
    let conn_dav = conn.clone();
    let dav_task = tokio::spawn(async move {
        loop {
            let accept_res = tokio::select! {
                res = webdav_listener.accept() => res,
                _ = session_stop_rx.changed() => break,
            };
            let Ok((mut socket, _)) = accept_res else {
                break;
            };
            let c = conn_dav.clone();
            let mut stream_stop = session_stop_rx.clone();
            tokio::spawn(async move {
                if let Ok((mut send, recv)) = c.open_bi().await {
                    if send_stream_header(&mut send, &StreamRequest::FileSystem)
                        .await
                        .is_ok()
                    {
                        let mut quic_stream = tokio::io::join(recv, send);
                        let _ = tokio::select! {
                            res = tokio::io::copy_bidirectional(&mut socket, &mut quic_stream) => res.ok(),
                            _ = stream_stop.changed() => None,
                        };
                    }
                }
            });
        }
    });

    let _ = conn.closed().await;
    let _ = session_stop_tx.send(true);
    rtt_task.abort();
    telemetry_task.abort();
    reverse_accept_task.abort();
    dav_task.abort();

    if let Some((_, session)) = registry.remove(&client_id) {
        if let Some(stop_tx) = session.socks_shutdown {
            let _ = stop_tx.send(true);
        }
        if let Some(stop_tx) = session.cam_shutdown {
            let _ = stop_tx.send(true);
        }
        if let Some(stop_tx) = session.mic_shutdown {
            let _ = stop_tx.send(true);
        }
        if let Some(clip) = session.clipboard_sync {
            let _ = clip.shutdown_tx.send(true);
        }
        for fwd in session.port_forwards {
            let _ = fwd.shutdown_tx.send(true);
        }
        for rfwd in session.reverse_forwards {
            reverse_targets.remove(&rfwd.id);
            let _ = rfwd.shutdown_tx.send(true);
        }
        if let Some(target) = session.mounted_target {
            tokio::task::spawn_blocking(move || {
                let _ = unmount_webdav_os(&target);
            });
        }
    }
    activity.push(
        ActivityLevel::Info,
        format!("Cliente desconectado: {}", hostname),
    );
    ui_dirty.store(true, Ordering::Release);

    Ok(())
}

async fn stream_client_telemetry(
    conn: Connection,
    client_id: Uuid,
    registry: ClientRegistry,
    ui_dirty: Arc<AtomicBool>,
    mut stop_rx: watch::Receiver<bool>,
) -> Result<()> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send_stream_header(&mut send, &StreamRequest::Telemetry).await?;

    loop {
        let mut len_buf = [0u8; 4];
        let read_len = tokio::select! {
            res = recv.read_exact(&mut len_buf) => res,
            _ = stop_rx.changed() => break,
        };
        if read_len.is_err() {
            break;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_TELEMETRY_BYTES {
            break;
        }
        let mut buf = vec![0u8; len];
        let read_body = tokio::select! {
            res = recv.read_exact(&mut buf) => res,
            _ = stop_rx.changed() => break,
        };
        if read_body.is_err() {
            break;
        }
        if let Ok(telemetry) = bincode::deserialize::<SystemTelemetry>(&buf) {
            if let Some(mut entry) = registry.get_mut(&client_id) {
                entry.telemetry = Some(telemetry);
                ui_dirty.store(true, Ordering::Release);
            } else {
                break;
            }
        }
    }

    let _ = send.finish();
    let _ = recv.stop(0u32.into());
    Ok(())
}

/// Reenvío directo (Cliente/LAN destino → Servidor 127.0.0.1:<local_port>)
pub fn start_port_forward(
    tokio_handle: &tokio::runtime::Handle,
    conn: Connection,
    remote_host: String,
    remote_port: u16,
    preferred_local_port: Option<u16>,
) -> Result<(u16, watch::Sender<bool>)> {
    let want_port = preferred_local_port.unwrap_or(remote_port);
    let preferred: SocketAddr = ([127, 0, 0, 1], want_port).into();
    let std_listener = std::net::TcpListener::bind(preferred)
        .or_else(|_| std::net::TcpListener::bind("127.0.0.1:0"))?;
    std_listener.set_nonblocking(true)?;
    let local_port = std_listener.local_addr()?.port();

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let _guard = tokio_handle.enter();
    let listener = TcpListener::from_std(std_listener)?;

    tokio_handle.spawn(async move {
        loop {
            let accept_res = tokio::select! {
                res = listener.accept() => res,
                _ = stop_rx.changed() => break,
                _ = conn.closed() => break,
            };
            let Ok((mut socket, _)) = accept_res else {
                break;
            };
            let c = conn.clone();
            let host = remote_host.clone();
            let mut conn_stop = stop_rx.clone();
            tokio::spawn(async move {
                let run = async {
                    let (mut send, mut recv) = c.open_bi().await?;
                    send_stream_header(
                        &mut send,
                        &StreamRequest::SocksConnect {
                            host,
                            port: remote_port,
                        },
                    )
                    .await?;
                    let mut status = [0u8; 1];
                    recv.read_exact(&mut status).await?;
                    if status[0] == 0x00 {
                        let mut quic_stream = tokio::io::join(recv, send);
                        let _ = tokio::io::copy_bidirectional(&mut socket, &mut quic_stream).await;
                    }
                    Ok::<(), anyhow::Error>(())
                };
                tokio::select! {
                    _ = run => {},
                    _ = conn_stop.changed() => {},
                }
            });
        }
    });

    Ok((local_port, stop_tx))
}

/// Reenvío reverso (Servidor 127.0.0.1:<local_server_port> → Cliente 127.0.0.1:<remote_listen_port>)
pub async fn start_reverse_port_forward(
    conn: Connection,
    tunnel_id: u64,
    local_server_port: u16,
    remote_listen_port: u16,
    reverse_targets: ReverseTargetMap,
) -> Result<(u16, watch::Sender<bool>)> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send_stream_header(
        &mut send,
        &StreamRequest::ReversePortForward {
            tunnel_id,
            remote_listen_port,
        },
    )
    .await?;

    let mut reply = [0u8; 3];
    recv.read_exact(&mut reply).await?;
    if reply[0] != 0x00 {
        anyhow::bail!("El cliente no pudo abrir el puerto local {}", remote_listen_port);
    }
    let bound_port = u16::from_be_bytes([reply[1], reply[2]]);
    reverse_targets.insert(tunnel_id, local_server_port);

    let (stop_tx, mut stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        tokio::select! {
            _ = stop_rx.changed() => {},
            _ = conn.closed() => {},
            _ = recv.read_chunk(1, true) => {},
        }
        reverse_targets.remove(&tunnel_id);
        let _ = send.finish();
        let _ = recv.stop(0u32.into());
    });

    Ok((bound_port, stop_tx))
}

pub fn start_clipboard_sync(
    tokio_handle: &tokio::runtime::Handle,
    conn: Connection,
    initial_hash: u64,
    registry: ClientRegistry,
    client_id: Uuid,
    ui_dirty: Arc<AtomicBool>,
) -> ClipboardSyncHandle {
    let (tx, mut rx) = mpsc::channel::<String>(32);
    let incoming: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let last_hash = Arc::new(AtomicU64::new(initial_hash));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let handle = ClipboardSyncHandle {
        tx,
        incoming: incoming.clone(),
        last_hash: last_hash.clone(),
        shutdown_tx: shutdown_tx.clone(),
    };

    tokio_handle.spawn(async move {
        let Ok((mut send, mut recv)) = conn.open_bi().await else {
            if let Some(mut entry) = registry.get_mut(&client_id) {
                entry.clipboard_sync = None;
            }
            ui_dirty.store(true, Ordering::Release);
            return;
        };

        if send_stream_header(&mut send, &StreamRequest::ClipboardSync)
            .await
            .is_err()
        {
            let _ = send.reset(0u32.into());
            let _ = recv.stop(0u32.into());
            if let Some(mut entry) = registry.get_mut(&client_id) {
                entry.clipboard_sync = None;
            }
            ui_dirty.store(true, Ordering::Release);
            return;
        }

        let rx_incoming = incoming;
        let rx_hash = last_hash;
        let rx_dirty = ui_dirty.clone();
        let rx_stop_tx = shutdown_tx.clone();
        let mut rx_stop = shutdown_rx.clone();
        let rx_task = tokio::spawn(async move {
            loop {
                let mut len_buf = [0u8; 4];
                let read_len = tokio::select! {
                    res = recv.read_exact(&mut len_buf) => res,
                    _ = rx_stop.changed() => break,
                };
                if read_len.is_err() {
                    break;
                }
                let len = u32::from_be_bytes(len_buf) as usize;
                if len == 0 || len > MAX_CLIPBOARD_BYTES {
                    break;
                }
                let mut buf = vec![0u8; len];
                let read_body = tokio::select! {
                    res = recv.read_exact(&mut buf) => res,
                    _ = rx_stop.changed() => break,
                };
                if read_body.is_err() {
                    break;
                }
                if let Ok(ClipboardMessage::Text(text)) =
                    bincode::deserialize::<ClipboardMessage>(&buf)
                {
                    rx_hash.store(hash_str(&text), Ordering::Release);
                    if let Ok(mut guard) = rx_incoming.lock() {
                        *guard = Some(text);
                    }
                    rx_dirty.store(true, Ordering::Release);
                }
            }
            let _ = recv.stop(0u32.into());
            let _ = rx_stop_tx.send(true);
        });

        let tx_stop_tx = shutdown_tx;
        let mut tx_stop = shutdown_rx;
        let tx_task = tokio::spawn(async move {
            loop {
                let text = tokio::select! {
                    item = rx.recv() => match item {
                        Some(t) => t,
                        None => break,
                    },
                    _ = tx_stop.changed() => break,
                };
                if let Ok(encoded) = bincode::serialize(&ClipboardMessage::Text(text)) {
                    let len = (encoded.len() as u32).to_be_bytes();
                    let write_res = tokio::select! {
                        res = async {
                            send.write_all(&len).await?;
                            send.write_all(&encoded).await
                        } => res,
                        _ = tx_stop.changed() => break,
                    };
                    if write_res.is_err() {
                        break;
                    }
                }
            }
            let _ = send.reset(0u32.into());
            let _ = tx_stop_tx.send(true);
        });

        let _ = tokio::join!(rx_task, tx_task);
        if let Some(mut entry) = registry.get_mut(&client_id) {
            entry.clipboard_sync = None;
        }
        ui_dirty.store(true, Ordering::Release);
    });

    handle
}

pub async fn upload_files_to_dir_over_quic(
    conn: Connection,
    rel_dir: String,
    paths: Vec<PathBuf>,
    status_out: Arc<Mutex<Option<String>>>,
    activity: ActivityLog,
) {
    let total_files = paths.len();
    let mut uploaded_ok = 0usize;
    let mut last_error: Option<String> = None;

    for (idx, path) in paths.into_iter().enumerate() {
        let filename = match path.file_name().and_then(|s| s.to_str()) {
            Some(name) if !name.is_empty() => name.to_string(),
            _ => continue,
        };

        let res: Result<String> = async {
            let mut file = tokio::fs::File::open(&path).await?;
            let size = file.metadata().await?.len();

            let (mut send, mut recv) = conn.open_bi().await?;
            let req = if rel_dir.is_empty() {
                StreamRequest::FileUpload {
                    filename: filename.clone(),
                    size,
                }
            } else {
                StreamRequest::FileUploadTo {
                    rel_dir: rel_dir.clone(),
                    filename: filename.clone(),
                    size,
                }
            };
            send_stream_header(&mut send, &req).await?;

            let mut buf = vec![0u8; UPLOAD_CHUNK_SIZE];
            let mut sent: u64 = 0;
            let mut last_report = Instant::now() - Duration::from_secs(1);

            loop {
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                send.write_all(&buf[..n]).await?;
                sent += n as u64;

                if last_report.elapsed() >= Duration::from_millis(200) || sent == size {
                    last_report = Instant::now();
                    let pct = if size == 0 {
                        100
                    } else {
                        ((sent * 100) / size).min(100)
                    };
                    if let Ok(mut st) = status_out.lock() {
                        *st = Some(format!(
                            "Enviando ({}/{}): {} — {}% ({} / {})",
                            idx + 1,
                            total_files,
                            filename,
                            pct,
                            format_bytes(sent),
                            format_bytes(size)
                        ));
                    }
                }
            }
            send.finish()?;

            let mut len_buf = [0u8; 4];
            recv.read_exact(&mut len_buf).await?;
            let len = u32::from_be_bytes(len_buf) as usize;
            if len == 0 || len > MAX_UPLOAD_ACK_BYTES {
                anyhow::bail!("Respuesta de subida inválida");
            }
            let mut ack_buf = vec![0u8; len];
            recv.read_exact(&mut ack_buf).await?;
            let ack: FileUploadAck = bincode::deserialize(&ack_buf)?;
            match ack {
                FileUploadAck::Ok { saved_path, bytes } => {
                    Ok(format!("{} ({})", saved_path, format_bytes(bytes)))
                }
                FileUploadAck::Err(msg) => anyhow::bail!(msg),
            }
        }
        .await;

        match res {
            Ok(detail) => {
                uploaded_ok += 1;
                activity.push(ActivityLevel::Success, format!("Subido por QUIC: {}", detail));
                if total_files == 1 {
                    if let Ok(mut st) = status_out.lock() {
                        *st = Some(format!("Archivo enviado por QUIC: {}", detail));
                    }
                }
            }
            Err(e) => {
                activity.push(ActivityLevel::Error, format!("Error subiendo {}: {}", filename, e));
                last_error = Some(format!("{}: {}", filename, e));
            }
        }
    }

    if total_files > 1 || last_error.is_some() {
        if let Ok(mut st) = status_out.lock() {
            *st = Some(match last_error {
                Some(err) => format!(
                    "Subida finalizada ({}/{} OK). Último error: {}",
                    uploaded_ok, total_files, err
                ),
                None => format!(
                    "{} archivo(s) enviados correctamente por QUIC directo.",
                    uploaded_ok
                ),
            });
        }
    }
}

pub async fn list_remote_files(conn: &Connection, rel_path: String) -> Result<FileListResponse> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send_stream_header(&mut send, &StreamRequest::FileList { rel_path }).await?;
    send.finish()?;

    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FILE_LIST_BYTES {
        anyhow::bail!("Respuesta de listado demasiado grande o vacía");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await?;
    Ok(bincode::deserialize(&buf)?)
}

pub async fn download_file_over_quic(
    conn: Connection,
    rel_path: String,
    dest_path: PathBuf,
    status_out: Arc<Mutex<Option<String>>>,
    activity: ActivityLog,
) -> Result<()> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send_stream_header(&mut send, &StreamRequest::FileDownload { rel_path }).await?;
    send.finish()?;

    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_UPLOAD_ACK_BYTES {
        anyhow::bail!("Metadatos de descarga inválidos");
    }
    let mut meta_buf = vec![0u8; len];
    recv.read_exact(&mut meta_buf).await?;
    let meta: FileDownloadMeta = bincode::deserialize(&meta_buf)?;

    let (filename, size) = match meta {
        FileDownloadMeta::Ok { filename, size } => (filename, size),
        FileDownloadMeta::Err(e) => anyhow::bail!(e),
    };

    let mut file = tokio::fs::File::create(&dest_path).await?;
    let mut buf = vec![0u8; UPLOAD_CHUNK_SIZE];
    let mut received: u64 = 0;
    let mut last_report = Instant::now() - Duration::from_secs(1);

    while received < size {
        let remaining = (size - received) as usize;
        let to_read = remaining.min(buf.len());
        match recv.read(&mut buf[..to_read]).await? {
            Some(0) | None => break,
            Some(n) => {
                file.write_all(&buf[..n]).await?;
                received += n as u64;
                if last_report.elapsed() >= Duration::from_millis(200) || received == size {
                    last_report = Instant::now();
                    let pct = if size == 0 {
                        100
                    } else {
                        ((received * 100) / size).min(100)
                    };
                    if let Ok(mut st) = status_out.lock() {
                        *st = Some(format!(
                            "Descargando {}: {}% ({} / {})",
                            filename,
                            pct,
                            format_bytes(received),
                            format_bytes(size)
                        ));
                    }
                }
            }
        }
    }
    file.flush().await?;

    if received != size {
        let _ = tokio::fs::remove_file(&dest_path).await;
        anyhow::bail!("Descarga incompleta ({} de {} bytes)", received, size);
    }

    let msg = format!(
        "Descargado por QUIC: {} ({})",
        dest_path.display(),
        format_bytes(size)
    );
    activity.push(ActivityLevel::Success, msg.clone());
    if let Ok(mut st) = status_out.lock() {
        *st = Some(msg);
    }
    Ok(())
}

fn bind_socks5_listener(
    preferred_addr: Option<SocketAddr>,
) -> Result<(std::net::TcpListener, SocketAddr)> {
    let std_listener = match preferred_addr.and_then(|addr| std::net::TcpListener::bind(addr).ok()) {
        Some(listener) => listener,
        None => std::net::TcpListener::bind("127.0.0.1:0")?,
    };
    std_listener.set_nonblocking(true)?;
    let addr = std_listener.local_addr()?;
    Ok((std_listener, addr))
}

pub fn start_socks5_tunnel(
    tokio_handle: &tokio::runtime::Handle,
    conn: Connection,
    preferred_addr: Option<SocketAddr>,
) -> Result<(SocketAddr, watch::Sender<bool>)> {
    let (std_listener, addr) = bind_socks5_listener(preferred_addr)?;
    let (stop_tx, mut stop_rx) = watch::channel(false);

    let _guard = tokio_handle.enter();
    let socks_listener = TcpListener::from_std(std_listener)?;
    tokio_handle.spawn(async move {
        loop {
            let accept_res = tokio::select! {
                res = socks_listener.accept() => res,
                _ = stop_rx.changed() => break,
                _ = conn.closed() => break,
            };
            let Ok((socket, _)) = accept_res else {
                break;
            };
            let c = conn.clone();
            let conn_stop = stop_rx.clone();
            tokio::spawn(async move {
                let _ = handle_socks5_client(socket, c, conn_stop).await;
            });
        }
    });

    Ok((addr, stop_tx))
}

async fn handle_socks5_client(
    mut socket: TcpStream,
    conn: Connection,
    mut stop_rx: watch::Receiver<bool>,
) -> Result<()> {
    if *stop_rx.borrow() {
        return Ok(());
    }

    let run = async {
        let mut header = [0u8; 2];
        socket.read_exact(&mut header).await?;
        if header[0] != 0x05 {
            anyhow::bail!("Versión SOCKS no soportada");
        }
        let nmethods = header[1] as usize;
        let mut methods = vec![0u8; nmethods];
        socket.read_exact(&mut methods).await?;
        socket.write_all(&[0x05, 0x00]).await?;

        let mut req_head = [0u8; 4];
        socket.read_exact(&mut req_head).await?;
        if req_head[1] != 0x01 {
            socket
                .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await?;
            anyhow::bail!("Comando SOCKS5 no soportado");
        }

        let host = match req_head[3] {
            0x01 => {
                let mut ip = [0u8; 4];
                socket.read_exact(&mut ip).await?;
                std::net::Ipv4Addr::from(ip).to_string()
            }
            0x03 => {
                let mut len = [0u8; 1];
                socket.read_exact(&mut len).await?;
                let mut domain = vec![0u8; len[0] as usize];
                socket.read_exact(&mut domain).await?;
                String::from_utf8(domain)?
            }
            0x04 => {
                let mut ip = [0u8; 16];
                socket.read_exact(&mut ip).await?;
                std::net::Ipv6Addr::from(ip).to_string()
            }
            _ => anyhow::bail!("Tipo de dirección inválido"),
        };

        let mut port_buf = [0u8; 2];
        socket.read_exact(&mut port_buf).await?;
        let port = u16::from_be_bytes(port_buf);

        let (mut send, mut recv) = conn.open_bi().await?;
        send_stream_header(&mut send, &StreamRequest::SocksConnect { host, port }).await?;

        let mut status = [0u8; 1];
        recv.read_exact(&mut status).await?;

        if status[0] == 0x00 {
            socket
                .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await?;
            let mut quic_stream = tokio::io::join(recv, send);
            let _ = tokio::io::copy_bidirectional(&mut socket, &mut quic_stream).await;
        } else {
            socket
                .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await?;
        }

        Ok::<(), anyhow::Error>(())
    };

    tokio::select! {
        res = run => res,
        _ = stop_rx.changed() => Ok(()),
    }
}

/// Recibe audio del cliente (Cliente → Servidor) y lo reproduce en los altavoces locales
pub async fn stream_remote_audio_playback(
    conn: Connection,
    mut stop_rx: watch::Receiver<bool>,
) -> Result<()> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send_stream_header(&mut send, &StreamRequest::RemoteAudio).await?;

    let audio_buffer = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(48000)));
    let consumer_buf = audio_buffer.clone();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let thread_stop = stop_flag.clone();

    let playback_thread = std::thread::spawn(move || {
        let host = cpal::default_host();
        let Some(device) = host.default_output_device() else {
            return;
        };
        let Ok(default_cfg) = device.default_output_config() else {
            return;
        };
        let channels = default_cfg.channels().max(1) as usize;
        let stream_cfg: cpal::StreamConfig = default_cfg.into();

        let stream = match device.build_output_stream(
            &stream_cfg,
            move |output: &mut [f32], _| {
                if let Ok(mut buf) = consumer_buf.lock() {
                    for frame in output.chunks_mut(channels) {
                        let sample = buf.pop_front().unwrap_or(0.0);
                        for ch in frame.iter_mut() {
                            *ch = sample;
                        }
                    }
                }
            },
            |err| eprintln!("Error reproducción audio remoto: {}", err),
            None,
        ) {
            Ok(s) => s,
            Err(_) => return,
        };

        if stream.play().is_err() {
            return;
        }
        while !thread_stop.load(Ordering::Acquire) {
            std::thread::park_timeout(Duration::from_millis(200));
        }
        drop(stream);
    });

    loop {
        let mut len_buf = [0u8; 4];
        let read_len = tokio::select! {
            res = recv.read_exact(&mut len_buf) => res,
            _ = stop_rx.changed() => break,
        };
        if read_len.is_err() {
            break;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_AUDIO_PACKET_BYTES {
            break;
        }
        let mut buf = vec![0u8; len];
        let read_body = tokio::select! {
            res = recv.read_exact(&mut buf) => res,
            _ = stop_rx.changed() => break,
        };
        if read_body.is_err() {
            break;
        }
        if let Ok(pkt) = bincode::deserialize::<AudioPacket>(&buf) {
            if let Ok(mut q) = audio_buffer.lock() {
                if q.len() > 24000 {
                    q.clear();
                }
                q.extend(pkt.samples);
            }
        }
    }

    stop_flag.store(true, Ordering::Release);
    playback_thread.thread().unpark();
    let _ = send.finish();
    let _ = recv.stop(0u32.into());
    let _ = tokio::task::spawn_blocking(move || {
        let _ = playback_thread.join();
    })
    .await;
    Ok(())
}

pub async fn stream_server_camera(
    conn: Connection,
    mut stop_rx: watch::Receiver<bool>,
) -> Result<()> {
    let mut send = conn.open_uni().await?;
    send_stream_header(&mut send, &StreamRequest::VirtualCamera).await?;

    let (tx, mut rx) = tokio::sync::mpsc::channel::<CameraPacket>(2);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let thread_stop = stop_flag.clone();

    let cam_thread = std::thread::spawn(move || {
        let index = CameraIndex::Index(0);
        let requested = RequestedFormat::new::<RgbFormat>(
            RequestedFormatType::HighestResolution(Resolution::new(640, 480)),
        );
        let mut camera = match Camera::new(index.clone(), requested).or_else(|_| {
            Camera::new(
                index,
                RequestedFormat::new::<RgbFormat>(RequestedFormatType::AbsoluteHighestFrameRate),
            )
        }) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("No se pudo abrir cámara en servidor: {}", e);
                return;
            }
        };

        if camera.open_stream().is_err() {
            return;
        }

        let mut jpeg_buf: Vec<u8> = Vec::with_capacity(64 * 1024);

        while !thread_stop.load(Ordering::Acquire) {
            if let Ok(frame) = camera.frame() {
                if let Ok(decoded) = frame.decode_image::<RgbFormat>() {
                    let (w, h, raw) = if decoded.width() != 640 || decoded.height() != 480 {
                        let resized = image::imageops::resize(
                            &decoded,
                            640,
                            480,
                            image::imageops::FilterType::Triangle,
                        );
                        (640u32, 480u32, resized.into_raw())
                    } else {
                        (decoded.width(), decoded.height(), decoded.into_raw())
                    };

                    jpeg_buf.clear();
                    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_buf, 70);
                    if encoder
                        .encode(&raw, w, h, image::ExtendedColorType::Rgb8)
                        .is_ok()
                    {
                        let pkt = CameraPacket {
                            width: w,
                            height: h,
                            jpeg_data: jpeg_buf.clone(),
                        };
                        if matches!(
                            tx.try_send(pkt),
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_))
                        ) {
                            break;
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(33));
        }
    });

    loop {
        let pkt = tokio::select! {
            pkt = rx.recv() => match pkt {
                Some(p) => p,
                None => break,
            },
            _ = stop_rx.changed() => break,
            _ = conn.closed() => break,
        };
        let encoded = bincode::serialize(&pkt)?;
        let len = (encoded.len() as u32).to_be_bytes();
        let write_res = tokio::select! {
            res = async {
                send.write_all(&len).await?;
                send.write_all(&encoded).await
            } => res,
            _ = stop_rx.changed() => break,
        };
        if write_res.is_err() {
            break;
        }
    }

    stop_flag.store(true, Ordering::Release);
    drop(rx);
    let _ = send.finish();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = cam_thread.join();
    })
    .await;
    Ok(())
}

pub async fn stream_server_microphone(
    conn: Connection,
    mut stop_rx: watch::Receiver<bool>,
) -> Result<()> {
    let mut send = conn.open_uni().await?;
    send_stream_header(&mut send, &StreamRequest::VirtualMicrophone).await?;

    let (tx, mut rx) = tokio::sync::mpsc::channel::<AudioPacket>(10);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let thread_stop = stop_flag.clone();

    let mic_thread = std::thread::spawn(move || {
        let host = cpal::default_host();
        let device = match host.default_input_device() {
            Some(d) => d,
            None => return,
        };
        let config = cpal::StreamConfig {
            channels: 1,
            sample_rate: cpal::SampleRate(48000),
            buffer_size: cpal::BufferSize::Default,
        };

        let cb_stop = thread_stop.clone();
        let stream = match device.build_input_stream(
            &config,
            move |data: &[f32], _: &cpal::InputCallbackInfo| {
                if matches!(
                    tx.try_send(AudioPacket {
                        sample_rate: 48000,
                        samples: data.to_vec(),
                    }),
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_))
                ) {
                    cb_stop.store(true, Ordering::Release);
                }
            },
            |err| eprintln!("Error micrófono servidor: {}", err),
            None,
        ) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("No se pudo iniciar micrófono en servidor: {}", e);
                return;
            }
        };

        if let Err(e) = stream.play() {
            eprintln!("No se pudo reproducir stream de micrófono: {}", e);
            return;
        }

        while !thread_stop.load(Ordering::Acquire) {
            std::thread::park_timeout(Duration::from_millis(200));
        }
        drop(stream);
    });

    loop {
        let pkt = tokio::select! {
            pkt = rx.recv() => match pkt {
                Some(p) => p,
                None => break,
            },
            _ = stop_rx.changed() => break,
            _ = conn.closed() => break,
        };
        let encoded = bincode::serialize(&pkt)?;
        let len = (encoded.len() as u32).to_be_bytes();
        let write_res = tokio::select! {
            res = async {
                send.write_all(&len).await?;
                send.write_all(&encoded).await
            } => res,
            _ = stop_rx.changed() => break,
        };
        if write_res.is_err() {
            break;
        }
    }

    stop_flag.store(true, Ordering::Release);
    mic_thread.thread().unpark();
    drop(rx);
    let _ = send.finish();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = mic_thread.join();
    })
    .await;
    Ok(())
}
