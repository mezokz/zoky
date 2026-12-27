#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$(readlink -f "$0")")"

APP_ID="zoky"
BIN_DIR="$HOME/.local/bin"
BIN_PATH="$BIN_DIR/$APP_ID"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
ICON_PATH="$DATA_HOME/icons/hicolor/512x512/apps/$APP_ID.png"
DESKTOP_PATH="$DATA_HOME/applications/$APP_ID.desktop"

cargo build --release --bin zoky

install -Dm755 target/release/zoky "$BIN_PATH"
install -Dm644 icons/zoky.png "$ICON_PATH"

mkdir -p "$DATA_HOME/applications"
cat > "$DESKTOP_PATH" <<EOF
[Desktop Entry]
Type=Application
Name=ZoKy
Comment=ZoKy assistant
Exec="$BIN_PATH"
Icon=$ICON_PATH
Terminal=false
Categories=Utility;
StartupWMClass=$APP_ID
EOF
chmod 644 "$DESKTOP_PATH"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$DATA_HOME/applications" >/dev/null 2>&1 || true
fi
if command -v kbuildsycoca6 >/dev/null 2>&1; then
    kbuildsycoca6 --noincremental >/dev/null 2>&1 || true
fi

echo "Установлено: $BIN_PATH"
echo "Ярлык: $DESKTOP_PATH"
