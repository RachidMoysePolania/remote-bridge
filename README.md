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
│  • Dashboard UI (auth approval, live RTT)     │   QUIC / TLS    │  • Runs at login & in background by default    │
│  • Live Client Telemetry (CPU/RAM/Disk/Batt)  │ ◄─────────────► │  • Screen capture (xcap) + input (enigo)       │
│  • Remote Desktop (GPU + multi-monitor)       │    UDP :4433    │  • Persistent shell (PowerShell / zsh / bash)  │
│  • Remote Terminal + Power Controls           │                 │  • Outbound TCP proxy & Local Port Forwarding  │
│  • TCP / SOCKS5 Tunnel (ON/OFF switch)        │                 │  • Embedded WebDAV + Direct QUIC File Upload   │
│  • Port Forwarding + Direct QUIC Upload       │                 │  • Bidirectional OS Clipboard Sync             │
│  • Bidirectional Clipboard + Cam/Mic          │                 │  • Virtual Mic / Camera passthrough            │
└───────────────────────────────────────────────┘                 └────────────────────────────────────────────────┘
```

---

## Features

| Feature | Description |
| :--- | :--- |
| **Client Authentication & Approval** | The server generates a persistent pairing token (`RB-XXXX-XXXX-XXXX`, configurable via `REMOTE_BRIDGE_TOKEN`). Clients passing `--token <TOKEN>` are approved automatically; unknown clients appear in a **Solicitudes Pendientes** section in the server sidebar with **Aprobar** / **Rechazar** controls, persistent UUID allowlist (`approved_clients.txt`), and a one-click **Revocar** button. |
| **Remote Desktop** | Dedicated GPU-accelerated GPUI viewer with SIMD direct-to-BGRA decoding (`zune-jpeg`), frame deduplication, multi-monitor switching, quality presets (`Alta` / `Media` / `Rápida`), live FPS & KB/s telemetry, `F11` fullscreen, mouse/keyboard/scroll, OS-aware shortcuts, clipboard paste, and Fit/Fill scaling. |
| **Remote Terminal** | Interactive shell window opened directly from the server dashboard. Spawns PowerShell on Windows or `$SHELL`/`zsh`/`bash`/`sh` on macOS & Linux inside the client's shared folder, with live color-coded stdout/stderr, ANSI stripping, full cursor editing (`←`/`→`/`Home`/`End`/`Delete`), command history (`↑`/`↓`), `Ctrl+C` interrupt, click-to-copy lines, and a bounded 2,000-line scrollback buffer. |
| **TCP / SOCKS5 Tunnel Switch** | Per-client **ON/OFF toggle switch** that starts or stops a local `socks5h://127.0.0.1:<port>` proxy (reusing the same port on re-enable) to route TCP traffic through the client's network (ideal for corporate VPN / Zscaler resources). Turning it OFF immediately closes the listener and drops active tunneled streams. |
| **Local TCP Port Forwarding** | Expose services running on the client's `localhost` (quick presets `:3000`, `:5173`, `:8000`, `:8080`, `:5432`, `:6379`) directly on the server's `127.0.0.1` with one-click **Abrir**, **Copiar**, and **Detener** buttons — ideal for previewing remote dev servers or connecting to remote databases. |
| **WebDAV Mount & Direct QUIC Upload** | Mount the client's shared folder natively (`net use Z:` on Windows, `mount_webdav` on macOS, `gio mount` on Linux) with an **Abrir Carpeta** shortcut, or use **Enviar Archivo** to stream arbitrarily large files directly over QUIC (64 KB chunks with live `%` progress), bypassing Windows WebDAV's 50 MB file-size limit. |
| **Bidirectional Clipboard Sync** | Per-client **ON/OFF switch** that continuously syncs text clipboards between server and client (`CF_UNICODETEXT` on Windows, `pbcopy`/`pbpaste` on macOS, `wl-copy`/`xclip` on Linux) with FNV-1a hash deduplication to prevent echo loops. |
| **Live Telemetry & Power Controls** | Real-time client **CPU %, RAM, free Disk space, and Battery % / charging status** updated every 3 seconds in the client header, plus one-click **Bloquear Pantalla**, **Despertar Pantalla**, and 2-click confirmed **Suspender Equipo** actions. |
| **Virtual Peripherals** | Stream the server's webcam (`nokhwa`) and microphone (`cpal`) to the client with clean hardware/thread shutdown when toggled OFF. |
| **Run-at-Login & Background Client** | Running the client automatically registers OS login startup (Windows `HKCU\...\Run` with hidden console, signed macOS `~/Applications/RemoteBridgeClient.app` + `LaunchAgent`, Linux XDG `.desktop` autostart) and runs silently in the background with automatic reconnection and connected-only sleep prevention (`keepawake`). |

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
│   ├── src/
│   │   ├── main.rs                  # GPUI dashboard, RDP, Terminal, SOCKS5, Port Fwd, Upload, Clipboard, Telemetry
│   │   └── auth.rs                  # Pairing token generation & persistent approved client allowlist
│   └── tests/e2e_test.rs            # End-to-end integration test suite
├── client/
│   ├── build.rs                     # Embeds assets/icon.ico into client.exe (resource ID 1)
│   └── src/
│       ├── main.rs                  # QUIC client, WebDAV, RDP capture/input, Terminal, Audio/Cam
│       ├── features.rs              # Direct QUIC file upload, bidirectional clipboard, telemetry, power actions
│       └── autostart.rs             # Cross-platform login autostart, token config, daemonization & PID management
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
  - Copy the **Token de Emparejamiento** (`RB-XXXX-XXXX-XXXX`) or **Approve / Reject** pending client requests in the sidebar (and **Revoke** access anytime).
  - Monitor live client **CPU, RAM, Disk, and Battery** telemetry in the header.
  - Toggle the **Túnel TCP / Proxy SOCKS5** switch ON/OFF and copy the `socks5h://127.0.0.1:<port>` address.
  - **Mount / Unmount** the client's WebDAV workspace, open the mounted folder, or click **Enviar Archivo** for direct QUIC file upload (no 50 MB WebDAV limit).
  - Forward remote `localhost` ports (`:3000`, `:5173`, `:8000`, `:8080`, `:5432`, `:6379`) to the server with one-click **Abrir / Copiar / Detener**.
  - Open **Escritorio Remoto** (Remote Desktop), **Terminal Remota** (Remote Shell), or trigger **Bloquear / Despertar / Suspender**.
  - Toggle **Portapapeles Bidireccional**, **Cámara**, or **Micrófono**.

### Running the Client

```bash
./client [OPTIONS] [SERVER_IP:PORT] [WEBDAV_FOLDER]
```

**Examples:**

```bash
# Default: registers run-at-login AND starts silently in the background (auto-approved with --token)
./client --token RB-XXXX-XXXX-XXXX 192.168.1.50:4433 /Users/you/Projects

# Windows example (or approve interactively from the server sidebar if --token is omitted)
client.exe 192.168.1.50:4433 C:\Users\you\Projects

# Run in the foreground for debugging (does not modify login startup)
./client --foreground --token RB-XXXX-XXXX-XXXX 192.168.1.50:4433 .

# Run in the background without registering login startup
./client --no-autostart 192.168.1.50:4433 /path/to/folder

# Stop the background client and remove login startup registration
./client --uninstall
```

#### Client CLI Options

| Flag | Description |
| :--- | :--- |
| *(default)* | Registers run-at-login with the provided server address, folder, and optional token, stops any previous background instance, and launches silently in the background. |
| `--token <TOKEN>` | Pairing token shown in the server sidebar (or set `REMOTE_BRIDGE_TOKEN` env var) for automatic client authorization without manual approval. |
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
