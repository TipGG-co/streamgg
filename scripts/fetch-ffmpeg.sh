#!/bin/sh
# Places the pinned FFmpeg (LGPL, shared libraries) in third_party/ffmpeg/dist/<platform>/
# (git-ignored), where crates/streamgg-ffmpeg finds it. Nothing here is ever committed.
#
# FFmpeg is used off the hot path only: muxing and network protocols, later reading media files
# (ADR 0008). StreamGG takes no GPL dependency, so the build must be LGPL and dynamically linked, with
# no GPL or non-free component: no --enable-gpl, no --enable-nonfree, no x264. The script fails
# when the libraries it placed say anything else.
#
# - macOS on Apple Silicon: built here from the official release tarball, with only the
#   components StreamGG uses (`macos_configure_flags`). Needs the Xcode Command Line Tools; takes
#   a few minutes the first time.
# - Windows x64: a prebuilt LGPL shared build from BtbN/FFmpeg-Builds, because building FFmpeg on
#   Windows needs MSYS2. It is the same release branch a few commits after the tag, LGPL
#   version 3 (the macOS build is LGPL 2.1 or later), and it holds far more components and
#   third-party libraries than the macOS build. A trimmed build of our own is a later task
#   (ADR 0008).
#
# Usage: scripts/fetch-ffmpeg.sh (on Windows, from Git Bash)
# Runs again in under a second when the folder is already complete. To move the pin, change the
# version and the checksums together, on both platforms.
set -eu

FFMPEG_VERSION=9.1
SOURCE_URL=https://ffmpeg.org/releases/ffmpeg-$FFMPEG_VERSION.tar.xz
SOURCE_SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433
# The oldest macOS StreamGG runs on (CLAUDE.md).
MACOS_MIN=13.0

# BtbN keeps the last build of each month for two years, so pin one of those.
BTBN_RELEASE=autobuild-2026-11-30-12-45
BTBN_BUILD=ffmpeg-n9.1-7-gb19b76de55-win64-lgpl-shared-9.1
BTBN_URL=https://github.com/BtbN/FFmpeg-Builds/releases/download/$BTBN_RELEASE/$BTBN_BUILD.zip
BTBN_SHA256=6a8af335105d39a89a4314b03d913e5e2d37a54301ba3c88e9d4a02b04fdced7

root=$(cd "$(dirname "$0")/.." && pwd)
dist="$root/third_party/ffmpeg/dist"

fail() {
    echo "fetch-ffmpeg: $*" >&2
    exit 1
}

# Whether file `$2` has SHA-256 `$1`.
sha256_ok() {
    if command -v sha256sum >/dev/null; then
        echo "$1  $2" | sha256sum -c - >/dev/null 2>&1
    else
        echo "$1  $2" | shasum -a 256 -c - >/dev/null 2>&1
    fi
}

# Downloads `$1` into the cache unless it is there with SHA-256 `$2`.
download() {
    file="$dist/cache/${1##*/}"
    mkdir -p "$dist/cache"
    sha256_ok "$2" "$file" && return
    echo "Downloading ${1##*/}"
    # shellcheck disable=SC2086 # no argument when the variable is empty
    curl -fL --retry 3 --progress-bar ${CURL_TLS:-} -o "$file.part" "$1"
    sha256_ok "$2" "$file.part" || fail "SHA-256 of ${1##*/} is not $2; refusing to use it"
    mv "$file.part" "$file"
}

# Fails unless the libavutil at `$1` is an LGPL build. FFmpeg compiles its licence and its
# configure line into every library; this reads them from the file that will be loaded.
check_lgpl() {
    licence=$(LC_ALL=C grep -a -o -E 'libavutil license: [[:print:]]+' "$1" | head -n 1)
    config=$(LC_ALL=C grep -a -o -E -e '--prefix=[[:print:]]+' "$1" | head -n 1)
    case "$licence" in
    "libavutil license: LGPL version "*) ;;
    *) fail "$1 is not an LGPL build (${licence:-no licence string found})" ;;
    esac
    [ -n "$config" ] || fail "$1 has no configure line to check"
    for flag in --enable-gpl --enable-nonfree --enable-libx264 --enable-libx265; do
        case " $config " in
        *" $flag "*) fail "$1 was configured with $flag" ;;
        esac
    done
    echo "  ${licence#libavutil }"
}

