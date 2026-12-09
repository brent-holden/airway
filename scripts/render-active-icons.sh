#!/usr/bin/env bash
# Renders the coloured "active" menu glyphs (PNG, used as dbusmenu icon-data)
# from the symbolic SVGs. Re-run after editing data/icons/*.svg.
set -euo pipefail
cd "$(dirname "$0")/.."
render() {  # name top-colour bottom-colour
    local svg="data/icons/io.github.brent_holden.Airway-$1-symbolic.svg" tmp
    tmp=$(mktemp --suffix=.svg)
    sed "s|<path fill=\"#bebebe\"|<defs><linearGradient id=\"g\" x1=\"0\" y1=\"0\" x2=\"0\" y2=\"1\"><stop offset=\"0\" stop-color=\"$2\"/><stop offset=\"1\" stop-color=\"$3\"/></linearGradient></defs><path fill=\"url(#g)\"|" "$svg" > "$tmp"
    magick -background none -density 1200 "$tmp" -resize 64x64 "data/icons/active/airway-$1-active.png"
    rm -f "$tmp"
}
render airplay "#6fb1ff" "#2f6bff"
render chromecast "#4ff0d0" "#00a88f"
