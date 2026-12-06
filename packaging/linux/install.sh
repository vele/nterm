#!/bin/sh
# Installs nterm for the current user: binary, icon and menu entry.
set -e
here=$(cd "$(dirname "$0")" && pwd)
bin="${XDG_BIN_HOME:-$HOME/.local/bin}"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
mkdir -p "$bin" "$data/applications" "$data/icons/hicolor/256x256/apps"
install -m 755 "$here/nterm" "$bin/nterm"
install -m 644 "$here/nterm.png" "$data/icons/hicolor/256x256/apps/nterm.png"
install -m 644 "$here/nterm.desktop" "$data/applications/nterm.desktop"
echo "Installed nterm to $bin/nterm (make sure it's on your PATH)."