# The configure line of the macOS build, one group per line. Everything is off unless a line
# here turns it on; a component FFmpeg itself needs for one of these comes with it.
macos_configure_flags() {
    # LGPL 2.1 or later is FFmpeg's default licence: no --enable-gpl, --enable-nonfree or
    # --enable-version3. Nothing outside the operating system is picked up by accident.
    echo --disable-autodetect
    # Shared libraries only, found by a program through its rpath. No programs, no documentation.
    echo --enable-shared --disable-static --install-name-dir=@rpath
    echo --disable-programs --disable-doc --disable-debug
    echo --extra-cflags=-mmacosx-version-min=$MACOS_MIN --extra-ldflags=-mmacosx-version-min=$MACOS_MIN
    # Libraries: avformat, avcodec and avutil always; swresample and swscale for media sources.
    echo --disable-avdevice --disable-avfilter --enable-swresample --enable-swscale
    echo --disable-everything
    # From the operating system: TLS, hardware decoding, and zlib (PNG, compressed MOV headers).
    echo --enable-securetransport --enable-videotoolbox --enable-zlib
    # Streaming and recording: the engine encodes, FFmpeg packages and sends.
    echo --enable-muxer=flv,mp4,mov,matroska,mpegts
    echo --enable-protocol=file,tcp,tls,rtmp,rtmps,http,https
    echo --enable-bsf=aac_adtstoasc,h264_mp4toannexb,hevc_mp4toannexb,vp9_superframe,extract_extradata
    # Media sources (later): containers, decoders, their parsers and the VideoToolbox hwaccels.
    echo --enable-demuxer=mov,matroska,mp3,wav,flac,ogg,gif,image2
    echo --enable-decoder=h264,hevc,vp8,vp9,aac,mp3,opus,vorbis,flac,gif,png,mjpeg
    echo --enable-decoder=pcm_s16le,pcm_s16be,pcm_s24le,pcm_s24be,pcm_s32le,pcm_s32be,pcm_f32le,pcm_f32be,pcm_u8
    echo --enable-hwaccel=h264_videotoolbox,hevc_videotoolbox,vp9_videotoolbox
    echo --enable-parser=h264,hevc,vp8,vp9,aac,mpegaudio,opus,vorbis,flac,gif,png,mjpeg
}

