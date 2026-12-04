use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const SERVER_CERT_DER: &[u8] = include_bytes!("../certs/cert.der");

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct ClientInfo {
    pub id: Uuid,
    pub hostname: String,
    pub os: String,
}

#[derive(Serialize, Deserialize, Debug)]
pub enum ControlMessage {
    Register(ClientInfo),
    Registered { assigned_session: u64 },
    RegisterWithToken {
        info: ClientInfo,
        token: Option<String>,
    },
    Rejected { reason: String },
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
}

#[derive(Serialize, Deserialize, Debug)]
pub enum TerminalInput {
    Command(String),
    Interrupt,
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
}

#[derive(Serialize, Deserialize, Debug)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub monitor_index: u8,
    pub monitor_count: u8,
    pub jpeg_data: Vec<u8>,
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
