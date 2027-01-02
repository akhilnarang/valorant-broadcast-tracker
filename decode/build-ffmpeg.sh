#!/bin/bash
# Builds FFmpeg's H.264 decoder and its scaler as static libraries, for decode/build.rs, and installs
# them and their headers in the directory. Needs curl, xz, gcc and make, plus nasm on x86_64: without
# FFmpeg's assembly the decode takes 1.8 times the CPU and the scaler makes other bytes.
# VBT_FFMPEG_SOURCE can name a local copy of the source, which is otherwise downloaded.
#
#   decode/build-ffmpeg.sh DIRECTORY
#
# To change the version, change the address and the sha256 here and the version in NOTICE, and run
# scripts/check.sh: the_frames_are_those_of_the_whole_stream fails if the decoder no longer gives
# each picture at once, and test_rows_are_those_of_the_ffmpeg_program if the scaler makes other
# bytes. Then replay whole broadcasts with the old and the new vbt and compare their ledgers.
# https://ffmpeg.org/security.html lists the security fixes of each release.
set -eu

url=https://ffmpeg.org/releases/ffmpeg-7.0.2.tar.xz
sha256=8646515b638a3ad303e23af6a3587734447cb8fc0a0c064ecdb8e95c4fd8b389

# Cargo runs this again when only the code around the libraries changed.
if cmp -s "$0" "$1/built-by"; then
    exit
fi
build=$(mktemp -d)
trap 'rm -rf "$build"' EXIT
source=${VBT_FFMPEG_SOURCE:-$build/source.tar.xz}
if [ -z "${VBT_FFMPEG_SOURCE:-}" ]; then
    curl -fL --retry 3 -o "$source" "$url"
fi
echo "$sha256  $source" | sha256sum -c --quiet -
mkdir "$build/source"
tar -xf "$source" -C "$build/source" --strip-components=1
cp "$0" "$build/built-by"
cd "$build/source"
./configure --prefix="$1" --disable-everything --disable-autodetect --disable-programs --disable-doc \
    --disable-network --disable-avdevice --disable-avformat --disable-avfilter --disable-swresample \
    --disable-debug --enable-pic --enable-decoder=h264
make -j"${NUM_JOBS:-$(nproc)}"
make install-libs install-headers
cp "$build/built-by" "$1/built-by"
