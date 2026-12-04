#![windows_subsystem = "windows"]

mod auth;

use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use dashmap::DashMap;
use gpui::{
    canvas, div, img, prelude::*, px, rgb, size, AnyElement, App, Bounds, ClipboardItem, Context,
    FocusHandle, Focusable, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PathPromptOptions, Pixels, Render, RenderImage, ScrollDelta, ScrollEvent,
    ScrollHandle, SharedString, TitlebarOptions, Window, WindowBounds, WindowOptions,
};
use image::{codecs::jpeg::JpegEncoder, Frame, RgbaImage};
use nokhwa::{
    pixel_format::RgbFormat,
    utils::{CameraIndex, RequestedFormat, RequestedFormatType, Resolution},
    Camera,
};
use protocol::{
    AudioPacket, CameraPacket, ClientInfo, ClipboardMessage, ControlMessage, FileUploadAck,
    InputEvent, MouseBtn, PowerCommand, RdpQuality, RemoteShortcut, SpecialKey, StreamRequest,
    SystemTelemetry, TerminalInput, TerminalOutput, VideoFrame,
};
use quinn::{Connection, Endpoint, ServerConfig};
use std::{
    collections::VecDeque,
    net::SocketAddr,
    path::PathBuf,
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{
        mpsc::{self, Sender},
        oneshot, watch, Notify,
    },
};
use uuid::Uuid;

const MAX_VIDEO_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_TERMINAL_MSG_BYTES: usize = 1024 * 1024;
const MAX_TERMINAL_LINES: usize = 2000;
const MAX_CLIPBOARD_BYTES: usize = 2 * 1024 * 1024;
const MAX_TELEMETRY_BYTES: usize = 64 * 1024;
const MAX_UPLOAD_ACK_BYTES: usize = 64 * 1024;
const UPLOAD_CHUNK_SIZE: usize = 64 * 1024;
const APP_ICON_PNG: &[u8] = include_bytes!("../../assets/icon.png");

fn hash_str(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in s.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

fn open_url_os(url: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(url).spawn();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(url).spawn();
    }
}

/// Decodifica JPEG directamente a BGRA en una sola pasada SIMD con zune-jpeg (sin copias extra ni swap R↔B)
fn decode_jpeg_to_bgra(jpeg_bytes: &[u8]) -> Option<RgbaImage> {
    use zune_jpeg::zune_core::{
        bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions,
    };
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(jpeg_bytes), options);
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    RgbaImage::from_raw(info.width as u32, info.height as u32, pixels)
}

fn load_app_icon_image() -> Option<Arc<RenderImage>> {
    let dyn_img = image::load_from_memory_with_format(APP_ICON_PNG, image::ImageFormat::Png).ok()?;
    let mut rgba: RgbaImage = dyn_img.to_rgba8();
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new(vec![Frame::new(rgba)])))
}

fn open_folder_os(target: &str) {
    #[cfg(target_os = "windows")]
    {
        let path = if target.ends_with(':') {
            format!("{}\\", target)
        } else {
            target.to_string()
        };
        let _ = Command::new("explorer.exe").arg(path).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(target).spawn();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(target).spawn();
    }
}

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Clone)]
pub struct PortForwardEntry {
    pub id: u64,
    pub local_port: u16,
    pub remote_port: u16,
    pub shutdown_tx: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct ClipboardSyncHandle {
    pub tx: Sender<String>,
    pub incoming: Arc<Mutex<Option<String>>>,
    pub last_hash: Arc<AtomicU64>,
    pub shutdown_tx: watch::Sender<bool>,
}

pub struct PendingApproval {
    pub info: ClientInfo,
    pub decision_tx: oneshot::Sender<bool>,
}

type PendingRegistry = Arc<DashMap<Uuid, PendingApproval>>;

#[derive(Clone)]
pub struct ClientSession {
    pub info: ClientInfo,
    pub conn: Connection,
    pub socks_addr: Option<SocketAddr>,
    pub last_socks_addr: Option<SocketAddr>,
    pub socks_shutdown: Option<watch::Sender<bool>>,
    pub webdav_addr: SocketAddr,
    pub mounted_target: Option<String>,
    pub rtt_ms: u128,
    pub cam_shutdown: Option<watch::Sender<bool>>,
    pub mic_shutdown: Option<watch::Sender<bool>>,
    pub telemetry: Option<SystemTelemetry>,
    pub port_forwards: Vec<PortForwardEntry>,
    pub clipboard_sync: Option<ClipboardSyncHandle>,
}

#[derive(Clone)]
pub struct FramePacket {
    pub width: u32,
    pub height: u32,
    pub monitor_index: u8,
    pub monitor_count: u8,
    pub image: Arc<RenderImage>,
}

type ClientRegistry = Arc<DashMap<Uuid, ClientSession>>;

fn system_font_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Segoe UI"
    } else if cfg!(target_os = "macos") {
        "Helvetica Neue"
    } else {
        "Sans"
    }
}

fn mono_font_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "Consolas"
    } else if cfg!(target_os = "macos") {
        "Menlo"
    } else {
        "Monospace"
    }
}

/// Elimina secuencias de escape ANSI (CSI/OSC) para mostrar texto limpio en la terminal integrada
fn strip_ansi_codes(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for nc in chars.by_ref() {
                        if ('@'..='~').contains(&nc) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(nc) = chars.next() {
                        if nc == '\x07' {
                            break;
                        }
                        if nc == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c != '\r' {
            out.push(c);
        }
    }
    out
}

/// Monta la URL WebDAV como unidad de red según el sistema operativo del servidor
fn mount_webdav_os(url: &str, hostname: &str) -> Result<String> {
    #[cfg(target_os = "windows")]
    {
        let _ = hostname;
        for letter in [
            'Z', 'Y', 'X', 'W', 'V', 'U', 'T', 'S', 'R', 'Q', 'P', 'O', 'N', 'M',
        ] {
            let drive_root = format!("{}:\\", letter);
            if !std::path::Path::new(&drive_root).exists() {
                let drive = format!("{}:", letter);
                let output = Command::new("net")
                    .args(["use", &drive, url])
                    .creation_flags(CREATE_NO_WINDOW)
                    .output()?;

                if output.status.success() {
                    return Ok(drive);
                } else {
                    let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
                    let out_msg = String::from_utf8_lossy(&output.stdout).trim().to_string();
                    let detail = if !err_msg.is_empty() {
                        err_msg
                    } else {
                        out_msg
                    };
                    anyhow::bail!("No se pudo montar {}: {}", drive, detail);
                }
            }
        }
        anyhow::bail!("No hay letras de unidad disponibles entre M: y Z:");
    }

    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
        let safe_host: String = hostname
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let mount_dir = format!("{}/RemoteBridge/{}", home, safe_host);
        std::fs::create_dir_all(&mount_dir)?;

        let output = Command::new("mount_webdav")
            .args([url, &mount_dir])
            .output()?;

        if output.status.success() {
            return Ok(mount_dir);
        } else {
            let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            anyhow::bail!("Error en mount_webdav: {}", err_msg);
        }
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = hostname;
        let dav_url = url.replacen("http://", "dav://", 1);
        let output = Command::new("gio").args(["mount", &dav_url]).output()?;

        if output.status.success() {
            return Ok(dav_url);
        } else {
            let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            anyhow::bail!("Error en gio mount: {}", err_msg);
        }
    }
}

/// Desmonta la unidad de red previamente conectada
fn unmount_webdav_os(target: &str) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        let output = Command::new("net")
            .args(["use", target, "/delete", "/y"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()?;

        if output.status.success() {
            return Ok(());
        } else {
            let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            anyhow::bail!("Error al desmontar {}: {}", target, err_msg);
        }
    }

    #[cfg(target_os = "macos")]
    {
        let output = Command::new("umount").arg(target).output()?;
        let _ = std::fs::remove_dir(target);
        if output.status.success() {
            return Ok(());
        } else {
            let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            anyhow::bail!("Error al desmontar {}: {}", target, err_msg);
        }
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let output = Command::new("gio").args(["mount", "-u", target]).output()?;
        if output.status.success() {
            return Ok(());
        } else {
            let err_msg = String::from_utf8_lossy(&output.stderr).trim().to_string();
            anyhow::bail!("Error al desmontar {}: {}", target, err_msg);
        }
    }
}

/// Ventana dedicada para cada sesión de Escritorio Remoto
struct RemoteDesktopWindow {
    hostname: String,
    os: String,
    pending_frame: Arc<Mutex<Option<FramePacket>>>,
    displayed_frame: Option<FramePacket>,
    frame_dirty: Arc<AtomicBool>,
    live_fps: Arc<AtomicU32>,
    live_kbps: Arc<AtomicU32>,
    quality: RdpQuality,
    shutdown_tx: watch::Sender<bool>,
    input_tx: Sender<InputEvent>,
    viewport_bounds: Arc<Mutex<Bounds<Pixels>>>,
    fill_screen: Arc<Mutex<bool>>,
    last_mouse_send: Instant,
    feedback_text: SharedString,
    focus_handle: FocusHandle,
}

impl Drop for RemoteDesktopWindow {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Focusable for RemoteDesktopWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl RemoteDesktopWindow {
    fn new(
        info: ClientInfo,
        conn: Connection,
        tokio_handle: tokio::runtime::Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let pending_frame: Arc<Mutex<Option<FramePacket>>> = Arc::new(Mutex::new(None));
        let frame_writer = pending_frame.clone();
        let frame_dirty = Arc::new(AtomicBool::new(false));
        let dirty_writer = frame_dirty.clone();
        let live_fps = Arc::new(AtomicU32::new(0));
        let live_kbps = Arc::new(AtomicU32::new(0));
        let rx_fps = live_fps.clone();
        let rx_kbps = live_kbps.clone();
        let stats_dirty = frame_dirty.clone();

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task_shutdown_tx = shutdown_tx.clone();

        let viewport_bounds = Arc::new(Mutex::new(Bounds::default()));
        let fill_screen = Arc::new(Mutex::new(false));

        let (input_tx, mut input_rx) = mpsc::channel::<InputEvent>(256);

        tokio_handle.spawn(async move {
            if let Ok((mut send, mut recv)) = conn.open_bi().await {
                if send_stream_header(&mut send, &StreamRequest::RemoteDesktop)
                    .await
                    .is_err()
                {
                    let _ = send.reset(0u32.into());
                    let _ = recv.stop(0u32.into());
                    return;
                }

                // Mailbox sin clonación: siempre conserva solo el frame JPEG más reciente
                let raw_slot: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
                let raw_notify = Arc::new(Notify::new());

                let rx_slot = raw_slot.clone();
                let rx_notify = raw_notify.clone();
                let mut rx_shutdown = shutdown_rx.clone();
                let rx_shutdown_tx = task_shutdown_tx.clone();
                let rx_task = tokio::spawn(async move {
                    let mut stats_interval = tokio::time::interval(Duration::from_secs(1));
                    let mut frames_in_sec: u32 = 0;
                    let mut bytes_in_sec: u64 = 0;

                    loop {
                        let mut len_buf = [0u8; 4];
                        let read_len = tokio::select! {
                            res = recv.read_exact(&mut len_buf) => res,
                            _ = stats_interval.tick() => {
                                let prev_fps = rx_fps.swap(frames_in_sec, Ordering::Relaxed);
                                let kbps = (bytes_in_sec / 1024) as u32;
                                let prev_kbps = rx_kbps.swap(kbps, Ordering::Relaxed);
                                if prev_fps != frames_in_sec || prev_kbps != kbps {
                                    stats_dirty.store(true, Ordering::Release);
                                }
                                frames_in_sec = 0;
                                bytes_in_sec = 0;
                                continue;
                            }
                            _ = rx_shutdown.changed() => {
                                let _ = recv.stop(0u32.into());
                                break;
                            }
                        };
                        if read_len.is_err() {
                            break;
                        }

                        let len = u32::from_be_bytes(len_buf) as usize;
                        if len == 0 || len > MAX_VIDEO_FRAME_BYTES {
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

                        frames_in_sec += 1;
                        bytes_in_sec += (len + 4) as u64;

                        if let Ok(mut guard) = rx_slot.lock() {
                            *guard = Some(buf);
                        }
                        rx_notify.notify_one();
                    }
                    let _ = rx_shutdown_tx.send(true);
                });

                let dec_slot = raw_slot.clone();
                let dec_notify = raw_notify.clone();
                let mut dec_shutdown = shutdown_rx.clone();
                let decode_task = tokio::spawn(async move {
                    loop {
                        let maybe_buf = dec_slot.lock().ok().and_then(|mut g| g.take());
                        let buf = match maybe_buf {
                            Some(b) => b,
                            None => {
                                tokio::select! {
                                    _ = dec_notify.notified() => continue,
                                    _ = dec_shutdown.changed() => break,
                                }
                            }
                        };

                        if *dec_shutdown.borrow() {
                            break;
                        }

                        let decoded =
                            tokio::task::spawn_blocking(move || -> Option<FramePacket> {
                                let frame = bincode::deserialize::<VideoFrame>(&buf).ok()?;
                                let bgra = decode_jpeg_to_bgra(&frame.jpeg_data)?;
                                let render_img = Arc::new(RenderImage::new(vec![Frame::new(bgra)]));
                                Some(FramePacket {
                                    width: frame.width,
                                    height: frame.height,
                                    monitor_index: frame.monitor_index,
                                    monitor_count: frame.monitor_count.max(1),
                                    image: render_img,
                                })
                            })
                            .await
                            .ok()
                            .flatten();

                        if *dec_shutdown.borrow() {
                            break;
                        }

                        if let Some(pkt) = decoded {
                            if let Ok(mut guard) = frame_writer.lock() {
                                *guard = Some(pkt);
                            }
                            dirty_writer.store(true, Ordering::Release);
                        }
                    }
                    if let Ok(mut guard) = dec_slot.lock() {
                        guard.take();
                    }
                });

                let mut tx_shutdown = shutdown_rx.clone();
                let tx_shutdown_tx = task_shutdown_tx.clone();
                let tx_task = tokio::spawn(async move {
                    loop {
                        let ev = tokio::select! {
                            ev = input_rx.recv() => match ev {
                                Some(ev) => ev,
                                None => break,
                            },
                            _ = tx_shutdown.changed() => break,
                        };
                        if let Ok(encoded) = bincode::serialize(&ev) {
                            let len = (encoded.len() as u32).to_be_bytes();
                            let write_res = tokio::select! {
                                res = async {
                                    send.write_all(&len).await?;
                                    send.write_all(&encoded).await
                                } => res,
                                _ = tx_shutdown.changed() => break,
                            };
                            if write_res.is_err() {
                                break;
                            }
                        }
                    }
                    let _ = send.reset(0u32.into());
                    let _ = tx_shutdown_tx.send(true);
                });

                let _ = tokio::join!(rx_task, decode_task, tx_task);
            }
        });

        cx.on_release(|view: &mut Self, cx: &mut App| {
            let _ = view.shutdown_tx.send(true);
            if let Some(old_frame) = view.displayed_frame.take() {
                cx.drop_image(old_frame.image, None);
            }
            if let Ok(mut pending) = view.pending_frame.lock() {
                pending.take();
            }
        })
        .detach();

        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(33))
                .await;
            let keep_alive = this.update(cx, |view, cx| {
                if view.frame_dirty.swap(false, Ordering::AcqRel) {
                    cx.notify();
                }
            });
            if keep_alive.is_err() {
                break;
            }
        })
        .detach();

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        Self {
            hostname: info.hostname,
            os: info.os,
            pending_frame,
            displayed_frame: None,
            frame_dirty,
            live_fps,
            live_kbps,
            quality: RdpQuality::High,
            shutdown_tx,
            input_tx,
            viewport_bounds,
            fill_screen,
            last_mouse_send: Instant::now(),
            feedback_text: "Listo • SIMD BGRA + deduplicación de frames activos (F11: pantalla completa)".into(),
            focus_handle,
        }
    }

    fn cycle_quality(&mut self, cx: &mut Context<Self>) {
        self.quality = match self.quality {
            RdpQuality::High => RdpQuality::Balanced,
            RdpQuality::Balanced => RdpQuality::Low,
            RdpQuality::Low => RdpQuality::High,
        };
        let label = match self.quality {
            RdpQuality::High => "Alta (1080p • 30 FPS)",
            RdpQuality::Balanced => "Balanceada (1600w • 25 FPS)",
            RdpQuality::Low => "Rápida (720p • 20 FPS)",
        };
        let _ = self.input_tx.try_send(InputEvent::SetQuality(self.quality));
        self.feedback_text = format!("Calidad cambiada a {}", label).into();
        cx.notify();
    }

    fn cycle_monitor(&mut self, cx: &mut Context<Self>) {
        if let Some(ref fp) = self.displayed_frame {
            if fp.monitor_count > 1 {
                let next = (fp.monitor_index + 1) % fp.monitor_count;
                let _ = self.input_tx.try_send(InputEvent::SwitchMonitor(next));
                self.feedback_text =
                    format!("Cambiando a monitor {}/{}...", next + 1, fp.monitor_count).into();
                cx.notify();
            }
        }
    }

    fn send_shortcut(&mut self, label: &str, sc: RemoteShortcut, cx: &mut Context<Self>) {
        let _ = self.input_tx.try_send(InputEvent::Shortcut(sc));
        self.feedback_text = format!("Atajo enviado: {}", label).into();
        cx.notify();
    }

    fn paste_server_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard() {
            if let Some(text) = item.text() {
                if !text.is_empty() {
                    let chars_count = text.chars().count();
                    let _ = self.input_tx.try_send(InputEvent::PasteText { text });
                    self.feedback_text =
                        format!("Texto pegado al cliente ({} caracteres)", chars_count).into();
                    cx.notify();
                    return;
                }
            }
        }
        self.feedback_text = "El portapapeles local está vacío o no contiene texto.".into();
        cx.notify();
    }

    fn toolbar_btn(
        &self,
        id: &'static str,
        label: &str,
        bg: gpui::Rgba,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .flex_shrink_0()
            .whitespace_nowrap()
            .px_2p5()
            .py_1()
            .rounded_md()
            .bg(bg)
            .hover(|s| s.bg(rgb(0x3f3f46)))
            .cursor_pointer()
            .text_xs()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(rgb(0xffffff))
            .on_click(on_click)
            .child(label.to_string())
            .into_any_element()
    }
}

