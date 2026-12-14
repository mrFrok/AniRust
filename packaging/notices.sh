#!/bin/sh
set -eu
dest=${1:?destination for third-party notices}
mkdir -p "$dest"
root=$(cd "$(dirname "$0")/.." && pwd)
cp "$root/gui/material-1.19.0/LICENSE.md" "$dest/LICENSE-Material.md"
cp "$root/gui/ui/fonts/LICENSE-Inter.txt" "$root/player/shaders/LICENSE-Anime4K" "$dest/"
