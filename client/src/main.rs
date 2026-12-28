#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod autostart;
mod features;
mod relay;

use anyhow::Result;
use autostart::CliAction;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use dav_server::{fakels::FakeLs, localfs::LocalFs, DavHandler};
use dialer::{
    DialError, DialEvent, DialRequest, Dialer, Expectation, PeerLister, PinChange, PinStore,
    Target, Trust, Via,
};
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use http_body_util::BodyExt;
use hyper::{
    body::{Body, Bytes, Frame as HyperFrame, Incoming},
    service::service_fn,
    Request, Response,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
};
use image::codecs::jpeg::JpegEncoder;
use noq::{Connection, Endpoint, RecvStream, SendStream};
use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use protocol::{
    AudioPacket, CameraPacket, ClientInfo, ControlMessage, DirtyTile, InputEvent, MouseBtn,
    RdpQuality, RemoteShortcut, SpecialKey, StreamRequest, TerminalInput, TerminalOutput,
    VideoFrame, PROTOCOL_VERSION,
};
use std::{
    collections::VecDeque,
    convert::Infallible,
    io::{Read, Write},
    net::SocketAddr,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
};
use xcap::Monitor;

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_INPUT_EVENT_BYTES: usize = 1024 * 1024;
const MAX_AUDIO_PACKET_BYTES: usize = 4 * 1024 * 1024;
const MAX_CAMERA_PACKET_BYTES: usize = 16 * 1024 * 1024;
const RDP_TILE_SIZE: u32 = 128;

/// Cuerpo HTTP con longitud exacta para evitar Transfer-Encoding: chunked en Windows WebClient (MRxDAV),
/// transmitiendo en streaming cuando dav-server ya provee Content-Length (evita cargar archivos grandes en RAM).
enum WebDavBody {
    Buffered(Option<Bytes>),
    Streamed {
        inner: dav_server::body::Body,
        remaining: u64,
    },
}

impl Body for WebDavBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<HyperFrame<Self::Data>, Self::Error>>> {
        match self.as_mut().get_mut() {
            WebDavBody::Buffered(opt) => Poll::Ready(opt.take().map(|b| Ok(HyperFrame::data(b)))),
            WebDavBody::Streamed { inner, remaining } => {
                let res = Pin::new(inner).poll_frame(cx);
                if let Poll::Ready(Some(Ok(ref frame))) = res {
                    if let Some(data) = frame.data_ref() {
                        *remaining = remaining.saturating_sub(data.len() as u64);
                    }
                }
                res
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            WebDavBody::Buffered(opt) => opt.is_none(),
            WebDavBody::Streamed { inner, .. } => inner.is_end_stream(),
        }
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        match self {
            WebDavBody::Buffered(opt) => {
                let len = opt.as_ref().map(|b| b.len() as u64).unwrap_or(0);
                hyper::body::SizeHint::with_exact(len)
            }
            WebDavBody::Streamed { remaining, .. } => hyper::body::SizeHint::with_exact(*remaining),
        }
    }
}

