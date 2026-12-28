use crate::{
    auth::AuthStore,
    files::RemoteFilesWindow,
    multirdp::MultiRemoteDesktopWindow,
    net::{
        send_stream_header, start_clipboard_sync, start_peer_port_forward, start_peer_socks_proxy,
        start_port_forward, start_reverse_port_forward, start_socks5_tunnel, stream_server_camera,
        stream_server_microphone, upload_files_to_dir_over_quic,
    },
    os::{
        mono_font_name, mount_webdav_os, open_folder_os, open_url_os, system_font_name,
        unmount_webdav_os, TrayController,
    },
    rdp::RemoteDesktopWindow,
    relay::RelayManager,
    state::{
        hash_str, load_app_icon_image, session_on, ActivityLevel, ActivityLog, ClientRegistry,
        ClientSession, ClipboardSyncHandle, ListenerState, ListenerStatus, PeerBridgeManager,
        PendingRegistry, PortForwardEntry, ReverseForwardEntry, ReverseTargetMap, SettingsStore,
        MAX_CLIPBOARD_BYTES,
    },
    tailnet_card::{self, AddressWatch},
    terminal::RemoteTerminalWindow,
    tls::ServerTlsIdentity,
};
use anyhow::Result;
use gpui::{
    div, img, prelude::*, px, rgb, size, AnyElement, App, Bounds, ClipboardItem, Context,
    FocusHandle, Focusable, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    PathPromptOptions, Render, RenderImage, SharedString, TitlebarOptions, Window, WindowBounds,
    WindowOptions,
};
use protocol::{PowerCommand, StreamRequest, SystemTelemetry};
use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::watch;
use uuid::Uuid;

/// Parsea especificaciones de puerto directo: "8080", "10.0.0.5:5432", o "9000->10.0.0.5:5432"
pub fn parse_direct_forward_spec(raw: &str) -> Result<(Option<u16>, String, u16)> {
    let s = raw.trim();
    if s.is_empty() {
        anyhow::bail!("Ingresa un puerto o host:puerto (ej. 8080 o 10.0.0.5:5432)");
    }
    let (pref_local, target) = if let Some((l, r)) = s.split_once("->") {
        let lp: u16 = l
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("Puerto local inválido: {}", l.trim()))?;
        (Some(lp), r.trim())
    } else {
        (None, s)
    };

    if let Ok(port) = target.parse::<u16>() {
        if port == 0 {
            anyhow::bail!("El puerto debe ser mayor que 0");
        }
        return Ok((pref_local, "127.0.0.1".to_string(), port));
    }

    if let Some((host, port_s)) = target.rsplit_once(':') {
        let host = host.trim();
        let port: u16 = port_s
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("Puerto destino inválido: {}", port_s.trim()))?;
        if host.is_empty() || port == 0 {
            anyhow::bail!("Destino inválido: {}", target);
        }
        return Ok((pref_local, host.to_string(), port));
    }

    anyhow::bail!("Formato inválido. Usa puerto (3000), host:puerto (10.0.0.5:5432) o local->host:puerto")
}

/// Parsea especificación de puerto reverso: "11434" o "11434->11434" (servidor_port->cliente_port)
pub fn parse_reverse_forward_spec(raw: &str) -> Result<(u16, u16)> {
    let s = raw.trim();
    if s.is_empty() {
        anyhow::bail!("Ingresa un puerto local del servidor (ej. 11434 o 8080->9090)");
    }
    if let Some((l, r)) = s.split_once("->") {
        let lp: u16 = l
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("Puerto local inválido: {}", l.trim()))?;
        let rp: u16 = r
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("Puerto en cliente inválido: {}", r.trim()))?;
        if lp == 0 || rp == 0 {
            anyhow::bail!("Los puertos deben ser mayores que 0");
        }
        return Ok((lp, rp));
    }
    let port: u16 = s
        .parse()
        .map_err(|_| anyhow::anyhow!("Puerto inválido: {}", s))?;
    if port == 0 {
        anyhow::bail!("El puerto debe ser mayor que 0");
    }
    Ok((port, port))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveTextField {
    None,
    CustomForward,
    RelayUrl,
    PeerForward,
    PeerSocksPort,
}

fn listener_banner(state: &ListenerState, port: u16) -> SharedString {
    match state {
        ListenerState::Starting => format!("Abriendo el puerto UDP {}...", port),
        ListenerState::Active { lan_discovery } => format!(
            "Servidor QUIC v{} activo en 0.0.0.0:{} • {}",
            protocol::PROTOCOL_VERSION,
            port,
            if *lan_discovery {
                "Autodescubrimiento LAN :4434"
            } else {
                "Autodescubrimiento LAN no disponible (UDP 4434 ocupado)"
            }
        ),
        ListenerState::Failed { .. } => {
            format!("Servidor detenido: no se pudo abrir el puerto UDP {}", port)
        }
    }
    .into()
}

fn listener_error_message(state: &ListenerState, port: u16) -> Option<String> {
    let ListenerState::Failed {
        port_in_use,
        detail,
    } = state
    else {
        return None;
    };
    Some(if *port_in_use {
        format!(
            "Otro programa ya usa el puerto UDP {port}, seguramente otra copia de Remote Bridge Server que sigue abierta. \
             Los clientes que se conecten aparecerán en esa copia y no en esta ventana. \
             Ciérrala y este servidor se activará solo en unos segundos."
        )
    } else {
        format!("No se pudo abrir el puerto UDP {port}: {detail}. Se volverá a intentar cada pocos segundos.")
    })
}

pub struct DashboardView {
    registry: ClientRegistry,
    pending_approvals: PendingRegistry,
    reverse_targets: ReverseTargetMap,
    peer_bridges: PeerBridgeManager,
    auth_store: Arc<AuthStore>,
    settings_store: Arc<SettingsStore>,
    activity: ActivityLog,
    relay_manager: RelayManager,
    tls_identity: Arc<ServerTlsIdentity>,
    tray: TrayController,
    cert_fingerprint: String,
    listen_port: u16,
    listener_status: ListenerStatus,
    listener_state: ListenerState,
    ui_dirty: Arc<AtomicBool>,
    addresses: AddressWatch,
    selected_client: Option<Uuid>,
    peer_target_client: Option<Uuid>,
    tokio_handle: tokio::runtime::Handle,
    copied_tag: Option<&'static str>,
    status_banner: SharedString,
    async_status: Arc<Mutex<Option<String>>>,
    app_icon: Option<Arc<RenderImage>>,
    confirm_sleep_client: Option<Uuid>,
    next_forward_id: u64,
    show_activity_log: bool,
    custom_fwd_input: String,
    relay_url_input: String,
    peer_fwd_input: String,
    peer_socks_port_input: String,
    active_field: ActiveTextField,
    focus_handle: FocusHandle,
}

