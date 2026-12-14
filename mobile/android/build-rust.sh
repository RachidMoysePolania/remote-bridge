#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
JNI_LIBS="${SCRIPT_DIR}/app/src/main/jniLibs"

# Auto-detect Android NDK when ANDROID_NDK_HOME is unset or empty
if [[ -z "${ANDROID_NDK_HOME:-}" ]]; then
  if [[ -n "${ANDROID_NDK_LATEST_HOME:-}" ]]; then
    export ANDROID_NDK_HOME="${ANDROID_NDK_LATEST_HOME}"
  elif [[ -n "${ANDROID_NDK_ROOT:-}" ]]; then
    export ANDROID_NDK_HOME="${ANDROID_NDK_ROOT}"
  elif [[ -d "${ANDROID_HOME:-/usr/local/lib/android/sdk}/ndk" ]]; then
    export ANDROID_NDK_HOME="$(ls -d "${ANDROID_HOME:-/usr/local/lib/android/sdk}/ndk"/* | sort -V | tail -n 1)"
  fi
fi

echo "Using ANDROID_NDK_HOME=${ANDROID_NDK_HOME:-<unset>}"

cd "${REPO_ROOT}"
cargo ndk \
  -t arm64-v8a \
  -t armeabi-v7a \
  -t x86_64 \
  -o "${JNI_LIBS}" \
  build -p mobile-core --release

echo "Built Android JNI libraries into ${JNI_LIBS}"
