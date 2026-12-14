use crate::{
    net::{send_stream_header, stream_remote_audio_playback},
    os::system_font_name,
    state::{decode_jpeg_to_bgra, FramePacket, MAX_VIDEO_FRAME_BYTES},
};
use gpui::{
    canvas, div, img, prelude::*, px, rgb, AnyElement, App, Bounds, Context, FocusHandle,
    Focusable, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Render, RenderImage, ScrollDelta, ScrollEvent, SharedString, Window,
};
use image::{Frame, RgbaImage};
use protocol::{
    ClientInfo, DirtyTile, InputEvent, MouseBtn, RdpQuality, RemoteShortcut, SpecialKey,
    StreamRequest, VideoFrame,
};
use quinn::Connection;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::{
    mpsc::{self, Sender},
    watch, Notify,
};

pub fn apply_dirty_tiles_to_bgra(canvas: &mut RgbaImage, tiles: &[DirtyTile]) {
    let cw = canvas.width() as usize;
    let ch = canvas.height() as usize;
    let dst_raw = canvas.as_mut();

    for tile in tiles {
        let Some(tile_img) = decode_jpeg_to_bgra(&tile.jpeg_data) else {
            continue;
        };
        let tw = (tile_img.width() as usize).min(cw.saturating_sub(tile.x as usize));
        let th = (tile_img.height() as usize).min(ch.saturating_sub(tile.y as usize));
        let src_w = tile_img.width() as usize;
        let src_raw = tile_img.as_raw();
        let tx = tile.x as usize;
        let ty = tile.y as usize;

        for dy in 0..th {
            let src_off = dy * src_w * 4;
            let dst_off = ((ty + dy) * cw + tx) * 4;
            let row_bytes = tw * 4;
            if src_off + row_bytes <= src_raw.len() && dst_off + row_bytes <= dst_raw.len() {
                dst_raw[dst_off..dst_off + row_bytes]
                    .copy_from_slice(&src_raw[src_off..src_off + row_bytes]);
            }
        }
    }
}

/// Ventana dedicada para cada sesión de Escritorio Remoto
pub struct RemoteDesktopWindow {
    hostname: String,
    os: String,
    conn: Connection,
    tokio_handle: tokio::runtime::Handle,
    pending_frame: Arc<Mutex<Option<FramePacket>>>,
    displayed_frame: Option<FramePacket>,
    frame_dirty: Arc<AtomicBool>,
    live_fps: Arc<AtomicU32>,
    live_kbps: Arc<AtomicU32>,
    quality: RdpQuality,
    shutdown_tx: watch::Sender<bool>,
    audio_shutdown_tx: Option<watch::Sender<bool>>,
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
        if let Some(tx) = self.audio_shutdown_tx.take() {
            let _ = tx.send(true);
        }
    }
}

