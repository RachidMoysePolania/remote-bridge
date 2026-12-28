use crate::{
    auth::AuthStore,
    os::unmount_webdav_os,
    state::{
        format_bytes, hash_str, session_on, ActivityLevel, ActivityLog, ClientRegistry,
        ClientSession, ClipboardSyncHandle, ListenerState, ListenerStatus, PeerBridgeEntry,
        PeerBridgeManager, PendingApproval, PendingRegistry, ReverseTarget, ReverseTargetMap,
        SettingsStore, MAX_AUDIO_PACKET_BYTES, MAX_CLIPBOARD_BYTES, MAX_FILE_LIST_BYTES,
        MAX_TELEMETRY_BYTES, MAX_UPLOAD_ACK_BYTES, UPLOAD_CHUNK_SIZE,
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
    ControllerRequest, ControllerResponse, FileDownloadMeta, FileListResponse, FileUploadAck,
    LanDiscoveryReply, PeerBridgeKind, RemoteClientSummary, StreamRequest, SystemTelemetry,
    DISCOVERY_MAGIC, DISCOVERY_PORT, PROTOCOL_VERSION,
};
use noq::Connection;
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
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::{mpsc, oneshot, watch},
};
use uuid::Uuid;

pub async fn send_stream_header(send: &mut noq::SendStream, req: &StreamRequest) -> Result<()> {
    let encoded = bincode::serialize(req)?;
    let len = (encoded.len() as u32).to_be_bytes();
    send.write_all(&len).await?;
    send.write_all(&encoded).await?;
    Ok(())
}

pub const LISTENER_RETRY_INTERVAL: Duration = Duration::from_secs(3);

/// Abre el puerto QUIC. Si está ocupado lo publica en `status` y reintenta hasta conseguirlo.
pub async fn bind_quic_endpoint(
    server_config: noq::ServerConfig,
    listen_port: u16,
    status: &ListenerStatus,
    activity: &ActivityLog,
    retry_interval: Duration,
) -> noq::Endpoint {
    let addr: SocketAddr = ([0, 0, 0, 0], listen_port).into();
    loop {
        match noq::Endpoint::server(server_config.clone(), addr) {
            Ok(endpoint) => return endpoint,
            Err(e) => {
                let failed = ListenerState::Failed {
                    port_in_use: e.kind() == std::io::ErrorKind::AddrInUse,
                    detail: e.to_string(),
                };
                if status.get() != failed {
                    activity.push(
                        ActivityLevel::Error,
                        format!("No se pudo abrir el puerto UDP {}: {}", listen_port, e),
                    );
                    status.set(failed);
                }
            }
        }
        tokio::time::sleep(retry_interval).await;
    }
}

/// Responde a sondas de autodescubrimiento LAN (UDP :4434). Devuelve `false` si no pudo abrirlo.
pub async fn start_lan_discovery_beacon(
    quic_port: u16,
    cert_fingerprint: String,
    activity: ActivityLog,
) -> bool {
    let bind_addr: SocketAddr = ([0, 0, 0, 0], DISCOVERY_PORT).into();
    let sock = match UdpSocket::bind(bind_addr).await {
        Ok(sock) => sock,
        Err(e) => {
            activity.push(
                ActivityLevel::Warn,
                format!(
                    "Autodescubrimiento LAN no disponible (UDP {}): {}",
                    DISCOVERY_PORT, e
                ),
            );
            return false;
        }
    };
    tokio::spawn(async move {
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

        answer_discovery(sock, &reply_bytes).await;
    });
    true
}

async fn answer_discovery(sock: UdpSocket, reply: &[u8]) {
    let mut buf = [0u8; 256];
    loop {
        // Windows returns an error here for a client that already closed its socket and for a packet
        // larger than `buf`. Neither may end discovery.
        let Ok((n, peer)) = sock.recv_from(&mut buf).await else {
            tokio::time::sleep(Duration::from_millis(10)).await;
            continue;
        };
        if n >= DISCOVERY_MAGIC.len() && &buf[..DISCOVERY_MAGIC.len()] == DISCOVERY_MAGIC {
            let _ = sock.send_to(reply, peer).await;
        }
    }
}

