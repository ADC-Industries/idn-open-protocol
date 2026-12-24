# The heavy-build lock (sourced by bash): one heavy build or test run on this host at a
# time, shared with the other projects' (/tmp is RAM here: the lock file goes at reboot,
# as it should). scripts/package.sh, scripts/dev/test-all.sh, scripts/dev/prune-target.sh,
# scripts/build-napi.sh, scripts/build-android.sh and scripts/build-node-windows.sh take
# it, each first thing, with:
#
#   heavy_lock NAME
#
# It waits for the lock (saying so, as NAME), holds it on fd 9 to the script's end (freed
# if the script dies) and exports IDN_HEAVY_LOCK_HELD=1, so the scripts it runs don't wait
# for it. With IDN_HEAVY_LOCK_HELD=1 already set (the caller holds it), it does nothing.
#
# Don't wrap these scripts in a `flock /tmp/heavy-build.lock …` of your own: the wrapper's
# hold and the script's are two locks, and the script waits for its own caller for ever.
# A wrapper that does hold it sets IDN_HEAVY_LOCK_HELD=1 for what it runs.
# (IDN_HEAVY_LOCK: another lock file, for trying the scripts out.)
heavy_lock() { # NAME
  [ "${IDN_HEAVY_LOCK_HELD:-}" = 1 ] && return 0
  local f=${IDN_HEAVY_LOCK:-/tmp/heavy-build.lock}
  exec 9>"$f"
  if ! flock -n 9; then
    echo "$1: waiting for another heavy build ($f)" >&2
    flock 9
  fi
  export IDN_HEAVY_LOCK_HELD=1
}
