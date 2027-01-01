# The release's programs and how they are built, in one place (sourced by bash):
# scripts/package.sh, installer/linux/build/in-container.sh and scripts/dev/prune-target.sh
# read these lists, so a new program or crate is added here once.
# Sets variables, `windows_builds` and `cards_absent`; runs nothing by itself.

# The programs in each zip and the Linux build (Windows: NAME.exe).
PROGRAMS=(idn idn-node idn-session idn-codec idn-switcher idn-plugin-host idn-display
  idn-aoip idn-site-manager idn-voice-server idn-release)
# The lab's handoff: those, and the fake machine (a test helper, never released).
HANDOFF_PROGRAMS=("${PROGRAMS[@]}" idn-fake-machine)
# Windows: the programs built against FFmpeg 8.1 (their own target folder); the others
# are in the main Windows build's.
WINDOWS_FFMPEG8_PROGRAMS=(idn-session idn-codec idn-switcher)
# The crates whose README goes into the zips' docs and the handoff (as CRATE-README.md).
README_CRATES=(idn-node idn-site-manager idn-audio idn-asio idn-switcher idn-mixer
  idn-display)

# The programs that draw on the GPU (the switcher, idn-display, idn-codec's capture) turn
# on the library's `gpu` feature (§E.27), in a cargo run of their own: in one run, cargo
# gives every program the library with it, and each grew by wgpu's 2 MB for nothing.
GPU_CRATES=(idn-switcher idn-display idn-ffmpeg)
GPU_FEATURES=idn-ffmpeg/gpu,idn-ffmpeg/sound
# The OBS plugin and the kit under it: not in the release (an integrating application
# builds its own on media/idn-plugin-kit, with media/idn-obs as the example, linking each
# system's own OBS and FFmpeg); left out of the builds (the kit turns on the library's
# `gpu` feature, which would reach every program built in the same cargo run).
OBS_CRATES=(idn-plugin-kit idn-obs idn-obs-loader)
# Libraries other programs load (the ASIO driver, the CLAP/VST3 plugin): no sound card
# code. They take idn-audio without its `cards` feature, but cargo merges features over one
# run, so each is built in a run of its own and is in no other. (The OBS plugin is the
# third such library; it is not built here: OBS_CRATES.)
CARDLESS_CRATES=(idn-asio idn-audio-plugins)
# The main Windows build's crates (hand-picked: the Linux build is the whole workspace
# but the GPU, OBS and card-free crates).
WINDOWS_CRATES=(idn-node idn-site-manager idn-voice-server idn-open-protocol idn-ffmpeg
  idn-audio idn-mixer idn-plugin-host idn-cli idn-camera-source idn-aoip idn-release)

# As cargo arguments: the GPU run (`-p` each, the features), the other crates' exclusions
# from a workspace build, the Windows build's `-p` list.
GPU_ARGS=()
GPU_EXCLUDES=()
for _crate in "${GPU_CRATES[@]}"; do
  GPU_ARGS+=(-p "$_crate")
  GPU_EXCLUDES+=(--exclude "$_crate")
done
GPU_ARGS+=(--features "$GPU_FEATURES")
CARDLESS_EXCLUDES=()
for _crate in "${CARDLESS_CRATES[@]}"; do
  CARDLESS_EXCLUDES+=(--exclude "$_crate")
done
OBS_EXCLUDES=()
for _crate in "${OBS_CRATES[@]}"; do
  OBS_EXCLUDES+=(--exclude "$_crate")
done
WINDOWS_ARGS=()
for _crate in "${WINDOWS_CRATES[@]}"; do
  WINDOWS_ARGS+=(-p "$_crate")
done
unset _crate

# FFmpeg 8.1 for Windows (BtbN's LGPL build), in the Windows kit.
WINDOWS_FFMPEG8=ffmpeg8-dl/ffmpeg-n8.1.3-9-g29e619e767-win64-lgpl-shared-8.1

# windows_builds RUN KIT: the Windows release's cargo runs, in order, each given to RUN (a
# function) as: NAME [VAR=VALUE…] cargo ARG…. RUN's failure stops a script under `set -e`,
# but for the last run (the lab's tools: those that don't build are left out).
windows_builds() { # RUN KIT
  local run=$1 kit=$2
  local f8=$kit/$WINDOWS_FFMPEG8 args=(--release --target x86_64-pc-windows-gnu)
  # The main build's idn-ffmpeg library binds to the kit's FFmpeg 7.1 (none of these
  # programs loads FFmpeg; those that do are built below against 8.1).
  "$run" pkg-win FFMPEG_DIR="$kit/ffmpeg" cargo build "${args[@]}" \
    "${WINDOWS_ARGS[@]}" --bins --lib \
    --features idn-site-manager/postgres
  "$run" pkg-win-gpu cargo build "${args[@]}" -p idn-display --bins
  # The libraries without sound card code, one run each.
  local crate
  for crate in "${CARDLESS_CRATES[@]}"; do
    "$run" "pkg-win-$crate" cargo build "${args[@]}" -p "$crate" --lib
  done
  # What loads FFmpeg 8.1 (BtbN's LGPL build, in the zip's ffmpeg folder): idn-codec, the
  # switcher, and the per-user helper with the `capture` feature (remote support's screen:
  # the service in session 0 can't capture, so only the helper links FFmpeg; the Node and
  # the Site Manager run without it).
  "$run" pkg-win8 CARGO_TARGET_DIR=target/win-ffmpeg8 FFMPEG_DIR="$f8" \
    cargo build "${args[@]}" -p idn-ffmpeg --features gpu,sound --bins --examples
  "$run" pkg-win8-gpu CARGO_TARGET_DIR=target/win-ffmpeg8 FFMPEG_DIR="$f8" \
    cargo build "${args[@]}" -p idn-switcher --bins --examples
  "$run" pkg-win8-session CARGO_TARGET_DIR=target/win-ffmpeg8 FFMPEG_DIR="$f8" \
    cargo build "${args[@]}" -p idn-node --features capture --bin idn-session
  # The Windows sound tools for the lab.
  "$run" pkg-audio cargo build "${args[@]}" -p idn-audio --examples || true
}

# cards_absent [cargo tree ARG…]: fails if a CARDLESS_CRATES library, built in a run of its
# own with these arguments, would have sound card code. Builds nothing: cargo lists what
# that run compiles, with each crate's features.
cards_absent() {
  local crate tree
  for crate in "${CARDLESS_CRATES[@]}"; do
    tree="$(cargo tree "$@" -p "$crate" -e normal --prefix none -f '{p}|{f}')" \
      || { echo "$crate: cargo tree failed: not checked for sound card code" >&2; return 1; }
    # (No idn-audio listed: the list is not what this looks for, so it says nothing.)
    grep -q '^idn-audio ' <<<"$tree" \
      || { echo "$crate: no idn-audio in cargo tree's list: not checked" >&2; return 1; }
    if grep -E '^(cpal|wasapi) |^idn-audio .*\|(.*,)?cards(,|$| )' <<<"$tree" >&2; then
      echo "$crate: built with sound card code" >&2
      return 1
    fi
  done
}
