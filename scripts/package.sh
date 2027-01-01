#!/bin/bash
# Builds IDN's components for a build "TAG". IDN is libraries an application builds into
# itself from the tagged source: a release carries only the napi tarball and the Android
# libraries (scripts/release.sh). The programs built here, and their zips, are the lab's,
# and the check that every program builds for Windows and Linux
# (docs/WINDOWS-COMPONENTS.md, docs/LINUX-COMPONENTS.md; spec/extensions/idn-node.md
# §N.12.3). Names carry VER-TAG: the crate version, then the build tag.
#
#   scripts/package.sh TAG             the lab's handoff and the programs' zips
#   scripts/package.sh --lab TAG       Linux only, for a lab round on Linux: the handoff and
#                                      the Linux zip; no Windows build
#   scripts/package.sh --lab-windows TAG
#                                      Windows only, for a lab round on Windows: the Windows
#                                      zip and a handoff of the Windows lab tools; no Linux
#                                      build
#   scripts/package.sh --napi TAG      also the napi tarball as a release asset (slow, its
#                                      tests run on what was built; or
#                                      IDN_PACKAGE_NAPI=1; 0/off/false/no: off). The sidecar
#                                      image is not built here: integrators build it from its
#                                      Dockerfile (installer/docker/site-manager-sidecar)
#   scripts/package.sh --android TAG   also the Android display library (AAR) as a release
#                                      asset, and its test app in the handoff
#                                      (scripts/build-android.sh; build-kit/android)
#
# Out:
#   ROOT/handoff/TAG/                  the lab's handoff: the Linux zip's programs (one build,
#                                      on Debian 12) with lib/, the lab tools and clips,
#                                      LAB-TESTS.md, SHA256SUMS
#   ROOT/Releases/VER-TAG/             the build's files, with SHA256SUMS over them (the
#                                      zips for the lab; the napi tarball and the Android
#                                      libraries are the release's assets):
#     idn-windows-x64-VER-TAG.zip         every Windows program, the DLL plug-ins, the
#                                         drivers, FFmpeg's DLLs, the docs and licences
#     idn-windows-x64-VER-TAG-symbols.zip their debug symbols (.debug files)
#     idn-linux-x64-VER-TAG.zip           the Linux programs (built on Debian 12), FFmpeg's
#                                         libraries, the plug-ins, sample units and rules
#     idn-linux-x64-VER-TAG-symbols.zip   their debug symbols
#     adc-industries-idn-site-manager-VER.tgz   (--napi) the napi tarball
#                                         (scripts/build-napi.sh, built for TAG)
#     idn-android-VER-TAG.aar             (--android) the Android display library
#                                         (docs/ANDROID.md); its test app
#                                         idn-android-demo-VER-TAG.apk in the handoff only
#     idn-iem-VER-TAG.aar                 (--android) the Android in-ear monitoring library
#                                         (docs/ANDROID.md); its test app
#                                         idn-iem-demo-VER-TAG.apk in the handoff only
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
# IDN_PACKAGE_FRESH=1, starts over. The builds' full output is in its logs/ folder: only
# errors are shown here, and a step that fails says which log is its own.
set -euo pipefail
# One heavy build on this host at a time (shared lock with the other projects:
# scripts/lock.sh).
# shellcheck source=lock.sh
source "$(dirname "$0")/lock.sh"
heavy_lock package
# Its capped builds stop when this script is gone (scripts/dev/capped.sh).
export IDN_CAP_OWNER="${IDN_CAP_OWNER:+$IDN_CAP_OWNER }$$"

# ---- The run: its options, its folders, where an earlier run of the TAG got to

