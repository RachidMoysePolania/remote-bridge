use crate::transport::{connect_quic_target, QuicLink};
use anyhow::Result;
use image::{codecs::jpeg::JpegEncoder, RgbImage};
use protocol::{
    ClientInfo, ClientStreamRequest, ClipboardMessage, ControlMessage, ControllerRequest,
    ControllerResponse, FileDownloadMeta, FileEntry, FileListResponse, FileUploadAck, InputEvent,
    MouseBtn, PeerBridgeSummary, PowerCommand, RdpQuality, RemoteClientSummary, SpecialKey,
    StreamRequest, SystemTelemetry, TerminalInput, TerminalOutput, VideoFrame, PROTOCOL_VERSION,
};
use quinn::{Connection, RecvStream, SendStream};
use serde::Serialize;
use std::{
    fs,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, watch},
};
use uuid::Uuid;

const UPLOAD_CHUNK_SIZE: usize = 64 * 1024;
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_CLIPBOARD_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Serialize, Default)]
pub struct MobileStatus {
    pub client_connected: bool,
    pub controller_connected: bool,
    pub target: String,
    pub fingerprint: Option<String>,
    pub last_error: Option<String>,
    pub terminal_active: bool,
    pub rdp_active: bool,
}

struct ActiveTerminal {
    input_tx: mpsc::Sender<TerminalInput>,
    output_buf: Arc<Mutex<String>>,
    stop_tx: watch::Sender<bool>,
}

struct ActiveRdp {
    input_tx: mpsc::Sender<InputEvent>,
    latest_jpeg: Arc<Mutex<Option<Vec<u8>>>>,
    stop_tx: watch::Sender<bool>,
}

pub struct MobileBridgeEngine {
    rt: tokio::runtime::Runtime,
    data_dir: PathBuf,
    shared_dir: PathBuf,
    device_name: String,
    os_name: String,
    client_id: Uuid,
    status: Arc<Mutex<MobileStatus>>,
    last_seen_fp: Arc<Mutex<Option<String>>>,
    telemetry: Arc<Mutex<SystemTelemetry>>,
    incoming_clipboard: Arc<Mutex<Option<String>>>,
    outgoing_clipboard_tx: Arc<Mutex<Option<mpsc::Sender<String>>>>,
    client_stop_tx: Mutex<Option<watch::Sender<bool>>>,
    controller_link: Mutex<Option<QuicLink>>,
    terminal: Mutex<Option<ActiveTerminal>>,
    rdp: Mutex<Option<ActiveRdp>>,
}

impl MobileBridgeEngine {
    pub fn new(data_dir: PathBuf, shared_dir: PathBuf, device_name: String, os_name: String) -> Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let _ = fs::create_dir_all(&data_dir);
        let _ = fs::create_dir_all(&shared_dir);

        let id_path = data_dir.join("mobile_client_id.txt");
        let client_id = fs::read_to_string(&id_path)
            .ok()
            .and_then(|s| Uuid::parse_str(s.trim()).ok())
            .unwrap_or_else(|| {
                let id = Uuid::new_v4();
                let _ = fs::write(&id_path, id.to_string());
                id
            });

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;

