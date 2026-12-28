# Remote Bridge — iOS App (SwiftUI + WSL `xtool` + Rust XCFramework)

Native SwiftUI iOS app designed to build both:
- **Directly on Windows via WSL Ubuntu + `xtool` + Swift 6 + Darwin iOS SDK**, and
- **On macOS / GitHub Actions with `RemoteBridgeMobileFFI.xcframework` linked for full Rust QUIC + Global Relay transport**.

## Modes Supported
- **Mobile Client Mode (Server → iPhone Remote Screen)**: Registers the iPhone/iPad with a Remote Bridge Server (Tailscale by default, local network, or Global Relay URL), sharing:
  - **Live Screen Streaming (`ReplayKit` + in-app fallback)**: Tap **Start Screen Share (ReplayKit)** in the Connect tab to stream your iPhone screen live to your Windows Server's Remote Desktop viewer, complete with a live remote pointer overlay and clipboard text injection when the Server clicks/types. *(Note: Apple's iOS sandbox restricts third-party apps from injecting OS-wide synthetic touches into other apps.)*
  - `Documents/RemoteBridgeShared` folder, `UIPasteboard` clipboard sync, peer port forwarding/SOCKS5, and live battery/RAM/storage telemetry.
- **Mobile Controller Mode**: Control connected PCs with live Remote Desktop (touch/drag/keyboard), interactive Remote Terminal, direct QUIC File Explorer (with `fileImporter` upload & `ShareLink` download), and Power controls (Lock/Wake/Sleep).

## Building on Windows via WSL Ubuntu (`xtool`)
```bash
cd /mnt/c/Users/ARIANNA/Documents/Projects/remote-bridge/mobile/ios
xtool dev build
```
To deploy and sign directly onto a USB-connected iPhone from WSL:
```bash
xtool dev run
```

## Linking the Rust `mobile-core` Engine (`RemoteBridgeMobileFFI.xcframework`)
`Package.swift` automatically detects `Frameworks/RemoteBridgeMobileFFI.xcframework`.
1. Either download the `RemoteBridgeMobileFFI.xcframework` artifact built by GitHub Actions (`.github/workflows/build-mobile.yml`), **or** run `./build-xcframework.sh` on macOS.
2. Place `RemoteBridgeMobileFFI.xcframework` into `mobile/ios/Frameworks/`.
3. Re-run `xtool dev build` (in WSL) or `xtool dev run` — Swift automatically compiles with `#if canImport(RemoteBridgeMobileFFI)` enabled!
