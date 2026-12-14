#!/bin/bash
# Builds IDN's components for a build "TAG": IDN ships no installers or packages, only
# programs and plug-ins that applications carry in their own installers
# (docs/WINDOWS-COMPONENTS.md, docs/LINUX-COMPONENTS.md; spec/extensions/idn-node.md
# §N.12.3). Names carry VER-TAG: the crate version, then the build tag.
#
#   scripts/package.sh TAG             the lab's handoff and the release assets
#   scripts/package.sh --lab TAG       Linux only, for a lab round on Linux: the handoff and
#                                      the Linux zip; no Windows build
#   scripts/package.sh --lab-windows TAG
#                                      Windows only, for a lab round on Windows: the Windows
#                                      zip and a handoff of the Windows lab tools; no Linux
#                                      build
#   scripts/package.sh --sidecar TAG   also the sidecar image and the napi tarball as
#                                      release assets (Docker; slow; or IDN_PACKAGE_SIDECAR=1;
#                                      0/off/false/no: off)
#   scripts/package.sh --android TAG   also the Android display library (AAR) as a release
#                                      asset, and its test app in the handoff
#                                      (scripts/build-android.sh; build-kit/android)
#
# Out:
#   ROOT/handoff/TAG/                  the lab's handoff: the Linux zip's programs (one build,
#                                      on Debian 12) with lib/, the lab tools and clips,
#                                      LAB-TESTS.md, SHA256SUMS
#   ROOT/Releases/VER-TAG/             the release assets, with SHA256SUMS over them:
#     idn-windows-x64-VER-TAG.zip         every Windows program, the DLL plug-ins, the
#                                         drivers, FFmpeg's DLLs, the docs and licences
#     idn-windows-x64-VER-TAG-symbols.zip their debug symbols (.debug files)
#     idn-linux-x64-VER-TAG.zip           the Linux programs (built on Debian 12), FFmpeg's
#                                         libraries, the plug-ins, sample units and rules
#     idn-linux-x64-VER-TAG-symbols.zip   their debug symbols
#     idn-site-manager-sidecar-VER-TAG.tar.gz + .digest   (--sidecar) `docker save | gzip`
#                                         of the sidecar image, and its image id
#     adc-industries-idn-site-manager-VER.tgz   (--sidecar) the napi tarball
#                                         (scripts/build-napi.sh, built for TAG)
#     idn-android-VER-TAG.aar             (--android) the Android display library
#                                         (docs/ANDROID.md); its test app
#                                         idn-android-demo-VER-TAG.apk in the handoff only
#   The five newest builds are kept in ROOT/Releases; older ones go.
#   (scripts/release.sh checks them all and prints the upload command.)
#
# ROOT is the folder above this repository. The Windows kit (IDN_KIT, default
# ROOT/build-kit/windows; scripts/setup-windows-kit.sh makes it) holds what is never in the
# repository: OBS's headers and DLLs, OBS 32's FFmpeg 7.1 and OBS 33's 8.1, BtbN's LGPL
# FFmpeg 8.1, DXC, the drivers, the H.264 test clips; the release is put together in it.
# Builds run through IDN_CAP (default impl/scripts/dev/capped.sh: a memory cap without
# swap, NAME MAXMEM JOBS cargo-args); with IDN_CAP=none, plain cargo. IDN_NO_LINUX_TEST=1
# skips the Linux zip's check on Debian 12, Ubuntu 24.04 and 26.04.
#
# A run cut short (killed, a failed step) is taken up where it stopped: run the same
# command again. Each step that finished is noted in ROOT/build-kit/package-state/TAG,
# with the source it was built from (the commit, the uncommitted changes, the untracked
# files' contents, the options);
# the same TAG from the same source skips those steps and keeps the first run's build
# date (it is in the programs: a new one would build them all again). Another source, or
# IDN_PACKAGE_FRESH=1, starts over.
set -euo pipefail
# One heavy build on this host at a time (shared lock with the other projects:
# scripts/lock.sh).
# shellcheck source=lock.sh
source "$(dirname "$0")/lock.sh"
heavy_lock package
# Its capped builds stop when this script is gone (scripts/dev/capped.sh).
export IDN_CAP_OWNER="${IDN_CAP_OWNER:+$IDN_CAP_OWNER }$$"
LAB= SIDECAR=
# IDN_PACKAGE_SIDECAR: on unless empty or 0/off/false/no (any case).
case "$(printf '%s' "${IDN_PACKAGE_SIDECAR:-}" | tr '[:upper:]' '[:lower:]')" in
  ""|0|off|false|no) ;;
  *) SIDECAR=1 ;;