#[cfg(target_os = "windows")]
fn enable_windows_dpi_awareness() {
    // Ensure Windows does not virtualize GetSystemMetrics / SendInput coordinates
    // when display scaling (125%, 150%, 200%, etc.) is active, so xcap physical
    // monitor bounds and enigo absolute mouse coordinates match 1:1.
    const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;
    #[link(name = "user32")]
    extern "system" {
        fn SetProcessDpiAwarenessContext(value: isize) -> i32;
        fn SetProcessDPIAware() -> i32;
    }
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) == 0 {
            let _ = SetProcessDPIAware();
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn enable_windows_dpi_awareness() {}

fn main() -> Result<()> {
    enable_windows_dpi_awareness();
    let raw_args: Vec<String> = std::env::args().collect();
    let is_daemon_flag = raw_args.iter().skip(1).any(|a| a == "--daemon");
    if !is_daemon_flag {
        autostart::attach_parent_console();
    }

    match autostart::parse_cli_args(raw_args)? {
        CliAction::Help => {
            autostart::print_help();
            Ok(())
        }
        CliAction::Uninstall => autostart::uninstall_autostart_and_stop(),
        CliAction::Run(cfg) => {
            if !cfg.daemon && !cfg.foreground {
                return autostart::install_and_launch_background(&cfg);
            }

            if cfg.daemon {
                // Started at login, neither the macOS app nor the Windows client has an output.
                if cfg.launched_from_app_bundle || cfg!(windows) {
                    autostart::redirect_stdio_to_log();
                } else {
                    let _ = autostart::prepare_log_file();
                }
                autostart::record_current_pid();
            }

            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?;
            rt.block_on(run_client(cfg))
        }
    }
}

async fn run_client(cfg: autostart::RunConfig) -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .unwrap();

    let webdav_addr = start_local_webdav(cfg.webdav_root.clone()).await?;
    println!(
        "📂 Servicio WebDAV listo en {} (Carpeta: {})",
        webdav_addr,
        cfg.webdav_root.display()
    );

    let info = ClientInfo {
        id: autostart::load_or_create_client_id(),
        hostname: hostname::get()?.to_string_lossy().into_owned(),
        os: std::env::consts::OS.to_string(),
    };

    let endpoint = Endpoint::client("0.0.0.0:0".parse()?)?;
    let pins = PinStore::new(autostart::known_servers_path());
    let overlay_peers = cfg
        .use_tailscale
        .then(|| Arc::new(tailnet::own_desktop_peers) as PeerLister);
    let dialer = Dialer::new(pins.clone(), overlay_peers);
    let mut trust = cfg.trust;

    loop {
        let result = match &cfg.relay_url {
            Some(url) => connect_via_relay(url, &cfg, &mut trust, &pins, &info, webdav_addr).await,
            None => connect_direct(&dialer, &endpoint, &cfg, &mut trust, &info, webdav_addr).await,
        };
        match result {
            Ok(()) => println!("Conexión cerrada limpiamente."),
            Err(e) => eprintln!("⚠️ {}. Reintentando en 5s...", e),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn connect_via_relay(
    url: &str,
    cfg: &autostart::RunConfig,
    trust: &mut Trust,
    pins: &PinStore,
    info: &ClientInfo,
    webdav_addr: SocketAddr,
) -> Result<()> {
    let parsed = protocol::relay::RelayClientUrl::parse(url).map_err(|e| anyhow::anyhow!(e))?;
    let expectation = match &cfg.cert_fingerprint {
        Some(fp) => Expectation::Exactly(fp.clone()),
        None => Expectation::PinOrFirstUse {
            replace_changed: *trust == Trust::ChangedCertificate,
        },
    };
    let (client_config, report) =
        dialer::build_client_config(&parsed.original_url, expectation, pins)?;

    println!(
        "🌐 Conectando al servidor vía URL pública {}...",
        parsed.original_url
    );
    let handle = relay::connect_over_relay(&parsed, client_config)
        .await
        .map_err(|e| {
            let report = report.lock().map(|r| r.clone()).unwrap_or_default();
            match (report.mismatch_expected, report.presented) {
                (Some(expected), Some(presented)) => {
                    anyhow::anyhow!(describe_error(&DialError::FingerprintMismatch {
                        address: parsed.original_url.clone(),
                        expected,
                        presented,
                    }))
                }
                _ => anyhow::anyhow!("Error conectando al Relay ({})", e),
            }
        })?;
    run_connected_session(
        handle.conn.clone(),
        &parsed.original_url,
        info,
        cfg,
        trust,
        webdav_addr,
    )
    .await
    .map_err(|e| anyhow::anyhow!("Conexión perdida ({})", e))
}

async fn connect_direct(
    dialer: &Dialer,
    endpoint: &Endpoint,
    cfg: &autostart::RunConfig,
    trust: &mut Trust,
    info: &ClientInfo,
    webdav_addr: SocketAddr,
) -> Result<()> {
    let target = match &cfg.server_addr {
        Some(addr) if !cfg.auto_discover => Target::Address(addr.clone()),
        last_known => Target::Auto {
            last_known: last_known.clone(),
        },
    };
    let request = DialRequest {
        target,
        fingerprint: cfg.cert_fingerprint.clone(),
        trust: *trust,
    };
    let link = dialer
        .dial(endpoint, &request, &log_dial_event)
        .await
        .map_err(|e| anyhow::anyhow!(describe_error(&e)))?;

    match link.pin {
        PinChange::Unchanged => {}
        PinChange::FirstUse => println!(
            "🔐 Certificado TLS de {} fijado (TOFU): {}",
            link.address, link.fingerprint
        ),
        PinChange::Replaced => println!(
            "🔐 Huella TLS fijada para {} actualizada: {}",
            link.address, link.fingerprint
        ),
    }
    run_connected_session(link.conn, &link.address, info, cfg, trust, webdav_addr)
        .await
        .map_err(|e| anyhow::anyhow!("Conexión perdida ({})", e))
}

fn log_dial_event(event: DialEvent) {
    match event {
        DialEvent::SearchingOverlay => {
            println!("🔎 Buscando el servidor en tus equipos de Tailscale (UDP :4434)...")
        }
        DialEvent::SearchingLan => {
            println!("🔎 Buscando el servidor en la red LAN (UDP :4434)...")
        }
        DialEvent::Found {
            via,
            hostname,
            addr,
            fingerprint,
        } => println!(
            "📡 Servidor encontrado por {}: {} ({}) [FP: {}]",
            if via == Via::Overlay {
                "Tailscale"
            } else {
                "LAN"
            },
            hostname,
            addr,
            protocol::short_fingerprint(&fingerprint)
        ),
        DialEvent::Connecting { address } => {
            println!("🔄 Conectando al servidor en {}...", address)
        }
        DialEvent::Failed { error, .. } => eprintln!("⚠️ {}", describe_error(&error)),
    }
}

fn describe_error(error: &DialError) -> String {
    match error {
        DialError::NotFound => {
            "No se encontró ningún servidor Remote Bridge por Tailscale ni en la LAN".to_string()
        }
        DialError::UnknownServer { addr, fingerprint } => format!(
            "Respondió un servidor que no está emparejado con este equipo: {} (TLS {}). Si es el tuyo, vuelve a ejecutar el cliente con --trust-new-cert o --fingerprint",
            addr,
            protocol::short_fingerprint(fingerprint)
        ),
        DialError::FingerprintMismatch { address, expected, presented } => format!(
            "El certificado TLS de {} no coincide (esperado: {}, recibido: {}); no se envió el token. Verifica el servidor o usa --trust-new-cert / --fingerprint",
            address, expected, presented
        ),
        DialError::Resolve { address, reason } => {
            format!("No se pudo resolver {} ({})", address, reason)
        }
        DialError::Connect { address, reason } => {
            format!("No se pudo conectar con {} ({})", address, reason)
        }
    }
}

async fn run_connected_session(
    conn: Connection,
    display_target: &str,
    info: &ClientInfo,
    cfg: &autostart::RunConfig,
    trust: &mut Trust,
    webdav_addr: SocketAddr,
) -> Result<()> {
    println!("🔒 Túnel QUIC establecido con {}", display_target);

    // Solo evitar suspensión mientras haya una sesión activa con el servidor (ahorra batería)
    let _system_awake = keepawake::Builder::default()
        .idle(true)
        .sleep(true)
        .reason("Remote Bridge Client Connected")
        .app_name("RemoteBridgeClient")
        .create()
        .ok();

    let (mut send, mut recv) = conn.open_bi().await?;
    let msg = bincode::serialize(&ControlMessage::RegisterV2 {
        protocol_version: PROTOCOL_VERSION,
        info: info.clone(),
        token: cfg.auth_token.clone(),
    })?;
    send.write_all(&msg).await?;
    send.finish()?;

    let reply_buf = recv.read_to_end(4096).await?;
    let reply: ControlMessage = bincode::deserialize(&reply_buf)?;
    match reply {
        ControlMessage::Registered { .. } => {
            println!(
                "✅ Registrado como {} ({}) [protocolo v{}]",
                info.hostname, info.id, PROTOCOL_VERSION
            );
            if *trust != Trust::KnownOnly {
                *trust = Trust::KnownOnly;
                autostart::clear_trust_once();
            }
        }
        ControlMessage::Rejected { reason } => {
            anyhow::bail!("Acceso rechazado por el servidor: {}", reason);
        }
        _ => anyhow::bail!("Respuesta de registro inesperada"),
    }

    let conn_uni = conn.clone();
    tokio::spawn(async move {
        while let Ok(recv) = conn_uni.accept_uni().await {
            tokio::spawn(async move {
                let _ = handle_uni_stream(recv).await;
            });
        }
    });

    loop {
        let (send, recv) = conn.accept_bi().await?;
        let root_dir = cfg.webdav_root.clone();
        let conn_for_stream = conn.clone();
        tokio::spawn(async move {
            if let Err(e) =
                handle_server_stream(conn_for_stream, send, recv, webdav_addr, root_dir).await
            {
                eprintln!("Error en stream bidireccional: {}", e);
            }
        });
    }
}

async fn handle_server_stream(
    conn: Connection,
    mut send: SendStream,
    mut recv: RecvStream,
    webdav_addr: SocketAddr,
    webdav_root: PathBuf,
) -> Result<()> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_HEADER_BYTES {
        anyhow::bail!("Tamaño de cabecera inválido: {}", len);
    }

    let mut header_buf = vec![0u8; len];
    recv.read_exact(&mut header_buf).await?;
    let req: StreamRequest = bincode::deserialize(&header_buf)?;

    match req {
        StreamRequest::SocksConnect { host, port } => {
            let target = format!("{}:{}", host, port);
            match TcpStream::connect(&target).await {
                Ok(mut tcp_stream) => {
                    send.write_all(&[0x00]).await?;
                    let mut quic_stream = tokio::io::join(recv, send);
                    let _ = tokio::io::copy_bidirectional(&mut quic_stream, &mut tcp_stream).await;
                }
                Err(_) => {
                    send.write_all(&[0x01]).await?;
                    send.finish()?;
                }
            }
        }
        StreamRequest::FileSystem => {
            let mut dav_stream = TcpStream::connect(webdav_addr).await?;
            let mut quic_stream = tokio::io::join(recv, send);
            let _ = tokio::io::copy_bidirectional(&mut quic_stream, &mut dav_stream).await;
        }
        StreamRequest::RemoteDesktop => {
            handle_remote_desktop(conn, send, recv).await?;
        }
        StreamRequest::Terminal => {
            handle_terminal(send, recv, webdav_root).await?;
        }
        StreamRequest::ClipboardSync => {
            features::handle_clipboard_sync(send, recv).await?;
        }
        StreamRequest::FileUpload { filename, size } => {
            features::handle_file_upload(send, recv, webdav_root, filename, size).await?;
        }
        StreamRequest::FileUploadTo {
            rel_dir,
            filename,
            size,
        } => {
            features::handle_file_upload_to(send, recv, webdav_root, rel_dir, filename, size)
                .await?;
        }
        StreamRequest::FileList { rel_path } => {
            features::handle_file_list(send, webdav_root, rel_path).await?;
        }
        StreamRequest::FileDownload { rel_path } => {
            features::handle_file_download(send, webdav_root, rel_path).await?;
        }
        StreamRequest::ReversePortForward {
            tunnel_id,
            remote_listen_port,
        } => {
            features::handle_reverse_port_forward(conn, send, recv, tunnel_id, remote_listen_port)
                .await?;
        }
        StreamRequest::RemoteAudio => {
            features::handle_remote_audio(send, recv).await?;
        }
        StreamRequest::Telemetry => {
            features::handle_telemetry(send, recv, webdav_root).await?;
        }
        StreamRequest::PowerAction(cmd) => {
            tokio::task::spawn_blocking(move || features::execute_power_command(cmd));
            let _ = send.finish();
        }
        _ => {}
    }

    Ok(())
}

async fn send_terminal_output(send: &mut SendStream, msg: &TerminalOutput) -> Result<()> {
    let encoded = bincode::serialize(msg)?;
    let len = (encoded.len() as u32).to_be_bytes();
    send.write_all(&len).await?;
    send.write_all(&encoded).await?;
    Ok(())
}

async fn handle_terminal(
    mut send: SendStream,
    mut recv: RecvStream,
    working_dir: PathBuf,
) -> Result<()> {
    println!(
        "💻 Terminal PTY remota iniciada en {}",
        working_dir.display()
    );

    let pty_system = native_pty_system();
    let pair = match pty_system.openpty(PtySize {
        rows: 30,
        cols: 110,
        pixel_width: 0,
        pixel_height: 0,
    }) {
        Ok(p) => p,
        Err(e) => {
            let _ = send_terminal_output(
                &mut send,
                &TerminalOutput::Stderr(format!("No se pudo abrir PTY: {}\n", e)),
            )
            .await;
            let _ = send_terminal_output(&mut send, &TerminalOutput::Exited(None)).await;
            let _ = send.finish();
            return Ok(());
        }
    };

    #[cfg(target_os = "windows")]
    let (shell_label, mut cmd) = {
        let mut c = CommandBuilder::new("powershell.exe");
        c.args(["-NoLogo", "-NoProfile"]);
        ("PowerShell (PTY)".to_string(), c)
    };

    #[cfg(not(target_os = "windows"))]
    let (shell_label, mut cmd) = {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| std::path::Path::new(s).exists())
            .or_else(|| {
                if cfg!(target_os = "macos") && std::path::Path::new("/bin/zsh").exists() {
                    Some("/bin/zsh".to_string())
                } else if std::path::Path::new("/bin/bash").exists() {
                    Some("/bin/bash".to_string())
                } else {
                    Some("/bin/sh".to_string())
                }
            })
            .unwrap_or_else(|| "/bin/sh".to_string());
        let label = format!("{} (PTY)", shell);
        let c = CommandBuilder::new(shell);
        (label, c)
    };

    if working_dir.exists() {
        cmd.cwd(&working_dir);
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");

    let mut child = match pair.slave.spawn_command(cmd) {
        Ok(c) => c,
        Err(e) => {
            let _ = send_terminal_output(
                &mut send,
                &TerminalOutput::Stderr(format!(
                    "No se pudo iniciar shell ({}): {}\n",
                    shell_label, e
                )),
            )
            .await;
            let _ = send_terminal_output(&mut send, &TerminalOutput::Exited(None)).await;
            let _ = send.finish();
            return Ok(());
        }
    };
    drop(pair.slave);

    let mut reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| anyhow::anyhow!("No se pudo clonar lector PTY: {}", e))?;
    let writer =
        Arc::new(Mutex::new(pair.master.take_writer().map_err(|e| {
            anyhow::anyhow!("No se pudo obtener escritor PTY: {}", e)
        })?));
    let master = Arc::new(Mutex::new(pair.master));

    let _ = send_terminal_output(
        &mut send,
        &TerminalOutput::Ready {
            shell: shell_label,
            cwd: working_dir.display().to_string(),
        },
    )
    .await;

    let (out_tx, mut out_rx) = mpsc::channel::<TerminalOutput>(256);
    let reader_task = tokio::task::spawn_blocking(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                    if out_tx.blocking_send(TerminalOutput::Stdout(text)).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let writer_shutdown_tx = shutdown_tx.clone();
    let mut writer_shutdown = shutdown_rx.clone();
    let writer_task = tokio::spawn(async move {
        loop {
            let msg = tokio::select! {
                item = out_rx.recv() => match item {
                    Some(m) => m,
                    None => break,
                },
                _ = writer_shutdown.changed() => break,
            };
            if send_terminal_output(&mut send, &msg).await.is_err() {
                let _ = writer_shutdown_tx.send(true);
                break;
            }
        }
        send
    });

    let input_shutdown_tx = shutdown_tx.clone();
    let pty_writer = writer.clone();
    let pty_master = master.clone();
    let input_task = tokio::spawn(async move {
        loop {
            let mut len_buf = [0u8; 4];
            let read_len = tokio::select! {
                res = recv.read_exact(&mut len_buf) => res,
                _ = shutdown_rx.changed() => break,
            };
            if read_len.is_err() {
                break;
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            if len == 0 || len > MAX_INPUT_EVENT_BYTES {
                break;
            }
            let mut buf = vec![0u8; len];
            let read_body = tokio::select! {
                res = recv.read_exact(&mut buf) => res,
                _ = shutdown_rx.changed() => break,
            };
            if read_body.is_err() {
                break;
            }

            if let Ok(input) = bincode::deserialize::<TerminalInput>(&buf) {
                match input {
                    TerminalInput::Command(line) => {
                        let mut bytes = line.into_bytes();
                        if !bytes.ends_with(b"\r") && !bytes.ends_with(b"\n") {
                            bytes.push(b'\r');
                        }
                        if let Ok(mut w) = pty_writer.lock() {
                            if w.write_all(&bytes).is_err() || w.flush().is_err() {
                                break;
                            }
                        }
                    }
                    TerminalInput::RawBytes(bytes) => {
                        if let Ok(mut w) = pty_writer.lock() {
                            if w.write_all(&bytes).is_err() || w.flush().is_err() {
                                break;
                            }
                        }
                    }
                    TerminalInput::Interrupt => {
                        if let Ok(mut w) = pty_writer.lock() {
                            let _ = w.write_all(&[0x03]);
                            let _ = w.flush();
                        }
                    }
                    TerminalInput::Resize { cols, rows } => {
                        if let Ok(m) = pty_master.lock() {
                            let _ = m.resize(PtySize {
                                rows: rows.max(4),
                                cols: cols.max(20),
                                pixel_width: 0,
                                pixel_height: 0,
                            });
                        }
                    }
                }
            }
        }
        let _ = recv.stop(0u32.into());
        let _ = input_shutdown_tx.send(true);
    });

    let child_killer = child.clone_killer();
    let wait_handle =
        tokio::task::spawn_blocking(move || child.wait().ok().map(|s| s.exit_code() as i32));

    let mut wait_shutdown = shutdown_tx.subscribe();
    let exit_code = tokio::select! {
        res = wait_handle => res.ok().flatten(),
        _ = wait_shutdown.changed() => {
            let mut killer = child_killer;
            let _ = tokio::task::spawn_blocking(move || { let _ = killer.kill(); }).await;
            None
        }
    };

    let _ = shutdown_tx.send(true);
    drop(writer);
    drop(master);
    let _ = input_task.await;
    reader_task.abort();
    if let Ok(mut send) = writer_task.await {
        let _ = send_terminal_output(&mut send, &TerminalOutput::Exited(exit_code)).await;
        let _ = send.finish();
    }
    println!("💻 Terminal PTY remota finalizada");
    Ok(())
}

fn quality_to_u8(q: RdpQuality) -> u8 {
    match q {
        RdpQuality::High => 0,
        RdpQuality::Balanced => 1,
        RdpQuality::Low => 2,
        RdpQuality::Auto => 3,
    }
}

fn quality_params(code: u8, rtt_ms: u128) -> (u32, u8, Duration) {
    let effective = if code == 3 {
        if rtt_ms > 140 {
            2
        } else if rtt_ms > 60 {
            1
        } else {
            0
        }
    } else {
        code
    };
    match effective {
        0 => (1920, 78, Duration::from_millis(33)), // High: ~30 FPS, 1080p
        2 => (1280, 50, Duration::from_millis(50)), // Low: ~20 FPS, 720p
        _ => (1600, 65, Duration::from_millis(40)), // Balanced: ~25 FPS, 1600w
    }
}

fn hash_rgb_tile(rgb: &[u8], frame_w: u32, tx: u32, ty: u32, tw: u32, th: u32) -> u64 {
    let stride = (frame_w as usize) * 3;
    let row_bytes = (tw as usize) * 3;
    let mut hash: u64 = 0xcbf29ce484222325;
    for dy in (0..th as usize).step_by(2) {
        let start = ((ty as usize) + dy) * stride + (tx as usize) * 3;
        let row = &rgb[start..start + row_bytes];
        let mut i = 0;
        while i + 8 <= row.len() {
            let chunk = u64::from_ne_bytes([
                row[i],
                row[i + 1],
                row[i + 2],
                row[i + 3],
                row[i + 4],
                row[i + 5],
                row[i + 6],
                row[i + 7],
            ]);
            hash ^= chunk;
            hash = hash.wrapping_mul(0x100000001b3);
            i += 8;
        }
        while i < row.len() {
            hash ^= row[i] as u64;
            hash = hash.wrapping_mul(0x100000001b3);
            i += 1;
        }
    }
    hash
}

fn extract_rgb_tile(
    rgb: &[u8],
    frame_w: u32,
    tx: u32,
    ty: u32,
    tw: u32,
    th: u32,
    out: &mut Vec<u8>,
) {
    let stride = (frame_w as usize) * 3;
    let row_bytes = (tw as usize) * 3;
    out.clear();
    out.reserve((th as usize) * row_bytes);
    for dy in 0..th as usize {
        let start = ((ty as usize) + dy) * stride + (tx as usize) * 3;
        out.extend_from_slice(&rgb[start..start + row_bytes]);
    }
}

fn compute_dirty_tiles(
    rgb: &[u8],
    width: u32,
    height: u32,
    prev_hashes: &mut Vec<u64>,
    prev_dims: &mut (u32, u32),
    force_keyframe: bool,
) -> Option<Vec<(u32, u32, u32, u32)>> {
    let cols = width.div_ceil(RDP_TILE_SIZE);
    let rows = height.div_ceil(RDP_TILE_SIZE);
    let total = (cols * rows) as usize;
    let reset = force_keyframe || *prev_dims != (width, height) || prev_hashes.len() != total;
    if reset {
        prev_hashes.clear();
        prev_hashes.resize(total, 0);
        *prev_dims = (width, height);
    }

    let mut dirty = Vec::new();
    let mut idx = 0usize;
    for r in 0..rows {
        let ty = r * RDP_TILE_SIZE;
        let th = RDP_TILE_SIZE.min(height - ty);
        for c in 0..cols {
            let tx = c * RDP_TILE_SIZE;
            let tw = RDP_TILE_SIZE.min(width - tx);
            let h = hash_rgb_tile(rgb, width, tx, ty, tw, th);
            if reset || prev_hashes[idx] != h {
                prev_hashes[idx] = h;
                dirty.push((tx, ty, tw, th));
            }
            idx += 1;
        }
    }

    if reset || (dirty.len() * 100 > total * 55) {
        None // Full keyframe is more efficient
    } else {
        Some(dirty)
    }
}

/// Huella rápida FNV-1a muestreada sobre el buffer RGBA para detectar frames sin cambios
fn fingerprint_rgba(bytes: &[u8], width: u32, height: u32) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325 ^ ((width as u64) << 32) ^ (height as u64);
    if bytes.is_empty() {
        return hash;
    }
    let step = (bytes.len() / 2048).max(16) & !7usize;
    let step = step.max(8);
    let mut i = 0;
    while i + 8 <= bytes.len() {
        let chunk = u64::from_ne_bytes([
            bytes[i],
            bytes[i + 1],
            bytes[i + 2],
            bytes[i + 3],
            bytes[i + 4],
            bytes[i + 5],
            bytes[i + 6],
            bytes[i + 7],
        ]);
        hash ^= chunk;
        hash = hash.wrapping_mul(0x100000001b3);
        i += step;
    }
    hash
}

fn rgba_to_rgb_into(rgba: &[u8], out: &mut Vec<u8>) {
    let pixels = rgba.len() / 4;
    out.clear();
    out.reserve(pixels * 3);
    for px in rgba.chunks_exact(4) {
        out.push(px[0]);
        out.push(px[1]);
        out.push(px[2]);
    }
}

async fn handle_remote_desktop(
    conn: Connection,
    mut send: SendStream,
    mut recv: RecvStream,
) -> Result<()> {
    println!("🖥️ Escritorio remoto iniciado");

    let _display_awake = keepawake::Builder::default()
        .display(true)
        .idle(true)
        .sleep(true)
        .reason("Remote Desktop Stream Active")
        .app_name("RemoteBridgeClient")
        .create()
        .ok();

    let screen_x = Arc::new(AtomicI32::new(0));
    let screen_y = Arc::new(AtomicI32::new(0));
    let screen_w = Arc::new(AtomicI32::new(1920));
    let screen_h = Arc::new(AtomicI32::new(1080));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let requested_monitor = Arc::new(AtomicU8::new(0));
    let quality_code = Arc::new(AtomicU8::new(quality_to_u8(RdpQuality::Auto)));
    let input_activity = Arc::new(AtomicBool::new(true));
    let force_keyframe = Arc::new(AtomicBool::new(true));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (input_tx, mut input_rx) = mpsc::channel::<InputEvent>(256);

    let rx_stop = stop_flag.clone();
    let rx_shutdown_tx = shutdown_tx.clone();
    let mut rx_shutdown = shutdown_rx.clone();
    let rx_activity = input_activity.clone();
    let rx_monitor = requested_monitor.clone();
    let rx_quality = quality_code.clone();
    let rx_force = force_keyframe.clone();
    let input_rx_task = tokio::spawn(async move {
        loop {
            let mut len_buf = [0u8; 4];
            let read_len = tokio::select! {
                res = recv.read_exact(&mut len_buf) => res,
                _ = rx_shutdown.changed() => {
                    let _ = recv.stop(0u32.into());
                    break;
                }
            };
            if read_len.is_err() {
                break;
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            if len == 0 || len > MAX_INPUT_EVENT_BYTES {
                let _ = recv.stop(0u32.into());
                break;
            }
            let mut buf = vec![0u8; len];
            let read_body = tokio::select! {
                res = recv.read_exact(&mut buf) => res,
                _ = rx_shutdown.changed() => {
                    let _ = recv.stop(0u32.into());
                    break;
                }
            };
            if read_body.is_err() {
                break;
            }
            if let Ok(event) = bincode::deserialize::<InputEvent>(&buf) {
                rx_activity.store(true, Ordering::Release);
                match event {
                    InputEvent::SwitchMonitor(idx) => {
                        rx_monitor.store(idx, Ordering::Release);
                        rx_force.store(true, Ordering::Release);
                    }
                    InputEvent::SetQuality(q) => {
                        rx_quality.store(quality_to_u8(q), Ordering::Release);
                        rx_force.store(true, Ordering::Release);
                    }
                    other => {
                        if input_tx.send(other).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
        rx_stop.store(true, Ordering::Release);
        let _ = rx_shutdown_tx.send(true);
    });

    let in_x = screen_x.clone();
    let in_y = screen_y.clone();
    let in_w = screen_w.clone();
    let in_h = screen_h.clone();
    let input_exec_task = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut enigo = Enigo::new(&Settings::default())?;
        let mut scroll_acc_x: f32 = 0.0;
        let mut scroll_acc_y: f32 = 0.0;

        while let Some(event) = input_rx.blocking_recv() {
            match event {
                InputEvent::MouseMove { x_norm, y_norm } => {
                    let ox = in_x.load(Ordering::Relaxed);
                    let oy = in_y.load(Ordering::Relaxed);
                    let w = in_w.load(Ordering::Relaxed).max(1);
                    let h = in_h.load(Ordering::Relaxed).max(1);
                    let x = ox + (x_norm.clamp(0.0, 1.0) * (w - 1).max(1) as f32).round() as i32;
                    let y = oy + (y_norm.clamp(0.0, 1.0) * (h - 1).max(1) as f32).round() as i32;
                    let _ = enigo.move_mouse(x, y, Coordinate::Abs);
                }
                InputEvent::MouseDown { button } => {
                    let _ = enigo.button(map_mouse_btn(button), Direction::Press);
                }
                InputEvent::MouseUp { button } => {
                    let _ = enigo.button(map_mouse_btn(button), Direction::Release);
                }
                InputEvent::MouseScroll { delta_x, delta_y } => {
                    scroll_acc_x += delta_x;
                    scroll_acc_y += delta_y;

                    let steps_x = scroll_acc_x.trunc() as i32;
                    if steps_x != 0 {
                        scroll_acc_x -= steps_x as f32;
                        let _ = enigo.scroll(-steps_x, Axis::Horizontal);
                    }

                    let steps_y = scroll_acc_y.trunc() as i32;
                    if steps_y != 0 {
                        scroll_acc_y -= steps_y as f32;
                        let _ = enigo.scroll(-steps_y, Axis::Vertical);
                    }
                }
                InputEvent::KeyPress { key_char } => {
                    let _ = enigo.text(&key_char.to_string());
                }
                InputEvent::SpecialKeyPress { key } => {
                    let _ = enigo.key(map_enigo_special_key(key), Direction::Click);
                }
                InputEvent::PasteText { text } => {
                    let _ = enigo.text(&text);
                }
                InputEvent::Shortcut(sc) => {
                    execute_os_shortcut(&mut enigo, sc);
                }
                InputEvent::KeyCombo {
                    ctrl,
                    alt,
                    shift,
                    meta,
                    key_char,
                } => {
                    if ctrl {
                        let _ = enigo.key(Key::Control, Direction::Press);
                    }
                    if alt {
                        let _ = enigo.key(Key::Alt, Direction::Press);
                    }
                    if shift {
                        let _ = enigo.key(Key::Shift, Direction::Press);
                    }
                    if meta {
                        let _ = enigo.key(Key::Meta, Direction::Press);
                    }

                    let _ = enigo.key(Key::Unicode(key_char), Direction::Click);

                    if meta {
                        let _ = enigo.key(Key::Meta, Direction::Release);
                    }
                    if shift {
                        let _ = enigo.key(Key::Shift, Direction::Release);
                    }
                    if alt {
                        let _ = enigo.key(Key::Alt, Direction::Release);
                    }
                    if ctrl {
                        let _ = enigo.key(Key::Control, Direction::Release);
                    }
                }
                InputEvent::SwitchMonitor(_) | InputEvent::SetQuality(_) => {}
            }
        }
        Ok(())
    });

    let cap_x = screen_x.clone();
    let cap_y = screen_y.clone();
    let cap_w = screen_w.clone();
    let cap_h = screen_h.clone();
    let cap_stop = stop_flag.clone();
    let cap_shutdown_tx = shutdown_tx.clone();
    let mut cap_shutdown_rx = shutdown_rx;
    let capture_task = tokio::task::spawn_blocking(move || -> Result<()> {
        let rt = tokio::runtime::Handle::current();
        let mut active_monitor: Option<Monitor> = None;
        let mut active_mon_idx: u8 = 0;
        let mut monitor_count: u8 = 1;
        let mut rgb_buf: Vec<u8> = Vec::with_capacity(1920 * 1080 * 3);
        let mut tile_rgb_buf: Vec<u8> =
            Vec::with_capacity((RDP_TILE_SIZE * RDP_TILE_SIZE * 3) as usize);
        let mut jpeg_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
        let mut encoded_buf: Vec<u8> = Vec::with_capacity(256 * 1024);
        let mut prev_tile_hashes: Vec<u64> = Vec::new();
        let mut prev_dims: (u32, u32) = (0, 0);
        let mut last_fp: Option<u64> = None;
        let mut last_change_at = Instant::now();

        while !cap_stop.load(Ordering::Acquire) {
            let start = Instant::now();
            let desired_idx = requested_monitor.load(Ordering::Acquire);
            let q_code = quality_code.load(Ordering::Acquire);
            let rtt_ms = conn.rtt(noq::PathId::ZERO).unwrap_or_default().as_millis();
            let (max_w, jpeg_quality, active_interval) = quality_params(q_code, rtt_ms);

            if active_monitor.is_none() || active_mon_idx != desired_idx {
                if let Ok(monitors) = Monitor::all() {
                    let count = monitors.len().min(255) as u8;
                    if count > 0 {
                        monitor_count = count;
                        let clamped_idx = (desired_idx as usize) % (count as usize);
                        active_mon_idx = clamped_idx as u8;
                        requested_monitor.store(active_mon_idx, Ordering::Release);
                        if let Some(m) = monitors.into_iter().nth(clamped_idx) {
                            if let (Ok(mx), Ok(my)) = (m.x(), m.y()) {
                                cap_x.store(mx, Ordering::Relaxed);
                                cap_y.store(my, Ordering::Relaxed);
                            }
                            if let (Ok(w), Ok(h)) = (m.width(), m.height()) {
                                cap_w.store(w as i32, Ordering::Relaxed);
                                cap_h.store(h as i32, Ordering::Relaxed);
                                println!(
                                    "🖥️ Monitor activo {}/{}: {}x{}",
                                    active_mon_idx + 1,
                                    monitor_count,
                                    w,
                                    h
                                );
                            }
                            active_monitor = Some(m);
                            last_fp = None;
                            prev_dims = (0, 0);
                        }
                    }
                }
            }

            let had_input = input_activity.swap(false, Ordering::AcqRel);
            if had_input {
                last_change_at = Instant::now();
            }

            if let Some(ref monitor) = active_monitor {
                match monitor.capture_image() {
                    Ok(rgba_img) => {
                        let raw_w = rgba_img.width();
                        let raw_h = rgba_img.height();

                        let fp = fingerprint_rgba(rgba_img.as_raw(), raw_w, raw_h);
                        let force = force_keyframe.swap(false, Ordering::AcqRel);

                        if !force && last_fp == Some(fp) {
                            // Pantalla sin cambios: omitir redimensionado, JPEG y envío por red
                            let idle_for = last_change_at.elapsed();
                            let sleep_dur = if idle_for > Duration::from_secs(1) {
                                Duration::from_millis(120)
                            } else {
                                active_interval
                            };
                            let elapsed = start.elapsed();
                            if elapsed < sleep_dur {
                                std::thread::sleep(sleep_dur - elapsed);
                            }
                            continue;
                        }

                        last_fp = Some(fp);
                        last_change_at = Instant::now();

                        if let (Ok(mx), Ok(my)) = (monitor.x(), monitor.y()) {
                            cap_x.store(mx, Ordering::Relaxed);
                            cap_y.store(my, Ordering::Relaxed);
                        }
                        if let (Ok(lw), Ok(lh)) = (monitor.width(), monitor.height()) {
                            cap_w.store(lw as i32, Ordering::Relaxed);
                            cap_h.store(lh as i32, Ordering::Relaxed);
                        }

                        let (width, height) = if raw_w > max_w {
                            let target_h =
                                ((raw_h as f32) * (max_w as f32 / raw_w as f32)).round() as u32;
                            let resized = image::imageops::resize(
                                &rgba_img,
                                max_w,
                                target_h,
                                image::imageops::FilterType::Triangle,
                            );
                            rgba_to_rgb_into(resized.as_raw(), &mut rgb_buf);
                            (max_w, target_h)
                        } else {
                            rgba_to_rgb_into(rgba_img.as_raw(), &mut rgb_buf);
                            (raw_w, raw_h)
                        };

                        let dirty_rects = compute_dirty_tiles(
                            &rgb_buf,
                            width,
                            height,
                            &mut prev_tile_hashes,
                            &mut prev_dims,
                            force,
                        );

                        let frame = match dirty_rects {
                            Some(rects) if rects.is_empty() => {
                                let elapsed = start.elapsed();
                                if elapsed < active_interval {
                                    std::thread::sleep(active_interval - elapsed);
                                }
                                continue;
                            }
                            Some(rects) => {
                                let mut tiles = Vec::with_capacity(rects.len());
                                for (tx, ty, tw, th) in rects {
                                    extract_rgb_tile(
                                        &rgb_buf,
                                        width,
                                        tx,
                                        ty,
                                        tw,
                                        th,
                                        &mut tile_rgb_buf,
                                    );
                                    let mut tile_jpeg = Vec::with_capacity(8192);
                                    let mut enc =
                                        JpegEncoder::new_with_quality(&mut tile_jpeg, jpeg_quality);
                                    if enc
                                        .encode(
                                            &tile_rgb_buf,
                                            tw,
                                            th,
                                            image::ExtendedColorType::Rgb8,
                                        )
                                        .is_ok()
                                    {
                                        tiles.push(DirtyTile {
                                            x: tx,
                                            y: ty,
                                            width: tw,
                                            height: th,
                                            jpeg_data: tile_jpeg,
                                        });
                                    }
                                }
                                VideoFrame {
                                    width,
                                    height,
                                    monitor_index: active_mon_idx,
                                    monitor_count,
                                    jpeg_data: Vec::new(),
                                    tiles,
                                }
                            }
                            None => {
                                jpeg_buf.clear();
                                let mut encoder =
                                    JpegEncoder::new_with_quality(&mut jpeg_buf, jpeg_quality);
                                encoder.encode(
                                    &rgb_buf,
                                    width,
                                    height,
                                    image::ExtendedColorType::Rgb8,
                                )?;
                                VideoFrame {
                                    width,
                                    height,
                                    monitor_index: active_mon_idx,
                                    monitor_count,
                                    jpeg_data: std::mem::take(&mut jpeg_buf),
                                    tiles: Vec::new(),
                                }
                            }
                        };

                        encoded_buf.clear();
                        bincode::serialize_into(&mut encoded_buf, &frame)?;
                        if !frame.jpeg_data.is_empty() {
                            jpeg_buf = frame.jpeg_data;
                        }
                        let len = (encoded_buf.len() as u32).to_be_bytes();

                        let write_res = rt.block_on(async {
                            tokio::select! {
                                res = async {
                                    send.write_all(&len).await?;
                                    send.write_all(&encoded_buf).await
                                } => res,
                                _ = cap_shutdown_rx.changed() => {
                                    Err(noq::WriteError::ClosedStream)
                                }
                            }
                        });
                        if write_res.is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        active_monitor = None;
                        last_fp = None;
                        prev_dims = (0, 0);
                        std::thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }

            let elapsed = start.elapsed();
            if elapsed < active_interval {
                std::thread::sleep(active_interval - elapsed);
            }
        }
        let _ = send.reset(0u32.into());
        cap_stop.store(true, Ordering::Release);
        let _ = cap_shutdown_tx.send(true);
        Ok(())
    });

    let _ = tokio::join!(input_rx_task, input_exec_task, capture_task);
    println!("🖥️ Escritorio remoto finalizado");
    Ok(())
}

fn execute_os_shortcut(enigo: &mut Enigo, sc: RemoteShortcut) {
    #[cfg(target_os = "macos")]
    let primary_mod = Key::Meta;
    #[cfg(not(target_os = "macos"))]
    let primary_mod = Key::Control;

    let target_key = match sc {
        RemoteShortcut::Copy => Key::Unicode('c'),
        RemoteShortcut::Paste => Key::Unicode('v'),
        RemoteShortcut::Cut => Key::Unicode('x'),
        RemoteShortcut::SelectAll => Key::Unicode('a'),
        RemoteShortcut::Undo => Key::Unicode('z'),
        RemoteShortcut::SwitchApp => Key::Tab,
        RemoteShortcut::SpotlightOrStart => Key::Space,
        RemoteShortcut::CloseWindow => Key::Unicode('w'),
    };

    let _ = enigo.key(primary_mod, Direction::Press);
    let _ = enigo.key(target_key, Direction::Click);
    let _ = enigo.key(primary_mod, Direction::Release);
}

async fn handle_uni_stream(mut recv: RecvStream) -> Result<()> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_HEADER_BYTES {
        anyhow::bail!("Tamaño de cabecera unidireccional inválido: {}", len);
    }

    let mut header_buf = vec![0u8; len];
    recv.read_exact(&mut header_buf).await?;
    let req: StreamRequest = bincode::deserialize(&header_buf)?;

    match req {
        StreamRequest::VirtualMicrophone => inject_virtual_microphone(recv).await?,
        StreamRequest::VirtualCamera => inject_virtual_camera(recv).await?,
        _ => {}
    }
    Ok(())
}

async fn inject_virtual_microphone(mut recv: RecvStream) -> Result<()> {
    println!("🎙️ Passthrough de micrófono virtual iniciado");
    let audio_buffer = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(48000)));
    let consumer_buf = audio_buffer.clone();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let thread_stop = stop_flag.clone();

    let audio_thread = std::thread::spawn(move || {
        let host = cpal::default_host();
        let Some(device) = host
            .output_devices()
            .ok()
            .and_then(|mut devs| {
                devs.find(|d| {
                    let name = d.name().unwrap_or_default().to_lowercase();
                    name.contains("cable") || name.contains("blackhole") || name.contains("virtual")
                })
            })
            .or_else(|| host.default_output_device())
        else {
            eprintln!("No se encontró dispositivo de salida de audio");
            return;
        };

        println!("🔊 Reproduciendo audio hacia: {:?}", device.name());

        let config = cpal::StreamConfig {
            channels: 1,
            sample_rate: cpal::SampleRate(48000),
            buffer_size: cpal::BufferSize::Default,
        };

        let stream = match device.build_output_stream(
            &config,
            move |output: &mut [f32], _: &cpal::OutputCallbackInfo| {
                if let Ok(mut buf) = consumer_buf.lock() {
                    for sample in output.iter_mut() {
                        *sample = buf.pop_front().unwrap_or(0.0);
                    }
                }
            },
            |err| eprintln!("Error audio virtual: {}", err),
            None,
        ) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("No se pudo abrir stream de audio virtual: {}", e);
                return;
            }
        };

        if let Err(e) = stream.play() {
            eprintln!("No se pudo iniciar reproducción de audio virtual: {}", e);
            return;
        }

        while !thread_stop.load(Ordering::Acquire) {
            std::thread::park_timeout(Duration::from_millis(200));
        }
        drop(stream);
    });

    loop {
        let mut len_buf = [0u8; 4];
        if recv.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_AUDIO_PACKET_BYTES {
            break;
        }
        let mut buf = vec![0u8; len];
        if recv.read_exact(&mut buf).await.is_err() {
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
    audio_thread.thread().unpark();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = audio_thread.join();
    })
    .await;
    Ok(())
}

async fn inject_virtual_camera(mut recv: RecvStream) -> Result<()> {
    println!("📷 Passthrough de cámara virtual iniciado");

    #[cfg(target_os = "linux")]
    let mut v4l2_file = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/video10")
        .ok();

    loop {
        let mut len_buf = [0u8; 4];
        if recv.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        if len == 0 || len > MAX_CAMERA_PACKET_BYTES {
            break;
        }
        let mut buf = vec![0u8; len];
        if recv.read_exact(&mut buf).await.is_err() {
            break;
        }

        if let Ok(pkt) = bincode::deserialize::<CameraPacket>(&buf) {
            #[cfg(target_os = "linux")]
            if let Some(ref mut file) = v4l2_file {
                use std::io::Write;
                if let Ok(dyn_img) =
                    image::load_from_memory_with_format(&pkt.jpeg_data, image::ImageFormat::Jpeg)
                {
                    let rgb = dyn_img.to_rgb8();
                    let _ = file.write_all(rgb.as_raw());
                }
            }

            #[cfg(not(target_os = "linux"))]
            {
                let _ = pkt.jpeg_data.len();
            }
        }
    }
    Ok(())
}

async fn start_local_webdav(root_dir: PathBuf) -> Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    let dav_server = DavHandler::builder()
        .filesystem(LocalFs::new(
            root_dir,
            true,
            true,
            cfg!(target_os = "macos"),
        ))
        .locksystem(FakeLs::new())
        .autoindex(true)
        .build_handler();

    tokio::spawn(async move {
        loop {
            if let Ok((stream, _)) = listener.accept().await {
                let io = TokioIo::new(stream);
                let dav = dav_server.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let dav = dav.clone();
                        async move {
                            let resp = dav.handle(req).await;
                            let (mut parts, body) = resp.into_parts();
                            let existing_len = parts
                                .headers
                                .get(hyper::header::CONTENT_LENGTH)
                                .and_then(|v| v.to_str().ok())
                                .and_then(|s| s.parse::<u64>().ok());

                            if let Some(len) = existing_len {
                                parts.headers.remove(hyper::header::TRANSFER_ENCODING);
                                Ok::<_, Infallible>(Response::from_parts(
                                    parts,
                                    WebDavBody::Streamed {
                                        inner: body,
                                        remaining: len,
                                    },
                                ))
                            } else {
                                let full_bytes = match body.collect().await {
                                    Ok(collected) => collected.to_bytes(),
                                    Err(_) => Bytes::new(),
                                };

                                parts.headers.remove(hyper::header::TRANSFER_ENCODING);
                                parts.headers.insert(
                                    hyper::header::CONTENT_LENGTH,
                                    hyper::header::HeaderValue::from(full_bytes.len()),
                                );

                                Ok::<_, Infallible>(Response::from_parts(
                                    parts,
                                    WebDavBody::Buffered(Some(full_bytes)),
                                ))
                            }
                        }
                    });
                    let _ = Builder::new(TokioExecutor::new())
                        .serve_connection(io, service)
                        .await;
                });
            }
        }
    });

    Ok(addr)
}

