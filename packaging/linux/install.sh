#!/usr/bin/env bash
# Instala Remote Bridge Server para el usuario actual, sin root.
set -euo pipefail

APP_ID="remote-bridge-server"
SRC="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="$HOME/.local/bin"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
APPS_DIR="$DATA_HOME/applications"
ICONS_DIR="$DATA_HOME/icons/hicolor"
BIN="$BIN_DIR/$APP_ID"

if [ "$(id -u)" -eq 0 ]; then
  echo "Ejecuta este instalador con tu usuario normal, sin sudo." >&2
  exit 1
fi

# `install` reemplaza el archivo en vez de reescribirlo, así que funciona con el servidor abierto.
install -Dm755 "$SRC/server" "$BIN"
install -Dm755 "$SRC/uninstall.sh" "$BIN_DIR/$APP_ID-uninstall"
install -Dm644 "$SRC/remote-bridge.png" "$ICONS_DIR/256x256/apps/$APP_ID.png"
install -Dm644 "$SRC/remote-bridge.svg" "$ICONS_DIR/scalable/apps/$APP_ID.svg"

# Exec entre comillas: dentro de ellas hay que escapar \ " ` $, el valor entero vuelve a
# interpretar las \, y % inicia un código de campo.
exec_path="$(printf '%s' "$BIN" | sed -e 's/[\\"`$]/\\&/g' -e 's/\\/\\\\/g' -e 's/%/%%/g')"
mkdir -p "$APPS_DIR"
cat > "$APPS_DIR/$APP_ID.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Version=1.0
Name=Remote Bridge Server
Comment=Administra tus equipos remotos por QUIC
Exec="$exec_path"
Icon=$APP_ID
Terminal=false
Categories=Network;RemoteAccess;
StartupWMClass=$APP_ID
StartupNotify=true
DESKTOP

if command -v update-desktop-database >/dev/null; then
  update-desktop-database -q "$APPS_DIR" || true
fi
# Solo refresca una caché existente: crear una nueva ocultaría iconos que se añadan después.
if [ -f "$ICONS_DIR/icon-theme.cache" ] && command -v gtk-update-icon-cache >/dev/null; then
  gtk-update-icon-cache -qtf "$ICONS_DIR" || true
fi

echo "Instalado en $BIN"
echo "Ábrelo desde el menú de aplicaciones: Remote Bridge Server"
echo "Para desinstalarlo: $BIN_DIR/$APP_ID-uninstall"

# comm se trunca a 15 caracteres; `server` es el nombre de las versiones sin instalador.
running="$({ pgrep -u "$(id -u)" -x "server"; pgrep -u "$(id -u)" -x "${APP_ID:0:15}"; } 2>/dev/null | tr '\n' ' ' || true)"
if [ -n "$running" ]; then
  echo
  echo "Aviso: hay un servidor abierto de antes (PID ${running% }). Ciérralo con Salir, o con"
  echo "  kill ${running% }"
  echo "y vuelve a abrirlo desde el menú para usar esta versión."
fi