# The command line (LAB, NAPI_ON, ANDROID, TAG).
read_options() {
  LAB= NAPI_ON=
  # IDN_PACKAGE_NAPI: on unless empty or 0/off/false/no (any case).
  case "$(printf '%s' "${IDN_PACKAGE_NAPI:-}" | tr '[:upper:]' '[:lower:]')" in
    ""|0|off|false|no) ;;
    *) NAPI_ON=1 ;;
  esac
  while :; do
    case "${1:-}" in
      --lab) LAB=linux; shift ;;
      --lab-windows) LAB=windows; shift ;;
      --napi) NAPI_ON=1; shift ;;
      --android) ANDROID=1; shift ;;
      *) break ;;
    esac
  done
  TAG="${1:?usage: scripts/package.sh [--lab|--lab-windows] [--napi] [--android] TAG}"
  # Letters and digits only: a '-' split the hash lists' names.
  case "$TAG" in *[!A-Za-z0-9]*|"") echo "TAG: letters and digits only (Alpha67)" >&2; exit 1 ;; esac
}

# The folders, the shared lists, the version; the kit and the Vulkan headers looked for.
set_up() {
  IMPL="$(cd "$(dirname "$0")/.." && pwd)"
  ROOT="$(cd "$IMPL/.." && pwd)"
  # The programs and crates (one list for this script, the Linux builder and prune-target).
  # shellcheck source=programs.sh
  source "$IMPL/scripts/programs.sh"
  # shellcheck source=remap.sh
  source "$IMPL/scripts/remap.sh"
  # shellcheck source=sums.sh
  source "$IMPL/scripts/sums.sh"
  # The workspace version; a release build (not --lab) also checks its copies in the docs.
  if [ -z "$LAB" ]; then
    VER="$("$IMPL/scripts/workspace-version.sh" --check)"
  else
    VER="$("$IMPL/scripts/workspace-version.sh")"
  fi
  VT="$VER-$TAG"
  K="${IDN_KIT:-$ROOT/build-kit/windows}"
  F8="$K/$WINDOWS_FFMPEG8"
  CAP="${IDN_CAP:-$IMPL/scripts/dev/capped.sh}"
  if [ "$CAP" = none ]; then
    CAP=cargo_plain
    cargo_plain() { shift 3; cargo "$@"; local rc=$?; echo "cargo exit $rc"; return $rc; }
  fi
  [ -d "$K/h264" ] || { echo "no Windows kit at $K (scripts/setup-windows-kit.sh)" >&2; exit 1; }
  # The Windows build's FFmpeg (7.1, for idn-ffmpeg's library) and FFmpeg 8.1: checked up
  # front, not by a link error later.
  if [ "$LAB" != linux ]; then
    for d in ffmpeg8-dl ffmpeg/lib; do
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
  # rclone as released (rclone_into), and the lab's handoff.
  RC="$ROOT/build-kit/rclone/v1.76.1"
  H="$ROOT/handoff/$TAG"
  [ "$LAB" = windows ] && H="$ROOT/handoff/$TAG-windows"
  cd "$IMPL"
}

# The untracked files by their contents too, not only their names: a new module edited
# between two runs is another source. (Not a file: a folder that
# is a repository of its own, or a file that can't be read: listed by name only.)
untracked_sums() {
  git ls-files -o --exclude-standard -z | while IFS= read -r -d '' f; do
    { [ -f "$f" ] && sha256sum -- "$f" 2>/dev/null; } || printf '%s\n' "$f"
  done
}

# Where an earlier run of this TAG got to: STATE, the build date.
take_up() {
  # (A Windows lab build's own: the same TAG may have a Linux one beside it.)
  STATE="$ROOT/build-kit/package-state/$TAG"; [ "$LAB" = windows ] && STATE="$STATE-windows"
  SOURCE="$(git rev-parse HEAD) $( { git diff HEAD; git status --porcelain --untracked-files=all; untracked_sums; } | sha256sum | cut -c1-16) lab=${LAB:-0} napi=${NAPI_ON:-0} android=${ANDROID:-0}"
  if [ -z "${IDN_PACKAGE_FRESH:-}" ] && [ -f "$STATE/source" ] && [ "$(cat "$STATE/source")" = "$SOURCE" ]; then
    IDN_BUILD_DATE="$(cat "$STATE/date")"
    echo "package: taking up $TAG where it stopped (done: $(ls "$STATE/done" 2>/dev/null | tr '\n' ' '))"
  else
    rm -rf "$STATE"; mkdir -p "$STATE/done"
    IDN_BUILD_DATE="$(date '+%Y-%m-%d %H:%M')"
    printf '%s\n' "$SOURCE" > "$STATE/source"
    printf '%s\n' "$IDN_BUILD_DATE" > "$STATE/date"
  fi
  mkdir -p "$STATE/logs"
  export IDN_BUILD_DATE
  LINE="Build $TAG ($IDN_BUILD_DATE)"
}

