#!/bin/sh
# Installs a Rust toolchain in a build image: the installer's program of one named version,
# run only when its checksum is the one written here. (It was the installer's script of the
# day, piped into a shell: whatever the site served ran in the images our programs are
# built in.)
#
#   install-rust.sh TOOLCHAIN
#
# RUSTUP_HOME and CARGO_HOME say where, as for the installer. Needs curl and sha256sum.
# A new installer version: RUSTUP_VERSION and the four sums, in the same commit. Each sum
# is the published one (…/rustup-init.sha256 beside the program), compared with the
# program as downloaded on another machine and network.
set -eu
TOOLCHAIN="${1:?usage: install-rust.sh TOOLCHAIN}"

RUSTUP_VERSION=1.28.2
SHA256_X86_64_GNU=20a06e644b0d9bd2fbdbfd52d42540bdde820ea7df86e92e533c073da0cdd43c
SHA256_X86_64_MUSL=e6599a1c7be58a2d8eaca66a80e0dc006d87bbcf780a58b7343d6e14c1605cb2
SHA256_AARCH64_GNU=e3853c5a252fca15252d07cb23a1bdd9377a8c6f3efa01531109281ae47f841c
SHA256_AARCH64_MUSL=a97c8f56d7462908695348dd8c71ea6740c138ce303715793a690503a94fc9a9

libc=gnu
[ -f /etc/alpine-release ] && libc=musl
case "$(uname -m)-$libc" in
  x86_64-gnu) want=$SHA256_X86_64_GNU ;;
  x86_64-musl) want=$SHA256_X86_64_MUSL ;;
  aarch64-gnu) want=$SHA256_AARCH64_GNU ;;
  aarch64-musl) want=$SHA256_AARCH64_MUSL ;;
  *) echo "install-rust: no installer known for $(uname -m)" >&2; exit 1 ;;
esac
target="$(uname -m)-unknown-linux-$libc"
if ! printf '%s\n' "$want" | grep -Eqx '[0-9a-f]{64}'; then
  echo "install-rust: no checksum for rustup-init $RUSTUP_VERSION ($target): write it in scripts/install-rust.sh" >&2
  exit 1
fi
dir="$(mktemp -d)"
trap 'rm -rf "$dir"' EXIT
curl --proto '=https' --tlsv1.2 -sSfL -o "$dir/rustup-init" \
  "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/$target/rustup-init"
if ! echo "$want  $dir/rustup-init" | sha256sum -c - >/dev/null 2>&1; then
  echo "install-rust: rustup-init $RUSTUP_VERSION ($target) hasn't the checksum in scripts/install-rust.sh: not run" >&2
  exit 1
fi
chmod 700 "$dir/rustup-init"
"$dir/rustup-init" -y --profile minimal --default-toolchain "$TOOLCHAIN" --no-modify-path
