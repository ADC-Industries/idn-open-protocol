#!/usr/bin/env bash
# Prints the workspace's version: `[workspace.package] version` in Cargo.toml, which every
# crate takes (`version.workspace = true`).
#
# --check: also fails when a copy that must name it doesn't: the napi package.json, the
# AAR in docs/ANDROID.md, the release line in README.md and docs/INTEGRATION.md
# (scripts/package.sh checks this for a release build, not a lab one).
set -euo pipefail
IMPL="$(cd "$(dirname "$0")/.." && pwd)"
VER="$(awk '/^\[workspace\.package\]/ { p = 1; next } /^\[/ { p = 0 }
  p && /^version *=/ { sub(/^[^"]*"/, ""); sub(/".*/, ""); print; exit }' "$IMPL/Cargo.toml")"
[ -n "$VER" ] || { echo "workspace-version: no [workspace.package] version in $IMPL/Cargo.toml" >&2; exit 1; }
if [ "${1:-}" = --check ]; then
  missing=()
  grep -q "\"version\": *\"$VER\"" "$IMPL/media/idn-site-manager-napi/package.json" \
    || missing+=("media/idn-site-manager-napi/package.json")
  grep -q "\"version\": *\"$VER\"" "$IMPL/media/idn-voice-web/package.json" \
    || missing+=("media/idn-voice-web/package.json")
  # (The release assets: idn-android-VER-TAG.aar, idn-iem-VER-TAG.aar.)
  grep -qE "idn-android-${VER//./\\.}-[A-Za-z0-9]+\\.aar" "$IMPL/docs/ANDROID.md" || missing+=("docs/ANDROID.md")
  grep -qE "idn-iem-${VER//./\\.}-[A-Za-z0-9]+\\.aar" "$IMPL/docs/ANDROID-IEM.md" || missing+=("docs/ANDROID-IEM.md")
  grep -qF "v$VER-" "$IMPL/README.md" || missing+=("README.md")
  grep -qF "v$VER-" "$IMPL/docs/INTEGRATION.md" || missing+=("docs/INTEGRATION.md")
  if [ ${#missing[@]} -gt 0 ]; then
    echo "workspace-version: $VER isn't named in: ${missing[*]}" >&2
    exit 1
  fi
fi
echo "$VER"