impl Focusable for RemoteDesktopWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl RemoteDesktopWindow {
    pub fn new(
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

        let stream_conn = conn.clone();
        tokio_handle.spawn(async move {
            if let Ok((mut send, mut recv)) = stream_conn.open_bi().await {
                if send_stream_header(&mut send, &StreamRequest::RemoteDesktop)
                    .await
                    .is_err()
                {
                    let _ = send.reset(0u32.into());
                    let _ = recv.stop(0u32.into());
                    return;
                }

                // Cola acotada (2 frames) para no perder deltas de tiles consecutivos sin acumular RAM
                let raw_queue: Arc<Mutex<std::collections::VecDeque<Vec<u8>>>> =
                    Arc::new(Mutex::new(std::collections::VecDeque::with_capacity(4)));
                let raw_notify = Arc::new(Notify::new());

                let rx_queue = raw_queue.clone();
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

                        if let Ok(mut q) = rx_queue.lock() {
                            if q.len() >= 4 {
                                q.pop_front();
                            }
                            q.push_back(buf);
                        }
                        rx_notify.notify_one();
                    }
                    let _ = rx_shutdown_tx.send(true);
                });

                let dec_queue = raw_queue.clone();
                let dec_notify = raw_notify.clone();
                let mut dec_shutdown = shutdown_rx.clone();
                let decode_task = tokio::spawn(async move {
                    let canvas_state: Arc<Mutex<Option<RgbaImage>>> = Arc::new(Mutex::new(None));
                    loop {
                        let maybe_buf = dec_queue.lock().ok().and_then(|mut q| q.pop_front());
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

                        let canvas_ref = canvas_state.clone();
                        let decoded =
                            tokio::task::spawn_blocking(move || -> Option<FramePacket> {
                                let frame = bincode::deserialize::<VideoFrame>(&buf).ok()?;
                                let bgra = if frame.tiles.is_empty() {
                                    let img = decode_jpeg_to_bgra(&frame.jpeg_data)?;
                                    if let Ok(mut guard) = canvas_ref.lock() {
                                        *guard = Some(img.clone());
                                    }
                                    img
                                } else {
                                    let mut guard = canvas_ref.lock().ok()?;
                                    let existing = guard.as_mut()?;
                                    if existing.width() != frame.width
                                        || existing.height() != frame.height
                                    {
                                        return None;
                                    }
                                    apply_dirty_tiles_to_bgra(existing, &frame.tiles);
                                    existing.clone()
                                };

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
                    if let Ok(mut q) = dec_queue.lock() {
                        q.clear();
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
            if let Some(tx) = view.audio_shutdown_tx.take() {
                let _ = tx.send(true);
            }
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
            conn,
            tokio_handle,
            pending_frame,
            displayed_frame: None,
            frame_dirty,
            live_fps,
            live_kbps,
            quality: RdpQuality::Auto,
            shutdown_tx,
            audio_shutdown_tx: None,
            input_tx,
            viewport_bounds,
            fill_screen,
            last_mouse_send: Instant::now(),
            feedback_text: "Listo • Dirty-Tiles SIMD + calidad adaptativa activos (F11: pantalla completa)".into(),
            focus_handle,
        }
    }

    fn toggle_remote_audio(&mut self, cx: &mut Context<Self>) {
        if let Some(tx) = self.audio_shutdown_tx.take() {
            let _ = tx.send(true);
            self.feedback_text = "Audio remoto desactivado.".into();
            cx.notify();
            return;
        }
        let (tx, rx) = watch::channel(false);
        self.audio_shutdown_tx = Some(tx);
        let conn = self.conn.clone();
        self.tokio_handle.spawn(async move {
            let _ = stream_remote_audio_playback(conn, rx).await;
        });
        self.feedback_text = "Reproduciendo audio remoto del cliente...".into();
        cx.notify();
    }

    fn cycle_quality(&mut self, cx: &mut Context<Self>) {
        self.quality = match self.quality {
            RdpQuality::Auto => RdpQuality::High,
            RdpQuality::High => RdpQuality::Balanced,
            RdpQuality::Balanced => RdpQuality::Low,
            RdpQuality::Low => RdpQuality::Auto,
        };
        let label = match self.quality {
            RdpQuality::Auto => "Adaptativa (según RTT)",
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

    fn compute_norm(&self, pos_x: Pixels, pos_y: Pixels) -> Option<(f32, f32)> {
        let b = self.viewport_bounds.lock().ok()?;
        if b.size.width <= px(0.0) || b.size.height <= px(0.0) {
            return None;
        }
        let frame_dims = self.displayed_frame.as_ref().map(|f| (f.width, f.height));
        let fill = self.fill_screen.lock().map(|g| *g).unwrap_or(false);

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
            let mx: f32 = (pos_x - b.origin.x).into();
            let my: f32 = (pos_y - b.origin.y).into();
            (
                ((mx - off_x) / disp_w).clamp(0.0, 1.0),
                ((my - off_y) / disp_h).clamp(0.0, 1.0),
            )
        } else {
            (
                ((pos_x - b.origin.x) / b.size.width).clamp(0.0, 1.0),
                ((pos_y - b.origin.y) / b.size.height).clamp(0.0, 1.0),
            )
        };
        Some((x_norm, y_norm))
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
        let audio_on = self.audio_shutdown_tx.is_some();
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
            RdpQuality::Auto => "Calidad: Auto",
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
                                "rdp-audio-toggle",
                                if audio_on { "Audio: ON" } else { "Audio: OFF" },
                                if audio_on { rgb(0x16a34a) } else { rgb(0x27272a) },
                                cx.listener(|view, _, _, cx| {
                                    view.toggle_remote_audio(cx);
                                }),
                            ))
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
                                if is_fill { "Llenar" } else { "Ajustar" },
                                rgb(0x0284c7),
                                cx.listener(|view, _, _, cx| {
                                    if let Ok(mut fill) = view.fill_screen.lock() {
                                        *fill = !*fill;
                                        view.feedback_text = if *fill {
                                            "Modo Llenar Pantalla activado".into()
                                        } else {
                                            "Modo Ajustar Todo activado".into()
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
                        if let Some((x_norm, y_norm)) =
                            view.compute_norm(ev.position.x, ev.position.y)
                        {
                            view.last_mouse_send = Instant::now();
                            let _ = view
                                .input_tx
                                .try_send(InputEvent::MouseMove { x_norm, y_norm });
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
                        cx.listener(|view, ev: &MouseDownEvent, window, cx| {
                            window.focus(&view.focus_handle, cx);
                            if let Some((x_norm, y_norm)) =
                                view.compute_norm(ev.position.x, ev.position.y)
                            {
                                let _ = view
                                    .input_tx
                                    .try_send(InputEvent::MouseMove { x_norm, y_norm });
                            }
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
                        cx.listener(|view, ev: &MouseDownEvent, _, _| {
                            if let Some((x_norm, y_norm)) =
                                view.compute_norm(ev.position.x, ev.position.y)
                            {
                                let _ = view
                                    .input_tx
                                    .try_send(InputEvent::MouseMove { x_norm, y_norm });
                            }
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
                        cx.listener(|view, ev: &MouseDownEvent, _, _| {
                            if let Some((x_norm, y_norm)) =
                                view.compute_norm(ev.position.x, ev.position.y)
                            {
                                let _ = view
                                    .input_tx
                                    .try_send(InputEvent::MouseMove { x_norm, y_norm });
                            }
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

pub fn map_gpui_special_key(key_name: &str) -> Option<SpecialKey> {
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
