#!/usr/bin/env bash
# Builds the Airway Flatpak bundle (dist/airway-<version>.flatpak).
#
# Needs: flatpak-builder, cargo-vendor-filterer, and from Flathub (per-user):
#   org.gnome.Platform//51 org.gnome.Sdk//51
#   org.freedesktop.Sdk.Extension.rust-stable//26.08
#
#   packaging/build-flatpak.sh            build bundle
#   packaging/build-flatpak.sh --install  build and install it for this user
set -euo pipefail
cd "$(dirname "$0")/.."

APP=io.github.brent_holden.Airway
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
mkdir -p dist

echo "==> Vendored crates"
VTMP=$(mktemp -d)
trap 'rm -rf "$VTMP"' EXIT
cargo vendor-filterer --platform x86_64-unknown-linux-gnu --platform aarch64-unknown-linux-gnu \
    --versioned-dirs "$VTMP/vendor" >/dev/null
tar -C "$VTMP" -cJf dist/flatpak-vendor.tar.xz vendor

echo "==> flatpak-builder"
flatpak-builder --user --force-clean --install-deps-from=flathub \
    --state-dir=dist/.flatpak-builder --repo=dist/flatpak-repo \
    dist/flatpak-build packaging/flatpak/$APP.yml

echo "==> Bundle"
flatpak build-bundle --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
    dist/flatpak-repo "dist/airway-$VERSION.flatpak" $APP
ls -la "dist/airway-$VERSION.flatpak"

if [ "${1:-}" = "--install" ]; then
    flatpak install --user -y --reinstall "dist/airway-$VERSION.flatpak"
fi