esac
while :; do
  case "${1:-}" in
    --lab) LAB=linux; shift ;;
    --lab-windows) LAB=windows; shift ;;
    --sidecar) SIDECAR=1; shift ;;
    --android) ANDROID=1; shift ;;
    *) break ;;
  esac
done
TAG="${1:?usage: scripts/package.sh [--lab|--lab-windows] [--sidecar] [--android] TAG}"
# Letters and digits only: a '-' split the hash lists' names.
case "$TAG" in *[!A-Za-z0-9]*|"") echo "TAG: letters and digits only (Alpha67)" >&2; exit 1 ;; esac
IMPL="$(cd "$(dirname "$0")/.." && pwd)"
ROOT="$(cd "$IMPL/.." && pwd)"
# The programs and crates (one list for this script, the Linux builder and prune-target).
# shellcheck source=programs.sh
source "$IMPL/scripts/programs.sh"
# The workspace version; a release build (not --lab) also checks its copies in the docs.
if [ -z "$LAB" ]; then
  VER="$("$IMPL/scripts/workspace-version.sh" --check)"
else
  VER="$("$IMPL/scripts/workspace-version.sh")"
fi
VT="$VER-$TAG"
K="${IDN_KIT:-$ROOT/build-kit/windows}"
CAP="${IDN_CAP:-$IMPL/scripts/dev/capped.sh}"
if [ "$CAP" = none ]; then
  CAP=cargo_plain
  cargo_plain() { shift 3; cargo "$@"; local rc=$?; echo "cargo exit $rc"; return $rc; }
fi
[ -d "$K/h264" ] || { echo "no Windows kit at $K (scripts/setup-windows-kit.sh)" >&2; exit 1; }
# The OBS plugin's two builds (OBS 32's FFmpeg 7, OBS 33's FFmpeg 8) and FFmpeg 8.1:
# checked up front, not by a link error later.
if [ "$LAB" != linux ]; then
  for d in ffmpeg8-dl ffmpeg/lib ffmpeg-obs33/lib obs33-dll; do
    [ -d "$K/$d" ] || { echo "the Windows kit has no $d: run scripts/setup-windows-kit.sh" >&2; exit 1; }
  done
fi
export IDN_BUILD="$TAG"
# Captions on the GPU (idn-captions' gpu feature) build against the Vulkan headers and
# glslc (Ubuntu: glslc, libvulkan-dev). The headers alone, in a folder of their own: the
# MinGW build must not see /usr/include.
VK_INC="$ROOT/build-kit/vulkan-include"
if [ ! -f "$VK_INC/vulkan/vulkan.hpp" ]; then
  command -v glslc >/dev/null && [ -f /usr/include/vulkan/vulkan.hpp ] || {
    echo "no Vulkan headers or glslc (apt install glslc libvulkan-dev)" >&2; exit 1; }
  mkdir -p "$VK_INC" && cp -r /usr/include/vulkan /usr/include/vk_video "$VK_INC/"
fi
export Vulkan_INCLUDE_DIR="$VK_INC"
cd "$IMPL"
# ---- Where an earlier run of this TAG got to
# (A Windows lab build's own: the same TAG may have a Linux one beside it.)
STATE="$ROOT/build-kit/package-state/$TAG"; [ "$LAB" = windows ] && STATE="$STATE-windows"
# The untracked files by their contents too, not only their names: a new module edited
# between two runs is another source. (Not a file: a folder that
# is a repository of its own, or a file that can't be read: listed by name only.)
untracked_sums() {
  git ls-files -o --exclude-standard -z | while IFS= read -r -d '' f; do
    { [ -f "$f" ] && sha256sum -- "$f" 2>/dev/null; } || printf '%s\n' "$f"
  done
}
SOURCE="$(git rev-parse HEAD) $( { git diff HEAD; git status --porcelain --untracked-files=all; untracked_sums; } | sha256sum | cut -c1-16) lab=${LAB:-0} sidecar=${SIDECAR:-0} android=${ANDROID:-0}"
if [ -z "${IDN_PACKAGE_FRESH:-}" ] && [ -f "$STATE/source" ] && [ "$(cat "$STATE/source")" = "$SOURCE" ]; then
  IDN_BUILD_DATE="$(cat "$STATE/date")"
  echo "package: taking up $TAG where it stopped (done: $(ls "$STATE/done" 2>/dev/null | tr '\n' ' '))"