impl Render for RemoteDesktopWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Ok(mut pending) = self.pending_frame.lock() {
            if let Some(new_frame) = pending.take() {
                if let Some(old_frame) = self.displayed_frame.replace(new_frame) {
                    let _ = window.drop_image(old_frame.image);
                }
            }
        }

        let is_fill = self.fill_screen.lock().map(|g| *g).unwrap_or(false);
        let frame_pkt = self.displayed_frame.clone();
        let fps = self.live_fps.load(Ordering::Relaxed);
        let kbps = self.live_kbps.load(Ordering::Relaxed);
        let (resolution_label, monitor_info) = match &frame_pkt {
            Some(f) => {
                let stats = if fps == 0 {
                    format!("{}x{} • sin cambios", f.width, f.height)
                } else {
                    format!("{}x{} • {} fps • {} KB/s", f.width, f.height, fps, kbps)
                };
                let mon = if f.monitor_count > 1 {
                    Some((f.monitor_index, f.monitor_count))
                } else {
                    None
                };
                (stats, mon)
            }
            None => ("Conectando...".to_string(), None),
        };
        let quality_label = match self.quality {
            RdpQuality::High => "Calidad: Alta",
            RdpQuality::Balanced => "Calidad: Media",
            RdpQuality::Low => "Calidad: Rápida",
        };

        let bounds_tracker = self.viewport_bounds.clone();

        div()
            .size_full()
            .font_family(system_font_name())
            .bg(rgb(0x09090b))
            .text_color(rgb(0xffffff))
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .px_4()
                    .py_2()
                    .bg(rgb(0x141418))
                    .border_b_1()
                    .border_color(rgb(0x27272a))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w(px(0.0))
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .w(px(8.0))
                                    .h(px(8.0))
                                    .rounded_full()
                                    .bg(rgb(0x22c55e)),
                            )
                            .child(
                                div()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_sm()
                                    .child(format!(
                                        "{} ({})",
                                        self.hostname,
                                        self.os.to_uppercase()
                                    )),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(rgb(0x27272a))
                                    .text_xs()
                                    .text_color(rgb(0x38bdf8))
                                    .child(resolution_label),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .when_some(monitor_info, |this, (idx, count)| {
                                this.child(self.toolbar_btn(
                                    "rdp-monitor-switch",
                                    &format!("Monitor {}/{}", idx + 1, count),
                                    rgb(0x4f46e5),
                                    cx.listener(|view, _, _, cx| {
                                        view.cycle_monitor(cx);
                                    }),
                                ))
                            })
                            .child(self.toolbar_btn(
                                "rdp-quality-toggle",
                                quality_label,
                                rgb(0x3f3f46),
                                cx.listener(|view, _, _, cx| {
                                    view.cycle_quality(cx);
                                }),
                            ))
                            .child(self.toolbar_btn(
                                "rdp-fit-toggle",
                                if is_fill {
                                    "Llenar"
                                } else {
                                    "Ajustar"
                                },
                                rgb(0x0284c7),
                                cx.listener(|view, _, _, cx| {
                                    if let Ok(mut fill) = view.fill_screen.lock() {
                                        *fill = !*fill;
                                        view.feedback_text = if *fill {
                                            "Modo Llenar Pantalla activado (sin bandas laterales)"
                                                .into()
                                        } else {
                                            "Modo Ajustar Todo activado (pantalla completa visible)"
                                                .into()
                                        };
                                    }
                                    cx.notify();
                                }),
                            ))
                            .child(self.toolbar_btn(
                                "rdp-fullscreen",
                                "Pantalla Completa",
                                rgb(0x27272a),
                                cx.listener(|_view, _, window, _cx| {
                                    window.toggle_fullscreen();
                                }),
                            ))
                            .child(self.toolbar_btn(
                                "rdp-paste-srv",
                                "Pegar Portapapeles",
                                rgb(0x16a34a),
                                cx.listener(|view, _, _, cx| {
                                    view.paste_server_clipboard(cx);
                                }),
                            ))
                            .child(self.toolbar_btn(
                                "rdp-copy",
                                "Copiar",
                                rgb(0x27272a),
                                cx.listener(|view, _, _, cx| {
                                    view.send_shortcut("Copiar", RemoteShortcut::Copy, cx);
                                }),
                            ))
                            .child(self.toolbar_btn(
                                "rdp-paste",
                                "Pegar",
                                rgb(0x27272a),
                                cx.listener(|view, _, _, cx| {
                                    view.send_shortcut("Pegar", RemoteShortcut::Paste, cx);
                                }),
                            ))
                            .child(self.toolbar_btn(
                                "rdp-switch",
                                "Cambiar App",
                                rgb(0x2563eb),
                                cx.listener(|view, _, _, cx| {
                                    view.send_shortcut(
                                        "Cambiar Aplicación",
                                        RemoteShortcut::SwitchApp,
                                        cx,
                                    );
                                }),
                            ))
                            .child(self.toolbar_btn(
                                "rdp-spotlight",
                                "Spotlight / Inicio",
                                rgb(0x2563eb),
                                cx.listener(|view, _, _, cx| {
                                    view.send_shortcut(
                                        "Spotlight / Inicio",
                                        RemoteShortcut::SpotlightOrStart,
                                        cx,
                                    );
                                }),
                            ))
                            .child(self.toolbar_btn(
                                "rdp-close-win",
                                "Cerrar App",
                                rgb(0x991b1b),
                                cx.listener(|view, _, _, cx| {
                                    view.send_shortcut(
                                        "Cerrar Ventana",
                                        RemoteShortcut::CloseWindow,
                                        cx,
                                    );
                                }),
                            )),
                    ),
            )
            .child(
                div()
                    .id("rdp-window-canvas")
                    .track_focus(&self.focus_handle)
                    .flex_1()
                    .w_full()
                    .bg(rgb(0x000000))
                    .overflow_hidden()
                    .relative()
                    .on_mouse_move(cx.listener(|view, ev: &MouseMoveEvent, _, _| {
                        if view.last_mouse_send.elapsed() < Duration::from_millis(16) {
                            return;
                        }
                        view.last_mouse_send = Instant::now();

                        if let Ok(b) = view.viewport_bounds.lock() {
                            if b.size.width > px(0.0) && b.size.height > px(0.0) {
                                let frame_dims =
                                    view.displayed_frame.as_ref().map(|f| (f.width, f.height));
                                let fill = view.fill_screen.lock().map(|g| *g).unwrap_or(false);

                                let (x_norm, y_norm) = if let Some((w, h)) = frame_dims {
                                    let vp_w: f32 = b.size.width.into();
                                    let vp_h: f32 = b.size.height.into();
                                    let fw = w as f32;
                                    let fh = h as f32;
                                    let scale = if fill {
                                        (vp_w / fw).max(vp_h / fh)
                                    } else {
                                        (vp_w / fw).min(vp_h / fh)
                                    };
                                    let disp_w = fw * scale;
                                    let disp_h = fh * scale;
                                    let off_x = (vp_w - disp_w) * 0.5;
                                    let off_y = (vp_h - disp_h) * 0.5;
                                    let mx: f32 = (ev.position.x - b.origin.x).into();
                                    let my: f32 = (ev.position.y - b.origin.y).into();
                                    (
                                        ((mx - off_x) / disp_w).clamp(0.0, 1.0),
                                        ((my - off_y) / disp_h).clamp(0.0, 1.0),
                                    )
                                } else {
                                    (
                                        ((ev.position.x - b.origin.x) / b.size.width)
                                            .clamp(0.0, 1.0),
                                        ((ev.position.y - b.origin.y) / b.size.height)
                                            .clamp(0.0, 1.0),
                                    )
                                };
                                let _ = view
                                    .input_tx
                                    .try_send(InputEvent::MouseMove { x_norm, y_norm });
                            }
                        }
                    }))
                    .on_scroll(cx.listener(|view, ev: &ScrollEvent, _, _| {
                        let (delta_x, delta_y) = match ev.delta {
                            ScrollDelta::Lines(pt) => (pt.x, pt.y),
                            ScrollDelta::Pixels(pt) => {
                                let px_x: f32 = pt.x.into();
                                let px_y: f32 = pt.y.into();
                                (px_x / 24.0, px_y / 24.0)
                            }
                        };

                        if delta_x.abs() > f32::EPSILON || delta_y.abs() > f32::EPSILON {
                            let _ = view
                                .input_tx
                                .try_send(InputEvent::MouseScroll { delta_x, delta_y });
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|view, _ev: &MouseDownEvent, window, cx| {
                            window.focus(&view.focus_handle, cx);
                            let _ = view.input_tx.try_send(InputEvent::MouseDown {
                                button: MouseBtn::Left,
                            });
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|view, _ev: &MouseUpEvent, _, _| {
                            let _ = view.input_tx.try_send(InputEvent::MouseUp {
                                button: MouseBtn::Left,
                            });
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|view, _ev: &MouseDownEvent, _, _| {
                            let _ = view.input_tx.try_send(InputEvent::MouseDown {
                                button: MouseBtn::Right,
                            });
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Right,
                        cx.listener(|view, _ev: &MouseUpEvent, _, _| {
                            let _ = view.input_tx.try_send(InputEvent::MouseUp {
                                button: MouseBtn::Right,
                            });
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(|view, _ev: &MouseDownEvent, _, _| {
                            let _ = view.input_tx.try_send(InputEvent::MouseDown {
                                button: MouseBtn::Middle,
                            });
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Middle,
                        cx.listener(|view, _ev: &MouseUpEvent, _, _| {
                            let _ = view.input_tx.try_send(InputEvent::MouseUp {
                                button: MouseBtn::Middle,
                            });
                        }),
                    )
                    .on_key_down(cx.listener(|view, ev: &KeyDownEvent, window, _| {
                        if ev.keystroke.key.eq_ignore_ascii_case("f11") {
                            window.toggle_fullscreen();
                            return;
                        }
                        let mods = ev.keystroke.modifiers;
                        let has_combo_mod = mods.control || mods.alt || mods.platform;

                        if has_combo_mod {
                            if let Some(ch) = ev.keystroke.key.chars().next() {
                                if ev.keystroke.key.len() == 1 {
                                    let _ = view.input_tx.try_send(InputEvent::KeyCombo {
                                        ctrl: mods.control,
                                        alt: mods.alt,
                                        shift: mods.shift,
                                        meta: mods.platform,
                                        key_char: ch,
                                    });
                                    return;
                                }
                            }
                        }

                        if let Some(special) = map_gpui_special_key(&ev.keystroke.key) {
                            let _ = view
                                .input_tx
                                .try_send(InputEvent::SpecialKeyPress { key: special });
                            return;
                        }

                        if let Some(ref key_char) = ev.keystroke.key_char {
                            if let Some(ch) = key_char.chars().next() {
                                if !ch.is_control() {
                                    let _ = view
                                        .input_tx
                                        .try_send(InputEvent::KeyPress { key_char: ch });
                                }
                            }
                        }
                    }))
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                if let Ok(mut guard) = bounds_tracker.lock() {
                                    *guard = bounds;
                                }
                            },
                            |_, _, _, _| {},
                        )
                        .size_full()
                        .absolute(),
                    )
                    .child(match frame_pkt {
                        Some(fp) => {
                            let fit_mode = if is_fill {
                                gpui::ObjectFit::Cover
                            } else {
                                gpui::ObjectFit::Contain
                            };
                            div()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(img(fp.image).size_full().object_fit(fit_mode))
                        }
                        None => div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_sm()
                            .text_color(rgb(0xa1a1aa))
                            .child("Esperando transmisión de pantalla del cliente..."),
                    }),
            )
            .child(
                div()
                    .w_full()
                    .px_4()
                    .py_1p5()
                    .bg(rgb(0x121215))
                    .border_t_1()
                    .border_color(rgb(0x27272a))
                    .text_xs()
                    .text_color(rgb(0xa1a1aa))
                    .truncate()
                    .child(self.feedback_text.clone()),
            )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TermLineKind {
    System,
    Command,
    Stdout,
    Stderr,
}

#[derive(Clone)]
struct TermLine {
    kind: TermLineKind,
    text: String,
}

struct TerminalBuffer {
    lines: VecDeque<TermLine>,
    pending_stdout: String,
    pending_stderr: String,
    shell_info: String,
    cwd: String,
    connected: bool,
    exited: bool,
}

impl TerminalBuffer {
    fn new() -> Self {
        let mut lines = VecDeque::with_capacity(256);
        lines.push_back(TermLine {
            kind: TermLineKind::System,
            text: "Conectando sesión de terminal remota...".to_string(),
        });
        Self {
            lines,
            pending_stdout: String::new(),
            pending_stderr: String::new(),
            shell_info: "Conectando...".to_string(),
            cwd: String::new(),
            connected: false,
            exited: false,
        }
    }

    fn push_line(&mut self, kind: TermLineKind, text: String) {
        if self.lines.len() >= MAX_TERMINAL_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(TermLine { kind, text });
    }

    fn push_chunk(&mut self, kind: TermLineKind, raw: &str) {
        let clean = strip_ansi_codes(raw);
        let partial = match kind {
            TermLineKind::Stderr => &mut self.pending_stderr,
            _ => &mut self.pending_stdout,
        };
        partial.push_str(&clean);

        let mut completed = Vec::new();
        while let Some(idx) = partial.find('\n') {
            let line = partial[..idx].to_string();
            partial.drain(..=idx);
            completed.push(line);
        }
        if partial.len() > 8192 {
            let chunk = std::mem::take(partial);
            completed.push(chunk);
        }
        for line in completed {
            self.push_line(kind, line);
        }
    }

    fn flush_pending(&mut self) {
        if !self.pending_stdout.is_empty() {
            let text = std::mem::take(&mut self.pending_stdout);
            self.push_line(TermLineKind::Stdout, text);
        }
        if !self.pending_stderr.is_empty() {
            let text = std::mem::take(&mut self.pending_stderr);
            self.push_line(TermLineKind::Stderr, text);
        }
    }

    fn all_text(&self) -> String {
        let mut out = String::new();
        for l in &self.lines {
            out.push_str(&l.text);
            out.push('\n');
        }
        if !self.pending_stdout.is_empty() {
            out.push_str(&self.pending_stdout);
            out.push('\n');
        }
        if !self.pending_stderr.is_empty() {
            out.push_str(&self.pending_stderr);
            out.push('\n');
        }
        out
    }
}

/// Ventana dedicada para sesión de Terminal Remota en el cliente
struct RemoteTerminalWindow {
    hostname: String,
    os: String,
    conn: Connection,
    tokio_handle: tokio::runtime::Handle,
    buffer: Arc<Mutex<TerminalBuffer>>,
    dirty: Arc<AtomicBool>,
    input_tx: Sender<TerminalInput>,
    shutdown_tx: watch::Sender<bool>,
    input_text: String,
    cursor_pos: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
    status_hint: SharedString,
}

impl Drop for RemoteTerminalWindow {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Focusable for RemoteTerminalWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn spawn_terminal_stream(
    tokio_handle: &tokio::runtime::Handle,
    conn: Connection,
    buffer: Arc<Mutex<TerminalBuffer>>,
    dirty: Arc<AtomicBool>,
) -> (Sender<TerminalInput>, watch::Sender<bool>) {
    let (input_tx, mut input_rx) = mpsc::channel::<TerminalInput>(128);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let task_shutdown_tx = shutdown_tx.clone();

    tokio_handle.spawn(async move {
        let stream_res = conn.open_bi().await;
        let Ok((mut send, mut recv)) = stream_res else {
            if let Ok(mut b) = buffer.lock() {
                b.push_line(
                    TermLineKind::Stderr,
                    "No se pudo abrir el stream de terminal con el cliente.".to_string(),
                );
                b.exited = true;
                b.connected = false;
            }
            dirty.store(true, Ordering::Release);
            return;
        };

        if send_stream_header(&mut send, &StreamRequest::Terminal)
            .await
            .is_err()
        {
            let _ = send.reset(0u32.into());
            let _ = recv.stop(0u32.into());
            return;
        }

        let mut tx_shutdown = shutdown_rx.clone();
        let tx_shutdown_tx = task_shutdown_tx.clone();
        let tx_task = tokio::spawn(async move {
            loop {
                let cmd = tokio::select! {
                    item = input_rx.recv() => match item {
                        Some(c) => c,
                        None => break,
                    },
                    _ = tx_shutdown.changed() => break,
                };
                if let Ok(encoded) = bincode::serialize(&cmd) {
                    let len = (encoded.len() as u32).to_be_bytes();
                    let write_res = tokio::select! {
                        res = async {
                            send.write_all(&len).await?;
                            send.write_all(&encoded).await
                        } => res,
                        _ = tx_shutdown.changed() => break,
                    };
                    if write_res.is_err() {
                        break;
                    }
                }
            }
            let _ = send.reset(0u32.into());
            let _ = tx_shutdown_tx.send(true);
        });

        let mut read_shutdown = shutdown_rx;
        let rx_shutdown_tx = task_shutdown_tx;
        let rx_task = tokio::spawn(async move {
            loop {
                let mut len_buf = [0u8; 4];
                let read_len = tokio::select! {
                    res = recv.read_exact(&mut len_buf) => res,
                    _ = read_shutdown.changed() => {
                        let _ = recv.stop(0u32.into());
                        break;
                    }
                };
                if read_len.is_err() {
                    break;
                }
                let len = u32::from_be_bytes(len_buf) as usize;
                if len == 0 || len > MAX_TERMINAL_MSG_BYTES {
                    let _ = recv.stop(0u32.into());
                    break;
                }
                let mut buf = vec![0u8; len];
                let read_body = tokio::select! {
                    res = recv.read_exact(&mut buf) => res,
                    _ = read_shutdown.changed() => {
                        let _ = recv.stop(0u32.into());
                        break;
                    }
                };
                if read_body.is_err() {
                    break;
                }

                if let Ok(msg) = bincode::deserialize::<TerminalOutput>(&buf) {
                    if let Ok(mut b) = buffer.lock() {
                        match msg {
                            TerminalOutput::Ready { shell, cwd } => {
                                b.connected = true;
                                b.exited = false;
                                b.shell_info = shell.clone();
                                b.cwd = cwd.clone();
                                b.push_line(
                                    TermLineKind::System,
                                    format!("Conectado • Shell: {} • Directorio: {}", shell, cwd),
                                );
                            }
                            TerminalOutput::Stdout(chunk) => {
                                b.push_chunk(TermLineKind::Stdout, &chunk);
                            }
                            TerminalOutput::Stderr(chunk) => {
                                b.push_chunk(TermLineKind::Stderr, &chunk);
                            }
                            TerminalOutput::Exited(code) => {
                                b.flush_pending();
                                b.exited = true;
                                b.connected = false;
                                let msg = match code {
                                    Some(c) => {
                                        format!("Sesión de shell finalizada (código {}).", c)
                                    }
                                    None => "Sesión de shell finalizada.".to_string(),
                                };
                                b.push_line(TermLineKind::System, msg);
                            }
                        }
                    }
                    dirty.store(true, Ordering::Release);
                }
            }
            if let Ok(mut b) = buffer.lock() {
                b.flush_pending();
                if !b.exited {
                    b.exited = true;
                    b.connected = false;
                    b.push_line(
                        TermLineKind::System,
                        "Conexión de terminal cerrada.".to_string(),
                    );
                }
            }
            dirty.store(true, Ordering::Release);
            let _ = rx_shutdown_tx.send(true);
        });

        let _ = tokio::join!(tx_task, rx_task);
    });

    (input_tx, shutdown_tx)
}

impl RemoteTerminalWindow {
    fn new(
        info: ClientInfo,
        conn: Connection,
        tokio_handle: tokio::runtime::Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let buffer = Arc::new(Mutex::new(TerminalBuffer::new()));
        let dirty = Arc::new(AtomicBool::new(true));
        let (input_tx, shutdown_tx) =
            spawn_terminal_stream(&tokio_handle, conn.clone(), buffer.clone(), dirty.clone());

        cx.on_release(|view: &mut Self, _cx: &mut App| {
            let _ = view.shutdown_tx.send(true);
        })
        .detach();

        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(40))
                .await;
            let keep_alive = this.update(cx, |view, cx| {
                if view.dirty.swap(false, Ordering::AcqRel) {
                    view.scroll_handle.scroll_to_bottom();
                    cx.notify();
                }
            });
            if keep_alive.is_err() {
                break;
            }
        })
        .detach();

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        Self {
            hostname: info.hostname,
            os: info.os,
            conn,
            tokio_handle,
            buffer,
            dirty,
            input_tx,
            shutdown_tx,
            input_text: String::new(),
            cursor_pos: 0,
            history: Vec::new(),
            history_idx: None,
            scroll_handle: ScrollHandle::new(),
            focus_handle,
            status_hint:
                "Enter: ejecutar • ←/→/Home/End: editar • ↑/↓: historial • Clic en línea: copiar"
                    .into(),
        }
    }

    fn restart_shell(&mut self, cx: &mut Context<Self>) {
        let _ = self.shutdown_tx.send(true);
        if let Ok(mut b) = self.buffer.lock() {
            b.flush_pending();
            b.connected = false;
            b.exited = false;
            b.shell_info = "Reconectando...".to_string();
            b.push_line(
                TermLineKind::System,
                "Reiniciando sesión de shell remota...".to_string(),
            );
        }
        let (input_tx, shutdown_tx) = spawn_terminal_stream(
            &self.tokio_handle,
            self.conn.clone(),
            self.buffer.clone(),
            self.dirty.clone(),
        );
        self.input_tx = input_tx;
        self.shutdown_tx = shutdown_tx;
        self.status_hint = "Nueva sesión de shell iniciada.".into();
        self.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
        s.char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(s.len())
    }

    fn insert_at_cursor(&mut self, text: &str) {
        let char_count = self.input_text.chars().count();
        self.cursor_pos = self.cursor_pos.min(char_count);
        let byte_idx = Self::char_to_byte_idx(&self.input_text, self.cursor_pos);
        self.input_text.insert_str(byte_idx, text);
        self.cursor_pos += text.chars().count();
    }

    fn backspace_at_cursor(&mut self) {
        if self.cursor_pos == 0 {
            return;
        }
        let start = Self::char_to_byte_idx(&self.input_text, self.cursor_pos - 1);
        let end = Self::char_to_byte_idx(&self.input_text, self.cursor_pos);
        self.input_text.replace_range(start..end, "");
        self.cursor_pos -= 1;
    }

    fn delete_at_cursor(&mut self) {
        let char_count = self.input_text.chars().count();
        if self.cursor_pos >= char_count {
            return;
        }
        let start = Self::char_to_byte_idx(&self.input_text, self.cursor_pos);
        let end = Self::char_to_byte_idx(&self.input_text, self.cursor_pos + 1);
        self.input_text.replace_range(start..end, "");
    }

    fn submit_command(&mut self, cx: &mut Context<Self>) {
        let cmd = self.input_text.trim_end_matches(['\r', '\n']).to_string();
        self.input_text.clear();
        self.cursor_pos = 0;
        self.history_idx = None;

        if cmd.trim().eq_ignore_ascii_case("clear") || cmd.trim().eq_ignore_ascii_case("cls") {
            self.clear_output(cx);
            return;
        }

        if !cmd.trim().is_empty() {
            if self.history.last().map(|s| s.as_str()) != Some(cmd.as_str()) {
                self.history.push(cmd.clone());
                if self.history.len() > 100 {
                    self.history.remove(0);
                }
            }
        }

        if let Ok(mut b) = self.buffer.lock() {
            b.flush_pending();
            b.push_line(TermLineKind::Command, format!("$ {}", cmd));
        }

        if self.input_tx.try_send(TerminalInput::Command(cmd)).is_err() {
            self.status_hint =
                "Sesión cerrada. Haz clic en \"Reiniciar\" para abrir un nuevo shell.".into();
        }
        self.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    fn send_interrupt(&mut self, cx: &mut Context<Self>) {
        if let Ok(mut b) = self.buffer.lock() {
            b.push_line(TermLineKind::System, "^C (Interrupción enviada)".to_string());
        }
        let _ = self.input_tx.try_send(TerminalInput::Interrupt);
        self.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    fn clear_output(&mut self, cx: &mut Context<Self>) {
        if let Ok(mut b) = self.buffer.lock() {
            b.lines.clear();
            b.pending_stdout.clear();
            b.pending_stderr.clear();
        }
        cx.notify();
    }

    fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard() {
            if let Some(text) = item.text() {
                let single_line = text.replace(['\r', '\n'], " ");
                self.insert_at_cursor(&single_line);
                cx.notify();
            }
        }
    }

    fn copy_output(&mut self, cx: &mut Context<Self>) {
        if let Ok(b) = self.buffer.lock() {
            cx.write_to_clipboard(ClipboardItem::new_string(b.all_text()));
            self.status_hint = "Salida de la terminal copiada al portapapeles.".into();
            cx.notify();
        }
    }

    fn header_btn(
        &self,
        id: &'static str,
        label: &str,
        bg: gpui::Rgba,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .flex_shrink_0()
            .whitespace_nowrap()
            .px_2p5()
            .py_1()
            .rounded_md()
            .bg(bg)
            .hover(|s| s.bg(rgb(0x3f3f46)))
            .cursor_pointer()
            .text_xs()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(rgb(0xffffff))
            .on_click(on_click)
            .child(label.to_string())
            .into_any_element()
    }
}

impl Render for RemoteTerminalWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (lines, pending_out, pending_err, shell_info, cwd, connected, exited) = self
            .buffer
            .lock()
            .map(|b| {
                (
                    b.lines.iter().cloned().collect::<Vec<_>>(),
                    b.pending_stdout.clone(),
                    b.pending_stderr.clone(),
                    b.shell_info.clone(),
                    b.cwd.clone(),
                    b.connected,
                    b.exited,
                )
            })
            .unwrap_or_else(|_| {
                (
                    Vec::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    false,
                    true,
                )
            });

        let dot_color = if connected {
            rgb(0x22c55e)
        } else if exited {
            rgb(0xef4444)
        } else {
            rgb(0xeab308)
        };

        let cursor_byte = Self::char_to_byte_idx(&self.input_text, self.cursor_pos);
        let input_display = if self.input_text.is_empty() {
            "Escribe un comando y presiona Enter...".to_string()
        } else {
            format!(
                "{}▌{}",
                &self.input_text[..cursor_byte],
                &self.input_text[cursor_byte..]
            )
        };

        div()
            .id("remote-terminal-root")
            .track_focus(&self.focus_handle)
            .size_full()
            .font_family(system_font_name())
            .bg(rgb(0x09090b))
            .text_color(rgb(0xe4e4e7))
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, _ev: &MouseDownEvent, window, cx| {
                    window.focus(&view.focus_handle, cx);
                }),
            )
            .on_key_down(cx.listener(|view, ev: &KeyDownEvent, _, cx| {
                let mods = ev.keystroke.modifiers;
                let key = ev.keystroke.key.to_lowercase();

                if (mods.control || mods.platform) && key == "v" {
                    view.paste_clipboard(cx);
                    return;
                }
                if mods.control && key == "c" {
                    if !view.input_text.is_empty() {
                        view.input_text.clear();
                        view.cursor_pos = 0;
                        cx.notify();
                    } else {
                        view.send_interrupt(cx);
                    }
                    return;
                }
                if mods.control && key == "l" {
                    view.clear_output(cx);
                    return;
                }
                if mods.control && key == "u" {
                    view.input_text.clear();
                    view.cursor_pos = 0;
                    cx.notify();
                    return;
                }

                match key.as_str() {
                    "enter" | "return" => {
                        view.submit_command(cx);
                    }
                    "backspace" => {
                        view.backspace_at_cursor();
                        cx.notify();
                    }
                    "delete" => {
                        view.delete_at_cursor();
                        cx.notify();
                    }
                    "left" | "arrowleft" => {
                        if view.cursor_pos > 0 {
                            view.cursor_pos -= 1;
                            cx.notify();
                        }
                    }
                    "right" | "arrowright" => {
                        let len = view.input_text.chars().count();
                        if view.cursor_pos < len {
                            view.cursor_pos += 1;
                            cx.notify();
                        }
                    }
                    "home" => {
                        view.cursor_pos = 0;
                        cx.notify();
                    }
                    "end" => {
                        view.cursor_pos = view.input_text.chars().count();
                        cx.notify();
                    }
                    "up" | "arrowup" => {
                        if !view.history.is_empty() {
                            let next_idx = match view.history_idx {
                                None => view.history.len() - 1,
                                Some(0) => 0,
                                Some(i) => i - 1,
                            };
                            view.history_idx = Some(next_idx);
                            view.input_text = view.history[next_idx].clone();
                            view.cursor_pos = view.input_text.chars().count();
                            cx.notify();
                        }
                    }
                    "down" | "arrowdown" => {
                        if let Some(i) = view.history_idx {
                            if i + 1 < view.history.len() {
                                view.history_idx = Some(i + 1);
                                view.input_text = view.history[i + 1].clone();
                            } else {
                                view.history_idx = None;
                                view.input_text.clear();
                            }
                            view.cursor_pos = view.input_text.chars().count();
                            cx.notify();
                        }
                    }
                    "escape" => {
                        view.input_text.clear();
                        view.cursor_pos = 0;
                        view.history_idx = None;
                        cx.notify();
                    }
                    _ => {
                        if !mods.control && !mods.alt && !mods.platform {
                            if let Some(ref kc) = ev.keystroke.key_char {
                                if !kc.chars().any(|c| c.is_control()) {
                                    view.insert_at_cursor(kc);
                                    cx.notify();
                                }
                            }
                        }
                    }
                }
            }))
            .child(
                div()
                    .w_full()
                    .px_4()
                    .py_2p5()
                    .bg(rgb(0x141418))
                    .border_b_1()
                    .border_color(rgb(0x27272a))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w(px(0.0))
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .w(px(8.0))
                                    .h(px(8.0))
                                    .rounded_full()
                                    .bg(dot_color),
                            )
                            .child(
                                div()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_sm()
                                    .text_color(rgb(0xffffff))
                                    .child(format!(
                                        "Terminal — {} ({})",
                                        self.hostname,
                                        self.os.to_uppercase()
                                    )),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(rgb(0x27272a))
                                    .text_xs()
                                    .text_color(rgb(0x38bdf8))
                                    .child(shell_info),
                            )
                            .when(!cwd.is_empty(), |this| {
                                this.child(
                                    div()
                                        .min_w(px(0.0))
                                        .max_w(px(240.0))
                                        .truncate()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_md()
                                        .bg(rgb(0x18181b))
                                        .font_family(mono_font_name())
                                        .text_xs()
                                        .text_color(rgb(0xa1a1aa))
                                        .child(cwd),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .child(self.header_btn(
                                "term-restart",
                                "Reiniciar",
                                if exited {
                                    rgb(0x16a34a)
                                } else {
                                    rgb(0x27272a)
                                },
                                cx.listener(|view, _, _, cx| {
                                    view.restart_shell(cx);
                                }),
                            ))
                            .child(self.header_btn(
                                "term-interrupt",
                                "Ctrl+C",
                                rgb(0x991b1b),
                                cx.listener(|view, _, _, cx| {
                                    view.send_interrupt(cx);
                                }),
                            ))
                            .child(self.header_btn(
                                "term-paste",
                                "Pegar",
                                rgb(0x27272a),
                                cx.listener(|view, _, _, cx| {
                                    view.paste_clipboard(cx);
                                }),
                            ))
                            .child(self.header_btn(
                                "term-copy",
                                "Copiar Salida",
                                rgb(0x27272a),
                                cx.listener(|view, _, _, cx| {
                                    view.copy_output(cx);
                                }),
                            ))
                            .child(self.header_btn(
                                "term-clear",
                                "Limpiar",
                                rgb(0x27272a),
                                cx.listener(|view, _, _, cx| {
                                    view.clear_output(cx);
                                }),
                            )),
                    ),
            )
            .child(
                div()
                    .id("term-output-scroll")
                    .track_scroll(&self.scroll_handle)
                    .flex_1()
                    .w_full()
                    .min_w(px(0.0))
                    .overflow_y_scroll()
                    .p_4()
                    .bg(rgb(0x09090b))
                    .font_family(mono_font_name())
                    .text_xs()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .children(lines.into_iter().enumerate().map(|(idx, line)| {
                        let color = match line.kind {
                            TermLineKind::System => rgb(0x34d399),
                            TermLineKind::Command => rgb(0x38bdf8),
                            TermLineKind::Stdout => rgb(0xe4e4e7),
                            TermLineKind::Stderr => rgb(0xf87171),
                        };
                        let copy_text = line.text.clone();
                        let mut el = div()
                            .id(("term-line", idx))
                            .w_full()
                            .min_w(px(0.0))
                            .px_1()
                            .rounded_sm()
                            .hover(|s| s.bg(rgb(0x18181b)))
                            .cursor_pointer()
                            .text_color(color)
                            .on_click(cx.listener(move |view, _, _, cx| {
                                if !copy_text.is_empty() {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_text.clone(),
                                    ));
                                    view.status_hint = "Línea copiada al portapapeles.".into();
                                    cx.notify();
                                }
                            }));
                        if line.kind == TermLineKind::Command {
                            el = el.font_weight(gpui::FontWeight::BOLD);
                        }
                        if line.text.is_empty() {
                            el.child(" ")
                        } else {
                            el.child(line.text)
                        }
                    }))
                    .when(!pending_out.is_empty(), |this| {
                        this.child(
                            div()
                                .w_full()
                                .min_w(px(0.0))
                                .text_color(rgb(0xe4e4e7))
                                .child(pending_out),
                        )
                    })
                    .when(!pending_err.is_empty(), |this| {
                        this.child(
                            div()
                                .w_full()
                                .min_w(px(0.0))
                                .text_color(rgb(0xf87171))
                                .child(pending_err),
                        )
                    }),
            )
            .child(
                div()
                    .w_full()
                    .px_4()
                    .py_2p5()
                    .bg(rgb(0x141418))
                    .border_t_1()
                    .border_color(rgb(0x27272a))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_shrink_0()
                            .font_family(mono_font_name())
                            .text_sm()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0x38bdf8))
                            .child("$"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(0x09090b))
                            .border_1()
                            .border_color(rgb(0x27272a))
                            .font_family(mono_font_name())
                            .text_xs()
                            .truncate()
                            .text_color(if self.input_text.is_empty() {
                                rgb(0x71717a)
                            } else {
                                rgb(0xffffff)
                            })
                            .child(input_display),
                    )
                    .child(self.header_btn(
                        "term-run",
                        "Ejecutar",
                        rgb(0x16a34a),
                        cx.listener(|view, _, _, cx| {
                            view.submit_command(cx);
                        }),
                    )),
            )
            .child(
                div()
                    .w_full()
                    .px_4()
                    .py_1()
                    .bg(rgb(0x101013))
                    .border_t_1()
                    .border_color(rgb(0x27272a))
                    .text_xs()
                    .text_color(rgb(0x71717a))
                    .truncate()
                    .child(self.status_hint.clone()),
            )
    }
}

