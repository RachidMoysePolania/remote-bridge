use dashmap::{mapref::one::RefMut, DashMap};
use gpui::RenderImage;
use image::{Frame, RgbaImage};
use protocol::{ClientInfo, SystemTelemetry};
use quinn::Connection;
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc::Sender, oneshot, watch};
use uuid::Uuid;

pub const MAX_VIDEO_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_TERMINAL_MSG_BYTES: usize = 1024 * 1024;
pub const MAX_TERMINAL_LINES: usize = 2000;
pub const MAX_CLIPBOARD_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TELEMETRY_BYTES: usize = 64 * 1024;
pub const MAX_UPLOAD_ACK_BYTES: usize = 64 * 1024;
pub const MAX_FILE_LIST_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_AUDIO_PACKET_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_ACTIVITY_ENTRIES: usize = 200;
pub const UPLOAD_CHUNK_SIZE: usize = 64 * 1024;
pub const APP_ICON_PNG: &[u8] = include_bytes!("../../assets/icon.png");

pub fn hash_str(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in s.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub fn format_bytes(bytes: u64) -> String {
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

/// Decodifica JPEG directamente a BGRA en una sola pasada SIMD con zune-jpeg
pub fn decode_jpeg_to_bgra(jpeg_bytes: &[u8]) -> Option<RgbaImage> {
    use zune_jpeg::zune_core::{
        bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions,
    };
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::BGRA);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(jpeg_bytes), options);
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    RgbaImage::from_raw(info.width as u32, info.height as u32, pixels)
}

pub fn load_app_icon_image() -> Option<Arc<RenderImage>> {
    let dyn_img = image::load_from_memory_with_format(APP_ICON_PNG, image::ImageFormat::Png).ok()?;
    let mut rgba: RgbaImage = dyn_img.to_rgba8();
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new(vec![Frame::new(rgba)])))
}

#[derive(Clone)]
pub struct PortForwardEntry {
    pub id: u64,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
    pub shutdown_tx: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct ReverseForwardEntry {
    pub id: u64,
    pub local_server_port: u16,
    pub remote_listen_port: u16,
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

#[derive(Clone, Debug)]
pub enum ReverseTarget {
    /// Forward incoming client connections to a local TCP port on the Server host
    LocalServerPort(u16),
    /// Device-to-Device TCP Port Forward: Device A listen_port -> Device B remote_host:remote_port
    PeerPort {
        target_client_id: Uuid,
        remote_host: String,
        remote_port: u16,
    },
    /// Device-to-Device SOCKS5 Proxy: Device A listen_port -> SOCKS5 egress via Device B
    PeerSocksProxy { target_client_id: Uuid },
}

#[derive(Clone)]
pub struct PeerBridgeEntry {
    pub id: u64,
    pub listen_client_id: Uuid,
    pub listen_hostname: String,
    pub listen_port: u16,
    pub target_client_id: Uuid,
    pub target_hostname: String,
    pub kind: protocol::PeerBridgeKind,
    pub shutdown_tx: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct PeerBridgeManager {
    pub entries: Arc<DashMap<u64, PeerBridgeEntry>>,
    next_id: Arc<AtomicU64>,
}

impl PeerBridgeManager {
    pub fn new() -> Self {
        Self {
            entries: Arc::new(DashMap::new()),
            next_id: Arc::new(AtomicU64::new(10_000)),
        }
    }

    pub fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn list_summaries(&self) -> Vec<protocol::PeerBridgeSummary> {
        let mut out: Vec<protocol::PeerBridgeSummary> = self
            .entries
            .iter()
            .map(|e| {
                let v = e.value();
                protocol::PeerBridgeSummary {
                    id: v.id,
                    listen_client_id: v.listen_client_id,
                    listen_hostname: v.listen_hostname.clone(),
                    listen_port: v.listen_port,
                    target_client_id: v.target_client_id,
                    target_hostname: v.target_hostname.clone(),
                    kind: v.kind.clone(),
                }
            })
            .collect();
        out.sort_by_key(|b| b.id);
        out
    }

    pub fn stop(&self, id: u64) -> Option<PeerBridgeEntry> {
        let (_, entry) = self.entries.remove(&id)?;
        let _ = entry.shutdown_tx.send(true);
        Some(entry)
    }

    pub fn stop_for_client(&self, client_id: Uuid) {
        let to_remove: Vec<u64> = self
            .entries
            .iter()
            .filter(|e| e.listen_client_id == client_id || e.target_client_id == client_id)
            .map(|e| *e.key())
            .collect();
        for id in to_remove {
            self.stop(id);
        }
    }
}

pub type PendingRegistry = Arc<DashMap<Uuid, PendingApproval>>;
pub type ReverseTargetMap = Arc<DashMap<u64, ReverseTarget>>;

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
    pub reverse_forwards: Vec<ReverseForwardEntry>,
    pub clipboard_sync: Option<ClipboardSyncHandle>,
}

pub type ClientRegistry = Arc<DashMap<Uuid, ClientSession>>;

/// The client's session, only while `conn` is still its connection. A client that reconnects gets a
/// new session under the same ID, and work left over from the old connection must not change it.
pub fn session_on<'a>(
    registry: &'a ClientRegistry,
    client_id: Uuid,
    conn: &Connection,
) -> Option<RefMut<'a, Uuid, ClientSession>> {
    registry
        .get_mut(&client_id)
        .filter(|session| session.conn.stable_id() == conn.stable_id())
}