else
  rm -rf "$STATE"; mkdir -p "$STATE/done"
  IDN_BUILD_DATE="$(date '+%Y-%m-%d %H:%M')"
  printf '%s\n' "$SOURCE" > "$STATE/source"
  printf '%s\n' "$IDN_BUILD_DATE" > "$STATE/date"
fi
export IDN_BUILD_DATE
LINE="Build $TAG ($IDN_BUILD_DATE)"
# todo STEP: whether STEP is still to do; done_step STEP: it is done.
todo() { [ ! -e "$STATE/done/$1" ]; }
done_step() { touch "$STATE/done/$1"; }
# The errors and cargo's exit, shown; fails unless cargo said "cargo exit 0" (a failed
# build packaged the old binaries under the new tag, and head could cut grep off under
# pipefail).
quiet() {
  local out
  out="$(grep -E "^error|cargo exit" || true)"
  printf '%s\n' "$out" | sed -n '1,3p'
  grep -q "cargo exit 0" <<<"$out"
}
F8=$K/ffmpeg8-dl/ffmpeg-n8.1.3-9-g29e619e767-win64-lgpl-shared-8.1

# ---- Builds
# Linux: once, on Debian 12 (installer/linux/build): the zip's programs, the handoff's and
# the lab's tools are the same build.
LB="$ROOT/build-kit/linux-build/target/release"
if [ "$LAB" != windows ]; then
if todo b-linux; then
  installer/linux/build/build.sh "$TAG" | tail -1 > "$STATE/ffmpeg"
  done_step b-linux
fi
FF="$(cat "$STATE/ffmpeg")"
# The OBS plugin for Linux links this host's OBS and FFmpeg: built here (the handoff's).
todo b-obs && { $CAP pkg-linux 12G 8 build --release -p idn-obs 2>&1 | quiet; done_step b-obs; }
fi # (not a Windows lab build)
if [ "$LAB" != linux ] && todo b-windows; then
# Windows: the plugin binds to OBS 32's FFmpeg 7.1 (and below, OBS 33's 8.1); the rest
# builds with it too (none of these loads FFmpeg).
FFMPEG_DIR=$K/ffmpeg IDN_OBS_INCLUDE=$K/include IDN_OBS_LIB=$K/dll \
  $CAP pkg-win 12G 8 build --release --target x86_64-pc-windows-gnu \
  "${WINDOWS_ARGS[@]}" --bins --lib \
  --features idn-site-manager/postgres 2>&1 \
  | quiet
# The plugin again for OBS 33, which ships FFmpeg 8.1 (avcodec-62.dll): its headers and
# import libraries made from OBS 33's own DLLs (the kit's ffmpeg-obs33). idn_obs.dll is
# then media/idn-obs-loader, which loads the build for the OBS it runs in.
CARGO_TARGET_DIR=target/win-obs-ff8 FFMPEG_DIR=$K/ffmpeg-obs33 IDN_OBS_INCLUDE=$K/include IDN_OBS_LIB=$K/dll \
  $CAP pkg-win-obs8 12G 8 build --release --target x86_64-pc-windows-gnu -p idn-obs 2>&1 | quiet
# Each build against the OBS it is for: every OBS and FFmpeg function it imports there.
scripts/dev/obs-imports-check.py target/x86_64-pc-windows-gnu/release/idn_obs.dll $K/dll $K/ffmpeg/dll \
  || { echo "the OBS plugin's FFmpeg 7 build doesn't fit OBS 32" >&2; exit 1; }
scripts/dev/obs-imports-check.py target/win-obs-ff8/x86_64-pc-windows-gnu/release/idn_obs.dll $K/obs33-dll \
  || { echo "the OBS plugin's FFmpeg 8 build doesn't fit OBS 33" >&2; exit 1; }