/// Ventana principal de administración de clientes
struct DashboardView {
    registry: ClientRegistry,
    pending_approvals: PendingRegistry,
    auth_store: Arc<auth::AuthStore>,
    ui_dirty: Arc<AtomicBool>,
    selected_client: Option<Uuid>,
    tokio_handle: tokio::runtime::Handle,
    copied_tag: Option<&'static str>,
    status_banner: SharedString,
    async_status: Arc<Mutex<Option<String>>>,
    app_icon: Option<Arc<RenderImage>>,
    confirm_sleep_client: Option<Uuid>,
    next_forward_id: u64,
}

impl DashboardView {
    fn new(
        registry: ClientRegistry,
        pending_approvals: PendingRegistry,
        auth_store: Arc<auth::AuthStore>,
        ui_dirty: Arc<AtomicBool>,
        tokio_handle: tokio::runtime::Handle,
        cx: &mut Context<Self>,
    ) -> Self {
        let async_status: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let status_reader = async_status.clone();
        let app_icon = load_app_icon_image();

        cx.on_release(|view: &mut Self, cx: &mut App| {
            if let Some(icon) = view.app_icon.take() {
                cx.drop_image(icon, None);
            }
        })
        .detach();

        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;
            let keep_alive = this.update(cx, |view, cx| {
                let mut changed = view.ui_dirty.swap(false, Ordering::AcqRel);
                if let Ok(mut guard) = status_reader.lock() {
                    if let Some(msg) = guard.take() {
                        view.status_banner = msg.into();
                        changed = true;
                    }
                }

                // Sincronización bidireccional de portapapeles con los clientes activos
                let active_clips: Vec<(String, ClipboardSyncHandle)> = view
                    .registry
                    .iter()
                    .filter_map(|e| {
                        e.value()
                            .clipboard_sync
                            .clone()
                            .map(|h| (e.value().info.hostname.clone(), h))
                    })
                    .collect();

                if !active_clips.is_empty() {
                    let mut received_from: Option<(String, String)> = None;
                    for (host, handle) in &active_clips {
                        if let Ok(mut guard) = handle.incoming.lock() {
                            if let Some(text) = guard.take() {
                                received_from = Some((host.clone(), text));
                                break;
                            }
                        }
                    }

                    if let Some((host, text)) = received_from {
                        let h = hash_str(&text);
                        for (_, handle) in &active_clips {
                            handle.last_hash.store(h, Ordering::Release);
                        }
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        view.status_banner =
                            format!("Portapapeles actualizado desde {}", host).into();
                        changed = true;
                    } else if let Some(local_text) = cx
                        .read_from_clipboard()
                        .and_then(|item| item.text())
                        .filter(|s| !s.is_empty() && s.len() <= MAX_CLIPBOARD_BYTES)
                    {
                        let h = hash_str(&local_text);
                        for (_, handle) in &active_clips {
                            if handle.last_hash.load(Ordering::Acquire) != h {
                                handle.last_hash.store(h, Ordering::Release);
                                let _ = handle.tx.try_send(local_text.clone());
                            }
                        }
                    }
                }

                // Auto-seleccionar el primer cliente conectado si no hay ninguno seleccionado
                let needs_select = match view.selected_client {
                    Some(id) => !view.registry.contains_key(&id),
                    None => !view.registry.is_empty(),
                };
                if needs_select {
                    let mut ids: Vec<(String, Uuid)> = view
                        .registry
                        .iter()
                        .map(|e| (e.value().info.hostname.clone(), *e.key()))
                        .collect();
                    ids.sort_by(|a, b| a.0.cmp(&b.0));
                    view.selected_client = ids.first().map(|(_, id)| *id);
                    view.confirm_sleep_client = None;
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
            if keep_alive.is_err() {
                break;
            }
        })
        .detach();

        Self {
            registry,
            pending_approvals,
            auth_store,
            ui_dirty,
            selected_client: None,
            tokio_handle,
            copied_tag: None,
            status_banner: "Servidor QUIC activo en 0.0.0.0:4433".into(),
            async_status,
            app_icon,
            confirm_sleep_client: None,
            next_forward_id: 1,
        }
    }

    fn approve_pending(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        if let Some((_, pending)) = self.pending_approvals.remove(&client_id) {
            let host = pending.info.hostname.clone();
            self.auth_store.approve(client_id);
            let _ = pending.decision_tx.send(true);
            self.status_banner = format!("Cliente aprobado y guardado: {}", host).into();
            self.ui_dirty.store(true, Ordering::Release);
            cx.notify();
        }
    }

    fn reject_pending(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        if let Some((_, pending)) = self.pending_approvals.remove(&client_id) {
            let host = pending.info.hostname.clone();
            let _ = pending.decision_tx.send(false);
            self.status_banner = format!("Solicitud rechazada: {}", host).into();
            self.ui_dirty.store(true, Ordering::Release);
            cx.notify();
        }
    }

    fn revoke_client(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        self.auth_store.revoke(client_id);
        if let Some(entry) = self.registry.get(&client_id) {
            let hostname = entry.info.hostname.clone();
            entry.conn.close(0u32.into(), b"access revoked by server");
            self.status_banner =
                format!("Acceso revocado para {} (deberá aprobarse nuevamente).", hostname).into();
            self.ui_dirty.store(true, Ordering::Release);
            cx.notify();
        }
    }

    fn toggle_clipboard_sync(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        let Some(mut entry) = self.registry.get_mut(&client_id) else {
            return;
        };

        if let Some(handle) = entry.clipboard_sync.take() {
            drop(entry);
            let _ = handle.shutdown_tx.send(true);
            self.status_banner = "Sincronización de portapapeles desactivada.".into();
            cx.notify();
            return;
        }

        let conn = entry.conn.clone();
        let initial_hash = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .map(|t| hash_str(&t))
            .unwrap_or(0);
        let handle = start_clipboard_sync(
            &self.tokio_handle,
            conn,
            initial_hash,
            self.registry.clone(),
            client_id,
            self.ui_dirty.clone(),
        );
        entry.clipboard_sync = Some(handle);
        drop(entry);

        self.status_banner = "Sincronización bidireccional de portapapeles activa.".into();
        cx.notify();
    }

    fn add_port_forward(&mut self, client_id: Uuid, remote_port: u16, cx: &mut Context<Self>) {
        let Some(mut entry) = self.registry.get_mut(&client_id) else {
            return;
        };

        if let Some(existing) = entry.port_forwards.iter().find(|f| f.remote_port == remote_port) {
            let local_port = existing.local_port;
            drop(entry);
            self.status_banner = format!(
                "El puerto :{} ya está reenviado en 127.0.0.1:{}",
                remote_port, local_port
            )
            .into();
            cx.notify();
            return;
        }

        let conn = entry.conn.clone();
        match start_port_forward(&self.tokio_handle, conn, remote_port) {
            Ok((local_port, shutdown_tx)) => {
                let id = self.next_forward_id;
                self.next_forward_id += 1;
                entry.port_forwards.push(PortForwardEntry {
                    id,
                    local_port,
                    remote_port,
                    shutdown_tx,
                });
                drop(entry);
                self.status_banner = format!(
                    "Puerto reenviado: http://127.0.0.1:{} → cliente:{}",
                    local_port, remote_port
                )
                .into();
            }
            Err(e) => {
                drop(entry);
                self.status_banner =
                    format!("No se pudo reenviar el puerto {}: {}", remote_port, e).into();
            }
        }
        cx.notify();
    }

    fn remove_port_forward(&mut self, client_id: Uuid, fwd_id: u64, cx: &mut Context<Self>) {
        let Some(mut entry) = self.registry.get_mut(&client_id) else {
            return;
        };
        if let Some(pos) = entry.port_forwards.iter().position(|f| f.id == fwd_id) {
            let removed = entry.port_forwards.remove(pos);
            drop(entry);
            let _ = removed.shutdown_tx.send(true);
            self.status_banner = format!(
                "Reenvío detenido (127.0.0.1:{} → :{}).",
                removed.local_port, removed.remote_port
            )
            .into();
            cx.notify();
        }
    }

    fn upload_files_to_client(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        let Some(session) = self.registry.get(&client_id) else {
            return;
        };
        let conn = session.conn.clone();
        let hostname = session.info.hostname.clone();
        drop(session);

        let tokio_handle = self.tokio_handle.clone();
        let status_out = self.async_status.clone();
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(format!("Enviar archivos a {}", hostname).into()),
        });

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths_rx.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            let count = paths.len();
            let _ = this.update(cx, |view, cx| {
                view.status_banner =
                    format!("Iniciando envío directo QUIC de {} archivo(s)...", count).into();
                cx.notify();
            });
            tokio_handle.spawn(async move {
                upload_files_over_quic(conn, paths, status_out).await;
            });
        })
        .detach();
    }

    fn send_power_action(&mut self, client_id: Uuid, cmd: PowerCommand, cx: &mut Context<Self>) {
        if matches!(cmd, PowerCommand::Sleep) {
            if self.confirm_sleep_client != Some(client_id) {
                self.confirm_sleep_client = Some(client_id);
                self.status_banner =
                    "Haz clic nuevamente en \"Confirmar Suspensión\" para suspender el equipo remoto."
                        .into();
                cx.notify();

                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(6)).await;
                    let _ = this.update(cx, |view, cx| {
                        if view.confirm_sleep_client == Some(client_id) {
                            view.confirm_sleep_client = None;
                            cx.notify();
                        }
                    });
                })
                .detach();
                return;
            }
            self.confirm_sleep_client = None;
        }

        let Some(session) = self.registry.get(&client_id) else {
            return;
        };
        let conn = session.conn.clone();
        let hostname = session.info.hostname.clone();
        drop(session);

        let action_label = match cmd {
            PowerCommand::LockScreen => "Bloqueo de pantalla",
            PowerCommand::WakeDisplay => "Despertar pantalla",
            PowerCommand::Sleep => "Suspensión del equipo",
        };

        let status_out = self.async_status.clone();
        self.status_banner = format!("Enviando {} a {}...", action_label, hostname).into();
        cx.notify();

        self.tokio_handle.spawn(async move {
            let res: Result<()> = async {
                let (mut send, _recv) = conn.open_bi().await?;
                send_stream_header(&mut send, &StreamRequest::PowerAction(cmd)).await?;
                send.finish()?;
                Ok(())
            }
            .await;

            if let Ok(mut st) = status_out.lock() {
                *st = Some(match res {
                    Ok(()) => format!("{} enviado a {}.", action_label, hostname),
                    Err(e) => format!("Error al enviar {}: {}", action_label, e),
                });
            }
        });
    }

    fn toggle_camera(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        let Some(mut entry) = self.registry.get_mut(&client_id) else {
            return;
        };

        if let Some(stop_tx) = entry.cam_shutdown.take() {
            drop(entry);
            let _ = stop_tx.send(true);
            self.status_banner = "Transmisión de cámara detenida.".into();
            cx.notify();
            return;
        }

        let conn = entry.conn.clone();
        let (stop_tx, stop_rx) = watch::channel(false);
        entry.cam_shutdown = Some(stop_tx);
        drop(entry);

        let reg = self.registry.clone();
        let dirty = self.ui_dirty.clone();
        self.tokio_handle.spawn(async move {
            let _ = stream_server_camera(conn, stop_rx).await;
            if let Some(mut entry) = reg.get_mut(&client_id) {
                entry.cam_shutdown = None;
            }
            dirty.store(true, Ordering::Release);
        });

        self.status_banner = "Transmitiendo webcam del servidor al cliente (JPEG)...".into();
        cx.notify();
    }

    fn toggle_microphone(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        let Some(mut entry) = self.registry.get_mut(&client_id) else {
            return;
        };

        if let Some(stop_tx) = entry.mic_shutdown.take() {
            drop(entry);
            let _ = stop_tx.send(true);
            self.status_banner = "Transmisión de micrófono detenida.".into();
            cx.notify();
            return;
        }

        let conn = entry.conn.clone();
        let (stop_tx, stop_rx) = watch::channel(false);
        entry.mic_shutdown = Some(stop_tx);
        drop(entry);

        let reg = self.registry.clone();
        let dirty = self.ui_dirty.clone();
        self.tokio_handle.spawn(async move {
            let _ = stream_server_microphone(conn, stop_rx).await;
            if let Some(mut entry) = reg.get_mut(&client_id) {
                entry.mic_shutdown = None;
            }
            dirty.store(true, Ordering::Release);
        });

        self.status_banner = "Transmitiendo micrófono del servidor al cliente...".into();
        cx.notify();
    }

    fn disconnect_client(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        if let Some(entry) = self.registry.get(&client_id) {
            let hostname = entry.info.hostname.clone();
            entry.conn.close(0u32.into(), b"disconnected by server");
            self.status_banner = format!("Desconectando {}...", hostname).into();
            self.ui_dirty.store(true, Ordering::Release);
            cx.notify();
        }
    }

    fn toggle_socks_tunnel(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        let Some(mut entry) = self.registry.get_mut(&client_id) else {
            return;
        };

        if let Some(stop_tx) = entry.socks_shutdown.take() {
            entry.socks_addr = None;
            drop(entry);
            let _ = stop_tx.send(true);
            self.status_banner = "Túnel TCP (SOCKS5) detenido.".into();
            cx.notify();
            return;
        }

        let conn = entry.conn.clone();
        let preferred_addr = entry.last_socks_addr;
        match start_socks5_tunnel(&self.tokio_handle, conn, preferred_addr) {
            Ok((addr, stop_tx)) => {
                entry.socks_addr = Some(addr);
                entry.last_socks_addr = Some(addr);
                entry.socks_shutdown = Some(stop_tx);
                drop(entry);
                self.status_banner =
                    format!("Túnel TCP (SOCKS5) activo en socks5h://{}", addr).into();
            }
            Err(e) => {
                drop(entry);
                self.status_banner = format!("Error al iniciar túnel TCP: {}", e).into();
            }
        }
        cx.notify();
    }

    fn toggle_mount_webdav(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        let session_opt = self.registry.get(&client_id).map(|e| e.value().clone());
        let Some(session) = session_opt else {
            return;
        };

        let reg = self.registry.clone();
        let status_out = self.async_status.clone();

        if let Some(existing_target) = session.mounted_target {
            self.status_banner = format!("Desmontando {}...", existing_target).into();
            cx.notify();

            self.tokio_handle.spawn(async move {
                let target_clone = existing_target.clone();
                let res =
                    tokio::task::spawn_blocking(move || unmount_webdav_os(&target_clone)).await;

                match res {
                    Ok(Ok(())) => {
                        if let Some(mut entry) = reg.get_mut(&client_id) {
                            entry.mounted_target = None;
                        }
                        if let Ok(mut st) = status_out.lock() {
                            *st = Some(format!("Unidad desmontada: {}", existing_target));
                        }
                    }
                    Ok(Err(e)) => {
                        if let Ok(mut st) = status_out.lock() {
                            *st = Some(format!("Error al desmontar: {}", e));
                        }
                    }
                    Err(e) => {
                        if let Ok(mut st) = status_out.lock() {
                            *st = Some(format!("Error interno al desmontar: {}", e));
                        }
                    }
                }
            });
        } else {
            let url = format!("http://{}", session.webdav_addr);
            let hostname = session.info.hostname.clone();
            self.status_banner = format!("Montando unidad remota ({})...", url).into();
            cx.notify();

            self.tokio_handle.spawn(async move {
                let url_clone = url.clone();
                let res =
                    tokio::task::spawn_blocking(move || mount_webdav_os(&url_clone, &hostname))
                        .await;

                match res {
                    Ok(Ok(mounted_path)) => {
                        if let Some(mut entry) = reg.get_mut(&client_id) {
                            entry.mounted_target = Some(mounted_path.clone());
                        }
                        if let Ok(mut st) = status_out.lock() {
                            *st = Some(format!(
                                "Unidad montada en {} ({}) — lista para abrir en tu IDE",
                                mounted_path, url
                            ));
                        }
                    }
                    Ok(Err(e)) => {
                        if let Ok(mut st) = status_out.lock() {
                            *st = Some(format!("{}", e));
                        }
                    }
                    Err(e) => {
                        if let Ok(mut st) = status_out.lock() {
                            *st = Some(format!("Error interno al montar: {}", e));
                        }
                    }
                }
            });
        }
    }

    fn open_rdp_window(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        if let Some(session) = self.registry.get(&client_id) {
            let info = session.info.clone();
            let conn = session.conn.clone();
            let handle = self.tokio_handle.clone();
            let title_name = info.hostname.clone();

            let bounds = Bounds::centered(None, size(px(1280.0), px(820.0)), cx);
            let _ = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some(format!("Escritorio Remoto — {}", title_name).into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| RemoteDesktopWindow::new(info, conn, handle, window, cx)),
            );

            self.status_banner =
                format!("Ventana de escritorio remoto abierta para {}", title_name).into();
            cx.notify();
        }
    }

    fn open_terminal_window(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        if let Some(session) = self.registry.get(&client_id) {
            let info = session.info.clone();
            let conn = session.conn.clone();
            let handle = self.tokio_handle.clone();
            let title_name = info.hostname.clone();

            let bounds = Bounds::centered(None, size(px(960.0), px(620.0)), cx);
            let _ = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some(format!("Terminal Remota — {}", title_name).into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| RemoteTerminalWindow::new(info, conn, handle, window, cx)),
            );

            self.status_banner =
                format!("Terminal remota iniciada en {}", title_name).into();
            cx.notify();
        }
    }

    fn copy_text(&mut self, tag: &'static str, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
        self.copied_tag = Some(tag);
        self.status_banner = format!("Copiado al portapapeles: {}", text).into();
        cx.notify();

        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            let _ = this.update(cx, |view, cx| {
                if view.copied_tag == Some(tag) {
                    view.copied_tag = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut clients: Vec<ClientSession> =
            self.registry.iter().map(|e| e.value().clone()).collect();
        clients.sort_by(|a, b| a.info.hostname.cmp(&b.info.hostname));
        let client_count = clients.len();

        let mut pending: Vec<ClientInfo> = self
            .pending_approvals
            .iter()
            .map(|e| e.value().info.clone())
            .collect();
        pending.sort_by(|a, b| a.hostname.cmp(&b.hostname));

        let token_str = self.auth_store.token().to_string();
        let token_for_copy = token_str.clone();
        let token_copied = self.copied_tag == Some("token");

        div()
            .flex_shrink_0()
            .w(px(300.0))
            .h_full()
            .bg(rgb(0x111114))
            .border_r_1()
            .border_color(rgb(0x27272a))
            .flex()
            .flex_col()
            .child(
                div()
                    .px_4()
                    .py_3p5()
                    .border_b_1()
                    .border_color(rgb(0x27272a))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w(px(0.0))
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .child(match self.app_icon.clone() {
                                Some(icon) => div()
                                    .flex_shrink_0()
                                    .w(px(30.0))
                                    .h(px(30.0))
                                    .child(img(icon).size_full()),
                                None => div()
                                    .flex_shrink_0()
                                    .w(px(10.0))
                                    .h(px(10.0))
                                    .rounded_full()
                                    .bg(rgb(0x38bdf8)),
                            })
                            .child(
                                div()
                                    .min_w(px(0.0))
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .min_w(px(0.0))
                                            .truncate()
                                            .text_sm()
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_color(rgb(0xf4f4f5))
                                            .child("Remote Bridge"),
                                    )
                                    .child(
                                        div()
                                            .min_w(px(0.0))
                                            .truncate()
                                            .text_xs()
                                            .text_color(rgb(0x71717a))
                                            .child("Servidor QUIC • :4433"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px_2p5()
                            .py_0p5()
                            .rounded_full()
                            .bg(if client_count > 0 {
                                rgb(0x0f2942)
                            } else {
                                rgb(0x27272a)
                            })
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(if client_count > 0 {
                                rgb(0x38bdf8)
                            } else {
                                rgb(0xa1a1aa)
                            })
                            .child(format!("{}", client_count)),
                    ),
            )
            .child(
                div()
                    .px_3()
                    .py_2p5()
                    .border_b_1()
                    .border_color(rgb(0x27272a))
                    .bg(rgb(0x0d0d10))
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0x71717a))
                            .child("TOKEN DE EMPAREJAMIENTO"),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(0x18181b))
                            .border_1()
                            .border_color(rgb(0x27272a))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .font_family(mono_font_name())
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(rgb(0x38bdf8))
                                    .child(token_str),
                            )
                            .child(
                                div()
                                    .id("copy-pairing-token")
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(if token_copied {
                                        rgb(0x16a34a)
                                    } else {
                                        rgb(0x27272a)
                                    })
                                    .hover(|s| s.bg(rgb(0x3f3f46)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.copy_text("token", token_for_copy.clone(), cx);
                                    }))
                                    .child(if token_copied { "¡Copiado!" } else { "Copiar" }),
                            ),
                    ),
            )
            .when(!pending.is_empty(), |this| {
                this.child(
                    div()
                        .px_3()
                        .py_2p5()
                        .border_b_1()
                        .border_color(rgb(0x27272a))
                        .bg(rgb(0x181410))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(rgb(0xfbbf24))
                                        .child("SOLICITUDES PENDIENTES"),
                                )
                                .child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(rgb(0x78350f))
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(rgb(0xfef3c7))
                                        .child(format!("{}", pending.len())),
                                ),
                        )
                        .children(pending.into_iter().map(|p| {
                            let pid = p.id;
                            div()
                                .w_full()
                                .min_w(px(0.0))
                                .p_2p5()
                                .rounded_lg()
                                .bg(rgb(0x18181b))
                                .border_1()
                                .border_color(rgb(0x78350f))
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .w_full()
                                        .min_w(px(0.0))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .truncate()
                                                .text_xs()
                                                .font_weight(gpui::FontWeight::BOLD)
                                                .text_color(rgb(0xffffff))
                                                .child(p.hostname),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .whitespace_nowrap()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(rgb(0x27272a))
                                                .text_xs()
                                                .text_color(rgb(0xd4d4d8))
                                                .child(p.os.to_uppercase()),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .id(SharedString::from(format!("approve-{}", pid)))
                                                .flex_1()
                                                .py_1()
                                                .rounded_md()
                                                .bg(rgb(0x16a34a))
                                                .hover(|s| s.bg(rgb(0x15803d)))
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_xs()
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(rgb(0xffffff))
                                                .on_click(cx.listener(move |view, _, _, cx| {
                                                    view.approve_pending(pid, cx);
                                                }))
                                                .child("Aprobar"),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!("reject-{}", pid)))
                                                .flex_1()
                                                .py_1()
                                                .rounded_md()
                                                .bg(rgb(0x991b1b))
                                                .hover(|s| s.bg(rgb(0xb91c1c)))
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_xs()
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(rgb(0xffffff))
                                                .on_click(cx.listener(move |view, _, _, cx| {
                                                    view.reject_pending(pid, cx);
                                                }))
                                                .child("Rechazar"),
                                        ),
                                )
                        })),
                )
            })
            .child(
                div()
                    .px_4()
                    .pt_3()
                    .pb_1p5()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(0x71717a))
                    .child("EQUIPOS CONECTADOS"),
            )
            .child(
                div()
                    .id("sidebar-clients-scroll")
                    .flex_1()
                    .w_full()
                    .min_w(px(0.0))
                    .overflow_y_scroll()
                    .px_3()
                    .pb_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(clients.is_empty(), |this| {
                        this.child(
                            div()
                                .mt_2()
                                .p_3p5()
                                .rounded_lg()
                                .bg(rgb(0x18181b))
                                .border_1()
                                .border_color(rgb(0x27272a))
                                .text_xs()
                                .text_color(rgb(0x71717a))
                                .child("Esperando conexiones de clientes..."),
                        )
                    })
                    .children(clients.into_iter().map(|client| {
                        let id = client.info.id;
                        let is_selected = self.selected_client == Some(id);
                        let border_col = if is_selected {
                            rgb(0x3b82f6)
                        } else {
                            rgb(0x27272a)
                        };
                        let card_bg = if is_selected {
                            rgb(0x172033)
                        } else {
                            rgb(0x18181b)
                        };

                        let (dot_color, quality_label) = if client.rtt_ms < 60 {
                            (rgb(0x22c55e), "Óptima")
                        } else if client.rtt_ms < 150 {
                            (rgb(0xeab308), "Media")
                        } else {
                            (rgb(0xef4444), "Alta")
                        };

                        div()
                            .id(SharedString::from(id.to_string()))
                            .w_full()
                            .min_w(px(0.0))
                            .p_3()
                            .rounded_lg()
                            .bg(card_bg)
                            .border_1()
                            .border_color(border_col)
                            .hover(|s| s.border_color(rgb(0x60a5fa)))
                            .cursor_pointer()
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.selected_client = Some(id);
                                view.confirm_sleep_client = None;
                                cx.notify();
                            }))
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .w_full()
                                    .min_w(px(0.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .w(px(8.0))
                                                    .h(px(8.0))
                                                    .rounded_full()
                                                    .bg(dot_color),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w(px(0.0))
                                                    .truncate()
                                                    .font_weight(gpui::FontWeight::BOLD)
                                                    .text_sm()
                                                    .text_color(rgb(0xffffff))
                                                    .child(client.info.hostname.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .whitespace_nowrap()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_md()
                                            .bg(rgb(0x27272a))
                                            .text_xs()
                                            .text_color(rgb(0xd4d4d8))
                                            .child(client.info.os.to_uppercase()),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w(px(0.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .text_xs()
                                    .text_color(rgb(0xa1a1aa))
                                    .child(
                                        div()
                                            .min_w(px(0.0))
                                            .truncate()
                                            .child(format!("ID: {}", &id.to_string()[..8])),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .whitespace_nowrap()
                                            .child(format!("{} • {} ms", quality_label, client.rtt_ms)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .pt_0p5()
                                    .child(self.mini_badge("TCP", client.socks_addr.is_some()))
                                    .child(self.mini_badge("WebDAV", client.mounted_target.is_some()))
                                    .child(self.mini_badge("FWD", !client.port_forwards.is_empty()))
                                    .child(self.mini_badge("CLIP", client.clipboard_sync.is_some()))
                                    .child(self.mini_badge("CAM", client.cam_shutdown.is_some()))
                                    .child(self.mini_badge("MIC", client.mic_shutdown.is_some())),
                            )
                    })),
            )
    }

    fn mini_badge(&self, label: &str, active: bool) -> impl IntoElement {
        let (bg, fg) = if active {
            (rgb(0x064e3b), rgb(0x34d399))
        } else {
            (rgb(0x27272a), rgb(0x71717a))
        };

        div()
            .flex_shrink_0()
            .whitespace_nowrap()
            .px_1p5()
            .py_0p5()
            .rounded_sm()
            .bg(bg)
            .text_xs()
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(fg)
            .child(label.to_string())
    }

    fn render_main_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self
            .selected_client
            .and_then(|id| self.registry.get(&id).map(|e| e.value().clone()));

        let body = match selected {
            Some(client) => {
                let id = client.info.id;
                let (dot_color, rtt_text_color, quality_label) = if client.rtt_ms < 60 {
                    (rgb(0x22c55e), rgb(0x34d399), "Óptima")
                } else if client.rtt_ms < 150 {
                    (rgb(0xeab308), rgb(0xfacc15), "Media")
                } else {
                    (rgb(0xef4444), rgb(0xf87171), "Alta latencia")
                };

                div()
                    .w_full()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.0))
                            .p_4()
                            .rounded_xl()
                            .bg(rgb(0x141418))
                            .border_1()
                            .border_color(rgb(0x27272a))
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .w_full()
                                    .min_w(px(0.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .min_w(px(0.0))
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .min_w(px(0.0))
                                                            .truncate()
                                                            .text_xl()
                                                            .font_weight(gpui::FontWeight::BOLD)
                                                            .text_color(rgb(0xffffff))
                                                            .child(client.info.hostname.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .whitespace_nowrap()
                                                            .px_2()
                                                            .py_0p5()
                                                            .rounded_md()
                                                            .bg(rgb(0x27272a))
                                                            .text_xs()
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(rgb(0xd4d4d8))
                                                            .child(client.info.os.to_uppercase()),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .min_w(px(0.0))
                                                    .truncate()
                                                    .font_family(mono_font_name())
                                                    .text_xs()
                                                    .text_color(rgb(0x71717a))
                                                    .child(format!("UUID: {}", id)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .whitespace_nowrap()
                                                    .px_3()
                                                    .py_1p5()
                                                    .rounded_full()
                                                    .bg(rgb(0x18181b))
                                                    .border_1()
                                                    .border_color(rgb(0x27272a))
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .w(px(8.0))
                                                            .h(px(8.0))
                                                            .rounded_full()
                                                            .bg(dot_color),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                                            .text_color(rtt_text_color)
                                                            .child(format!(
                                                                "{} ({} ms)",
                                                                quality_label, client.rtt_ms
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("btn-revoke-client")
                                                    .flex_shrink_0()
                                                    .whitespace_nowrap()
                                                    .px_2p5()
                                                    .py_1p5()
                                                    .rounded_lg()
                                                    .bg(rgb(0x27272a))
                                                    .hover(|s| s.bg(rgb(0xb45309)))
                                                    .cursor_pointer()
                                                    .text_xs()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xfbbf24))
                                                    .on_click(cx.listener(move |view, _, _, cx| {
                                                        view.revoke_client(id, cx);
                                                    }))
                                                    .child("Revocar"),
                                            )
                                            .child(
                                                div()
                                                    .id("btn-disconnect-client")
                                                    .flex_shrink_0()
                                                    .whitespace_nowrap()
                                                    .px_2p5()
                                                    .py_1p5()
                                                    .rounded_lg()
                                                    .bg(rgb(0x27272a))
                                                    .hover(|s| s.bg(rgb(0x991b1b)))
                                                    .cursor_pointer()
                                                    .text_xs()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xe4e4e7))
                                                    .on_click(cx.listener(move |view, _, _, cx| {
                                                        view.disconnect_client(id, cx);
                                                    }))
                                                    .child("Desconectar"),
                                            ),
                                    ),
                            )
                            .child(self.telemetry_strip(client.telemetry.as_ref())),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.0))
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(self.socks_card(
                                id,
                                "Túnel TCP / Proxy SOCKS5 (VPN / Zscaler)",
                                client.socks_addr,
                                cx,
                            ))
                            .child(self.webdav_card(
                                id,
                                format!("http://{}", client.webdav_addr),
                                client.mounted_target.clone(),
                                cx,
                            ))
                            .child(self.port_forward_card(id, &client.port_forwards, cx)),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.0))
                            .p_4()
                            .rounded_xl()
                            .bg(rgb(0x18181b))
                            .border_1()
                            .border_color(rgb(0x27272a))
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w(px(0.0))
                                            .truncate()
                                            .text_sm()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xf4f4f5))
                                            .child("Control Remoto, Terminal y Energía"),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .whitespace_nowrap()
                                            .text_xs()
                                            .text_color(rgb(0x71717a))
                                            .child("Sesiones y acciones de sistema"),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(self.action_button(
                                        "btn-open-rdp-win",
                                        "Abrir Escritorio Remoto",
                                        rgb(0x16a34a),
                                        rgb(0x15803d),
                                        cx.listener(move |view, _, _, cx| {
                                            view.open_rdp_window(id, cx);
                                        }),
                                    ))
                                    .child(self.action_button(
                                        "btn-open-term-win",
                                        "Abrir Terminal Remota",
                                        rgb(0x0284c7),
                                        rgb(0x0369a1),
                                        cx.listener(move |view, _, _, cx| {
                                            view.open_terminal_window(id, cx);
                                        }),
                                    ))
                                    .child(self.action_button(
                                        "btn-power-lock",
                                        "Bloquear Pantalla",
                                        rgb(0x27272a),
                                        rgb(0x3f3f46),
                                        cx.listener(move |view, _, _, cx| {
                                            view.send_power_action(
                                                id,
                                                PowerCommand::LockScreen,
                                                cx,
                                            );
                                        }),
                                    ))
                                    .child(self.action_button(
                                        "btn-power-wake",
                                        "Despertar Pantalla",
                                        rgb(0x27272a),
                                        rgb(0x3f3f46),
                                        cx.listener(move |view, _, _, cx| {
                                            view.send_power_action(
                                                id,
                                                PowerCommand::WakeDisplay,
                                                cx,
                                            );
                                        }),
                                    ))
                                    .child(self.action_button(
                                        "btn-power-sleep",
                                        if self.confirm_sleep_client == Some(id) {
                                            "¿Confirmar Suspensión?"
                                        } else {
                                            "Suspender Equipo"
                                        },
                                        if self.confirm_sleep_client == Some(id) {
                                            rgb(0xdc2626)
                                        } else {
                                            rgb(0x7f1d1d)
                                        },
                                        rgb(0xb91c1c),
                                        cx.listener(move |view, _, _, cx| {
                                            view.send_power_action(id, PowerCommand::Sleep, cx);
                                        }),
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.0))
                            .p_4()
                            .rounded_xl()
                            .bg(rgb(0x18181b))
                            .border_1()
                            .border_color(rgb(0x27272a))
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .min_w(px(0.0))
                                            .truncate()
                                            .text_sm()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xf4f4f5))
                                            .child("Periféricos y Portapapeles"),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .whitespace_nowrap()
                                            .text_xs()
                                            .text_color(rgb(0x71717a))
                                            .child("Sincronización en tiempo real"),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(self.peripheral_switch_row(
                                        "toggle-clipboard-switch",
                                        "Portapapeles Bidireccional (Servidor ↔ Cliente)",
                                        client.clipboard_sync.is_some(),
                                        cx.listener(move |view, _, _, cx| {
                                            view.toggle_clipboard_sync(id, cx);
                                        }),
                                    ))
                                    .child(self.peripheral_switch_row(
                                        "toggle-cam-switch",
                                        "Cámara del Servidor (JPEG 640×480)",
                                        client.cam_shutdown.is_some(),
                                        cx.listener(move |view, _, _, cx| {
                                            view.toggle_camera(id, cx);
                                        }),
                                    ))
                                    .child(self.peripheral_switch_row(
                                        "toggle-mic-switch",
                                        "Micrófono del Servidor (48 kHz)",
                                        client.mic_shutdown.is_some(),
                                        cx.listener(move |view, _, _, cx| {
                                            view.toggle_microphone(id, cx);
                                        }),
                                    )),
                            ),
                    )
            }
            None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .max_w(px(420.0))
                        .p_6()
                        .rounded_xl()
                        .bg(rgb(0x141418))
                        .border_1()
                        .border_color(rgb(0x27272a))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_base()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(rgb(0xf4f4f5))
                                .child("Ningún equipo seleccionado"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xa1a1aa))
                                .child("Selecciona un cliente en el panel izquierdo para gestionar su túnel TCP, archivos WebDAV, escritorio remoto o terminal."),
                        ),
                ),
        };

        div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .bg(rgb(0x09090b))
            .flex()
            .flex_col()
            .child(
                div()
                    .id("main-panel-scroll")
                    .flex_1()
                    .w_full()
                    .min_w(px(0.0))
                    .overflow_y_scroll()
                    .p_5()
                    .child(body),
            )
            .child(
                div()
                    .w_full()
                    .px_5()
                    .py_2()
                    .bg(rgb(0x111114))
                    .border_t_1()
                    .border_color(rgb(0x27272a))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_shrink_0()
                            .w(px(7.0))
                            .h(px(7.0))
                            .rounded_full()
                            .bg(rgb(0x22c55e)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_xs()
                            .text_color(rgb(0xa1a1aa))
                            .child(self.status_banner.clone()),
                    ),
            )
    }

    fn socks_card(
        &self,
        client_id: Uuid,
        title: &str,
        socks_addr: Option<SocketAddr>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_active = socks_addr.is_some();
        let is_copied = self.copied_tag == Some("socks");
        let btn_label = if is_copied { "¡Copiado!" } else { "Copiar" };
        let btn_bg = if is_copied {
            rgb(0x16a34a)
        } else {
            rgb(0x27272a)
        };

        let switch_track = if is_active {
            div()
                .flex_shrink_0()
                .w(px(36.0))
                .h(px(20.0))
                .px_0p5()
                .rounded_full()
                .bg(rgb(0x16a34a))
                .flex()
                .items_center()
                .justify_end()
                .child(div().w(px(14.0)).h(px(14.0)).rounded_full().bg(rgb(0xffffff)))
        } else {
            div()
                .flex_shrink_0()
                .w(px(36.0))
                .h(px(20.0))
                .px_0p5()
                .rounded_full()
                .bg(rgb(0x3f3f46))
                .flex()
                .items_center()
                .justify_start()
                .child(div().w(px(14.0)).h(px(14.0)).rounded_full().bg(rgb(0xd4d4d8)))
        };

        let body_row = match socks_addr {
            Some(addr) => {
                let value = format!("socks5h://{}", addr);
                let val_for_click = value.clone();
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .bg(rgb(0x09090b))
                    .border_1()
                    .border_color(rgb(0x27272a))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .font_family(mono_font_name())
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0x38bdf8))
                            .child(value),
                    )
                    .child(
                        div()
                            .id("copy-socks")
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .bg(btn_bg)
                            .hover(|s| s.bg(rgb(0x3f3f46)))
                            .cursor_pointer()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0xffffff))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.copy_text("socks", val_for_click.clone(), cx);
                            }))
                            .child(btn_label),
                    )
            }
            None => div()
                .w_full()
                .min_w(px(0.0))
                .px_3()
                .py_2()
                .rounded_lg()
                .bg(rgb(0x09090b))
                .border_1()
                .border_color(rgb(0x27272a))
                .child(
                    div()
                        .min_w(px(0.0))
                        .truncate()
                        .text_xs()
                        .text_color(rgb(0x71717a))
                        .child("Túnel detenido — activa el interruptor para enrutar tráfico TCP"),
                ),
        };

        div()
            .w_full()
            .min_w(px(0.0))
            .p_4()
            .rounded_xl()
            .bg(rgb(0x18181b))
            .border_1()
            .border_color(rgb(0x27272a))
            .flex()
            .flex_col()
            .gap_2p5()
            .child(
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0xf4f4f5))
                            .child(title.to_string()),
                    )
                    .child(
                        div()
                            .id("toggle-socks-switch")
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.toggle_socks_tunnel(client_id, cx);
                            }))
                            .child(
                                div()
                                    .whitespace_nowrap()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(if is_active {
                                        rgb(0x34d399)
                                    } else {
                                        rgb(0x71717a)
                                    })
                                    .child(if is_active { "Activo" } else { "Apagado" }),
                            )
                            .child(switch_track),
                    ),
            )
            .child(body_row)
    }

    fn webdav_card(
        &self,
        client_id: Uuid,
        value: String,
        mounted_target: Option<String>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let is_copied = self.copied_tag == Some("webdav");
        let copy_label = if is_copied { "¡Copiado!" } else { "Copiar" };
        let copy_bg = if is_copied {
            rgb(0x16a34a)
        } else {
            rgb(0x27272a)
        };

        let is_mounted = mounted_target.is_some();
        let mount_label: SharedString = match &mounted_target {
            Some(target) => format!("Desmontar ({})", target).into(),
            None => "Montar".into(),
        };
        let mount_bg = if is_mounted {
            rgb(0xdc2626)
        } else {
            rgb(0x16a34a)
        };

        let val_for_copy = value.clone();

        div()
            .w_full()
            .min_w(px(0.0))
            .p_4()
            .rounded_xl()
            .bg(rgb(0x18181b))
            .border_1()
            .border_color(rgb(0x27272a))
            .flex()
            .flex_col()
            .gap_2p5()
            .child(
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0xf4f4f5))
                            .child("Unidad de Archivos (WebDAV / IDE)"),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(if is_mounted {
                                rgb(0x064e3b)
                            } else {
                                rgb(0x27272a)
                            })
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if is_mounted {
                                rgb(0x34d399)
                            } else {
                                rgb(0x71717a)
                            })
                            .child(match &mounted_target {
                                Some(t) => format!("Montada en {}", t),
                                None => "Sin montar".to_string(),
                            }),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .bg(rgb(0x09090b))
                    .border_1()
                    .border_color(rgb(0x27272a))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .font_family(mono_font_name())
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0x38bdf8))
                            .child(value),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("upload-quic-file")
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2p5()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(0x4f46e5))
                                    .hover(|s| s.bg(rgb(0x4338ca)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.upload_files_to_client(client_id, cx);
                                    }))
                                    .child("Enviar Archivo"),
                            )
                            .when_some(mounted_target.clone(), |this, open_target| {
                                this.child(
                                    div()
                                        .id("open-webdav-folder")
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .px_2p5()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(0x0284c7))
                                        .hover(|s| s.bg(rgb(0x0369a1)))
                                        .cursor_pointer()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xffffff))
                                        .on_click(cx.listener(move |view, _, _, cx| {
                                            open_folder_os(&open_target);
                                            view.status_banner =
                                                format!("Abriendo {}...", open_target).into();
                                            cx.notify();
                                        }))
                                        .child("Abrir Carpeta"),
                                )
                            })
                            .child(
                                div()
                                    .id("mount-webdav")
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2p5()
                                    .py_1()
                                    .rounded_md()
                                    .bg(mount_bg)
                                    .hover(|s| s.bg(rgb(0x3f3f46)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.toggle_mount_webdav(client_id, cx);
                                    }))
                                    .child(mount_label),
                            )
                            .child(
                                div()
                                    .id("copy-webdav")
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2p5()
                                    .py_1()
                                    .rounded_md()
                                    .bg(copy_bg)
                                    .hover(|s| s.bg(rgb(0x3f3f46)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.copy_text("webdav", val_for_copy.clone(), cx);
                                    }))
                                    .child(copy_label),
                            ),
                    ),
            )
    }

    fn telemetry_strip(&self, telemetry: Option<&SystemTelemetry>) -> AnyElement {
        let Some(t) = telemetry else {
            return div()
                .w_full()
                .px_3()
                .py_1p5()
                .rounded_lg()
                .bg(rgb(0x09090b))
                .border_1()
                .border_color(rgb(0x27272a))
                .text_xs()
                .text_color(rgb(0x71717a))
                .child("Recopilando telemetría del cliente...")
                .into_any_element();
        };

        let cpu_color = if t.cpu_percent >= 85.0 {
            rgb(0xf87171)
        } else if t.cpu_percent >= 60.0 {
            rgb(0xfacc15)
        } else {
            rgb(0x34d399)
        };

        let ram_label = if t.mem_total_mb > 0 {
            format!(
                "RAM {:.1} / {:.1} GB",
                t.mem_used_mb as f64 / 1024.0,
                t.mem_total_mb as f64 / 1024.0
            )
        } else {
            "RAM N/D".to_string()
        };

        let disk_label = if t.disk_total_gb > 0 {
            Some(format!(
                "Disco {} GB libres / {} GB",
                t.disk_free_gb, t.disk_total_gb
            ))
        } else {
            None
        };

        let batt_label = t.battery_percent.map(|pct| {
            let suffix = if t.charging == Some(true) {
                " (Cargando)"
            } else {
                ""
            };
            format!("Batería {}%{}", pct, suffix)
        });

        div()
            .w_full()
            .px_3()
            .py_2()
            .rounded_lg()
            .bg(rgb(0x09090b))
            .border_1()
            .border_color(rgb(0x27272a))
            .flex()
            .flex_wrap()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(cpu_color)
                    .child(format!("CPU {:.0}%", t.cpu_percent)),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .whitespace_nowrap()
                    .text_xs()
                    .text_color(rgb(0xd4d4d8))
                    .child(ram_label),
            )
            .when_some(disk_label, |this, label| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_xs()
                        .text_color(rgb(0xa1a1aa))
                        .child(label),
                )
            })
            .when_some(batt_label, |this, label| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .text_xs()
                        .text_color(rgb(0x38bdf8))
                        .child(label),
                )
            })
            .into_any_element()
    }

    fn port_forward_card(
        &self,
        client_id: Uuid,
        forwards: &[PortForwardEntry],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        const PRESET_PORTS: &[u16] = &[3000, 5173, 8000, 8080, 5432, 6379];
        let active_count = forwards.len();
        let forwards_owned: Vec<PortForwardEntry> = forwards.to_vec();

        div()
            .w_full()
            .min_w(px(0.0))
            .p_4()
            .rounded_xl()
            .bg(rgb(0x18181b))
            .border_1()
            .border_color(rgb(0x27272a))
            .flex()
            .flex_col()
            .gap_2p5()
            .child(
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0xf4f4f5))
                            .child("Reenvío de Puertos Locales (Cliente → Servidor)"),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(if active_count > 0 {
                                rgb(0x064e3b)
                            } else {
                                rgb(0x27272a)
                            })
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if active_count > 0 {
                                rgb(0x34d399)
                            } else {
                                rgb(0x71717a)
                            })
                            .child(if active_count == 1 {
                                "1 activo".to_string()
                            } else {
                                format!("{} activos", active_count)
                            }),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .text_xs()
                            .text_color(rgb(0x71717a))
                            .child("Reenviar:"),
                    )
                    .children(PRESET_PORTS.iter().copied().map(|port| {
                        let already = forwards_owned.iter().any(|f| f.remote_port == port);
                        div()
                            .id(SharedString::from(format!("fwd-preset-{}", port)))
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(if already {
                                rgb(0x064e3b)
                            } else {
                                rgb(0x27272a)
                            })
                            .hover(|s| s.bg(rgb(0x3f3f46)))
                            .cursor_pointer()
                            .font_family(mono_font_name())
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if already {
                                rgb(0x34d399)
                            } else {
                                rgb(0xe4e4e7)
                            })
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.add_port_forward(client_id, port, cx);
                            }))
                            .child(if already {
                                format!("✓ :{}", port)
                            } else {
                                format!("+ :{}", port)
                            })
                    })),
            )
            .when(forwards_owned.is_empty(), |this| {
                this.child(
                    div()
                        .w_full()
                        .min_w(px(0.0))
                        .px_3()
                        .py_2()
                        .rounded_lg()
                        .bg(rgb(0x09090b))
                        .border_1()
                        .border_color(rgb(0x27272a))
                        .child(
                            div()
                                .min_w(px(0.0))
                                .truncate()
                                .text_xs()
                                .text_color(rgb(0x71717a))
                                .child("Haz clic en un puerto para exponer localhost del cliente en este servidor"),
                        ),
                )
            })
            .children(forwards_owned.into_iter().map(|fwd| {
                let fwd_id = fwd.id;
                let local_url = format!("http://127.0.0.1:{}", fwd.local_port);
                let url_for_open = local_url.clone();
                let addr_for_copy = format!("127.0.0.1:{}", fwd.local_port);

                div()
                    .w_full()
                    .min_w(px(0.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .bg(rgb(0x09090b))
                    .border_1()
                    .border_color(rgb(0x27272a))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .font_family(mono_font_name())
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0x38bdf8))
                            .child(format!(
                                "127.0.0.1:{}  →  cliente:{}",
                                fwd.local_port, fwd.remote_port
                            )),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id(SharedString::from(format!("fwd-open-{}", fwd_id)))
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(0x0284c7))
                                    .hover(|s| s.bg(rgb(0x0369a1)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        open_url_os(&url_for_open);
                                        view.status_banner =
                                            format!("Abriendo {}...", url_for_open).into();
                                        cx.notify();
                                    }))
                                    .child("Abrir"),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("fwd-copy-{}", fwd_id)))
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(0x27272a))
                                    .hover(|s| s.bg(rgb(0x3f3f46)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.copy_text("fwd", addr_for_copy.clone(), cx);
                                    }))
                                    .child("Copiar"),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("fwd-stop-{}", fwd_id)))
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(0x991b1b))
                                    .hover(|s| s.bg(rgb(0xb91c1c)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.remove_port_forward(client_id, fwd_id, cx);
                                    }))
                                    .child("Detener"),
                            ),
                    )
            }))
    }

    fn peripheral_switch_row(
        &self,
        id: &'static str,
        label: &str,
        is_active: bool,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let track = if is_active {
            div()
                .flex_shrink_0()
                .w(px(36.0))
                .h(px(20.0))
                .px_0p5()
                .rounded_full()
                .bg(rgb(0x16a34a))
                .flex()
                .items_center()
                .justify_end()
                .child(div().w(px(14.0)).h(px(14.0)).rounded_full().bg(rgb(0xffffff)))
        } else {
            div()
                .flex_shrink_0()
                .w(px(36.0))
                .h(px(20.0))
                .px_0p5()
                .rounded_full()
                .bg(rgb(0x3f3f46))
                .flex()
                .items_center()
                .justify_start()
                .child(div().w(px(14.0)).h(px(14.0)).rounded_full().bg(rgb(0xd4d4d8)))
        };

        div()
            .id(id)
            .w_full()
            .min_w(px(0.0))
            .px_3()
            .py_2()
            .rounded_lg()
            .bg(rgb(0x09090b))
            .border_1()
            .border_color(if is_active {
                rgb(0x166534)
            } else {
                rgb(0x27272a)
            })
            .hover(|s| s.border_color(rgb(0x3f3f46)))
            .cursor_pointer()
            .on_click(on_click)
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .text_xs()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(rgb(0xe4e4e7))
                    .child(label.to_string()),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .whitespace_nowrap()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if is_active {
                                rgb(0x34d399)
                            } else {
                                rgb(0x71717a)
                            })
                            .child(if is_active { "Activo" } else { "Apagado" }),
                    )
                    .child(track),
            )
            .into_any_element()
    }

    fn action_button(
        &self,
        id: &'static str,
        label: &str,
        color: gpui::Rgba,
        hover_color: gpui::Rgba,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .flex_shrink_0()
            .whitespace_nowrap()
            .px_3p5()
            .py_2()
            .rounded_lg()
            .bg(color)
            .hover(move |s| s.bg(hover_color))
            .cursor_pointer()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_xs()
            .text_color(rgb(0xffffff))
            .on_click(on_click)
            .child(label.to_string())
            .into_any_element()
    }
}

