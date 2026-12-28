use std::{
    collections::HashSet,
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(4);

#[cfg(windows)]
const KNOWN_PATHS: &[&str] = &[r"C:\Program Files\Tailscale\tailscale.exe"];
#[cfg(target_os = "macos")]
const KNOWN_PATHS: &[&str] = &[
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
];
#[cfg(not(any(windows, target_os = "macos")))]
const KNOWN_PATHS: &[&str] = &["/usr/bin/tailscale", "/usr/local/bin/tailscale"];

/// Known locations come first because apps started from the desktop get a minimal `PATH`.
pub fn installed() -> Vec<PathBuf> {
    let name = if cfg!(windows) {
        "tailscale.exe"
    } else {
        "tailscale"
    };
    let on_path = std::env::var_os("PATH").unwrap_or_default();
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let candidates = KNOWN_PATHS.iter().map(PathBuf::from).chain(
        std::env::split_paths(&on_path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(name)),
    );
    for path in candidates {
        // Resolved only to skip duplicates: some builds pick their behaviour from the link's name.
        if path.is_file() && seen.insert(path.canonicalize().unwrap_or_else(|_| path.clone())) {
            found.push(path);
        }
    }
    found
}

/// The app also installs `/usr/local/bin/tailscale`, a link or a short script that runs its own CLI.
pub fn belongs_to_mac_app(binary: &Path) -> bool {
    const BUNDLE: &str = "Tailscale.app/";
    const LONGEST_SCRIPT: u64 = 4096;
    let path = binary.canonicalize().unwrap_or_else(|_| binary.into());
    path.to_string_lossy().contains(BUNDLE)
        || (std::fs::metadata(&path).is_ok_and(|file| file.len() < LONGEST_SCRIPT)
            && std::fs::read_to_string(&path).is_ok_and(|script| script.contains(BUNDLE)))
}

pub fn status_json(binary: &PathBuf) -> Option<String> {
    let mut command = Command::new(binary);
    command
        .args(["status", "--json"])
        // Without this, the binary inside the macOS app bundle starts the GUI instead.
        .env("TAILSCALE_BE_CLI", "1");
    run(command, TIMEOUT)
}

/// The exit code is ignored: `status` exits with an error in states it still describes as JSON.
fn run(mut command: Command, timeout: Duration) -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut out = String::new();
        stdout.read_to_string(&mut out).ok().map(|_| out)
    });

    let deadline = Instant::now() + timeout;
    while !reader.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let finished = reader.is_finished();
    if !finished {
        kill(&mut child);
    }
    let _ = child.wait();
    finished.then(|| reader.join().ok().flatten()).flatten()
}

/// Also ends what the command started. On a Mac `/usr/local/bin/tailscale` can be a script that runs
/// the app's CLI, which would otherwise stay hung.
fn kill(child: &mut Child) {
    #[cfg(unix)]
    // SAFETY: the child is not reaped yet, so its process group still belongs to it.
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    let _ = child.kill();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn output_is_kept_even_when_the_command_fails() {
        let out = run(shell("printf hello; exit 1"), TIMEOUT);
        assert_eq!(out.as_deref(), Some("hello"));
    }

    #[test]
    fn a_hung_command_is_abandoned() {
        let started = Instant::now();
        assert_eq!(
            run(shell("exec sleep 30"), Duration::from_millis(200)),
            None
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_mac_apps_cli_is_recognised_directly_by_link_and_by_script() {
        let dir = std::env::temp_dir().join(format!("tailnet-app-{}", std::process::id()));
        let app = dir.join("Tailscale.app/Contents/MacOS");
        std::fs::create_dir_all(&app).unwrap();
        let (cli, link, script, homebrew) = (
            app.join("Tailscale"),
            dir.join("link"),
            dir.join("script"),
            dir.join("homebrew"),
        );
        std::fs::write(&cli, "").unwrap();
        std::os::unix::fs::symlink(&cli, &link).unwrap();
        std::fs::write(&script, format!("#!/bin/sh\n{} \"$@\"\n", cli.display())).unwrap();
        std::fs::write(&homebrew, "#!/bin/sh\n").unwrap();
        let found = [&cli, &link, &script, &homebrew].map(|path| belongs_to_mac_app(path));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, [true, true, true, false]);
    }

    #[test]
    fn a_hung_command_takes_its_children_with_it() {
        let pid_file = std::env::temp_dir().join(format!("tailnet-child-{}", std::process::id()));
        let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        assert_eq!(run(shell(&script), Duration::from_millis(500)), None);
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let _ = std::fs::remove_file(&pid_file);
        thread::sleep(Duration::from_millis(200));
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", pid.trim()])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&state.stdout).trim().to_string();
        assert!(
            state.is_empty() || state.starts_with('Z'),
            "still running: {state}"
        );
    }
}