# A build's folder is shared by every TAG (and by hand-made builds): a stamp in it says
# whose programs are in it. Taken away before a build, written after it.
# stamped DIR: whether DIR's programs are this TAG's from this source.
stamped() { [ "$(cat "$1/package-stamp" 2>/dev/null)" = "$TAG $SOURCE" ]; }
unstamp() { rm -f "$1/package-stamp"; }
stamp() { echo "$TAG $SOURCE" > "$1/package-stamp"; }

# todo STEP: whether STEP is still to do; done_step STEP: it is done.
todo() { [ ! -e "$STATE/done/$1" ]; }
done_step() { touch "$STATE/done/$1"; }
# logged NAME: passes its input on and adds it to NAME's log (a run taken up again, or
# another build of the same name, adds to it).
logged() {
  echo "== $(date '+%F %T')" >> "$STATE/logs/$1.log"
  tee -a "$STATE/logs/$1.log"
}
# failed NAME: says where NAME's whole output is; fails.
failed() {
  echo "package: $1 failed; its full output: $STATE/logs/$1.log" >&2
  return 1
}
# quiet NAME: the errors and cargo's exit, shown, the rest in NAME's log; fails unless cargo
# said "cargo exit 0" (a failed build packaged the old binaries under the new tag, and head
# could cut grep off under pipefail).
quiet() {
  local out
  out="$(logged "$1" | grep -E "^error|cargo exit" || true)"
  printf '%s\n' "$out" | sed -n '1,3p'
  grep -q "cargo exit 0" <<<"$out" || failed "$1"
}
# One Windows build, its settings set for it alone (scripts/programs.sh: windows_builds).
windows_build() { # NAME [VAR=VALUE…] cargo ARG…
  local name=$1; shift
  (
    while [ "$1" != cargo ]; do export "${1?}"; shift; done
    shift
    remapped x86_64-pc-windows-gnu $CAP "$name" 12G 8 "$@"
  ) 2>&1 | quiet "$name"
}

# rclone (MIT) as released, for cloud backup and stores (idn-rclone): its zip checked against rclone's
# signed SHA256SUMS, the program against the SHA-256 idn-rclone pins (it runs no other).
rclone_into() { # PLATFORM DIR
  local z="rclone-v1.76.1-$1.zip" exe=rclone t
  [ "$1" = windows-amd64 ] && exe=rclone.exe
  (cd "$RC" && grep -E " $z\$" SHA256SUMS | sha256sum -c --quiet) \
    || { echo "rclone: $z isn't the one rclone signed" >&2; exit 1; }
  t=$(mktemp -d)
  unzip -q -j -o "$RC/$z" "rclone-v1.76.1-$1/$exe" -d "$t"
  grep -q "$(sha256sum "$t/$exe" | cut -c1-64)" core/idn-rclone/src/lib.rs \
    || { echo "rclone: $1's program isn't the one idn-rclone pins" >&2; rm -rf "$t"; exit 1; }
  install -m 755 "$t/$exe" "$2/$exe"
  rm -rf "$t"
}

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
    cat core/idn-rclone/NOTICE-rclone.txt
    printf '\n\n======================================== libopus (the Opus codec), BSD-3-Clause\n\n'
    sed -n '/^Copyright/,$p' core/idn-voice-audio/NOTICE-libopus.txt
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

# ---- The steps, in the order they run (the list at the end)

# Linux: once, on Debian 12 (installer/linux/build): the zip's programs, the handoff's and
# the lab's tools are the same build.
build_linux() {
  LB="$ROOT/build-kit/linux-build/target/release"
  [ "$LAB" != windows ] || return 0
  if todo b-linux || ! stamped "$LB"; then
    unstamp "$LB"
    installer/linux/build/build.sh "$TAG" | tail -1 > "$STATE/ffmpeg"
    stamp "$LB"
    done_step b-linux
  fi
  FF="$(cat "$STATE/ffmpeg")"
}

