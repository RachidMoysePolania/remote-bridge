<p align="center">
  <img src="assets/icon.svg" width="112" height="112" alt="Remote Bridge Logo" />
</p>

<h1 align="center">Remote Bridge</h1>

<p align="center">
  <strong>Cross-platform QUIC/TLS 1.3 remote workspace, desktop, PTY terminal, TCP/reverse tunnel, direct file transfer, and peripheral bridge built in Rust.</strong>
</p>

<p align="center">
  <em>Connect remote laptops or workstations (macOS, Windows, Linux) to your main PC over a single multiplexed, encrypted QUIC tunnel, found automatically over Tailscale or the LAN and verified with runtime TLS TOFU pinning.</em>
</p>

---

## Overview

**Remote Bridge** lets you control and work seamlessly with one or more remote client machines from a central desktop **Server** application (powered by [GPUI](https://www.gpui.rs/)) without exposing SSH/RDP ports on the client or configuring complex VPN routing.

Clients connect outbound to the server over **QUIC (`UDP :4433`)** using **Protocol v2** with runtime-generated TLS 1.3 certificates and **Trust-On-First-Use (TOFU) SHA-256 fingerprint pinning**. Once authorized, all capabilities are multiplexed over the single QUIC connection:

```
┌─────────────────────────────────────────────────┐                 ┌──────────────────────────────────────────────────┐
│                 Server PC (GPUI)                │                 │          Client Machine (Background)             │
│                                                 │                 │                                                  │
│  • Dashboard UI (tray icon, audit log, RTT)     │   QUIC / TLS    │  • Runs at login & in background by default      │
│  • Runtime TLS 1.3 Cert + LAN Discovery (:4434) │ ◄─────────────► │  • TOFU Fingerprint Pinning + `auto` Discovery   │
│  • Live Telemetry (CPU / RAM / Disk / Battery)  │    UDP :4433    │  • Dirty-Tile RDP + Multi-Monitor + Remote Audio │
│  • Remote Desktop (Dirty-Tile SIMD + Audio)     │                 │  • Real Interactive PTY (`portable-pty`)         │
│  • Interactive ANSI PTY Terminal Window         │                 │  • Outbound TCP Proxy & Reverse Port Listeners   │
│  • Custom & Reverse TCP Port Forwarding         │                 │  • Embedded WebDAV + Direct QUIC File Server     │
│  • QUIC File Explorer (Upload & Download)       │                 │  • Bidirectional OS Clipboard Sync               │
│  • Bidirectional Clipboard + Virtual Cam/Mic    │                 │  • Virtual Mic / Camera Passthrough              │
└─────────────────────────────────────────────────┘                 └──────────────────────────────────────────────────┘
```

---

## Features

| Feature | Description |
| :--- | :--- |
| **Global Public URL (ngrok / Cloudflare Mode)** | Run the Server from **anywhere in the world** behind NAT/CGNAT with zero port forwarding. Click **Publicar** under **URL PÚBLICA GLOBAL** to connect outbound to your `relay` edge server (deployable on AWS via [infra/terraform](infra/terraform/README.md)) and instantly receive a public URL like `https://amber-falcon-4821.bridge.yourdomain.com` (or `http://<slug>.<eip>.nip.io` with zero domain cost). Inner QUIC/TLS 1.3 remains 100% end-to-end encrypted. |
| **Runtime TLS & TOFU Pinning** | The server automatically generates and persists its own unique TLS 1.3 keypair (`server_cert.der` / `server_key.der`) on first run and displays its SHA-256 fingerprint in the sidebar. Clients pin server fingerprints automatically in `known_servers.txt` (TOFU) or enforce an explicit `--fingerprint <SHA256>`. |
| **Client Authentication & Approval** | Persistent pairing token (`RB-XXXX-XXXX-XXXX`, with one-click **Copiar** and **Nuevo** regeneration, or `REMOTE_BRIDGE_TOKEN`). Clients with `--token` auto-approve; unknown clients appear in **Solicitudes Pendientes** with **Aprobar / Rechazar**, persistent UUID allowlist (`approved_clients.txt`), and one-click **Revocar**. Protocol v2 rejects mismatched client versions cleanly. |
| **Tailscale First, LAN Second** | Run `./client auto /path/to/folder` (or omit the address) to find your server on your own Tailscale computers first and by LAN broadcast second. The server shows its Tailscale address as the one to copy. See [Connecting over Tailscale](#connecting-over-tailscale). |
| **Remote Desktop (Dirty-Tiles + Audio)** | GPU-accelerated GPUI viewer with 128×128 **dirty-tile diffing** (only changed regions re-encoded and blitted on top of SIMD BGRA keyframes), **Adaptive Quality (`Auto`)** reacting to live RTT (`Auto` / `Alta` / `Media` / `Rápida`), **Remote System Audio (Client → Server)** toggle, multi-monitor switching with virtual-desktop `(x, y)` mouse offset accuracy, `F11` fullscreen, OS shortcuts, and Fit/Fill modes. |
| **True Interactive PTY Terminal** | Real OS pseudo-terminal via `portable-pty` (ConPTY on Windows, `openpty` on macOS/Linux) with **ANSI SGR color rendering**, live **Modo: PTY Directo** (every keystroke, `Tab`, arrows, `Ctrl+C`/`Ctrl+D`, `vim`, `htop`, `ssh`) or **Modo: Línea** (with command history `↑`/`↓`), PTY resize (`80×24` / `110×30` / `140×40`), and click-to-copy output. |
| **Custom & Reverse Port Forwarding** | Expose any client or client-LAN `host:port` on the server (`8080`, `10.0.0.5:5432`, `9000->internal:443`, plus quick presets `:3000`, `:5173`, `:8000`, `:8080`, `:5432`, `:6379`) AND **Reverse Port Forwarding (Server → Client)** (e.g., expose server's local Ollama `:11434` or dev server to the remote laptop). |
| **TCP / SOCKS5 Tunnel Switch** | Per-client **ON/OFF toggle switch** for `socks5h://127.0.0.1:<port>` (reusing the same port on re-enable) to route TCP traffic through the client's network (VPN / Zscaler). |
| **QUIC File Explorer & WebDAV Mount** | Dedicated **Explorador QUIC** window to browse remote folders, **upload**, and **download** arbitrarily large files directly over QUIC (64 KB streaming with live `%` progress, bypassing Windows WebDAV's 50 MB limit in both directions), alongside native WebDAV drive mounting (`net use Z:`, `mount_webdav`, `gio mount`). |
| **Bidirectional Clipboard Sync** | Per-client **ON/OFF switch** syncing text clipboards (`CF_UNICODETEXT`, `pbcopy`/`pbpaste`, `wl-copy`/`xclip`) with FNV-1a deduplication to prevent loops. |
| **Live Telemetry & Power Controls** | Real-time client **CPU %, RAM, free Disk, and Battery % / charging** every 3s, plus **Bloquear Pantalla**, **Despertar Pantalla**, and 2-click confirmed **Suspender Equipo**. |
| **System Tray, Settings & Audit Log** | System tray icon on Windows and Linux (minimize-to-tray on window close keeps the server, clients, mounts, and tunnels alive), persistent `settings.json` (`Bandeja`, `Auto-SOCKS`, `Auto-Clip`), and a collapsible timestamped **Registro de Actividad** audit drawer. |
| **Virtual Peripherals** | Stream the server's webcam (`nokhwa`) and microphone (`cpal`) to the client with clean hardware/thread release when toggled OFF. |

---

## Workspace Structure

```text
remote-bridge/
├── assets/
│   ├── icon.svg                     # Canonical vector app icon
│   ├── icon.ico                     # Multi-resolution Windows icon (16–256px)
│   └── icon.png                     # 256×256 PNG icon used in server UI
├── protocol/
│   ├── certs/cert.der               # Legacy fallback dev cert
│   └── src/
│       ├── lib.rs                   # Protocol v2 wire messages, dirty tiles, PTY, QUIC files, SHA-256 fingerprint
│       └── relay.rs                 # Public tunnel URL parser, slug generator, virtual slot addressing
├── dialer/                          # Finds the server: address parsing, order and fallback, TOFU pins, UDP discovery
├── tailnet/                         # Reads the installed Tailscale app: status, own computers, active interface
├── relay/
│   └── src/
│       ├── lib.rs                   # Zero-trust HTTP-Upgrade QUIC datagram relay + browser status page + /healthz
│       └── main.rs                  # Standalone public Relay edge binary (deployed on AWS)
├── infra/terraform/                 # Production AWS Terraform stack (EC2 ARM64, NLB TLS :443, ACM wildcard, Route 53, or nip.io)
├── server/
│   ├── build.rs                     # Embeds assets/icon.ico into server.exe (resource ID 1)
│   ├── src/
│   │   ├── main.rs                  # Slim entrypoint, QUIC listener, tray & window close lifecycle
│   │   ├── auth.rs                  # Pairing token (with regenerate) & persistent approved client allowlist
│   │   ├── tls.rs                   # Runtime TLS 1.3 cert generation (`rcgen`) & SHA-256 fingerprint
│   │   ├── state.rs                 # Shared session types, ActivityLog audit trail, SettingsStore JSON
│   │   ├── os.rs                    # WebDAV mount/unmount, OS launchers, native Windows System Tray
│   │   ├── linux_desktop.rs         # Linux tray icon (StatusNotifierItem), single instance, terminal detach
│   │   ├── net.rs                   # QUIC sessions, LAN discovery beacon, SOCKS5, direct/reverse fwd, QUIC files, audio/cam
│   │   ├── dashboard.rs             # GPUI multi-client dashboard, custom/reverse forwarding UI, audit drawer
│   │   ├── tailnet_card.rs          # Sidebar card with the Tailscale and LAN addresses to copy
│   │   ├── rdp.rs                   # Dirty-tile SIMD Remote Desktop viewer + remote audio playback
│   │   ├── terminal.rs              # ANSI-colored interactive PTY terminal window
│   │   └── files.rs                 # Direct QUIC remote file browser (upload & download)
│   └── tests/e2e_test.rs            # End-to-end integration test suite
├── client/
│   ├── build.rs                     # Embeds assets/icon.ico into client.exe (resource ID 1)
│   └── src/
│       ├── main.rs                  # QUIC client, WebDAV, dirty-tile RDP, portable-pty, audio/cam
│       ├── features.rs              # Direct QUIC upload/list/download, reverse fwd, remote audio, clipboard, telemetry, power
│       └── autostart.rs             # Cross-platform login autostart, config persistence, daemonization & PID management
└── .github/workflows/
    ├── ci.yml                       # Automated tests on push/PR (Windows, macOS, Linux)
    ├── release.yml                  # Multi-platform release builds (Windows x64, macOS ARM64/Intel, Linux x64)
    └── build-macos.yml              # Quick manual macOS ARM64 client build
```

---

## Prerequisites

- **Rust toolchain** (stable, edition 2021+) via [rustup](https://rustup.rs/)
- **Windows:** Visual Studio Build Tools (MSVC + Windows SDK). For WebDAV mounting, ensure the Windows `WebClient` service is enabled.
- **macOS:** Grant **Screen Recording**, **Accessibility**, and **Local Network** permissions to `~/Applications/RemoteBridgeClient.app` (installed automatically on first run).
- **Linux:** `libasound2-dev`, `libxdo-dev`, `libxcb-*`, `gio` (for WebDAV mounting), and optionally `v4l2loopback` (`/dev/video10`) for virtual camera injection.

---

## Building from Source

```bash
cargo build --release --workspace
```

Outputs:
- Server: `target/release/server` (or `target/release/server.exe` on Windows)
- Client: `target/release/client` (or `target/release/client.exe` on Windows)

---

## Usage

### Running the Server

```bash
./target/release/server
```

#### Linux desktop app

Install the release archive (`remote-bridge-server-linux-x64.tar.gz`) for your user. It does not need root:

```bash
mkdir -p remote-bridge-server
tar -xzf remote-bridge-server-linux-x64.tar.gz -C remote-bridge-server
./remote-bridge-server/install.sh
```

Then open **Remote Bridge Server** from the application menu. The installer adds `~/.local/bin/remote-bridge-server`, its icon and a menu entry. Run it again with a newer archive to update, then quit and reopen the server. Remove it with `~/.local/bin/remote-bridge-server-uninstall`; your token, certificate and settings in `~/.local/share/remote-bridge/` are kept.

- **Tray icon:** closing the window with **Bandeja** on keeps the server and its clients running. Reopen it by clicking the tray icon or with **Abrir Remote Bridge** in its menu; **Salir del Servidor** quits.
- **Desktops without a tray** (for example GNOME without the AppIndicator extension): closing the window minimizes it instead. Opening the app again from the menu also brings the window back.
- **Single instance:** opening the app again shows the window that is already running.
- **Port in use:** if another program holds the UDP port, the window says so and the server starts listening once the port is free. Versions up to v0.4.5 could leave a `server` process running; find it with `ss -ulnp | grep 4433`.

You need a graphical Wayland or X11 session. On Arch / CachyOS, install `alsa-lib` if the server does not start because `libasound.so.2` is missing. If a notification says it `Failed to create surface`, install the Vulkan driver for your GPU (`vulkan-radeon`, `vulkan-intel` or `nvidia-utils`). You can also run `./server` from the extracted folder without installing it.

#### All platforms

- Automatically generates a unique runtime TLS 1.3 certificate and pairing token stored in the OS app-data folder (`%LOCALAPPDATA%\RemoteBridge\` on Windows, `~/.local/share/remote-bridge/` on Linux).
- Listens on **`0.0.0.0:4433` (UDP)** for QUIC clients and **`0.0.0.0:4434` (UDP)** for auto-discovery over Tailscale and the LAN.
- Shows this computer's addresses under **DIRECCIÓN DE ESTE SERVIDOR**, with the Tailscale one first, or says why Tailscale is not available.
- Closing the window minimizes to the system tray (Windows and Linux) when **Bandeja** is active; use **Salir** (in the sidebar or tray right-click menu) to shut down cleanly.

### Running the Client

```bash
./client [OPTIONS] [auto | SERVER_IP_OR_NAME[:PORT] | PUBLIC_URL] [WEBDAV_FOLDER]
```

**Examples:**

```bash
# Connect from ANYWHERE IN THE WORLD using the Server's generated public URL (like ngrok / try.cloudflare)
./client --token RB-XXXX-XXXX-XXXX https://amber-falcon-4821.bridge.yourdomain.com /Users/you/Projects

# Find the server over Tailscale, then on the LAN; auto-approve with pairing token, install run-at-login & run in background
./client --token RB-XXXX-XXXX-XXXX auto /Users/you/Projects

# Connect to a Tailscale (MagicDNS) name or IP; the port defaults to 4433
./client --token RB-XXXX-XXXX-XXXX my-server.tail1234.ts.net /Users/you/Projects

# Connect to a specific server IP with explicit TLS fingerprint pinning
./client --token RB-XXXX-XXXX-XXXX --fingerprint AA:BB:CC:... 192.168.1.50:4433 /Users/you/Projects

# Run in the foreground for debugging (does not modify login startup)
./client --foreground --token RB-XXXX-XXXX-XXXX 192.168.1.50:4433 .

# Re-trust a server after rotating its runtime TLS certificate
./client --trust-new-cert 192.168.1.50:4433 /Users/you/Projects

# Stop the background client and remove login startup registration
./client --uninstall
```

#### Client CLI Options

| Flag | Description |
| :--- | :--- |
| *(default)* | Registers run-at-login with the provided server address (IP, host name, URL or `auto`), folder, and optional token/fingerprint, stops any previous background instance, and launches silently in the background. |
| `--token <TOKEN>` | Pairing token shown in the server sidebar (or `REMOTE_BRIDGE_TOKEN` env var) for automatic authorization. |
| `--fingerprint <SHA256>` | Explicitly pin the server's TLS SHA-256 fingerprint instead of automatic TOFU. |
| `--trust-new-cert` | Accept a new server, or replace the pinned fingerprint if the server rotated its certificate. Applies to the next successful connection only. |
| `--no-tailscale` | Do not look for the server over Tailscale. Remembered until you pass `--tailscale`. |
| `-f`, `--foreground` | Runs in the foreground attached to the current terminal without modifying login startup. |
| `--no-autostart` | Runs in the background without adding or modifying OS login startup entries. |
| `--uninstall` | Stops the running background client and removes the OS login startup registration. |
| `-h`, `--help` | Prints usage information. |

#### Autostart & Data Locations

| OS | Login Startup Registration | Data & Log Directory |
| :--- | :--- | :--- |
| **Windows** | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (`RemoteBridgeClient`) | `%LOCALAPPDATA%\RemoteBridge\` |
| **macOS** | Signed `~/Applications/RemoteBridgeClient.app` via `~/Library/LaunchAgents/com.remotebridge.client.plist` | `~/Library/Application Support/RemoteBridge/` & `~/Library/Logs/RemoteBridgeClient.log` |
| **Linux** | `~/.config/autostart/remote-bridge-client.desktop` | `~/.local/share/remote-bridge/` |

---

## Connecting over Tailscale

[Tailscale](https://tailscale.com/download) lets the server and its clients reach each other from any network, with no open ports on the router. Remote Bridge uses the Tailscale app you install; it does not include one. Without Tailscale, everything works on the LAN or through a public URL as before.

1. Install Tailscale on the server and on each client or phone, and sign in with the **same account**.
2. Start the server. **DIRECCIÓN DE ESTE SERVIDOR** shows its Tailscale address, such as `100.101.102.103:4433`, and its MagicDNS name.
3. Connect:

| Device | What to do |
| :--- | :--- |
| **Windows, macOS, Linux client** | `./client --token RB-XXXX-XXXX-XXXX auto`. No address is needed. |
| **Android, iPhone, iPad** | In **Connect**, keep **Tailscale** selected, enter the address or full MagicDNS name shown by the server, and the token. Phones do not let apps list your Tailscale devices, so the first address has to be entered; it is remembered. |

### Installing Tailscale

| System | Notes |
| :--- | :--- |
| **Windows** | Use the official installer. The first time `server.exe` starts, Windows Defender Firewall may ask about it: choose **Allow access**. Until you do, Windows blocks clients, over Tailscale too, and **Cancel** keeps them blocked. Tick **Public networks** as well if clients also connect over a LAN that Windows marks as public. |
| **macOS** | The App Store and the standalone versions both work. The `tailscale` command does not have to be installed separately. |
| **Linux** | Install the package, then run `sudo systemctl enable --now tailscaled` and `sudo tailscale up`. Open the firewall as shown below. |
| **Android, iOS** | Install the Tailscale app and turn the VPN on. |

### Linux server firewall

Clients need UDP `4433` (connection) and UDP `4434` (discovery) on the `tailscale0` interface. Use the commands for your firewall:

```bash
# ufw (CachyOS, Ubuntu)
sudo ufw allow in on tailscale0 to any port 4433:4434 proto udp

# firewalld (Fedora). If tailscale0 is already in a zone, use that zone instead of a new one.
sudo firewall-cmd --permanent --new-zone=tailscale
sudo firewall-cmd --permanent --zone=tailscale --add-interface=tailscale0
sudo firewall-cmd --permanent --zone=tailscale --add-port=4433-4434/udp
sudo firewall-cmd --reload

# nftables, if your input chain is "inet filter input"
sudo nft add rule inet filter input iifname "tailscale0" udp dport 4433-4434 accept
```

If your tailnet has custom access rules, they must also allow UDP `4433` and `4434` to the server.

### How the client picks an address

| You gave the client | It tries, in order |
| :--- | :--- |
| `auto`, or nothing | Your Tailscale computers, the LAN, then the last address you gave it |
| A LAN IP it has paired with | The same server over Tailscale, that IP, then the same server on the LAN |
| A Tailscale IP or a host name it has paired with | That address, then the same server over Tailscale and on the LAN |
| An address it has never connected to | Only that address |
| A public URL | Only that URL |

A server is recognised by its TLS fingerprint, not by its address:

- **Existing setups keep working.** A saved LAN address is not rewritten. Once Tailscale is on at both ends, the client starts using it for that same server, and goes back to the LAN address when Tailscale is off.
- **Discovery is only a hint.** Any device can claim to be your server. The client checks the certificate before it sends anything, so the pairing token never reaches a server whose fingerprint does not match.
- **A paired client does not adopt a new server by itself.** With `auto`, it ignores servers it has not paired with, unless you give it a new `--token` or `--trust-new-cert`.
- **Being on your tailnet grants nothing.** The pairing token or your approval is still required.

### Limits

- `auto` asks only online computers signed in with your own Tailscale account. For a server that is tagged, or shared by another user, give its address or name.
- On iPhone and iPad, Apple restricts broadcast, so searching the local network can find nothing. Enter the address instead.
- iOS does not tell apps whether Tailscale is installed, only whether it is connected.

---

## Running Tests

```bash
# Unit tests across all crates
cargo test --workspace --bins --lib

# Address order, fallback and fingerprint checks against real QUIC servers
cargo test -p dialer

# Full end-to-end integration test suite
cargo test -p server --test e2e_test
```

---

## Multi-Device Control & Peer-to-Peer Mesh

Remote Bridge supports controlling and interconnecting multiple devices at the same time from the Server Dashboard (or Mobile Controller):
- **Multi-Control Wall (2×2 / up to 6 screens)**: Click **Multi** in the sidebar (or **Abrir Multi-Control (4 Pantallas)**) to open 3–4+ live Remote Desktop sessions side by side in one interactive grid. Click any screen to focus keyboard & mouse input, adjust global quality (`Auto`/`Media`/`Rápida`), or pop any screen out into its own standalone window (`↗`).
- **Direct Device-to-Device File Copy**: Inside any device's QUIC File Explorer, pick another connected device in the **Copiar directo a otro dispositivo** bar and click **Copiar → \<Destino\>** to stream files directly from Device A → Device B in 64 KB chunks with zero temp files on the Server.
- **Device-to-Device Port Forwarding**: In the **Puentes entre Dispositivos (Multi-Device Mesh)** card, expose a TCP service on Device B (`host:port`) directly on a local port of Device A (`listen_port->host:port`).
- **Device-to-Device SOCKS5 Proxy**: Route all traffic from Device A's local SOCKS5 port (`127.0.0.1:1080`) out through Device B's internet/LAN/VPN connection.

### Multi-Platform Releases (Windows, macOS, Linux, Android & iOS)
Push a `v*` tag (e.g. `git tag v0.4.0 && git push origin v0.4.0`) or run the **Multi-Platform Release** workflow manually (`.github/workflows/release.yml`) to build and publish **Server**, **Client**, **Relay**, **Android APK**, and **iOS XCFramework + SwiftUI package** with `SHA256SUMS.txt`.

---

## Mobile Apps (Android & iOS)

Remote Bridge includes native **Android** (Kotlin + Jetpack Compose) and **iOS** (SwiftUI) apps powered by a shared Rust engine ([`mobile-core/`](mobile-core/)) that speaks the exact same QUIC, LAN Discovery, TOFU TLS pinning, and Global Relay protocol. **Tailscale** is the default way to connect; **Local** and **Public URL** are one tap away, and each address is remembered. The token is not stored on the phone.

Both mobile apps support **dual modes** simultaneously:
- **Mobile Client Mode**: Joins a Remote Bridge Server as a device node—exposing the phone's shared folder, bidirectional clipboard sync, and live battery/RAM/storage telemetry.
- **Mobile Controller Mode**: Authenticates with the Server's Auth Token to monitor connected PCs, send Power actions (Lock/Wake/Sleep), control live Remote Desktop (touch/drag/keyboard + adaptive quality), open an interactive Remote Terminal, and browse/download/upload files over direct QUIC.

### Android (Native on Windows / Linux / macOS)
1. Install Android Studio (SDK 35 + NDK) and `cargo-ndk`:
   ```powershell
   rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
   cargo install cargo-ndk
   ```
2. Build the Rust JNI libraries and open `mobile/android` in Android Studio:
   ```powershell
   cd mobile/android
   .\build-rust.ps1
   ```

### iOS (Windows via WSL Ubuntu + `xtool`, or macOS Xcode)
1. Inside WSL Ubuntu with Swift 6, `xtool`, and the Darwin iOS SDK installed:
   ```bash
   cd /mnt/c/Users/<you>/Documents/Projects/remote-bridge/mobile/ios
   xtool dev build     # produces xtool/RemoteBridgeMobile.app
   xtool dev run       # signs and deploys to a USB-connected iPhone
   ```
2. To enable live Rust QUIC + Global Relay inside the iOS app, drop `RemoteBridgeMobileFFI.xcframework` (built via GitHub Actions `Build Mobile Apps` workflow or `./mobile/ios/build-xcframework.sh` on macOS) into `mobile/ios/Frameworks/` and re-run `xtool dev build`.

---

## Security Notes

- Transport encryption uses **QUIC / TLS 1.3** (`quinn` + `rustls`) with per-installation runtime certificates (`server_cert.der` / `server_key.der`) and **client TOFU SHA-256 pinning** (`known_servers.txt`).
- Pairing tokens can be rotated anytime via the **Nuevo** button in the sidebar, and individual clients can be revoked permanently via **Revocar**.
- The pairing token is sent only after the server's certificate matches the pinned fingerprint. See [How the client picks an address](#how-the-client-picks-an-address).
- Only expose UDP ports `4433` and `4434` on trusted networks (Tailscale, LAN, WireGuard, etc.).
