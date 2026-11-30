#![windows_subsystem = "windows"]

use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use dashmap::DashMap;
use gpui::{
    canvas, div, img, prelude::*, px, rgb, size, AnyElement, App, Bounds, ClipboardItem, Context,
    FocusHandle, Focusable, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Render, RenderImage, SharedString, Window, WindowBounds, WindowOptions,
};
use image::{Frame, RgbaImage};
use nokhwa::{
    pixel_format::RgbFormat,
    utils::{CameraIndex, RequestedFormat, RequestedFormatType},
    Camera,
};
use protocol::{
    AudioPacket, CameraPacket, ClientInfo, ControlMessage, InputEvent, MouseBtn, RemoteShortcut,
    SpecialKey, StreamRequest, VideoFrame,
};
use quinn::{Connection, Endpoint, ServerConfig};
use std::{
    net::SocketAddr,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc::{UnboundedReceiver, UnboundedSender},
};
use uuid::Uuid;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Clone)]
pub struct ClientSession {
    pub info: ClientInfo,
    pub conn: Connection,
    pub socks_addr: SocketAddr,
    pub webdav_addr: SocketAddr,
    pub mounted_target: Option<String>,
    pub rtt_ms: u128,
    pub cam_active: bool,
    pub mic_active: bool,
}

#[derive(Clone)]
pub struct FramePacket {
    pub width: u32,
    pub height: u32,
    pub image: Arc<RenderImage>,
}

pub enum UiCommand {
    StartVirtualCamera(Uuid),
    StartVirtualMic(Uuid),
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

/// Ventana dedicada para cada sesión de Escritorio Remoto con reescalado nítido
struct RemoteDesktopWindow {
    hostname: String,
    os: String,
    current_frame: Arc<Mutex<Option<FramePacket>>>,
    input_tx: UnboundedSender<InputEvent>,
    viewport_bounds: Arc<Mutex<Bounds<Pixels>>>,
    scale_factor: Arc<Mutex<f32>>,
    fill_screen: Arc<Mutex<bool>>,
    feedback_text: SharedString,
    focus_handle: FocusHandle,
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
        let frame_slot: Arc<Mutex<Option<FramePacket>>> = Arc::new(Mutex::new(None));
        let frame_writer = frame_slot.clone();

        let viewport_bounds = Arc::new(Mutex::new(Bounds::default()));
        let scale_factor = Arc::new(Mutex::new(window.scale_factor()));
        let fill_screen = Arc::new(Mutex::new(false));

        let vp_for_rx = viewport_bounds.clone();
        let sf_for_rx = scale_factor.clone();
        let fill_for_rx = fill_screen.clone();

        let (input_tx, mut input_rx): (UnboundedSender<InputEvent>, UnboundedReceiver<InputEvent>) =
            tokio::sync::mpsc::unbounded_channel();

