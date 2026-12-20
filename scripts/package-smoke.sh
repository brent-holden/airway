#!/bin/bash
# Installs the built release packages the way a user would and checks them,
# before they're published:
#   - the RPM with dnf in a clean Fedora container,
#   - the .deb with apt in a clean Ubuntu container,
#   - the Flatpak build, run in its own runtime.
# Each must report exactly "airway <version>" (a release, not "-dev"), and
# install its desktop file, metadata, icons and firewall service files.
#
#   scripts/package-smoke.sh <dist dir> <version>      e.g. dist 0.20.2
#
# Needs podman (and network, for the containers' dependencies).
set -euo pipefail

dist=$(realpath "${1:?usage: package-smoke.sh <dist dir> <version>}")
ver=${2:?usage: package-smoke.sh <dist dir> <version>}
app=io.github.brent_holden.Airway
fedora=${FEDORA:-45}
ubuntu=${UBUNTU:-26.04}
fail=0

# The checks, run inside each container ($1: the distro's metainfo validator).
checks='
set -e
v=$(airway --version)
[ "$v" = "airway '"$ver"'" ] || { echo "FAIL: version is \"$v\", expected \"airway '"$ver"'\""; exit 1; }
echo "  version: $v"
for f in /usr/bin/airway-firewall \
         /usr/share/applications/'"$app"'.desktop \
         /usr/share/metainfo/'"$app"'.metainfo.xml \
         /usr/share/icons/hicolor/scalable/apps/'"$app"'.svg \
         /usr/lib/firewalld/services/airway.xml \
         /usr/lib/firewalld/services/airway-speakers.xml; do
    [ -e "$f" ] || { echo "FAIL: missing $f"; exit 1; }
done
ls /usr/share/icons/hicolor/scalable/status/'"$app"'-*-symbolic.svg >/dev/null || { echo "FAIL: no status icons"; exit 1; }
echo "  files: all present"
desktop-file-validate /usr/share/applications/'"$app"'.desktop && echo "  desktop file: valid"
appstreamcli validate --no-net /usr/share/metainfo/'"$app"'.metainfo.xml >/dev/null && echo "  metainfo: valid"
grep -q "<release version=\"'"$ver"'\"" /usr/share/metainfo/'"$app"'.metainfo.xml || { echo "FAIL: metainfo has no release '"$ver"'"; exit 1; }
echo "  metainfo: lists '"$ver"'"
# The GStreamer elements the windows need come with the package'"'"'s
# dependencies (Ubuntu ships glsinkbin separately, in gstreamer1.0-gl).
for e in gtk4paintablesink glsinkbin playbin3 h264parse hlsdemux2 appsrc videoconvert; do
    gst-inspect-1.0 "$e" >/dev/null 2>&1 || { echo "FAIL: GStreamer element $e is missing after installing"; exit 1; }
done
echo "  GStreamer elements: all present"
'

rpm=$(ls "$dist"/airway-"$ver"-1.fc*.x86_64.rpm 2>/dev/null | head -1)
echo "==> RPM in Fedora $fedora: ${rpm##*/}"
if [ -z "$rpm" ]; then
    echo "FAIL: no airway-$ver RPM in $dist"; fail=1
elif ! podman run --rm -v "$rpm":/pkg/airway.rpm:ro,Z "registry.fedoraproject.org/fedora:$fedora" bash -c \
    "dnf install -y -q /pkg/airway.rpm desktop-file-utils appstream gstreamer1 >/tmp/install.log 2>&1 || { tail -20 /tmp/install.log; exit 1; }; $checks"; then
    echo "FAIL: RPM"; fail=1
fi

deb=$(ls "$dist"/airway_"$ver"-1ubuntu*_amd64.deb 2>/dev/null | head -1)
echo "==> .deb in Ubuntu $ubuntu: ${deb##*/}"
if [ -z "$deb" ]; then
    echo "FAIL: no airway_$ver .deb in $dist"; fail=1
elif ! podman run --rm -v "$deb":/pkg/airway.deb:ro,Z "docker.io/library/ubuntu:$ubuntu" bash -c \
    "export DEBIAN_FRONTEND=noninteractive; (apt-get update -qq && apt-get install -y -qq /pkg/airway.deb desktop-file-utils appstream gstreamer1.0-tools) >/tmp/install.log 2>&1 || { tail -20 /tmp/install.log; exit 1; }; $checks"; then
    echo "FAIL: .deb"; fail=1
fi

bundle="$dist/airway-$ver.flatpak"
echo "==> Flatpak bundle: ${bundle##*/}"
if [ ! -e "$bundle" ]; then
    echo "FAIL: no airway-$ver.flatpak in $dist"; fail=1
else
    # Unpack the bundle that ships (not the build tree) and run its binary
    # inside its runtime, which must be installed here.
    t=$(mktemp -d)
    ostree --repo="$t/repo" init --mode=bare-user-only
    flatpak build-import-bundle "$t/repo" "$bundle" >/dev/null
    ref=$(ostree --repo="$t/repo" refs | grep "^app/$app/" | head -1)
    ostree --repo="$t/repo" checkout --user-mode "$ref" "$t/app"
    if v=$(flatpak build "$t/app" /app/bin/airway --version 2>/dev/null) && [ "$v" = "airway $ver" ]; then
        echo "  version: $v"
    else
        echo "FAIL: Flatpak version is \"${v:-}\", expected \"airway $ver\" (is its runtime installed?)"; fail=1
    fi
    missing=0
    for f in share/applications/$app.desktop share/metainfo/$app.metainfo.xml share/icons/hicolor/scalable/apps/$app.svg; do
        [ -e "$t/app/files/$f" ] || { echo "FAIL: the Flatpak is missing /app/$f"; fail=1; missing=1; }
    done
    [ $missing = 0 ] && echo "  files: all present"
    grep -q "<release version=\"$ver\"" "$t/app/files/share/metainfo/$app.metainfo.xml" && echo "  metainfo: lists $ver" \
        || { echo "FAIL: the Flatpak's metainfo has no release $ver"; fail=1; }
    rm -rf "$t"
fi

if [ $fail = 0 ]; then echo "==> all packages OK for $ver"; else echo "==> PACKAGE CHECKS FAILED"; fi
exit $fail
