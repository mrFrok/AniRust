#!/bin/sh
# Audits the archives a release uploads, before the sign job signs them.
#
#   packaging/audit-release-archives.sh [DIST_DIRECTORY] [VERSION]
#
# The distribution recipes name the files inside these archives, so a build
# that lost one would still be signed and published:
#
#   anirust-<version>-linux-x86_64.tar.gz      the Arch build (build-tarball.sh)
#   anirust-<version>-linux-aarch64.tar.gz     the aarch64 build, glibc
#                                              (build-native-tarball.sh)
#   anirust-<version>-linux-musl-<arch>.tar.gz the musl builds (same script)
#   anirust-<version>-windows-x86_64.zip       the Windows build, and the
#                                              installer made from the same
#                                              folder (packaging/windows)
#
# Each one carries a single top-level directory named after the file: the AUR
# anirust-bin recipe enters anirust-$pkgver-linux-$CARCH and copies it whole,
# and the Windows installer takes anirust-<version>-windows-x86_64 as its
# Source. The third-party notices (packaging/notices.sh) sit in licenses/ and
# must be present and byte for byte the ones this checkout ships.
#
# anirust-<version>-mlrt-linux-x86_64.tar.gz is auxiliary: the vs-mlrt folder
# alone, unpacked as $srcdir/mlrt by the AUR source recipe. It has no notices,
# only the LICENSE-* files vs-mlrt's own models come with.
#
# The .deb, the AppImage, the Flatpak and the macOS disk image are not
# archives of a folder, and the recipes that build them put the notices in
# place themselves (gui/Cargo.toml's deb assets, build-appimage.sh, the Flatpak
# manifest, packaging/macos); this audit leaves them alone, as it does the
# checksums, the signatures and install.sh.

set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
dist=${1:-$root/dist}
version=${2:-}

if [ -z "$version" ]; then
    version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" 2>/dev/null | head -n 1)
fi
[ -n "$version" ] || { echo "audit: no version: pass one or audit the repository itself" >&2; exit 1; }
[ -d "$dist" ] || { echo "audit: $dist is not a directory" >&2; exit 1; }

problems=0
problem() { printf 'audit: %s\n' "$*" >&2; problems=$((problems + 1)); }

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# unzip is on the release runner; Python, which the packaging scripts already
# need, is the fallback on a machine without it.
zip_members() {
    if command -v unzip >/dev/null 2>&1; then
        unzip -Z1 "$1"
    else
        python3 -c 'import sys, zipfile
print("\n".join(zipfile.ZipFile(sys.argv[1]).namelist()))' "$1"
    fi
}

zip_member() {
    if command -v unzip >/dev/null 2>&1; then
        unzip -p "$1" "$2"
    else
        python3 -c 'import sys, zipfile
sys.stdout.buffer.write(zipfile.ZipFile(sys.argv[1]).read(sys.argv[2]))' "$1" "$2"
    fi
}

lists() { # archive: its entries, as the archiver prints them
    case $1 in
        *.zip) zip_members "$1" ;;
        *) tar -tzf "$1" ;;
    esac
}

member_content() { # archive entry
    case $1 in
        *.zip) zip_member "$1" "$2" ;;
        *) tar -xzOf "$1" "$2" ;;
    esac
}

linux=0
windows=0

for file in "$dist"/*; do
    [ -f "$file" ] || continue
    name=${file##*/}
    case $name in
        *.sha256 | *.minisig) continue ;;
    esac
    case $name in
        anirust-*-mlrt-linux-*.tar.gz) kind=mlrt ;;
        anirust-*-linux-*.tar.gz) kind=linux ;;
        anirust-*-windows-*.zip) kind=windows ;;
        *) continue ;;
    esac

    case $name in
        "anirust-$version-"*) ;;
        *) problem "$name: not a $version archive"; continue ;;
    esac

    case $kind in
        mlrt) base=mlrt ;;
        *) base=${name%.tar.gz}; base=${base%.zip} ;;
    esac

    list="$work/$name.list"
    if ! lists "$file" >"$work/$name.raw" 2>"$work/$name.error"; then
        problem "$name: cannot be listed: $(cat "$work/$name.error")"
        continue
    fi
    sed -e 's#^\./##' -e '/^$/d' "$work/$name.raw" > "$list"
    if [ ! -s "$list" ]; then
        problem "$name: empty"
        continue
    fi

    tops=$(cut -d/ -f1 "$list" | sort -u | tr '\n' ' ')
    if [ "$tops" != "$base " ]; then
        problem "$name: one top-level directory $base/ expected, found $tops"
        continue
    fi

    case $kind in
        linux)
            required="anirust anirust-cli bin/anirust bin/anirust-cli"
            case $name in
                *-linux-x86_64.tar.gz)
                    # Built with libmpv, RIFE and vs-mlrt of its own; the other
                    # Linux archives play through the system's libmpv.
                    required="$required lib/libmpv.so.2 rife/librife.so mlrt/vsmlrt.py mlrt/LICENSE-vs-mlrt
                        licenses/mpv/Copyright licenses/mpv/LICENSE.GPL licenses/mpv/LICENSE.LGPL" ;;
            esac ;;
        windows)
            required="anirust.exe anirust-cli.exe libmpv-2.dll rife/librife.dll
                mlrt/vsmlrt.py vapoursynth/VSScript.dll" ;;
        mlrt)
            required="vsmlrt.py LICENSE-vs-mlrt LICENSE-RIFE LICENSE-Real-ESRGAN" ;;
    esac
    [ "$kind" = mlrt ] || required="$required README.md README.ru.md LICENSE
        licenses/LICENSE-Material.md licenses/LICENSE-Inter.txt licenses/LICENSE-Anime4K"

    before=$problems
    for entry in $required; do
        grep -Fxq -- "$base/$entry" "$list" || problem "$name: no $base/$entry"
    done

    # The notices are compared as they are: a rename inside the repository
    # that notices.sh picked up, or a placeholder, would pass a bare listing.
    if [ "$kind" != mlrt ]; then
        for notice in \
            LICENSE:LICENSE \
            licenses/LICENSE-Material.md:gui/material-1.19.0/LICENSE.md \
            licenses/LICENSE-Inter.txt:gui/ui/fonts/LICENSE-Inter.txt \
            licenses/LICENSE-Anime4K:player/shaders/LICENSE-Anime4K
        do
            entry=$base/${notice%%:*}
            source=$root/${notice#*:}
            grep -Fxq -- "$entry" "$list" || continue
            if ! member_content "$file" "$entry" >"$work/notice" || ! cmp -s "$work/notice" "$source"; then
                problem "$name: $entry is not $source"
            fi
        done
    fi

    [ "$problems" -gt "$before" ] || printf 'audit: %s: ok\n' "$name"
    case $kind in
        linux) linux=1 ;;
        windows) windows=1 ;;
    esac
done

# The assets the distribution recipes name, so a job that uploaded nothing
# does not pass because the audit found nothing to look at. The aarch64 and
# musl archives predate some tags and are only audited when present.
[ "$linux" = 1 ] || problem "no Linux archive in $dist"
[ "$windows" = 1 ] || problem "no Windows archive in $dist"
for want in "anirust-$version-linux-x86_64.tar.gz" "anirust-$version-windows-x86_64.zip" \
    "anirust-$version-mlrt-linux-x86_64.tar.gz"
do
    [ -f "$dist/$want" ] || problem "$dist/$want is missing"
done

[ "$problems" = 0 ] || {
    echo "audit: $problems problem(s) in $dist" >&2
    exit 1
}
echo "audit: $dist: ok"