        tokio_handle.spawn(async move {
            if let Ok((mut send, mut recv)) = conn.open_bi().await {
                if send_stream_header(&mut send, &StreamRequest::RemoteDesktop)
                    .await
                    .is_err()
                {
                    return;
                }

                let rx_task = tokio::spawn(async move {
                    loop {
                        let mut len_buf = [0u8; 4];
                        if recv.read_exact(&mut len_buf).await.is_err() {
                            break;
                        }
                        let len = u32::from_be_bytes(len_buf) as usize;
                        let mut buf = vec![0u8; len];
                        if recv.read_exact(&mut buf).await.is_err() {
                            break;
                        }

                        if let Ok(frame) = bincode::deserialize::<VideoFrame>(&buf) {
                            if let Ok(dyn_img) = image::load_from_memory_with_format(
                                &frame.jpeg_data,
                                image::ImageFormat::Jpeg,
                            ) {
                                let (target_w, target_h) = {
                                    let b = vp_for_rx.lock().map(|g| *g).unwrap_or_default();
                                    let sf = sf_for_rx.lock().map(|g| *g).unwrap_or(1.0);
                                    let fill = fill_for_rx.lock().map(|g| *g).unwrap_or(false);

                                    let vp_w = f32::from(b.size.width) * sf;
                                    let vp_h = f32::from(b.size.height) * sf;

                                    if vp_w > 10.0 && vp_h > 10.0 {
                                        let fw = frame.width as f32;
                                        let fh = frame.height as f32;
                                        let ratio = if fill {
                                            (vp_w / fw).max(vp_h / fh)
                                        } else {
                                            (vp_w / fw).min(vp_h / fh)
                                        };
                                        (
                                            (fw * ratio).round().max(1.0) as u32,
                                            (fh * ratio).round().max(1.0) as u32,
                                        )
                                    } else {
                                        (frame.width, frame.height)
                                    }
                                };

                                let processed =
                                    if target_w != frame.width || target_h != frame.height {
                                        dyn_img.resize_exact(
                                            target_w,
                                            target_h,
                                            image::imageops::FilterType::CatmullRom,
                                        )
                                    } else {
                                        dyn_img
                                    };

                                let mut rgba: RgbaImage = processed.to_rgba8();
                                for pixel in rgba.pixels_mut() {
                                    pixel.0.swap(0, 2);
                                }
                                let render_img = Arc::new(RenderImage::new(vec![Frame::new(rgba)]));
                                if let Ok(mut guard) = frame_writer.lock() {
                                    *guard = Some(FramePacket {
                                        width: frame.width,
                                        height: frame.height,
                                        image: render_img,
                                    });
                                }
                            }
                        }
                    }
                });

                let tx_task = tokio::spawn(async move {
                    while let Some(ev) = input_rx.recv().await {
                        if let Ok(encoded) = bincode::serialize(&ev) {
                            let len = (encoded.len() as u32).to_be_bytes();
                            if send.write_all(&len).await.is_err()
                                || send.write_all(&encoded).await.is_err()
                            {
                                break;
                            }
                        }
                    }
                });

                let _ = tokio::join!(rx_task, tx_task);
            }
        });

        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(33))
                .await;
            let _ = this.update(cx, |_, cx| {
                cx.notify();
            });
        })
        .detach();

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        Self {
            hostname: info.hostname,
            os: info.os,
            current_frame: frame_slot,
            input_tx,
            viewport_bounds,
            scale_factor,
            fill_screen,
            feedback_text: "Listo • Reescalado nítido activo".into(),
            focus_handle,
        }
    }

    fn send_shortcut(&mut self, label: &str, sc: RemoteShortcut, cx: &mut Context<Self>) {
        let _ = self.input_tx.send(InputEvent::Shortcut(sc));
        self.feedback_text = format!("Atajo enviado: {}", label).into();
        cx.notify();
    }

    fn paste_server_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard() {
            if let Some(text) = item.text() {
                if !text.is_empty() {
                    let chars_count = text.chars().count();
                    let _ = self.input_tx.send(InputEvent::PasteText { text });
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
        if let Ok(mut sf) = self.scale_factor.lock() {
            *sf = window.scale_factor();
        }

        let is_fill = self.fill_screen.lock().map(|g| *g).unwrap_or(false);
        let frame_pkt = self.current_frame.lock().ok().and_then(|g| g.clone());
        let resolution_label = match &frame_pkt {
            Some(f) => format!("Origen: {}x{}", f.width, f.height),
            None => "Conectando...".to_string(),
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
                    .py_2p5()
                    .bg(rgb(0x18181b))
                    .border_b_1()
                    .border_color(rgb(0x27272a))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().w(px(8.0)).h(px(8.0)).rounded_full().bg(rgb(0x22c55e)))
                            .child(
                                div()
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
                            .items_center()
                            .gap_1p5()
                            .child(self.toolbar_btn(
                                "rdp-fit-toggle",
                                if is_fill {
                                    "Modo: Llenar Pantalla"
                                } else {
                                    "Modo: Ajustar Todo"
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
                        if let Ok(b) = view.viewport_bounds.lock() {
                            if b.size.width > px(0.0) && b.size.height > px(0.0) {
                                let frame_opt =
                                    view.current_frame.lock().ok().and_then(|g| g.clone());
                                let fill = view.fill_screen.lock().map(|g| *g).unwrap_or(false);

                                let (x_norm, y_norm) = if let Some(ref fp) = frame_opt {
                                    let vp_w: f32 = b.size.width.into();
                                    let vp_h: f32 = b.size.height.into();
                                    let fw = fp.width as f32;
                                    let fh = fp.height as f32;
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
                                let _ =
                                    view.input_tx.send(InputEvent::MouseMove { x_norm, y_norm });
                            }
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|view, _ev: &MouseDownEvent, window, cx| {
                            window.focus(&view.focus_handle, cx);
                            let _ = view.input_tx.send(InputEvent::MouseDown {
                                button: MouseBtn::Left,
                            });
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|view, _ev: &MouseUpEvent, _, _| {
                            let _ = view.input_tx.send(InputEvent::MouseUp {
                                button: MouseBtn::Left,
                            });
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|view, _ev: &MouseDownEvent, _, _| {
                            let _ = view.input_tx.send(InputEvent::MouseDown {
                                button: MouseBtn::Right,
                            });
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Right,
                        cx.listener(|view, _ev: &MouseUpEvent, _, _| {
                            let _ = view.input_tx.send(InputEvent::MouseUp {
                                button: MouseBtn::Right,
                            });
                        }),
                    )
                    .on_key_down(cx.listener(|view, ev: &KeyDownEvent, _, _| {
                        let mods = ev.keystroke.modifiers;
                        let has_combo_mod = mods.control || mods.alt || mods.platform;

                        if has_combo_mod {
                            if let Some(ch) = ev.keystroke.key.chars().next() {
                                if ev.keystroke.key.len() == 1 {
                                    let _ = view.input_tx.send(InputEvent::KeyCombo {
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
                                .send(InputEvent::SpecialKeyPress { key: special });
                            return;
                        }

                        if let Some(ref key_char) = ev.keystroke.key_char {
                            if let Some(ch) = key_char.chars().next() {
                                if !ch.is_control() {
                                    let _ =
                                        view.input_tx.send(InputEvent::KeyPress { key_char: ch });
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
                    .child(self.feedback_text.clone()),
            )
    }
}

/// Ventana principal de administración de clientes
struct DashboardView {
    registry: ClientRegistry,
    selected_client: Option<Uuid>,
    cmd_tx: UnboundedSender<UiCommand>,
    tokio_handle: tokio::runtime::Handle,
    copied_tag: Option<&'static str>,
    status_banner: SharedString,
    async_status: Arc<Mutex<Option<String>>>,
}

impl DashboardView {
    fn new(
        registry: ClientRegistry,
        cmd_tx: UnboundedSender<UiCommand>,
        tokio_handle: tokio::runtime::Handle,
        cx: &mut Context<Self>,
    ) -> Self {
        let async_status: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let status_reader = async_status.clone();

        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            let _ = this.update(cx, |view, cx| {
                if let Ok(mut guard) = status_reader.lock() {
                    if let Some(msg) = guard.take() {
                        view.status_banner = msg.into();
                    }
                }
                cx.notify();
            });
        })
        .detach();

        Self {
            registry,
            selected_client: None,
            cmd_tx,
            tokio_handle,
            copied_tag: None,
            status_banner: "Servidor QUIC activo en 0.0.0.0:4433".into(),
            async_status,
        }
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
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| RemoteDesktopWindow::new(info, conn, handle, window, cx)),
            );

            self.status_banner =
                format!("Ventana de escritorio remoto abierta para {}", title_name).into();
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

        div()
            .w(px(310.0))
            .h_full()
            .bg(rgb(0x121215))
            .border_r_1()
            .border_color(rgb(0x27272a))
            .flex()
            .flex_col()
            .p_4()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pb_2()
                    .border_b_1()
                    .border_color(rgb(0x27272a))
                    .child(
                        div()
                            .text_base()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0xf4f4f5))
                            .child("Equipos Conectados"),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(rgb(0x1e293b))
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0x38bdf8))
                            .child(format!("{}", clients.len())),
                    ),
            )
            .children(clients.into_iter().map(|client| {
                let id = client.info.id;
                let is_selected = self.selected_client == Some(id);
                let border_col = if is_selected {
                    rgb(0x3b82f6)
                } else {
                    rgb(0x27272a)
                };
                let card_bg = if is_selected {
                    rgb(0x1e293b)
                } else {
                    rgb(0x18181b)
                };

                let (dot_color, quality_label) = if client.rtt_ms < 60 {
                    (rgb(0x22c55e), "Óptima")
                } else if client.rtt_ms < 150 {
                    (rgb(0xeab308), "Media")
                } else {
                    (rgb(0xef4444), "Alta latencia")
                };

                div()
                    .id(SharedString::from(id.to_string()))
                    .p_3()
                    .rounded_lg()
                    .bg(card_bg)
                    .border_1()
                    .border_color(border_col)
                    .hover(|s| s.border_color(rgb(0x60a5fa)))
                    .cursor_pointer()
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.selected_client = Some(id);
                        cx.notify();
                    }))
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
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().w(px(8.0)).h(px(8.0)).rounded_full().bg(dot_color))
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::BOLD)
                                            .text_sm()
                                            .text_color(rgb(0xffffff))
                                            .child(client.info.hostname.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .px_2()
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
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .text_color(rgb(0xa1a1aa))
                            .child(format!("ID: {}...", &id.to_string()[..8]))
                            .child(format!("{} ({} ms)", quality_label, client.rtt_ms)),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_1p5()
                            .pt_1()
                            .child(self.mini_badge("SOCKS5", true))
                            .child(self.mini_badge("WebDAV", client.mounted_target.is_some()))
                            .child(self.mini_badge("CAM", client.cam_active))
                            .child(self.mini_badge("MIC", client.mic_active)),
                    )
            }))
    }

    fn mini_badge(&self, label: &str, active: bool) -> impl IntoElement {
        let (bg, fg) = if active {
            (rgb(0x064e3b), rgb(0x34d399))
        } else {
            (rgb(0x27272a), rgb(0x71717a))
        };

        div()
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

                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .gap_5()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .child(client.info.hostname.clone()),
                            )
                            .child(
                                div().text_xs().text_color(rgb(0xa1a1aa)).child(format!(
                                    "UUID: {} • Plataforma: {}",
                                    id, client.info.os
                                )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_4()
                            .child(self.socks_card(
                                "Proxy SOCKS5 (VPN / Zscaler)",
                                format!("socks5h://{}", client.socks_addr),
                                cx,
                            ))
                            .child(self.webdav_card(
                                id,
                                format!("http://{}", client.webdav_addr),
                                client.mounted_target.clone(),
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .p_4()
                            .rounded_lg()
                            .bg(rgb(0x18181b))
                            .border_1()
                            .border_color(rgb(0x27272a))
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xe4e4e7))
                                    .child("Sesión Remota y Periféricos Virtuales"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap_3()
                                    .child(self.action_button(
                                        "btn-open-rdp-win",
                                        "Abrir Ventana de Escritorio Remoto",
                                        rgb(0x16a34a),
                                        cx.listener(move |view, _, _, cx| {
                                            view.open_rdp_window(id, cx);
                                        }),
                                    ))
                                    .child(self.action_button(
                                        "btn-cam",
                                        if client.cam_active {
                                            "Cámara Activa"
                                        } else {
                                            "Enviar Cámara del Servidor"
                                        },
                                        rgb(0x2563eb),
                                        cx.listener(move |view, _, _, cx| {
                                            if let Some(mut entry) = view.registry.get_mut(&id) {
                                                entry.cam_active = true;
                                            }
                                            let _ =
                                                view.cmd_tx.send(UiCommand::StartVirtualCamera(id));
                                            view.status_banner =
                                                "Transmitiendo webcam del servidor al cliente..."
                                                    .into();
                                            cx.notify();
                                        }),
                                    ))
                                    .child(self.action_button(
                                        "btn-mic",
                                        if client.mic_active {
                                            "Micrófono Activo"
                                        } else {
                                            "Enviar Micrófono del Servidor"
                                        },
                                        rgb(0x9333ea),
                                        cx.listener(move |view, _, _, cx| {
                                            if let Some(mut entry) = view.registry.get_mut(&id) {
                                                entry.mic_active = true;
                                            }
                                            let _ =
                                                view.cmd_tx.send(UiCommand::StartVirtualMic(id));
                                            view.status_banner =
                                                "Transmitiendo micrófono del servidor al cliente..."
                                                    .into();
                                            cx.notify();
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
                .text_color(rgb(0x71717a))
                .child("Selecciona una tarjeta de cliente a la izquierda para comenzar."),
        };

        div()
            .flex_1()
            .h_full()
            .bg(rgb(0x09090b))
            .p_5()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().flex_1().overflow_hidden().child(body))
            .child(
                div()
                    .pt_2()
                    .border_t_1()
                    .border_color(rgb(0x27272a))
                    .text_xs()
                    .text_color(rgb(0xa1a1aa))
                    .child(self.status_banner.clone()),
            )
    }

    fn socks_card(&self, title: &str, value: String, cx: &mut Context<Self>) -> impl IntoElement {
        let is_copied = self.copied_tag == Some("socks");
        let btn_label = if is_copied { "¡Copiado!" } else { "Copiar" };
        let btn_bg = if is_copied {
            rgb(0x16a34a)
        } else {
            rgb(0x27272a)
        };
        let val_for_click = value.clone();

        div()
            .flex_1()
            .p_3()
            .rounded_lg()
            .bg(rgb(0x18181b))
            .border_1()
            .border_color(rgb(0x27272a))
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(0xa1a1aa))
                    .child(title.to_string()),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(0x09090b))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0x38bdf8))
                            .child(value),
                    )
                    .child(
                        div()
                            .id("copy-socks")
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
                    ),
            )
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
            .flex_1()
            .p_3()
            .rounded_lg()
            .bg(rgb(0x18181b))
            .border_1()
            .border_color(rgb(0x27272a))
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
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0xa1a1aa))
                            .child("Unidad de Archivos (IDE)"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if is_mounted {
                                rgb(0x34d399)
                            } else {
                                rgb(0x71717a)
                            })
                            .child(match &mounted_target {
                                Some(t) => format!("Activa en {}", t),
                                None => "Sin montar".to_string(),
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(0x09090b))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0x38bdf8))
                            .child(value),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("mount-webdav")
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

    fn action_button(
        &self,
        id: &'static str,
        label: &str,
        color: gpui::Rgba,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .px_3p5()
            .py_2()
            .rounded_md()
            .bg(color)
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
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<UiCommand>();

    let rt = tokio::runtime::Runtime::new()?;
    let tokio_handle = rt.handle().clone();

    let bg_registry = registry.clone();
    std::thread::spawn(move || {
        rt.block_on(async move {
            let addr: SocketAddr = "0.0.0.0:4433".parse().unwrap();
            let server_config = configure_server().unwrap();
            let endpoint = Endpoint::server(server_config, addr).unwrap();

            let cmd_registry = bg_registry.clone();
            tokio::spawn(async move {
                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        UiCommand::StartVirtualCamera(id) => {
                            if let Some(session) = cmd_registry.get(&id) {
                                let conn = session.conn.clone();
                                tokio::spawn(async move {
                                    let _ = stream_server_camera(conn).await;
                                });
                            }
                        }
                        UiCommand::StartVirtualMic(id) => {
                            if let Some(session) = cmd_registry.get(&id) {
                                let conn = session.conn.clone();
                                tokio::spawn(async move {
                                    let _ = stream_server_microphone(conn).await;
                                });
                            }
                        }
                    }
                }
            });

            while let Some(incoming) = endpoint.accept().await {
                let reg = bg_registry.clone();
                tokio::spawn(async move {
                    if let Ok(conn) = incoming.await {
                        let _ = handle_client_session(conn, reg).await;
                    }
                });
            }
        });
    });

    gpui_platform::application().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1060.0), px(520.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(|cx| DashboardView::new(registry, cmd_tx, tokio_handle, cx)),
        )
        .unwrap();
    });

    Ok(())
}