# The Windows programs, and on a Windows lab round its tools.
build_windows() {
  [ "$LAB" != linux ] || return 0
  local w=target/x86_64-pc-windows-gnu/release w8=target/win-ffmpeg8/x86_64-pc-windows-gnu/release
  if ! todo b-windows && stamped "$w" && stamped "$w8"; then return 0; fi
  unstamp "$w"; unstamp "$w8"
  # (The runs themselves: scripts/programs.sh, shared with prune-target.sh.)
  windows_builds windows_build "$K"
  # The ASIO driver and the audio plugin carry no sound card code.
  cards_absent --target x86_64-pc-windows-gnu
  # A Windows lab round: the timing tools and the MQTT client too (as the Linux handoff's).
  if [ "$LAB" = windows ]; then
    windows_build pkg-tools cargo build --release --target x86_64-pc-windows-gnu -p idn-open-protocol \
      --example avsync --example stream_log --example beep_offset || true
    windows_build pkg-tools cargo build --release --target x86_64-pc-windows-gnu -p idn-mqtt --example mqtt || true
    windows_build pkg-tools cargo build --release --target x86_64-pc-windows-gnu -p idn-node \
      --example mqtt_watch --example modbus_sim || true
  fi
  stamp "$w"; stamp "$w8"
  done_step b-windows
}

# The lab's handoff: the Linux programs, the lab's tools, clips and list.
handoff_linux() {
  { [ "$LAB" != windows ] && todo handoff; } || return 0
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
  # FFmpeg's ffmpeg and ffprobe programs (for IDN Data's downloads: yt-dlp joins a video
  # and its sound with them), beside the programs as in the zip's bin/. Their run path is
  # $ORIGIN/../lib, which here is not the handoff's lib/: the image's patchelf points it there.
  for p in ffmpeg ffprobe; do
    "$(command -v docker || command -v podman)" run --rm -i "$IMG" sh -c \
      'cat > /tmp/p && patchelf --set-rpath "\$ORIGIN/lib" /tmp/p && cat /tmp/p' < "$FF/bin/$p" > "$H/$p"
    chmod 755 "$H/$p"
  done
  cp "$LB/DEPENDS.txt" "$H/"
  # The audio editors' plugins: one library, as IDN.clap and inside IDN.vst3.
  cp "$LB/libidn_audio_plugins.so" "$H/IDN.clap"
  mkdir -p "$H/IDN.vst3/Contents/x86_64-linux"
  cp "$LB/libidn_audio_plugins.so" "$H/IDN.vst3/Contents/x86_64-linux/IDN.so"
  for x in decode_bench compose_bench gateway_feed avsync lab_avsync stream_log beep_offset gpu_recv desk_bench; do
    if [ -f "$LB/examples/$x" ]; then cp "$LB/examples/$x" "$H/"; else echo "package.sh: $x didn't build (left out)" >&2; fi
  done
  for x in mqtt va_gpu_check mqtt_watch modbus_sim hosted_link hosted_site site_viewer helper_host handset app_data library_lab sm_library; do
    [ -f "$LB/examples/$x" ] && cp "$LB/examples/$x" "$H/"
  done
  # (A Node with the library's transcripts, for the lab alone.)
  if [ -f "$LB/idn-node-transcripts" ]; then cp "$LB/idn-node-transcripts" "$H/"; fi
  cp $K/h264/uhd.h264 $K/h264/uhd_1slice.h264 $K/h264/uhd.mp4 "$H/"
  for c in "${README_CRATES[@]}"; do
    [ -f "media/$c/README.md" ] && cp "media/$c/README.md" "$H/$c-README.md"
  done
  cp notes/LAB-TESTS.md docs/WINDOWS-COMPONENTS.md docs/LINUX-COMPONENTS.md "$H/"
  cp installer/linux/idn-site-manager.service installer/linux/idn-site-manager.env "$H/"
  echo "$LINE" > "$H/BUILD.txt"
  sums "$H"
  done_step handoff
}