impl Focusable for DashboardView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl DashboardView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        registry: ClientRegistry,
        pending_approvals: PendingRegistry,
        reverse_targets: ReverseTargetMap,
        peer_bridges: PeerBridgeManager,
        auth_store: Arc<AuthStore>,
        settings_store: Arc<SettingsStore>,
        activity: ActivityLog,
        relay_manager: RelayManager,
        tls_identity: Arc<ServerTlsIdentity>,
        tray: TrayController,
        cert_fingerprint: String,
        listen_port: u16,
        listener_status: ListenerStatus,
        ui_dirty: Arc<AtomicBool>,
        tokio_handle: tokio::runtime::Handle,
        cx: &mut Context<Self>,
    ) -> Self {
        let listener_state = listener_status.get();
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
                let listener_state = view.listener_status.get();
                if view.listener_state != listener_state {
                    view.status_banner = listener_banner(&listener_state, view.listen_port);
                    view.listener_state = listener_state;
                    changed = true;
                }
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

        let addresses = AddressWatch::start(&tokio_handle, ui_dirty.clone());
        let focus_handle = cx.focus_handle();
        let initial_relay_url = settings_store.get().relay_url;

        Self {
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
            status_banner: listener_banner(&listener_state, listen_port),
            listener_state,
            ui_dirty,
            addresses,
            selected_client: None,
            peer_target_client: None,
            tokio_handle,
            copied_tag: None,
            async_status,
            app_icon,
            confirm_sleep_client: None,
            next_forward_id: 1,
            show_activity_log: false,
            custom_fwd_input: String::new(),
            relay_url_input: initial_relay_url,
            peer_fwd_input: String::new(),
            peer_socks_port_input: "1080".to_string(),
            active_field: ActiveTextField::None,
            focus_handle,
        }
    }

    fn toggle_global_relay(&mut self, cx: &mut Context<Self>) {
        let snap = self.relay_manager.snapshot();
        if snap.active || snap.connecting {
            self.relay_manager.stop(&self.activity);
            self.settings_store.update(|s| s.auto_start_relay = false);
            self.status_banner = "URL Pública Global detenida.".into();
            cx.notify();
            return;
        }

        let url = self.relay_url_input.trim().to_string();
        if url.is_empty() {
            self.status_banner =
                "Ingresa la URL de tu Relay (ej. https://bridge.tudominio.com o http://IP.nip.io) antes de publicar."
                    .into();
            cx.notify();
            return;
        }

        let secret = self.settings_store.get().relay_secret;
        self.settings_store.update(|s| {
            s.relay_url = url.clone();
            s.auto_start_relay = true;
        });

        match self.relay_manager.start(
            url.clone(),
            secret,
            self.tls_identity.clone(),
            self.registry.clone(),
            self.pending_approvals.clone(),
            self.reverse_targets.clone(),
            self.peer_bridges.clone(),
            self.auth_store.clone(),
            self.settings_store.clone(),
            self.activity.clone(),
            self.tokio_handle.clone(),
        ) {
            Ok(()) => {
                self.status_banner = format!("Publicando túnel global en {}...", url).into();
            }
            Err(e) => {
                self.status_banner = format!("URL de Relay inválida: {}", e).into();
            }
        }
        cx.notify();
    }

    fn regenerate_token(&mut self, cx: &mut Context<Self>) {
        let new_tok = self.auth_store.regenerate_token();
        self.activity.push(
            ActivityLevel::Warn,
            format!("Token de emparejamiento regenerado ({})", new_tok),
        );
        self.status_banner = format!("Nuevo token generado: {}", new_tok).into();
        cx.notify();
    }

    fn approve_pending(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        if let Some((_, pending)) = self.pending_approvals.remove(&client_id) {
            let host = pending.info.hostname.clone();
            self.auth_store.approve(client_id);
            let _ = pending.decision_tx.send(true);
            self.activity
                .push(ActivityLevel::Success, format!("Cliente aprobado: {}", host));
            self.status_banner = format!("Cliente aprobado y guardado: {}", host).into();
            self.ui_dirty.store(true, Ordering::Release);
            cx.notify();
        }
    }

    fn reject_pending(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        if let Some((_, pending)) = self.pending_approvals.remove(&client_id) {
            let host = pending.info.hostname.clone();
            let _ = pending.decision_tx.send(false);
            self.activity
                .push(ActivityLevel::Warn, format!("Solicitud rechazada: {}", host));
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
            self.activity
                .push(ActivityLevel::Warn, format!("Acceso revocado para {}", hostname));
            self.status_banner =
                format!("Acceso revocado para {} (deberá aprobarse nuevamente).", hostname).into();
            self.ui_dirty.store(true, Ordering::Release);
            cx.notify();
        }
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
            let _ = stream_server_camera(conn.clone(), stop_rx).await;
            if let Some(mut entry) = session_on(&reg, client_id, &conn) {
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
            let _ = stream_server_microphone(conn.clone(), stop_rx).await;
            if let Some(mut entry) = session_on(&reg, client_id, &conn) {
                entry.mic_shutdown = None;
            }
            dirty.store(true, Ordering::Release);
        });

        self.status_banner = "Transmitiendo micrófono del servidor al cliente...".into();
        cx.notify();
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
                self.activity.push(
                    ActivityLevel::Info,
                    format!("Túnel SOCKS5 iniciado en socks5h://{}", addr),
                );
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

    fn add_direct_port_forward(
        &mut self,
        client_id: Uuid,
        remote_host: String,
        remote_port: u16,
        preferred_local: Option<u16>,
        cx: &mut Context<Self>,
    ) {
        let Some(mut entry) = self.registry.get_mut(&client_id) else {
            return;
        };

        if let Some(existing) = entry
            .port_forwards
            .iter()
            .find(|f| f.remote_host == remote_host && f.remote_port == remote_port)
        {
            let local_port = existing.local_port;
            drop(entry);
            self.status_banner = format!(
                "{}:{} ya está reenviado en 127.0.0.1:{}",
                remote_host, remote_port, local_port
            )
            .into();
            cx.notify();
            return;
        }

        let conn = entry.conn.clone();
        match start_port_forward(
            &self.tokio_handle,
            conn,
            remote_host.clone(),
            remote_port,
            preferred_local,
        ) {
            Ok((local_port, shutdown_tx)) => {
                let id = self.next_forward_id;
                self.next_forward_id += 1;
                entry.port_forwards.push(PortForwardEntry {
                    id,
                    local_port,
                    remote_host: remote_host.clone(),
                    remote_port,
                    shutdown_tx,
                });
                drop(entry);
                let msg = format!(
                    "Reenvío directo: 127.0.0.1:{} → {}:{}",
                    local_port, remote_host, remote_port
                );
                self.activity.push(ActivityLevel::Info, msg.clone());
                self.status_banner = msg.into();
            }
            Err(e) => {
                drop(entry);
                self.status_banner =
                    format!("No se pudo reenviar {}:{}: {}", remote_host, remote_port, e).into();
            }
        }
        cx.notify();
    }

    fn add_reverse_port_forward(
        &mut self,
        client_id: Uuid,
        local_server_port: u16,
        remote_listen_port: u16,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.registry.get(&client_id) else {
            return;
        };
        if let Some(existing) = session
            .reverse_forwards
            .iter()
            .find(|f| f.local_server_port == local_server_port)
        {
            let rport = existing.remote_listen_port;
            drop(session);
            self.status_banner = format!(
                "El puerto local :{} ya está expuesto en cliente:{}",
                local_server_port, rport
            )
            .into();
            cx.notify();
            return;
        }
        let conn = session.conn.clone();
        drop(session);

        let tunnel_id = self.next_forward_id;
        self.next_forward_id += 1;
        let reg = self.registry.clone();
        let rev_targets = self.reverse_targets.clone();
        let status_out = self.async_status.clone();
        let activity = self.activity.clone();
        let dirty = self.ui_dirty.clone();

        self.status_banner = format!(
            "Abriendo reenvío reverso servidor:{} → cliente:{}...",
            local_server_port, remote_listen_port
        )
        .into();
        cx.notify();

        self.tokio_handle.spawn(async move {
            match start_reverse_port_forward(
                conn.clone(),
                tunnel_id,
                local_server_port,
                remote_listen_port,
                rev_targets,
            )
            .await
            {
                Ok((bound_port, shutdown_tx)) => {
                    // Without a session to own it, dropping `shutdown_tx` closes the tunnel.
                    let Some(mut entry) = session_on(&reg, client_id, &conn) else {
                        if let Ok(mut st) = status_out.lock() {
                            *st = Some("El cliente se desconectó al abrir el reenvío.".into());
                        }
                        dirty.store(true, Ordering::Release);
                        return;
                    };
                    entry.reverse_forwards.push(ReverseForwardEntry {
                        id: tunnel_id,
                        local_server_port,
                        remote_listen_port: bound_port,
                        shutdown_tx,
                    });
                    drop(entry);
                    let msg = format!(
                        "Reenvío reverso activo: cliente 127.0.0.1:{} → servidor :{}",
                        bound_port, local_server_port
                    );
                    activity.push(ActivityLevel::Success, msg.clone());
                    if let Ok(mut st) = status_out.lock() {
                        *st = Some(msg);
                    }
                    dirty.store(true, Ordering::Release);
                }
                Err(e) => {
                    let msg = format!("Error en reenvío reverso: {}", e);
                    activity.push(ActivityLevel::Error, msg.clone());
                    if let Ok(mut st) = status_out.lock() {
                        *st = Some(msg);
                    }
                    dirty.store(true, Ordering::Release);
                }
            }
        });
    }

    fn submit_custom_direct_forward(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        let raw = self.custom_fwd_input.clone();
        match parse_direct_forward_spec(&raw) {
            Ok((pref_local, host, port)) => {
                self.custom_fwd_input.clear();
                self.add_direct_port_forward(client_id, host, port, pref_local, cx);
            }
            Err(e) => {
                self.status_banner = format!("{}", e).into();
                cx.notify();
            }
        }
    }

    fn submit_custom_reverse_forward(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        let raw = self.custom_fwd_input.clone();
        match parse_reverse_forward_spec(&raw) {
            Ok((local_srv, remote_cli)) => {
                self.custom_fwd_input.clear();
                self.add_reverse_port_forward(client_id, local_srv, remote_cli, cx);
            }
            Err(e) => {
                self.status_banner = format!("{}", e).into();
                cx.notify();
            }
        }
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
                "Reenvío detenido (127.0.0.1:{} → {}:{}).",
                removed.local_port, removed.remote_host, removed.remote_port
            )
            .into();
            cx.notify();
        }
    }

    fn remove_reverse_forward(&mut self, client_id: Uuid, fwd_id: u64, cx: &mut Context<Self>) {
        let Some(mut entry) = self.registry.get_mut(&client_id) else {
            return;
        };
        if let Some(pos) = entry.reverse_forwards.iter().position(|f| f.id == fwd_id) {
            let removed = entry.reverse_forwards.remove(pos);
            drop(entry);
            self.reverse_targets.remove(&fwd_id);
            let _ = removed.shutdown_tx.send(true);
            self.status_banner = format!(
                "Reenvío reverso detenido (cliente:{} → servidor:{}).",
                removed.remote_listen_port, removed.local_server_port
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
        let activity = self.activity.clone();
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
                upload_files_to_dir_over_quic(conn, String::new(), paths, status_out, activity)
                    .await;
            });
        })
        .detach();
    }

    fn send_power_action(&mut self, client_id: Uuid, cmd: PowerCommand, cx: &mut Context<Self>) {
        if matches!(cmd, PowerCommand::Sleep) {
            if self.confirm_sleep_client != Some(client_id) {
                self.confirm_sleep_client = Some(client_id);
                self.status_banner =
                    "Haz clic nuevamente en \"¿Confirmar Suspensión?\" para suspender el equipo remoto."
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
        let activity = self.activity.clone();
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

            let msg = match res {
                Ok(()) => {
                    let m = format!("{} enviado a {}.", action_label, hostname);
                    activity.push(ActivityLevel::Warn, m.clone());
                    m
                }
                Err(e) => format!("Error al enviar {}: {}", action_label, e),
            };
            if let Ok(mut st) = status_out.lock() {
                *st = Some(msg);
            }
        });
    }

    fn toggle_mount_webdav(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        let session_opt = self.registry.get(&client_id).map(|e| e.value().clone());
        let Some(session) = session_opt else {
            return;
        };

        let reg = self.registry.clone();
        let status_out = self.async_status.clone();
        let activity = self.activity.clone();

        if let Some(existing_target) = session.mounted_target {
            self.status_banner = format!("Desmontando {}...", existing_target).into();
            cx.notify();

            self.tokio_handle.spawn(async move {
                let target_clone = existing_target.clone();
                let res =
                    tokio::task::spawn_blocking(move || unmount_webdav_os(&target_clone)).await;

                match res {
                    Ok(Ok(())) => {
                        if let Some(mut entry) = session_on(&reg, client_id, &session.conn) {
                            entry.mounted_target = None;
                        }
                        let msg = format!("Unidad desmontada: {}", existing_target);
                        activity.push(ActivityLevel::Info, msg.clone());
                        if let Ok(mut st) = status_out.lock() {
                            *st = Some(msg);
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
                        let Some(mut entry) = session_on(&reg, client_id, &session.conn) else {
                            let _ = tokio::task::spawn_blocking(move || {
                                unmount_webdav_os(&mounted_path)
                            })
                            .await;
                            if let Ok(mut st) = status_out.lock() {
                                *st = Some("El cliente se desconectó al montar la unidad.".into());
                            }
                            return;
                        };
                        entry.mounted_target = Some(mounted_path.clone());
                        drop(entry);
                        let msg = format!("Unidad WebDAV montada en {}", mounted_path);
                        activity.push(ActivityLevel::Success, msg.clone());
                        if let Ok(mut st) = status_out.lock() {
                            *st = Some(format!("{} ({})", msg, url));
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

            self.activity.push(
                ActivityLevel::Info,
                format!("Escritorio remoto abierto para {}", title_name),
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

            let bounds = Bounds::centered(None, size(px(980.0), px(640.0)), cx);
            let _ = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some(format!("Terminal PTY — {}", title_name).into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| RemoteTerminalWindow::new(info, conn, handle, window, cx)),
            );

            self.activity.push(
                ActivityLevel::Info,
                format!("Terminal PTY abierta en {}", title_name),
            );
            self.status_banner = format!("Terminal PTY iniciada en {}", title_name).into();
            cx.notify();
        }
    }

    fn open_files_window(&mut self, client_id: Uuid, cx: &mut Context<Self>) {
        if let Some(session) = self.registry.get(&client_id) {
            let info = session.info.clone();
            let conn = session.conn.clone();
            let handle = self.tokio_handle.clone();
            let activity = self.activity.clone();
            let title_name = info.hostname.clone();

            let bounds = Bounds::centered(None, size(px(860.0), px(600.0)), cx);
            let reg = self.registry.clone();
            let _ = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some(format!("Explorador QUIC — {}", title_name).into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |_, cx| cx.new(|cx| RemoteFilesWindow::new(info, conn, reg, handle, activity, cx)),
            );

            self.status_banner = format!("Explorador QUIC abierto para {}", title_name).into();
            cx.notify();
        }
    }

    fn open_multi_rdp_wall(&mut self, cx: &mut Context<Self>) {
        let mut ids: Vec<(String, Uuid)> = self
            .registry
            .iter()
            .map(|e| (e.info.hostname.clone(), *e.key()))
            .collect();
        ids.sort_by(|a, b| a.0.cmp(&b.0));
        let initial_ids: Vec<Uuid> = ids.into_iter().take(4).map(|(_, id)| id).collect();

        if initial_ids.is_empty() {
            self.status_banner = "Conecta al menos 1 equipo para abrir Multi-Control.".into();
            cx.notify();
            return;
        }

        let reg = self.registry.clone();
        let handle = self.tokio_handle.clone();
        let act = self.activity.clone();
        let count = initial_ids.len();
        let bounds = Bounds::centered(None, size(px(1440.0), px(900.0)), cx);
        let _ = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(format!("Remote Bridge — Multi-Control ({} pantallas)", count).into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| {
                cx.new(|cx| MultiRemoteDesktopWindow::new(reg, handle, act, initial_ids, window, cx))
            },
        );
        self.activity.push(
            ActivityLevel::Info,
            format!("Muro Multi-Control abierto ({} equipos simultáneos)", count),
        );
        self.status_banner = format!("Muro Multi-Control abierto con {} equipo(s)", count).into();
        cx.notify();
    }

    fn submit_peer_port_forward(&mut self, listen_client_id: Uuid, cx: &mut Context<Self>) {
        let Some(target_client_id) = self.peer_target_client else {
            self.status_banner = "Selecciona un dispositivo destino primero.".into();
            cx.notify();
            return;
        };
        let parsed = parse_direct_forward_spec(&self.peer_fwd_input);
        let (pref_listen, target_host, target_port) = match parsed {
            Ok(v) => v,
            Err(e) => {
                self.status_banner = format!("Formato P2P inválido: {}", e).into();
                cx.notify();
                return;
            }
        };
        let listen_port = pref_listen.unwrap_or(target_port);
        self.peer_fwd_input.clear();
        self.active_field = ActiveTextField::None;
        self.status_banner = format!(
            "Creando reenvío P2P :{} → {}:{}...",
            listen_port, target_host, target_port
        )
        .into();
        cx.notify();

        let reg = self.registry.clone();
        let rev = self.reverse_targets.clone();
        let pb = self.peer_bridges.clone();
        let act = self.activity.clone();
        let dirty = self.ui_dirty.clone();
        let status_out = self.async_status.clone();
        self.tokio_handle.spawn(async move {
            let msg = match start_peer_port_forward(
                reg,
                rev,
                pb,
                listen_client_id,
                listen_port,
                target_client_id,
                target_host,
                target_port,
                act,
                dirty,
            )
            .await
            {
                Ok(m) => m,
                Err(e) => format!("Error en reenvío P2P: {}", e),
            };
            if let Ok(mut st) = status_out.lock() {
                *st = Some(msg);
            }
        });
    }

    fn submit_peer_socks_proxy(&mut self, listen_client_id: Uuid, cx: &mut Context<Self>) {
        let Some(exit_client_id) = self.peer_target_client else {
            self.status_banner = "Selecciona un dispositivo de salida primero.".into();
            cx.notify();
            return;
        };
        let listen_port: u16 = match self.peer_socks_port_input.trim().parse() {
            Ok(p) if p > 0 => p,
            _ => {
                self.status_banner = "Ingresa un puerto SOCKS5 válido (ej. 1080).".into();
                cx.notify();
                return;
            }
        };
        self.active_field = ActiveTextField::None;
        self.status_banner = format!("Iniciando Proxy SOCKS5 P2P en :{}...", listen_port).into();
        cx.notify();

        let reg = self.registry.clone();
        let rev = self.reverse_targets.clone();
        let pb = self.peer_bridges.clone();
        let act = self.activity.clone();
        let dirty = self.ui_dirty.clone();
        let status_out = self.async_status.clone();
        self.tokio_handle.spawn(async move {
            let msg = match start_peer_socks_proxy(
                reg,
                rev,
                pb,
                listen_client_id,
                listen_port,
                exit_client_id,
                act,
                dirty,
            )
            .await
            {
                Ok(m) => m,
                Err(e) => format!("Error en Proxy P2P: {}", e),
            };
            if let Ok(mut st) = status_out.lock() {
                *st = Some(msg);
            }
        });
    }

    fn stop_peer_bridge(&mut self, bridge_id: u64, cx: &mut Context<Self>) {
        if let Some(entry) = self.peer_bridges.stop(bridge_id) {
            self.reverse_targets.remove(&bridge_id);
            let msg = format!(
                "Puente P2P #{} detenido ({} → {})",
                bridge_id, entry.listen_hostname, entry.target_hostname
            );
            self.activity.push(ActivityLevel::Info, msg.clone());
            self.status_banner = msg.into();
            cx.notify();
        }
    }

    pub(crate) fn copy_text(&mut self, tag: &'static str, text: String, cx: &mut Context<Self>) {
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
        let listener_failed = matches!(self.listener_state, ListenerState::Failed { .. });
        let mut clients: Vec<ClientSession> =
            self.registry.iter().map(|e| e.value().clone()).collect();
        clients.sort_by(|a, b| a.info.hostname.cmp(&b.info.hostname));
        let client_count = clients.len();

        let mut pending: Vec<protocol::ClientInfo> = self
            .pending_approvals
            .iter()
            .map(|e| e.value().info.clone())
            .collect();
        pending.sort_by(|a, b| a.hostname.cmp(&b.hostname));

        let token_str = self.auth_store.token();
        let token_for_copy = token_str.clone();
        let token_copied = self.copied_tag == Some("token");

        let fp_short = protocol::short_fingerprint(&self.cert_fingerprint);
        let fp_full = self.cert_fingerprint.clone();
        let fp_copied = self.copied_tag == Some("fp");

        let settings = self.settings_store.get();
        let log_count = self.activity.snapshot().len();
        let relay_snap = self.relay_manager.snapshot();
        let relay_is_on = relay_snap.active || relay_snap.connecting;
        let relay_input_focused = self.active_field == ActiveTextField::RelayUrl;
        let relay_url_display = if self.relay_url_input.is_empty() {
            if relay_input_focused {
                "https://bridge.tudominio.com▌".to_string()
            } else {
                "URL Relay (ej. https://bridge.midominio.com)".to_string()
            }
        } else if relay_input_focused {
            format!("{}▌", self.relay_url_input)
        } else {
            self.relay_url_input.clone()
        };
        let token_for_cmd = token_str.clone();

        div()
            .flex_shrink_0()
            .w(px(310.0))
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
                                            .child(format!("QUIC v{} • :{}", protocol::PROTOCOL_VERSION, self.listen_port)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .whitespace_nowrap()
                                    .px_2()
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
                            )
                            .child(
                                div()
                                    .id("btn-open-multi-wall")
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(if client_count > 0 {
                                        rgb(0x0284c7)
                                    } else {
                                        rgb(0x27272a)
                                    })
                                    .hover(|s| s.bg(rgb(0x0369a1)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.open_multi_rdp_wall(cx);
                                    }))
                                    .child("Multi"),
                            )
                            .child(
                                div()
                                    .id("btn-quit-server")
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(rgb(0x27272a))
                                    .hover(|s| s.bg(rgb(0x991b1b)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xd4d4d8))
                                    .on_click(cx.listener(|view, _, _, _cx| {
                                        view.tray.request_quit();
                                        #[cfg(not(target_os = "windows"))]
                                        std::process::exit(0);
                                    }))
                                    .child("Salir"),
                            ),
                    ),
            )
            .child(tailnet_card::render(
                &self.addresses,
                self.listen_port,
                self.copied_tag,
                cx,
            ))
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
                            .child("TOKEN Y HUELLA TLS"),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .px_2()
                            .py_1()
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
                                    .child(if token_copied { "OK" } else { "Copiar" }),
                            )
                            .child(
                                div()
                                    .id("regen-pairing-token")
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(0x27272a))
                                    .hover(|s| s.bg(rgb(0x92400e)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xfbbf24))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.regenerate_token(cx);
                                    }))
                                    .child("Nuevo"),
                            ),
                    )
                    .child(
                        div()
                            .id("copy-tls-fp")
                            .w_full()
                            .min_w(px(0.0))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(0x141418))
                            .border_1()
                            .border_color(rgb(0x27272a))
                            .hover(|s| s.border_color(rgb(0x3f3f46)))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_1()
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.copy_text("fp", fp_full.clone(), cx);
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .font_family(mono_font_name())
                                    .text_xs()
                                    .text_color(rgb(0xa1a1aa))
                                    .child(format!("TLS: {}", fp_short)),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .text_xs()
                                    .text_color(if fp_copied {
                                        rgb(0x34d399)
                                    } else {
                                        rgb(0x71717a)
                                    })
                                    .child(if fp_copied { "Copiada" } else { "SHA256" }),
                            ),
                    ),
            )
            .child(
                div()
                    .px_3()
                    .py_2p5()
                    .border_b_1()
                    .border_color(rgb(0x27272a))
                    .bg(rgb(0x0d1016))
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .w(px(7.0))
                                            .h(px(7.0))
                                            .rounded_full()
                                            .bg(if relay_snap.active {
                                                rgb(0x22c55e)
                                            } else if relay_snap.connecting {
                                                rgb(0xeab308)
                                            } else {
                                                rgb(0x52525b)
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(0x93c5fd))
                                            .child("URL PÚBLICA GLOBAL"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("btn-toggle-relay")
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(if relay_is_on {
                                        rgb(0x991b1b)
                                    } else {
                                        rgb(0x16a34a)
                                    })
                                    .hover(|s| s.bg(rgb(0x3f3f46)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.toggle_global_relay(cx);
                                    }))
                                    .child(if relay_is_on { "Detener" } else { "Publicar" }),
                            ),
                    )
                    .child(
                        div()
                            .id("relay-url-input")
                            .w_full()
                            .min_w(px(0.0))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(0x18181b))
                            .border_1()
                            .border_color(if relay_input_focused {
                                rgb(0x3b82f6)
                            } else {
                                rgb(0x27272a)
                            })
                            .cursor_text()
                            .font_family(mono_font_name())
                            .text_xs()
                            .truncate()
                            .text_color(if self.relay_url_input.is_empty() {
                                rgb(0x71717a)
                            } else {
                                rgb(0xe4e4e7)
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|view, _ev: &MouseDownEvent, window, cx| {
                                    view.active_field = ActiveTextField::RelayUrl;
                                    window.focus(&view.focus_handle, cx);
                                    cx.notify();
                                }),
                            )
                            .child(relay_url_display),
                    )
                    .when_some(relay_snap.public_url.clone(), |this, pub_url| {
                        let url_copy = pub_url.clone();
                        let cmd_copy = format!(
                            "./client --token {} {} .",
                            token_for_cmd, pub_url
                        );
                        let url_copied = self.copied_tag == Some("relay_url");
                        let cmd_copied = self.copied_tag == Some("relay_cmd");
                        this.child(
                            div()
                                .w_full()
                                .min_w(px(0.0))
                                .p_2()
                                .rounded_md()
                                .bg(rgb(0x06201a))
                                .border_1()
                                .border_color(rgb(0x166534))
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .w_full()
                                        .min_w(px(0.0))
                                        .truncate()
                                        .font_family(mono_font_name())
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::BOLD)
                                        .text_color(rgb(0x34d399))
                                        .child(pub_url),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .id("copy-public-url")
                                                .flex_1()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(if url_copied {
                                                    rgb(0x16a34a)
                                                } else {
                                                    rgb(0x18181b)
                                                })
                                                .hover(|s| s.bg(rgb(0x27272a)))
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_xs()
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(rgb(0xffffff))
                                                .on_click(cx.listener(move |view, _, _, cx| {
                                                    view.copy_text(
                                                        "relay_url",
                                                        url_copy.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child(if url_copied {
                                                    "¡Copiada!"
                                                } else {
                                                    "Copiar URL"
                                                }),
                                        )
                                        .child(
                                            div()
                                                .id("copy-public-cmd")
                                                .flex_1()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(if cmd_copied {
                                                    rgb(0x16a34a)
                                                } else {
                                                    rgb(0x0284c7)
                                                })
                                                .hover(|s| s.bg(rgb(0x0369a1)))
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_xs()
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(rgb(0xffffff))
                                                .on_click(cx.listener(move |view, _, _, cx| {
                                                    view.copy_text(
                                                        "relay_cmd",
                                                        cmd_copy.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child(if cmd_copied {
                                                    "¡Copiado!"
                                                } else {
                                                    "Copiar Comando"
                                                }),
                                        ),
                                ),
                        )
                    })
                    .when_some(relay_snap.last_error, |this, err| {
                        this.child(
                            div()
                                .w_full()
                                .min_w(px(0.0))
                                .truncate()
                                .text_xs()
                                .text_color(rgb(0xf87171))
                                .child(err),
                        )
                    }),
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
                                .child(if listener_failed {
                                    "Este servidor no puede recibir clientes ahora mismo."
                                } else {
                                    "Esperando conexiones de clientes..."
                                }),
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
                                    .child(self.mini_badge("REV", !client.reverse_forwards.is_empty()))
                                    .child(self.mini_badge("CLIP", client.clipboard_sync.is_some()))
                                    .child(self.mini_badge("CAM", client.cam_shutdown.is_some()))
                                    .child(self.mini_badge("MIC", client.mic_shutdown.is_some())),
                            )
                    })),
            )
            .child(
                div()
                    .px_3()
                    .py_2p5()
                    .border_t_1()
                    .border_color(rgb(0x27272a))
                    .bg(rgb(0x0d0d10))
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .child(self.setting_pill(
                                "set-tray",
                                "Bandeja",
                                settings.minimize_to_tray,
                                cx.listener(|view, _, _, cx| {
                                    let s = view.settings_store.update(|cfg| {
                                        cfg.minimize_to_tray = !cfg.minimize_to_tray;
                                    });
                                    view.status_banner = if s.minimize_to_tray {
                                        "Minimizar a bandeja activado al cerrar la ventana.".into()
                                    } else {
                                        "Cerrar la ventana detendrá el servidor.".into()
                                    };
                                    cx.notify();
                                }),
                            ))
                            .child(self.setting_pill(
                                "set-auto-socks",
                                "Auto-SOCKS",
                                settings.auto_start_socks,
                                cx.listener(|view, _, _, cx| {
                                    view.settings_store.update(|cfg| {
                                        cfg.auto_start_socks = !cfg.auto_start_socks;
                                    });
                                    cx.notify();
                                }),
                            ))
                            .child(self.setting_pill(
                                "set-auto-clip",
                                "Auto-Clip",
                                settings.auto_start_clipboard,
                                cx.listener(|view, _, _, cx| {
                                    view.settings_store.update(|cfg| {
                                        cfg.auto_start_clipboard = !cfg.auto_start_clipboard;
                                    });
                                    cx.notify();
                                }),
                            )),
                    )
                    .child(
                        div()
                            .id("toggle-audit-log")
                            .w_full()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(if self.show_activity_log {
                                rgb(0x1e3a5f)
                            } else {
                                rgb(0x18181b)
                            })
                            .border_1()
                            .border_color(rgb(0x27272a))
                            .hover(|s| s.border_color(rgb(0x3f3f46)))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0xd4d4d8))
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.show_activity_log = !view.show_activity_log;
                                cx.notify();
                            }))
                            .child("Registro de Actividad")
                            .child(
                                div()
                                    .px_1p5()
                                    .rounded_full()
                                    .bg(rgb(0x27272a))
                                    .text_color(rgb(0x38bdf8))
                                    .child(format!("{}", log_count)),
                            ),
                    ),
            )
    }

    fn setting_pill(
        &self,
        id: &'static str,
        label: &str,
        active: bool,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .flex_shrink_0()
            .whitespace_nowrap()
            .px_2()
            .py_0p5()
            .rounded_md()
            .bg(if active { rgb(0x064e3b) } else { rgb(0x18181b) })
            .border_1()
            .border_color(if active { rgb(0x166534) } else { rgb(0x27272a) })
            .cursor_pointer()
            .text_xs()
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(if active { rgb(0x34d399) } else { rgb(0x71717a) })
            .on_click(on_click)
            .child(label.to_string())
            .into_any_element()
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

    fn render_main_panel(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let listener_error = listener_error_message(&self.listener_state, self.listen_port);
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
                            .child(self.port_forward_card(
                                id,
                                &client.port_forwards,
                                &client.reverse_forwards,
                                cx,
                            )),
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
                                            .child("Control Remoto, Terminal PTY y Energía"),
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
                                        "Abrir Terminal PTY",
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
                    .child(self.peer_mesh_card(id, &client.info.hostname, cx))
            }
            None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .max_w(px(440.0))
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
                                .child("Selecciona un cliente en el panel izquierdo o inicia el cliente con `auto` para descubrir este servidor automáticamente por Tailscale o en tu LAN."),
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
            .when_some(listener_error, |this, message| {
                this.child(
                    div()
                        .m_5()
                        .mb_0()
                        .p_4()
                        .rounded_lg()
                        .bg(rgb(0x450a0a))
                        .border_1()
                        .border_color(rgb(0xb91c1c))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(rgb(0xfecaca))
                                .child("El servidor no está escuchando"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xfca5a5))
                                .child(message),
                        ),
                )
            })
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
            .when(self.show_activity_log, |this| {
                this.child(self.render_activity_drawer(cx))
            })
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
                            .bg(match self.listener_state {
                                ListenerState::Active { .. } => rgb(0x22c55e),
                                ListenerState::Starting => rgb(0xeab308),
                                ListenerState::Failed { .. } => rgb(0xef4444),
                            }),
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

    fn render_activity_drawer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let entries = self.activity.snapshot();
        div()
            .w_full()
            .h(px(190.0))
            .bg(rgb(0x0d0d10))
            .border_t_1()
            .border_color(rgb(0x27272a))
            .flex()
            .flex_col()
            .child(
                div()
                    .px_4()
                    .py_1p5()
                    .bg(rgb(0x141418))
                    .border_b_1()
                    .border_color(rgb(0x27272a))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0xe4e4e7))
                            .child(format!("Registro de Actividad ({} eventos)", entries.len())),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .id("btn-clear-audit")
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(0x27272a))
                                    .hover(|s| s.bg(rgb(0x3f3f46)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(0xd4d4d8))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.activity.clear();
                                        cx.notify();
                                    }))
                                    .child("Limpiar"),
                            )
                            .child(
                                div()
                                    .id("btn-close-audit")
                                    .px_2()
                                    .py_0p5()
                                    .rounded_sm()
                                    .bg(rgb(0x27272a))
                                    .hover(|s| s.bg(rgb(0x3f3f46)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .text_color(rgb(0xd4d4d8))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.show_activity_log = false;
                                        cx.notify();
                                    }))
                                    .child("Cerrar"),
                            ),
                    ),
            )
            .child(
                div()
                    .id("audit-log-scroll")
                    .flex_1()
                    .w_full()
                    .overflow_y_scroll()
                    .px_4()
                    .py_2()
                    .font_family(mono_font_name())
                    .text_xs()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(entries.into_iter().map(|ev| {
                        let col = match ev.level {
                            ActivityLevel::Info => rgb(0xa1a1aa),
                            ActivityLevel::Success => rgb(0x34d399),
                            ActivityLevel::Warn => rgb(0xfbbf24),
                            ActivityLevel::Error => rgb(0xf87171),
                        };
                        div()
                            .w_full()
                            .min_w(px(0.0))
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(rgb(0x52525b))
                                    .child(ev.time),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_color(col)
                                    .child(ev.message),
                            )
                    })),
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
                            .child("Archivos (WebDAV y Transferencia QUIC Directa)"),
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
                    .flex_wrap()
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
                            .min_w(px(140.0))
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
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("open-quic-explorer")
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
                                        view.open_files_window(client_id, cx);
                                    }))
                                    .child("Explorador QUIC"),
                            )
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
        reverse_forwards: &[ReverseForwardEntry],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        const DIRECT_PRESETS: &[u16] = &[3000, 5173, 8000, 8080, 5432, 6379];
        const REVERSE_PRESETS: &[u16] = &[11434, 3000, 8080];
        let total_active = forwards.len() + reverse_forwards.len();
        let forwards_owned: Vec<PortForwardEntry> = forwards.to_vec();
        let reverse_owned: Vec<ReverseForwardEntry> = reverse_forwards.to_vec();

        let fwd_focused = self.active_field == ActiveTextField::CustomForward;
        let input_placeholder = if self.custom_fwd_input.is_empty() {
            if fwd_focused {
                "Escribe puerto o host:puerto (ej. 8080, 10.0.0.5:5432, 9000->80)▌".to_string()
            } else {
                "Clic aquí para puerto personalizado (ej. 8080, 10.0.0.5:5432 o 11434)".to_string()
            }
        } else if fwd_focused {
            format!("{}▌", self.custom_fwd_input)
        } else {
            self.custom_fwd_input.clone()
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
                            .child("Reenvío de Puertos TCP (Directo y Reverso)"),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(if total_active > 0 {
                                rgb(0x064e3b)
                            } else {
                                rgb(0x27272a)
                            })
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if total_active > 0 {
                                rgb(0x34d399)
                            } else {
                                rgb(0x71717a)
                            })
                            .child(if total_active == 1 {
                                "1 activo".to_string()
                            } else {
                                format!("{} activos", total_active)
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
                            .child("Cliente→Srv:"),
                    )
                    .children(DIRECT_PRESETS.iter().copied().map(|port| {
                        let already = forwards_owned
                            .iter()
                            .any(|f| f.remote_host == "127.0.0.1" && f.remote_port == port);
                        div()
                            .id(SharedString::from(format!("fwd-preset-{}", port)))
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(if already { rgb(0x064e3b) } else { rgb(0x27272a) })
                            .hover(|s| s.bg(rgb(0x3f3f46)))
                            .cursor_pointer()
                            .font_family(mono_font_name())
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if already { rgb(0x34d399) } else { rgb(0xe4e4e7) })
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.add_direct_port_forward(
                                    client_id,
                                    "127.0.0.1".to_string(),
                                    port,
                                    None,
                                    cx,
                                );
                            }))
                            .child(if already {
                                format!("✓ :{}", port)
                            } else {
                                format!("+ :{}", port)
                            })
                    }))
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .pl_2()
                            .text_xs()
                            .text_color(rgb(0x71717a))
                            .child("Srv→Cliente:"),
                    )
                    .children(REVERSE_PRESETS.iter().copied().map(|port| {
                        let already = reverse_owned.iter().any(|f| f.local_server_port == port);
                        div()
                            .id(SharedString::from(format!("rev-preset-{}", port)))
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px_2()
                            .py_0p5()
                            .rounded_md()
                            .bg(if already { rgb(0x312e81) } else { rgb(0x27272a) })
                            .hover(|s| s.bg(rgb(0x3f3f46)))
                            .cursor_pointer()
                            .font_family(mono_font_name())
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if already { rgb(0xa5b4fc) } else { rgb(0xe4e4e7) })
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.add_reverse_port_forward(client_id, port, port, cx);
                            }))
                            .child(format!("⇄ :{}", port))
                    })),
            )
            .child(
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .id("custom-fwd-input")
                            .flex_1()
                            .min_w(px(0.0))
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(0x09090b))
                            .border_1()
                            .border_color(if fwd_focused {
                                rgb(0x3b82f6)
                            } else {
                                rgb(0x27272a)
                            })
                            .cursor_text()
                            .font_family(mono_font_name())
                            .text_xs()
                            .truncate()
                            .text_color(if self.custom_fwd_input.is_empty() {
                                rgb(0x71717a)
                            } else {
                                rgb(0xffffff)
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|view, _ev: &MouseDownEvent, window, cx| {
                                    view.active_field = ActiveTextField::CustomForward;
                                    window.focus(&view.focus_handle, cx);
                                    cx.notify();
                                }),
                            )
                            .child(input_placeholder),
                    )
                    .child(
                        div()
                            .id("btn-add-direct-fwd")
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(0x0284c7))
                            .hover(|s| s.bg(rgb(0x0369a1)))
                            .cursor_pointer()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0xffffff))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.submit_custom_direct_forward(client_id, cx);
                            }))
                            .child("+ Directo"),
                    )
                    .child(
                        div()
                            .id("btn-add-reverse-fwd")
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px_2p5()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(0x4f46e5))
                            .hover(|s| s.bg(rgb(0x4338ca)))
                            .cursor_pointer()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0xffffff))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.submit_custom_reverse_forward(client_id, cx);
                            }))
                            .child("⇄ Reverso"),
                    ),
            )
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
                                "127.0.0.1:{}  →  {}:{}",
                                fwd.local_port, fwd.remote_host, fwd.remote_port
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
            .children(reverse_owned.into_iter().map(|rfwd| {
                let rfwd_id = rfwd.id;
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
                    .bg(rgb(0x0e0d1a))
                    .border_1()
                    .border_color(rgb(0x312e81))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .font_family(mono_font_name())
                            .text_xs()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0xa5b4fc))
                            .child(format!(
                                "REVERSO: cliente:{}  →  servidor 127.0.0.1:{}",
                                rfwd.remote_listen_port, rfwd.local_server_port
                            )),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("rev-stop-{}", rfwd_id)))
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
                                view.remove_reverse_forward(client_id, rfwd_id, cx);
                            }))
                            .child("Detener"),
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

    fn peer_mesh_card(
        &mut self,
        client_id: Uuid,
        client_hostname: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut peers: Vec<(Uuid, String)> = self
            .registry
            .iter()
            .filter(|e| *e.key() != client_id)
            .map(|e| (*e.key(), e.info.hostname.clone()))
            .collect();
        peers.sort_by(|a, b| a.1.cmp(&b.1));

        if let Some(sel) = self.peer_target_client {
            if sel == client_id || !peers.iter().any(|(pid, _)| *pid == sel) {
                self.peer_target_client = peers.first().map(|(pid, _)| *pid);
            }
        } else {
            self.peer_target_client = peers.first().map(|(pid, _)| *pid);
        }

        let selected_peer = self.peer_target_client;
        let selected_peer_name = selected_peer
            .and_then(|pid| peers.iter().find(|(id, _)| *id == pid).map(|(_, n)| n.clone()))
            .unwrap_or_else(|| "Ninguno".to_string());

        let active_bridges = self.peer_bridges.list_summaries();
        let fwd_focused = self.active_field == ActiveTextField::PeerForward;
        let socks_focused = self.active_field == ActiveTextField::PeerSocksPort;
        let fwd_placeholder = if self.peer_fwd_input.is_empty() {
            if fwd_focused {
                "|".to_string()
            } else {
                "8080->127.0.0.1:8080 o 5432".to_string()
            }
        } else if fwd_focused {
            format!("{}|", self.peer_fwd_input)
        } else {
            self.peer_fwd_input.clone()
        };
        let socks_placeholder = if self.peer_socks_port_input.is_empty() {
            if socks_focused {
                "|".to_string()
            } else {
                "1080".to_string()
            }
        } else if socks_focused {
            format!("{}|", self.peer_socks_port_input)
        } else {
            self.peer_socks_port_input.clone()
        };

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
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::BOLD)
                            .text_color(rgb(0xf4f4f5))
                            .child("Puentes entre Dispositivos (Multi-Device Mesh)"),
                    )
                    .child(
                        div()
                            .id("btn-mesh-multi-wall")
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
                                view.open_multi_rdp_wall(cx);
                            }))
                            .child("Abrir Multi-Control (4 Pantallas)"),
                    ),
            )
            .when(peers.is_empty(), |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x71717a))
                        .child("Conecta 2 o más dispositivos para copiar archivos entre ellos, crear reenvíos de puertos P2P o enrutar tráfico por Proxy SOCKS5 entre dispositivos."),
                )
            })
            .when(!peers.is_empty(), |this| {
                this.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xa1a1aa))
                                .child(format!("Desde {} hacia:", client_hostname)),
                        )
                        .children(peers.into_iter().map(|(pid, pname)| {
                            let active = selected_peer == Some(pid);
                            div()
                                .id(SharedString::from(format!("mesh-dst-{}", pid)))
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(if active { rgb(0x0284c7) } else { rgb(0x27272a) })
                                .hover(|s| s.bg(if active { rgb(0x0369a1) } else { rgb(0x3f3f46) }))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(0xffffff))
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.peer_target_client = Some(pid);
                                    cx.notify();
                                }))
                                .child(pname)
                        })),
                )
                .child(
                    // Peer Port Forward row
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("peer-fwd-input")
                                .flex_1()
                                .min_w(px(0.0))
                                .px_3()
                                .py_1p5()
                                .rounded_lg()
                                .bg(rgb(0x09090b))
                                .border_1()
                                .border_color(if fwd_focused {
                                    rgb(0x38bdf8)
                                } else {
                                    rgb(0x27272a)
                                })
                                .cursor_text()
                                .font_family(mono_font_name())
                                .text_xs()
                                .truncate()
                                .text_color(if self.peer_fwd_input.is_empty() {
                                    rgb(0x71717a)
                                } else {
                                    rgb(0xffffff)
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|view, _ev: &MouseDownEvent, window, cx| {
                                        view.active_field = ActiveTextField::PeerForward;
                                        window.focus(&view.focus_handle, cx);
                                        cx.notify();
                                    }),
                                )
                                .child(fwd_placeholder),
                        )
                        .child(
                            div()
                                .id("btn-start-peer-fwd")
                                .flex_shrink_0()
                                .px_2p5()
                                .py_1p5()
                                .rounded_md()
                                .bg(rgb(0x0284c7))
                                .hover(|s| s.bg(rgb(0x0369a1)))
                                .cursor_pointer()
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(0xffffff))
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.submit_peer_port_forward(client_id, cx);
                                }))
                                .child(format!("Puerto → {}", selected_peer_name)),
                        ),
                )
                .child(
                    // Peer SOCKS5 Proxy row
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xa1a1aa))
                                .child("Puerto SOCKS5 local:"),
                        )
                        .child(
                            div()
                                .id("peer-socks-input")
                                .w(px(90.0))
                                .px_2p5()
                                .py_1p5()
                                .rounded_lg()
                                .bg(rgb(0x09090b))
                                .border_1()
                                .border_color(if socks_focused {
                                    rgb(0x22c55e)
                                } else {
                                    rgb(0x27272a)
                                })
                                .cursor_text()
                                .font_family(mono_font_name())
                                .text_xs()
                                .text_color(rgb(0xffffff))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|view, _ev: &MouseDownEvent, window, cx| {
                                        view.active_field = ActiveTextField::PeerSocksPort;
                                        window.focus(&view.focus_handle, cx);
                                        cx.notify();
                                    }),
                                )
                                .child(socks_placeholder),
                        )
                        .child(
                            div()
                                .id("btn-start-peer-socks")
                                .flex_shrink_0()
                                .px_2p5()
                                .py_1p5()
                                .rounded_md()
                                .bg(rgb(0x16a34a))
                                .hover(|s| s.bg(rgb(0x15803d)))
                                .cursor_pointer()
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(0xffffff))
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.submit_peer_socks_proxy(client_id, cx);
                                }))
                                .child(format!("Proxy SOCKS5 vía {}", selected_peer_name)),
                        ),
                )
            })
            .children(active_bridges.into_iter().map(|b| {
                let bid = b.id;
                let desc = match b.kind {
                    protocol::PeerBridgeKind::PortForward {
                        target_host,
                        target_port,
                    } => format!(
                        "TCP {}:{}  →  {} ({}:{})",
                        b.listen_hostname, b.listen_port, b.target_hostname, target_host, target_port
                    ),
                    protocol::PeerBridgeKind::Socks5Proxy => format!(
                        "SOCKS5 {}:{}  →  salida por {}",
                        b.listen_hostname, b.listen_port, b.target_hostname
                    ),
                };
                div()
                    .w_full()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .bg(rgb(0x09090b))
                    .border_1()
                    .border_color(rgb(0x27272a))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .font_family(mono_font_name())
                            .text_xs()
                            .text_color(rgb(0x34d399))
                            .child(desc),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("stop-pbridge-{}", bid)))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(0x7f1d1d))
                            .hover(|s| s.bg(rgb(0x991b1b)))
                            .cursor_pointer()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(rgb(0xffffff))
                            .on_click(cx.listener(move |view, _, _, cx| {
                                view.stop_peer_bridge(bid, cx);
                            }))
                            .child("Detener"),
                    )
            }))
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
            .id("dashboard-root")
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_hidden()
            .font_family(system_font_name())
            .text_color(rgb(0xffffff))
            .flex()
            .flex_row()
            .on_key_down(cx.listener(|view, ev: &KeyDownEvent, _, cx| {
                let active = view.active_field;
                if active == ActiveTextField::None {
                    return;
                }
                let mods = ev.keystroke.modifiers;
                let key = ev.keystroke.key.to_lowercase();
                if (mods.control || mods.platform) && key == "v" {
                    if let Some(text) = cx.read_from_clipboard().and_then(|i| i.text()) {
                        let clean = text.trim();
                        match active {
                            ActiveTextField::CustomForward => view.custom_fwd_input.push_str(clean),
                            ActiveTextField::RelayUrl => view.relay_url_input.push_str(clean),
                            ActiveTextField::PeerForward => view.peer_fwd_input.push_str(clean),
                            ActiveTextField::PeerSocksPort => {
                                view.peer_socks_port_input.push_str(clean)
                            }
                            ActiveTextField::None => {}
                        }
                        cx.notify();
                    }
                    return;
                }
                match key.as_str() {
                    "enter" | "return" => match active {
                        ActiveTextField::CustomForward => {
                            if let Some(id) = view.selected_client {
                                view.submit_custom_direct_forward(id, cx);
                            }
                        }
                        ActiveTextField::RelayUrl => {
                            view.active_field = ActiveTextField::None;
                            view.toggle_global_relay(cx);
                        }
                        ActiveTextField::PeerForward => {
                            if let Some(id) = view.selected_client {
                                view.submit_peer_port_forward(id, cx);
                            }
                        }
                        ActiveTextField::PeerSocksPort => {
                            if let Some(id) = view.selected_client {
                                view.submit_peer_socks_proxy(id, cx);
                            }
                        }
                        ActiveTextField::None => {}
                    },
                    "backspace" => {
                        match active {
                            ActiveTextField::CustomForward => {
                                view.custom_fwd_input.pop();
                            }
                            ActiveTextField::RelayUrl => {
                                view.relay_url_input.pop();
                            }
                            ActiveTextField::PeerForward => {
                                view.peer_fwd_input.pop();
                            }
                            ActiveTextField::PeerSocksPort => {
                                view.peer_socks_port_input.pop();
                            }
                            ActiveTextField::None => {}
                        }
                        cx.notify();
                    }
                    "escape" => {
                        view.active_field = ActiveTextField::None;
                        cx.notify();
                    }
                    _ => {
                        if !mods.control && !mods.alt && !mods.platform {
                            if let Some(ref kc) = ev.keystroke.key_char {
                                if !kc.chars().any(|c| c.is_control()) {
                                    match active {
                                        ActiveTextField::CustomForward
                                            if view.custom_fwd_input.len() < 64 =>
                                        {
                                            view.custom_fwd_input.push_str(kc);
                                            cx.notify();
                                        }
                                        ActiveTextField::RelayUrl
                                            if view.relay_url_input.len() < 180 =>
                                        {
                                            view.relay_url_input.push_str(kc);
                                            cx.notify();
                                        }
                                        ActiveTextField::PeerForward
                                            if view.peer_fwd_input.len() < 64 =>
                                        {
                                            view.peer_fwd_input.push_str(kc);
                                            cx.notify();
                                        }
                                        ActiveTextField::PeerSocksPort
                                            if view.peer_socks_port_input.len() < 5
                                                && kc.chars().all(|c| c.is_ascii_digit()) =>
                                        {
                                            view.peer_socks_port_input.push_str(kc);
                                            cx.notify();
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                }
            }))
            .child(self.render_sidebar(cx))
            .child(self.render_main_panel(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_direct_and_reverse_forward_specs() {
        assert_eq!(
            parse_direct_forward_spec("8080").unwrap(),
            (None, "127.0.0.1".to_string(), 8080)
        );
        assert_eq!(
            parse_direct_forward_spec("10.0.0.5:5432").unwrap(),
            (None, "10.0.0.5".to_string(), 5432)
        );
        assert_eq!(
            parse_direct_forward_spec("9000->internal.corp:443").unwrap(),
            (Some(9000), "internal.corp".to_string(), 443)
        );
        assert_eq!(parse_reverse_forward_spec("11434").unwrap(), (11434, 11434));
        assert_eq!(parse_reverse_forward_spec("8080->9090").unwrap(), (8080, 9090));
    }
}
