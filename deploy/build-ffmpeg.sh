#!/bin/sh
# Builds the ffmpeg vbt runs, with only what vbt uses, and installs it as `ffmpeg` in the
# install directory. It downloads the source and checks its sha256. Needs curl, xz, gcc and
# make, plus nasm on x86_64.
#
#   deploy/build-ffmpeg.sh [DIRECTORY]
set -eu

url=https://ffmpeg.org/releases/ffmpeg-7.0.2.tar.xz
sha256=8646515b638a3ad303e23af6a3587734447cb8fc0a0c064ecdb8e95c4fd8b389

mkdir -p "${1:-$HOME/vbt}"
target=$(cd "${1:-$HOME/vbt}" && pwd)
build=$(mktemp -d)
trap 'rm -rf "$build"' EXIT
curl -fL --retry 3 -o "$build/source.tar.xz" "$url"
echo "$sha256  $build/source.tar.xz" | sha256sum -c --quiet -
tar -xf "$build/source.tar.xz" -C "$build" --strip-components=1
cd "$build"
./configure --disable-everything --disable-autodetect --disable-iconv --disable-network --disable-doc \
    --disable-ffplay --disable-ffprobe --extra-ldflags=-static \
    --enable-protocol=pipe,file --enable-demuxer=mpegts,mov --enable-parser=h264 \
    --enable-decoder=h264 --enable-filter=fps,scale,format,untile,select,copy \
    --enable-encoder=rawvideo --enable-muxer=rawvideo
make -j"$(nproc)" ffmpeg
install -m 755 ffmpeg "$target/ffmpeg"