$CAP pkg-win-gpu 12G 8 build --release --target x86_64-pc-windows-gnu -p idn-display --bins 2>&1 | quiet
# What loads FFmpeg 8.1 (BtbN's LGPL build, in the zip's ffmpeg folder): idn-codec, the
# switcher, and the per-user helper with the `capture` feature (remote support's screen:
# the service in session 0 can't capture, so only the helper links FFmpeg; the Node and
# the Site Manager run without it).
CARGO_TARGET_DIR=target/win-ffmpeg8 FFMPEG_DIR=$F8 \
  $CAP pkg-win8 12G 8 build --release --target x86_64-pc-windows-gnu -p idn-ffmpeg --features gpu,sound --bins --examples 2>&1 | quiet
CARGO_TARGET_DIR=target/win-ffmpeg8 FFMPEG_DIR=$F8 \
  $CAP pkg-win8-gpu 12G 8 build --release --target x86_64-pc-windows-gnu -p idn-switcher --bins --examples 2>&1 | quiet
CARGO_TARGET_DIR=target/win-ffmpeg8 FFMPEG_DIR=$F8 \
  $CAP pkg-win8-session 12G 8 build --release --target x86_64-pc-windows-gnu -p idn-node --features capture --bin idn-session 2>&1 | quiet
# The Windows sound tools for the lab.
$CAP pkg-audio 12G 8 build --release --target x86_64-pc-windows-gnu -p idn-audio --examples 2>&1 | quiet || true
# A Windows lab round: the timing tools and the MQTT client too (as the Linux handoff's).
if [ "$LAB" = windows ]; then
  $CAP pkg-tools 12G 8 build --release --target x86_64-pc-windows-gnu -p idn-open-protocol \
    --example avsync --example stream_log --example beep_offset --example audio_chain 2>&1 | quiet || true
  $CAP pkg-tools 12G 8 build --release --target x86_64-pc-windows-gnu -p idn-mqtt --example mqtt 2>&1 | quiet || true
  $CAP pkg-tools 12G 8 build --release --target x86_64-pc-windows-gnu -p idn-node \
    --example mqtt_watch --example modbus_sim 2>&1 | quiet || true
fi
done_step b-windows
fi # (not a Linux lab build)

# rclone (MIT) as released, for cloud backup (idn-cloud): its zip checked against rclone's
# signed SHA256SUMS, the program against the SHA-256 idn-cloud pins (it runs no other).
RC="$ROOT/build-kit/rclone/v1.76.1"
rclone_into() { # PLATFORM DIR
  local z="rclone-v1.76.1-$1.zip" exe=rclone t
  [ "$1" = windows-amd64 ] && exe=rclone.exe
  (cd "$RC" && grep -E " $z\$" SHA256SUMS | sha256sum -c --quiet) \
    || { echo "rclone: $z isn't the one rclone signed" >&2; exit 1; }
  t=$(mktemp -d)
  unzip -q -j -o "$RC/$z" "rclone-v1.76.1-$1/$exe" -d "$t"
  grep -q "$(sha256sum "$t/$exe" | cut -c1-64)" core/idn-cloud/src/lib.rs \
    || { echo "rclone: $1's program isn't the one idn-cloud pins" >&2; rm -rf "$t"; exit 1; }
  install -m 755 "$t/$exe" "$2/$exe"
  rm -rf "$t"
}

# ---- The lab's handoff (the Linux programs built on this host)
H="$ROOT/handoff/$TAG"
[ "$LAB" = windows ] && H="$ROOT/handoff/$TAG-windows"
if [ "$LAB" != windows ] && todo handoff; then
rm -rf "$H"; mkdir -p "$H"
for b in "${HANDOFF_PROGRAMS[@]}"; do
  [ -f "$LB/$b" ] && cp "$LB/$b" "$H/"
done
rclone_into linux-amd64 "$H"
# FFmpeg's libraries beside them (the programs look in $ORIGIN/lib too).
mkdir -p "$H/lib"
for so in libavcodec libavformat libavutil libswscale libswresample libavdevice libavfilter; do
  f=$(readlink -f "$FF/lib/$so.so")
  install -m 644 "$f" "$H/lib/$(objdump -p "$f" | awk '/SONAME/{print $2}')"
