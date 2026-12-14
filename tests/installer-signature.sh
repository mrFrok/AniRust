#!/usr/bin/env bash
# Exercise the installer's trust decisions without a network or release key.
set -euo pipefail

cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export HOME="$work"
# Load the same functions used by the piped installer without running main.
# shellcheck source=install.sh
source <(sed '/^main$/d' install.sh)

VERSION=1.2.3
payload="$work/package"
printf 'package\n' > "$payload"
sha256_of "$payload" > "$payload.sha256.fixture"

fetch() {
    case "$1" in
        *.sha256) cp "$payload.sha256.fixture" "$2" ;;
        *.minisig)
            [ "$scenario" != missing ] || return 1
            printf 'fixture\n%s\ntrusted comment: AniRust %s: package\n' "$scenario" \
                "$([ "$scenario" = replay ] && echo 1.0.0 || echo "$VERSION")" > "$2"
            ;;
        *) return 1 ;;
    esac
}

minisign() {
    [ "$*" = "-V -q -p $payload.pub -m $payload" ] || return 1
    [ "$(tail -n 1 "$payload.pub")" = "$(tail -n 1 packaging/minisign.pub)" ] || return 1
    [ "$(sed -n '2p' "$payload.minisig")" != invalid ]
}

install_tarball() {
    verify_asset "$payload"
    : > "$work/installed"
}
install_dependencies() { :; }
suggest_path() { :; }

for scenario in unavailable missing invalid replay valid; do
    rm -f "$payload.minisig" "$work/installed"
    if (
        if [ "$scenario" = unavailable ]; then
            unset -f minisign
            PATH="$work"
        fi
        do_install tarball
    ) > "$work/log" 2>&1; then
        [[ "$scenario" = valid && -f "$work/installed" ]] || exit 1
    else
        [[ "$scenario" != valid && ! -f "$work/installed" ]] || { cat "$work/log"; exit 1; }
        case "$scenario" in
            unavailable) grep -q 'Install minisign' "$work/log" ;;
            missing) grep -q 'Could not download the signature' "$work/log" ;;
            invalid) grep -q 'is not signed' "$work/log" ;;
            replay) grep -q 'different file or release' "$work/log" ;;
        esac
    fi
done

mkdir "$work/staged" "$work/current"
touch "$work/current/old" "$work/staged/new"
if (
    mv() { [ "$1" != --exchange ] && [ "$1" != "$work/staged" ] && command mv "$@"; }
    replace_directory "$work/staged" "$work/current"
) 2>"$work/rollback.log"; then
    exit 1
fi
test -f "$work/current/old"
mv "$work/current" "$work/current.anirust-previous"
replace_directory "$work/staged" "$work/current"
test -f "$work/current/new"
test ! -e "$work/current.anirust-previous"

# A second installer must fail before touching the first one's files.
OS=linux
PREFIX="$work/shared"
MARKER="$PREFIX/.install"
BIN_DIR="$work/bin"
DATA_HOME="$work/data"
(
    lock_installation
    if (lock_installation) 2>/dev/null; then exit 1; fi
)
(
    lock_installation
    touch "$PREFIX/unrelated"
    if (do_uninstall) 2>/dev/null; then exit 1; fi
    test -f "$PREFIX/unrelated"
    mkdir "$PREFIX/app"
    write_marker tarball
    do_uninstall >/dev/null
    test -f "$PREFIX/unrelated"
    test ! -e "$PREFIX/app"
    test ! -e "$MARKER"
)

# Desktop integration must not install unsigned replacements from the network.
DATA_HOME="$work/data"
update-desktop-database() { :; }
gtk-update-icon-cache() { :; }
fetch() {
    case "$1" in
        *.desktop) cp "packaging/linux/$APP_ID.desktop" "$2" ;;
        *.svg) cp packaging/icons/anirust.svg "$2" ;;
    esac
}
install_desktop_entry "$work/app & launcher" >/dev/null
entry="$DATA_HOME/applications/$APP_ID.desktop"
icon="$DATA_HOME/icons/hicolor/scalable/apps/$APP_ID.svg"
grep -Fxq "Exec=\"$work/app & launcher\" %u" "$entry"
cmp packaging/icons/anirust.svg "$icon"
fetch() { printf 'unexpected\n' > "$2"; }
install_desktop_entry "$work/other" >/dev/null
grep -Fxq "Exec=\"$work/app & launcher\" %u" "$entry"
cmp packaging/icons/anirust.svg "$icon"