fn map_mouse_btn(btn: MouseBtn) -> Button {
    match btn {
        MouseBtn::Left => Button::Left,
        MouseBtn::Right => Button::Right,
        MouseBtn::Middle => Button::Middle,
    }
}

fn map_enigo_special_key(key: SpecialKey) -> Key {
    match key {
        SpecialKey::Return => Key::Return,
        SpecialKey::Backspace => Key::Backspace,
        SpecialKey::Tab => Key::Tab,
        SpecialKey::Escape => Key::Escape,
        SpecialKey::Delete => Key::Delete,
        SpecialKey::Space => Key::Space,
        SpecialKey::Up => Key::UpArrow,
        SpecialKey::Down => Key::DownArrow,
        SpecialKey::Left => Key::LeftArrow,
        SpecialKey::Right => Key::RightArrow,
        SpecialKey::Home => Key::Home,
        SpecialKey::End => Key::End,
        SpecialKey::PageUp => Key::PageUp,
        SpecialKey::PageDown => Key::PageDown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_tile_detector_isolates_single_changed_tile() {
        let width = 256u32;
        let height = 256u32;
        let mut rgb = vec![10u8; (width * height * 3) as usize];
        let mut hashes = Vec::new();
        let mut dims = (0, 0);

        // First frame forces keyframe (None)
        assert!(compute_dirty_tiles(&rgb, width, height, &mut hashes, &mut dims, true).is_none());
        // Identical frame yields 0 dirty tiles
        let empty =
            compute_dirty_tiles(&rgb, width, height, &mut hashes, &mut dims, false).unwrap();
        assert!(empty.is_empty());

        // Mutate one pixel in bottom-right tile (128..256, 128..256)
        let idx = ((140 * width + 140) * 3) as usize;
        rgb[idx] = 255;
        let dirty =
            compute_dirty_tiles(&rgb, width, height, &mut hashes, &mut dims, false).unwrap();
        assert_eq!(dirty, vec![(128, 128, 128, 128)]);
    }

    #[test]
    fn fingerprint_detects_identical_and_changed_frames() {
        let mut frame = vec![42u8; 640 * 480 * 4];
        let fp1 = fingerprint_rgba(&frame, 640, 480);
        let fp2 = fingerprint_rgba(&frame, 640, 480);
        assert_eq!(fp1, fp2);

        frame[0] = 99;
        let fp3 = fingerprint_rgba(&frame, 640, 480);
        assert_ne!(fp1, fp3);
    }

    #[test]
    fn rgba_to_rgb_strips_alpha_into_reused_buffer() {
        let rgba = [10u8, 20, 30, 255, 40, 50, 60, 128];
        let mut out = vec![1, 2, 3];
        rgba_to_rgb_into(&rgba, &mut out);
        assert_eq!(out, vec![10, 20, 30, 40, 50, 60]);
    }
}
