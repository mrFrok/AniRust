#!/bin/sh
# Run against the installed files, not the staging tree used by the packager.
set -eu
licenses=${1:?directory containing notices}
root=$(cd "$(dirname "$0")/.." && pwd)
cmp "$root/LICENSE" "${2:-$licenses/LICENSE}"
cmp "$root/gui/material-1.19.0/LICENSE.md" "$licenses/LICENSE-Material.md"
cmp "$root/gui/ui/fonts/LICENSE-Inter.txt" "$licenses/LICENSE-Inter.txt"
cmp "$root/player/shaders/LICENSE-Anime4K" "$licenses/LICENSE-Anime4K"
