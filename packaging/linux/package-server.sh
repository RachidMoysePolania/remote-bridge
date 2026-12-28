#!/usr/bin/env bash
# Uso: package-server.sh <binario del servidor> <archivo .tar.gz de salida>
set -euo pipefail

BIN="$1"
OUT="$2"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT

install -m755 "$BIN" "$STAGE/server"
install -m755 "$ROOT/packaging/linux/install.sh" "$ROOT/packaging/linux/uninstall.sh" "$STAGE/"
install -m644 "$ROOT/assets/icon.png" "$STAGE/remote-bridge.png"
install -m644 "$ROOT/assets/icon.svg" "$STAGE/remote-bridge.svg"

mkdir -p "$(dirname "$OUT")"
tar -czf "$OUT" --owner=0 --group=0 -C "$STAGE" \
  server install.sh uninstall.sh remote-bridge.png remote-bridge.svg
