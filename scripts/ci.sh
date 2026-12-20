#!/bin/bash
# Runs every automated check, as a gate before merging and releasing (and
# what .github/workflows/ci.yml runs):
#
#   build, clippy (warnings are errors), unit tests,
#   DLNA end to end, media controls (MPRIS),
#   the iOS scenario suite, without and with a receiver PIN,
#   the video window tests in a headless compositor.
#
#   scripts/ci.sh                 everything
#   scripts/ci.sh --no-window     skip the window tests (no mutter here)
#
# Tests that bind the receiver's ports run in a private network namespace
# when possible (unshare), so they work beside a running Airway; the
# receiver's data goes to a temporary directory, never your real settings.
# Package checks are separate: scripts/package-smoke.sh, after building them.
set -uo pipefail

cd "$(dirname "$0")/.."
window=1
[ "${1:-}" = "--no-window" ] && window=0
results=()
failed=0

step() {
    local name=$1; shift
    local start=$SECONDS log
    log=$(mktemp)
    printf '==> %s\n' "$name"
    if "$@" >"$log" 2>&1; then
        results+=("PASS  $(printf '%4ds' $((SECONDS - start)))  $name")
    else
        results+=("FAIL  $(printf '%4ds' $((SECONDS - start)))  $name")
        failed=1
        echo "---- $name failed; last lines:"
        tail -40 "$log"
        echo "----"
    fi
    rm -f "$log"
}

# Runs "$@" with its own loopback network (and a default route over it, for
# multicast), and a throwaway data/config directory.
isolated() {
    local tmp
    tmp=$(mktemp -d)
    if unshare --user --map-root-user --net true 2>/dev/null; then
        unshare --user --map-root-user --net env XDG_DATA_HOME="$tmp/data" XDG_CONFIG_HOME="$tmp/config" \
            sh -c 'ip link set lo up; ip route add default dev lo 2>/dev/null; exec "$@"' _ "$@"
    else
        XDG_DATA_HOME="$tmp/data" XDG_CONFIG_HOME="$tmp/config" "$@"
    fi
    local status=$?
    rm -rf "$tmp"
    return $status
}

step "build" cargo build --locked --all-targets
step "clippy (warnings are errors)" cargo clippy --locked --all-targets -- -D warnings
step "unit tests" cargo test --locked
step "DLNA renderer end to end" isolated target/debug/examples/dlna_test
step "media controls (MPRIS)" dbus-run-session -- target/debug/examples/mpris_test
step "iOS scenarios" isolated target/debug/examples/ios_scenarios
step "iOS scenarios, receiver PIN" isolated env AIRWAY_SCENARIOS_PIN=4321 target/debug/examples/ios_scenarios
if [ $window = 1 ]; then
    if command -v mutter >/dev/null; then
        step "video window tests (headless)" scripts/headless-session.sh target/debug/examples/window_tests
        # Without OpenGL the window draws through another sink; machines
        # without GL (VMs, remote sessions) take that path.
        step "video window tests, without OpenGL" scripts/headless-session.sh env GDK_DISABLE=gl target/debug/examples/window_tests
    else
        results+=("SKIP         video window tests (mutter isn't installed)")
    fi
fi

echo
printf '%s\n' "${results[@]}"
if [ $failed = 0 ]; then echo "==> all checks passed"; else echo "==> CHECKS FAILED"; fi
exit $failed
