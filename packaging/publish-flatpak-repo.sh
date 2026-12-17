#!/usr/bin/env bash
# Publishes the Flatpak to Airway's own repository on GitHub Pages
# (https://brent-holden.github.io/airway/), so installs update with
# `flatpak update` and GNOME Software.
#
#   packaging/build-flatpak.sh            first (fills dist/flatpak-repo)
#   packaging/publish-flatpak-repo.sh     sign, update the repository, push gh-pages
#
# The repository is an OSTree repo kept on the orphan branch gh-pages, which
# is replaced (force-pushed) each time so its history doesn't pile up old
# builds; the last few builds stay in the repo itself for rollback.
#
# Signing key: a dedicated, passphrase-less GPG key in
# ~/.local/share/airway-release/gnupg (override with AIRWAY_GNUPGHOME). Its
# public half is embedded in airway.flatpakrepo and airway.flatpakref.
set -euo pipefail
cd "$(dirname "$0")/.."

APP=io.github.brent_holden.Airway
URL=https://brent-holden.github.io/airway
export GNUPGHOME="${AIRWAY_GNUPGHOME:-$HOME/.local/share/airway-release/gnupg}"
KEY=$(gpg --list-secret-keys --with-colons 2>/dev/null | awk -F: '/^fpr/{print $10; exit}')
[ -n "$KEY" ] || { echo "no signing key in $GNUPGHOME" >&2; exit 1; }
[ -d dist/flatpak-repo ] || { echo "run packaging/build-flatpak.sh first" >&2; exit 1; }
VERSION=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)

PAGES=dist/pages
if [ ! -d "$PAGES/.git" ]; then
    rm -rf "$PAGES"
    if git ls-remote --exit-code origin gh-pages >/dev/null 2>&1; then
        git clone --quiet --branch gh-pages --single-branch --depth 1 "$(git remote get-url origin)" "$PAGES"
    else
        mkdir -p "$PAGES" && git -C "$PAGES" init --quiet -b gh-pages
        git -C "$PAGES" remote add origin "$(git remote get-url origin)"
    fi
fi
git -C "$PAGES" config user.name "$(git config user.name)"
git -C "$PAGES" config user.email "$(git config user.email)"
[ -d "$PAGES/repo" ] || ostree init --mode=archive-z2 --repo="$PAGES/repo"
# git doesn't clone empty directories, and build-update-repo wants to list
# refs/remotes even when there are none
mkdir -p "$PAGES/repo/refs/remotes"

echo "==> Adding $APP $VERSION to the repository"
flatpak build-commit-from --gpg-sign="$KEY" --src-repo=dist/flatpak-repo \
    --subject="Airway $VERSION" "$PAGES/repo" "app/$APP/x86_64/master"
flatpak build-update-repo --gpg-sign="$KEY" --generate-static-deltas --prune --prune-depth=3 \
    --title="Airway" --homepage=https://github.com/brent-holden/airway \
    --default-branch=master "$PAGES/repo"

KEYDATA=$(gpg --export "$KEY" | base64 -w0)
cat > "$PAGES/airway.flatpakrepo" <<EOF
[Flatpak Repo]
Title=Airway
Url=$URL/repo/
Homepage=https://github.com/brent-holden/airway
Comment=AirPlay, Chromecast and DLNA for your Linux desktop
DefaultBranch=master
GPGKey=$KEYDATA
EOF
cat > "$PAGES/airway.flatpakref" <<EOF
[Flatpak Ref]
Name=$APP
Branch=master
Title=Airway
Url=$URL/repo/
SuggestRemoteName=airway
Homepage=https://github.com/brent-holden/airway
RuntimeRepo=https://dl.flathub.org/repo/flathub.flatpakrepo
IsRuntime=false
GPGKey=$KEYDATA
EOF
cat > "$PAGES/index.html" <<EOF
<!doctype html>
<meta charset="utf-8">
<title>Airway Flatpak repository</title>
<h1>Airway Flatpak repository</h1>
<p>Install Airway $VERSION and get updates through <code>flatpak update</code> or GNOME Software:</p>
<pre>flatpak install --user $URL/airway.flatpakref</pre>
<p>See the <a href="https://github.com/brent-holden/airway">README</a>.</p>
EOF
touch "$PAGES/.nojekyll"   # serve files as they are (Jekyll would hide some)

echo "==> Pushing gh-pages"
# A fresh orphan commit each time: the branch never accumulates old builds.
git -C "$PAGES" checkout --quiet --orphan gh-pages-new
git -C "$PAGES" add -A
git -C "$PAGES" commit --quiet -m "Flatpak repository: Airway $VERSION"
git -C "$PAGES" branch --quiet -M gh-pages
git -C "$PAGES" push --quiet --force origin gh-pages
echo "Published $VERSION to $URL/repo/"
