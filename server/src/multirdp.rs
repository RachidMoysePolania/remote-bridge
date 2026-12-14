use crate::{
    net::send_stream_header,
    os::system_font_name,
    rdp::{apply_dirty_tiles_to_bgra, map_gpui_special_key, RemoteDesktopWindow},
    state::{decode_jpeg_to_bgra, ActivityLevel, ActivityLog, ClientRegistry, FramePacket, MAX_VIDEO_FRAME_BYTES},
};
use gpui::{
    canvas, div, img, prelude::*, px, rgb, size, AnyElement, App, Bounds, Context, FocusHandle,
    Focusable, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Render, RenderImage, ScrollDelta, ScrollEvent, SharedString,
    TitlebarOptions, Window, WindowBounds, WindowOptions,
};
use image::{Frame, RgbaImage};
use protocol::{ClientInfo, InputEvent, MouseBtn, RdpQuality, StreamRequest, VideoFrame};
use quinn::Connection;
use std::{
    collections::VecDeque,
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
use uuid::Uuid;

const MAX_WALL_TILES: usize = 6;

struct RdpTileSession {
    info: ClientInfo,
    conn: Connection,
    pending_frame: Arc<Mutex<Option<FramePacket>>>,
    displayed_frame: Option<FramePacket>,
    live_fps: Arc<AtomicU32>,
    live_kbps: Arc<AtomicU32>,
    shutdown_tx: watch::Sender<bool>,
    input_tx: Sender<InputEvent>,
    viewport_bounds: Arc<Mutex<Bounds<Pixels>>>,
    last_mouse_send: Instant,
}

impl RdpTileSession {
    fn spawn(
        info: ClientInfo,
        conn: Connection,
        tokio_handle: &tokio::runtime::Handle,
        wall_dirty: Arc<AtomicBool>,
        initial_quality: RdpQuality,
    ) -> Self {
        let pending_frame: Arc<Mutex<Option<FramePacket>>> = Arc::new(Mutex::new(None));
        let frame_writer = pending_frame.clone();
        let live_fps = Arc::new(AtomicU32::new(0));
        let live_kbps = Arc::new(AtomicU32::new(0));
        let rx_fps = live_fps.clone();
        let rx_kbps = live_kbps.clone();
        let stats_dirty = wall_dirty.clone();

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task_shutdown_tx = shutdown_tx.clone();
        let (input_tx, mut input_rx) = mpsc::channel::<InputEvent>(128);
        let _ = input_tx.try_send(InputEvent::SetQuality(initial_quality));

        let stream_conn = conn.clone();
        tokio_handle.spawn(async move {
            let Ok((mut send, mut recv)) = stream_conn.open_bi().await else {
                return;
            };
            if send_stream_header(&mut send, &StreamRequest::RemoteDesktop)
                .await
                .is_err()
            {
                let _ = send.reset(0u32.into());
                let _ = recv.stop(0u32.into());
                return;
            }

            let raw_queue: Arc<Mutex<VecDeque<Vec<u8>>>> =
                Arc::new(Mutex::new(VecDeque::with_capacity(4)));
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
                        _ = rx_shutdown.changed() => break,
                    };
                    if read_len.is_err() {
                        break;
                    }
                    let len = u32::from_be_bytes(len_buf) as usize;
                    if len == 0 || len > MAX_VIDEO_FRAME_BYTES {
                        break;
                    }
                    let mut buf = vec![0u8; len];
                    let read_body = tokio::select! {
                        res = recv.read_exact(&mut buf) => res,
                        _ = rx_shutdown.changed() => break,
                    };
                    if read_body.is_err() {
                        break;
                    }
                    frames_in_sec = frames_in_sec.saturating_add(1);
                    bytes_in_sec = bytes_in_sec.saturating_add(len as u64);

                    if let Ok(mut q) = rx_queue.lock() {
                        if q.len() >= 2 {
                            q.pop_front();
                        }
                        q.push_back(buf);
                    }
                    rx_notify.notify_one();
                }
                let _ = recv.stop(0u32.into());
                let _ = rx_shutdown_tx.send(true);
            });

            let dec_queue = raw_queue;
            let dec_notify = raw_notify;
            let mut dec_shutdown = shutdown_rx.clone();
            let canvas_state: Arc<Mutex<Option<RgbaImage>>> = Arc::new(Mutex::new(None));
            let decode_task = tokio::spawn(async move {
                loop {
                    let next_buf = {
                        let mut q = match dec_queue.lock() {
                            Ok(g) => g,
                            Err(_) => break,
                        };
                        q.pop_front()
                    };
                    let buf = match next_buf {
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
                    let decoded = tokio::task::spawn_blocking(move || -> Option<FramePacket> {
                        let frame = bincode::deserialize::<VideoFrame>(&buf).ok()?;
                        let bgra = if frame.tiles.is_empty() {
                            let decoded_img = decode_jpeg_to_bgra(&frame.jpeg_data)?;
                            if let Ok(mut guard) = canvas_ref.lock() {
                                *guard = Some(decoded_img.clone());
                            }
                            decoded_img
                        } else {
                            let mut guard = canvas_ref.lock().ok()?;
                            let existing = guard.as_mut()?;
                            if existing.width() != frame.width || existing.height() != frame.height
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
                        wall_dirty.store(true, Ordering::Release);
                    }
                }
            });

            let mut tx_shutdown = shutdown_rx;
            let tx_shutdown_tx = task_shutdown_tx;
            let tx_task = tokio::spawn(async move {
                loop {
                    let ev = tokio::select! {
                        ev = input_rx.recv() => match ev {
                            Some(e) => e,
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
        });

        Self {
            info,
            conn,
            pending_frame,
            displayed_frame: None,
            live_fps,
            live_kbps,
            shutdown_tx,
            input_tx,
            viewport_bounds: Arc::new(Mutex::new(Bounds::default())),
            last_mouse_send: Instant::now(),
        }
    }

    fn compute_norm(&self, pos_x: f32, pos_y: f32) -> Option<(f32, f32)> {
        let bounds = self.viewport_bounds.lock().ok().map(|g| *g)?;
        let bw: f32 = bounds.size.width.into();
        let bh: f32 = bounds.size.height.into();
        let ox: f32 = bounds.origin.x.into();
        let oy: f32 = bounds.origin.y.into();
        if bw <= 1.0 || bh <= 1.0 {
            return None;
        }

        let (fw, fh) = self
            .displayed_frame
            .as_ref()
            .map(|f| (f.width as f32, f.height as f32))
            .unwrap_or((16.0, 9.0));
        let frame_aspect = (fw / fh.max(1.0)).max(0.1);
        let box_aspect = bw / bh;

        let (rw, rh, rx, ry) = if box_aspect > frame_aspect {
            let h = bh;
            let w = h * frame_aspect;
            (w, h, ox + (bw - w) * 0.5, oy)
        } else {
            let w = bw;
            let h = w / frame_aspect;
            (w, h, ox, oy + (bh - h) * 0.5)
        };

        let nx = ((pos_x - rx) / rw.max(1.0)).clamp(0.0, 1.0);
        let ny = ((pos_y - ry) / rh.max(1.0)).clamp(0.0, 1.0);
        Some((nx, ny))
    }
}

impl Drop for RdpTileSession {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// Ventana Multi-Control: muestra y permite controlar 2, 3, 4 o más equipos en simultáneo (cuadrícula interactiva)
pub struct MultiRemoteDesktopWindow {
    registry: ClientRegistry,
    tokio_handle: tokio::runtime::Handle,
    activity: ActivityLog,
    tiles: Vec<RdpTileSession>,
    focused_client: Option<Uuid>,
    wall_dirty: Arc<AtomicBool>,
    quality: RdpQuality,
    focus_handle: FocusHandle,
}

impl Drop for MultiRemoteDesktopWindow {
    fn drop(&mut self) {
        for tile in &self.tiles {
            let _ = tile.shutdown_tx.send(true);
        }
    }
}

impl Focusable for MultiRemoteDesktopWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MultiRemoteDesktopWindow {
    pub fn new(
        registry: ClientRegistry,
        tokio_handle: tokio::runtime::Handle,
        activity: ActivityLog,
        initial_ids: Vec<Uuid>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let wall_dirty = Arc::new(AtomicBool::new(true));
        let quality = if initial_ids.len() >= 2 {
            RdpQuality::Balanced
        } else {
            RdpQuality::Auto
        };

        let mut tiles = Vec::new();
        for id in initial_ids.into_iter().take(MAX_WALL_TILES) {
            if let Some(entry) = registry.get(&id) {
                tiles.push(RdpTileSession::spawn(
                    entry.info.clone(),
                    entry.conn.clone(),
                    &tokio_handle,
                    wall_dirty.clone(),
                    quality,
                ));
            }
        }
        let focused_client = tiles.first().map(|t| t.info.id);

        let dirty_reader = wall_dirty.clone();
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(20))
                .await;
            if dirty_reader.swap(false, Ordering::AcqRel) {
                let alive = this.update(cx, |_view, cx| {
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        cx.on_release(|view: &mut Self, _cx: &mut App| {
            for tile in &view.tiles {
                let _ = tile.shutdown_tx.send(true);
            }
        })
        .detach();

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        Self {
            registry,
            tokio_handle,
            activity,
            tiles,
            focused_client,
            wall_dirty,
            quality,
            focus_handle,
        }
    }

    fn add_client(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if self.tiles.iter().any(|t| t.info.id == id) || self.tiles.len() >= MAX_WALL_TILES {
            return;
        }
        if let Some(entry) = self.registry.get(&id) {
            let tile = RdpTileSession::spawn(
                entry.info.clone(),
                entry.conn.clone(),
                &self.tokio_handle,
                self.wall_dirty.clone(),
                self.quality,
            );
            self.tiles.push(tile);
            if self.focused_client.is_none() {
                self.focused_client = Some(id);
            }
            cx.notify();
        }
    }

    fn add_all_up_to_four(&mut self, cx: &mut Context<Self>) {
        let mut ids: Vec<(String, Uuid)> = self
            .registry
            .iter()
            .map(|e| (e.info.hostname.clone(), *e.key()))
            .collect();
        ids.sort_by(|a, b| a.0.cmp(&b.0));
        for (_, id) in ids {
            if self.tiles.len() >= 4 {
                break;
            }
            self.add_client(id, cx);
        }
    }

    fn remove_client(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pos) = self.tiles.iter().position(|t| t.info.id == id) {
            let mut removed = self.tiles.remove(pos);
            let _ = removed.shutdown_tx.send(true);
            if let Some(fp) = removed.displayed_frame.take() {
                let _ = window.drop_image(fp.image);
            }
            if self.focused_client == Some(id) {
                self.focused_client = self.tiles.first().map(|t| t.info.id);
            }
            cx.notify();
        }
    }

    fn pop_out_tile(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if let Some(tile) = self.tiles.iter().find(|t| t.info.id == id) {
            let info = tile.info.clone();
            let conn = tile.conn.clone();
            let handle = self.tokio_handle.clone();
            let title = info.hostname.clone();
            let bounds = Bounds::centered(None, size(px(1240.0), px(780.0)), cx);
            let _ = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some(format!("Escritorio Remoto — {}", title).into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| RemoteDesktopWindow::new(info, conn, handle, window, cx)),
            );
            self.activity.push(
                ActivityLevel::Info,
                format!("Escritorio remoto abierto en ventana independiente: {}", title),
            );
        }
    }

    fn set_global_quality(&mut self, q: RdpQuality, cx: &mut Context<Self>) {
        self.quality = q;
        for tile in &self.tiles {
            let _ = tile.input_tx.try_send(InputEvent::SetQuality(q));
        }
        cx.notify();
    }

    fn render_tile(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let tile = &mut self.tiles[idx];
        if let Ok(mut pending) = tile.pending_frame.lock() {
            if let Some(new_frame) = pending.take() {
                if let Some(old) = tile.displayed_frame.replace(new_frame) {
                    let _ = window.drop_image(old.image);
                }
            }
        }

        let client_id = tile.info.id;
        let hostname = tile.info.hostname.clone();
        let os_label = tile.info.os.to_uppercase();
        let fps = tile.live_fps.load(Ordering::Relaxed);
        let kbps = tile.live_kbps.load(Ordering::Relaxed);
        let is_focused = self.focused_client == Some(client_id);
        let frame_pkt = tile.displayed_frame.clone();
        let bounds_tracker = tile.viewport_bounds.clone();

        div()
            .id(SharedString::from(format!("wall-tile-{}", client_id)))
            .flex_1()
            .h_full()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .rounded_lg()
            .overflow_hidden()
            .bg(rgb(0x09090b))
            .border_2()
            .border_color(if is_focused {
                rgb(0x38bdf8)
            } else {
                rgb(0x27272a)
            })
            .flex()
            .flex_col()
            .child(
                // Tile header
                div()
                    .w_full()
                    .px_2p5()
                    .py_1()
                    .bg(if is_focused {
                        rgb(0x0f2942)
                    } else {
                        rgb(0x141418)
                    })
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
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(rgb(0xffffff))
                                    .truncate()
                                    .child(hostname),
                            )
                            .child(
                                div()
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(0x27272a))
                                    .text_xs()
                                    .text_color(rgb(0x38bdf8))
                                    .child(os_label),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0xa1a1aa))
                                    .child(format!("{} FPS • {} KB/s", fps, kbps)),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(
                                div()
                                    .id(SharedString::from(format!("wall-pop-{}", client_id)))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(0x27272a))
                                    .hover(|s| s.bg(rgb(0x3f3f46)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(0xe4e4e7))
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.pop_out_tile(client_id, cx);
                                    }))
                                    .child("↗"),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("wall-close-{}", client_id)))
                                    .px_1p5()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(0x3f1d24))
                                    .hover(|s| s.bg(rgb(0x7f1d1d)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(0xfca5a5))
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.remove_client(client_id, window, cx);
                                    }))
                                    .child("✕"),
                            ),
                    ),
            )
            .child(
                // Interactive video viewport
                div()
                    .id(SharedString::from(format!("wall-vp-{}", client_id)))
                    .relative()
                    .flex_1()
                    .w_full()
                    .min_w(px(0.0))
                    .min_h(px(0.0))
                    .bg(rgb(0x000000))
                    .flex()
                    .items_center()
                    .justify_center()
                    .on_mouse_move(cx.listener(move |view, ev: &MouseMoveEvent, _, _| {
                        if let Some(t) = view.tiles.iter_mut().find(|t| t.info.id == client_id) {
                            if t.last_mouse_send.elapsed() < Duration::from_millis(16) {
                                return;
                            }
                            let px_x: f32 = ev.position.x.into();
                            let px_y: f32 = ev.position.y.into();
                            if let Some((x_norm, y_norm)) = t.compute_norm(px_x, px_y) {
                                t.last_mouse_send = Instant::now();
                                let _ = t
                                    .input_tx
                                    .try_send(InputEvent::MouseMove { x_norm, y_norm });
                            }
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |view, ev: &MouseDownEvent, window, cx| {
                            view.focused_client = Some(client_id);
                            window.focus(&view.focus_handle, cx);
                            if let Some(t) = view.tiles.iter().find(|t| t.info.id == client_id) {
                                let px_x: f32 = ev.position.x.into();
                                let px_y: f32 = ev.position.y.into();
                                if let Some((x_norm, y_norm)) = t.compute_norm(px_x, px_y) {
                                    let _ = t
                                        .input_tx
                                        .try_send(InputEvent::MouseMove { x_norm, y_norm });
                                }
                                let _ = t.input_tx.try_send(InputEvent::MouseDown {
                                    button: MouseBtn::Left,
                                });
                            }
                            cx.notify();
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(move |view, _ev: &MouseUpEvent, _, _| {
                            if let Some(t) = view.tiles.iter().find(|t| t.info.id == client_id) {
                                let _ = t.input_tx.try_send(InputEvent::MouseUp {
                                    button: MouseBtn::Left,
                                });
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |view, ev: &MouseDownEvent, window, cx| {
                            view.focused_client = Some(client_id);
                            window.focus(&view.focus_handle, cx);
                            if let Some(t) = view.tiles.iter().find(|t| t.info.id == client_id) {
                                let px_x: f32 = ev.position.x.into();
                                let px_y: f32 = ev.position.y.into();
                                if let Some((x_norm, y_norm)) = t.compute_norm(px_x, px_y) {
                                    let _ = t
                                        .input_tx
                                        .try_send(InputEvent::MouseMove { x_norm, y_norm });
                                }
                                let _ = t.input_tx.try_send(InputEvent::MouseDown {
                                    button: MouseBtn::Right,
                                });
                            }
                            cx.notify();
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Right,
                        cx.listener(move |view, _ev: &MouseUpEvent, _, _| {
                            if let Some(t) = view.tiles.iter().find(|t| t.info.id == client_id) {
                                let _ = t.input_tx.try_send(InputEvent::MouseUp {
                                    button: MouseBtn::Right,
                                });
                            }
                        }),
                    )
                    .on_scroll(cx.listener(move |view, ev: &ScrollEvent, _, _| {
                        if let Some(t) = view.tiles.iter().find(|t| t.info.id == client_id) {
                            let (dx, dy) = match ev.delta {
                                ScrollDelta::Lines(pt) => (pt.x, pt.y),
                                ScrollDelta::Pixels(pt) => {
                                    let x: f32 = pt.x.into();
                                    let y: f32 = pt.y.into();
                                    (x / 40.0, y / 40.0)
                                }
                            };
                            let _ = t.input_tx.try_send(InputEvent::MouseScroll {
                                delta_x: dx,
                                delta_y: dy,
                            });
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
                        Some(fp) => img(fp.image)
                            .size_full()
                            .object_fit(gpui::ObjectFit::Contain)
                            .into_any_element(),
                        None => div()
                            .text_xs()
                            .text_color(rgb(0x71717a))
                            .child("Conectando video...")
                            .into_any_element(),
                    }),
            )
            .into_any_element()
    }
}

impl Render for MultiRemoteDesktopWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut available_to_add: Vec<(Uuid, String)> = self
            .registry
            .iter()
            .filter(|e| !self.tiles.iter().any(|t| t.info.id == *e.key()))
            .map(|e| (*e.key(), e.info.hostname.clone()))
            .collect();
        available_to_add.sort_by(|a, b| a.1.cmp(&b.1));

        let focused_name = self
            .focused_client
            .and_then(|id| self.tiles.iter().find(|t| t.info.id == id))
            .map(|t| t.info.hostname.clone())
            .unwrap_or_else(|| "Ninguno".to_string());

        let count = self.tiles.len();
        let cols = match count {
            0 | 1 => 1,
            2..=4 => 2,
            _ => 3,
        };

        let mut rows_els: Vec<AnyElement> = Vec::new();
        let mut idx = 0;
        while idx < count {
            let mut row_tiles: Vec<AnyElement> = Vec::new();
            for _ in 0..cols {
                if idx < count {
                    row_tiles.push(self.render_tile(idx, window, cx));
                    idx += 1;
                }
            }
            rows_els.push(
                div()
                    .flex_1()
                    .w_full()
                    .min_h(px(0.0))
                    .flex()
                    .flex_row()
                    .gap_2()
                    .children(row_tiles)
                    .into_any_element(),
            );
        }

        div()
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(rgb(0x09090b))
            .text_color(rgb(0xf4f4f5))
            .font_family(system_font_name())
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|view, ev: &KeyDownEvent, window, _| {
                if ev.keystroke.key.eq_ignore_ascii_case("f11") {
                    window.toggle_fullscreen();
                    return;
                }
                let Some(focused_id) = view.focused_client else {
                    return;
                };
                let Some(tile) = view.tiles.iter().find(|t| t.info.id == focused_id) else {
                    return;
                };
                let mods = ev.keystroke.modifiers;
                if mods.control || mods.alt || mods.platform {
                    if let Some(ch) = ev.keystroke.key.chars().next() {
                        if ev.keystroke.key.len() == 1 {
                            let _ = tile.input_tx.try_send(InputEvent::KeyCombo {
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
                    let _ = tile
                        .input_tx
                        .try_send(InputEvent::SpecialKeyPress { key: special });
                    return;
                }
                if let Some(ref key_char) = ev.keystroke.key_char {
                    if let Some(ch) = key_char.chars().next() {
                        if !ch.is_control() {
                            let _ = tile
                                .input_tx
                                .try_send(InputEvent::KeyPress { key_char: ch });
                        }
                    }
                }
            }))
            .child(
                // Top multi-device toolbar
                div()
                    .w_full()
                    .px_3()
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
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(rgb(0xffffff))
                                    .child(format!("Multi-Control ({}/{})", count, MAX_WALL_TILES)),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(rgb(0x0f2942))
                                    .text_xs()
                                    .text_color(rgb(0x38bdf8))
                                    .child(format!("Foco teclado: {}", focused_name)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .when(!available_to_add.is_empty(), |this| {
                                this.child(
                                    div()
                                        .id("wall-add-all")
                                        .px_2p5()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(0x0284c7))
                                        .hover(|s| s.bg(rgb(0x0369a1)))
                                        .cursor_pointer()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xffffff))
                                        .on_click(cx.listener(|view, _, _, cx| {
                                            view.add_all_up_to_four(cx);
                                        }))
                                        .child("Abrir Todos (4)"),
                                )
                            })
                            .children(available_to_add.into_iter().take(4).map(|(id, name)| {
                                div()
                                    .id(SharedString::from(format!("wall-add-{}", id)))
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(0x27272a))
                                    .hover(|s| s.bg(rgb(0x3f3f46)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(0xe4e4e7))
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.add_client(id, cx);
                                    }))
                                    .child(format!("+ {}", name))
                            }))
                            .child(
                                div()
                                    .id("wall-q-auto")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(if self.quality == RdpQuality::Auto {
                                        rgb(0x16a34a)
                                    } else {
                                        rgb(0x27272a)
                                    })
                                    .cursor_pointer()
                                    .text_xs()
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.set_global_quality(RdpQuality::Auto, cx);
                                    }))
                                    .child("Auto"),
                            )
                            .child(
                                div()
                                    .id("wall-q-bal")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(if self.quality == RdpQuality::Balanced {
                                        rgb(0x16a34a)
                                    } else {
                                        rgb(0x27272a)
                                    })
                                    .cursor_pointer()
                                    .text_xs()
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.set_global_quality(RdpQuality::Balanced, cx);
                                    }))
                                    .child("Media"),
                            )
                            .child(
                                div()
                                    .id("wall-q-low")
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(if self.quality == RdpQuality::Low {
                                        rgb(0x16a34a)
                                    } else {
                                        rgb(0x27272a)
                                    })
                                    .cursor_pointer()
                                    .text_xs()
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.set_global_quality(RdpQuality::Low, cx);
                                    }))
                                    .child("Rápida"),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .min_h(px(0.0))
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .when(rows_els.is_empty(), |this| {
                        this.items_center().justify_center().child(
                            div()
                                .text_sm()
                                .text_color(rgb(0x71717a))
                                .child("No hay dispositivos en el muro. Usa '+ Dispositivo' o 'Abrir Todos (4)' arriba."),
                        )
                    })
                    .children(rows_els),
            )
    }
}
