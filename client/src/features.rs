use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use protocol::{
    AudioPacket, ClientStreamRequest, ClipboardMessage, FileDownloadMeta, FileEntry,
    FileListResponse, FileUploadAck, PowerCommand, SystemTelemetry,
};
use quinn::{Connection, RecvStream, SendStream};
use std::{
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::watch,
};

const MAX_CLIPBOARD_BYTES: usize = 2 * 1024 * 1024;
const UPLOAD_CHUNK_SIZE: usize = 64 * 1024;

pub fn hash_str(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in s.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub fn sanitize_upload_filename(raw: &str) -> Option<String> {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .map(str::trim)
        .unwrap_or("");
    if base.is_empty() || base == "." || base == ".." {
        return None;
    }
    let clean: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();
    if clean.is_empty() || clean == "." || clean == ".." {
        None
    } else {
        Some(clean)
    }
}

/// Recibe un archivo directamente por QUIC y lo guarda en `webdav_root` en streaming (64 KB por bloque)
pub async fn handle_file_upload(
    mut send: SendStream,
    mut recv: RecvStream,
    webdav_root: PathBuf,
    filename: String,
    expected_size: u64,
) -> Result<()> {
    let ack = match sanitize_upload_filename(&filename) {
        None => FileUploadAck::Err("Nombre de archivo inválido".to_string()),
        Some(safe_name) => {
            let dest_path = webdav_root.join(&safe_name);
            match receive_file_to_disk(&mut recv, &dest_path, expected_size).await {
                Ok(written) => {
                    println!(
                        "📥 Archivo recibido por QUIC: {} ({} bytes)",
                        dest_path.display(),
                        written
                    );
                    FileUploadAck::Ok {
                        saved_path: dest_path.display().to_string(),
                        bytes: written,
                    }
                }
                Err(e) => {
                    let _ = tokio::fs::remove_file(&dest_path).await;
                    FileUploadAck::Err(format!("Error al guardar {}: {}", safe_name, e))
                }
            }
        }
    };

    let encoded = bincode::serialize(&ack)?;
    let len = (encoded.len() as u32).to_be_bytes();
    let _ = send.write_all(&len).await;
    let _ = send.write_all(&encoded).await;
    let _ = send.finish();
    Ok(())
}

async fn receive_file_to_disk(
    recv: &mut RecvStream,
    dest_path: &Path,
    expected_size: u64,
) -> Result<u64> {
    if let Some(parent) = dest_path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut file = tokio::fs::File::create(dest_path).await?;
    let mut buf = vec![0u8; UPLOAD_CHUNK_SIZE];
    let mut total: u64 = 0;

    while total < expected_size {
        let remaining = (expected_size - total) as usize;
        let to_read = remaining.min(buf.len());
        match recv.read(&mut buf[..to_read]).await? {
            Some(0) | None => break,
            Some(n) => {
                file.write_all(&buf[..n]).await?;
                total += n as u64;
            }
        }
    }
    file.flush().await?;
    if total != expected_size {
        anyhow::bail!(
            "Transferencia incompleta ({} de {} bytes recibidos)",
            total,
            expected_size
        );
    }
    Ok(total)
}

/// Sincronización bidireccional de portapapeles entre servidor y cliente
pub async fn handle_clipboard_sync(mut send: SendStream, mut recv: RecvStream) -> Result<()> {
    println!("📋 Sincronización bidireccional de portapapeles activada");
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let last_hash = Arc::new(AtomicU64::new(
        read_os_clipboard().map(|s| hash_str(&s)).unwrap_or(0),
    ));

    let rx_hash = last_hash.clone();
    let rx_shutdown_tx = shutdown_tx.clone();
    let mut rx_shutdown = shutdown_rx.clone();
    let rx_task = tokio::spawn(async move {
        loop {
            let mut len_buf = [0u8; 4];
            let read_len = tokio::select! {
                res = recv.read_exact(&mut len_buf) => res,
                _ = rx_shutdown.changed() => break,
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
                _ = rx_shutdown.changed() => break,
            };
            if read_body.is_err() {
                break;
            }
            if let Ok(ClipboardMessage::Text(text)) = bincode::deserialize::<ClipboardMessage>(&buf)
            {
                let h = hash_str(&text);
                rx_hash.store(h, Ordering::Release);
                let _ = tokio::task::spawn_blocking(move || write_os_clipboard(&text)).await;
            }
        }
        let _ = recv.stop(0u32.into());
        let _ = rx_shutdown_tx.send(true);
    });

    let tx_hash = last_hash;
    let tx_shutdown_tx = shutdown_tx;
    let mut tx_shutdown = shutdown_rx;
    let tx_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(650));
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = tx_shutdown.changed() => break,
            }

            let maybe_text = tokio::task::spawn_blocking(read_os_clipboard)
                .await
                .ok()
                .flatten();

            let Some(text) = maybe_text else {
                continue;
            };
            if text.is_empty() || text.len() > MAX_CLIPBOARD_BYTES {
                continue;
            }

            let h = hash_str(&text);
            let prev = tx_hash.load(Ordering::Acquire);
            if h != prev {
                tx_hash.store(h, Ordering::Release);
                if let Ok(encoded) = bincode::serialize(&ClipboardMessage::Text(text)) {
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
        }
        let _ = send.reset(0u32.into());
        let _ = tx_shutdown_tx.send(true);
    });

    let _ = tokio::join!(rx_task, tx_task);
    println!("📋 Sincronización de portapapeles finalizada");
    Ok(())
}

