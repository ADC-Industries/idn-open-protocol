#!/bin/bash
# Runs cargo in a memory-capped user scope (no swap), logging memory and CPU temperature
# once a second. An overrun kills the build inside the scope instead of freezing the machine.
#   capped.sh NAME MAXMEM JOBS cargo-args...
# Logs: build-kit/logs/NAME.mem (on disk: /tmp is RAM on this host and is wiped at boot).
# Stopping it stops the build: a TERM, INT or HUP to this script stops the scope (cargo
# and everything it started). IDN_CAP_OWNER: PIDs (space-separated) of the scripts that
# run this one (package.sh, test-all.sh, build-android.sh add their own); when one of them
# is gone, killed by any signal, the scope is stopped within a second too.
S=$(cd "$(dirname "$(readlink -f "$0")")" && pwd); source "$S/common.sh"
set -u
name=$1 max=$2 jobs=$3
# idn-release (YubiKeys over PC/SC) links libpcsclite: the kit's pcsc/ has the .so link
# that a fresh build needs (as package.sh sets it).
[ -z "${PCSC_LIB_DIR:-}" ] && [ -d "$K/pcsc" ] && export PCSC_LIB_DIR="$K/pcsc"
shift 3
dir=$K/logs
mkdir -p "$dir"
log=$dir/$name.mem
: > "$log"
hw=$(dirname "$(grep -l k10temp /sys/class/hwmon/hwmon*/name)")
# The sampler ends with this script, however it ends: it stops when the script is gone
# (killed by a signal the trap can't see), and it doesn't hold the callers' open files
# (a caller's build lock on fd 9 kept the lock for an hour after its script was killed).
parent=$$
(
  exec 9>&-
  while sleep 1; do
    kill -0 "$parent" 2>/dev/null || exit 0
    # A caller that is gone (killed, even by SIGKILL) takes its build with it.
    for o in ${IDN_CAP_OWNER:-}; do
      [ -e "/proc/$o" ] || systemctl --user stop "$name-$parent.scope" 2>/dev/null
    done
    cg=$(systemctl --user show -p ControlGroup --value "$name-$$.scope" 2>/dev/null)
    [ -n "$cg" ] && [ -d "/sys/fs/cgroup$cg" ] || continue
    d=/sys/fs/cgroup$cg
    echo "$(date +%T) cur=$(( $(cat $d/memory.current) / 1048576 ))M peak=$(( $(cat $d/memory.peak) / 1048576 ))M anon=$(awk '/^anon /{print int($2/1048576)}' $d/memory.stat)M avail=$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo)M cpu=$(( $(cat $hw/temp1_input) / 1000 ))C procs=$(wc -l < $d/cgroup.procs) oom_kills=$(awk '/oom_kill /{print $2}' $d/memory.events)" >> "$log"
  done
) &
sampler=$!
trap 'kill $sampler 2>/dev/null' EXIT
# The build runs in the background and is waited for: bash runs a trap only once the
# foreground command has ended, so with cargo in the foreground a kill of this script
# left the build running (code review 2026-12). The trap stops the scope; before the
# scope exists, the process that is starting it.
cargo_pid=
stop_build() {
  systemctl --user stop "$name-$$.scope" 2>/dev/null \
    || { [ -n "$cargo_pid" ] && kill "$cargo_pid" 2>/dev/null; }
}
trap 'stop_build; exit 143' TERM INT HUP
# A hard CPU ceiling for everything in the scope (compilers, their threads, linkers):
# CAP_CPU, default 400% (four cores of the host's 16; builds at 4 jobs still
# drove the load to 65, each compile and link running threads of its own).
# (In the background bash would ignore INT and QUIT in it and give it /dev/null as its
# input: the build and its tests get both as in the foreground.)
(
  trap - INT QUIT
  CARGO_BUILD_JOBS=$jobs exec systemd-run --user --scope --unit="$name-$$" --collect -q \
    -p MemoryMax="$max" -p MemorySwapMax=0 -p CPUQuota="${CAP_CPU:-400%}" cargo "$@"
) <&0 &
cargo_pid=$!
wait "$cargo_pid"
rc=$?
kill $sampler 2>/dev/null
echo "cargo exit $rc"
echo "highest anonymous memory:"; sed 's/.*anon=\([0-9]*\)M.*/\1 &/' "$log" | sort -n | tail -1 | cut -d' ' -f2-
exit $rc