impl Render for DashboardView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .overflow_hidden()
            .font_family(system_font_name())
            .text_color(rgb(0xffffff))
            .flex()
            .flex_row()
            .child(self.render_sidebar(cx))
            .child(self.render_main_panel(cx))
    }
}

fn main() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .unwrap();

    let registry: ClientRegistry = Arc::new(DashMap::new());
    let pending_approvals: PendingRegistry = Arc::new(DashMap::new());
    let auth_store = Arc::new(auth::AuthStore::load_or_init());
    let ui_dirty = Arc::new(AtomicBool::new(true));

    let rt = tokio::runtime::Runtime::new()?;
    let tokio_handle = rt.handle().clone();

    let bg_registry = registry.clone();
    let bg_pending = pending_approvals.clone();
    let bg_auth = auth_store.clone();
    let bg_dirty = ui_dirty.clone();
    std::thread::spawn(move || {
        rt.block_on(async move {
            let addr: SocketAddr = "0.0.0.0:4433".parse().unwrap();
            let server_config = configure_server().unwrap();
            let endpoint = Endpoint::server(server_config, addr).unwrap();

            while let Some(incoming) = endpoint.accept().await {
                let reg = bg_registry.clone();
                let pend = bg_pending.clone();
                let auth = bg_auth.clone();
                let dirty = bg_dirty.clone();
                tokio::spawn(async move {
                    if let Ok(conn) = incoming.await {
                        let _ = handle_client_session(conn, reg, pend, auth, dirty).await;
                    }
                });
            }
        });
    });

    gpui_platform::application().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1200.0), px(740.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Remote Bridge Server".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_, cx| {
                cx.new(|cx| {
                    DashboardView::new(
                        registry,
                        pending_approvals,
                        auth_store,
                        ui_dirty,
                        tokio_handle,
                        cx,
                    )
                })
            },
        )
        .unwrap();
    });

    Ok(())
}

