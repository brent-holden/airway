#!/bin/bash
# Renders docs/screenshot.png (the README picture) from the made-up devices
# in examples/app_window_shot.rs, in a headless mutter so nothing appears on
# screen and none of this computer's real devices or names show up.
#
#   scripts/readme-screenshot.sh [out.png]
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
out=$(realpath -m "${1:-$root/docs/screenshot.png}")

cargo build --manifest-path "$root/Cargo.toml" --example app_window_shot
shot="$root/target/debug/examples/app_window_shot"

runtime=$(mktemp -d)
cleanup() {
    # The session's document portal and gvfs mount FUSE filesystems here.
    for m in "$runtime"/doc "$runtime"/gvfs; do
        mountpoint -q "$m" 2>/dev/null && fusermount3 -uz "$m" 2>/dev/null
    done
    rm -rf "$runtime" 2>/dev/null || true
}
trap cleanup EXIT

XDG_RUNTIME_DIR="$runtime" dbus-run-session -- bash -c '
    mutter --headless --wayland --no-x11 --virtual-monitor 1200x1100 >/dev/null 2>&1 &
    mutter=$!
    for _ in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
    WAYLAND_DISPLAY=wayland-0 GDK_BACKEND=wayland AIRWAY_SHOT_HEIGHT=800 \
        timeout 30 "$1" "$2"
    kill $mutter
' _ "$shot" "$out"
