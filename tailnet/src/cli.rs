use std::{
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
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
pub fn find() -> Option<PathBuf> {
    let name = if cfg!(windows) {
        "tailscale.exe"
    } else {
        "tailscale"
    };
    let on_path = std::env::var_os("PATH").unwrap_or_default();
    KNOWN_PATHS
        .iter()
        .map(PathBuf::from)
        .chain(
            std::env::split_paths(&on_path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(name)),
        )
        .find(|path| path.is_file())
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
        let _ = child.kill();
    }
    let _ = child.wait();
    finished.then(|| reader.join().ok().flatten()).flatten()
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
}
