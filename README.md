<p align="center">
  <img src="assets/icon.svg" width="112" height="112" alt="Remote Bridge Logo" />
</p>

<h1 align="center">Remote Bridge</h1>

<p align="center">
  <strong>Cross-platform QUIC/TLS 1.3 remote workspace, desktop, terminal, TCP tunnel, and peripheral bridge built in Rust.</strong>
</p>

<p align="center">
  <em>Connect remote laptops or workstations (macOS, Windows, Linux) to your main PC over a single multiplexed, encrypted QUIC tunnel.</em>
</p>

---

## Overview

**Remote Bridge** lets you control and work seamlessly with one or more remote client machines from a central desktop **Server** application (powered by [GPUI](https://www.gpui.rs/)) without exposing SSH/RDP ports on the client or configuring complex VPN routing.

Clients connect outbound to the server over **QUIC (`UDP :4433`)** with embedded TLS 1.3 certificate pinning. Once registered, all capabilities are multiplexed over the single QUIC connection:

```
┌───────────────────────────────────────────────┐                 ┌────────────────────────────────────────────────┐
│                Server PC (GPUI)               │                 │          Client Machine (Background)           │
│                                               │                 │                                                │
│  • Dashboard UI (multi-client + live RTT)     │   QUIC / TLS    │  • Runs at login & in background by default    │
│  • Remote Desktop Viewer (GPU accelerated)    │ ◄─────────────► │  • Screen capture (xcap) + input (enigo)       │
│  • Remote Terminal Window                     │    UDP :4433    │  • Persistent shell (PowerShell / zsh / bash)  │
│  • TCP / SOCKS5 Tunnel (ON/OFF switch)        │                 │  • Outbound TCP proxy (client VPN / Zscaler)   │
│  • Native WebDAV Drive Mount (IDE access)     │                 │  • Embedded streaming WebDAV server            │
│  • Server Webcam & Mic capture                │                 │  • Virtual Mic / Camera passthrough            │
└───────────────────────────────────────────────┘                 └────────────────────────────────────────────────┘
```

---

## Features

| Feature | Description |
| :--- | :--- |
| **Remote Desktop** | Dedicated GPU-accelerated GPUI viewer streaming up to 1080p at ~30 FPS (JPEG) with mouse move/click/scroll, keyboard & modifier combos, OS-aware shortcuts (`Cmd` on macOS, `Ctrl` on Windows/Linux), server clipboard paste, and Fit/Fill scaling modes. |
| **Remote Terminal** | Interactive shell window opened directly from the server dashboard. Spawns PowerShell on Windows or `$SHELL`/`zsh`/`bash`/`sh` on macOS & Linux inside the client's shared folder, with live color-coded stdout/stderr, ANSI stripping, command history (`↑`/`↓`), `Ctrl+C` interrupt, clipboard paste/copy, and a bounded 2,000-line scrollback buffer. |
| **TCP / SOCKS5 Tunnel Switch** | Per-client **ON/OFF toggle switch** that starts or stops a local `socks5h://127.0.0.1:<port>` proxy on the server to route TCP traffic through the client's network (ideal for accessing corporate VPN / Zscaler resources). Turning it OFF immediately closes the listener and drops active tunneled streams. |
| **WebDAV Workspace Mounting** | Exposes a folder on the client via an embedded streaming WebDAV server and mounts it directly on the server OS (`net use Z:` on Windows, `mount_webdav` on macOS, `gio mount` on Linux) so you can open remote projects in your local IDE. |
| **Virtual Peripherals** | Stream the server's webcam (`nokhwa`) and microphone (`cpal`) to the client (routing audio to virtual audio devices like VB-Cable / BlackHole, and video to `/dev/video10` on Linux). |
| **Run-at-Login & Background Client** | Running the client automatically registers OS login startup (Windows `HKCU\...\Run` with hidden console, macOS `LaunchAgent`, Linux XDG `.desktop` autostart) and runs silently in the background with automatic reconnection and sleep prevention (`keepawake`). |
| **Multi-Client Dashboard** | Manage multiple connected clients simultaneously with live RTT latency quality indicators and per-feature status badges. |

---

## Workspace Structure

```text
remote-bridge/
├── assets/
│   ├── icon.svg                     # Canonical vector app icon
│   ├── icon.ico                     # Multi-resolution Windows icon (16–256px)
│   └── icon.png                     # 256×256 PNG icon used in server UI
├── protocol/
│   ├── certs/cert.der               # Embedded TLS server certificate (pinned by clients)
│   └── src/lib.rs                   # Shared bincode wire messages & stream types
├── server/
│   ├── build.rs                     # Embeds assets/icon.ico into server.exe (resource ID 1)
│   ├── certs/key.der                # TLS private key for the QUIC server
│   ├── examples/
│   │   ├── gen_certs.rs             # Generates self-signed TLS cert & private key
│   │   └── gen_icons.rs             # Regenerates assets/icon.ico & icon.png from icon.svg
│   ├── src/main.rs                  # GPUI dashboard, RDP, Terminal, SOCKS5, WebDAV mount, QUIC server
│   └── tests/e2e_test.rs            # End-to-end integration test suite
├── client/
│   ├── build.rs                     # Embeds assets/icon.ico into client.exe (resource ID 1)
│   └── src/
│       ├── main.rs                  # QUIC client, WebDAV, RDP capture/input, Terminal, Audio/Cam
│       └── autostart.rs             # Cross-platform login autostart, daemonization & PID management
└── .github/workflows/
    └── build-macos.yml              # GitHub Actions workflow to build macOS ARM64 client binary
```

---

## Prerequisites

- **Rust toolchain** (stable, edition 2021+) via [rustup](https://rustup.rs/)
- **Windows:** Visual Studio Build Tools (MSVC + Windows SDK for `rc.exe` icon embedding). For WebDAV mounting, ensure the Windows `WebClient` service is enabled.
- **macOS:** Grant **Screen Recording** and **Accessibility** permissions to the `client` binary (or Terminal/LaunchAgent) for Remote Desktop capture and input control.
- **Linux:** `gio` (for WebDAV mounting), X11/Wayland capture support, and optionally `v4l2loopback` (`/dev/video10`) for virtual camera injection.

---

## Building from Source

### 1. (Optional) Regenerate TLS Certificates

The repository includes development certificates under `protocol/certs/cert.der` and `server/certs/key.der`. Before deploying, generate your own unique keypair so only your clients trust your server:

```bash
cargo run -p server --example gen_certs
```

> Both `server` and `client` embed the certificate at compile time (`include_bytes!`), so rebuild both binaries after regenerating certificates.

### 2. Build Release Binaries

```bash
cargo build --release --workspace
```

Outputs:
- Server: `target/release/server` (or `target/release/server.exe` on Windows)
- Client: `target/release/client` (or `target/release/client.exe` on Windows)

### Building the macOS Apple Silicon Client via GitHub Actions

A manual workflow is included in [.github/workflows/build-macos.yml](.github/workflows/build-macos.yml) (`workflow_dispatch`) that compiles `client` for `aarch64-apple-darwin` and uploads the `client-macos-arm64` artifact.

---

## Usage

### Running the Server

Launch the server binary on your main PC:

```bash
./target/release/server
```

- Listens on **`0.0.0.0:4433` (UDP)** for incoming QUIC client connections.
- Make sure UDP port `4433` is allowed through your server firewall (or LAN/Tailscale/ZeroTier).
- Select any connected client in the left sidebar to:
  - Toggle the **Túnel TCP / Proxy SOCKS5** switch ON/OFF and copy the `socks5h://127.0.0.1:<port>` address.
  - **Mount / Unmount** the client's WebDAV workspace as a native drive or copy its local HTTP URL.
  - Open **Escritorio Remoto** (Remote Desktop) or **Terminal Remota** (Remote Shell) in dedicated windows.
  - Stream your server **Camera** or **Microphone** to the client.

### Running the Client

```bash
./client [OPTIONS] [SERVER_IP:PORT] [WEBDAV_FOLDER]
```

**Examples:**

```bash
# Default: registers run-at-login AND starts silently in the background
./client 192.168.1.50:4433 /Users/you/Projects

# Windows example
client.exe 192.168.1.50:4433 C:\Users\you\Projects

# Run in the foreground for debugging (does not modify login startup)
./client --foreground 192.168.1.50:4433 .

# Run in the background without registering login startup
./client --no-autostart 192.168.1.50:4433 /path/to/folder

# Stop the background client and remove login startup registration
./client --uninstall
```

#### Client CLI Options

| Flag | Description |
| :--- | :--- |
| *(default)* | Registers run-at-login with the provided server address and folder, stops any previous background instance, and launches silently in the background. |
| `-f`, `--foreground` | Runs in the foreground attached to the current terminal without modifying login startup. |
| `--no-autostart` | Runs in the background without adding or modifying OS login startup entries. |
| `--uninstall` | Stops the running background client and removes the OS login startup registration. |
| `-h`, `--help` | Prints usage information. |

#### Autostart & Log Locations

| OS | Login Startup Registration | Log File |
| :--- | :--- | :--- |
| **Windows** | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (`RemoteBridgeClient`) | `%LOCALAPPDATA%\RemoteBridge\client.log` |
| **macOS** | Installs signed `~/Applications/RemoteBridgeClient.app` (`LSUIElement=true`, `NSLocalNetworkUsageDescription`) launched via `~/Library/LaunchAgents/com.remotebridge.client.plist` (`/usr/bin/open -g`) | `~/Library/Logs/RemoteBridgeClient.log` |
| **Linux** | `~/.config/autostart/remote-bridge-client.desktop` | `~/.local/share/remote-bridge/client.log` |

*(Background log files are automatically truncated on startup if they exceed 5 MB.)*

---

## Updating the App Icon

The canonical vector icon lives at [assets/icon.svg](assets/icon.svg). After editing it, regenerate the multi-resolution Windows `.ico` and UI `.png` assets:

```bash
cargo run -p server --example gen_icons
```

Then rebuild the binaries so `server/build.rs` and `client/build.rs` re-embed `assets/icon.ico`.

---

## Running Tests

```bash
# Unit tests (client autostart/CLI + server terminal/ANSI utilities)
cargo test --workspace --bins --lib

# Full end-to-end test (QUIC registration, SOCKS5, WebDAV, RDP, Camera, Mic, Terminal)
cargo test -p server --test e2e_test
```

---

## Security Notes

- Transport encryption uses **QUIC / TLS 1.3** (`quinn` + `rustls`), and clients pin the server's certificate (`protocol/certs/cert.der`).
- Always run `cargo run -p server --example gen_certs` to replace the default development keypair before using Remote Bridge outside trusted test environments.
- Keep `server/certs/key.der` private and only expose UDP port `4433` on trusted networks (LAN, WireGuard, Tailscale, etc.).
