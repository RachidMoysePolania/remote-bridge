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
#[cfg(target_os = "macos")]
const MACOS_APP_NAME: &str = "RemoteBridgeClient.app";
#[cfg(any(target_os = "macos", test))]
const MACOS_EXEC_NAME: &str = "RemoteBridgeClient";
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
    pub relay_url: Option<String>,
    pub auto_discover: bool,
    pub webdav_root: PathBuf,
    pub auth_token: Option<String>,
    pub cert_fingerprint: Option<String>,
    pub trust_new_cert: bool,
    pub daemon: bool,
    pub foreground: bool,
    pub install_autostart: bool,
    pub launched_from_app_bundle: bool,
}

impl RunConfig {
    pub fn target_cli_arg(&self) -> String {
        if let Some(ref url) = self.relay_url {
            url.clone()
        } else if self.auto_discover {
            "auto".to_string()
        } else {
            self.server_addr.to_string()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedConfig {
    pub server_addr: SocketAddr,
    pub relay_url: Option<String>,
    pub webdav_root: PathBuf,
    pub auth_token: Option<String>,
    pub cert_fingerprint: Option<String>,
}

pub fn running_inside_macos_app_bundle() -> bool {
    #[cfg(target_os = "macos")]
    {
        if let Ok(exe) = std::env::current_exe() {
            let s = exe.to_string_lossy();
            return s.contains(".app/Contents/MacOS/");
        }
    }
    false
}

pub fn parse_cli_args<I>(args: I) -> Result<CliAction>
where
    I: IntoIterator<Item = String>,
{
    parse_cli_args_with_context(args, running_inside_macos_app_bundle(), load_saved_config())
}

fn parse_cli_args_with_context<I>(
    args: I,
    in_macos_app_bundle: bool,
    saved: Option<SavedConfig>,
) -> Result<CliAction>
where
    I: IntoIterator<Item = String>,
{
    let mut daemon = false;
    let mut foreground = false;
    let mut no_autostart = false;
    let mut cli_token: Option<String> = None;
    let mut cli_fingerprint: Option<String> = None;
    let mut trust_new_cert = false;
    let mut positional = Vec::new();

    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg.starts_with("-psn_") {
            // macOS LaunchServices Process Serial Number argument
            continue;
        }
        if let Some(val) = arg.strip_prefix("--token=") {
            if !val.trim().is_empty() {
                cli_token = Some(val.trim().to_string());
            }
            continue;
        }
        if let Some(val) = arg.strip_prefix("--fingerprint=") {
            if !val.trim().is_empty() {
                cli_fingerprint = Some(val.trim().to_string());
            }
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Ok(CliAction::Help),
            "--uninstall" => return Ok(CliAction::Uninstall),
            "--daemon" => daemon = true,
            "-f" | "--foreground" => foreground = true,
            "--no-autostart" => no_autostart = true,
            "--trust-new-cert" => trust_new_cert = true,
            "--token" => {
                let tok = iter
                    .next()
                    .context("La opción --token requiere un valor")?;
                if !tok.trim().is_empty() {
                    cli_token = Some(tok.trim().to_string());
                }
            }
            "--fingerprint" => {
                let fp = iter
                    .next()
                    .context("La opción --fingerprint requiere un valor")?;
                if !fp.trim().is_empty() {
                    cli_fingerprint = Some(fp.trim().to_string());
                }
            }
            other if other.starts_with('-') => {
                anyhow::bail!(
                    "Opción desconocida: {} (usa --help para ver las opciones)",
                    other
                );
            }
            _ => positional.push(arg),
        }
    }

    let launched_from_app_bundle = in_macos_app_bundle && !foreground;
    if launched_from_app_bundle {
        daemon = true;
    }

    let (server_addr, relay_url, auto_discover): (SocketAddr, Option<String>, bool) =
        match positional.first() {
            Some(addr_str) if addr_str.eq_ignore_ascii_case("auto") => (
                saved
                    .as_ref()
                    .map(|c| c.server_addr)
                    .unwrap_or_else(|| "127.0.0.1:4433".parse().unwrap()),
                None,
                true,
            ),
            Some(addr_str)
                if addr_str.starts_with("https://")
                    || addr_str.starts_with("http://")
                    || addr_str.starts_with("rb://")
                    || addr_str.starts_with("rb+http://") =>
            {
                let parsed = protocol::relay::RelayClientUrl::parse(addr_str)
                    .map_err(|e| anyhow::anyhow!("URL de túnel inválida: {}", e))?;
                (
                    saved
                        .as_ref()
                        .map(|c| c.server_addr)
                        .unwrap_or_else(|| "127.0.0.1:4433".parse().unwrap()),
                    Some(parsed.original_url),
                    false,
                )
            }
            Some(addr_str) => (
                addr_str
                    .parse()
                    .with_context(|| format!("Dirección de servidor inválida: {}", addr_str))?,
                None,
                false,
            ),
            None => match saved.as_ref() {
                Some(c) => (c.server_addr, c.relay_url.clone(), false),
                None => ("127.0.0.1:4433".parse().unwrap(), None, true),
            },
        };

    let raw_root = match positional.get(1) {
        Some(path_str) => PathBuf::from(path_str),
        None => saved
            .as_ref()
            .map(|c| c.webdav_root.clone())
            .unwrap_or_else(default_webdav_root),
    };
    let webdav_root = resolve_clean_path(&raw_root);

    let auth_token = cli_token
        .or_else(|| {
            std::env::var("REMOTE_BRIDGE_TOKEN")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| saved.as_ref().and_then(|c| c.auth_token.clone()));

    let cert_fingerprint = cli_fingerprint
        .or_else(|| saved.and_then(|c| c.cert_fingerprint));

    let install_autostart = !daemon && !foreground && !no_autostart;

    Ok(CliAction::Run(RunConfig {
        server_addr,
        relay_url,
        auto_discover,
        webdav_root,
        auth_token,
        cert_fingerprint,
        trust_new_cert,
        daemon,
        foreground,
        install_autostart,
        launched_from_app_bundle,
    }))
}

pub fn print_help() {
    println!(
        "Remote Bridge Client\n\n\
         USO:\n\
         \tclient [OPCIONES] [SERVIDOR_IP:PUERTO | auto] [CARPETA_WEBDAV]\n\n\
         POR DEFECTO:\n\
         \tRegistra el inicio automático al iniciar sesión y ejecuta el cliente en segundo plano.\n\
         \tSi se usa 'auto' (o no hay IP guardada), busca automáticamente el servidor en la LAN.\n\
         \tEn macOS instala y firma ~/Applications/RemoteBridgeClient.app para compatibilidad con Red Local.\n\n\
         OPCIONES:\n\
         \t    --token <TOKEN>        Token de emparejamiento del servidor (o REMOTE_BRIDGE_TOKEN)\n\
         \t    --fingerprint <SHA256> Fija explícitamente la huella SHA-256 TLS del servidor\n\
         \t    --trust-new-cert       Actualiza la huella TLS fijada si el servidor rotó su certificado\n\
         \t-f, --foreground           Ejecuta en primer plano sin pasar a segundo plano ni modificar autostart\n\
         \t    --no-autostart         No registra/modifica el inicio automático al iniciar sesión\n\
         \t    --uninstall            Detiene el cliente en segundo plano y elimina el inicio automático\n\
         \t-h, --help                 Muestra esta ayuda"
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

#[cfg(unix)]
pub fn redirect_stdio_to_log() {
    use std::os::fd::AsRawFd;
    extern "C" {
        fn dup2(oldfd: i32, newfd: i32) -> i32;
    }
    let Ok(log_path) = prepare_log_file() else {
        return;
    };
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let fd = file.as_raw_fd();
        unsafe {
            let _ = dup2(fd, 1);
            let _ = dup2(fd, 2);
        }
    }
}

#[cfg(not(unix))]
pub fn redirect_stdio_to_log() {}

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
        Ok(home
            .join("Library")
            .join("Application Support")
            .join("RemoteBridge"))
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

fn config_file_path() -> Result<PathBuf> {
    Ok(app_data_dir()?.join("config.txt"))
}

pub fn known_servers_path() -> Option<PathBuf> {
    app_data_dir().ok().map(|d| d.join("known_servers.txt"))
}

pub fn serialize_saved_config(cfg: &SavedConfig) -> String {
    let mut out = format!(
        "server_addr={}\nwebdav_root={}\n",
        cfg.server_addr,
        cfg.webdav_root.to_string_lossy()
    );
    if let Some(ref url) = cfg.relay_url {
        out.push_str(&format!("relay_url={}\n", url));
    }
    if let Some(ref tok) = cfg.auth_token {
        out.push_str(&format!("auth_token={}\n", tok));
    }
    if let Some(ref fp) = cfg.cert_fingerprint {
        out.push_str(&format!("cert_fingerprint={}\n", fp));
    }
    out
}

pub fn parse_saved_config(content: &str) -> Option<SavedConfig> {
    let mut server_addr: Option<SocketAddr> = None;
    let mut relay_url: Option<String> = None;
    let mut webdav_root: Option<PathBuf> = None;
    let mut auth_token: Option<String> = None;
    let mut cert_fingerprint: Option<String> = None;
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("server_addr=") {
            server_addr = val.trim().parse().ok();
        } else if let Some(val) = trimmed.strip_prefix("relay_url=") {
            if !val.trim().is_empty() {
                relay_url = Some(val.trim().to_string());
            }
        } else if let Some(val) = trimmed.strip_prefix("webdav_root=") {
            if !val.trim().is_empty() {
                webdav_root = Some(PathBuf::from(val.trim()));
            }
        } else if let Some(val) = trimmed.strip_prefix("auth_token=") {
            if !val.trim().is_empty() {
                auth_token = Some(val.trim().to_string());
            }
        } else if let Some(val) = trimmed.strip_prefix("cert_fingerprint=") {
            if !val.trim().is_empty() {
                cert_fingerprint = Some(val.trim().to_string());
            }
        }
    }
    Some(SavedConfig {
        server_addr: server_addr?,
        relay_url,
        webdav_root: webdav_root?,
        auth_token,
        cert_fingerprint,
    })
}

fn save_config(
    server_addr: SocketAddr,
    relay_url: Option<String>,
    webdav_root: &Path,
    auth_token: Option<String>,
    cert_fingerprint: Option<String>,
) -> Result<()> {
    let path = config_file_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let content = serialize_saved_config(&SavedConfig {
        server_addr,
        relay_url,
        webdav_root: webdav_root.to_path_buf(),
        auth_token,
        cert_fingerprint,
    });
    fs::write(path, content)?;
    Ok(())
}

fn load_saved_config() -> Option<SavedConfig> {
    let path = config_file_path().ok()?;
    let content = fs::read_to_string(path).ok()?;
    parse_saved_config(&content)
}

pub fn load_or_create_client_id() -> uuid::Uuid {
    if let Ok(dir) = app_data_dir() {
        let id_path = dir.join("client_id.txt");
        if let Ok(raw) = fs::read_to_string(&id_path) {
            if let Ok(id) = uuid::Uuid::parse_str(raw.trim()) {
                return id;
            }
        }
        let id = uuid::Uuid::new_v4();
        let _ = fs::create_dir_all(&dir);
        let _ = fs::write(id_path, id.to_string());
        return id;
    }
    uuid::Uuid::new_v4()
}

pub fn log_file_path() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = user_home_dir().context("No se pudo determinar HOME")?;
        Ok(home
            .join("Library")
            .join("Logs")
            .join("RemoteBridgeClient.log"))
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
            if comm.contains(&current_exe_name)
                || comm.contains("client")
                || comm.contains("remotebridgeclient")
            {
                let _ = Command::new("kill").arg(pid.to_string()).output();
            }
        }
    }