#[derive(Clone)]
pub struct FramePacket {
    pub width: u32,
    pub height: u32,
    pub monitor_index: u8,
    pub monitor_count: u8,
    pub image: Arc<RenderImage>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ActivityLevel {
    Info,
    Success,
    Warn,
    Error,
}

#[derive(Clone)]
pub struct ActivityEntry {
    pub time: String,
    pub level: ActivityLevel,
    pub message: String,
}

#[derive(Clone)]
pub struct ActivityLog {
    entries: Arc<Mutex<VecDeque<ActivityEntry>>>,
    ui_dirty: Arc<AtomicBool>,
}

impl ActivityLog {
    pub fn new(ui_dirty: Arc<AtomicBool>) -> Self {
        Self {
            entries: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_ACTIVITY_ENTRIES))),
            ui_dirty,
        }
    }

    pub fn push(&self, level: ActivityLevel, message: impl Into<String>) {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let h = (secs / 3600) % 24;
        let m = (secs / 60) % 60;
        let s = secs % 60;
        let time = format!("{:02}:{:02}:{:02}", h, m, s);

        if let Ok(mut q) = self.entries.lock() {
            if q.len() >= MAX_ACTIVITY_ENTRIES {
                q.pop_front();
            }
            q.push_back(ActivityEntry {
                time,
                level,
                message: message.into(),
            });
        }
        self.ui_dirty.store(true, Ordering::Release);
    }

    pub fn snapshot(&self) -> Vec<ActivityEntry> {
        self.entries
            .lock()
            .map(|q| q.iter().rev().cloned().collect())
            .unwrap_or_default()
    }

    pub fn clear(&self) {
        if let Ok(mut q) = self.entries.lock() {
            q.clear();
        }
        self.ui_dirty.store(true, Ordering::Release);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerSettings {
    pub listen_port: u16,
    pub minimize_to_tray: bool,
    pub auto_start_socks: bool,
    pub auto_start_clipboard: bool,
    pub relay_url: String,
    pub relay_secret: String,
    pub auto_start_relay: bool,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            listen_port: 4433,
            minimize_to_tray: true,
            auto_start_socks: false,
            auto_start_clipboard: false,
            relay_url: std::env::var("REMOTE_BRIDGE_RELAY").unwrap_or_default(),
            relay_secret: std::env::var("REMOTE_BRIDGE_RELAY_SECRET").unwrap_or_default(),
            auto_start_relay: false,
        }
    }
}

/// Estado real del puerto QUIC, para que la interfaz no anuncie un servidor que no escucha.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenerState {
    Starting,
    Active { lan_discovery: bool },
    Failed { port_in_use: bool, detail: String },
}

#[derive(Clone)]
pub struct ListenerStatus {
    state: Arc<Mutex<ListenerState>>,
    ui_dirty: Arc<AtomicBool>,
}

impl ListenerStatus {
    pub fn new(ui_dirty: Arc<AtomicBool>) -> Self {
        Self {
            state: Arc::new(Mutex::new(ListenerState::Starting)),
            ui_dirty,
        }
    }

    pub fn get(&self) -> ListenerState {
        self.state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(ListenerState::Starting)
    }

    pub fn set(&self, state: ListenerState) {
        if let Ok(mut g) = self.state.lock() {
            *g = state;
        }
        self.ui_dirty.store(true, Ordering::Release);
    }
}

pub struct SettingsStore {
    settings: Mutex<ServerSettings>,
    path: Option<PathBuf>,
}

impl SettingsStore {
    pub fn load_or_default(data_dir: Option<PathBuf>) -> Self {
        let path = data_dir.map(|d| d.join("settings.json"));
        let settings = path
            .as_ref()
            .and_then(|p| fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<ServerSettings>(&s).ok())
            .unwrap_or_default();
        Self {
            settings: Mutex::new(settings),
            path,
        }
    }

    pub fn get(&self) -> ServerSettings {
        self.settings
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn update<F: FnOnce(&mut ServerSettings)>(&self, f: F) -> ServerSettings {
        let updated = if let Ok(mut g) = self.settings.lock() {
            f(&mut g);
            g.clone()
        } else {
            ServerSettings::default()
        };
        if let Some(ref p) = self.path {
            if let Some(parent) = p.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(json) = serde_json::to_string_pretty(&updated) {
                let _ = fs::write(p, json);
            }
        }
        updated
    }
}