/// Envía telemetría de sistema cada 3 segundos mientras el stream esté activo
pub async fn handle_telemetry(
    mut send: SendStream,
    mut recv: RecvStream,
    webdav_root: PathBuf,
) -> Result<()> {
    let mut interval = tokio::time::interval(Duration::from_secs(3));
    let mut prev_cpu = CpuSnapshot::capture();

    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = recv.read_chunk(1, true) => break,
        }

        let root_clone = webdav_root.clone();
        let prev = prev_cpu;
        let (telemetry, next_cpu) = tokio::task::spawn_blocking(move || {
            let (t, next) = collect_system_telemetry(&root_clone, prev);
            (t, next)
        })
        .await
        .unwrap_or_else(|_| (SystemTelemetry::default(), prev));
        prev_cpu = next_cpu;

        let encoded = bincode::serialize(&telemetry)?;
        let len = (encoded.len() as u32).to_be_bytes();
        if send.write_all(&len).await.is_err() || send.write_all(&encoded).await.is_err() {
            break;
        }
    }
    let _ = send.finish();
    Ok(())
}

/// Ejecuta acciones remotas de energía / pantalla
pub fn execute_power_command(cmd: PowerCommand) {
    println!("⚡ Ejecutando acción de energía: {:?}", cmd);

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;

        match cmd {
            PowerCommand::LockScreen => {
                extern "system" {
                    fn LockWorkStation() -> i32;
                }
                unsafe {
                    let _ = LockWorkStation();
                }
            }
            PowerCommand::WakeDisplay => {
                extern "system" {
                    fn SetThreadExecutionState(es_flags: u32) -> u32;
                }
                const ES_SYSTEM_REQUIRED: u32 = 0x00000001;
                const ES_DISPLAY_REQUIRED: u32 = 0x00000002;
                unsafe {
                    let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
                }
            }
            PowerCommand::Sleep => {
                let _ = std::process::Command::new("rundll32.exe")
                    .args(["powrprof.dll,SetSuspendState", "0,1,0"])
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn();
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        match cmd {
            PowerCommand::LockScreen => {
                let _ = std::process::Command::new("pmset")
                    .arg("displaysleepnow")
                    .spawn();
            }
            PowerCommand::WakeDisplay => {
                let _ = std::process::Command::new("caffeinate")
                    .args(["-u", "-t", "2"])
                    .spawn();
            }
            PowerCommand::Sleep => {
                let _ = std::process::Command::new("pmset")
                    .arg("sleepnow")
                    .spawn();
            }
        }
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        match cmd {
            PowerCommand::LockScreen => {
                let _ = std::process::Command::new("loginctl")
                    .arg("lock-session")
                    .spawn();
            }
            PowerCommand::WakeDisplay => {
                let _ = std::process::Command::new("xset")
                    .args(["dpms", "force", "on"])
                    .spawn();
            }
            PowerCommand::Sleep => {
                let _ = std::process::Command::new("systemctl")
                    .arg("suspend")
                    .spawn();
            }
        }
    }
}

// ============================================================================
// Portapapeles nativo multiplataforma (sin dependencias externas)
// ============================================================================

#[cfg(target_os = "windows")]
fn read_os_clipboard() -> Option<String> {
    const CF_UNICODETEXT: u32 = 13;
    extern "system" {
        fn OpenClipboard(hwnd: *mut core::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(format: u32) -> *mut core::ffi::c_void;
        fn GlobalLock(hmem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn GlobalUnlock(hmem: *mut core::ffi::c_void) -> i32;
    }

    unsafe {
        if OpenClipboard(core::ptr::null_mut()) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT);
        let result = if !handle.is_null() {
            let ptr = GlobalLock(handle) as *const u16;
            if !ptr.is_null() {
                let mut len = 0usize;
                while *ptr.add(len) != 0 && len < (MAX_CLIPBOARD_BYTES / 2) {
                    len += 1;
                }
                let slice = core::slice::from_raw_parts(ptr, len);
                let text = String::from_utf16_lossy(slice);
                let _ = GlobalUnlock(handle);
                Some(text)
            } else {
                None
            }
        } else {
            None
        };
        let _ = CloseClipboard();
        result
    }
}

#[cfg(target_os = "windows")]
fn write_os_clipboard(text: &str) {
    const CF_UNICODETEXT: u32 = 13;
    const GMEM_MOVEABLE: u32 = 0x0002;
    extern "system" {
        fn OpenClipboard(hwnd: *mut core::ffi::c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn CloseClipboard() -> i32;
        fn SetClipboardData(format: u32, hmem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut core::ffi::c_void;
        fn GlobalLock(hmem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn GlobalUnlock(hmem: *mut core::ffi::c_void) -> i32;
        fn GlobalFree(hmem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }

    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    utf16.push(0);
    let byte_len = utf16.len() * 2;

    unsafe {
        if OpenClipboard(core::ptr::null_mut()) == 0 {
            return;
        }
        let _ = EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if !hmem.is_null() {
            let dst = GlobalLock(hmem) as *mut u16;
            if !dst.is_null() {
                core::ptr::copy_nonoverlapping(utf16.as_ptr(), dst, utf16.len());
                let _ = GlobalUnlock(hmem);
                if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                    let _ = GlobalFree(hmem);
                }
            } else {
                let _ = GlobalFree(hmem);
            }
        }
        let _ = CloseClipboard();
    }
}

#[cfg(target_os = "macos")]
fn read_os_clipboard() -> Option<String> {
    let out = std::process::Command::new("pbpaste").output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(target_os = "macos")]
fn write_os_clipboard(text: &str) {
    use std::io::Write;
    if let Ok(mut child) = std::process::Command::new("pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
fn read_os_clipboard() -> Option<String> {
    if let Ok(out) = std::process::Command::new("wl-paste")
        .arg("--no-newline")
        .output()
    {
        if out.status.success() {
            return Some(String::from_utf8_lossy(&out.stdout).into_owned());
        }
    }
    let out = std::process::Command::new("xclip")
        .args(["-o", "-selection", "clipboard"])
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
fn write_os_clipboard(text: &str) {
    use std::io::Write;
    if let Ok(mut child) = std::process::Command::new("wl-copy")
        .stdin(std::process::Stdio::piped())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
        return;
    }
    if let Ok(mut child) = std::process::Command::new("xclip")
        .args(["-i", "-selection", "clipboard"])
        .stdin(std::process::Stdio::piped())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

// ============================================================================
// Telemetría ligera multiplataforma
// ============================================================================

#[derive(Clone, Copy, Default)]
struct CpuSnapshot {
    idle: u64,
    total: u64,
}

impl CpuSnapshot {
    fn capture() -> Self {
        #[cfg(target_os = "windows")]
        {
            #[repr(C)]
            #[derive(Default)]
            struct FileTime {
                low: u32,
                high: u32,
            }
            extern "system" {
                fn GetSystemTimes(
                    idle: *mut FileTime,
                    kernel: *mut FileTime,
                    user: *mut FileTime,
                ) -> i32;
            }
            let mut idle = FileTime::default();
            let mut kernel = FileTime::default();
            let mut user = FileTime::default();
            unsafe {
                if GetSystemTimes(&mut idle, &mut kernel, &mut user) != 0 {
                    let to_u64 = |ft: &FileTime| ((ft.high as u64) << 32) | (ft.low as u64);
                    let i = to_u64(&idle);
                    let k = to_u64(&kernel);
                    let u = to_u64(&user);
                    return Self {
                        idle: i,
                        total: k.saturating_add(u),
                    };
                }
            }
            Self::default()
        }

        #[cfg(target_os = "linux")]
        {
            if let Ok(stat) = std::fs::read_to_string("/proc/stat") {
                if let Some(line) = stat.lines().next() {
                    let nums: Vec<u64> = line
                        .split_whitespace()
                        .skip(1)
                        .filter_map(|s| s.parse().ok())
                        .collect();
                    if nums.len() >= 4 {
                        let idle = nums[3].saturating_add(*nums.get(4).unwrap_or(&0));
                        let total: u64 = nums.iter().sum();
                        return Self { idle, total };
                    }
                }
            }
            Self::default()
        }

        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            Self::default()
        }
    }
}

fn collect_system_telemetry(root_dir: &Path, prev_cpu: CpuSnapshot) -> (SystemTelemetry, CpuSnapshot) {
    let next_cpu = CpuSnapshot::capture();

    #[cfg(target_os = "windows")]
    {
        let d_total = next_cpu.total.saturating_sub(prev_cpu.total);
        let d_idle = next_cpu.idle.saturating_sub(prev_cpu.idle);
        let cpu_percent = if d_total > 0 {
            (((d_total.saturating_sub(d_idle)) as f64 / d_total as f64) * 100.0).clamp(0.0, 100.0)
                as f32
        } else {
            0.0
        };

        #[repr(C)]
        struct MemoryStatusEx {
            dw_length: u32,
            dw_memory_load: u32,
            ull_total_phys: u64,
            ull_avail_phys: u64,
            ull_total_page_file: u64,
            ull_avail_page_file: u64,
            ull_total_virtual: u64,
            ull_avail_virtual: u64,
            ull_avail_extended_virtual: u64,
        }
        #[repr(C)]
        struct SystemPowerStatus {
            ac_line_status: u8,
            battery_flag: u8,
            battery_life_percent: u8,
            system_status_flag: u8,
            battery_life_time: u32,
            battery_full_life_time: u32,
        }
        extern "system" {
            fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
            fn GetSystemPowerStatus(lp_status: *mut SystemPowerStatus) -> i32;
            fn GetDiskFreeSpaceExW(
                lp_directory_name: *const u16,
                lp_free_bytes_available: *mut u64,
                lp_total_bytes: *mut u64,
                lp_total_free_bytes: *mut u64,
            ) -> i32;
        }

        let mut mem = MemoryStatusEx {
            dw_length: core::mem::size_of::<MemoryStatusEx>() as u32,
            dw_memory_load: 0,
            ull_total_phys: 0,
            ull_avail_phys: 0,
            ull_total_page_file: 0,
            ull_avail_page_file: 0,
            ull_total_virtual: 0,
            ull_avail_virtual: 0,
            ull_avail_extended_virtual: 0,
        };
        let (mem_used_mb, mem_total_mb) = unsafe {
            if GlobalMemoryStatusEx(&mut mem) != 0 {
                let total = mem.ull_total_phys / (1024 * 1024);
                let used = mem.ull_total_phys.saturating_sub(mem.ull_avail_phys) / (1024 * 1024);
                (used, total)
            } else {
                (0, 0)
            }
        };

        let mut pwr = SystemPowerStatus {
            ac_line_status: 255,
            battery_flag: 128,
            battery_life_percent: 255,
            system_status_flag: 0,
            battery_life_time: 0,
            battery_full_life_time: 0,
        };
        let (battery_percent, charging) = unsafe {
            if GetSystemPowerStatus(&mut pwr) != 0
                && pwr.battery_life_percent <= 100
                && (pwr.battery_flag & 128) == 0
            {
                (Some(pwr.battery_life_percent), Some(pwr.ac_line_status == 1))
            } else {
                (None, None)
            }
        };

        let mut wide_path: Vec<u16> = root_dir.to_string_lossy().encode_utf16().collect();
        wide_path.push(0);
        let mut free_avail: u64 = 0;
        let mut total_bytes: u64 = 0;
        let mut total_free: u64 = 0;
        let (disk_free_gb, disk_total_gb) = unsafe {
            if GetDiskFreeSpaceExW(
                wide_path.as_ptr(),
                &mut free_avail,
                &mut total_bytes,
                &mut total_free,
            ) != 0
            {
                (free_avail / (1024 * 1024 * 1024), total_bytes / (1024 * 1024 * 1024))
            } else {
                (0, 0)
            }
        };

        (
            SystemTelemetry {
                cpu_percent,
                mem_used_mb,
                mem_total_mb,
                disk_free_gb,
                disk_total_gb,
                battery_percent,
                charging,
            },
            next_cpu,
        )
    }

    #[cfg(target_os = "macos")]
    {
        let _ = prev_cpu;
        let ncpu: f32 = std::process::Command::new("sysctl")
            .args(["-n", "hw.ncpu"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
            .unwrap_or(1.0);

        let cpu_percent: f32 = std::process::Command::new("ps")
            .args(["-A", "-o", "%cpu"])
            .output()
            .ok()
            .map(|o| {
                let sum: f32 = String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .skip(1)
                    .filter_map(|l| l.trim().parse::<f32>().ok())
                    .sum();
                (sum / ncpu.max(1.0)).clamp(0.0, 100.0)
            })
            .unwrap_or(0.0);

        let mem_total_bytes: u64 = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()
            .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
            .unwrap_or(0);
        let mem_total_mb = mem_total_bytes / (1024 * 1024);

        let mem_used_mb = std::process::Command::new("vm_stat")
            .output()
            .ok()
            .map(|o| {
                let txt = String::from_utf8_lossy(&o.stdout);
                let mut page_size: u64 = 16384;
                let mut active: u64 = 0;
                let mut wired: u64 = 0;
                let mut compressed: u64 = 0;
                for line in txt.lines() {
                    if let Some(pos) = line.find("page size of ") {
                        let rest = &line[pos + 13..];
                        if let Some(num_str) = rest.split_whitespace().next() {
                            if let Ok(ps) = num_str.parse::<u64>() {
                                page_size = ps;
                            }
                        }
                    } else if let Some(v) = line.strip_prefix("Pages active:") {
                        active = v.trim().trim_end_matches('.').parse().unwrap_or(0);
                    } else if let Some(v) = line.strip_prefix("Pages wired down:") {
                        wired = v.trim().trim_end_matches('.').parse().unwrap_or(0);
                    } else if let Some(v) = line.strip_prefix("Pages occupied by compressor:") {
                        compressed = v.trim().trim_end_matches('.').parse().unwrap_or(0);
                    }
                }
                (active + wired + compressed).saturating_mul(page_size) / (1024 * 1024)
            })
            .unwrap_or(0);

        let (disk_free_gb, disk_total_gb) = parse_df_k(root_dir);
        let (battery_percent, charging) = std::process::Command::new("pmset")
            .args(["-g", "batt"])
            .output()
            .ok()
            .and_then(|o| parse_macos_pmset(&String::from_utf8_lossy(&o.stdout)))
            .map(|(p, c)| (Some(p), Some(c)))
            .unwrap_or((None, None));

        (
            SystemTelemetry {
                cpu_percent,
                mem_used_mb,
                mem_total_mb,
                disk_free_gb,
                disk_total_gb,
                battery_percent,
                charging,
            },
            next_cpu,
        )
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let d_total = next_cpu.total.saturating_sub(prev_cpu.total);
        let d_idle = next_cpu.idle.saturating_sub(prev_cpu.idle);
        let cpu_percent = if d_total > 0 {
            (((d_total.saturating_sub(d_idle)) as f64 / d_total as f64) * 100.0).clamp(0.0, 100.0)
                as f32
        } else {
            0.0
        };

        let (mut mem_total_kb, mut mem_avail_kb) = (0u64, 0u64);
        if let Ok(info) = std::fs::read_to_string("/proc/meminfo") {
            for line in info.lines() {
                if let Some(rest) = line.strip_prefix("MemTotal:") {
                    mem_total_kb = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    mem_avail_kb = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                }
            }
        }
        let mem_total_mb = mem_total_kb / 1024;
        let mem_used_mb = mem_total_kb.saturating_sub(mem_avail_kb) / 1024;
        let (disk_free_gb, disk_total_gb) = parse_df_k(root_dir);

        let mut battery_percent = None;
        let mut charging = None;
        if let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("BAT") {
                    let cap_path = entry.path().join("capacity");
                    let st_path = entry.path().join("status");
                    if let Ok(cap) = std::fs::read_to_string(cap_path) {
                        if let Ok(pct) = cap.trim().parse::<u8>() {
                            battery_percent = Some(pct);
                            let st = std::fs::read_to_string(st_path).unwrap_or_default();
                            charging = Some(st.trim().eq_ignore_ascii_case("Charging"));
                            break;
                        }
                    }
                }
            }
        }

        (
            SystemTelemetry {
                cpu_percent,
                mem_used_mb,
                mem_total_mb,
                disk_free_gb,
                disk_total_gb,
                battery_percent,
                charging,
            },
            next_cpu,
        )
    }
}

#[cfg(not(target_os = "windows"))]
fn parse_df_k(path: &Path) -> (u64, u64) {
    let Ok(out) = std::process::Command::new("df")
        .arg("-k")
        .arg(path)
        .output()
    else {
        return (0, 0);
    };
    let txt = String::from_utf8_lossy(&out.stdout);
    let Some(line) = txt.lines().nth(1) else {
        return (0, 0);
    };
    let cols: Vec<&str> = line.split_whitespace().collect();
    if cols.len() >= 4 {
        let total_kb: u64 = cols[1].parse().unwrap_or(0);
        let avail_kb: u64 = cols[3].parse().unwrap_or(0);
        (avail_kb / (1024 * 1024), total_kb / (1024 * 1024))
    } else {
        (0, 0)
    }
}

#[cfg(any(target_os = "macos", test))]
pub fn parse_macos_pmset(output: &str) -> Option<(u8, bool)> {
    for line in output.lines() {
        if let Some(pct_idx) = line.find('%') {
            let before = &line[..pct_idx];
            let digits: String = before
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            if let Ok(pct) = digits.parse::<u8>() {
                let lower = line.to_lowercase();
                let is_charging = lower.contains("charging") && !lower.contains("discharging");
                return Some((pct, is_charging));
            }
        }
    }
    None
}

/// Resuelve una ruta relativa dentro de `webdav_root` bloqueando escapes (`..`, prefijos, rutas absolutas)
pub fn resolve_safe_rel_path(root: &Path, rel_path: &str) -> Option<PathBuf> {
    let normalized = rel_path.replace('\\', "/");
    let mut out = root.to_path_buf();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

pub async fn handle_file_upload_to(
    send: SendStream,
    recv: RecvStream,
    webdav_root: PathBuf,
    rel_dir: String,
    filename: String,
    expected_size: u64,
) -> Result<()> {
    let target_dir = match resolve_safe_rel_path(&webdav_root, &rel_dir) {
        Some(dir) => dir,
        None => {
            let mut s = send;
            let encoded = bincode::serialize(&FileUploadAck::Err(
                "Directorio destino inválido".to_string(),
            ))?;
            let _ = s.write_all(&(encoded.len() as u32).to_be_bytes()).await;
            let _ = s.write_all(&encoded).await;
            let _ = s.finish();
            return Ok(());
        }
    };
    handle_file_upload(send, recv, target_dir, filename, expected_size).await
}

pub async fn handle_file_list(
    mut send: SendStream,
    webdav_root: PathBuf,
    rel_path: String,
) -> Result<()> {
    let resp = match resolve_safe_rel_path(&webdav_root, &rel_path) {
        None => FileListResponse::Err("Ruta inválida o fuera de la carpeta compartida".to_string()),
        Some(target_dir) => {
            let clean_rel = rel_path
                .replace('\\', "/")
                .trim_matches('/')
                .to_string();
            match tokio::fs::read_dir(&target_dir).await {
                Ok(mut rd) => {
                    let mut entries = Vec::new();
                    while let Ok(Some(entry)) = rd.next_entry().await {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if let Ok(meta) = entry.metadata().await {
                            let modified_secs = meta
                                .modified()
                                .ok()
                                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                .map(|d| d.as_secs())
                                .unwrap_or(0);
                            entries.push(FileEntry {
                                name,
                                is_dir: meta.is_dir(),
                                size: if meta.is_dir() { 0 } else { meta.len() },
                                modified_secs,
                            });
                        }
                    }
                    entries.sort_by(|a, b| {
                        b.is_dir
                            .cmp(&a.is_dir)
                            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                    });
                    FileListResponse::Ok {
                        rel_path: clean_rel,
                        entries,
                    }
                }
                Err(e) => FileListResponse::Err(format!("No se pudo leer la carpeta: {}", e)),
            }
        }
    };

    let encoded = bincode::serialize(&resp)?;
    send.write_all(&(encoded.len() as u32).to_be_bytes()).await?;
    send.write_all(&encoded).await?;
    let _ = send.finish();
    Ok(())
}

pub async fn handle_file_download(
    mut send: SendStream,
    webdav_root: PathBuf,
    rel_path: String,
) -> Result<()> {
    let Some(target) = resolve_safe_rel_path(&webdav_root, &rel_path) else {
        let encoded = bincode::serialize(&FileDownloadMeta::Err("Ruta inválida".to_string()))?;
        send.write_all(&(encoded.len() as u32).to_be_bytes()).await?;
        send.write_all(&encoded).await?;
        let _ = send.finish();
        return Ok(());
    };

    let meta_result = tokio::fs::metadata(&target).await;
    match meta_result {
        Ok(meta) if meta.is_file() => {
            let size = meta.len();
            let filename = target
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("download.bin")
                .to_string();
            let header = bincode::serialize(&FileDownloadMeta::Ok {
                filename: filename.clone(),
                size,
            })?;
            send.write_all(&(header.len() as u32).to_be_bytes()).await?;
            send.write_all(&header).await?;

            let mut file = tokio::fs::File::open(&target).await?;
            let mut buf = vec![0u8; UPLOAD_CHUNK_SIZE];
            loop {
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                send.write_all(&buf[..n]).await?;
            }
            let _ = send.finish();
            println!(
                "📤 Archivo enviado por QUIC directo: {} ({} bytes)",
                filename, size
            );
        }
        Ok(_) => {
            let encoded = bincode::serialize(&FileDownloadMeta::Err(
                "La ruta seleccionada es una carpeta, no un archivo".to_string(),
            ))?;
            send.write_all(&(encoded.len() as u32).to_be_bytes()).await?;
            send.write_all(&encoded).await?;
            let _ = send.finish();
        }
        Err(e) => {
            let encoded = bincode::serialize(&FileDownloadMeta::Err(format!(
                "No se pudo abrir el archivo: {}",
                e
            )))?;
            send.write_all(&(encoded.len() as u32).to_be_bytes()).await?;
            send.write_all(&encoded).await?;
            let _ = send.finish();
        }
    }

    Ok(())
}

/// Reenvío reverso (Servidor → Cliente): abre un listener TCP en el cliente y tuneliza cada conexión hacia el servidor
pub async fn handle_reverse_port_forward(
    conn: Connection,
    mut send: SendStream,
    mut recv: RecvStream,
    tunnel_id: u64,
    remote_listen_port: u16,
) -> Result<()> {
    let preferred = std::net::SocketAddr::from(([127, 0, 0, 1], remote_listen_port));
    let listener = match TcpListener::bind(preferred).await {
        Ok(l) => l,
        Err(_) => match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(_) => {
                let _ = send.write_all(&[0x01, 0x00, 0x00]).await;
                let _ = send.finish();
                return Ok(());
            }
        },
    };
    let bound_port = listener.local_addr()?.port();
    let mut reply = [0u8; 3];
    reply[0] = 0x00;
    reply[1..3].copy_from_slice(&bound_port.to_be_bytes());
    send.write_all(&reply).await?;

    println!(
        "🔁 Reenvío reverso #{} activo en 127.0.0.1:{} (hacia el servidor)",
        tunnel_id, bound_port
    );

    let (stop_tx, stop_rx) = watch::channel(false);
    loop {
        let accept_res = tokio::select! {
            res = listener.accept() => res,
            _ = recv.read_chunk(1, true) => break,
            _ = conn.closed() => break,
        };
        let Ok((mut tcp_socket, _)) = accept_res else {
            break;
        };
        let c = conn.clone();
        let mut conn_stop = stop_rx.clone();
        tokio::spawn(async move {
            let run = async {
                let (mut s, r) = c.open_bi().await?;
                let hdr = bincode::serialize(&ClientStreamRequest::ReverseConnect { tunnel_id })?;
                s.write_all(&(hdr.len() as u32).to_be_bytes()).await?;
                s.write_all(&hdr).await?;
                let mut quic_stream = tokio::io::join(r, s);
                let _ = tokio::io::copy_bidirectional(&mut tcp_socket, &mut quic_stream).await;
                Ok::<(), anyhow::Error>(())
            };
            tokio::select! {
                _ = run => {},
                _ = conn_stop.changed() => {},
            }
        });
    }

    let _ = stop_tx.send(true);
    let _ = send.finish();
    println!("🔁 Reenvío reverso #{} detenido", tunnel_id);
    Ok(())
}

/// Captura audio del sistema/entrada en el cliente y lo envía al servidor durante sesiones RDP
pub async fn handle_remote_audio(mut send: SendStream, mut recv: RecvStream) -> Result<()> {
    println!("🔊 Transmisión de audio remoto (Cliente → Servidor) iniciada");
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AudioPacket>(12);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let thread_stop = stop_flag.clone();

    let audio_thread = std::thread::spawn(move || {
        let host = cpal::default_host();
        // Preferir dispositivo de captura/loopback si existe, o entrada por defecto
        let device = host
            .input_devices()
            .ok()
            .and_then(|mut devs| {
                devs.find(|d| {
                    let n = d.name().unwrap_or_default().to_lowercase();
                    n.contains("stereo mix")
                        || n.contains("loopback")
                        || n.contains("blackhole")
                        || n.contains("monitor")
                        || n.contains("what u hear")
                })
            })
            .or_else(|| host.default_input_device());

        let Some(device) = device else {
            return;
        };

        let default_cfg = match device.default_input_config() {
            Ok(c) => c,
            Err(_) => return,
        };
        let channels = default_cfg.channels().max(1) as usize;
        let sample_rate = default_cfg.sample_rate().0;
        let stream_cfg: cpal::StreamConfig = default_cfg.into();
        let cb_stop = thread_stop.clone();

        let stream = match device.build_input_stream(
            &stream_cfg,
            move |data: &[f32], _| {
                let mono: Vec<f32> = if channels == 1 {
                    data.to_vec()
                } else {
                    data.chunks(channels)
                        .map(|frame| frame.iter().sum::<f32>() / (frame.len() as f32))
                        .collect()
                };
                if matches!(
                    tx.try_send(AudioPacket {
                        sample_rate,
                        samples: mono,
                    }),
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_))
                ) {
                    cb_stop.store(true, Ordering::Release);
                }
            },
            |err| eprintln!("Error captura audio remoto: {}", err),
            None,
        ) {
            Ok(s) => s,
            Err(_) => return,
        };

        if stream.play().is_err() {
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
            _ = recv.read_chunk(1, true) => break,
        };
        let Ok(encoded) = bincode::serialize(&pkt) else {
            continue;
        };
        let len = (encoded.len() as u32).to_be_bytes();
        if send.write_all(&len).await.is_err() || send.write_all(&encoded).await.is_err() {
            break;
        }
    }

    stop_flag.store(true, Ordering::Release);
    audio_thread.thread().unpark();
    drop(rx);
    let _ = send.finish();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = audio_thread.join();
    })
    .await;
    println!("🔊 Transmisión de audio remoto detenida");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_safe_relative_paths_and_blocks_traversal() {
        let root = PathBuf::from("/workspace");
        assert_eq!(
            resolve_safe_rel_path(&root, "src/main.rs"),
            Some(PathBuf::from("/workspace/src/main.rs"))
        );
        assert_eq!(resolve_safe_rel_path(&root, ""), Some(root.clone()));
        assert_eq!(resolve_safe_rel_path(&root, "../etc/passwd"), None);
        assert_eq!(resolve_safe_rel_path(&root, "/etc/passwd"), None);
    }

    #[test]
    fn sanitizes_upload_filenames_against_path_traversal() {
        assert_eq!(
            sanitize_upload_filename("../../etc/passwd"),
            Some("passwd".to_string())
        );
        assert_eq!(
            sanitize_upload_filename(r"C:\Users\me\archive.zip"),
            Some("archive.zip".to_string())
        );
        assert_eq!(sanitize_upload_filename(".."), None);
        assert_eq!(sanitize_upload_filename("   "), None);
        assert_eq!(
            sanitize_upload_filename("report:2026*.pdf"),
            Some("report_2026_.pdf".to_string())
        );
    }

    #[test]
    fn parses_macos_pmset_battery_output() {
        let sample = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=12345)\t87%; charging; 0:42 remaining";
        assert_eq!(parse_macos_pmset(sample), Some((87, true)));

        let discharging = "Now drawing from 'Battery Power'\n -InternalBattery-0\t54%; discharging; 3:10 remaining";
        assert_eq!(parse_macos_pmset(discharging), Some((54, false)));
    }
}
