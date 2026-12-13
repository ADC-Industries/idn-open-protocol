#!/bin/bash
# A release's assets, after scripts/package.sh [--sidecar] TAG (--sidecar builds the napi
# tarball too): checks ROOT/Releases/VER-TAG against its SHA256SUMS, adds the napi tarball
# when one of this version is built, writes SHA256SUMS again over everything, and prints
# the command that attaches them to the GitHub release of the tag vVER-TAG (made with the
# source, scripts/dev/export-public.sh). It publishes nothing itself: no crates.io, no npm,
# no upload unless you run the printed command.
#
#   scripts/release.sh TAG
#
# The assets (spec/extensions/idn-node.md §N.12.3): idn-windows-x64-VER-TAG.zip and
# idn-linux-x64-VER-TAG.zip with their -symbols zips, the sidecar image's archive and
# digest when package.sh made them (--sidecar), adc-industries-idn-site-manager-VER.tgz,
# SHA256SUMS.
#
# IDN has no update product of its own (idn-site-manager.md §SM.9): a carrying
# application signs its own releases with tools/idn-release; nothing here is signed.
set -euo pipefail
TAG="${1:?usage: scripts/release.sh TAG}"
IMPL="$(cd "$(dirname "$0")/.." && pwd)"
ROOT="$(cd "$IMPL/.." && pwd)"
VER="$("$IMPL/scripts/workspace-version.sh" --check)"
VT="$VER-$TAG"
OUT="$ROOT/Releases/$VT"
[ -f "$OUT/SHA256SUMS" ] || { echo "no $OUT/SHA256SUMS: run scripts/package.sh $TAG first" >&2; exit 1; }
(cd "$OUT" && sha256sum -c --quiet SHA256SUMS) || { echo "$OUT doesn't match its SHA256SUMS" >&2; exit 1; }
for f in "idn-windows-x64-$VT.zip" "idn-linux-x64-$VT.zip"; do
  [ -f "$OUT/$f" ] || { echo "no $OUT/$f" >&2; exit 1; }
done
# The napi binding's tarball (scripts/build-napi.sh), if built for this version and this
# tag (its package/BUILD.txt): an earlier build's is refused, not attached. The one
# package.sh --sidecar put in OUT (checked above) is kept when it is this tag's: only
# without it is target/napi's taken, which may have been cleaned or rebuilt for another
# tag since (code review 2026-12).
NAPI_NAME="adc-industries-idn-site-manager-$VER.tgz"
NAPI="${NAPI_OUT:-$IMPL/target/napi}/$NAPI_NAME"
napi_build() { tar -xzOf "$1" package/BUILD.txt 2>/dev/null || true; }
for f in "$OUT/adc-industries-idn-site-manager-"*.tgz; do
  [ -f "$f" ] || continue
  if [ "$f" = "$OUT/$NAPI_NAME" ] && [ "$(napi_build "$f")" = "$TAG" ]; then continue; fi
  rm -f "$f"
done
if [ -f "$OUT/$NAPI_NAME" ]; then
  echo "release: the napi tarball in $OUT is build $TAG: kept"
elif [ -f "$NAPI" ]; then
  NB="$(napi_build "$NAPI")"
  if [ "$NB" != "$TAG" ]; then
    echo "release: $NAPI is build '${NB:-unknown}', not $TAG: IDN_BUILD=$TAG scripts/build-napi.sh" >&2
    exit 1
  fi
  cp "$NAPI" "$OUT/"
elif [ -f "$OUT/idn-site-manager-sidecar-$VT.tar.gz" ]; then
  # (A sidecar release is for Site Manager integrators: it goes with the napi tarball.)
  echo "release: no napi tarball for $VER ($NAPI): scripts/package.sh --sidecar $TAG makes it" >&2
  exit 1
else
  echo "release: no napi tarball for $VER ($NAPI): IDN_BUILD=$TAG scripts/build-napi.sh makes it" >&2
fi
[ -f "$OUT/idn-site-manager-sidecar-$VT.tar.gz" ] \
  || echo "release: no sidecar image archive (scripts/package.sh --sidecar $TAG)" >&2
(cd "$OUT" && sha256sum -- * | grep -v ' SHA256SUMS$' > SHA256SUMS.new && mv SHA256SUMS.new SHA256SUMS)
echo "release assets for v$VT in $OUT:"
(cd "$OUT" && cut -c1-16,65- SHA256SUMS)
echo
echo "To attach them to the GitHub release (after the tag and its release exist):"
echo "  gh release upload v$VT --repo ADC-Industries/idn-open-protocol $OUT/*"
