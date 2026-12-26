#!/bin/bash
# The Linux release's programs (scripts/package.sh runs it): built in a Debian 12 container
# (Dockerfile; docker or podman) against BtbN's FFmpeg 8.1 LGPL build for Linux (pinned,
# checked), into ROOT/build-kit/linux-build/target/release, with DEPENDS.txt (the Debian
# packages they need).
#   installer/linux/build/build.sh TAG
# Prints the FFmpeg folder it used (its lib/ goes into the zip) as its last line.
# The cargo cache and the build's target folder stay in ROOT/build-kit/linux-build.
set -euo pipefail
TAG="${1:?usage: installer/linux/build/build.sh TAG}"
HERE="$(cd "$(dirname "$0")" && pwd)"
IMPL="$(cd "$HERE/../../.." && pwd)"
ROOT="$(cd "$IMPL/.." && pwd)"
DOCKER=$(command -v docker || command -v podman)
K="$ROOT/build-kit/linux-build"
mkdir -p "$K/target" "$K/cargo-home"
# FFmpeg 8.1, the same build as Windows' (BtbN's), for Linux.
FF_NAME=ffmpeg-n8.1.3-9-g29e619e767-linux64-lgpl-shared-8.1
FF_URL="https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-09-30-13-08/$FF_NAME.tar.xz"
FF_SHA256=d4d7b6936f492c0b866b1cb4a29a1bbae09d6a064b4ec4eb90c95bed7969535a
FD="$ROOT/build-kit/linux-ffmpeg"
mkdir -p "$FD"
if [ ! -d "$FD/$FF_NAME" ]; then
  [ -f "$FD/$FF_NAME.tar.xz" ] || curl -sSfL -o "$FD/$FF_NAME.tar.xz" "$FF_URL"
  echo "$FF_SHA256  $FD/$FF_NAME.tar.xz" | sha256sum -c --quiet
  tar -xJf "$FD/$FF_NAME.tar.xz" -C "$FD"
fi
VK_INC="$ROOT/build-kit/vulkan-include"
[ -f "$VK_INC/vulkan/vulkan.hpp" ] || { echo "no $VK_INC (scripts/package.sh makes it)" >&2; exit 1; }
# The image named after its Dockerfile: a changed Dockerfile builds a new one.
IMG="idn-linux-builder:bookworm-$(sha256sum "$HERE/Dockerfile" | cut -c1-12)"
"$DOCKER" image inspect "$IMG" >/dev/null 2>&1 \
  || "$DOCKER" build -t "$IMG" -f "$HERE/Dockerfile" "$HERE/../../../scripts"
"$DOCKER" run --rm --memory 12g --user "$(id -u):$(id -g)" \
  -e IDN_BUILD="$TAG" -e IDN_BUILD_DATE="${IDN_BUILD_DATE:-$(date '+%Y-%m-%d %H:%M')}" \
  -e CARGO_HOME=/cargo-home -e CARGO_BUILD_JOBS=8 -e HOME=/tmp \
  -v "$IMPL:/src:ro" -v "$K/target:/target" -v "$K/cargo-home:/cargo-home" \
  -v "$FD/$FF_NAME:/ffmpeg:ro" -v "$VK_INC:/vulkan-include:ro" \
  -v "$HERE/in-container.sh:/in-container.sh:ro" \
  "$IMG" /in-container.sh >&2
echo "$FD/$FF_NAME"
