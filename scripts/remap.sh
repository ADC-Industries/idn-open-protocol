# shellcheck shell=bash
# The build machine's own paths kept out of what is built (sourced by scripts/package.sh,
# scripts/build-android.sh and scripts/build-node-windows.sh; IMPL, the workspace, is set).
# Panic messages, debug lines and C's __FILE__ carry the path of the source they were
# compiled from: the user's home folder went into every library shipped. Named instead:
#   /cargo   the crates' sources (~/.cargo/registry/src)
#   /rustup  Rust's toolchains
#   /idn     the workspace
#   /build   anything else in the home folder, or beside the workspace (the build kits)
# The container builds (scripts/build-napi.sh, installer/linux/build) do the same for the
# containers' own folders.

# FROM=TO, a line each, the general ones first: of those that match, the last counts.
remap_pairs() {
  local home="${HOME%/}" beside
  beside="$(dirname "$IMPL")"
  [ -z "$home" ] || echo "$home=/build"
  [ "$beside" = / ] || echo "$beside=/build"
  echo "${CARGO_HOME:-$home/.cargo}/registry/src=/cargo"
  echo "${RUSTUP_HOME:-$home/.rustup}=/rustup"
  echo "$IMPL=/idn"
}

# remapped TRIPLE COMMAND…: runs COMMAND (cargo building for `--target TRIPLE`, or what runs
# it) with the paths replaced, in Rust and in C and C++ alike. The flags go in as
# `--config`, which cargo adds to .cargo/config.toml's for the target; RUSTFLAGS would
# replace those (Android's 16 KB pages). A RUSTFLAGS already set is taken in with them.
# Only this target's crates are built with them, not build scripts.
remapped() {
  (
    triple="$1"; shift
    read -r -a flags <<<"${RUSTFLAGS:-}"
    unset RUSTFLAGS
    c=
    while IFS= read -r pair; do
      flags+=("--remap-path-prefix=$pair")
      c+=" -ffile-prefix-map=$pair"
    done < <(remap_pairs)
    # (As the cc crate looks for them: the target's own, else the general ones.)
    t="${triple//-/_}"
    cv="CFLAGS_$t" cxxv="CXXFLAGS_$t"
    export "$cv=${!cv:-${TARGET_CFLAGS:-${CFLAGS:-}}}$c"
    export "$cxxv=${!cxxv:-${TARGET_CXXFLAGS:-${CXXFLAGS:-}}}$c"
    list="$(printf '"%s",' "${flags[@]//\"/\\\"}")"
    "$@" --config "target.$triple.rustflags=[${list%,}]"
  )
}
