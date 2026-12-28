# Remote Bridge — Android App (Kotlin + Jetpack Compose + Rust JNI)

Native Android app backed by the shared Rust `mobile-core` crate via JNI (`libmobile_core.so`).

## Modes Supported
- **Mobile Client Mode (Server → Android Remote Control)**: Registers the phone with your Windows/macOS/Linux Remote Bridge Server (Tailscale by default, local network, or Global Relay URL `https://...`), sharing:
  - **Live Screen Capture (`MediaProjection` foreground service)**: Tap **Start Screen Share** in the Connect tab so your Server PC can view your phone screen in Remote Desktop (including inside the 4-screen Multi-Control wall).
  - **Full Remote Touch & Keyboard Control (`AccessibilityService`)**: Tap **Enable Touch Control** in the Connect tab to enable *Remote Bridge Touch Control* in Android Accessibility Settings — lets you left-click (tap), drag (swipe), scroll, right-click (Back), middle-click/Home (Home), Alt+Tab (Recents), Lock, and type text directly from your Windows Server!
  - `Documents/RemoteBridgeShared` files, bidirectional clipboard, peer port forwarding/SOCKS5, and live battery/RAM/storage telemetry.
- **Mobile Controller Mode**: Authenticate with the Server's Auth Token to monitor connected PCs, run Power commands (Lock/Wake/Sleep), stream live Remote Desktop with touch + keyboard input, open an interactive Remote Terminal, and browse/download/upload remote files over direct QUIC.

## Building on Windows (Native)
1. Install Android Studio (with Android SDK 35 + NDK) and set `ANDROID_NDK_HOME`.
2. Install Rust Android targets and `cargo-ndk`:
   ```powershell
   rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
   cargo install cargo-ndk
   ```
3. Compile the Rust JNI shared libraries into `app/src/main/jniLibs/`:
   ```powershell
   .\build-rust.ps1
   ```
4. Open `mobile/android` in Android Studio (or run `gradle assembleDebug`) to build & install the APK.
