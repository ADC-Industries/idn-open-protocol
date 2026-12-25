#!/bin/bash
# Builds the IDN Node's program for Windows x64, headless, for an installer that carries
# the Node as a service and nothing else:
#
#   scripts/build-node-windows.sh [OUT]     OUT default ./out/node-windows
#
# What: idn-node.exe alone (`-p idn-node --bin idn-node`), release, cross-built from Linux
# with MinGW (x86_64-pc-windows-gnu), as scripts/package.sh builds it (docs/WINDOWS-
# COMPONENTS.md, section 16). No features: the Node has no window to leave out (its panel
# is its HTTP API, the application that carries it is its UI); `capture` (remote support's
# screen, FFmpeg) is for the per-user helper idn-session only, which the service in session
# 0 can't use; `odbc` is for other systems (Windows always has odbc32); `postgres` is for
# tests. So this program links no FFmpeg and needs no DLL beside it. Not built here: the
# helper idn-session.exe (remote support's screen and the desktop's side), the other
# programs, the drivers.
#
# Out: OUT/idn-node.exe and OUT/SHA256SUMS; its SHA-256 printed. Built in a target folder
# of its own (target/node-windows), so package.sh's Windows build isn't changed by it.
#
# Needs (those of package.sh's Windows build that the Node uses): Rust stable with
# `rustup target add x86_64-pc-windows-gnu`; MinGW-w64 (x86_64-w64-mingw32-gcc and -g++,
# named in .cargo/config.toml); sha256sum. Not the Windows kit (IDN_KIT), FFmpeg or the
# Vulkan headers. Cargo.lock as committed (--locked). IDN_BUILD: the build's tag, shown in
# `idn-node version` (give the release's); IDN_BUILD_DATE likewise, if wanted. One heavy
# build on this host at a time (scripts/lock.sh).
#
# An installer then registers it, as administrator (docs/WINDOWS-COMPONENTS.md, sections
# 3, 6 and 14):
#
#   "<bin>\idn-node.exe" group-setup           the local group idn (before the first start)
#   "<bin>\idn-node.exe" service install       the service idn-node (LocalSystem, automatic,
#                                              restarted on failure), started
#   "<bin>\idn-node.exe" status                how it is
#   net stop idn-node, then "<bin>\idn-node.exe" service uninstall, then
#   "<bin>\idn-node.exe" group-remove          to remove it (its state folder stays)
set -euo pipefail
IMPL="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:-./out/node-windows}"
mkdir -p "$OUT"
OUT="$(cd "$OUT" && pwd)"
TARGET=x86_64-pc-windows-gnu
command -v x86_64-w64-mingw32-gcc >/dev/null || {
  echo "build-node-windows: no MinGW-w64 (x86_64-w64-mingw32-gcc): apt install mingw-w64" >&2; exit 1; }
[ -d "$(rustc --print target-libdir --target "$TARGET" 2>/dev/null)" ] || {
  echo "build-node-windows: no Rust target $TARGET: rustup target add $TARGET" >&2; exit 1; }
# shellcheck source=lock.sh
source "$IMPL/scripts/lock.sh"
heavy_lock build-node-windows
# shellcheck source=remap.sh
source "$IMPL/scripts/remap.sh"
# shellcheck source=sums.sh
source "$IMPL/scripts/sums.sh"
cd "$IMPL"
CARGO_TARGET_DIR="$IMPL/target/node-windows" \
  remapped "$TARGET" cargo build --release --locked --target "$TARGET" -p idn-node --bin idn-node
cp "$IMPL/target/node-windows/$TARGET/release/idn-node.exe" "$OUT/"
sums "$OUT" idn-node.exe
cat "$OUT/SHA256SUMS"
echo "build-node-windows: idn-node $("$IMPL/scripts/workspace-version.sh") (${IDN_BUILD:-no tag}) in $OUT"
