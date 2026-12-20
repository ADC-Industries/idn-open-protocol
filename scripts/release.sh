#!/bin/bash
# A release's assets, after scripts/package.sh --napi --android TAG: checks
# ROOT/Releases/VER-TAG against its SHA256SUMS, puts the assets alone in
# ROOT/Releases/VER-TAG/release with a SHA256SUMS of their own, and prints the command
# that attaches them to the GitHub release of the tag vVER-TAG (made with the source,
# scripts/dev/export-public.sh). It publishes nothing itself: no crates.io, no npm, no
# upload unless you run the printed command.
#
#   scripts/release.sh TAG
#
# The assets (spec/extensions/idn-node.md §N.12.3): IDN is libraries an application
# builds into itself from the tagged source, so a release carries only what is not built
# with cargo alone: adc-industries-idn-site-manager-VER.tgz (the napi binding),
# adc-industries-idn-voice-web-VER.tgz (Voice for a browser, plain JavaScript),
# idn-android-VER-TAG.aar and idn-iem-VER-TAG.aar (the Android libraries), SHA256SUMS.
# The zips of built programs package.sh makes beside them are the lab's (and the check
# that every program builds for Windows and Linux): never attached. The Site Manager
# sidecar image is not an asset either: integrators build it from its Dockerfile.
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
# package.sh --napi put in OUT (checked above) is kept when it is this tag's: only
# without it is target/napi's taken, which may have been cleaned or rebuilt for another
# tag since.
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
else
  echo "release: no napi tarball for $VER ($NAPI): IDN_BUILD=$TAG scripts/build-napi.sh makes it" >&2
fi
rm -rf "$OUT/release"
(cd "$OUT" && sha256sum -- * | grep -v ' SHA256SUMS$' > SHA256SUMS.new && mv SHA256SUMS.new SHA256SUMS)
# The assets alone: the napi tarball, the browser Voice library and the Android libraries, never the programs' zips.
REL="$OUT/release"
mkdir -p "$REL"
WEB_NAME="adc-industries-idn-voice-web-$VER.tgz"
[ "$(tar -xzOf "$OUT/$WEB_NAME" package/BUILD.txt 2>/dev/null || true)" = "$TAG" ] \
  || { echo "release: $OUT/$WEB_NAME isn't build $TAG (scripts/package.sh --napi $TAG packs it)" >&2; exit 1; }
for f in "$OUT/$NAPI_NAME" "$OUT/$WEB_NAME" "$OUT/idn-android-$VT.aar" "$OUT/idn-iem-$VT.aar"; do
  [ -f "$f" ] || { echo "release: no $f (scripts/package.sh --napi --android $TAG makes it)" >&2; exit 1; }
  cp "$f" "$REL/"
done
(cd "$REL" && sha256sum -- * > SHA256SUMS)
echo "release assets for v$VT in $REL:"
(cd "$REL" && cut -c1-16,65- SHA256SUMS)
echo
echo "To attach them to the GitHub release (after the tag and its release exist):"
echo "  gh release upload v$VT --repo ADC-Industries/idn-open-protocol $REL/*"