fn release_session(session: ClientSession, reverse_targets: &ReverseTargetMap) {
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

#[allow(clippy::too_many_arguments)]
pub async fn handle_client_session(
    conn: Connection,
    registry: ClientRegistry,
    pending_approvals: PendingRegistry,
    reverse_targets: ReverseTargetMap,
    peer_bridges: PeerBridgeManager,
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
        ControlMessage::RegisterController {
            protocol_version,
            device_name,
            os,
            token,
        } => {
            return handle_controller_session(
                conn,
                send,
                protocol_version,
                device_name,
                os,
                token,
                registry,
                reverse_targets,
                peer_bridges,
                auth_store,
                activity,
                ui_dirty,
            )
            .await;
        }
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

        // A newer connection from the same client may have replaced this request.
        pending_approvals.remove_if(&client_id, |_, pending| pending.decision_tx.is_closed());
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

    // A client that restarts or changes network registers again before its old connection
    // times out.
    let replaced = registry.insert(
        client_id,
        ClientSession {
            info: client_info,
            conn: conn.clone(),
            socks_addr,
            last_socks_addr: socks_addr,
            socks_shutdown,
            webdav_addr,
            mounted_target: None,
            rtt_ms: conn.rtt(noq::PathId::ZERO).unwrap_or_default().as_millis(),
            cam_shutdown: None,
            mic_shutdown: None,
            telemetry: None,
            port_forwards: Vec::new(),
            reverse_forwards: Vec::new(),
            clipboard_sync: None,
        },
    );
    if let Some(old) = replaced {
        release_session(old, &reverse_targets);
        peer_bridges.stop_for_client(client_id);
    }
    activity.push(
        ActivityLevel::Success,
        format!(
            "Cliente conectado: {} ({})",
            hostname,
            conn.path(noq::PathId::ZERO)
                .and_then(|path| path.remote_address().ok())
                .map(|addr| addr.to_string())
                .unwrap_or_else(|| "desconocida".into())
        ),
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
        if let Some(mut entry) = session_on(&registry, client_id, &conn) {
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
            if let Some(mut entry) = session_on(&reg_rtt, client_id, &conn_rtt) {
                let new_rtt = conn_rtt.rtt(noq::PathId::ZERO).unwrap_or_default().as_millis();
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

    // 3. Client-initiated streams (Reverse Port Forwarding & Device-to-Device Mesh Bridges)
    let conn_rev = conn.clone();
    let rev_map = reverse_targets.clone();
    let reg_rev = registry.clone();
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
            let reg = reg_rev.clone();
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
                    let Some(target) = targets.get(&tunnel_id).map(|v| v.clone()) else {
                        return;
                    };
                    match target {
                        ReverseTarget::LocalServerPort(local_port) => {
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
                        ReverseTarget::PeerPort {
                            target_client_id,
                            remote_host,
                            remote_port,
                        } => {
                            let Some(target_conn) = reg.get(&target_client_id).map(|e| e.conn.clone()) else {
                                return;
                            };
                            let run = async {
                                let (mut ts, mut tr) = target_conn.open_bi().await?;
                                send_stream_header(
                                    &mut ts,
                                    &StreamRequest::SocksConnect {
                                        host: remote_host,
                                        port: remote_port,
                                    },
                                )
                                .await?;
                                let mut status = [0u8; 1];
                                tr.read_exact(&mut status).await?;
                                if status[0] == 0x00 {
                                    let mut src_stream = tokio::io::join(recv, send);
                                    let mut dst_stream = tokio::io::join(tr, ts);
                                    let _ = tokio::io::copy_bidirectional(
                                        &mut src_stream,
                                        &mut dst_stream,
                                    )
                                    .await;
                                }
                                Ok::<(), anyhow::Error>(())
                            };
                            tokio::select! {
                                _ = run => {},
                                _ = stream_stop.changed() => {},
                            }
                        }
                        ReverseTarget::PeerSocksProxy { target_client_id } => {
                            let Some(target_conn) = reg.get(&target_client_id).map(|e| e.conn.clone()) else {
                                return;
                            };
                            let src_stream = tokio::io::join(recv, send);
                            let _ = handle_socks5_stream(src_stream, target_conn, stream_stop).await;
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

    let removed = registry.remove_if(&client_id, |_, session| {
        session.conn.stable_id() == conn.stable_id()
    });
    if let Some((_, session)) = removed {
        release_session(session, &reverse_targets);
        peer_bridges.stop_for_client(client_id);
        activity.push(
            ActivityLevel::Info,
            format!("Cliente desconectado: {}", hostname),
        );
    }
    ui_dirty.store(true, Ordering::Release);

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_controller_session(
    conn: Connection,
    mut send: noq::SendStream,
    protocol_version: u32,
    device_name: String,
    os: String,
    token: String,
    registry: ClientRegistry,
    reverse_targets: ReverseTargetMap,
    peer_bridges: PeerBridgeManager,
    auth_store: Arc<AuthStore>,
    activity: ActivityLog,
    ui_dirty: Arc<AtomicBool>,
) -> Result<()> {
    if protocol_version != PROTOCOL_VERSION {
        let rej = bincode::serialize(&ControlMessage::Rejected {
            reason: format!(
                "Versión incompatible (app móvil v{}, servidor v{})",
                protocol_version, PROTOCOL_VERSION
            ),
        })?;
        let _ = send.write_all(&rej).await;
        let _ = send.finish();
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        return Ok(());
    }

    let expected_token = auth_store.token();
    if expected_token.is_empty() || token.trim() != expected_token {
        activity.push(
            ActivityLevel::Warn,
            format!("Controlador móvil rechazado (token inválido): {} ({})", device_name, os),
        );
        let rej = bincode::serialize(&ControlMessage::Rejected {
            reason: "Token de emparejamiento inválido para modo controlador.".to_string(),
        })?;
        let _ = send.write_all(&rej).await;
        let _ = send.finish();
        let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        return Ok(());
    }

    let ack = bincode::serialize(&ControlMessage::Registered {
        assigned_session: 2,
    })?;
    send.write_all(&ack).await?;
    send.finish()?;

    activity.push(
        ActivityLevel::Success,
        format!("Controlador móvil conectado: {} ({})", device_name, os),
    );

    loop {
        let accept_res = conn.accept_bi().await;
        let Ok((ctrl_send, ctrl_recv)) = accept_res else {
            break;
        };
        let reg = registry.clone();
        let rev = reverse_targets.clone();
        let pb = peer_bridges.clone();
        let act = activity.clone();
        let dirty = ui_dirty.clone();
        let dev = device_name.clone();
        tokio::spawn(async move {
            let _ = handle_controller_request(ctrl_send, ctrl_recv, reg, rev, pb, act, dirty, dev).await;
        });
    }

    activity.push(
        ActivityLevel::Info,
        format!("Controlador móvil desconectado: {}", device_name),
    );
    Ok(())
}

async fn write_controller_response(
    send: &mut noq::SendStream,
    resp: &ControllerResponse,
) -> Result<()> {
    let encoded = bincode::serialize(resp)?;
    send.write_all(&(encoded.len() as u32).to_be_bytes())
        .await?;
    send.write_all(&encoded).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_controller_request(
    mut send: noq::SendStream,
    mut recv: noq::RecvStream,
    registry: ClientRegistry,
    reverse_targets: ReverseTargetMap,
    peer_bridges: PeerBridgeManager,
    activity: ActivityLog,
    ui_dirty: Arc<AtomicBool>,
    device_name: String,
) -> Result<()> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > 1024 * 1024 {
        anyhow::bail!("Solicitud de controlador inválida");
    }
    let mut req_buf = vec![0u8; len];
    recv.read_exact(&mut req_buf).await?;
    let req: ControllerRequest = bincode::deserialize(&req_buf)?;

    match req {
        ControllerRequest::ListClients => {
            let mut list: Vec<RemoteClientSummary> = registry
                .iter()
                .map(|e| {
                    let s = e.value();
                    RemoteClientSummary {
                        id: s.info.id,
                        hostname: s.info.hostname.clone(),
                        os: s.info.os.clone(),
                        rtt_ms: s.rtt_ms as u64,
                        telemetry: s.telemetry.clone(),
                        socks_active: s.socks_addr.is_some(),
                        clipboard_active: s.clipboard_sync.is_some(),
                    }
                })
                .collect();
            list.sort_by(|a, b| a.hostname.cmp(&b.hostname));
            write_controller_response(&mut send, &ControllerResponse::Clients(list)).await?;
            let _ = send.finish();
        }
        ControllerRequest::Power { target_id, cmd } => {
            let Some(target_conn) = registry.get(&target_id).map(|e| e.conn.clone()) else {
                write_controller_response(
                    &mut send,
                    &ControllerResponse::Err("Equipo destino no conectado".to_string()),
                )
                .await?;
                let _ = send.finish();
                return Ok(());
            };
            let res: Result<()> = async {
                let (mut s, _r) = target_conn.open_bi().await?;
                send_stream_header(&mut s, &StreamRequest::PowerAction(cmd)).await?;
                s.finish()?;
                Ok(())
            }
            .await;
            let resp = match res {
                Ok(()) => {
                    activity.push(
                        ActivityLevel::Warn,
                        format!("{} envió {:?} a {}", device_name, cmd, target_id),
                    );
                    ControllerResponse::Ok(format!("Acción {:?} enviada", cmd))
                }
                Err(e) => ControllerResponse::Err(e.to_string()),
            };
            write_controller_response(&mut send, &resp).await?;
            let _ = send.finish();
        }
        ControllerRequest::FileList {
            target_id,
            rel_path,
        } => {
            let Some(target_conn) = registry.get(&target_id).map(|e| e.conn.clone()) else {
                write_controller_response(
                    &mut send,
                    &ControllerResponse::Err("Equipo destino no conectado".to_string()),
                )
                .await?;
                let _ = send.finish();
                return Ok(());
            };
            let resp = match list_remote_files(&target_conn, rel_path).await {
                Ok(fl) => ControllerResponse::FileList(fl),
                Err(e) => ControllerResponse::Err(e.to_string()),
            };
            write_controller_response(&mut send, &resp).await?;
            let _ = send.finish();
        }
        ControllerRequest::FileDownload {
            target_id,
            rel_path,
        } => {
            let Some(target_conn) = registry.get(&target_id).map(|e| e.conn.clone()) else {
                let err = bincode::serialize(&FileDownloadMeta::Err(
                    "Equipo destino no conectado".to_string(),
                ))?;
                send.write_all(&(err.len() as u32).to_be_bytes()).await?;
                send.write_all(&err).await?;
                let _ = send.finish();
                return Ok(());
            };
            let (mut ts, tr) = target_conn.open_bi().await?;
            send_stream_header(&mut ts, &StreamRequest::FileDownload { rel_path }).await?;
            ts.finish()?;
            let mut mobile_stream = tokio::io::join(recv, send);
            let mut target_stream = tokio::io::join(tr, ts);
            let _ = tokio::io::copy_bidirectional(&mut mobile_stream, &mut target_stream).await;
        }
        ControllerRequest::FileUpload {
            target_id,
            rel_dir,
            filename,
            size,
        } => {
            let Some(target_conn) = registry.get(&target_id).map(|e| e.conn.clone()) else {
                let err = bincode::serialize(&FileUploadAck::Err(
                    "Equipo destino no conectado".to_string(),
                ))?;
                send.write_all(&(err.len() as u32).to_be_bytes()).await?;
                send.write_all(&err).await?;
                let _ = send.finish();
                return Ok(());
            };
            let (mut ts, tr) = target_conn.open_bi().await?;
            send_stream_header(
                &mut ts,
                &StreamRequest::FileUploadTo {
                    rel_dir,
                    filename,
                    size,
                },
            )
            .await?;
            let mut mobile_stream = tokio::io::join(recv, send);
            let mut target_stream = tokio::io::join(tr, ts);
            let _ = tokio::io::copy_bidirectional(&mut mobile_stream, &mut target_stream).await;
        }
        ControllerRequest::Terminal { target_id } => {
            let Some(target_conn) = registry.get(&target_id).map(|e| e.conn.clone()) else {
                let _ = send.finish();
                return Ok(());
            };
            let (mut ts, tr) = target_conn.open_bi().await?;
            send_stream_header(&mut ts, &StreamRequest::Terminal).await?;
            let mut mobile_stream = tokio::io::join(recv, send);
            let mut target_stream = tokio::io::join(tr, ts);
            let _ = tokio::io::copy_bidirectional(&mut mobile_stream, &mut target_stream).await;
        }
        ControllerRequest::RemoteDesktop { target_id } => {
            let Some(target_conn) = registry.get(&target_id).map(|e| e.conn.clone()) else {
                let _ = send.finish();
                return Ok(());
            };
            let (mut ts, tr) = target_conn.open_bi().await?;
            send_stream_header(&mut ts, &StreamRequest::RemoteDesktop).await?;
            let mut mobile_stream = tokio::io::join(recv, send);
            let mut target_stream = tokio::io::join(tr, ts);
            let _ = tokio::io::copy_bidirectional(&mut mobile_stream, &mut target_stream).await;
        }
        ControllerRequest::ClipboardPush { target_id, text } => {
            let pushed = if let Some(entry) = registry.get(&target_id) {
                if let Some(ref clip) = entry.clipboard_sync {
                    clip.tx.try_send(text).is_ok()
                } else {
                    false
                }
            } else {
                false
            };
            let resp = if pushed {
                ControllerResponse::Ok("Portapapeles enviado al cliente".to_string())
            } else {
                ControllerResponse::Err(
                    "Activa Portapapeles Bidireccional en ese cliente para recibir texto"
                        .to_string(),
                )
            };
            write_controller_response(&mut send, &resp).await?;
            let _ = send.finish();
        }
        ControllerRequest::CopyFileBetween {
            source_client_id,
            source_rel_path,
            dest_client_id,
            dest_rel_dir,
        } => {
            let src = registry
                .get(&source_client_id)
                .map(|e| (e.conn.clone(), e.info.hostname.clone()));
            let dst = registry
                .get(&dest_client_id)
                .map(|e| (e.conn.clone(), e.info.hostname.clone()));
            let resp = match (src, dst) {
                (Some((src_conn, src_host)), Some((dst_conn, dst_host))) => {
                    let dummy_status = Arc::new(Mutex::new(None));
                    match copy_file_between_clients(
                        src_conn,
                        src_host,
                        source_rel_path,
                        dst_conn,
                        dst_host,
                        dest_rel_dir,
                        dummy_status,
                        activity.clone(),
                    )
                    .await
                    {
                        Ok(msg) => ControllerResponse::Ok(msg),
                        Err(e) => ControllerResponse::Err(e.to_string()),
                    }
                }
                _ => ControllerResponse::Err("Origen o destino no conectado".to_string()),
            };
            write_controller_response(&mut send, &resp).await?;
            let _ = send.finish();
        }
        ControllerRequest::StartPeerPortForward {
            listen_client_id,
            listen_port,
            target_client_id,
            target_host,
            target_port,
        } => {
            let resp = match start_peer_port_forward(
                registry.clone(),
                reverse_targets.clone(),
                peer_bridges.clone(),
                listen_client_id,
                listen_port,
                target_client_id,
                target_host,
                target_port,
                activity.clone(),
                ui_dirty.clone(),
            )
            .await
            {
                Ok(summary) => ControllerResponse::Ok(summary),
                Err(e) => ControllerResponse::Err(e.to_string()),
            };
            write_controller_response(&mut send, &resp).await?;
            let _ = send.finish();
        }
        ControllerRequest::StartPeerSocksProxy {
            listen_client_id,
            listen_port,
            exit_client_id,
        } => {
            let resp = match start_peer_socks_proxy(
                registry.clone(),
                reverse_targets.clone(),
                peer_bridges.clone(),
                listen_client_id,
                listen_port,
                exit_client_id,
                activity.clone(),
                ui_dirty.clone(),
            )
            .await
            {
                Ok(summary) => ControllerResponse::Ok(summary),
                Err(e) => ControllerResponse::Err(e.to_string()),
            };
            write_controller_response(&mut send, &resp).await?;
            let _ = send.finish();
        }
        ControllerRequest::StopPeerBridge { bridge_id } => {
            let resp = if let Some(entry) = peer_bridges.stop(bridge_id) {
                reverse_targets.remove(&bridge_id);
                ui_dirty.store(true, Ordering::Release);
                activity.push(
                    ActivityLevel::Info,
                    format!(
                        "Puente entre dispositivos #{} detenido ({} -> {})",
                        bridge_id, entry.listen_hostname, entry.target_hostname
                    ),
                );
                ControllerResponse::Ok(format!("Puente #{} detenido", bridge_id))
            } else {
                ControllerResponse::Err(format!("Puente #{} no encontrado", bridge_id))
            };
            write_controller_response(&mut send, &resp).await?;
            let _ = send.finish();
        }
        ControllerRequest::ListPeerBridges => {
            let list = peer_bridges.list_summaries();
            write_controller_response(&mut send, &ControllerResponse::PeerBridges(list)).await?;
            let _ = send.finish();
        }
    }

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
            if let Some(mut entry) = session_on(&registry, client_id, &conn) {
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
    reverse_targets.insert(tunnel_id, ReverseTarget::LocalServerPort(local_server_port));

    let (stop_tx, mut stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        tokio::select! {
            _ = stop_rx.changed() => {},
            _ = conn.closed() => {},
            _ = recv.read_chunk(1) => {},
        }
        reverse_targets.remove(&tunnel_id);
        let _ = send.finish();
        let _ = recv.stop(0u32.into());
    });

    Ok((bound_port, stop_tx))
}

/// Copia un archivo directamente de un Dispositivo A a un Dispositivo B transmitiendo
/// en chunks de 64 KB por QUIC sin escribir archivos temporales en el servidor.
#[allow(clippy::too_many_arguments)]
pub async fn copy_file_between_clients(
    source_conn: Connection,
    source_hostname: String,
    source_rel_path: String,
    dest_conn: Connection,
    dest_hostname: String,
    dest_rel_dir: String,
    status_out: Arc<Mutex<Option<String>>>,
    activity: ActivityLog,
) -> Result<String> {
    // 1) Abrir stream de descarga en el origen
    let (mut src_send, mut src_recv) = source_conn.open_bi().await?;
    send_stream_header(
        &mut src_send,
        &StreamRequest::FileDownload {
            rel_path: source_rel_path.clone(),
        },
    )
    .await?;
    src_send.finish()?;

    let mut meta_len_buf = [0u8; 4];
    src_recv.read_exact(&mut meta_len_buf).await?;
    let meta_len = u32::from_be_bytes(meta_len_buf) as usize;
    if meta_len == 0 || meta_len > MAX_UPLOAD_ACK_BYTES {
        anyhow::bail!("Metadatos de origen inválidos");
    }
    let mut meta_buf = vec![0u8; meta_len];
    src_recv.read_exact(&mut meta_buf).await?;
    let (filename, size) = match bincode::deserialize::<FileDownloadMeta>(&meta_buf)? {
        FileDownloadMeta::Ok { filename, size } => (filename, size),
        FileDownloadMeta::Err(e) => anyhow::bail!("Origen ({}): {}", source_hostname, e),
    };

    // 2) Abrir stream de subida en el destino
    let (mut dst_send, mut dst_recv) = dest_conn.open_bi().await?;
    send_stream_header(
        &mut dst_send,
        &StreamRequest::FileUploadTo {
            rel_dir: dest_rel_dir.clone(),
            filename: filename.clone(),
            size,
        },
    )
    .await?;

    if let Ok(mut st) = status_out.lock() {
        *st = Some(format!(
            "Copiando {} ({}) de {} → {}...",
            filename,
            format_bytes(size),
            source_hostname,
            dest_hostname
        ));
    }

    // 3) Pipe chunk-a-chunk en RAM constante (64 KB)
    let mut buf = vec![0u8; UPLOAD_CHUNK_SIZE];
    let mut copied: u64 = 0;
    let mut last_ui_update = Instant::now();
    while copied < size {
        let remaining = (size - copied) as usize;
        let to_read = remaining.min(buf.len());
        match src_recv.read(&mut buf[..to_read]).await? {
            None => break,
            Some(0) => continue,
            Some(n) => {
                dst_send.write_all(&buf[..n]).await?;
                copied += n as u64;
                if last_ui_update.elapsed() >= Duration::from_millis(120) {
                    last_ui_update = Instant::now();
                    let pct = if size == 0 {
                        100
                    } else {
                        ((copied * 100) / size).min(100)
                    };
                    if let Ok(mut st) = status_out.lock() {
                        *st = Some(format!(
                            "Copiando {} ({} → {})... {}% ({}/{})",
                            filename,
                            source_hostname,
                            dest_hostname,
                            pct,
                            format_bytes(copied),
                            format_bytes(size)
                        ));
                    }
                }
            }
        }
    }
    dst_send.finish()?;

    if copied != size {
        anyhow::bail!(
            "Transferencia incompleta ({} de {} bytes)",
            copied,
            size
        );
    }

    // 4) Leer confirmación de escritura del destino
    let mut ack_len_buf = [0u8; 4];
    dst_recv.read_exact(&mut ack_len_buf).await?;
    let ack_len = u32::from_be_bytes(ack_len_buf) as usize;
    if ack_len == 0 || ack_len > MAX_UPLOAD_ACK_BYTES {
        anyhow::bail!("Confirmación inválida del destino");
    }
    let mut ack_buf = vec![0u8; ack_len];
    dst_recv.read_exact(&mut ack_buf).await?;
    match bincode::deserialize::<FileUploadAck>(&ack_buf)? {
        FileUploadAck::Ok { saved_path, bytes } => {
            let msg = format!(
                "Copiado {} ({}) de {} → {} ({})",
                filename,
                format_bytes(bytes),
                source_hostname,
                dest_hostname,
                saved_path
            );
            activity.push(ActivityLevel::Success, msg.clone());
            if let Ok(mut st) = status_out.lock() {
                *st = Some(msg.clone());
            }
            Ok(msg)
        }
        FileUploadAck::Err(e) => anyhow::bail!("Destino ({}): {}", dest_hostname, e),
    }
}

/// Crea un reenvío de puerto TCP entre dos dispositivos conectados:
/// Dispositivo A (127.0.0.1:<listen_port>) → Servidor → Dispositivo B (<target_host>:<target_port>)
#[allow(clippy::too_many_arguments)]
pub async fn start_peer_port_forward(
    registry: ClientRegistry,
    reverse_targets: ReverseTargetMap,
    peer_bridges: PeerBridgeManager,
    listen_client_id: Uuid,
    listen_port: u16,
    target_client_id: Uuid,
    target_host: String,
    target_port: u16,
    activity: ActivityLog,
    ui_dirty: Arc<AtomicBool>,
) -> Result<String> {
    if listen_client_id == target_client_id {
        anyhow::bail!("Selecciona dos dispositivos diferentes para el puente");
    }
    if target_port == 0 {
        anyhow::bail!("El puerto destino debe ser mayor que 0");
    }
    let (listen_conn, listen_hostname) = registry
        .get(&listen_client_id)
        .map(|e| (e.conn.clone(), e.info.hostname.clone()))
        .ok_or_else(|| anyhow::anyhow!("Dispositivo de escucha no conectado"))?;
    let target_hostname = registry
        .get(&target_client_id)
        .map(|e| e.info.hostname.clone())
        .ok_or_else(|| anyhow::anyhow!("Dispositivo destino no conectado"))?;

    let bridge_id = peer_bridges.alloc_id();
    let (mut send, mut recv) = listen_conn.open_bi().await?;
    send_stream_header(
        &mut send,
        &StreamRequest::ReversePortForward {
            tunnel_id: bridge_id,
            remote_listen_port: listen_port,
        },
    )
    .await?;

    let mut reply = [0u8; 3];
    recv.read_exact(&mut reply).await?;
    if reply[0] != 0x00 {
        anyhow::bail!(
            "{} no pudo abrir el puerto local {}",
            listen_hostname,
            listen_port
        );
    }
    let bound_port = u16::from_be_bytes([reply[1], reply[2]]);

    reverse_targets.insert(
        bridge_id,
        ReverseTarget::PeerPort {
            target_client_id,
            remote_host: target_host.clone(),
            remote_port: target_port,
        },
    );

    let (stop_tx, mut stop_rx) = watch::channel(false);
    peer_bridges.entries.insert(
        bridge_id,
        PeerBridgeEntry {
            id: bridge_id,
            listen_client_id,
            listen_hostname: listen_hostname.clone(),
            listen_port: bound_port,
            target_client_id,
            target_hostname: target_hostname.clone(),
            kind: PeerBridgeKind::PortForward {
                target_host: target_host.clone(),
                target_port,
            },
            shutdown_tx: stop_tx,
        },
    );
    ui_dirty.store(true, Ordering::Release);

    let rev_cleanup = reverse_targets.clone();
    let pb_cleanup = peer_bridges.clone();
    let dirty_cleanup = ui_dirty.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = stop_rx.changed() => {},
            _ = listen_conn.closed() => {},
            _ = recv.read_chunk(1) => {},
        }
        rev_cleanup.remove(&bridge_id);
        pb_cleanup.entries.remove(&bridge_id);
        dirty_cleanup.store(true, Ordering::Release);
        let _ = send.finish();
        let _ = recv.stop(0u32.into());
    });

    let msg = format!(
        "Puerto P2P #{}: {}:{} → {} ({}:{})",
        bridge_id, listen_hostname, bound_port, target_hostname, target_host, target_port
    );
    activity.push(ActivityLevel::Success, msg.clone());
    Ok(msg)
}

/// Crea un Proxy SOCKS5 entre dos dispositivos conectados:
/// Dispositivo A (SOCKS5 en 127.0.0.1:<listen_port>) → Servidor → Internet/LAN de Dispositivo B
#[allow(clippy::too_many_arguments)]
pub async fn start_peer_socks_proxy(
    registry: ClientRegistry,
    reverse_targets: ReverseTargetMap,
    peer_bridges: PeerBridgeManager,
    listen_client_id: Uuid,
    listen_port: u16,
    exit_client_id: Uuid,
    activity: ActivityLog,
    ui_dirty: Arc<AtomicBool>,
) -> Result<String> {
    if listen_client_id == exit_client_id {
        anyhow::bail!("Selecciona dos dispositivos diferentes para el proxy entre dispositivos");
    }
    let (listen_conn, listen_hostname) = registry
        .get(&listen_client_id)
        .map(|e| (e.conn.clone(), e.info.hostname.clone()))
        .ok_or_else(|| anyhow::anyhow!("Dispositivo de escucha no conectado"))?;
    let exit_hostname = registry
        .get(&exit_client_id)
        .map(|e| e.info.hostname.clone())
        .ok_or_else(|| anyhow::anyhow!("Dispositivo de salida no conectado"))?;

    let bridge_id = peer_bridges.alloc_id();
    let (mut send, mut recv) = listen_conn.open_bi().await?;
    send_stream_header(
        &mut send,
        &StreamRequest::ReversePortForward {
            tunnel_id: bridge_id,
            remote_listen_port: listen_port,
        },
    )
    .await?;

    let mut reply = [0u8; 3];
    recv.read_exact(&mut reply).await?;
    if reply[0] != 0x00 {
        anyhow::bail!(
            "{} no pudo abrir el puerto SOCKS5 {}",
            listen_hostname,
            listen_port
        );
    }
    let bound_port = u16::from_be_bytes([reply[1], reply[2]]);

    reverse_targets.insert(
        bridge_id,
        ReverseTarget::PeerSocksProxy {
            target_client_id: exit_client_id,
        },
    );

    let (stop_tx, mut stop_rx) = watch::channel(false);
    peer_bridges.entries.insert(
        bridge_id,
        PeerBridgeEntry {
            id: bridge_id,
            listen_client_id,
            listen_hostname: listen_hostname.clone(),
            listen_port: bound_port,
            target_client_id: exit_client_id,
            target_hostname: exit_hostname.clone(),
            kind: PeerBridgeKind::Socks5Proxy,
            shutdown_tx: stop_tx,
        },
    );
    ui_dirty.store(true, Ordering::Release);

    let rev_cleanup = reverse_targets.clone();
    let pb_cleanup = peer_bridges.clone();
    let dirty_cleanup = ui_dirty.clone();
    tokio::spawn(async move {
        tokio::select! {
            _ = stop_rx.changed() => {},
            _ = listen_conn.closed() => {},
            _ = recv.read_chunk(1) => {},
        }
        rev_cleanup.remove(&bridge_id);
        pb_cleanup.entries.remove(&bridge_id);
        dirty_cleanup.store(true, Ordering::Release);
        let _ = send.finish();
        let _ = recv.stop(0u32.into());
    });

    let msg = format!(
        "Proxy SOCKS5 P2P #{}: {}:{} → salida por {}",
        bridge_id, listen_hostname, bound_port, exit_hostname
    );
    activity.push(ActivityLevel::Success, msg.clone());
    Ok(msg)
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
            if let Some(mut entry) = session_on(&registry, client_id, &conn) {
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
            if let Some(mut entry) = session_on(&registry, client_id, &conn) {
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
        if let Some(mut entry) = session_on(&registry, client_id, &conn) {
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
                let _ = handle_socks5_stream(socket, c, conn_stop).await;
            });
        }
    });

    Ok((addr, stop_tx))
}

async fn handle_socks5_stream<S: AsyncRead + AsyncWrite + Unpin>(
    mut socket: S,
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

#[cfg(test)]
mod mesh_tests {
    use super::*;
    use crate::tls::ServerTlsIdentity;
    use dashmap::DashMap;
    use protocol::{ClientInfo, FileEntry, VideoFrame};
    use noq::Endpoint;
    use rustls::pki_types::CertificateDer;

    #[derive(Debug)]
    struct TrustPinned(Vec<u8>);
    impl rustls::client::danger::ServerCertVerifier for TrustPinned {
        fn verify_server_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &rustls::pki_types::ServerName<'_>,
            _: &[u8],
            _: rustls::pki_types::UnixTime,
        ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            if end_entity.as_ref() == self.0.as_slice() {
                Ok(rustls::client::danger::ServerCertVerified::assertion())
            } else {
                Err(rustls::Error::General("cert mismatch".into()))
            }
        }
        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &rustls::DigitallySignedStruct,
        ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error>
        {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &rustls::DigitallySignedStruct,
        ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error>
        {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    async fn spawn_mock_client(
        server_addr: SocketAddr,
        cert_der: Vec<u8>,
        token: String,
        name: &str,
        shared_dir: PathBuf,
    ) -> Result<(Uuid, Connection)> {
        let mut tls = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(TrustPinned(cert_der)))
            .with_no_client_auth();
        tls.alpn_protocols = vec![];
        let qcfg = noq::ClientConfig::new(Arc::new(
            noq::crypto::rustls::QuicClientConfig::try_from(tls)?,
        ));
        let mut ep = Endpoint::client("127.0.0.1:0".parse()?)?;
        ep.set_default_client_config(qcfg);
        let conn = ep.connect(server_addr, "localhost")?.await?;

        let id = Uuid::new_v4();
        let (mut send, mut recv) = conn.open_bi().await?;
        let reg = bincode::serialize(&ControlMessage::RegisterV2 {
            protocol_version: PROTOCOL_VERSION,
            info: ClientInfo {
                id,
                hostname: name.to_string(),
                os: "linux".to_string(),
            },
            token: Some(token),
        })?;
        send.write_all(&reg).await?;
        send.finish()?;
        let ack_buf = recv.read_to_end(4096).await?;
        let ack: ControlMessage = bincode::deserialize(&ack_buf)?;
        assert!(matches!(ack, ControlMessage::Registered { .. }));

        let c_loop = conn.clone();
        let dir = shared_dir.clone();
        tokio::spawn(async move {
            while let Ok((mut s, mut r)) = c_loop.accept_bi().await {
                let c_inner = c_loop.clone();
                let dir_inner = dir.clone();
                tokio::spawn(async move {
                    let mut lb = [0u8; 4];
                    if r.read_exact(&mut lb).await.is_err() {
                        return;
                    }
                    let mut hb = vec![0u8; u32::from_be_bytes(lb) as usize];
                    if r.read_exact(&mut hb).await.is_err() {
                        return;
                    }
                    let Ok(req) = bincode::deserialize::<StreamRequest>(&hb) else {
                        return;
                    };
                    match req {
                        StreamRequest::FileDownload { rel_path } => {
                            let path = dir_inner.join(&rel_path);
                            let data = tokio::fs::read(&path).await.unwrap();
                            let meta = bincode::serialize(&FileDownloadMeta::Ok {
                                filename: rel_path,
                                size: data.len() as u64,
                            })
                            .unwrap();
                            let _ = s.write_all(&(meta.len() as u32).to_be_bytes()).await;
                            let _ = s.write_all(&meta).await;
                            let _ = s.write_all(&data).await;
                            let _ = s.finish();
                        }
                        StreamRequest::FileUploadTo {
                            filename, size, ..
                        } => {
                            let data = r.read_to_end(1024 * 1024).await.unwrap();
                            assert_eq!(data.len() as u64, size);
                            let dst = dir_inner.join(&filename);
                            tokio::fs::write(&dst, &data).await.unwrap();
                            let ack = bincode::serialize(&FileUploadAck::Ok {
                                saved_path: dst.display().to_string(),
                                bytes: size,
                            })
                            .unwrap();
                            let _ = s.write_all(&(ack.len() as u32).to_be_bytes()).await;
                            let _ = s.write_all(&ack).await;
                            let _ = s.finish();
                        }
                        StreamRequest::SocksConnect { host, port } => {
                            match TcpStream::connect((host.as_str(), port)).await {
                                Ok(mut tcp) => {
                                    let _ = s.write_all(&[0x00]).await;
                                    let mut q = tokio::io::join(r, s);
                                    let _ = tokio::io::copy_bidirectional(&mut tcp, &mut q).await;
                                }
                                Err(_) => {
                                    let _ = s.write_all(&[0x01]).await;
                                    let _ = s.finish();
                                }
                            }
                        }
                        StreamRequest::ReversePortForward {
                            tunnel_id,
                            remote_listen_port,
                        } => {
                            let listener = TcpListener::bind(("127.0.0.1", remote_listen_port))
                                .await
                                .unwrap();
                            let bound = listener.local_addr().unwrap().port();
                            let mut rep = [0u8; 3];
                            rep[0] = 0x00;
                            rep[1..3].copy_from_slice(&bound.to_be_bytes());
                            let _ = s.write_all(&rep).await;
                            loop {
                                let acc = tokio::select! {
                                    res = listener.accept() => res,
                                    _ = r.read_chunk(1) => break,
                                };
                                let Ok((mut tcp, _)) = acc else { break };
                                let c2 = c_inner.clone();
                                tokio::spawn(async move {
                                    if let Ok((mut rs, rr)) = c2.open_bi().await {
                                        let hdr = bincode::serialize(
                                            &ClientStreamRequest::ReverseConnect { tunnel_id },
                                        )
                                        .unwrap();
                                        let _ = rs
                                            .write_all(&(hdr.len() as u32).to_be_bytes())
                                            .await;
                                        let _ = rs.write_all(&hdr).await;
                                        let mut q = tokio::io::join(rr, rs);
                                        let _ =
                                            tokio::io::copy_bidirectional(&mut tcp, &mut q).await;
                                    }
                                });
                            }
                        }
                        StreamRequest::RemoteDesktop => {
                            let frame = VideoFrame {
                                width: 16,
                                height: 16,
                                monitor_index: 0,
                                monitor_count: 1,
                                jpeg_data: vec![0xFF, 0xD8, 0xFF, 0xD9],
                                tiles: vec![],
                            };
                            let enc = bincode::serialize(&frame).unwrap();
                            let _ = s.write_all(&(enc.len() as u32).to_be_bytes()).await;
                            let _ = s.write_all(&enc).await;
                            let _ = r.read_chunk(1).await;
                        }
                        StreamRequest::FileList { .. } => {
                            let resp = FileListResponse::Ok {
                                rel_path: String::new(),
                                entries: vec![FileEntry {
                                    name: "sample.bin".into(),
                                    is_dir: false,
                                    size: 10,
                                    modified_secs: 0,
                                }],
                            };
                            let enc = bincode::serialize(&resp).unwrap();
                            let _ = s.write_all(&(enc.len() as u32).to_be_bytes()).await;
                            let _ = s.write_all(&enc).await;
                            let _ = s.finish();
                        }
                        _ => {}
                    }
                });
            }
        });

        Ok((id, conn))
    }

    #[tokio::test]
    async fn multi_device_mesh_file_copy_port_forward_socks_and_concurrent_rdp() -> Result<()> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let tmp = tempfile::TempDir::new()?;
        let tls_id = Arc::new(ServerTlsIdentity::load_or_generate(Some(tmp.path()))?);
        let server_cfg = tls_id.build_quic_config()?;
        let ep = Endpoint::server(server_cfg, "127.0.0.1:0".parse()?)?;
        let server_addr = ep.local_addr()?;

        let registry: ClientRegistry = Arc::new(DashMap::new());
        let pending: PendingRegistry = Arc::new(DashMap::new());
        let rev_targets: ReverseTargetMap = Arc::new(DashMap::new());
        let peer_bridges = PeerBridgeManager::new();
        let auth_store = Arc::new(AuthStore::load_or_init());
        let token = auth_store.token();
        let settings = Arc::new(SettingsStore::load_or_default(Some(tmp.path().to_path_buf())));
        let ui_dirty = Arc::new(AtomicBool::new(false));
        let activity = ActivityLog::new(ui_dirty.clone());
        let handle = tokio::runtime::Handle::current();

        let accept_reg = registry.clone();
        let accept_pend = pending.clone();
        let accept_rev = rev_targets.clone();
        let accept_pb = peer_bridges.clone();
        let accept_auth = auth_store.clone();
        let accept_set = settings.clone();
        let accept_act = activity.clone();
        let accept_dirty = ui_dirty.clone();
        let accept_handle = handle.clone();
        tokio::spawn(async move {
            while let Some(inc) = ep.accept().await {
                let r = accept_reg.clone();
                let p = accept_pend.clone();
                let rv = accept_rev.clone();
                let pb = accept_pb.clone();
                let a = accept_auth.clone();
                let s = accept_set.clone();
                let ac = accept_act.clone();
                let d = accept_dirty.clone();
                let h = accept_handle.clone();
                tokio::spawn(async move {
                    if let Ok(c) = inc.await {
                        let _ = handle_client_session(c, r, p, rv, pb, a, s, ac, d, h).await;
                    }
                });
            }
        });

        let dir_a = tmp.path().join("dev_a");
        let dir_b = tmp.path().join("dev_b");
        let dir_c = tmp.path().join("dev_c");
        std::fs::create_dir_all(&dir_a)?;
        std::fs::create_dir_all(&dir_b)?;
        std::fs::create_dir_all(&dir_c)?;
        std::fs::write(dir_a.join("payload.txt"), b"direct-peer-to-peer-file-copy!")?;

        let (id_a, _ca) = spawn_mock_client(
            server_addr,
            tls_id.cert_der.clone(),
            token.clone(),
            "Device-A",
            dir_a.clone(),
        )
        .await?;
        let (id_b, _cb) = spawn_mock_client(
            server_addr,
            tls_id.cert_der.clone(),
            token.clone(),
            "Device-B",
            dir_b.clone(),
        )
        .await?;
        let (id_c, _cc) = spawn_mock_client(
            server_addr,
            tls_id.cert_der.clone(),
            token.clone(),
            "Device-C",
            dir_c.clone(),
        )
        .await?;

        for _ in 0..40 {
            if registry.len() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(registry.len(), 3);

        // 1) Direct Device-A -> Device-B File Copy
        let conn_a = registry.get(&id_a).unwrap().conn.clone();
        let conn_b = registry.get(&id_b).unwrap().conn.clone();
        let conn_c = registry.get(&id_c).unwrap().conn.clone();
        let status_out = Arc::new(Mutex::new(None));
        let copy_msg = copy_file_between_clients(
            conn_a.clone(),
            "Device-A".into(),
            "payload.txt".into(),
            conn_b.clone(),
            "Device-B".into(),
            String::new(),
            status_out,
            activity.clone(),
        )
        .await?;
        assert!(copy_msg.contains("payload.txt"));
        assert_eq!(
            std::fs::read(dir_b.join("payload.txt"))?,
            b"direct-peer-to-peer-file-copy!"
        );

        // Echo TCP service reachable from Device-B
        let echo_listener = TcpListener::bind("127.0.0.1:0").await?;
        let echo_port = echo_listener.local_addr()?.port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = echo_listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    if let Ok(n) = sock.read(&mut buf).await {
                        let _ = sock.write_all(&buf[..n]).await;
                    }
                });
            }
        });

        // 2) Device-A -> Device-B Peer TCP Port Forward
        start_peer_port_forward(
            registry.clone(),
            rev_targets.clone(),
            peer_bridges.clone(),
            id_a,
            0,
            id_b,
            "127.0.0.1".to_string(),
            echo_port,
            activity.clone(),
            ui_dirty.clone(),
        )
        .await?;
        let fwd_bridge = peer_bridges
            .list_summaries()
            .into_iter()
            .find(|b| matches!(b.kind, PeerBridgeKind::PortForward { .. }))
            .unwrap();
        let mut p2p_tcp = TcpStream::connect(("127.0.0.1", fwd_bridge.listen_port)).await?;
        p2p_tcp.write_all(b"mesh-port-ping").await?;
        let mut reply = [0u8; 14];
        p2p_tcp.read_exact(&mut reply).await?;
        assert_eq!(&reply, b"mesh-port-ping");

        // 3) Device-A -> Device-B Peer SOCKS5 Proxy
        start_peer_socks_proxy(
            registry.clone(),
            rev_targets.clone(),
            peer_bridges.clone(),
            id_a,
            0,
            id_b,
            activity.clone(),
            ui_dirty.clone(),
        )
        .await?;
        let socks_bridge = peer_bridges
            .list_summaries()
            .into_iter()
            .find(|b| matches!(b.kind, PeerBridgeKind::Socks5Proxy))
            .unwrap();
        let mut socks = TcpStream::connect(("127.0.0.1", socks_bridge.listen_port)).await?;
        socks.write_all(&[0x05, 0x01, 0x00]).await?;
        let mut auth_rep = [0u8; 2];
        socks.read_exact(&mut auth_rep).await?;
        assert_eq!(auth_rep, [0x05, 0x00]);
        let mut req = vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1];
        req.extend_from_slice(&echo_port.to_be_bytes());
        socks.write_all(&req).await?;
        let mut conn_rep = [0u8; 10];
        socks.read_exact(&mut conn_rep).await?;
        assert_eq!(conn_rep[1], 0x00);
        socks.write_all(b"mesh-socks-ok").await?;
        let mut socks_echo = [0u8; 13];
        socks.read_exact(&mut socks_echo).await?;
        assert_eq!(&socks_echo, b"mesh-socks-ok");

        // 4) 3 Simultaneous Remote Desktop streams (Device-A, Device-B, Device-C at the same time)
        for conn in [conn_a, conn_b, conn_c] {
            let (mut s, mut r) = conn.open_bi().await?;
            send_stream_header(&mut s, &StreamRequest::RemoteDesktop).await?;
            let mut lb = [0u8; 4];
            r.read_exact(&mut lb).await?;
            let mut fb = vec![0u8; u32::from_be_bytes(lb) as usize];
            r.read_exact(&mut fb).await?;
            let vf: VideoFrame = bincode::deserialize(&fb)?;
            assert_eq!(vf.width, 16);
            assert_eq!(vf.jpeg_data, vec![0xFF, 0xD8, 0xFF, 0xD9]);
        }

        // Stop both peer bridges cleanly
        peer_bridges.stop(fwd_bridge.id);
        peer_bridges.stop(socks_bridge.id);
        assert!(peer_bridges.list_summaries().is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn an_old_connection_does_not_remove_the_session_that_replaced_it() -> Result<()> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let tmp = tempfile::TempDir::new()?;
        let tls_id = ServerTlsIdentity::load_or_generate(Some(tmp.path()))?;
        let ep = Endpoint::server(tls_id.build_quic_config()?, "127.0.0.1:0".parse()?)?;
        let addr = ep.local_addr()?;
        let registry: ClientRegistry = Arc::new(DashMap::new());
        let pending: PendingRegistry = Arc::new(DashMap::new());
        let auth_store = Arc::new(AuthStore::load_or_init());
        let token = auth_store.token();
        let dirty = Arc::new(AtomicBool::new(false));
        let activity = ActivityLog::new(dirty.clone());
        let settings = Arc::new(SettingsStore::load_or_default(Some(
            tmp.path().to_path_buf(),
        )));
        settings.update(|s| s.auto_start_clipboard = true);
        let peer_bridges = PeerBridgeManager::new();

        let (reg, pend, bridges) = (registry.clone(), pending.clone(), peer_bridges.clone());
        tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let Ok(conn) = incoming.await else { continue };
                tokio::spawn(handle_client_session(
                    conn,
                    reg.clone(),
                    pend.clone(),
                    Arc::new(DashMap::new()),
                    bridges.clone(),
                    auth_store.clone(),
                    settings.clone(),
                    activity.clone(),
                    dirty.clone(),
                    tokio::runtime::Handle::current(),
                ));
            }
        });

        let mut roots = rustls::RootCertStore::empty();
        roots.add(tls_id.cert_der.clone().into())?;
        let mut endpoint = Endpoint::client("127.0.0.1:0".parse()?)?;
        endpoint.set_default_client_config(noq::ClientConfig::with_root_certificates(Arc::new(
            roots,
        ))?);
        let register = |id: Uuid, token: String| {
            let endpoint = endpoint.clone();
            async move {
                let conn = endpoint.connect(addr, "localhost")?.await?;
                let (mut send, recv) = conn.open_bi().await?;
                let message = ControlMessage::RegisterV2 {
                    protocol_version: PROTOCOL_VERSION,
                    info: ClientInfo {
                        id,
                        hostname: "macbook-air".into(),
                        os: "macos".into(),
                    },
                    token: Some(token),
                };
                send.write_all(&bincode::serialize(&message)?).await?;
                send.finish()?;
                Ok::<_, anyhow::Error>((conn, recv))
            }
        };
        let add_bridge = |client: Uuid| {
            let bridge = peer_bridges.alloc_id();
            peer_bridges.entries.insert(
                bridge,
                PeerBridgeEntry {
                    id: bridge,
                    listen_client_id: client,
                    listen_hostname: "macbook-air".into(),
                    listen_port: 1080,
                    target_client_id: Uuid::new_v4(),
                    target_hostname: "desktop".into(),
                    kind: PeerBridgeKind::Socks5Proxy,
                    shutdown_tx: watch::channel(false).0,
                },
            );
            bridge
        };
        let clipboard_on = |id: &Uuid| registry.get(id).is_some_and(|s| s.clipboard_sync.is_some());
        let settle = || tokio::time::sleep(Duration::from_millis(300));

        let id = Uuid::new_v4();
        let (first, mut reply) = register(id, token.clone()).await?;
        reply.read_to_end(4096).await?;
        settle().await;
        assert!(clipboard_on(&id));
        let old_bridge = add_bridge(id);
        let (second, mut reply) = register(id, token).await?;
        reply.read_to_end(4096).await?;
        settle().await;
        assert!(
            !peer_bridges.entries.contains_key(&old_bridge),
            "a dead bridge stayed listed"
        );
        assert!(
            clipboard_on(&id),
            "the old session turned off the new one's clipboard"
        );
        let new_bridge = add_bridge(id);
        first.close(0u32.into(), b"");
        settle().await;
        assert!(registry.contains_key(&id), "the new session was removed");
        assert!(
            clipboard_on(&id),
            "the old connection turned off the new session's clipboard"
        );
        assert!(
            peer_bridges.entries.contains_key(&new_bridge),
            "the new bridge was stopped"
        );
        second.close(0u32.into(), b"");
        settle().await;
        assert!(
            !registry.contains_key(&id),
            "a closed session stayed listed"
        );
        assert!(
            !peer_bridges.entries.contains_key(&new_bridge),
            "a dead bridge stayed listed"
        );

        let id = Uuid::new_v4();
        let (first, _reply) = register(id, "wrong".into()).await?;
        settle().await;
        let (second, _reply) = register(id, "wrong".into()).await?;
        settle().await;
        assert!(pending.contains_key(&id), "the new request was removed");
        first.close(0u32.into(), b"");
        second.close(0u32.into(), b"");
        settle().await;
        assert!(
            !pending.contains_key(&id),
            "an abandoned request stayed listed"
        );
        Ok(())
    }

    #[tokio::test]
    async fn discovery_keeps_answering_after_a_closed_client_and_an_oversized_packet() -> Result<()>
    {
        let sock = UdpSocket::bind("127.0.0.1:0").await?;
        let addr = sock.local_addr()?;
        tokio::spawn(async move { answer_discovery(sock, b"reply").await });
        let ask = || async move {
            let client = UdpSocket::bind("127.0.0.1:0").await?;
            client.send_to(DISCOVERY_MAGIC, addr).await?;
            let mut buf = [0u8; 16];
            let (n, _) =
                tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf)).await??;
            Ok::<_, anyhow::Error>(buf[..n].to_vec())
        };
        assert_eq!(ask().await?, b"reply");

        let gone = std::net::UdpSocket::bind("127.0.0.1:0")?;
        gone.send_to(DISCOVERY_MAGIC, addr)?;
        drop(gone);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            ask().await.ok().as_deref(),
            Some(&b"reply"[..]),
            "closed client"
        );

        std::net::UdpSocket::bind("127.0.0.1:0")?.send_to(&[0; 300], addr)?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            ask().await.ok().as_deref(),
            Some(&b"reply"[..]),
            "oversized packet"
        );
        Ok(())
    }

    #[tokio::test]
    async fn busy_quic_port_is_reported_and_retried() -> Result<()> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = tempfile::tempdir()?;
        let config = crate::tls::ServerTlsIdentity::load_or_generate(Some(dir.path()))?
            .build_quic_config()?;
        let other_server = std::net::UdpSocket::bind("0.0.0.0:0")?;
        let port = other_server.local_addr()?.port();
        let dirty = Arc::new(AtomicBool::new(false));
        let status = ListenerStatus::new(dirty.clone());
        let activity = ActivityLog::new(dirty);

        let bind = bind_quic_endpoint(
            config,
            port,
            &status,
            &activity,
            Duration::from_millis(20),
        );
        tokio::pin!(bind);
        assert!(tokio::time::timeout(Duration::from_millis(200), &mut bind)
            .await
            .is_err());
        assert!(matches!(
            status.get(),
            ListenerState::Failed {
                port_in_use: true,
                ..
            }
        ));
        assert_eq!(activity.snapshot().len(), 1, "retries are not logged again");

        drop(other_server);
        let endpoint = tokio::time::timeout(Duration::from_secs(5), bind).await?;
        assert_eq!(endpoint.local_addr()?.port(), port);
        Ok(())
    }
}
