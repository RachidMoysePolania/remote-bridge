#![windows_subsystem = "windows"]

mod auth;
mod dashboard;
mod files;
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
use gpui::{prelude::*, px, size, App, Bounds, TitlebarOptions, WindowBounds, WindowOptions};
use quinn::Endpoint;
#[cfg(target_os = "windows")]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::{
    net::SocketAddr,
    sync::{atomic::AtomicBool, Arc},
};

fn main() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .unwrap();

    let data_dir = auth::server_data_dir();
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
    activity.push(
        state::ActivityLevel::Info,
        format!(
            "Servidor iniciado en :{} ({}: {})",
            listen_port,
            cert_note,
            protocol::short_fingerprint(&cert_fingerprint)
        ),
    );

    let rt = tokio::runtime::Runtime::new()?;
    let tokio_handle = rt.handle().clone();

    net::spawn_lan_discovery_beacon(
        &tokio_handle,
        listen_port,
        cert_fingerprint.clone(),
        activity.clone(),
    );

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
    std::thread::spawn(move || {
        rt.block_on(async move {
            let addr: SocketAddr = ([0, 0, 0, 0], listen_port).into();
            let endpoint = Endpoint::server(server_config, addr).unwrap();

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
    let tray_for_app = tray.clone();
    let settings_for_close = settings_store.clone();

    gpui_platform::application().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1220.0), px(760.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Remote Bridge Server".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                #[cfg(target_os = "windows")]
                if let Ok(wh) = window.window_handle() {
                    if let RawWindowHandle::Win32(h) = wh.as_raw() {
                        tray_for_app.set_main_hwnd(h.hwnd.get());
                    }
                }

                let tray_close = tray_for_app.clone();
                let settings_close = settings_for_close.clone();
                window.on_window_should_close(cx, move |window, _cx| {
                    if tray_close.is_force_quit() || !settings_close.get().minimize_to_tray {
                        tray_close.request_quit();
                        true
                    } else if tray_close.hide_main_window() {
                        false
                    } else {
                        window.minimize_window();
                        false
                    }
                });

                cx.new(|cx| {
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
                        tray_for_app,
                        cert_fingerprint,
                        listen_port,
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
