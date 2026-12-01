use anyhow::{Context, Result};
use std::{
    fs::{self, OpenOptions},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x08000000;
#[cfg(target_os = "windows")]
const DETACHED_PROCESS: u32 = 0x00000008;

#[cfg(any(target_os = "macos", test))]
const MACOS_LABEL: &str = "com.remotebridge.client";
#[cfg(target_os = "windows")]
const WINDOWS_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(target_os = "windows")]
const WINDOWS_RUN_VALUE: &str = "RemoteBridgeClient";
const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliAction {
    Help,
    Uninstall,
    Run(RunConfig),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunConfig {
    pub server_addr: SocketAddr,
    pub webdav_root: PathBuf,
    pub daemon: bool,
    pub foreground: bool,
    pub install_autostart: bool,
}

pub fn parse_cli_args<I>(args: I) -> Result<CliAction>
where
    I: IntoIterator<Item = String>,
{
    let mut daemon = false;
    let mut foreground = false;
    let mut no_autostart = false;
    let mut positional = Vec::new();

    for arg in args.into_iter().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => return Ok(CliAction::Help),
            "--uninstall" => return Ok(CliAction::Uninstall),
            "--daemon" => daemon = true,
            "-f" | "--foreground" => foreground = true,
            "--no-autostart" => no_autostart = true,
            other if other.starts_with('-') => {
                anyhow::bail!("Opción desconocida: {} (usa --help para ver las opciones)", other);
            }
            _ => positional.push(arg),
        }
    }

    let server_addr_str = positional
        .first()
        .cloned()
        .unwrap_or_else(|| "127.0.0.1:4433".to_string());
    let server_addr: SocketAddr = server_addr_str
        .parse()
        .with_context(|| format!("Dirección de servidor inválida: {}", server_addr_str))?;

    let raw_root = positional
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(default_webdav_root);
    let webdav_root = resolve_clean_path(&raw_root);

    let install_autostart = !daemon && !foreground && !no_autostart;

    Ok(CliAction::Run(RunConfig {
        server_addr,
        webdav_root,
        daemon,
        foreground,
        install_autostart,
    }))
}

pub fn print_help() {
    println!(
        "Remote Bridge Client\n\n\
         USO:\n\
         \tclient [OPCIONES] [SERVIDOR_IP:PUERTO] [CARPETA_WEBDAV]\n\n\
         POR DEFECTO:\n\
         \tRegistra el inicio automático al iniciar sesión y ejecuta el cliente en segundo plano.\n\n\
         OPCIONES:\n\
         \t-f, --foreground     Ejecuta en primer plano sin pasar a segundo plano ni modificar el inicio automático\n\
         \t    --no-autostart   No registra/modifica el inicio automático al iniciar sesión\n\
         \t    --uninstall      Detiene el cliente en segundo plano y elimina el inicio automático\n\
         \t-h, --help           Muestra esta ayuda"
    );
}

#[cfg(target_os = "windows")]
pub fn attach_parent_console() {
    extern "system" {
        fn AttachConsole(dwProcessId: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFFFFFF;
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(target_os = "windows"))]
pub fn attach_parent_console() {}

fn default_webdav_root() -> PathBuf {
    let cwd = std::env::current_dir().ok();
    if let Some(dir) = cwd {
        let is_system_root = dir.parent().is_none()
            || dir
                .to_string_lossy()
                .to_lowercase()
                .ends_with(r"\windows\system32");
        if !is_system_root {
            return dir;
        }
    }
    user_home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn user_home_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from)
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var_os("HOME").map(PathBuf::from)
    }
}

pub fn resolve_clean_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let canonical = fs::canonicalize(&abs).unwrap_or(abs);
    strip_windows_verbatim_prefix(&canonical)
}

pub fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{}", unc))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn app_data_dir() -> Result<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(user_home_dir)
            .context("No se pudo determinar la carpeta LOCALAPPDATA")?;
        Ok(base.join("RemoteBridge"))
    }
    #[cfg(target_os = "macos")]
    {
        let home = user_home_dir().context("No se pudo determinar HOME")?;
        Ok(home.join("Library").join("Application Support").join("RemoteBridge"))
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| user_home_dir().map(|h| h.join(".local").join("share")))
            .context("No se pudo determinar el directorio de datos de usuario")?;
        Ok(base.join("remote-bridge"))
    }
}

pub fn log_file_path() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = user_home_dir().context("No se pudo determinar HOME")?;
        Ok(home.join("Library").join("Logs").join("RemoteBridgeClient.log"))
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(app_data_dir()?.join("client.log"))
    }
}

fn pid_file_path() -> Result<PathBuf> {
    Ok(app_data_dir()?.join("client.pid"))
}

pub fn record_current_pid() {
    if let Ok(path) = pid_file_path() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(path, std::process::id().to_string());
    }
}