done
# unixODBC's libodbc.so.2 too (the Node's SQL module; the zip has it as a dependency to
# install, DEPENDS.txt), from the build's image: the lab host need not have it.
IMG="idn-linux-builder:bookworm-$(sha256sum installer/linux/build/Dockerfile | cut -c1-12)"
"$(command -v docker || command -v podman)" run --rm "$IMG" cat /usr/lib/x86_64-linux-gnu/libodbc.so.2 > "$H/lib/libodbc.so.2"
cp "$LB/DEPENDS.txt" "$H/"
cp target/release/libidn_obs.so "$H/"
# The audio editors' plugins: one library, as IDN.clap and inside IDN.vst3.
cp "$LB/libidn_audio_plugins.so" "$H/IDN.clap"
mkdir -p "$H/IDN.vst3/Contents/x86_64-linux"
cp "$LB/libidn_audio_plugins.so" "$H/IDN.vst3/Contents/x86_64-linux/IDN.so"
for x in decode_bench compose_bench avsync stream_log beep_offset audio_chain gpu_recv; do
  if [ -f "$LB/examples/$x" ]; then cp "$LB/examples/$x" "$H/"; else echo "package.sh: $x didn't build (left out)" >&2; fi
done
for x in mqtt va_gpu_check mqtt_watch modbus_sim hosted_link; do
  [ -f "$LB/examples/$x" ] && cp "$LB/examples/$x" "$H/"
done
cp $K/h264/uhd.h264 $K/h264/uhd_1slice.h264 $K/h264/uhd.mp4 "$H/"
for c in "${README_CRATES[@]}"; do
  [ -f "media/$c/README.md" ] && cp "media/$c/README.md" "$H/$c-README.md"
done
cp notes/LAB-TESTS.md docs/WINDOWS-COMPONENTS.md docs/LINUX-COMPONENTS.md "$H/"
cp installer/linux/idn-site-manager.service installer/linux/idn-site-manager.env "$H/"
echo "$LINE" > "$H/BUILD.txt"
(cd "$H" && find . -type f ! -name SHA256SUMS | sed 's|^\./||' | LC_ALL=C sort | xargs -d '\n' sha256sum > SHA256SUMS)
done_step handoff
fi

# ---- The release assets
OUT="$ROOT/Releases/$VT"
# (Kept when a zip of this run is in it already.)
# (A lab build leaves the other system's zips of the TAG there.)
if [ -z "$LAB" ] && todo zip-windows && todo zip-linux; then rm -rf "$OUT"; fi
# The kit's pinned files are checked for the Windows zip alone.
mkdir -p "$OUT"
STAGE="$K/release"
mkdir -p "$STAGE"
# The licences every zip carries: IDN's, then the third-party texts the programs contain.
licences() { # DIR
  {
    cat docs/LICENSE-intro.txt
    printf '\n\n======================================== MIT License\n\n'; cat LICENSE-MIT
    printf '\n\n======================================== Apache License 2.0\n\n'; cat LICENSE-APACHE
    printf '\n\n======================================== Open Media Transport (libomtnet, libvmx), MIT License\n\n'
    cat vendor/libvmx/LICENSE.txt
    printf '\n\n======================================== cwASIO (the ASIO interface definitions), MIT License\n\n'
    sed -n '/^MIT License/,$p' core/idn-asio-abi/NOTICE-cwASIO.txt
    printf '\n\n======================================== rclone (cloud backup), MIT License\n\n'
    cat core/idn-cloud/NOTICE-rclone.txt
  } > "$1/LICENSE.txt"
  cp LICENSE-MIT LICENSE-APACHE NOTICE "$1/"
  echo "$LINE" > "$1/BUILD.txt"
  mkdir -p "$1/docs"
  cp docs/WINDOWS-COMPONENTS.md docs/LINUX-COMPONENTS.md "$1/docs/"
  for c in "${README_CRATES[@]}"; do
    [ -f "media/$c/README.md" ] && cp "media/$c/README.md" "$1/docs/$c-README.md"
  done
}
# Debug symbols kept apart: each file's into SYMS as NAME.debug, the file stripped and
# linked to it (gdb and the crash reader find it by that name).
split_symbols() { # PREFIX SYMS FILE...
  local p=$1 syms=$2 f; shift 2
  mkdir -p "$syms"
  for f in "$@"; do
    "${p}objcopy" --only-keep-debug "$f" "$syms/$(basename "$f").debug"
    "${p}strip" --strip-debug --strip-unneeded "$f"
    (cd "$syms" && "${p}objcopy" --add-gnu-debuglink="$(basename "$f").debug" "$f")
  done
}

