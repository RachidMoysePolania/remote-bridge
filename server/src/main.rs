#![windows_subsystem = "windows"]

mod auth;
mod dashboard;
mod files;
#[cfg(target_os = "linux")]
mod linux_desktop;
mod multirdp;
mod net;
mod os;
mod rdp;
mod relay;
mod state;
mod tailnet_card;
mod terminal;
mod tls;

use anyhow::Result;
use dashmap::DashMap;
#[cfg(target_os = "linux")]
use gpui::WindowHandle;
use gpui::{
    prelude::*, px, size, App, Bounds, Entity, TitlebarOptions, WindowBounds, WindowOptions,
};
#[cfg(target_os = "windows")]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    cell::Cell,
    rc::Rc,
    sync::{atomic::AtomicBool, Arc},
};

fn main() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .unwrap();

    let data_dir = auth::server_data_dir();

    #[cfg(target_os = "linux")]
    let primary_instance = match data_dir.as_deref().map(linux_desktop::claim_instance) {
        Some(Ok(linux_desktop::InstanceClaim::AlreadyRunning)) => return Ok(()),
        Some(Ok(linux_desktop::InstanceClaim::Primary(instance))) => Some(instance),
        Some(Err(e)) => {
            linux_desktop::notify_failure(&e);
            return Err(e);
        }
        None => None,
    };

    let tls_identity = Arc::new(tls::ServerTlsIdentity::load_or_generate(data_dir.as_deref())?);
    let cert_fingerprint = tls_identity.fingerprint.clone();
    let server_config = tls_identity.build_quinn_config()?;

    let registry: state::ClientRegistry = Arc::new(DashMap::new());
    let pending_approvals: state::PendingRegistry = Arc::new(DashMap::new());
    let reverse_targets: state::ReverseTargetMap = Arc::new(DashMap::new());
    let peer_bridges = state::PeerBridgeManager::new();
    let auth_store = Arc::new(auth::AuthStore::load_or_init());
    let settings_store = Arc::new(state::SettingsStore::load_or_default(data_dir));
    let ui_dirty = Arc::new(AtomicBool::new(true));
    let activity = state::ActivityLog::new(ui_dirty.clone());
    let relay_manager = relay::RelayManager::new(ui_dirty.clone());
    let tray = os::TrayController::new();

    let listen_port = settings_store.get().listen_port;
    let cert_note = if tls_identity.generated_fresh {
        "certificado TLS nuevo"
    } else {
        "certificado TLS cargado"
    };
    let started_message = format!(
        "Servidor iniciado en :{} ({}: {})",
        listen_port,
        cert_note,
        protocol::short_fingerprint(&cert_fingerprint)
    );
    let listener_status = state::ListenerStatus::new(ui_dirty.clone());

    let rt = tokio::runtime::Runtime::new()?;
    let tokio_handle = rt.handle().clone();

    #[cfg(target_os = "linux")]
    linux_desktop::survive_terminal_close(&tokio_handle);

    let initial_settings = settings_store.get();
    if initial_settings.auto_start_relay && !initial_settings.relay_url.trim().is_empty() {
        let _ = relay_manager.start(
            initial_settings.relay_url,
            initial_settings.relay_secret,
            tls_identity.clone(),
            registry.clone(),
            pending_approvals.clone(),
            reverse_targets.clone(),
            peer_bridges.clone(),
            auth_store.clone(),
            settings_store.clone(),
            activity.clone(),
            tokio_handle.clone(),
        );
    }

    let bg_registry = registry.clone();
    let bg_pending = pending_approvals.clone();
    let bg_rev = reverse_targets.clone();
    let bg_pb = peer_bridges.clone();
    let bg_auth = auth_store.clone();
    let bg_settings = settings_store.clone();
    let bg_activity = activity.clone();
    let bg_dirty = ui_dirty.clone();
    let bg_handle = tokio_handle.clone();
    let bg_status = listener_status.clone();
    let bg_fingerprint = cert_fingerprint.clone();
    std::thread::spawn(move || {
        rt.block_on(async move {
            let endpoint = net::bind_quic_endpoint(
                server_config,
                listen_port,
                &bg_status,
                &bg_activity,
                net::LISTENER_RETRY_INTERVAL,
            )
            .await;
            bg_activity.push(state::ActivityLevel::Info, started_message);
            // Solo tras abrir el puerto QUIC: el beacon anuncia ese puerto a los clientes.
            let lan_discovery =
                net::start_lan_discovery_beacon(listen_port, bg_fingerprint, bg_activity.clone())
                    .await;
            bg_status.set(state::ListenerState::Active { lan_discovery });

            while let Some(incoming) = endpoint.accept().await {
                let reg = bg_registry.clone();
                let pend = bg_pending.clone();
                let rev = bg_rev.clone();
                let pb = bg_pb.clone();
                let auth = bg_auth.clone();
                let settings = bg_settings.clone();
                let act = bg_activity.clone();
                let dirty = bg_dirty.clone();
                let handle = bg_handle.clone();
                tokio::spawn(async move {
                    if let Ok(conn) = incoming.await {
                        let _ = net::handle_client_session(
                            conn, reg, pend, rev, pb, auth, settings, act, dirty, handle,
                        )
                        .await;
                    }
                });
            }
        });
    });

    tray.spawn_tray_thread();

    #[cfg(target_os = "linux")]
    let desktop_events = {
        let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
        if let Some(instance) = primary_instance {
            instance.listen(events_tx.clone());
        }
        tray.linux_tray().spawn(events_tx);
        events_rx
    };

    let app = gpui_platform::application();
    // En Linux la ventana se cierra de verdad y se vuelve a crear desde la bandeja.
    #[cfg(target_os = "linux")]
    let app = app.with_quit_mode(gpui::QuitMode::Explicit);

    app.run(move |cx: &mut App| {
        let main_window = MainWindow {
            tray: tray.clone(),
            settings_store: settings_store.clone(),
            view: cx.new(|cx| {
                dashboard::DashboardView::new(
                    registry,
                    pending_approvals,
                    reverse_targets,
                    peer_bridges,
                    auth_store,
                    settings_store,
                    activity,
                    relay_manager,
                    tls_identity,
                    tray,
                    cert_fingerprint,
                    listen_port,
                    listener_status,
                    ui_dirty,
                    tokio_handle,
                    cx,
                )
            }),
            last_bounds: Rc::new(Cell::new(None)),
        };
        let opened = main_window.open(cx);
        #[cfg(target_os = "linux")]
        if let Err(e) = &opened {
            linux_desktop::notify_failure(e);
        }
        opened.unwrap();

        #[cfg(target_os = "linux")]
        main_window.handle_desktop_events(desktop_events, cx);
    });

    Ok(())
}