        Ok(Self {
            rt,
            data_dir,
            shared_dir,
            device_name,
            os_name,
            client_id,
            status: Arc::new(Mutex::new(MobileStatus::default())),
            last_seen_fp: Arc::new(Mutex::new(None)),
            telemetry: Arc::new(Mutex::new(SystemTelemetry::default())),
            incoming_clipboard: Arc::new(Mutex::new(None)),
            outgoing_clipboard_tx: Arc::new(Mutex::new(None)),
            client_stop_tx: Mutex::new(None),
            controller_link: Mutex::new(None),
            terminal: Mutex::new(None),
            rdp: Mutex::new(None),
        })
    }

    pub fn connect(
        &self,
        target: &str,
        token: Option<&str>,
        fingerprint: Option<&str>,
        trust_new_cert: bool,
        enable_client: bool,
        enable_controller: bool,
    ) -> Result<String> {
        self.disconnect();

        let target_str = target.trim().to_string();
        let token_opt = token
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let fp_opt = fingerprint
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let known_path = self.data_dir.join("known_servers.txt");

        let mut summary_parts = Vec::new();

        // 1. Mobile Controller Mode (control connected PCs from the phone)
        if enable_controller {
            let tok = token_opt.clone().ok_or_else(|| {
                anyhow::anyhow!("Pairing token is required for Mobile Controller mode")
            })?;
            let link = self.rt.block_on(connect_quic_target(
                &target_str,
                fp_opt.clone(),
                trust_new_cert,
                known_path.clone(),
                self.last_seen_fp.clone(),
            ))?;

            let dev = self.device_name.clone();
            let os = self.os_name.clone();
            self.rt.block_on(async {
                let (mut send, mut recv) = link.conn.open_bi().await?;
                let reg = bincode::serialize(&ControlMessage::RegisterController {
                    protocol_version: PROTOCOL_VERSION,
                    device_name: dev,
                    os,
                    token: tok,
                })?;
                send.write_all(&reg).await?;
                send.finish()?;
                let reply_buf = recv.read_to_end(4096).await?;
                let reply: ControlMessage = bincode::deserialize(&reply_buf)?;
                match reply {
                    ControlMessage::Registered { .. } => Ok(()),
                    ControlMessage::Rejected { reason } => anyhow::bail!(reason),
                    _ => anyhow::bail!("Unexpected controller registration reply"),
                }
            })?;

            let resolved = link.resolved_target.clone();
            if let Ok(mut g) = self.controller_link.lock() {
                *g = Some(link);
            }
            if let Ok(mut st) = self.status.lock() {
                st.controller_connected = true;
                st.target = resolved.clone();
                st.fingerprint = self.last_seen_fp.lock().ok().and_then(|g| g.clone());
                st.last_error = None;
            }
            summary_parts.push(format!("Controller connected ({})", resolved));
        }

        // 2. Mobile Client Mode (expose phone files, clipboard, and telemetry to Server PC)
        if enable_client {
            let link = self.rt.block_on(connect_quic_target(
                &target_str,
                fp_opt,
                trust_new_cert,
                known_path,
                self.last_seen_fp.clone(),
            ))?;

            let info = ClientInfo {
                id: self.client_id,
                hostname: self.device_name.clone(),
                os: self.os_name.clone(),
            };
            self.rt.block_on(async {
                let (mut send, mut recv) = link.conn.open_bi().await?;
                let reg = bincode::serialize(&ControlMessage::RegisterV2 {
                    protocol_version: PROTOCOL_VERSION,
                    info,
                    token: token_opt,
                })?;
                send.write_all(&reg).await?;
                send.finish()?;
                let reply_buf = recv.read_to_end(4096).await?;
                let reply: ControlMessage = bincode::deserialize(&reply_buf)?;
                match reply {
                    ControlMessage::Registered { .. } => Ok(()),
                    ControlMessage::Rejected { reason } => anyhow::bail!(reason),
                    _ => anyhow::bail!("Unexpected client registration reply"),
                }
            })?;

            let resolved = link.resolved_target.clone();
            let (stop_tx, mut stop_rx) = watch::channel(false);
            if let Ok(mut g) = self.client_stop_tx.lock() {
                *g = Some(stop_tx);
            }
            if let Ok(mut st) = self.status.lock() {
                st.client_connected = true;
                st.target = resolved.clone();
                st.fingerprint = self.last_seen_fp.lock().ok().and_then(|g| g.clone());
                st.last_error = None;
            }

            let shared_dir = self.shared_dir.clone();
            let telemetry = self.telemetry.clone();
            let incoming_clip = self.incoming_clipboard.clone();
            let outgoing_clip_slot = self.outgoing_clipboard_tx.clone();
            let status_ref = self.status.clone();

            self.rt.spawn(async move {
                let conn = link.conn.clone();
                loop {
                    let accept = tokio::select! {
                        res = conn.accept_bi() => res,
                        _ = stop_rx.changed() => break,
                    };
                    let Ok((s, r)) = accept else {
                        break;
                    };
                    let dir = shared_dir.clone();
                    let tel = telemetry.clone();
                    let in_clip = incoming_clip.clone();
                    let out_clip = outgoing_clip_slot.clone();
                    let c_stream = conn.clone();
                    tokio::spawn(async move {
                        let _ = handle_mobile_client_stream(
                            c_stream, s, r, dir, tel, in_clip, out_clip,
                        )
                        .await;
                    });
                }
                drop(link);
                if let Ok(mut st) = status_ref.lock() {
                    st.client_connected = false;
                }
            });
            summary_parts.push(format!("Client node connected ({})", resolved));
        }

        Ok(summary_parts.join(" • "))
    }

    pub fn disconnect(&self) {
        self.close_terminal();
        self.close_rdp();
        if let Ok(mut g) = self.client_stop_tx.lock() {
            if let Some(tx) = g.take() {
                let _ = tx.send(true);
            }
        }
        if let Ok(mut g) = self.controller_link.lock() {
            g.take();
        }
        if let Ok(mut g) = self.outgoing_clipboard_tx.lock() {
            g.take();
        }
        if let Ok(mut st) = self.status.lock() {
            st.client_connected = false;
            st.controller_connected = false;
            st.terminal_active = false;
            st.rdp_active = false;
        }
    }

    pub fn status(&self) -> MobileStatus {
        self.status.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn update_telemetry(&self, t: SystemTelemetry) {
        if let Ok(mut g) = self.telemetry.lock() {
            *g = t;
        }
    }

    pub fn push_local_clipboard(&self, text: String) {
        if let Ok(g) = self.outgoing_clipboard_tx.lock() {
            if let Some(ref tx) = *g {
                let _ = tx.try_send(text);
            }
        }
    }

    pub fn poll_incoming_clipboard(&self) -> Option<String> {
        self.incoming_clipboard.lock().ok().and_then(|mut g| g.take())
    }

    fn controller_conn(&self) -> Result<Connection> {
        self.controller_link
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|l| l.conn.clone()))
            .ok_or_else(|| anyhow::anyhow!("Controller is not connected"))
    }

    async fn send_controller_req(
        conn: &Connection,
        req: &ControllerRequest,
    ) -> Result<(SendStream, RecvStream)> {
        let (mut send, recv) = conn.open_bi().await?;
        let encoded = bincode::serialize(req)?;
        send.write_all(&(encoded.len() as u32).to_be_bytes()).await?;
        send.write_all(&encoded).await?;
        Ok((send, recv))
    }

    async fn read_controller_resp(recv: &mut RecvStream) -> Result<ControllerResponse> {
        let mut lb = [0u8; 4];
        recv.read_exact(&mut lb).await?;
        let len = u32::from_be_bytes(lb) as usize;
        if len == 0 || len > 8 * 1024 * 1024 {
            anyhow::bail!("Invalid controller response length");
        }
        let mut buf = vec![0u8; len];
        recv.read_exact(&mut buf).await?;
        Ok(bincode::deserialize(&buf)?)
    }

    pub fn list_clients(&self) -> Result<Vec<RemoteClientSummary>> {
        let conn = self.controller_conn()?;
        self.rt.block_on(async {
            let (mut send, mut recv) =
                Self::send_controller_req(&conn, &ControllerRequest::ListClients).await?;
            send.finish()?;
            match Self::read_controller_resp(&mut recv).await? {
                ControllerResponse::Clients(list) => Ok(list),
                ControllerResponse::Err(e) => anyhow::bail!(e),
                _ => anyhow::bail!("Unexpected response for ListClients"),
            }
        })
    }

    pub fn send_power(&self, target_id: Uuid, cmd: PowerCommand) -> Result<String> {
        let conn = self.controller_conn()?;
        self.rt.block_on(async {
            let (mut send, mut recv) =
                Self::send_controller_req(&conn, &ControllerRequest::Power { target_id, cmd })
                    .await?;
            send.finish()?;
            match Self::read_controller_resp(&mut recv).await? {
                ControllerResponse::Ok(msg) => Ok(msg),
                ControllerResponse::Err(e) => anyhow::bail!(e),
                _ => anyhow::bail!("Unexpected response for Power"),
            }
        })
    }

    pub fn controller_clipboard_push(&self, target_id: Uuid, text: String) -> Result<String> {
        let conn = self.controller_conn()?;
        self.rt.block_on(async {
            let (mut send, mut recv) = Self::send_controller_req(
                &conn,
                &ControllerRequest::ClipboardPush { target_id, text },
            )
            .await?;
            send.finish()?;
            match Self::read_controller_resp(&mut recv).await? {
                ControllerResponse::Ok(msg) => Ok(msg),
                ControllerResponse::Err(e) => anyhow::bail!(e),
                _ => anyhow::bail!("Unexpected response for ClipboardPush"),
            }
        })
    }

    pub fn copy_file_between(
        &self,
        source_client_id: Uuid,
        source_rel_path: String,
        dest_client_id: Uuid,
        dest_rel_dir: String,
    ) -> Result<String> {
        let conn = self.controller_conn()?;
        self.rt.block_on(async {
            let (mut send, mut recv) = Self::send_controller_req(
                &conn,
                &ControllerRequest::CopyFileBetween {
                    source_client_id,
                    source_rel_path,
                    dest_client_id,
                    dest_rel_dir,
                },
            )
            .await?;
            send.finish()?;
            match Self::read_controller_resp(&mut recv).await? {
                ControllerResponse::Ok(msg) => Ok(msg),
                ControllerResponse::Err(e) => anyhow::bail!(e),
                _ => anyhow::bail!("Unexpected response for CopyFileBetween"),
            }
        })
    }

    pub fn start_peer_port_forward(
        &self,
        listen_client_id: Uuid,
        listen_port: u16,
        target_client_id: Uuid,
        target_host: String,
        target_port: u16,
    ) -> Result<String> {
        let conn = self.controller_conn()?;
        self.rt.block_on(async {
            let (mut send, mut recv) = Self::send_controller_req(
                &conn,
                &ControllerRequest::StartPeerPortForward {
                    listen_client_id,
                    listen_port,
                    target_client_id,
                    target_host,
                    target_port,
                },
            )
            .await?;
            send.finish()?;
            match Self::read_controller_resp(&mut recv).await? {
                ControllerResponse::Ok(msg) => Ok(msg),
                ControllerResponse::Err(e) => anyhow::bail!(e),
                _ => anyhow::bail!("Unexpected response for StartPeerPortForward"),
            }
        })
    }

    pub fn start_peer_socks_proxy(
        &self,
        listen_client_id: Uuid,
        listen_port: u16,
        exit_client_id: Uuid,
    ) -> Result<String> {
        let conn = self.controller_conn()?;
        self.rt.block_on(async {
            let (mut send, mut recv) = Self::send_controller_req(
                &conn,
                &ControllerRequest::StartPeerSocksProxy {
                    listen_client_id,
                    listen_port,
                    exit_client_id,
                },
            )
            .await?;
            send.finish()?;
            match Self::read_controller_resp(&mut recv).await? {
                ControllerResponse::Ok(msg) => Ok(msg),
                ControllerResponse::Err(e) => anyhow::bail!(e),
                _ => anyhow::bail!("Unexpected response for StartPeerSocksProxy"),
            }
        })
    }

    pub fn stop_peer_bridge(&self, bridge_id: u64) -> Result<String> {
        let conn = self.controller_conn()?;
        self.rt.block_on(async {
            let (mut send, mut recv) = Self::send_controller_req(
                &conn,
                &ControllerRequest::StopPeerBridge { bridge_id },
            )
            .await?;
            send.finish()?;
            match Self::read_controller_resp(&mut recv).await? {
                ControllerResponse::Ok(msg) => Ok(msg),
                ControllerResponse::Err(e) => anyhow::bail!(e),
                _ => anyhow::bail!("Unexpected response for StopPeerBridge"),
            }
        })
    }

    pub fn list_peer_bridges(&self) -> Result<Vec<PeerBridgeSummary>> {
        let conn = self.controller_conn()?;
        self.rt.block_on(async {
            let (mut send, mut recv) =
                Self::send_controller_req(&conn, &ControllerRequest::ListPeerBridges).await?;
            send.finish()?;
            match Self::read_controller_resp(&mut recv).await? {
                ControllerResponse::PeerBridges(list) => Ok(list),
                ControllerResponse::Err(e) => anyhow::bail!(e),
                _ => anyhow::bail!("Unexpected response for ListPeerBridges"),
            }
        })
    }

    pub fn list_remote_files(&self, target_id: Uuid, rel_path: String) -> Result<FileListResponse> {
        let conn = self.controller_conn()?;
        self.rt.block_on(async {
            let (mut send, mut recv) = Self::send_controller_req(
                &conn,
                &ControllerRequest::FileList {
                    target_id,
                    rel_path,
                },
            )
            .await?;
            send.finish()?;
            match Self::read_controller_resp(&mut recv).await? {
                ControllerResponse::FileList(fl) => Ok(fl),
                ControllerResponse::Err(e) => anyhow::bail!(e),
                _ => anyhow::bail!("Unexpected response for FileList"),
            }
        })
    }

    pub fn download_remote_file(
        &self,
        target_id: Uuid,
        rel_path: String,
        dest_path: PathBuf,
    ) -> Result<u64> {
        let conn = self.controller_conn()?;
        self.rt.block_on(async {
            let (mut send, mut recv) = Self::send_controller_req(
                &conn,
                &ControllerRequest::FileDownload {
                    target_id,
                    rel_path,
                },
            )
            .await?;
            send.finish()?;

            let mut lb = [0u8; 4];
            recv.read_exact(&mut lb).await?;
            let mut mb = vec![0u8; u32::from_be_bytes(lb) as usize];
            recv.read_exact(&mut mb).await?;
            let meta: FileDownloadMeta = bincode::deserialize(&mb)?;
            let size = match meta {
                FileDownloadMeta::Ok { size, .. } => size,
                FileDownloadMeta::Err(e) => anyhow::bail!(e),
            };

            if let Some(parent) = dest_path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let mut file = tokio::fs::File::create(&dest_path).await?;
            let mut buf = vec![0u8; UPLOAD_CHUNK_SIZE];
            let mut total = 0u64;
            while total < size {
                let to_read = ((size - total) as usize).min(buf.len());
                match recv.read(&mut buf[..to_read]).await? {
                    Some(0) | None => break,
                    Some(n) => {
                        file.write_all(&buf[..n]).await?;
                        total += n as u64;
                    }
                }
            }
            file.flush().await?;
            if total != size {
                anyhow::bail!("Incomplete download ({} of {} bytes)", total, size);
            }
            Ok(total)
        })
    }

    pub fn upload_remote_file(
        &self,
        target_id: Uuid,
        rel_dir: String,
        local_path: PathBuf,
    ) -> Result<String> {
        let conn = self.controller_conn()?;
        let filename = local_path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow::anyhow!("Invalid local file path"))?
            .to_string();

        self.rt.block_on(async {
            let mut file = tokio::fs::File::open(&local_path).await?;
            let size = file.metadata().await?.len();
            let (mut send, mut recv) = Self::send_controller_req(
                &conn,
                &ControllerRequest::FileUpload {
                    target_id,
                    rel_dir,
                    filename,
                    size,
                },
            )
            .await?;

            let mut buf = vec![0u8; UPLOAD_CHUNK_SIZE];
            loop {
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                send.write_all(&buf[..n]).await?;
            }
            send.finish()?;

            let mut lb = [0u8; 4];
            recv.read_exact(&mut lb).await?;
            let mut ab = vec![0u8; u32::from_be_bytes(lb) as usize];
            recv.read_exact(&mut ab).await?;
            match bincode::deserialize::<FileUploadAck>(&ab)? {
                FileUploadAck::Ok { saved_path, bytes } => {
                    Ok(format!("Uploaded {} ({} bytes)", saved_path, bytes))
                }
                FileUploadAck::Err(e) => anyhow::bail!(e),
            }
        })
    }

    pub fn open_terminal(&self, target_id: Uuid) -> Result<()> {
        self.close_terminal();
        let conn = self.controller_conn()?;
        let (mut send, mut recv) = self.rt.block_on(Self::send_controller_req(
            &conn,
            &ControllerRequest::Terminal { target_id },
        ))?;

        let (input_tx, mut input_rx) = mpsc::channel::<TerminalInput>(128);
        let output_buf = Arc::new(Mutex::new(String::new()));
        let (stop_tx, stop_rx) = watch::channel(false);

        let tx_stop_tx = stop_tx.clone();
        let mut tx_stop = stop_rx.clone();
        self.rt.spawn(async move {
            loop {
                let item = tokio::select! {
                    ev = input_rx.recv() => match ev { Some(e) => e, None => break },
                    _ = tx_stop.changed() => break,
                };
                if let Ok(enc) = bincode::serialize(&item) {
                    if send.write_all(&(enc.len() as u32).to_be_bytes()).await.is_err()
                        || send.write_all(&enc).await.is_err()
                    {
                        break;
                    }
                }
            }
            let _ = send.reset(0u32.into());
            let _ = tx_stop_tx.send(true);
        });

        let rx_out = output_buf.clone();
        let rx_stop_tx = stop_tx.clone();
        let mut rx_stop = stop_rx;
        let status_ref = self.status.clone();
        self.rt.spawn(async move {
            loop {
                let mut lb = [0u8; 4];
                let r = tokio::select! {
                    res = recv.read_exact(&mut lb) => res,
                    _ = rx_stop.changed() => break,
                };
                if r.is_err() {
                    break;
                }
                let len = u32::from_be_bytes(lb) as usize;
                if len == 0 || len > 1024 * 1024 {
                    break;
                }
                let mut buf = vec![0u8; len];
                if recv.read_exact(&mut buf).await.is_err() {
                    break;
                }
                if let Ok(msg) = bincode::deserialize::<TerminalOutput>(&buf) {
                    let chunk = match msg {
                        TerminalOutput::Ready { shell, cwd } => {
                            format!("[Connected: {} • {}]\n", shell, cwd)
                        }
                        TerminalOutput::Stdout(s) | TerminalOutput::Stderr(s) => s,
                        TerminalOutput::Exited(code) => {
                            format!("\n[Session exited: {:?}]\n", code)
                        }
                    };
                    if let Ok(mut out) = rx_out.lock() {
                        out.push_str(&chunk);
                        if out.len() > 256 * 1024 {
                            let keep = out.len() - 128 * 1024;
                            out.drain(..keep);
                        }
                    }
                }
            }
            let _ = recv.stop(0u32.into());
            let _ = rx_stop_tx.send(true);
            if let Ok(mut st) = status_ref.lock() {
                st.terminal_active = false;
            }
        });

        if let Ok(mut g) = self.terminal.lock() {
            *g = Some(ActiveTerminal {
                input_tx,
                output_buf,
                stop_tx,
            });
        }
        if let Ok(mut st) = self.status.lock() {
            st.terminal_active = true;
        }
        Ok(())
    }

    pub fn send_terminal_input(&self, input: TerminalInput) -> Result<()> {
        let g = self
            .terminal
            .lock()
            .map_err(|_| anyhow::anyhow!("Terminal lock error"))?;
        let term = g
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("No active terminal session"))?;
        term.input_tx
            .try_send(input)
            .map_err(|_| anyhow::anyhow!("Terminal input queue full or closed"))
    }

    pub fn poll_terminal_output(&self) -> Option<String> {
        let g = self.terminal.lock().ok()?;
        let term = g.as_ref()?;
        let mut out = term.output_buf.lock().ok()?;
        if out.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut *out))
        }
    }

    pub fn close_terminal(&self) {
        if let Ok(mut g) = self.terminal.lock() {
            if let Some(term) = g.take() {
                let _ = term.stop_tx.send(true);
            }
        }
        if let Ok(mut st) = self.status.lock() {
            st.terminal_active = false;
        }
    }

    pub fn open_rdp(&self, target_id: Uuid) -> Result<()> {
        self.close_rdp();
        let conn = self.controller_conn()?;
        let (mut send, mut recv) = self.rt.block_on(Self::send_controller_req(
            &conn,
            &ControllerRequest::RemoteDesktop { target_id },
        ))?;

        let (input_tx, mut input_rx) = mpsc::channel::<InputEvent>(256);
        let latest_jpeg: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let (stop_tx, stop_rx) = watch::channel(false);

        let tx_stop_tx = stop_tx.clone();
        let mut tx_stop = stop_rx.clone();
        self.rt.spawn(async move {
            loop {
                let ev = tokio::select! {
                    item = input_rx.recv() => match item { Some(e) => e, None => break },
                    _ = tx_stop.changed() => break,
                };
                if let Ok(enc) = bincode::serialize(&ev) {
                    if send.write_all(&(enc.len() as u32).to_be_bytes()).await.is_err()
                        || send.write_all(&enc).await.is_err()
                    {
                        break;
                    }
                }
            }
            let _ = send.reset(0u32.into());
            let _ = tx_stop_tx.send(true);
        });

        let jpeg_writer = latest_jpeg.clone();
        let rx_stop_tx = stop_tx.clone();
        let mut rx_stop = stop_rx;
        let status_ref = self.status.clone();
        self.rt.spawn(async move {
            let mut canvas: Option<RgbImage> = None;
            loop {
                let mut lb = [0u8; 4];
                let r = tokio::select! {
                    res = recv.read_exact(&mut lb) => res,
                    _ = rx_stop.changed() => break,
                };
                if r.is_err() {
                    break;
                }
                let len = u32::from_be_bytes(lb) as usize;
                if len == 0 || len > MAX_FRAME_BYTES {
                    break;
                }
                let mut buf = vec![0u8; len];
                if recv.read_exact(&mut buf).await.is_err() {
                    break;
                }
                if let Ok(frame) = bincode::deserialize::<VideoFrame>(&buf) {
                    let final_jpeg = if frame.tiles.is_empty() {
                        if let Ok(dyn_img) = image::load_from_memory_with_format(
                            &frame.jpeg_data,
                            image::ImageFormat::Jpeg,
                        ) {
                            canvas = Some(dyn_img.to_rgb8());
                        }
                        Some(frame.jpeg_data)
                    } else if let Some(ref mut img) = canvas {
                        if img.width() == frame.width && img.height() == frame.height {
                            let cw = img.width() as usize;
                            let ch = img.height() as usize;
                            let dst = img.as_mut();
                            for tile in &frame.tiles {
                                if let Ok(tdyn) = image::load_from_memory_with_format(
                                    &tile.jpeg_data,
                                    image::ImageFormat::Jpeg,
                                ) {
                                    let trgb = tdyn.to_rgb8();
                                    let tw = (trgb.width() as usize)
                                        .min(cw.saturating_sub(tile.x as usize));
                                    let th = (trgb.height() as usize)
                                        .min(ch.saturating_sub(tile.y as usize));
                                    let src_w = trgb.width() as usize;
                                    let src = trgb.as_raw();
                                    for dy in 0..th {
                                        let so = dy * src_w * 3;
                                        let doff = ((tile.y as usize + dy) * cw + tile.x as usize) * 3;
                                        let rb = tw * 3;
                                        if so + rb <= src.len() && doff + rb <= dst.len() {
                                            dst[doff..doff + rb].copy_from_slice(&src[so..so + rb]);
                                        }
                                    }
                                }
                            }
                            let mut out_jpeg = Vec::with_capacity(96 * 1024);
                            let mut enc = JpegEncoder::new_with_quality(&mut out_jpeg, 70);
                            if enc
                                .encode(
                                    img.as_raw(),
                                    img.width(),
                                    img.height(),
                                    image::ExtendedColorType::Rgb8,
                                )
                                .is_ok()
                            {
                                Some(out_jpeg)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    if let Some(bytes) = final_jpeg {
                        if let Ok(mut g) = jpeg_writer.lock() {
                            *g = Some(bytes);
                        }
                    }
                }
            }
            let _ = recv.stop(0u32.into());
            let _ = rx_stop_tx.send(true);
            if let Ok(mut st) = status_ref.lock() {
                st.rdp_active = false;
            }
        });

        if let Ok(mut g) = self.rdp.lock() {
            *g = Some(ActiveRdp {
                input_tx,
                latest_jpeg,
                stop_tx,
            });
        }
        if let Ok(mut st) = self.status.lock() {
            st.rdp_active = true;
        }
        Ok(())
    }

    pub fn poll_rdp_jpeg(&self) -> Option<Vec<u8>> {
        let g = self.rdp.lock().ok()?;
        let rdp = g.as_ref()?;
        let res = rdp.latest_jpeg.lock().ok()?.take();
        res
    }

    pub fn send_rdp_input(&self, ev: InputEvent) {
        if let Ok(g) = self.rdp.lock() {
            if let Some(ref rdp) = *g {
                let _ = rdp.input_tx.try_send(ev);
            }
        }
    }

    pub fn close_rdp(&self) {
        if let Ok(mut g) = self.rdp.lock() {
            if let Some(rdp) = g.take() {
                let _ = rdp.stop_tx.send(true);
            }
        }
        if let Ok(mut st) = self.status.lock() {
            st.rdp_active = false;
        }
    }
}

pub fn map_mouse_btn(code: u8) -> MouseBtn {
    match code {
        1 => MouseBtn::Right,
        2 => MouseBtn::Middle,
        _ => MouseBtn::Left,
    }
}

pub fn map_special_key(name: &str) -> Option<SpecialKey> {
    match name.to_lowercase().as_str() {
        "return" | "enter" => Some(SpecialKey::Return),
        "backspace" => Some(SpecialKey::Backspace),
        "tab" => Some(SpecialKey::Tab),
        "escape" | "esc" => Some(SpecialKey::Escape),
        "delete" => Some(SpecialKey::Delete),
        "space" => Some(SpecialKey::Space),
        "up" => Some(SpecialKey::Up),
        "down" => Some(SpecialKey::Down),
        "left" => Some(SpecialKey::Left),
        "right" => Some(SpecialKey::Right),
        "home" => Some(SpecialKey::Home),
        "end" => Some(SpecialKey::End),
        _ => None,
    }
}

pub fn map_quality(name: &str) -> RdpQuality {
    match name.to_lowercase().as_str() {
        "high" | "alta" => RdpQuality::High,
        "balanced" | "media" => RdpQuality::Balanced,
        "low" | "rapida" => RdpQuality::Low,
        _ => RdpQuality::Auto,
    }
}

fn resolve_safe_rel_path(root: &Path, rel_path: &str) -> Option<PathBuf> {
    let norm = rel_path.replace('\\', "/");
    let mut out = root.to_path_buf();
    for comp in Path::new(&norm).components() {
        match comp {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
async fn handle_mobile_client_stream(
    conn: Connection,
    mut send: SendStream,
    mut recv: RecvStream,
    shared_dir: PathBuf,
    telemetry: Arc<Mutex<SystemTelemetry>>,
    incoming_clip: Arc<Mutex<Option<String>>>,
    outgoing_clip_slot: Arc<Mutex<Option<mpsc::Sender<String>>>>,
) -> Result<()> {
    let mut lb = [0u8; 4];
    recv.read_exact(&mut lb).await?;
    let len = u32::from_be_bytes(lb) as usize;
    if len == 0 || len > 64 * 1024 {
        anyhow::bail!("Invalid header len");
    }
    let mut hb = vec![0u8; len];
    recv.read_exact(&mut hb).await?;
    let req: StreamRequest = bincode::deserialize(&hb)?;

    match req {
        StreamRequest::Telemetry => {
            let mut interval = tokio::time::interval(Duration::from_secs(3));
            loop {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = send.stopped() => break,
                }
                let snap = telemetry.lock().map(|g| g.clone()).unwrap_or_default();
                let enc = bincode::serialize(&snap)?;
                if send.write_all(&(enc.len() as u32).to_be_bytes()).await.is_err()
                    || send.write_all(&enc).await.is_err()
                {
                    break;
                }
            }
            let _ = send.finish();
        }
        StreamRequest::ClipboardSync => {
            let (tx, mut rx) = mpsc::channel::<String>(32);
            if let Ok(mut slot) = outgoing_clip_slot.lock() {
                *slot = Some(tx);
            }
            let (stop_tx, stop_rx) = watch::channel(false);
            let mut rx_stop = stop_rx.clone();
            let rx_stop_tx = stop_tx.clone();
            let rx_task = tokio::spawn(async move {
                loop {
                    let mut lb = [0u8; 4];
                    let r = tokio::select! {
                        res = recv.read_exact(&mut lb) => res,
                        _ = rx_stop.changed() => break,
                    };
                    if r.is_err() {
                        break;
                    }
                    let len = u32::from_be_bytes(lb) as usize;
                    if len == 0 || len > MAX_CLIPBOARD_BYTES {
                        break;
                    }
                    let mut buf = vec![0u8; len];
                    if recv.read_exact(&mut buf).await.is_err() {
                        break;
                    }
                    if let Ok(ClipboardMessage::Text(text)) = bincode::deserialize(&buf) {
                        if let Ok(mut g) = incoming_clip.lock() {
                            *g = Some(text);
                        }
                    }
                }
                let _ = rx_stop_tx.send(true);
            });

            let mut tx_stop = stop_rx;
            let tx_stop_tx = stop_tx;
            let tx_task = tokio::spawn(async move {
                loop {
                    let text = tokio::select! {
                        item = rx.recv() => match item { Some(t) => t, None => break },
                        _ = tx_stop.changed() => break,
                    };
                    if let Ok(enc) = bincode::serialize(&ClipboardMessage::Text(text)) {
                        if send.write_all(&(enc.len() as u32).to_be_bytes()).await.is_err()
                            || send.write_all(&enc).await.is_err()
                        {
                            break;
                        }
                    }
                }
                let _ = tx_stop_tx.send(true);
            });
            let _ = tokio::join!(rx_task, tx_task);
            if let Ok(mut slot) = outgoing_clip_slot.lock() {
                slot.take();
            }
        }
        StreamRequest::FileList { rel_path } => {
            let resp = match resolve_safe_rel_path(&shared_dir, &rel_path) {
                None => FileListResponse::Err("Invalid path".to_string()),
                Some(dir) => match tokio::fs::read_dir(&dir).await {
                    Ok(mut rd) => {
                        let mut entries = Vec::new();
                        while let Ok(Some(e)) = rd.next_entry().await {
                            let name = e.file_name().to_string_lossy().to_string();
                            if let Ok(m) = e.metadata().await {
                                let modified_secs = m
                                    .modified()
                                    .ok()
                                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                    .map(|d| d.as_secs())
                                    .unwrap_or(0);
                                entries.push(FileEntry {
                                    name,
                                    is_dir: m.is_dir(),
                                    size: if m.is_dir() { 0 } else { m.len() },
                                    modified_secs,
                                });
                            }
                        }
                        entries.sort_by(|a, b| {
                            b.is_dir
                                .cmp(&a.is_dir)
                                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                        });
                        FileListResponse::Ok {
                            rel_path: rel_path.trim_matches('/').to_string(),
                            entries,
                        }
                    }
                    Err(e) => FileListResponse::Err(e.to_string()),
                },
            };
            let enc = bincode::serialize(&resp)?;
            send.write_all(&(enc.len() as u32).to_be_bytes()).await?;
            send.write_all(&enc).await?;
            let _ = send.finish();
        }
        StreamRequest::FileDownload { rel_path } => {
            let Some(target) = resolve_safe_rel_path(&shared_dir, &rel_path) else {
                let err = bincode::serialize(&FileDownloadMeta::Err("Invalid path".to_string()))?;
                send.write_all(&(err.len() as u32).to_be_bytes()).await?;
                send.write_all(&err).await?;
                let _ = send.finish();
                return Ok(());
            };
            match tokio::fs::metadata(&target).await {
                Ok(m) if m.is_file() => {
                    let size = m.len();
                    let filename = target
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("file.bin")
                        .to_string();
                    let hdr = bincode::serialize(&FileDownloadMeta::Ok { filename, size })?;
                    send.write_all(&(hdr.len() as u32).to_be_bytes()).await?;
                    send.write_all(&hdr).await?;
                    let mut file = tokio::fs::File::open(&target).await?;
                    let mut buf = vec![0u8; UPLOAD_CHUNK_SIZE];
                    loop {
                        let n = file.read(&mut buf).await?;
                        if n == 0 {
                            break;
                        }
                        send.write_all(&buf[..n]).await?;
                    }
                    let _ = send.finish();
                }
                _ => {
                    let err = bincode::serialize(&FileDownloadMeta::Err("File not found".to_string()))?;
                    send.write_all(&(err.len() as u32).to_be_bytes()).await?;
                    send.write_all(&err).await?;
                    let _ = send.finish();
                }
            }
        }
        StreamRequest::FileUpload { filename, size } => {
            handle_mobile_upload(send, recv, &shared_dir, &filename, size).await?;
        }
        StreamRequest::FileUploadTo {
            rel_dir,
            filename,
            size,
        } => {
            if let Some(dir) = resolve_safe_rel_path(&shared_dir, &rel_dir) {
                handle_mobile_upload(send, recv, &dir, &filename, size).await?;
            }
        }
        StreamRequest::SocksConnect { host, port } => {
            match tokio::net::TcpStream::connect((host.as_str(), port)).await {
                Ok(mut target) => {
                    let _ = send.write_all(&[0x00]).await;
                    let mut quic_stream = tokio::io::join(recv, send);
                    let _ = tokio::io::copy_bidirectional(&mut target, &mut quic_stream).await;
                }
                Err(_) => {
                    let _ = send.write_all(&[0x01]).await;
                    let _ = send.finish();
                }
            }
        }
        StreamRequest::ReversePortForward {
            tunnel_id,
            remote_listen_port,
        } => {
            match tokio::net::TcpListener::bind(("127.0.0.1", remote_listen_port)).await {
                Ok(listener) => {
                    let bound_port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
                    let mut reply = [0u8; 3];
                    reply[0] = 0x00;
                    reply[1..3].copy_from_slice(&bound_port.to_be_bytes());
                    let _ = send.write_all(&reply).await;

                    loop {
                        let accept_res = tokio::select! {
                            res = listener.accept() => res,
                            _ = recv.read_chunk(1, true) => break,
                            _ = conn.closed() => break,
                        };
                        let Ok((mut local_tcp, _)) = accept_res else {
                            break;
                        };
                        let c = conn.clone();
                        tokio::spawn(async move {
                            if let Ok((mut s, r)) = c.open_bi().await {
                                if let Ok(hdr) = bincode::serialize(
                                    &ClientStreamRequest::ReverseConnect { tunnel_id },
                                ) {
                                    if s.write_all(&(hdr.len() as u32).to_be_bytes())
                                        .await
                                        .is_ok()
                                        && s.write_all(&hdr).await.is_ok()
                                    {
                                        let mut quic_stream = tokio::io::join(r, s);
                                        let _ = tokio::io::copy_bidirectional(
                                            &mut local_tcp,
                                            &mut quic_stream,
                                        )
                                        .await;
                                    }
                                }
                            }
                        });
                    }
                    let _ = send.finish();
                }
                Err(_) => {
                    let _ = send.write_all(&[0x01, 0, 0]).await;
                    let _ = send.finish();
                }
            }
        }
        _ => {
            let _ = send.finish();
        }
    }
    Ok(())
}

async fn handle_mobile_upload(
    mut send: SendStream,
    mut recv: RecvStream,
    target_dir: &Path,
    filename: &str,
    expected_size: u64,
) -> Result<()> {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let ack = if base.is_empty() || base == "." || base == ".." {
        FileUploadAck::Err("Invalid filename".to_string())
    } else {
        let dest = target_dir.join(base);
        let _ = tokio::fs::create_dir_all(target_dir).await;
        match tokio::fs::File::create(&dest).await {
            Ok(mut file) => {
                let mut buf = vec![0u8; UPLOAD_CHUNK_SIZE];
                let mut total = 0u64;
                let mut err = None;
                while total < expected_size {
                    let to_read = ((expected_size - total) as usize).min(buf.len());
                    match recv.read(&mut buf[..to_read]).await {
                        Ok(Some(0)) | Ok(None) => break,
                        Ok(Some(n)) => {
                            if let Err(e) = file.write_all(&buf[..n]).await {
                                err = Some(e.to_string());
                                break;
                            }
                            total += n as u64;
                        }
                        Err(e) => {
                            err = Some(e.to_string());
                            break;
                        }
                    }
                }
                let _ = file.flush().await;
                if let Some(e) = err {
                    FileUploadAck::Err(e)
                } else if total != expected_size {
                    FileUploadAck::Err(format!("Incomplete upload ({}/{})", total, expected_size))
                } else {
                    FileUploadAck::Ok {
                        saved_path: dest.display().to_string(),
                        bytes: total,
                    }
                }
            }
            Err(e) => FileUploadAck::Err(e.to_string()),
        }
    };
    let enc = bincode::serialize(&ack)?;
    send.write_all(&(enc.len() as u32).to_be_bytes()).await?;
    send.write_all(&enc).await?;
    let _ = send.finish();
    Ok(())
}
