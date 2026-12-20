#!/bin/bash
# Runs a command in a private, headless GNOME session (mutter on a virtual
# monitor, its own D-Bus session and runtime dir), so GTK windows open
# without a desktop and nothing shows on the real screen. Used by the
# window tests and the README screenshot.
#
#   scripts/headless-session.sh <command> [args…]
set -euo pipefail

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
    mutter --headless --wayland --no-x11 --virtual-monitor 1920x1200 >/dev/null 2>&1 &
    mutter=$!
    for _ in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-0" ] && break; sleep 0.1; done
    [ -S "$XDG_RUNTIME_DIR/wayland-0" ] || { echo "headless-session: mutter did not start" >&2; exit 1; }
    set +e
    WAYLAND_DISPLAY=wayland-0 GDK_BACKEND=wayland "$@"
    status=$?
    kill $mutter 2>/dev/null
    exit $status
' _ "$@"
