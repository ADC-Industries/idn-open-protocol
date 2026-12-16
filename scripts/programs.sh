# The release's programs and how they are built, in one place (sourced by bash):
# scripts/package.sh, installer/linux/build/in-container.sh and scripts/dev/prune-target.sh
# read these lists, so a new program or crate is added here once.
# Sets variables only.

# The programs in each zip and the Linux build (Windows: NAME.exe).
PROGRAMS=(idn idn-node idn-session idn-codec idn-switcher idn-plugin-host idn-display
  idn-aoip idn-site-manager idn-release)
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
# The main Windows build's crates (hand-picked: the Linux build is the whole workspace
# but the GPU and OBS crates).
WINDOWS_CRATES=(idn-node idn-site-manager idn-open-protocol idn-ffmpeg
  idn-audio idn-mixer idn-plugin-host idn-audio-plugins idn-cli idn-asio idn-camera-source
  idn-aoip idn-release)

# As cargo arguments: the GPU run (`-p` each, the features), the other crates' exclusions
# from a workspace build, the Windows build's `-p` list.
GPU_ARGS=()
GPU_EXCLUDES=()
for _crate in "${GPU_CRATES[@]}"; do
  GPU_ARGS+=(-p "$_crate")
  GPU_EXCLUDES+=(--exclude "$_crate")
done
GPU_ARGS+=(--features "$GPU_FEATURES")
OBS_EXCLUDES=()
for _crate in "${OBS_CRATES[@]}"; do
  OBS_EXCLUDES+=(--exclude "$_crate")
done
WINDOWS_ARGS=()
for _crate in "${WINDOWS_CRATES[@]}"; do
  WINDOWS_ARGS+=(-p "$_crate")
done
unset _crate
