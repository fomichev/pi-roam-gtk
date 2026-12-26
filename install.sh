#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"

cargo build --release

install -Dm755 target/release/pi-roam-gtk "$HOME/.local/bin/pi-roam-gtk"
mkdir -p "$HOME/.local/share/applications"
sed "s|^Exec=.*|Exec=$HOME/.local/bin/pi-roam-gtk|" com.earendil.PiRoam.desktop \
    > "$HOME/.local/share/applications/com.earendil.PiRoam.desktop"
install -Dm644 assets/com.earendil.PiRoam.svg "$HOME/.local/share/icons/hicolor/scalable/apps/com.earendil.PiRoam.svg"

if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "$HOME/.local/share/icons/hicolor" 2>/dev/null || true
fi
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "$HOME/.local/share/applications" 2>/dev/null || true
fi

echo "Installed pi-roam-gtk to ~/.local/bin/pi-roam-gtk"