async fn handle_client_session(
    conn: Connection,
    registry: ClientRegistry,
    pending_approvals: PendingRegistry,
    auth_store: Arc<auth::AuthStore>,
    ui_dirty: Arc<AtomicBool>,
) -> Result<()> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let buf = recv.read_to_end(4096).await?;
    let msg: ControlMessage = bincode::deserialize(&buf)?;

    let (client_info, provided_token) = match msg {
        ControlMessage::Register(info) => (info, None),
        ControlMessage::RegisterWithToken { info, token } => (info, token),
        _ => anyhow::bail!("Se esperaba Register como primer mensaje"),
    };

    let client_id = client_info.id;

    // Verificar autorización: token válido o UUID ya aprobado; si no, pedir aprobación en UI
    if !auth_store.is_authorized(client_id, provided_token.as_deref()) {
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

    registry.insert(
        client_id,
        ClientSession {
            info: client_info,
            conn: conn.clone(),
            socks_addr: None,
            last_socks_addr: None,
            socks_shutdown: None,
            webdav_addr,
            mounted_target: None,
            rtt_ms: conn.rtt().as_millis(),
            cam_shutdown: None,
            mic_shutdown: None,
            telemetry: None,
            port_forwards: Vec::new(),
            clipboard_sync: None,
        },
    );
    ui_dirty.store(true, Ordering::Release);

    let (session_stop_tx, mut session_stop_rx) = watch::channel(false);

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

    let reg_tel = registry.clone();
    let conn_tel = conn.clone();
    let dirty_tel = ui_dirty.clone();
    let tel_stop = session_stop_rx.clone();
    let telemetry_task = tokio::spawn(async move {
        let _ = stream_client_telemetry(conn_tel, client_id, reg_tel, dirty_tel, tel_stop).await;
    });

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
        if let Some(target) = session.mounted_target {
            tokio::task::spawn_blocking(move || {
                let _ = unmount_webdav_os(&target);
            });
        }
    }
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

