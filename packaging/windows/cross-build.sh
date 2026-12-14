#!/bin/sh
# Builds the Windows client from Linux with MinGW and packs it:
# dist/anirust-<version>-windows-x86_64.zip with anirust.exe,
# anirust-cli.exe, libmpv-2.dll, the RIFE plugin and models in rife/, the
# READMEs and the licence.
#
# Needs the Rust target (`rustup target add x86_64-pc-windows-gnu`), a
# MinGW-w64 toolchain (`x86_64-w64-mingw32-gcc`), `7z`, `curl` and `zip`.
# libmpv is shinchiro's build, the one mpv's own site points Windows users
# at; its archive carries the DLL and the MinGW import library the linker
# takes as is. Set MPV_DIR to a folder holding `libmpv-2.dll` and
# `libmpv.dll.a` to skip the download.

set -eu

target=x86_64-pc-windows-gnu
root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
mpv=${MPV_DIR:-$root/target/windows-mpv}

if [ ! -f "$mpv/libmpv.dll.a" ]; then
    echo "fetching libmpv for Windows"
    . "$root/packaging/verified-fetch.sh"
    url=https://github.com/shinchiro/mpv-winbuild-cmake/releases/download/20261210/mpv-dev-x86_64-20261210-git-afd386480c.7z
    mkdir -p "$mpv"
    fetch "$url" "$mpv/mpv-dev.7z"
    7z x "$mpv/mpv-dev.7z" "-o$mpv" -y >/dev/null
    rm "$mpv/mpv-dev.7z"
fi

# `-lmpv` resolves to libmpv.dll.a in this folder.
RUSTFLAGS="${RUSTFLAGS:-} -L native=$mpv" \
    cargo build --release --locked --target "$target" -p anirust-gui -p anirust-cli

name="anirust-$version-windows-x86_64"
stage="$root/target/windows-stage/$name"
rm -rf "$stage"
mkdir -p "$stage" "$root/dist"
cp "target/$target/release/anirust.exe" "target/$target/release/anirust-cli.exe" \
    "$mpv/libmpv-2.dll" README.md README.ru.md LICENSE "$stage/"
sh packaging/notices.sh "$stage/licenses"

# Frame generation: the RIFE plugin and models, and VapourSynth with its
# Python, beside the program; shinchiro's libmpv has the filter.
rife=${RIFE_DIR:-$root/target/rife-windows}
[ -f "$rife/librife.dll" ] || packaging/fetch-rife.sh windows "$rife"
cp -r "$rife" "$stage/rife"
packaging/windows/fetch-vapoursynth.sh "$stage/vapoursynth"

rm -f "$root/dist/$name.zip"
(cd "$stage/.." && zip -qr "$root/dist/$name.zip" "$name")
echo "dist/$name.zip"