async fn handle_client_session(conn: Connection, registry: ClientRegistry) -> Result<()> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let buf = recv.read_to_end(4096).await?;
    let msg: ControlMessage = bincode::deserialize(&buf)?;

    let client_info = match msg {
        ControlMessage::Register(info) => info,
        _ => anyhow::bail!("Se esperaba Register como primer mensaje"),
    };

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
        ClientSession {
            info: client_info,
            conn: conn.clone(),
            socks_addr,
            webdav_addr,
            mounted_target: None,
            rtt_ms: conn.rtt().as_millis(),
            cam_active: false,
            mic_active: false,
        },
    );

    let reg_rtt = registry.clone();
    let conn_rtt = conn.clone();
    let rtt_task = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if let Some(mut entry) = reg_rtt.get_mut(&client_id) {
                entry.rtt_ms = conn_rtt.rtt().as_millis();
            } else {
                break;
            }
        }
    });

    let conn_socks = conn.clone();
    let socks_task = tokio::spawn(async move {
        while let Ok((socket, _)) = socks_listener.accept().await {
            let c = conn_socks.clone();
            tokio::spawn(async move {
                let _ = handle_socks5_client(socket, c).await;
            });
        }
    });

    let conn_dav = conn.clone();
    let dav_task = tokio::spawn(async move {
        while let Ok((mut socket, _)) = webdav_listener.accept().await {
            let c = conn_dav.clone();
            tokio::spawn(async move {
                if let Ok((mut send, recv)) = c.open_bi().await {
                    if send_stream_header(&mut send, &StreamRequest::FileSystem)
                        .await
                        .is_ok()
                    {
                        let mut quic_stream = tokio::io::join(recv, send);
                        let _ = tokio::io::copy_bidirectional(&mut socket, &mut quic_stream).await;
                    }
                }
            });
        }
    });

    let _ = conn.closed().await;
    rtt_task.abort();
    socks_task.abort();
    dav_task.abort();

    if let Some((_, session)) = registry.remove(&client_id) {
        if let Some(target) = session.mounted_target {
            tokio::task::spawn_blocking(move || {
                let _ = unmount_webdav_os(&target);
            });
        }
    }

    Ok(())
}

