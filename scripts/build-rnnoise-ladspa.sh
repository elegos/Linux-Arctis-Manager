#!/bin/sh
# Builds the RNNoise LADSPA plugin (werman/noise-suppression-for-voice) for the
# distros that do not package it:
#
#   scripts/build-rnnoise-ladspa.sh <output dir>
#
# leaves librnnoise_ladspa.so and its licences there. The source archive is
# pinned by checksum. Needs curl, tar, cmake >= 3.22 and a C++ compiler.
set -eu

VERSION=1.22
SHA256=6d4370fc7652cb25a6cd6bacbc36b4c45d14adde97334ad58ba89ccdd561cbd4
URL=https://github.com/werman/noise-suppression-for-voice/archive/refs/tags/v$VERSION.tar.gz

[ $# -eq 1 ] || { echo "usage: $0 <output dir>" >&2; exit 2; }
mkdir -p "$1"
out=$(cd "$1" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

curl --proto '=https' --tlsv1.2 -fsSL -o "$work/src.tar.gz" "$URL"
echo "$SHA256  $work/src.tar.gz" | sha256sum -c - >/dev/null \
    || { echo "$0: checksum mismatch for $URL" >&2; exit 1; }
tar -xzf "$work/src.tar.gz" -C "$work"
src=$work/noise-suppression-for-voice-$VERSION

# BUILD_FOR_RELEASE: run-time CPU detection on x86, so one binary suits every CPU.
cmake -S "$src" -B "$work/build" -DCMAKE_BUILD_TYPE=Release -DBUILD_FOR_RELEASE=ON \
    -DBUILD_TESTS=OFF -DBUILD_VST_PLUGIN=OFF -DBUILD_VST3_PLUGIN=OFF -DBUILD_LV2_PLUGIN=OFF \
    -DBUILD_AU_PLUGIN=OFF -DBUILD_AUV3_PLUGIN=OFF
cmake --build "$work/build" --parallel

install -m755 "$work/build/bin/ladspa/librnnoise_ladspa.so" "$out/"
install -m644 "$src/LICENSE" "$out/LICENSE.noise-suppression-for-voice"
install -m644 "$src/external/rnnoise/COPYING" "$out/COPYING.rnnoise"
