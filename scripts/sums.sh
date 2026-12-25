# The checksum lists of what is built (sourced by bash: scripts/package.sh,
# scripts/release.sh, scripts/build-napi.sh, scripts/build-node-windows.sh).
#
#   sums DIR          DIR/SHA256SUMS over every file in DIR and its folders, by name (in
#                     bytes' order, whatever the language set), itself left out
#   sums DIR FILE…    over these files of DIR alone, in the order given
#
# Names are relative to DIR, as `sha256sum -c SHA256SUMS` there wants them. Fails, with an
# earlier list left as it was, when a file can't be read or there is none.
sums() ( # DIR [FILE…]
  set -o pipefail
  cd "$1" || exit 1
  shift
  if [ $# -gt 0 ]; then
    printf '%s\n' "$@"
  else
    find . -type f ! -name SHA256SUMS ! -name SHA256SUMS.new | sed 's|^\./||' | LC_ALL=C sort
  fi | xargs -r -d '\n' sha256sum -- > SHA256SUMS.new || exit 1
  [ -s SHA256SUMS.new ] || { echo "sums: no files in $PWD" >&2; exit 1; }
  mv SHA256SUMS.new SHA256SUMS
)
