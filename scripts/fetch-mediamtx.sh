#!/bin/sh
# Downloads the pinned MediaMTX release (MIT, one binary and its default configuration) into a
# folder OUTSIDE the repository. It is the RTMP server the streaming part of
# crates/streamgg-engine/tests/native_outputs.rs sends to. The test starts it with a configuration
# of its own (any path accepted), so any MediaMTX build works there, Homebrew's too. Started by
# hand from that folder it reads the `mediamtx.yml` next to it, listens on 127.0.0.1:1935, where
# the test looks, and accepts any path; without a configuration it accepts none. Nothing here is
# ever committed. The streaming benchmark on Windows (bench/windows-record.ps1 -Stream) starts the
# same binary with a configuration of its own.
#
# Usage: scripts/fetch-mediamtx.sh <folder> && (cd <folder> && ./mediamtx) &
# On Windows from Git Bash, which has the curl and sha256sum this needs; Windows' own tar reads
# the .zip.
# To move the pin, change the version and the checksum together.
set -eu

MEDIAMTX_VERSION=v1.21.4
# From the release's checksums.sha256.
case "$(uname -s)-$(uname -m)" in
Darwin-arm64)
    platform=darwin_arm64.tar.gz program=mediamtx
    SHA256=20dfa23c1db149b935c2f23439ffbf0820a0ac1d6979a6eb9b21f74fc8376647
    ;;
MINGW64_NT-*-x86_64)
    platform=windows_amd64.zip program=mediamtx.exe
    SHA256=835645b2700ffce4d2b6cb04bfa0aadce95335da6dfc0d7c2114e6da585734f8
    ;;
*) platform= ;;
esac

fail() {
    echo "fetch-mediamtx: $*" >&2
    exit 1
}

[ $# -eq 1 ] || fail "usage: $0 <folder outside the repository>"
[ -n "$platform" ] ||
    fail "only macOS on Apple Silicon and Windows x64 are pinned so far (this is $(uname -s) $(uname -m))"
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$1"
dest=$(cd "$1" && pwd)
case "$dest/" in "$root"/*) fail "$dest is inside the repository" ;; esac

asset="mediamtx_${MEDIAMTX_VERSION}_$platform"
if [ ! -x "$dest/$program" ] || [ ! -f "$dest/mediamtx.yml" ] ||
    [ "$(cat "$dest/VERSION" 2>/dev/null)" != "$MEDIAMTX_VERSION $SHA256" ]; then
    # Schannel on a network that blocks revocation servers: as in scripts/fetch-ffmpeg.sh.
    case $platform in *.zip) tls=--ssl-revoke-best-effort ;; *) tls= ;; esac
    curl -fsSL --retry 3 $tls -o "$dest/$asset" \
        "https://github.com/bluenviron/mediamtx/releases/download/$MEDIAMTX_VERSION/$asset"
    if command -v sha256sum >/dev/null; then sum="sha256sum"; else sum="shasum -a 256"; fi
    echo "$SHA256  $dest/$asset" | $sum -c - >/dev/null ||
        fail "SHA-256 of $asset is not $SHA256; refusing to use it"
    case $platform in
    # Git Bash's tar does not read a .zip; Windows' own (bsdtar) does.
    *.zip) (cd "$dest" && "$SYSTEMROOT/System32/tar.exe" -xf "$asset" "$program" mediamtx.yml) ;;
    *) tar -xzf "$dest/$asset" -C "$dest" "$program" mediamtx.yml ;;
    esac
    rm "$dest/$asset"
    echo "$MEDIAMTX_VERSION $SHA256" >"$dest/VERSION"
fi
echo "MediaMTX $MEDIAMTX_VERSION is in $dest"
