#!/usr/bin/env bash
# Build RemoteBridgeMobileFFI.xcframework from Rust mobile-core (run on macOS or GitHub Actions macos-latest).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
OUT_DIR="${SCRIPT_DIR}/Frameworks"
XCFRAMEWORK="${OUT_DIR}/RemoteBridgeMobileFFI.xcframework"
HEADERS_DIR="${REPO_ROOT}/mobile-core/include"

cd "${REPO_ROOT}"

rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios

cargo build -p mobile-core --release --target aarch64-apple-ios
cargo build -p mobile-core --release --target aarch64-apple-ios-sim
cargo build -p mobile-core --release --target x86_64-apple-ios

mkdir -p "${OUT_DIR}" "${REPO_ROOT}/target/ios-sim-universal"
lipo -create \
  "${REPO_ROOT}/target/aarch64-apple-ios-sim/release/libmobile_core.a" \
  "${REPO_ROOT}/target/x86_64-apple-ios/release/libmobile_core.a" \
  -output "${REPO_ROOT}/target/ios-sim-universal/libmobile_core.a"

rm -rf "${XCFRAMEWORK}"
xcodebuild -create-xcframework \
  -library "${REPO_ROOT}/target/aarch64-apple-ios/release/libmobile_core.a" \
  -headers "${HEADERS_DIR}" \
  -library "${REPO_ROOT}/target/ios-sim-universal/libmobile_core.a" \
  -headers "${HEADERS_DIR}" \
  -output "${XCFRAMEWORK}"

echo "Built ${XCFRAMEWORK}"