fetch_macos() {
    dest="$dist/macos-arm64"
    flags=$(macos_configure_flags | tr '\n' ' ')
    # Our fixes to FFmpeg's source (scripts/ffmpeg-patches; LGPL: they ship with the source).
    patches=$(cat "$root"/scripts/ffmpeg-patches/*.patch | shasum -a 256 | cut -c1-16)
    # Everything that decides the folder's content; a change to any of it builds again.
    stamp="ffmpeg $FFMPEG_VERSION $SOURCE_SHA256 patches $patches ${flags% }"

    if [ "$(cat "$dest/VERSION" 2>/dev/null)" = "$stamp" ]; then
        echo "FFmpeg $FFMPEG_VERSION is already in $dest"
        return
    fi

    command -v cc >/dev/null && command -v make >/dev/null ||
        fail "building FFmpeg needs the Xcode Command Line Tools (xcode-select --install)"
    download "$SOURCE_URL" "$SOURCE_SHA256"

    work=$(mktemp -d)
    out="$dist/macos-arm64.partial"
    trap 'rm -rf "$work" "$out"' EXIT
    rm -rf "$out"
    tar -xf "$dist/cache/${SOURCE_URL##*/}" -C "$work"
    src="$work/ffmpeg-$FFMPEG_VERSION"
    for fix in "$root"/scripts/ffmpeg-patches/*.patch; do
        patch -s -p1 -d "$src" <"$fix" || fail "$fix does not apply to FFmpeg $FFMPEG_VERSION"
    done

    echo "Building FFmpeg $FFMPEG_VERSION (log: $work/build.log)"
    # The prefix is compiled into the libraries with the rest of the configure line, so it is a
    # fixed name and not a path of this machine; `DESTDIR` puts the files under `$work`.
    # shellcheck disable=SC2086 # one argument per flag
    (cd "$src" && ./configure --prefix=/ffmpeg $flags && make -j"$(sysctl -n hw.ncpu)" &&
        make install DESTDIR="$work") >"$work/build.log" 2>&1 || {
        tail -n 30 "$work/build.log" >&2
        trap 'rm -rf "$out"' EXIT
        fail "the build failed; the whole log is $work/build.log"
    }
    mkdir -p "$dist"
    mv "$work/ffmpeg" "$out"
    rm -rf "$out/share" "$out/lib/pkgconfig"
    cp "$src/COPYING.LGPLv2.1" "$src/LICENSE.md" "$out/"

    # Every library must be found through the rpath and depend on the system only.
    for lib in "$out"/lib/lib*.[0-9]*.dylib; do
        [ -L "$lib" ] && continue
        otool -L "$lib" | awk 'NR > 1 && $1 !~ /^(@rpath\/lib|\/usr\/lib\/|\/System\/Library\/)/' |
            grep . && fail "$lib depends on a library outside the system"
        otool -D "$lib" | grep -q '^@rpath/' || fail "$lib has no @rpath install name"
    done
    check_lgpl "$(echo "$out"/lib/libavutil.[0-9]*.[0-9]*.dylib)"

    echo "$stamp" >"$out/VERSION"
    rm -rf "$dest"
    mv "$out" "$dest"

    echo "Placed FFmpeg $FFMPEG_VERSION in $dest:"
    (cd "$dest" && find lib -type f -name '*.dylib' -exec du -h {} + | sed 's/^/  /')
}

# Windows x64, from Git Bash (Git for Windows has the curl and sha256sum this needs; Windows' own
# tar reads the .zip). Kept: the DLLs StreamGG loads, the headers, the licence, the import
# libraries as shipped and the .def files. The shipped import libraries are made by the GNU
# tools, and the MSVC linker cannot delay-load a DLL through one of those, so the build script
# of crates/streamgg-ffmpeg makes its own from the .def files. Left out: the programs, avdevice
# and avfilter.
fetch_windows() {
    dest="$dist/windows-x64"
    stamp="ffmpeg $FFMPEG_VERSION $BTBN_RELEASE $BTBN_BUILD $BTBN_SHA256"

    if [ "$(cat "$dest/VERSION" 2>/dev/null)" = "$stamp" ]; then
        echo "FFmpeg $FFMPEG_VERSION is already in $dest"
        return
    fi

    # Git for Windows' curl uses Schannel, which fails the download when it cannot reach a
    # certificate's revocation server (CRYPT_E_REVOCATION_OFFLINE), as on a network that blocks
    # those. A revoked certificate is still refused, and the SHA-256 decides what is used.
    CURL_TLS=--ssl-revoke-best-effort
    download "$BTBN_URL" "$BTBN_SHA256"

    # Extracted in place: Windows often refuses to rename a folder of fresh DLLs while the virus
    # scanner reads them. `VERSION` is written last, so a folder without it is incomplete.
    out="$dest"
    trap '[ -f "$out/VERSION" ] || rm -rf "$out"' EXIT
    rm -rf "$out"
    mkdir -p "$out"
    "$SYSTEMROOT/System32/tar.exe" -xf "$dist/cache/$BTBN_BUILD.zip" -C "$out" \
        --strip-components 1 --exclude '*/bin/*.exe' --exclude '*/avdevice*' \
        --exclude '*/avfilter*' --exclude '*/libavdevice' --exclude '*/libavfilter' \
        "$BTBN_BUILD/bin" "$BTBN_BUILD/lib/*.lib" "$BTBN_BUILD/lib/*.def" "$BTBN_BUILD/include" \
        "$BTBN_BUILD/LICENSE.txt" || fail "could not extract $BTBN_BUILD.zip"
    for lib in avformat avcodec avutil swresample swscale; do
        [ -f "$out/lib/$lib.lib" ] || fail "$BTBN_BUILD has no lib/$lib.lib"
        [ -f "$(echo "$out"/lib/$lib-*.def)" ] || fail "$BTBN_BUILD has no lib/$lib-*.def"
    done
    check_lgpl "$(echo "$out"/bin/avutil-*.dll)"

    echo "$stamp" >"$out/VERSION"

    echo "Placed FFmpeg $FFMPEG_VERSION in $dest:"
    (cd "$dest" && du -h bin/*.dll | sed 's/^/  /')
}

case "$(uname -s)-$(uname -m)" in
Darwin-arm64) fetch_macos ;;
MINGW64_NT-*-x86_64) fetch_windows ;;
*) fail "only macOS on Apple Silicon and Windows x64 are supported so far (this is $(uname -s) $(uname -m))" ;;
esac
