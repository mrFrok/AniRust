#!/usr/bin/env bash
# Exercises packaging/verified-fetch.sh without a network. A stub curl stands
# in for the download and a fixture stands in for packaging/sources.sha256, so
# the only thing under test is the helper's decisions: a pinned name fetches,
# an unpinned or ambiguous one does not, wrong bytes are thrown away, and a
# failed download never lands where a later cached build would reuse it.
set -euo pipefail

cd "$(dirname "$0")/.."
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# A repository-shaped tree: the helper resolves $root/packaging/sources.sha256.
mkdir -p "$work/packaging" "$work/bin" "$work/downloads"
cp packaging/verified-fetch.sh "$work/packaging/verified-fetch.sh"

payload="$work/payload.bin"
printf 'the bytes a release serves\n' > "$payload"
if command -v sha256sum >/dev/null; then
    digest=$(sha256sum < "$payload")
else
    digest=$(shasum -a 256 < "$payload")
fi
digest=${digest%% *}

# What the stub curl serves, by the name the helper looks up: archive.tar.gz
# and corrupt.tar.gz are pinned, gone.tar.gz is pinned but cannot be
# downloaded, unpinned.tar.gz is not in the manifest, and ambiguous.bin is
# listed twice.
{
    printf '%s  archive.tar.gz\n' "$digest"
    printf '%s  corrupt.tar.gz\n' "$digest"
    printf '%s  gone.tar.gz\n' "$digest"
    printf '%s  ambiguous.bin\n' "$digest"
    printf '%s  ambiguous.bin\n' "$digest"
    printf '%s  rife-v4.6_ensembleFalse/flownet.param\n' "$digest"
} > "$work/packaging/sources.sha256"

cat > "$work/bin/curl" <<'CURL'
#!/bin/sh
# Only the options the helper passes: -o FILE and the URL.
out=
url=
while [ $# -gt 0 ]; do
    case "$1" in
        -o) out=$2; shift 2 ;;
        -*) shift ;;
        *) url=$1; shift ;;
    esac
done
[ -n "$out" ] || exit 2
case "$url" in
    *corrupt*) printf 'not the bytes that were pinned\n' > "$out" ;;
    *gone*) exit 22 ;;
    *) cp "$FAKE_PAYLOAD" "$out" ;;
esac
CURL
chmod +x "$work/bin/curl"

PATH="$work/bin:$PATH"
FAKE_PAYLOAD=$payload
export PATH FAKE_PAYLOAD

root=$work
. "$work/packaging/verified-fetch.sh"
cd "$work/downloads"

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

# A pinned name comes down whole.
fetch "https://example.invalid/archive.tar.gz" archive.tar.gz
cmp -s archive.tar.gz "$payload" || fail 'a pinned archive did not arrive'

# A nested model file is named by its path, not by its basename.
fetch "https://example.invalid/models/flownet.param" flownet.param \
    rife-v4.6_ensembleFalse/flownet.param
cmp -s flownet.param "$payload" || fail 'an explicitly keyed file did not arrive'

# An unpinned name is refused before anything is written.
if fetch "https://example.invalid/unpinned.tar.gz" unpinned.tar.gz 2>unpinned.log; then
    fail 'an unpinned archive was accepted'
fi
grep -q 'Missing or ambiguous digest' unpinned.log || fail 'no reason for the unpinned refusal'
[ ! -e unpinned.tar.gz ] || fail 'an unpinned download was left behind'

# Two manifest lines for one name are ambiguous, not two chances to match.
if fetch "https://example.invalid/ambiguous.bin" ambiguous.bin 2>ambiguous.log; then
    fail 'an ambiguous digest was accepted'
fi
grep -q 'Missing or ambiguous digest' ambiguous.log || fail 'no reason for the ambiguity'
[ ! -e ambiguous.bin ] || fail 'an ambiguous download was left behind'

# Bytes that do not match are deleted, not installed.
if fetch "https://example.invalid/corrupt.tar.gz" corrupt.tar.gz 2>corrupt.log; then
    fail 'a mismatched download was accepted'
fi
grep -q 'Checksum mismatch' corrupt.log || fail 'no reason for the mismatch'
[ ! -e corrupt.tar.gz ] || fail 'a mismatched download was left behind'

# A download that fails keeps whatever an earlier build had put there: that
# file was whole when it was written, and the fetch adds nothing half-written.
cp "$payload" kept.tar.gz
if fetch "https://example.invalid/gone.tar.gz" kept.tar.gz 2>gone.log; then
    fail 'a failed download reported success'
fi
cmp -s kept.tar.gz "$payload" || fail 'a failed download overwrote a whole file'

# Nothing temporary survives beside the results: the folder holds the
# archives, the one file written before a failure and the logs, and no
# mktemp remains.
expected=$(printf '%s\n' ambiguous.log archive.tar.gz corrupt.log flownet.param \
    gone.log kept.tar.gz unpinned.log)
actual=$(ls -A "$work/downloads" | LC_ALL=C sort)
[ "$actual" = "$expected" ] || fail "unexpected files left behind:
$actual"

printf 'verified-fetch.sh: ok\n'
