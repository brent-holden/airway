#!/usr/bin/env bash
# Installs Airway for the current user from a source checkout. (For a
# system-wide install, build the RPM: packaging/build-rpm.sh.)
#
#   scripts/install.sh               build, install, open firewall for the LAN
#   scripts/install.sh --no-firewall build and install only
#   scripts/install.sh --uninstall   remove everything (incl. firewall rules)
set -euo pipefail
cd "$(dirname "$0")/.."

APP_ID=io.github.airway.Airway
BIN="$HOME/.local/bin/airway"
APPS="$HOME/.local/share/applications"
ICONS="$HOME/.local/share/icons/hicolor/scalable"

if [ "${1:-}" = "--uninstall" ]; then
    pkill -x airway || true
    rm -f "$BIN" "$HOME/.local/bin/airway-firewall" "$APPS/$APP_ID.desktop" "$ICONS/apps/$APP_ID.svg" "$HOME/.config/autostart/$APP_ID.desktop"
    rm -f "$ICONS"/status/airway-*-symbolic.svg "$ICONS"/status/$APP_ID-*-symbolic.svg
    scripts/airway-firewall disable || true
    echo "Removed. Config/identity kept in ~/.config/airway and ~/.local/share/airway."
    exit 0
fi

cargo build --release
install -Dm755 target/release/airway "$BIN"
install -Dm755 scripts/airway-firewall "$HOME/.local/bin/airway-firewall"
install -Dm644 "data/$APP_ID.desktop" "$APPS/$APP_ID.desktop"
install -Dm644 "data/$APP_ID.svg" "$ICONS/apps/$APP_ID.svg"
rm -f "$ICONS"/status/airway-*-symbolic.svg   # pre-0.1.0 names
for f in data/icons/*.svg; do install -Dm644 "$f" "$ICONS/status/$(basename "$f")"; done
gtk4-update-icon-cache -q -t -f "$HOME/.local/share/icons/hicolor" 2>/dev/null || true
update-desktop-database -q "$APPS" 2>/dev/null || true

[ "${1:-}" = "--no-firewall" ] || scripts/airway-firewall enable

echo
echo "Installed $BIN. Launch \"Airway\" from the app grid; the tray menu has"
echo "\"Start Airway at login\" under Settings."
