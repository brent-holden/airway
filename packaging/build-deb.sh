#!/usr/bin/env bash
# Builds the Ubuntu package (dist/airway_<version>-1ubuntu<release>_amd64.deb)
# inside a clean Ubuntu container, so it links against Ubuntu's libraries.
#
#   packaging/build-deb.sh                build for Ubuntu 26.04 LTS (also installs on 26.10)
#   UBUNTU=26.10 packaging/build-deb.sh   build for another release
#
# Needs podman. The build runs the unit tests on Ubuntu, and the package's
# library dependencies come from dpkg-shlibdeps.
set -euo pipefail
cd "$(dirname "$0")/.."

UBUNTU="${UBUNTU:-26.04}"
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
DEBVER="$VERSION-1ubuntu$UBUNTU"   # no "~": GitHub renames it in asset names
mkdir -p dist

# Only what the build needs: no target/, dist/ or vendor/.
SRC=$(mktemp -d)
trap 'rm -rf "$SRC"' EXIT
tar --exclude=./target --exclude=./dist --exclude=./vendor --exclude=./.cargo --exclude=./.git -cf - . | tar -C "$SRC" -xf -

echo "==> Building $DEBVER in ubuntu:$UBUNTU"
podman run --rm \
    -v "$SRC":/src:ro,Z \
    -v "$PWD/dist":/out:Z \
    -e DEBVER="$DEBVER" \
    "docker.io/library/ubuntu:$UBUNTU" bash -euo pipefail -c '
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends \
    build-essential pkg-config cargo rustc libssl-dev libgtk-4-dev libadwaita-1-dev \
    libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev dpkg-dev ca-certificates >/dev/null

cp -a /src /build && cd /build
export AIRWAY_RELEASE=1   # a release: no "-dev" in the version
cargo build --release --locked
cargo test --release --locked --lib

# Package tree, same layout as the RPM.
P=/pkg
APP=io.github.brent_holden.Airway
install -Dm755 target/release/airway $P/usr/bin/airway
install -Dm755 scripts/airway-firewall $P/usr/bin/airway-firewall
install -Dm644 data/$APP.desktop $P/usr/share/applications/$APP.desktop
install -Dm644 data/$APP.metainfo.xml $P/usr/share/metainfo/$APP.metainfo.xml
install -Dm644 data/$APP.svg $P/usr/share/icons/hicolor/scalable/apps/$APP.svg
for f in data/icons/*.svg; do install -Dm644 "$f" $P/usr/share/icons/hicolor/scalable/status/$(basename "$f"); done
install -Dm644 data/firewalld/airway.xml $P/usr/lib/firewalld/services/airway.xml
install -Dm644 data/firewalld/airway-speakers.xml $P/usr/lib/firewalld/services/airway-speakers.xml
install -Dm644 README.md $P/usr/share/doc/airway/README.md
cp -r docs $P/usr/share/doc/airway/docs
install -Dm644 LICENSE $P/usr/share/doc/airway/copyright

# Library dependencies of the binary.
mkdir -p debian && printf "Source: airway\n\nPackage: airway\nArchitecture: any\n" > debian/control
SHLIBS=$(dpkg-shlibdeps -O -e$P/usr/bin/airway 2>/dev/null | sed -n "s/^shlibs:Depends=//p")

mkdir -p $P/DEBIAN
sed -e "s|@VERSION@|$DEBVER|" -e "s|@ARCH@|$(dpkg --print-architecture)|" \
    -e "s|@SIZE@|$(du -sk $P/usr | cut -f1)|" -e "s|@SHLIBS@|$SHLIBS|" \
    packaging/deb/control.in > $P/DEBIAN/control
install -m755 packaging/deb/postinst packaging/deb/prerm $P/DEBIAN/
OUT=/out/airway_${DEBVER}_$(dpkg --print-architecture).deb
dpkg-deb --root-owner-group --build $P "$OUT" >/dev/null
echo "Depends: $(grep ^Depends $P/DEBIAN/control | cut -c10-)"
'
ls -la dist/airway_"$DEBVER"_*.deb
