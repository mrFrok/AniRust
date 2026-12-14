#!/bin/sh
# Source with $root set to the repository root. Never leave a failed download
# in a path that a subsequent cached build might reuse.
fetch() (
    set -eu
    : "${root:?repository root is required}"
    key=${3:-${1##*/}}
    expected=$(awk -v key="$key" '$2 == key {print $1}' "$root/packaging/sources.sha256")
    [ "${#expected}" = 64 ] || { echo "Missing or ambiguous digest: $key" >&2; exit 1; }
    tmp=$(mktemp "$2.XXXXXX")
    trap 'rm -f "$tmp"' EXIT
    curl --proto '=https' -fsSL --retry 3 -o "$tmp" "$1"
    if command -v sha256sum >/dev/null; then
        actual=$(sha256sum < "$tmp")
    elif command -v shasum >/dev/null; then
        actual=$(shasum -a 256 < "$tmp")
    else
        echo "Neither sha256sum nor shasum is installed" >&2
        exit 1
    fi
    [ "${actual%% *}" = "$expected" ] || { echo "Checksum mismatch: $key" >&2; exit 1; }
    chmod 644 "$tmp"
    mv -f "$tmp" "$2"
)
