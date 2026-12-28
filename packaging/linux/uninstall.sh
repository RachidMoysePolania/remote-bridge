#!/usr/bin/env bash
# Desinstala Remote Bridge Server del usuario actual. Conserva el token, el certificado y los ajustes.
set -euo pipefail

APP_ID="remote-bridge-server"
BIN_DIR="$HOME/.local/bin"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
APPS_DIR="$DATA_HOME/applications"
ICONS_DIR="$DATA_HOME/icons/hicolor"

rm -f "$APPS_DIR/$APP_ID.desktop" \
  "$ICONS_DIR/256x256/apps/$APP_ID.png" \
  "$ICONS_DIR/scalable/apps/$APP_ID.svg" \
  "$BIN_DIR/$APP_ID" \
  "$BIN_DIR/$APP_ID-uninstall"

if command -v update-desktop-database >/dev/null && [ -d "$APPS_DIR" ]; then
  update-desktop-database -q "$APPS_DIR" || true
fi
if [ -f "$ICONS_DIR/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null; then
  gtk-update-icon-cache -qtf "$ICONS_DIR" || true
fi

echo "Remote Bridge Server desinstalado."
echo "Tu token, certificado y ajustes siguen en $DATA_HOME/remote-bridge"
if pgrep -u "$(id -u)" -x "${APP_ID:0:15}" >/dev/null 2>&1; then
  echo "El servidor sigue abierto: ciérralo con Salir desde la bandeja o la ventana."
fi
