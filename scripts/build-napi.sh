#!/bin/bash
# Builds the Node.js addon of IDN Site Manager (media/idn-site-manager-napi,
# spec/extensions/idn-site-manager-napi.md) in Docker, one container per platform, and puts
# them together as one tarball for a GitHub release asset. Never published to npm.
#
#   scripts/build-napi.sh [--test] [VARIANT…]
#
# VARIANT: x64-musl (node:24-alpine), x64-gnu (node:24-bookworm), arm64-musl, arm64-gnu
# (the same images with --platform linux/arm64: on an x64 host through QEMU, slow).
# Default: x64-musl x64-gnu. --test runs the node:test files in each container against
# what it built (the fake machine included).
#
# IDN_TEST_POSTGRES (a postgres:// URL of a throwaway database the containers can reach;
# NAPI_NETWORK names the Docker network to run them on, `host` for one on loopback) lets
# --test run the store tests too; without it they are skipped.
#
# IDN_BUILD (default "napi") is the build's tag: give the release's TAG
# (IDN_BUILD=TAG scripts/build-napi.sh) so scripts/release.sh takes the tarball;
# scripts/package.sh --napi TAG runs it so.
#
# Out (NAPI_OUT, default target/napi):
#   <VARIANT>/idn-site-manager.linux-<VARIANT>.node
#   <VARIANT>/idn-fake-machine
#   <VARIANT>/BUILD.txt   the tag it was built for (written once it loaded and passed)
#   adc-industries-idn-site-manager-<VERSION>.tgz   npm's tarball layout (package/…): every
#       variant built for this tag (now or by an earlier run), the loader, the types, the
#       tests, the fake machines and package/BUILD.txt (the tag); `npm install ./that.tgz`
#       or its release URL
#   SHA256SUMS
#
# Cargo.lock must already have the addon's dependencies (the builds are --locked): after
# changing them, one `cargo build -p idn-site-manager-napi` on the host updates it.
# One heavy build on this host at a time (the shared lock, as scripts/package.sh); each
# container gets 4 CPUs and 8 GB (NAPI_CPUS, NAPI_MEMORY).
set -euo pipefail
IMPL="$(cd "$(dirname "$0")/.." && pwd)"
CRATE="$IMPL/media/idn-site-manager-napi"
# The fake machine (sidecar tests): its package and program, copied out as idn-fake-machine.
FAKE_PKG=idn-node
FAKE_BIN=idn-fake-machine
OUT="${NAPI_OUT:-$IMPL/target/napi}"
TOOLCHAIN=1.99.1
TEST=
VARIANTS=()
for a in "$@"; do
  case "$a" in
    --test) TEST=1 ;;
    x64-musl|x64-gnu|arm64-musl|arm64-gnu) VARIANTS+=("$a") ;;
    *) echo "usage: scripts/build-napi.sh [--test] [x64-musl|x64-gnu|arm64-musl|arm64-gnu]…" >&2; exit 2 ;;
  esac