# The release assets' folder (OUT) and the one they are put together in (STAGE).
assets_folders() {
  OUT="$ROOT/Releases/$VT"
  # (Kept when a zip of this run is in it already.)
  # (A lab build leaves the other system's zips of the TAG there.)
  if [ -z "$LAB" ] && todo zip-windows && todo zip-linux; then rm -rf "$OUT"; fi
  # The kit's pinned files are checked for the Windows zip alone.
  mkdir -p "$OUT"
  STAGE="$K/release"
  mkdir -p "$STAGE"
}

# The Windows zip and its symbols.
zip_windows() {
  { [ "$LAB" != linux ] && todo zip-windows; } || return 0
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
  # The audio editors' plugins, laid out as Common Files: one library as IDN.clap and IDN.vst3.
  mkdir -p "$WD/audio-plugins/CLAP" "$WD/audio-plugins/VST3/IDN.vst3/Contents/x86_64-win"
  cp $W/idn_audio_plugins.dll "$WD/audio-plugins/CLAP/IDN.clap"
  cp $W/idn_audio_plugins.dll "$WD/audio-plugins/VST3/IDN.vst3/Contents/x86_64-win/IDN.vst3"
  # FFmpeg 8.1 as BtbN built it (not stripped), with ffmpeg and ffprobe (IDN Data's downloads).
  mkdir -p "$WD/ffmpeg"
  cp "$F8"/bin/*.dll "$F8"/bin/ffmpeg.exe "$F8"/bin/ffprobe.exe "$F8/LICENSE.txt" "$WD/ffmpeg/"
  licences "$WD"
  WS="$STAGE/$WN-symbols"
  split_symbols x86_64-w64-mingw32- "$WS" "$B"/idn*.exe "$B"/idn_*.dll \
    "$WD/audio-plugins/CLAP/IDN.clap"
  cp "$WD/audio-plugins/CLAP/IDN.clap" "$WD/audio-plugins/VST3/IDN.vst3/Contents/x86_64-win/IDN.vst3"
  rm -f "$OUT/$WN.zip" "$OUT/$WN-symbols.zip"
  (cd "$STAGE" && zip -q -r -X "$OUT/$WN.zip" "$WN" && zip -q -r -X "$OUT/$WN-symbols.zip" "$WN-symbols")
  done_step zip-windows
}

# A Windows lab round's handoff: the lab tools built for Windows (the programs are the
# zip's), the lab list, the test clips, SHA256SUMS.
handoff_windows() {
  { [ "$LAB" = windows ] && todo handoff; } || return 0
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
  sums "$H"
  done_step handoff
}

# Linux: built on Debian 12 (installer/linux/build), its FFmpeg's libraries beside.
zip_linux() {
  LN="idn-linux-x64-$VT"
  { [ "$LAB" != windows ] && todo zip-linux; } || return 0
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
  # FFmpeg's ffmpeg and ffprobe programs, for IDN Data's downloads: yt-dlp joins a video
  # and its sound with them (their run path is $ORIGIN/../lib too).
  install -m 755 "$FF/bin/ffmpeg" "$FF/bin/ffprobe" "$LD/bin/"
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
}

# The Linux zip tried on each system it is for (needs zip_linux's LN).
test_linux() {
  if [ -z "$LAB" ] && [ -z "${IDN_NO_LINUX_TEST:-}" ] && todo test-linux; then
    installer/linux/build/test.sh "$OUT/$LN.zip" 2> >(logged test-linux >&2) \
      | logged test-linux | grep -E "^==|^ok|not found|rror" \
      || failed test-linux
    done_step test-linux
  fi
}

# The napi binding's tarball for this tag (for a Site Manager integrator): built under
# this run's lock, then put beside the other assets.
napi_and_voice_web() {
  if [ -n "$NAPI_ON" ] && todo napi; then
    IDN_BUILD="$TAG" IDN_HEAVY_LOCK_HELD=1 scripts/build-napi.sh --test
    done_step napi
  fi
  if [ -n "$NAPI_ON" ]; then
    NAPI="${NAPI_OUT:-$IMPL/target/napi}/adc-industries-idn-site-manager-$VER.tgz"
    [ "$(tar -xzOf "$NAPI" package/BUILD.txt 2>/dev/null)" = "$TAG" ] \
      || { echo "package: $NAPI isn't build $TAG" >&2; exit 1; }
    cp "$NAPI" "$OUT/"
    # The browser Voice library beside it: plain JavaScript, packed as it is in the source,
    # with each worklet and its imports as one file too (dist/), the licences and the tag it was
    # packed for.
    WEB="$STAGE/voice-web"
    rm -rf "$WEB" "$OUT"/adc-industries-idn-voice-web-*.tgz
    mkdir -p "$WEB"
    cp -r media/idn-voice-web/index.js media/idn-voice-web/index.d.ts media/idn-voice-web/src \
      media/idn-voice-web/README.md media/idn-voice-web/package.json "$WEB/"
    node media/idn-voice-web/scripts/bundle-worklets.js "$WEB/dist" \
      || { echo "package: the browser Voice library's worklets weren't bundled" >&2; exit 1; }
    cp LICENSE-MIT LICENSE-APACHE NOTICE "$WEB/"
    echo "$TAG" > "$WEB/BUILD.txt"
    (cd "$WEB" && npm pack --silent --pack-destination "$OUT" > /dev/null)
    [ -f "$OUT/adc-industries-idn-voice-web-$VER.tgz" ] \
      || { echo "package: no browser Voice library packed" >&2; exit 1; }
  fi
}

# The Android libraries (AARs: display, in-ear monitoring) and their test apps (the lab's,
# in the handoff).
android_libraries() {
  if [ -n "${ANDROID:-}" ] && todo android; then
    # A failed build stops the run (it was hidden, and an older AAR left in the stage could
    # be shipped); build-android.sh removes its earlier AAR first.
    ANDROID_OUT="$STAGE/android" IDN_BUILD="$TAG" IDN_HEAVY_LOCK_HELD=1 scripts/build-android.sh \
      2> >(logged android >&2) | logged android | grep -E "^build-android: /|error" \
      || failed android
    AV="$VER"
    for lib in idn-android idn-iem; do
      [ -f "$STAGE/android/$lib-$AV.aar" ] || { echo "package: no $lib AAR built" >&2; exit 1; }
      cp "$STAGE/android/$lib-$AV.aar" "$OUT/$lib-$VT.aar"
      if [ -d "$H" ]; then
        cp "$STAGE/android/$lib-demo-$AV.apk" "$H/$lib-demo-$VT.apk"
        (cd "$H" && sha256sum "$lib-demo-$VT.apk" >> SHA256SUMS)
      fi
    done
    done_step android
  fi
}

# SHA256SUMS over the release's files; the staging folder goes.
checksums() {
  # (An earlier scripts/release.sh's folder of assets goes: made again from these.)
  rm -rf "$OUT/release"
  sums "$OUT"
  rm -rf "$STAGE"
}

# The five newest builds kept in Releases.
keep_five() {
  mapfile -t STALE < <(ls -dt "$ROOT/Releases"/*/ 2>/dev/null | tail -n +6)
  for d in "${STALE[@]:-}"; do
    [ -n "$d" ] || continue
    echo "pruning older release $(basename "$d") (keeping the latest 5)"
    rm -rf "${d:?}"
  done
}

# What was made, and where.
show() {
  echo "$LINE"
  echo "handoff: $H"
  # (A Windows lab handoff has the tools alone: none of these.)
  (cd "$H" && grep -E " idn$| idn-node$| idn-session$| idn-switcher$| idn-site-manager$" SHA256SUMS | cut -c1-16,65- || true)
  echo "release: $OUT"
  (cd "$OUT" && cut -c1-16,65- SHA256SUMS && ls -l --block-size=K)
}

read_options "$@"
set_up
take_up
build_linux
build_windows
handoff_linux
assets_folders
zip_windows
handoff_windows
zip_linux
test_linux
napi_and_voice_web
android_libraries
checksums
keep_five
show