async fn handle_socks5_client(mut socket: TcpStream, conn: Connection) -> Result<()> {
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

    Ok(())
}

async fn stream_server_camera(conn: Connection) -> Result<()> {
    let mut send = conn.open_uni().await?;
    send_stream_header(&mut send, &StreamRequest::VirtualCamera).await?;

    let (tx, mut rx) = tokio::sync::mpsc::channel::<CameraPacket>(2);

    std::thread::spawn(move || {
        let index = CameraIndex::Index(0);
        let requested =
            RequestedFormat::new::<RgbFormat>(RequestedFormatType::AbsoluteHighestResolution);
        let mut camera = match Camera::new(index, requested) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("No se pudo abrir cámara en servidor: {}", e);
                return;
            }
        };

        if camera.open_stream().is_err() {
            return;
        }

        loop {
            if let Ok(frame) = camera.frame() {
                if let Ok(decoded) = frame.decode_image::<RgbFormat>() {
                    let resized = image::imageops::resize(
                        &decoded,
                        640,
                        480,
                        image::imageops::FilterType::Triangle,
                    );
                    let pkt = CameraPacket {
                        width: 640,
                        height: 480,
                        rgb_data: resized.into_raw(),
                    };
                    let _ = tx.try_send(pkt);
                }
            }
            std::thread::sleep(Duration::from_millis(33));
        }
    });

    while let Some(pkt) = rx.recv().await {
        let encoded = bincode::serialize(&pkt)?;
        let len = (encoded.len() as u32).to_be_bytes();
        if send.write_all(&len).await.is_err() || send.write_all(&encoded).await.is_err() {
            break;
        }
    }
    Ok(())
}

async fn stream_server_microphone(conn: Connection) -> Result<()> {
    let mut send = conn.open_uni().await?;
    send_stream_header(&mut send, &StreamRequest::VirtualMicrophone).await?;

    let (tx, mut rx) = tokio::sync::mpsc::channel::<AudioPacket>(10);

    std::thread::spawn(move || {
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

        let stream = device
            .build_input_stream(
                &config,
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    let _ = tx.try_send(AudioPacket {
                        sample_rate: 48000,
                        samples: data.to_vec(),
                    });
                },
                |err| eprintln!("Error micrófono servidor: {}", err),
                None,
            )
            .unwrap();

        stream.play().unwrap();
        std::thread::park();
    });

    while let Some(pkt) = rx.recv().await {
        let encoded = bincode::serialize(&pkt)?;
        let len = (encoded.len() as u32).to_be_bytes();
        if send.write_all(&len).await.is_err() || send.write_all(&encoded).await.is_err() {
            break;
        }
    }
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
    server_config.transport_config(Arc::new(transport));

    Ok(server_config)
}