fn start_port_forward(
    tokio_handle: &tokio::runtime::Handle,
    conn: Connection,
    remote_port: u16,
) -> Result<(u16, watch::Sender<bool>)> {
    let preferred: SocketAddr = ([127, 0, 0, 1], remote_port).into();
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
            let mut conn_stop = stop_rx.clone();
            tokio::spawn(async move {
                let run = async {
                    let (mut send, mut recv) = c.open_bi().await?;
                    send_stream_header(
                        &mut send,
                        &StreamRequest::SocksConnect {
                            host: "127.0.0.1".to_string(),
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

fn start_clipboard_sync(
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

async fn upload_files_over_quic(
    conn: Connection,
    paths: Vec<PathBuf>,
    status_out: Arc<Mutex<Option<String>>>,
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
            send_stream_header(
                &mut send,
                &StreamRequest::FileUpload {
                    filename: filename.clone(),
                    size,
                },
            )
            .await?;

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
                if total_files == 1 {
                    if let Ok(mut st) = status_out.lock() {
                        *st = Some(format!("Archivo enviado por QUIC: {}", detail));
                    }
                }
            }
            Err(e) => {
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

fn bind_socks5_listener(preferred_addr: Option<SocketAddr>) -> Result<(std::net::TcpListener, SocketAddr)> {
    let std_listener = match preferred_addr.and_then(|addr| std::net::TcpListener::bind(addr).ok()) {
        Some(listener) => listener,
        None => std::net::TcpListener::bind("127.0.0.1:0")?,
    };
    std_listener.set_nonblocking(true)?;
    let addr = std_listener.local_addr()?;
    Ok((std_listener, addr))
}

fn start_socks5_tunnel(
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

async fn stream_server_camera(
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
        let mut camera = match Camera::new(index.clone(), requested)
            .or_else(|_| {
                Camera::new(
                    index,
                    RequestedFormat::new::<RgbFormat>(
                        RequestedFormatType::AbsoluteHighestFrameRate,
                    ),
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

async fn stream_server_microphone(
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

fn map_gpui_special_key(key_name: &str) -> Option<SpecialKey> {
    match key_name.to_lowercase().as_str() {
        "enter" | "return" => Some(SpecialKey::Return),
        "backspace" => Some(SpecialKey::Backspace),
        "tab" => Some(SpecialKey::Tab),
        "escape" => Some(SpecialKey::Escape),
        "delete" => Some(SpecialKey::Delete),
        "space" => Some(SpecialKey::Space),
        "up" | "arrowup" => Some(SpecialKey::Up),
        "down" | "arrowdown" => Some(SpecialKey::Down),
        "left" | "arrowleft" => Some(SpecialKey::Left),
        "right" | "arrowright" => Some(SpecialKey::Right),
        "home" => Some(SpecialKey::Home),
        "end" => Some(SpecialKey::End),
        "pageup" => Some(SpecialKey::PageUp),
        "pagedown" => Some(SpecialKey::PageDown),
        _ => None,
    }
}

async fn send_stream_header(send: &mut quinn::SendStream, req: &StreamRequest) -> Result<()> {
    let encoded = bincode::serialize(req)?;
    let len = (encoded.len() as u32).to_be_bytes();
    send.write_all(&len).await?;
    send.write_all(&encoded).await?;
    Ok(())
}

fn configure_server() -> Result<ServerConfig> {
    let cert_der = protocol::SERVER_CERT_DER.to_vec();
    let key_der = include_bytes!("../certs/key.der").to_vec();
    let priv_key = rustls::pki_types::PrivatePkcs8KeyDer::from(key_der);

    let mut server_config = ServerConfig::with_single_cert(
        vec![rustls::pki_types::CertificateDer::from(cert_der)],
        priv_key.into(),
    )?;

    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_concurrent_bidi_streams(512u32.into());
    server_config.transport_config(Arc::new(transport));

    Ok(server_config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_csi_and_osc_sequences() {
        let raw = "\x1b[32mOK\x1b[0m \x1b]0;Title\x07hello\r\n";
        assert_eq!(strip_ansi_codes(raw), "OK hello\n");
    }

    #[test]
    fn terminal_buffer_bounds_scrollback() {
        let mut buf = TerminalBuffer::new();
        for i in 0..(MAX_TERMINAL_LINES + 250) {
            buf.push_chunk(TermLineKind::Stdout, &format!("line {}\n", i));
        }
        assert_eq!(buf.lines.len(), MAX_TERMINAL_LINES);
        assert!(buf.lines.back().unwrap().text.contains(&format!("{}", MAX_TERMINAL_LINES + 249)));
    }

    #[test]
    fn simd_jpeg_decodes_directly_to_bgra() {
        // Encode a solid red 8x8 RGB image as JPEG and verify BGRA output swaps R and B
        let rgb = vec![255u8, 0, 0].repeat(64);
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 95)
            .encode(&rgb, 8, 8, image::ExtendedColorType::Rgb8)
            .unwrap();
        let bgra = decode_jpeg_to_bgra(&jpeg).expect("JPEG should decode to BGRA");
        assert_eq!(bgra.dimensions(), (8, 8));
        let px = bgra.get_pixel(0, 0).0;
        // In BGRA, red (255, 0, 0) has B near 0, G near 0, R near 255, A == 255
        assert!(px[0] < 15 && px[1] < 15 && px[2] > 240 && px[3] == 255);
    }
}
