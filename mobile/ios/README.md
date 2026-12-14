# Remote Bridge — iOS App (SwiftUI + WSL `xtool` + Rust XCFramework)

Native SwiftUI iOS app designed to build both:
- **Directly on Windows via WSL Ubuntu + `xtool` + Swift 6 + Darwin iOS SDK**, and
- **On macOS / GitHub Actions with `RemoteBridgeMobileFFI.xcframework` linked for full Rust QUIC + Global Relay transport**.

## Modes Supported
- **Mobile Client Mode**: Registers the iPhone/iPad with a Remote Bridge Server (Direct IP:PORT, LAN `auto`, or Global Relay URL), exposing the app's `Documents/RemoteBridgeShared` folder, `UIPasteboard` clipboard sync, and live battery/RAM/storage telemetry.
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