done
[ ${#VARIANTS[@]} -eq 0 ] && VARIANTS=(x64-musl x64-gnu)
VER="$("$(dirname "$0")/workspace-version.sh")"
# package.json is copied as it is: its version must be the workspace's (the tarball is
# named from it), else a bump that missed it ships a package saying the old one.
PKG_VER="$(sed -n 's/^[[:space:]]*"version":[[:space:]]*"\([^"]*\)".*/\1/p' "$CRATE/package.json" | head -1)"
if [ "$PKG_VER" != "$VER" ]; then
  echo "build-napi: package.json says version ${PKG_VER:-(none)}, the workspace $VER: make them the same" >&2
  exit 1
fi
BUILD="${IDN_BUILD:-napi}"

# (scripts/lock.sh; IDN_HEAVY_LOCK_HELD=1: run by scripts/package.sh, which holds it.)
# shellcheck source=lock.sh
source "$IMPL/scripts/lock.sh"
heavy_lock build-napi
# shellcheck source=sums.sh
source "$IMPL/scripts/sums.sh"

mkdir -p "$OUT"

# What runs inside each container: Rust (cached in a volume), the addon and the fake
# machine built, both copied out, then the tests when asked.
INSIDE='
set -eu
if [ -f /etc/alpine-release ]; then
  # (CMake and libclang: libopus and whisper.cpp are built from source.)
  apk add --no-cache build-base curl ca-certificates cmake clang-dev linux-headers >/dev/null
  # Node.js on Alpine links musl dynamically, so the addon must too: Rust builds musl
  # programs static unless told, and a static cdylib cannot be loaded.
  export RUSTFLAGS="-C target-feature=-crt-static"
elif ! command -v cmake >/dev/null 2>&1 || ! ls /usr/lib/llvm-*/lib/libclang* >/dev/null 2>&1; then
  apt-get update -qq >/dev/null && apt-get install -y -qq --no-install-recommends cmake libclang-dev >/dev/null
fi
export RUSTUP_HOME=/rust/rustup CARGO_HOME=/rust/cargo PATH=/rust/cargo/bin:$PATH
# The sources named as in every build (scripts/remap.sh), not by the container'"'"'s folders.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=/rust/cargo/registry/src=/cargo --remap-path-prefix=/rust/rustup=/rustup --remap-path-prefix=/src=/idn"
if ! rustup run "$TOOLCHAIN" rustc --version >/dev/null 2>&1; then
  sh /src/scripts/install-rust.sh "$TOOLCHAIN"
fi
cd /src
cargo +"$TOOLCHAIN" build --locked --release --jobs "$JOBS" -p idn-site-manager-napi
cargo +"$TOOLCHAIN" build --locked --release --jobs "$JOBS" -p "$FAKE_PKG" --bin "$FAKE_BIN"
mkdir -p "/out/$VARIANT"
# Given to the host user however the rest ends (files left to root stopped the next build).
trap "chown -R \"$HOST_UID:$HOST_GID\" \"/out/$VARIANT\"" EXIT
cp /target/release/libidn_site_manager_napi.so "/out/$VARIANT/idn-site-manager.linux-$VARIANT.node"
cp "/target/release/$FAKE_BIN" "/out/$VARIANT/idn-fake-machine"
# It loads, and the platform tag the loader computes is this variant.
mkdir -p /tmp/pkg/bin/linux-$VARIANT
cp /src/media/idn-site-manager-napi/index.js /src/media/idn-site-manager-napi/index.d.ts \
   /src/media/idn-site-manager-napi/package.json /tmp/pkg/
cp -r /src/media/idn-site-manager-napi/tests /tmp/pkg/
cp "/out/$VARIANT/idn-site-manager.linux-$VARIANT.node" /tmp/pkg/
cp "/out/$VARIANT/idn-fake-machine" /tmp/pkg/bin/linux-$VARIANT/
node -e "const i = require(\"/tmp/pkg/index.js\"); if (i.platformTag() !== \"linux-$VARIANT\") { console.error(\"platform tag\", i.platformTag()); process.exit(1) } console.log(\"loaded\", i.platformTag(), i.version)"
if [ -n "$TEST" ]; then
  # (The browser Voice library beside the package, where its test against the real server
  # looks for it: without it that test skipped itself.)
  cp -r /src/media/idn-voice-web /tmp/
  cd /tmp/pkg && VOICE_WEB_REQUIRED=1 node --test --test-concurrency=1 tests/*.test.mjs
fi
# Last: the tag says built and passed, which is what is packed.
echo "$IDN_BUILD" > "/out/$VARIANT/BUILD.txt"
'

for v in "${VARIANTS[@]}"; do
  arch=${v%-*} libc=${v#*-}
  platform=linux/amd64; [ "$arch" = arm64 ] && platform=linux/arm64
  image=node:24-bookworm; [ "$libc" = musl ] && image=node:24-alpine
  echo "build-napi: $v in $image ($platform)" >&2
  # The variant's earlier build gone first: one that fails leaves nothing to pack.
  rm -rf "${OUT:?}/$v"
  docker run --rm --platform "$platform" \
    --cpus "${NAPI_CPUS:-4}" --memory "${NAPI_MEMORY:-8g}" \
    -v "$IMPL:/src:ro" \
    -v "$OUT:/out" \
    -v "idn-napi-rust-$v:/rust" \
    -v "idn-napi-target-$v:/target" \
    -e CARGO_TARGET_DIR=/target -e TOOLCHAIN="$TOOLCHAIN" -e VARIANT="$v" -e TEST="$TEST" \
    -e FAKE_PKG="$FAKE_PKG" -e FAKE_BIN="$FAKE_BIN" \
    -e JOBS="${NAPI_JOBS:-4}" -e IDN_BUILD="$BUILD" \
    -e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
    ${IDN_TEST_POSTGRES:+-e IDN_TEST_POSTGRES="$IDN_TEST_POSTGRES"} \
    ${NAPI_NETWORK:+--network "$NAPI_NETWORK"} \
    "$image" sh -c "$INSIDE"
done

# The tarball: npm's layout, every variant in OUT built for this tag (now or before).
rm -f "$OUT/adc-industries-idn-site-manager-"*.tgz "$OUT/SHA256SUMS"
STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
P="$STAGE/package"
mkdir -p "$P/bin"
cp "$CRATE/index.js" "$CRATE/index.d.ts" "$CRATE/package.json" "$IMPL/LICENSE-MIT" "$IMPL/LICENSE-APACHE" "$IMPL/NOTICE" \
  "$IMPL/core/idn-voice-audio/NOTICE-libopus.txt" "$P/"
cp -r "$CRATE/tests" "$P/"
# The Postgres store's migrations, for an application that runs them itself
# (`store.migrate` off).
mkdir -p "$P/migrations/postgres"
cp "$IMPL"/core/idn-store/migrations/postgres/*.sql "$P/migrations/postgres/"
found=0 packed=()
for v in x64-musl x64-gnu arm64-musl arm64-gnu; do
  [ -f "$OUT/$v/idn-site-manager.linux-$v.node" ] || continue
  if [ "$(cat "$OUT/$v/BUILD.txt" 2>/dev/null)" != "$BUILD" ]; then
    echo "build-napi: $v in $OUT is another build's (not $BUILD): left out" >&2
    continue
  fi
  cp "$OUT/$v/idn-site-manager.linux-$v.node" "$P/"
  mkdir -p "$P/bin/linux-$v"
  cp "$OUT/$v/idn-fake-machine" "$P/bin/linux-$v/"
  packed+=("$v/idn-site-manager.linux-$v.node" "$v/idn-fake-machine")
  found=$((found + 1))
done
[ "$found" -gt 0 ] || { echo "build-napi: nothing built for $BUILD in $OUT" >&2; exit 1; }
echo "$BUILD" > "$P/BUILD.txt"
TGZ="adc-industries-idn-site-manager-$VER.tgz"
tar -czf "$OUT/$TGZ" -C "$STAGE" package
sums "$OUT" "$TGZ" "${packed[@]}"
echo "build-napi: $OUT/$TGZ ($found variants, build $BUILD)"
