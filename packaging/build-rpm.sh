#!/usr/bin/env bash
# Builds the source RPM and binary RPM for Fedora.
#
#   packaging/build-rpm.sh            SRPM + RPM via mock (clean chroot, verifies deps)
#   packaging/build-rpm.sh --local    SRPM + RPM via rpmbuild on this machine
#
# Output lands in dist/.
set -euo pipefail
cd "$(dirname "$0")/.."

NAME=airway
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
TOP="$PWD/dist/rpmbuild"
OUT="$PWD/dist"
CHROOT="${MOCK_CHROOT:-fedora-$(rpm -E %fedora)-$(uname -m)}"
rm -rf "$TOP"
mkdir -p "$TOP"/{SOURCES,SPECS,SRPMS} "$OUT"

echo "==> Source tarball ($NAME-$VERSION)"
# Only what git tracks (at HEAD): never .git, build output or local files
git archive --format=tar.gz --prefix="$NAME-$VERSION/" -o "$TOP/SOURCES/$NAME-$VERSION.tar.gz" HEAD

echo "==> Vendored crates"
command -v cargo-vendor-filterer >/dev/null || { echo "need cargo-vendor-filterer (dnf install cargo-vendor-filterer)" >&2; exit 1; }
VTMP=$(mktemp -d)
trap 'rm -rf "$VTMP"' EXIT
cargo vendor-filterer --platform x86_64-unknown-linux-gnu --platform aarch64-unknown-linux-gnu \
    --versioned-dirs "$VTMP/vendor" >/dev/null
tar -C "$VTMP" -cJf "$TOP/SOURCES/$NAME-$VERSION-vendor.tar.xz" vendor

cp packaging/$NAME.spec "$TOP/SPECS/"
echo "==> SRPM"
rpmbuild --define "_topdir $TOP" -bs "$TOP/SPECS/$NAME.spec"
SRPM=$(ls "$TOP"/SRPMS/$NAME-$VERSION-*.src.rpm)

if [ "${1:-}" = "--local" ]; then
    echo "==> RPM (local rpmbuild)"
    rpmbuild --define "_topdir $TOP" --rebuild "$SRPM"
    cp "$SRPM" "$TOP"/RPMS/*/*.rpm "$OUT/"
else
    echo "==> RPM (mock: $CHROOT)"
    if id -nG | grep -qw mock; then
        mock -r "$CHROOT" --rebuild "$SRPM" --resultdir "$OUT/mock"
    else
        sg mock -c "mock -r '$CHROOT' --rebuild '$SRPM' --resultdir '$OUT/mock'"
    fi
    cp "$OUT"/mock/*.rpm "$OUT/"
fi
echo
ls -1 "$OUT"/*.rpm