pub fn prepare_log_file() -> Result<PathBuf> {
    let path = log_file_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > MAX_LOG_FILE_BYTES {
            let _ = fs::write(&path, b"");
        }
    }
    Ok(path)
}

fn stop_previous_pid_instance() {
    let Ok(pid_path) = pid_file_path() else {
        return;
    };
    let Ok(content) = fs::read_to_string(&pid_path) else {
        return;
    };
    let Ok(pid) = content.trim().parse::<u32>() else {
        let _ = fs::remove_file(&pid_path);
        return;
    };
    if pid == std::process::id() {
        return;
    }

    let current_exe_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
        .unwrap_or_else(|| "client".to_string());

    #[cfg(target_os = "windows")]
    {
        let filter = format!("PID eq {}", pid);
        let check = Command::new("tasklist")
            .args(["/FI", &filter, "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        if let Ok(out) = check {
            let stdout = String::from_utf8_lossy(&out.stdout).to_lowercase();
            if stdout.contains(&current_exe_name) {
                let _ = Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/F"])
                    .creation_flags(CREATE_NO_WINDOW)
                    .output();
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let check = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output();
        if let Ok(out) = check {
            let comm = String::from_utf8_lossy(&out.stdout).to_lowercase();
            if comm.contains(&current_exe_name) || comm.contains("client") {
                let _ = Command::new("kill").arg(pid.to_string()).output();
            }
        }
    }

    let _ = fs::remove_file(&pid_path);
}

fn spawn_detached_daemon(exe: &Path, server_addr: SocketAddr, webdav_root: &Path) -> Result<()> {
    stop_previous_pid_instance();

    let log_path = prepare_log_file()?;
    let stdout_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let stderr_file = stdout_file.try_clone()?;

    let mut cmd = Command::new(exe);
    cmd.arg("--daemon")
        .arg(server_addr.to_string())
        .arg(webdav_root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }

    cmd.spawn()
        .with_context(|| format!("No se pudo lanzar el proceso en segundo plano: {}", exe.display()))?;
    Ok(())
}

pub fn install_and_launch_background(cfg: &RunConfig) -> Result<()> {
    let exe = resolve_clean_path(&std::env::current_exe()?);
    let log_path = prepare_log_file()?;

    #[cfg(target_os = "macos")]
    {
        if cfg.install_autostart {
            let plist_path = macos_plist_path()?;
            if let Some(parent) = plist_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let plist_xml = build_macos_plist(&exe, cfg.server_addr, &cfg.webdav_root, &log_path);
            fs::write(&plist_path, plist_xml)?;

            if reload_macos_launch_agent(&plist_path).is_ok() {
                println!(
                    "✅ Inicio automático configurado ({}) y cliente activo en segundo plano.",
                    plist_path.display()
                );
                println!("📝 Logs: {}", log_path.display());
                return Ok(());
            }
            eprintln!("⚠️ No se pudo activar vía launchctl; iniciando en segundo plano directamente.");
        }
        spawn_detached_daemon(&exe, cfg.server_addr, &cfg.webdav_root)?;
        println!("✅ Cliente iniciado en segundo plano.");
        println!("📝 Logs: {}", log_path.display());
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        if cfg.install_autostart {
            let run_cmd = build_windows_run_command(&exe, cfg.server_addr, &cfg.webdav_root);
            let output = Command::new("reg")
                .args([
                    "add",
                    WINDOWS_RUN_KEY,
                    "/v",
                    WINDOWS_RUN_VALUE,
                    "/t",
                    "REG_SZ",
                    "/d",
                    &run_cmd,
                    "/f",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .context("No se pudo ejecutar reg.exe para configurar el inicio automático")?;

            if !output.status.success() {
                let err = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!("Error al registrar inicio automático en Windows: {}", err.trim());
            }
        }

        spawn_detached_daemon(&exe, cfg.server_addr, &cfg.webdav_root)?;
        if cfg.install_autostart {
            println!("✅ Inicio automático configurado en Windows y cliente activo en segundo plano.");
        } else {
            println!("✅ Cliente iniciado en segundo plano.");
        }
        println!("📝 Logs: {}", log_path.display());
        Ok(())
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        if cfg.install_autostart {
            let desktop_path = linux_autostart_path()?;
            if let Some(parent) = desktop_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let icon_path = install_linux_icon().ok();
            let content = build_linux_desktop_entry(
                &exe,
                cfg.server_addr,
                &cfg.webdav_root,
                icon_path.as_deref(),
            );
            fs::write(&desktop_path, content)?;
            println!(
                "✅ Inicio automático configurado ({}) y cliente activo en segundo plano.",
                desktop_path.display()
            );
        } else {
            println!("✅ Cliente iniciado en segundo plano.");
        }

        spawn_detached_daemon(&exe, cfg.server_addr, &cfg.webdav_root)?;
        println!("📝 Logs: {}", log_path.display());
        Ok(())
    }
}

pub fn uninstall_autostart_and_stop() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        let plist_path = macos_plist_path()?;
        if let Some(uid) = current_unix_uid() {
            let domain_target = format!("gui/{}/{}", uid, MACOS_LABEL);
            let _ = Command::new("launchctl")
                .args(["bootout", &domain_target])
                .output();
        }
        let _ = Command::new("launchctl")
            .args(["unload", "-w"])
            .arg(&plist_path)
            .output();
        if plist_path.exists() {
            let _ = fs::remove_file(&plist_path);
        }
        stop_previous_pid_instance();
        println!("🗑️ Inicio automático eliminado y cliente detenido en macOS.");
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("reg")
            .args(["delete", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        stop_previous_pid_instance();
        println!("🗑️ Inicio automático eliminado y cliente detenido en Windows.");
        Ok(())
    }

    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let desktop_path = linux_autostart_path()?;
        if desktop_path.exists() {
            let _ = fs::remove_file(&desktop_path);
        }
        stop_previous_pid_instance();
        println!("🗑️ Inicio automático eliminado y cliente detenido en Linux.");
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn macos_plist_path() -> Result<PathBuf> {
    let home = user_home_dir().context("No se pudo determinar HOME")?;
    Ok(home
        .join("Library")
        .join("LaunchAgents")
        .join(format!("{}.plist", MACOS_LABEL)))
}

#[cfg(target_os = "macos")]
fn current_unix_uid() -> Option<String> {
    let out = Command::new("id").arg("-u").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let uid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if uid.is_empty() {
        None
    } else {
        Some(uid)
    }
}

#[cfg(target_os = "macos")]
fn reload_macos_launch_agent(plist_path: &Path) -> Result<()> {
    if let Some(uid) = current_unix_uid() {
        let domain = format!("gui/{}", uid);
        let service = format!("gui/{}/{}", uid, MACOS_LABEL);
        let _ = Command::new("launchctl")
            .args(["bootout", &service])
            .output();
        let _ = Command::new("launchctl")
            .args(["bootout", &domain])
            .arg(plist_path)
            .output();

        let status = Command::new("launchctl")
            .args(["bootstrap", &domain])
            .arg(plist_path)
            .status();
        if matches!(status, Ok(s) if s.success()) {
            return Ok(());
        }
    }

    let _ = Command::new("launchctl")
        .args(["unload", "-w"])
        .arg(plist_path)
        .output();
    let status = Command::new("launchctl")
        .args(["load", "-w"])
        .arg(plist_path)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("launchctl load devolvió estado {}", status)
    }
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
fn linux_autostart_path() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| user_home_dir().map(|h| h.join(".config")))
        .context("No se pudo determinar XDG_CONFIG_HOME")?;
    Ok(base.join("autostart").join("remote-bridge-client.desktop"))
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(any(target_os = "macos", test))]
pub fn build_macos_plist(
    exe: &Path,
    server_addr: SocketAddr,
    webdav_root: &Path,
    log_path: &Path,
) -> String {
    let exe_s = xml_escape(&exe.to_string_lossy());
    let addr_s = xml_escape(&server_addr.to_string());
    let root_s = xml_escape(&webdav_root.to_string_lossy());
    let log_s = xml_escape(&log_path.to_string_lossy());

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{MACOS_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe_s}</string>
        <string>--daemon</string>
        <string>{addr_s}</string>
        <string>{root_s}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>StandardOutPath</key>
    <string>{log_s}</string>
    <key>StandardErrorPath</key>
    <string>{log_s}</string>
</dict>
</plist>
"#
    )
}

#[cfg(any(target_os = "windows", test))]
fn quote_windows_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(any(target_os = "windows", test))]
pub fn build_windows_run_command(
    exe: &Path,
    server_addr: SocketAddr,
    webdav_root: &Path,
) -> String {
    format!(
        "{} --daemon {} {}",
        quote_windows_arg(&exe.to_string_lossy()),
        server_addr,
        quote_windows_arg(&webdav_root.to_string_lossy())
    )
}

#[cfg(any(all(not(target_os = "windows"), not(target_os = "macos")), test))]
fn escape_desktop_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for ch in arg.chars() {
        match ch {
            '"' | '`' | '$' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
fn install_linux_icon() -> Result<PathBuf> {
    const APP_ICON_SVG: &[u8] = include_bytes!("../../assets/icon.svg");
    let dir = app_data_dir()?;
    fs::create_dir_all(&dir)?;
    let icon_path = dir.join("icon.svg");
    fs::write(&icon_path, APP_ICON_SVG)?;
    Ok(icon_path)
}

#[cfg(any(all(not(target_os = "windows"), not(target_os = "macos")), test))]
pub fn build_linux_desktop_entry(
    exe: &Path,
    server_addr: SocketAddr,
    webdav_root: &Path,
    icon_path: Option<&Path>,
) -> String {
    let icon_line = match icon_path {
        Some(p) => format!("Icon={}\n", p.to_string_lossy()),
        None => String::new(),
    };
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Remote Bridge Client\n\
         Comment=Remote Bridge background client\n\
         Exec={} --daemon {} {}\n\
         {}\
         Hidden=false\n\
         NoDisplay=true\n\
         X-GNOME-Autostart-enabled=true\n",
        escape_desktop_arg(&exe.to_string_lossy()),
        server_addr,
        escape_desktop_arg(&webdav_root.to_string_lossy()),
        icon_line,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_invocation_enables_autostart_and_background() {
        let action = parse_cli_args([
            "client".to_string(),
            "192.168.1.50:4433".to_string(),
            ".".to_string(),
        ])
        .unwrap();
        match action {
            CliAction::Run(cfg) => {
                assert_eq!(cfg.server_addr, "192.168.1.50:4433".parse().unwrap());
                assert!(!cfg.daemon);
                assert!(!cfg.foreground);
                assert!(cfg.install_autostart);
                assert!(cfg.webdav_root.is_absolute());
            }
            other => panic!("expected Run, got {:?}", other),
        }
    }

    #[test]
    fn daemon_and_foreground_flags_work() {
        let daemon = parse_cli_args([
            "client".to_string(),
            "--daemon".to_string(),
            "10.0.0.5:4433".to_string(),
        ])
        .unwrap();
        assert!(matches!(
            daemon,
            CliAction::Run(RunConfig {
                daemon: true,
                foreground: false,
                install_autostart: false,
                ..
            })
        ));

        let fg = parse_cli_args(["client".to_string(), "--foreground".to_string()]).unwrap();
        assert!(matches!(
            fg,
            CliAction::Run(RunConfig {
                daemon: false,
                foreground: true,
                install_autostart: false,
                ..
            })
        ));

        let no_auto = parse_cli_args(["client".to_string(), "--no-autostart".to_string()]).unwrap();
        assert!(matches!(
            no_auto,
            CliAction::Run(RunConfig {
                daemon: false,
                foreground: false,
                install_autostart: false,
                ..
            })
        ));

        assert_eq!(
            parse_cli_args(["client".to_string(), "--uninstall".to_string()]).unwrap(),
            CliAction::Uninstall
        );
    }

    #[test]
    fn macos_plist_escapes_xml_and_sets_run_at_load() {
        let plist = build_macos_plist(
            Path::new("/Users/dev/A & B/client"),
            "192.168.1.10:4433".parse().unwrap(),
            Path::new("/Users/dev/Work <1>"),
            Path::new("/Users/dev/Library/Logs/RemoteBridgeClient.log"),
        );
        assert!(plist.contains("<string>/Users/dev/A &amp; B/client</string>"));
        assert!(plist.contains("<string>--daemon</string>"));
        assert!(plist.contains("<string>192.168.1.10:4433</string>"));
        assert!(plist.contains("<string>/Users/dev/Work &lt;1&gt;</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(plist.contains("<key>KeepAlive</key>\n    <true/>"));
    }

    #[test]
    fn windows_run_command_handles_trailing_backslash() {
        let cmd = build_windows_run_command(
            Path::new(r"C:\Program Files\Remote Bridge\client.exe"),
            "192.168.1.10:4433".parse().unwrap(),
            Path::new(r"C:\"),
        );
        assert_eq!(
            cmd,
            r#""C:\Program Files\Remote Bridge\client.exe" --daemon 192.168.1.10:4433 "C:\\""#
        );
    }

    #[test]
    fn strips_windows_verbatim_prefix() {
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\C:\Users\dev\client.exe")),
            PathBuf::from(r"C:\Users\dev\client.exe")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(Path::new(r"\\?\UNC\server\share")),
            PathBuf::from(r"\\server\share")
        );
    }

    #[test]
    fn linux_desktop_entry_contains_daemon_and_autostart() {
        let entry = build_linux_desktop_entry(
            Path::new("/home/user/bin/client"),
            "192.168.1.10:4433".parse().unwrap(),
            Path::new("/home/user/My Projects"),
            Some(Path::new("/home/user/.local/share/remote-bridge/icon.svg")),
        );
        assert!(entry.contains(
            r#"Exec="/home/user/bin/client" --daemon 192.168.1.10:4433 "/home/user/My Projects""#
        ));
        assert!(entry.contains("Icon=/home/user/.local/share/remote-bridge/icon.svg"));
        assert!(entry.contains("X-GNOME-Autostart-enabled=true"));
    }
}