    let _ = fs::remove_file(&pid_path);
}

#[cfg(not(target_os = "macos"))]
fn spawn_detached_daemon(exe: &Path, target_arg: &str, webdav_root: &Path) -> Result<()> {
    stop_previous_pid_instance();

    let log_path = prepare_log_file()?;
    let stdout_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let stderr_file = stdout_file.try_clone()?;

    let mut cmd = Command::new(exe);
    cmd.arg("--daemon")
        .arg(target_arg)
        .arg(webdav_root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }

    cmd.spawn().with_context(|| {
        format!(
            "No se pudo lanzar el proceso en segundo plano: {}",
            exe.display()
        )
    })?;
    Ok(())
}

pub fn install_and_launch_background(cfg: &RunConfig) -> Result<()> {
    let exe = resolve_clean_path(&std::env::current_exe()?);
    let log_path = prepare_log_file()?;
    let _ = save_config(
        cfg.server_addr,
        cfg.relay_url.clone(),
        &cfg.webdav_root,
        cfg.auth_token.clone(),
        cfg.cert_fingerprint.clone(),
    );
    let target_arg = cfg.target_cli_arg();

    #[cfg(target_os = "macos")]
    {
        // Detener cualquier LaunchAgent o instancia previa antes de reinstalar el bundle
        stop_macos_instances();
        let app_bundle = install_macos_app_bundle(&exe)?;

        if cfg.install_autostart {
            let plist_path = macos_plist_path()?;
            if let Some(parent) = plist_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let plist_xml = build_macos_launch_agent_plist(&app_bundle);
            fs::write(&plist_path, plist_xml)?;
            let _ = reload_macos_launch_agent(&plist_path);
        }

        // Lanzar vía LaunchServices (`open -g`) para compatibilidad completa con Privacidad de Red Local en macOS 15+
        let status = Command::new("/usr/bin/open")
            .args(["-g"])
            .arg(&app_bundle)
            .status()
            .context("No se pudo lanzar RemoteBridgeClient.app mediante /usr/bin/open")?;

        if !status.success() {
            anyhow::bail!("open devolvió estado {} al iniciar {}", status, app_bundle.display());
        }

        if cfg.install_autostart {
            println!(
                "✅ Inicio automático configurado y app instalada en {} (segundo plano).",
                app_bundle.display()
            );
        } else {
            println!("✅ Cliente iniciado en segundo plano ({}).", app_bundle.display());
        }
        println!("📝 Logs: {}", log_path.display());
        println!(
            "ℹ️ Si macOS pregunta por permiso de \"Red Local\" para Remote Bridge Client, acepta \"Permitir\"."
        );
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        if cfg.install_autostart {
            let run_cmd = build_windows_run_command(&exe, &target_arg, &cfg.webdav_root);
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
                anyhow::bail!(
                    "Error al registrar inicio automático en Windows: {}",
                    err.trim()
                );
            }
        }

        spawn_detached_daemon(&exe, &target_arg, &cfg.webdav_root)?;
        if cfg.install_autostart {
            println!(
                "✅ Inicio automático configurado en Windows y cliente activo en segundo plano."
            );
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
                &target_arg,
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

        spawn_detached_daemon(&exe, &target_arg, &cfg.webdav_root)?;
        println!("📝 Logs: {}", log_path.display());
        Ok(())
    }
}

