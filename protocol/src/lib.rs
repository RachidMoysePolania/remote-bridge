pub mod relay;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const PROTOCOL_VERSION: u32 = 2;
pub const DISCOVERY_PORT: u16 = 4434;
pub const DISCOVERY_MAGIC: &[u8] = b"REMOTE_BRIDGE_DISCOVER_V1";

pub const SERVER_CERT_DER: &[u8] = include_bytes!("../certs/cert.der");

pub fn cert_fingerprint_sha256(cert_der: &[u8]) -> String {
    let digest = Sha256::digest(cert_der);
    digest
        .iter()
        .map(|b| format!("{:02X}", b))
        .collect::<Vec<_>>()
        .join(":")
}

pub fn short_fingerprint(fp: &str) -> String {
    if fp.len() <= 23 {
        fp.to_string()
    } else {
        format!("{}…{}", &fp[..11], &fp[fp.len() - 8..])
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct LanDiscoveryReply {
    pub hostname: String,
    pub quic_port: u16,
    pub cert_fingerprint: String,
    pub protocol_version: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ClientInfo {
    pub id: Uuid,
    pub hostname: String,
    pub os: String,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum ControlMessage {
    Register(ClientInfo),
    Registered {
        assigned_session: u64,
    },
    RegisterWithToken {
        info: ClientInfo,
        token: Option<String>,
    },
    Rejected {
        reason: String,
    },
    RegisterV2 {
        protocol_version: u32,
        info: ClientInfo,
        token: Option<String>,
    },
    RegisterController {
        protocol_version: u32,
        device_name: String,
        os: String,
        token: String,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct RemoteClientSummary {
    pub id: Uuid,
    pub hostname: String,
    pub os: String,
    pub rtt_ms: u64,
    pub telemetry: Option<SystemTelemetry>,
    pub socks_active: bool,
    pub clipboard_active: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum PeerBridgeKind {
    PortForward {
        target_host: String,
        target_port: u16,
    },
    Socks5Proxy,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PeerBridgeSummary {
    pub id: u64,
    pub listen_client_id: Uuid,
    pub listen_hostname: String,
    pub listen_port: u16,
    pub target_client_id: Uuid,
    pub target_hostname: String,
    pub kind: PeerBridgeKind,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum ControllerRequest {
    ListClients,
    Power {
        target_id: Uuid,
        cmd: PowerCommand,
    },
    FileList {
        target_id: Uuid,
        rel_path: String,
    },
    FileDownload {
        target_id: Uuid,
        rel_path: String,
    },
    FileUpload {
        target_id: Uuid,
        rel_dir: String,
        filename: String,
        size: u64,
    },
    Terminal {
        target_id: Uuid,
    },
    RemoteDesktop {
        target_id: Uuid,
    },
    ClipboardPush {
        target_id: Uuid,
        text: String,
    },
    CopyFileBetween {
        source_client_id: Uuid,
        source_rel_path: String,
        dest_client_id: Uuid,
        dest_rel_dir: String,
    },
    StartPeerPortForward {
        listen_client_id: Uuid,
        listen_port: u16,
        target_client_id: Uuid,
        target_host: String,
        target_port: u16,
    },
    StartPeerSocksProxy {
        listen_client_id: Uuid,
        listen_port: u16,
        exit_client_id: Uuid,
    },
    StopPeerBridge {
        bridge_id: u64,
    },
    ListPeerBridges,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum ControllerResponse {
    Clients(Vec<RemoteClientSummary>),
    FileList(FileListResponse),
    PeerBridges(Vec<PeerBridgeSummary>),
    Ok(String),
    Err(String),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerCommand {
    LockScreen,
    WakeDisplay,
    Sleep,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct SystemTelemetry {
    pub cpu_percent: f32,
    pub mem_used_mb: u64,
    pub mem_total_mb: u64,
    pub disk_free_gb: u64,
    pub disk_total_gb: u64,
    pub battery_percent: Option<u8>,
    pub charging: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum ClipboardMessage {
    Text(String),
}

#[derive(Serialize, Deserialize, Debug)]
pub enum FileUploadAck {
    Ok { saved_path: String, bytes: u64 },
    Err(String),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_secs: u64,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum FileListResponse {
    Ok {
        rel_path: String,
        entries: Vec<FileEntry>,
    },
    Err(String),
}

#[derive(Serialize, Deserialize, Debug)]
pub enum FileDownloadMeta {
    Ok { filename: String, size: u64 },
    Err(String),
}

#[derive(Serialize, Deserialize, Debug)]
pub enum ClientStreamRequest {
    ReverseConnect { tunnel_id: u64 },
}

#[derive(Serialize, Deserialize, Debug)]
pub enum StreamRequest {
    SocksConnect { host: String, port: u16 },
    FileSystem,
    RemoteDesktop,
    VirtualCamera,
    VirtualMicrophone,
    Terminal,
    ClipboardSync,
    FileUpload { filename: String, size: u64 },
    Telemetry,
    PowerAction(PowerCommand),
    FileList { rel_path: String },
    FileDownload { rel_path: String },
    FileUploadTo {
        rel_dir: String,
        filename: String,
        size: u64,
    },
    ReversePortForward {
        tunnel_id: u64,
        remote_listen_port: u16,
    },
    RemoteAudio,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum TerminalInput {
    Command(String),
    Interrupt,
    RawBytes(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

#[derive(Serialize, Deserialize, Debug)]
pub enum TerminalOutput {
    Ready { shell: String, cwd: String },
    Stdout(String),
    Stderr(String),
    Exited(Option<i32>),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RdpQuality {
    High,
    Balanced,
    Low,
    Auto,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct DirtyTile {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub jpeg_data: Vec<u8>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub monitor_index: u8,
    pub monitor_count: u8,
    pub jpeg_data: Vec<u8>,
    pub tiles: Vec<DirtyTile>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
pub enum MouseBtn {
    Left,
    Right,
    Middle,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
pub enum SpecialKey {
    Return,
    Backspace,
    Tab,
    Escape,
    Delete,
    Space,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
pub enum RemoteShortcut {
    Copy,
    Paste,
    Cut,
    SelectAll,
    Undo,
    SwitchApp,
    SpotlightOrStart,
    CloseWindow,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum InputEvent {
    MouseMove {
        x_norm: f32,
        y_norm: f32,
    },
    MouseDown {
        button: MouseBtn,
    },
    MouseUp {
        button: MouseBtn,
    },
    MouseScroll {
        delta_x: f32,
        delta_y: f32,
    },
    KeyPress {
        key_char: char,
    },
    SpecialKeyPress {
        key: SpecialKey,
    },
    Shortcut(RemoteShortcut),
    PasteText {
        text: String,
    },
    KeyCombo {
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
        key_char: char,
    },
    SwitchMonitor(u8),
    SetQuality(RdpQuality),
}

#[derive(Serialize, Deserialize, Debug)]
pub struct CameraPacket {
    pub width: u32,
    pub height: u32,
    pub jpeg_data: Vec<u8>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct AudioPacket {
    pub sample_rate: u32,
    pub samples: Vec<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cert_fingerprint_is_64_hex_chars_with_colons() {
        let fp = cert_fingerprint_sha256(SERVER_CERT_DER);
        assert_eq!(fp.len(), 32 * 3 - 1);
        assert!(fp.chars().all(|c| c.is_ascii_hexdigit() || c == ':'));
    }
}