/// Ventana principal. En Linux la vista sobrevive a la ventana, de modo que cerrarla y reabrirla
/// conserva la selección, los formularios y la sincronización del portapapeles.
#[derive(Clone)]
struct MainWindow {
    tray: os::TrayController,
    settings_store: Arc<state::SettingsStore>,
    view: Entity<dashboard::DashboardView>,
    last_bounds: Rc<Cell<Option<WindowBounds>>>,
}

impl MainWindow {
    fn open(&self, cx: &mut App) -> Result<()> {
        let bounds = self.last_bounds.get().unwrap_or_else(|| {
            WindowBounds::Windowed(Bounds::centered(None, size(px(1220.0), px(760.0)), cx))
        });
        let tray = self.tray.clone();
        let settings = self.settings_store.clone();
        let last_bounds = self.last_bounds.clone();
        let view = self.view.clone();
        cx.open_window(
            WindowOptions {
                window_bounds: Some(bounds),
                titlebar: Some(TitlebarOptions {
                    title: Some("Remote Bridge Server".into()),
                    ..Default::default()
                }),
                #[cfg(target_os = "linux")]
                app_id: Some(linux_desktop::APP_ID.into()),
                ..Default::default()
            },
            move |window, cx| {
                #[cfg(target_os = "windows")]
                if let Ok(wh) = window.window_handle() {
                    if let RawWindowHandle::Win32(h) = wh.as_raw() {
                        tray.set_main_hwnd(h.hwnd.get());
                    }
                }

                window.on_window_should_close(cx, move |window, _cx| {
                    last_bounds.set(Some(window.window_bounds()));
                    if tray.is_force_quit() || !settings.get().minimize_to_tray {
                        tray.request_quit();
                        #[cfg(target_os = "linux")]
                        _cx.quit();
                        true
                    } else if tray.hide_main_window() {
                        false
                    } else if tray.can_reopen_from_tray() {
                        true
                    } else {
                        window.minimize_window();
                        false
                    }
                });

                view
            },
        )?;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
impl MainWindow {
    fn handle_desktop_events(
        self,
        mut events: tokio::sync::mpsc::UnboundedReceiver<linux_desktop::DesktopEvent>,
        cx: &mut App,
    ) {
        use linux_desktop::DesktopEvent;
        // Un reinicio del panel también se ve como una bandeja perdida durante unos segundos.
        const TRAY_RESTART_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

        cx.spawn(async move |cx| {
            while let Some(event) = events.recv().await {
                match event {
                    DesktopEvent::ShowWindow => cx.update(|cx| self.show(cx)),
                    DesktopEvent::Quit => cx.update(|cx| {
                        self.tray.request_quit();
                        cx.quit();
                    }),
                    DesktopEvent::TrayLost => {
                        let main_window = self.clone();
                        cx.spawn(async move |cx| {
                            cx.background_executor().timer(TRAY_RESTART_GRACE).await;
                            cx.update(|cx| {
                                if !main_window.tray.can_reopen_from_tray()
                                    && Self::find(cx).is_none()
                                {
                                    main_window.show(cx);
                                }
                            });
                        })
                        .detach();
                    }
                }
            }
        })
        .detach();
    }

    fn find(cx: &App) -> Option<WindowHandle<dashboard::DashboardView>> {
        cx.windows()
            .into_iter()
            .find_map(|window| window.downcast::<dashboard::DashboardView>())
    }

    fn show(&self, cx: &mut App) {
        // Wayland no permite que una aplicación restaure o traiga al frente su propia ventana sin
        // un token que GPUI no deja pasar, así que allí se sustituye por una nueva.
        let must_recreate = cx.compositor_name() == "Wayland";
        let already_shown = Self::find(cx).is_some_and(|handle| {
            handle
                .update(cx, |_, window, _| {
                    if must_recreate && !window.is_window_active() {
                        self.last_bounds.set(Some(window.window_bounds()));
                        window.remove_window();
                        false
                    } else {
                        window.activate_window();
                        true
                    }
                })
                .unwrap_or(false)
        });
        if !already_shown {
            if let Err(e) = self.open(cx) {
                linux_desktop::notify_failure(&e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::state::decode_jpeg_to_bgra;
    use image::codecs::jpeg::JpegEncoder;

    #[test]
    fn simd_jpeg_decodes_directly_to_bgra() {
        let rgb = vec![255u8, 0, 0].repeat(64);
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 95)
            .encode(&rgb, 8, 8, image::ExtendedColorType::Rgb8)
            .unwrap();
        let bgra = decode_jpeg_to_bgra(&jpeg).expect("JPEG should decode to BGRA");
        assert_eq!(bgra.dimensions(), (8, 8));
        let px = bgra.get_pixel(0, 0).0;
        assert!(px[0] < 15 && px[1] < 15 && px[2] > 240 && px[3] == 255);
    }
}