pub fn uninstall_autostart_and_stop() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        stop_macos_instances();
        let plist_path = macos_plist_path()?;
        if plist_path.exists() {
            let _ = fs::remove_file(&plist_path);
        }
        if let Ok(app_bundle) = macos_app_bundle_path() {
            if app_bundle.exists() {
                let _ = fs::remove_dir_all(&app_bundle);
            }
        }
        if let Ok(cfg_path) = config_file_path() {
            let _ = fs::remove_file(cfg_path);
        }
        println!("🗑️ Inicio automático, app bundle y cliente en segundo plano eliminados en macOS.");
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("reg")
            .args(["delete", WINDOWS_RUN_KEY, "/v", WINDOWS_RUN_VALUE, "/f"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        stop_previous_pid_instance();
        if let Ok(cfg_path) = config_file_path() {
            let _ = fs::remove_file(cfg_path);
        }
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
        if let Ok(cfg_path) = config_file_path() {
            let _ = fs::remove_file(cfg_path);
        }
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
fn macos_app_bundle_path() -> Result<PathBuf> {
    let home = user_home_dir().context("No se pudo determinar HOME")?;
    Ok(home.join("Applications").join(MACOS_APP_NAME))
}

#[cfg(target_os = "macos")]
fn stop_macos_instances() {
    if let Ok(plist_path) = macos_plist_path() {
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
    }
    stop_previous_pid_instance();
    let _ = Command::new("pkill")
        .args(["-f", "RemoteBridgeClient.app/Contents/MacOS/RemoteBridgeClient"])
        .output();
    std::thread::sleep(std::time::Duration::from_millis(150));
}

#[cfg(target_os = "macos")]
fn install_macos_app_bundle(exe: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let app_bundle = macos_app_bundle_path()?;
    let contents = app_bundle.join("Contents");
    let macos_dir = contents.join("MacOS");
    let resources_dir = contents.join("Resources");
    fs::create_dir_all(&macos_dir)?;
    fs::create_dir_all(&resources_dir)?;

    let dest_bin = macos_dir.join(MACOS_EXEC_NAME);
    if resolve_clean_path(&dest_bin) != resolve_clean_path(exe) {
        fs::copy(exe, &dest_bin).with_context(|| {
            format!(
                "No se pudo copiar {} a {}",
                exe.display(),
                dest_bin.display()
            )
        })?;
        fs::set_permissions(&dest_bin, fs::Permissions::from_mode(0o755))?;
    }

    let has_icns = install_macos_icns(&resources_dir).is_ok();
    let info_plist = build_macos_info_plist(has_icns);
    fs::write(contents.join("Info.plist"), info_plist)?;

    let _ = Command::new("xattr")
        .args(["-dr", "com.apple.quarantine"])
        .arg(&app_bundle)
        .output();

    let sign_out = Command::new("codesign")
        .args(["--force", "--deep", "--sign", "-"])
        .arg(&app_bundle)
        .output();
    if let Ok(out) = sign_out {
        if !out.status.success() {
            eprintln!(
                "⚠️ codesign advirtió: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }

    Ok(app_bundle)
}

#[cfg(target_os = "macos")]
fn install_macos_icns(resources_dir: &Path) -> Result<()> {
    const APP_ICON_PNG: &[u8] = include_bytes!("../../assets/icon.png");
    let tmp_png = resources_dir.join("icon_256.png");
    let iconset_dir = resources_dir.join("AppIcon.iconset");
    let icns_out = resources_dir.join("AppIcon.icns");

    let _ = fs::remove_dir_all(&iconset_dir);
    fs::create_dir_all(&iconset_dir)?;
    fs::write(&tmp_png, APP_ICON_PNG)?;

    let pairs = [
        ("16", "icon_16x16.png"),
        ("32", "icon_16x16@2x.png"),
        ("32", "icon_32x32.png"),
        ("64", "icon_32x32@2x.png"),
        ("128", "icon_128x128.png"),
        ("256", "icon_128x128@2x.png"),
        ("256", "icon_256x256.png"),
    ];
    for (px, name) in pairs {
        let dst = iconset_dir.join(name);
        let status = Command::new("sips")
            .args(["-z", px, px])
            .arg(&tmp_png)
            .arg("--out")
            .arg(&dst)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            let _ = fs::remove_file(&tmp_png);
            let _ = fs::remove_dir_all(&iconset_dir);
            anyhow::bail!("sips falló generando {}", name);
        }
    }

    let status = Command::new("iconutil")
        .args(["-c", "icns"])
        .arg(&iconset_dir)
        .arg("-o")
        .arg(&icns_out)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;

    let _ = fs::remove_file(&tmp_png);
    let _ = fs::remove_dir_all(&iconset_dir);
    if status.success() && icns_out.is_file() {
        Ok(())
    } else {
        anyhow::bail!("iconutil falló al crear AppIcon.icns")
    }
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
pub fn build_macos_info_plist(has_icns: bool) -> String {
    let icon_entry = if has_icns {
        "    <key>CFBundleIconFile</key>\n    <string>AppIcon</string>\n"
    } else {
        ""
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>Remote Bridge Client</string>
    <key>CFBundleExecutable</key>
    <string>{MACOS_EXEC_NAME}</string>
    <key>CFBundleIdentifier</key>
    <string>{MACOS_LABEL}</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Remote Bridge Client</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>0.1.0</string>
    <key>CFBundleVersion</key>
    <string>1</string>
{icon_entry}    <key>LSUIElement</key>
    <true/>
    <key>NSLocalNetworkUsageDescription</key>
    <string>Remote Bridge Client necesita acceso a la red local para conectarse con el servidor Remote Bridge.</string>
    <key>NSScreenCaptureUsageDescription</key>
    <string>Remote Bridge Client necesita permiso de grabación de pantalla para compartir el escritorio remoto.</string>
    <key>NSMicrophoneUsageDescription</key>
    <string>Remote Bridge Client utiliza el audio del sistema para el passthrough de micrófono virtual.</string>
</dict>
</plist>
"#
    )
}

#[cfg(any(target_os = "macos", test))]
pub fn build_macos_launch_agent_plist(app_bundle: &Path) -> String {
    let app_s = xml_escape(&app_bundle.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{MACOS_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>/usr/bin/open</string>
        <string>-g</string>
        <string>{app_s}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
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
    target_arg: &str,
    webdav_root: &Path,
) -> String {
    format!(
        "{} --daemon {} {}",
        quote_windows_arg(&exe.to_string_lossy()),
        quote_windows_arg(target_arg),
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
    target_arg: &str,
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
        escape_desktop_arg(target_arg),
        escape_desktop_arg(&webdav_root.to_string_lossy()),
        icon_line,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_invocation_enables_autostart_and_background() {
        let action = parse_cli_args_with_context(
            [
                "client".to_string(),
                "192.168.1.50:4433".to_string(),
                ".".to_string(),
            ],
            false,
            None,
        )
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
        let daemon = parse_cli_args_with_context(
            [
                "client".to_string(),
                "--daemon".to_string(),
                "10.0.0.5:4433".to_string(),
            ],
            false,
            None,
        )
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

        let fg = parse_cli_args_with_context(
            ["client".to_string(), "--foreground".to_string()],
            false,
            None,
        )
        .unwrap();
        assert!(matches!(
            fg,
            CliAction::Run(RunConfig {
                daemon: false,
                foreground: true,
                install_autostart: false,
                ..
            })
        ));

        let no_auto = parse_cli_args_with_context(
            ["client".to_string(), "--no-autostart".to_string()],
            false,
            None,
        )
        .unwrap();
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
            parse_cli_args_with_context(
                ["client".to_string(), "--uninstall".to_string()],
                false,
                None,
            )
            .unwrap(),
            CliAction::Uninstall
        );
    }

    #[test]
    fn macos_app_bundle_launch_uses_saved_config_and_ignores_psn() {
        let saved = SavedConfig {
            server_addr: "192.168.1.53:4433".parse().unwrap(),
            relay_url: None,
            webdav_root: PathBuf::from("/Users/dev"),
            auth_token: Some("secret-123".to_string()),
            cert_fingerprint: None,
        };
        let action = parse_cli_args_with_context(
            [
                "/Users/dev/Applications/RemoteBridgeClient.app/Contents/MacOS/RemoteBridgeClient"
                    .to_string(),
                "-psn_0_123456".to_string(),
            ],
            true,
            Some(saved),
        )
        .unwrap();
        match action {
            CliAction::Run(cfg) => {
                assert!(cfg.daemon);
                assert!(cfg.launched_from_app_bundle);
                assert!(!cfg.install_autostart);
                assert_eq!(cfg.server_addr, "192.168.1.53:4433".parse().unwrap());
                assert_eq!(cfg.auth_token.as_deref(), Some("secret-123"));
            }
            other => panic!("expected Run, got {:?}", other),
        }
    }

    #[test]
    fn saved_config_roundtrip() {
        let cfg = SavedConfig {
            server_addr: "192.168.1.53:4433".parse().unwrap(),
            relay_url: Some("https://amber-falcon-4821.bridge.example.com".to_string()),
            webdav_root: PathBuf::from("/Users/rachidmoyse/My Projects"),
            auth_token: Some("pair-tok-42".to_string()),
            cert_fingerprint: Some("AA:BB:CC:DD".to_string()),
        };
        let raw = serialize_saved_config(&cfg);
        assert_eq!(parse_saved_config(&raw), Some(cfg));
    }

    #[test]
    fn macos_info_and_launch_agent_plists_are_valid() {
        let info = build_macos_info_plist(true);
        assert!(info.contains("<key>LSUIElement</key>\n    <true/>"));
        assert!(info.contains("<key>NSLocalNetworkUsageDescription</key>"));
        assert!(info.contains("<string>com.remotebridge.client</string>"));
        assert!(info.contains("<string>AppIcon</string>"));

        let agent = build_macos_launch_agent_plist(Path::new(
            "/Users/dev/A & B/Applications/RemoteBridgeClient.app",
        ));
        assert!(agent.contains("<string>/usr/bin/open</string>"));
        assert!(agent.contains("<string>-g</string>"));
        assert!(agent.contains(
            "<string>/Users/dev/A &amp; B/Applications/RemoteBridgeClient.app</string>"
        ));
        assert!(agent.contains("<key>RunAtLoad</key>\n    <true/>"));
        assert!(!agent.contains("<key>KeepAlive</key>"));
    }

    #[test]
    fn parses_global_relay_url_in_cli_args() {
        let action = parse_cli_args_with_context(
            [
                "client".to_string(),
                "--token".to_string(),
                "RB-1111-2222-3333".to_string(),
                "https://amber-falcon-4821.bridge.example.com".to_string(),
                ".".to_string(),
            ],
            false,
            None,
        )
        .unwrap();
        match action {
            CliAction::Run(cfg) => {
                assert_eq!(
                    cfg.relay_url.as_deref(),
                    Some("https://amber-falcon-4821.bridge.example.com")
                );
                assert!(!cfg.auto_discover);
                assert_eq!(cfg.auth_token.as_deref(), Some("RB-1111-2222-3333"));
            }
            other => panic!("expected Run, got {:?}", other),
        }
    }

    #[test]
    fn windows_run_command_handles_trailing_backslash() {
        let cmd = build_windows_run_command(
            Path::new(r"C:\Program Files\Remote Bridge\client.exe"),
            "192.168.1.10:4433",
            Path::new(r"C:\"),
        );
        assert_eq!(
            cmd,
            r#""C:\Program Files\Remote Bridge\client.exe" --daemon "192.168.1.10:4433" "C:\\""#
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
            "192.168.1.10:4433",
            Path::new("/home/user/My Projects"),
            Some(Path::new("/home/user/.local/share/remote-bridge/icon.svg")),
        );
        assert!(entry.contains(
            r#"Exec="/home/user/bin/client" --daemon "192.168.1.10:4433" "/home/user/My Projects""#
        ));
        assert!(entry.contains("Icon=/home/user/.local/share/remote-bridge/icon.svg"));
        assert!(entry.contains("X-GNOME-Autostart-enabled=true"));
    }
}
