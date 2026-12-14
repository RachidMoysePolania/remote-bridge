# Build Rust mobile-core shared libraries (.so) for Android ABIs on Windows
# Prerequisites:
#   1. Android NDK installed (set ANDROID_NDK_HOME)
#   2. cargo install cargo-ndk
#   3. rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android

$ErrorActionPreference = "Stop"
$RepoRoot = Resolve-Path "$PSScriptRoot\..\.."
$JniLibs = Join-Path $PSScriptRoot "app\src\main\jniLibs"

Push-Location $RepoRoot
try {
    cargo ndk `
        -t arm64-v8a `
        -t armeabi-v7a `
        -t x86_64 `
        -o $JniLibs `
        build -p mobile-core --release
    Write-Host "Built Android JNI libraries into $JniLibs" -ForegroundColor Green
} finally {
    Pop-Location
}