# Windows
if [ "$LAB" != linux ] && todo zip-windows; then
W=target/x86_64-pc-windows-gnu/release
W8=target/win-ffmpeg8/x86_64-pc-windows-gnu/release
WN="idn-windows-x64-$VT"
WD="$STAGE/$WN"
B="$WD/bin"
rm -rf "$WD" "$STAGE/$WN-symbols"
mkdir -p "$B"
# The kit's third-party files (DXC, the virtual drivers) as pinned.
(cd "$K" && grep -v '^#' "$IMPL/scripts/windows-kit.sha256" | sha256sum -c --quiet) \
  || { echo "a kit file isn't the pinned one (scripts/windows-kit.sha256)" >&2; exit 1; }
# Each program from its build: FFmpeg 8.1's or the main one.
for b in "${PROGRAMS[@]}"; do
  case " ${WINDOWS_FFMPEG8_PROGRAMS[*]} " in
    *" $b "*) cp "$W8/$b.exe" "$B/" ;;
    *) cp "$W/$b.exe" "$B/" ;;
  esac
done
cp $W/idn_asio.dll $W/idn_camera.dll "$B/"
# Direct3D 12's shader compiler: Microsoft's DXC (LLVM/NCSA licence; release v1.9.2609 in
# the kit), loaded by wgpu from beside the programs. Without it wgpu takes the old FXC,
# which couldn't compile the SpeedHQ encoder. Not dxil.dll: wgpu's DXC doesn't need it.
cp "$K/dxc/x/bin/x64/dxcompiler.dll" "$B/"
cp "$K/dxc/x/LICENSE-LLVM.txt" "$B/dxcompiler-LICENSE.txt"
rclone_into windows-amd64 "$B"
# VirtualDrivers' Virtual Display Driver and Virtual Audio Driver, MIT, signed by the
# SignPath Foundation, as released: the Node installs them from beside itself (§N.37).
VDD="$K/vdd/x"; VAD="$K/vad/x"
[ -f "$VDD/VirtualDisplayDriver/MttVDD.inf" ] || { echo "no Virtual Display Driver in $VDD" >&2; exit 1; }
[ -f "$VAD/Virtual Audio Driver/VirtualAudioDriver.inf" ] || { echo "no Virtual Audio Driver in $VAD" >&2; exit 1; }
mkdir -p "$B/drivers/display" "$B/drivers/audio"
cp "$VDD/VirtualDisplayDriver/"* "$VDD/LICENSE.txt" "$B/drivers/display/"
cp "$VAD/Virtual Audio Driver/"* "$VAD/LICENSE.txt" "$B/drivers/audio/"
# The OBS plugin, laid out as OBS's folder: the loader as idn_obs.dll, the two builds it
# chooses from in its data folder.
mkdir -p "$WD/obs/obs-plugins/64bit" "$WD/obs/data/obs-plugins/idn_obs/bin"
cp $W/idn_obs_loader.dll "$WD/obs/obs-plugins/64bit/idn_obs.dll"
cp $W/idn_obs.dll "$WD/obs/data/obs-plugins/idn_obs/bin/idn_obs_ffmpeg7.dll"
cp target/win-obs-ff8/x86_64-pc-windows-gnu/release/idn_obs.dll "$WD/obs/data/obs-plugins/idn_obs/bin/idn_obs_ffmpeg8.dll"
# The audio editors' plugins, laid out as Common Files: one library as IDN.clap and IDN.vst3.
mkdir -p "$WD/audio-plugins/CLAP" "$WD/audio-plugins/VST3/IDN.vst3/Contents/x86_64-win"
cp $W/idn_audio_plugins.dll "$WD/audio-plugins/CLAP/IDN.clap"
cp $W/idn_audio_plugins.dll "$WD/audio-plugins/VST3/IDN.vst3/Contents/x86_64-win/IDN.vst3"
# FFmpeg 8.1 as BtbN built it (not stripped), with ffmpeg and ffprobe (IDN Data).
mkdir -p "$WD/ffmpeg"
cp "$F8"/bin/*.dll "$F8"/bin/ffmpeg.exe "$F8"/bin/ffprobe.exe "$F8/LICENSE.txt" "$WD/ffmpeg/"
licences "$WD"
WS="$STAGE/$WN-symbols"
split_symbols x86_64-w64-mingw32- "$WS" "$B"/idn*.exe "$B"/idn_*.dll \
  "$WD/obs/obs-plugins/64bit/idn_obs.dll" "$WD/obs/data/obs-plugins/idn_obs/bin/"*.dll \
  "$WD/audio-plugins/CLAP/IDN.clap"
cp "$WD/audio-plugins/CLAP/IDN.clap" "$WD/audio-plugins/VST3/IDN.vst3/Contents/x86_64-win/IDN.vst3"
rm -f "$OUT/$WN.zip" "$OUT/$WN-symbols.zip"
(cd "$STAGE" && zip -q -r -X "$OUT/$WN.zip" "$WN" && zip -q -r -X "$OUT/$WN-symbols.zip" "$WN-symbols")
done_step zip-windows
fi
# A Windows lab round's handoff: the lab tools built for Windows (the programs are the
# zip's), the lab list, the test clips, SHA256SUMS.
if [ "$LAB" = windows ] && todo handoff; then
rm -rf "$H"; mkdir -p "$H"
for d in target/x86_64-pc-windows-gnu/release/examples target/win-ffmpeg8/x86_64-pc-windows-gnu/release/examples; do
  # Built in this run (not a tool since dropped), not cargo's hashed copies.
  find "$d" -maxdepth 1 -name '*.exe' -newer "$STATE/source" -regextype posix-extended \
    ! -regex '.*-[0-9a-f]{16}\.exe' -exec cp {} "$H/" \;
done
# Those that load FFmpeg find its DLLs beside them.
cp "$F8"/bin/*.dll "$H/"
cp $K/h264/uhd.h264 $K/h264/uhd_1slice.h264 $K/h264/uhd.mp4 "$H/"
cp notes/LAB-TESTS.md docs/WINDOWS-COMPONENTS.md "$H/"
echo "$LINE" > "$H/BUILD.txt"
(cd "$H" && find . -type f ! -name SHA256SUMS | sed 's|^\./||' | LC_ALL=C sort | xargs -d '\n' sha256sum > SHA256SUMS)
done_step handoff
fi

# Linux: built on Debian 12 (installer/linux/build), its FFmpeg's libraries beside.
LN="idn-linux-x64-$VT"
if [ "$LAB" != windows ] && todo zip-linux; then
LD="$STAGE/$LN"
rm -rf "$LD" "$STAGE/$LN-symbols"
mkdir -p "$LD/bin" "$LD/lib" "$LD/plugins/clap" "$LD/plugins/vst3/IDN.vst3/Contents/x86_64-linux" \
  "$LD/plugins/cwASIO" "$LD/share"
for b in "${PROGRAMS[@]}"; do
  install -m 755 "$LB/$b" "$LD/bin/$b"
done
rclone_into linux-amd64 "$LD/bin"
# FFmpeg's libraries the programs load, under their sonames (the programs' run path is
# $ORIGIN/../lib), and its licence. libavdevice (screens and webcams) and its libavfilter too.
for so in libavcodec libavformat libavutil libswscale libswresample libavdevice libavfilter; do
  f=$(readlink -f "$FF/lib/$so.so")
  install -m 644 "$f" "$LD/lib/$(objdump -p "$f" | awk '/SONAME/{print $2}')"
done
cp "$FF/LICENSE.txt" "$LD/lib/FFmpeg-LICENSE.txt"
install -m 644 "$LB/libidn_audio_plugins.so" "$LD/plugins/clap/IDN.clap"
install -m 644 "$LB/libidn_asio.so" "$LD/plugins/cwASIO/libidn_asio.so"
cp installer/linux/idn-site-manager.service installer/linux/idn-site-manager.env \
  installer/linux/idn-session.desktop installer/linux/50-idn-node.rules "$LD/share/"
cp "$LB/DEPENDS.txt" "$LD/"
licences "$LD"
LS="$STAGE/$LN-symbols"
split_symbols "" "$LS" "$LD"/bin/idn* "$LD/plugins/clap/IDN.clap" "$LD/plugins/cwASIO/libidn_asio.so"
install -m 644 "$LD/plugins/clap/IDN.clap" "$LD/plugins/vst3/IDN.vst3/Contents/x86_64-linux/IDN.so"
rm -f "$OUT/$LN.zip" "$OUT/$LN-symbols.zip"
(cd "$STAGE" && zip -q -r -X -y "$OUT/$LN.zip" "$LN" && zip -q -r -X "$OUT/$LN-symbols.zip" "$LN-symbols")
done_step zip-linux
fi
if [ -z "$LAB" ] && [ -z "${IDN_NO_LINUX_TEST:-}" ] && todo test-linux; then
  installer/linux/build/test.sh "$OUT/$LN.zip" | grep -E "^==|^ok|not found|rror"
  done_step test-linux
fi

# The sidecar image (idn-site-manager-sidecar.md §SC.7) as an archive and its image id.
if [ -n "$SIDECAR" ] && todo sidecar; then
  DOCKER=$(command -v docker || command -v podman)
  IMG="idn-site-manager-sidecar:$VT"
  # Tagged latest too, which the compose file runs by default (IDN_SIDECAR_IMAGE): the
  # archive loads as both.
  "$DOCKER" build -q -f installer/docker/site-manager-sidecar/Dockerfile \
    --build-arg IDN_BUILD="$TAG" --build-arg CARGO_BUILD_JOBS=8 -t "$IMG" \
    -t idn-site-manager-sidecar:latest . >/dev/null
  "$DOCKER" save "$IMG" idn-site-manager-sidecar:latest | gzip -n > "$OUT/idn-site-manager-sidecar-$VT.tar.gz"
  "$DOCKER" image inspect --format '{{.Id}}' "$IMG" > "$OUT/idn-site-manager-sidecar-$VT.digest"
  done_step sidecar
fi
# The napi binding's tarball for this tag, with the sidecar (both are for a Site Manager
# integrator): built under this run's lock, then put beside the other assets.
if [ -n "$SIDECAR" ] && todo napi; then
  IDN_BUILD="$TAG" IDN_HEAVY_LOCK_HELD=1 scripts/build-napi.sh
  done_step napi
fi
if [ -n "$SIDECAR" ]; then
  NAPI="${NAPI_OUT:-$IMPL/target/napi}/adc-industries-idn-site-manager-$VER.tgz"
  [ "$(tar -xzOf "$NAPI" package/BUILD.txt 2>/dev/null)" = "$TAG" ] \
    || { echo "package: $NAPI isn't build $TAG" >&2; exit 1; }
  cp "$NAPI" "$OUT/"
fi
# The Android display library (AAR) and its test app (the lab's, in the handoff).
if [ -n "${ANDROID:-}" ] && todo android; then
  # A failed build stops the run (it was hidden, and an older AAR left in the stage could
  # be shipped); build-android.sh removes its earlier AAR first.
  ANDROID_OUT="$STAGE/android" IDN_BUILD="$TAG" IDN_HEAVY_LOCK_HELD=1 scripts/build-android.sh \
    | grep -E "^build-android: /|error" \
    || { echo "package: the Android build failed" >&2; exit 1; }
  AV="$VER"
  [ -f "$STAGE/android/idn-android-$AV.aar" ] || { echo "package: no AAR built" >&2; exit 1; }
  cp "$STAGE/android/idn-android-$AV.aar" "$OUT/idn-android-$VT.aar"
  if [ -d "$H" ]; then
    cp "$STAGE/android/idn-android-demo-$AV.apk" "$H/idn-android-demo-$VT.apk"
    (cd "$H" && sha256sum idn-android-demo-$VT.apk >> SHA256SUMS)
  fi
  done_step android
fi
(cd "$OUT" && sha256sum -- * | grep -v ' SHA256SUMS$' > SHA256SUMS)
rm -rf "$STAGE"

# The five newest builds kept in Releases.
mapfile -t STALE < <(ls -dt "$ROOT/Releases"/*/ 2>/dev/null | tail -n +6)
for d in "${STALE[@]:-}"; do
  [ -n "$d" ] || continue
  echo "pruning older release $(basename "$d") (keeping the latest 5)"
  rm -rf "${d:?}"
done
echo "$LINE"
echo "handoff: $H"
# (A Windows lab handoff has the tools alone: none of these.)
(cd "$H" && grep -E " idn$| idn-node$| idn-session$| idn-switcher$| idn-site-manager$|libidn_obs" SHA256SUMS | cut -c1-16,65- || true)
echo "release: $OUT"
(cd "$OUT" && cut -c1-16,65- SHA256SUMS && ls -l --block-size=K)
