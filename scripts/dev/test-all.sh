#!/bin/bash
# The full test run, debug and release: cargo-nextest (every test in a process of its own,
# the programs side by side; .config/nextest.toml) and the doc tests (`cargo test --doc`,
# which nextest doesn't run), and the browser Voice library's own tests (Node.js, once).
# Builds first, one profile at a time (the build is what needs
# the memory and the CPU), then runs.
#   test-all.sh [seq|par]   seq (default, reliable): debug's tests, then release's; par: both at
#   once (half the time; a doubled load still upsets a test now and then)
#   IDN_TEST_REQUIRE=postgres,s3 test-all.sh   a test that would skip itself for want of one
#   of these needs fails instead (all: any need; the names: idn_common::testing::NEEDS). What
#   the tests themselves read (IDN_TEST_POSTGRES, IDN_TEST_S3, …) goes through as well.
# Logs and the summary: build-kit/test-all/ (summary.txt; per-test times in
# target/nextest/default/junit.xml, the last profile run). Exit 0 only when all passed.
S=$(cd "$(dirname "$(readlink -f "$0")")" && pwd); source "$S/common.sh"
set -u
# One heavy build or test run on this host at a time, shared with the other projects'
# (since 2026-11-20): wait for the lock, hold it to the end (freed if the run dies;
# scripts/lock.sh).
# shellcheck source=../lock.sh
source "$S/../lock.sh"
heavy_lock test-all
# Its capped builds and test runs stop when this script is gone (capped.sh).
export IDN_CAP_OWNER="${IDN_CAP_OWNER:+$IDN_CAP_OWNER }$$"
mode=${1:-seq}
out=$(workdir test-all)
cap=$S/capped.sh
cd "$ROOT"
command -v cargo-nextest >/dev/null || {
  echo "no cargo-nextest (build-kit/nextest: the prebuilt one from get.nexte.st, linked into ~/.cargo/bin)" >&2
  exit 2
}
command -v node >/dev/null || {
  echo "no node (Node.js 22 or later: the browser Voice library's tests)" >&2
  exit 2
}
: > "$out/summary.txt"
# The tests' state in a folder of their own, not the host's (~/.local/state: a desk test
# made device folders beside the real idn-aoip's).
export IDN_STATE_DIR=$out/state
rm -rf "$IDN_STATE_DIR"; mkdir -p "$IDN_STATE_DIR"
say() { echo "$*" | tee -a "$out/summary.txt"; }
start=$(date +%s)
[ -n "${IDN_TEST_REQUIRE:-}" ] && say "required: $IDN_TEST_REQUIRE"

# Build: the test programs of both profiles (nextest's run then only checks they're there).
# Gently (a full rebuild pegged the host): TA_JOBS jobs (default 4, 4 at most) at
# low priority. Each test program's link runs its own threads too, so 12 jobs drove the load
# to 80 on 16 cores beside the host's own services.
jobs=${TA_JOBS:-4}
# No incremental caches for these full builds (they write gigabytes a full rebuild never
# reads again: the disk, not the processor, was what stalled the host's services).
export CARGO_INCREMENTAL=0
for p in debug release; do
  flag=(); [ "$p" = release ] && flag=(--release)
  t=$(date +%s)
  if ! nice -n 10 "$cap" ta-build-$p 20G "$jobs" test --workspace --no-run "${flag[@]}" > "$out/build-$p.log" 2>&1; then
    say "$p: the build failed (build-$p.log)"; grep -E "^error" "$out/build-$p.log" | head -20 | tee -a "$out/summary.txt"
    exit 1
  fi
  say "$p: built in $(( $(date +%s) - t )) s"
done

# The tests of a nextest log that skipped themselves, wholly or in part, by need: the lines
# `SKIPPED(need): test (why)` of idn_common::testing::skip.
skipped() { # log
  grep -oE '^ *SKIPPED\([a-z0-9-]+\)' "$1" | sed 's/.*(\(.*\))/\1/' | sort | uniq -c \
    | awk '{ s = s (NR > 1 ? ", " : "") $1 " " $2 } END { print "  skipped:", (s ? s : "none") }'
}

run() { # profile
  local p=$1 flag=() t rc=0
  [ "$p" = release ] && flag=(--release)
  t=$(date +%s)
  # (No CPU ceiling while tests run: the real-time audio tests would be throttled into
  # false failures. Compiling is capped, capped.sh's CAP_CPU.)
  # Passing tests' output goes into the log too: a test that skipped itself says so there.
  # (So the summary's greps ask for the `[` of nextest's own lines, not a test's words.)
  CAP_CPU=1600% "$cap" ta-$p 16G 12 nextest run --workspace --no-fail-fast \
    --success-output immediate "${flag[@]}" > "$out/nextest-$p.log" 2>&1 || rc=1
  nice -n 10 "$cap" ta-doc-$p 16G "$jobs" test --workspace --doc "${flag[@]}" > "$out/doc-$p.log" 2>&1 || rc=1
  {
    echo "== $p ($(( $(date +%s) - t )) s)"
    grep -E "^ +Summary \[" "$out/nextest-$p.log" || echo "no nextest summary (nextest-$p.log)"
    grep -E "^ +(FAIL|TIMEOUT|SIGSEGV|SIGABRT|LEAK)[^[]*\[ *[0-9.]+s\]" "$out/nextest-$p.log" | sort -u
    grep -E "^ +SLOW \[" "$out/nextest-$p.log" | sort -u | head -10
    skipped "$out/nextest-$p.log"
    grep "^test result" "$out/doc-$p.log" | awk '{p+=$4; f+=$6} END {print "  doc tests: passed", p+0, "failed", f+0}'
    grep -E "^test .* FAILED" "$out/doc-$p.log"
  } > "$out/part-$p.txt"
  return $rc
}

# The browser Voice library's tests (plain JavaScript: nothing to build, neither debug nor
# release).
voice_web() {
  local t rc=0
  t=$(date +%s)
  (cd "$ROOT/media/idn-voice-web" \
    && node --test --test-force-exit --test-reporter=tap "tests/*.test.js") > "$out/voice-web.log" 2>&1 || rc=1
  # (No test found is no pass.)
  grep -qE "^# pass [1-9]" "$out/voice-web.log" || rc=1
  {
    echo "== the browser Voice library ($(( $(date +%s) - t )) s)"
    echo "  $(grep -E "^# (pass|fail|skipped) " "$out/voice-web.log" | sed 's/^# //' | paste -sd, | sed 's/,/, /g')"
    grep -E "^ *not ok " "$out/voice-web.log"
  } > "$out/part-voice-web.txt"
  return $rc
}

rc=0
voice_web || rc=1
if [ "$mode" = par ]; then
  run debug & d=$!
  run release & r=$!
  wait $d || rc=1
  wait $r || rc=1
else
  run debug || rc=1
  run release || rc=1
fi
cat "$out/part-voice-web.txt" "$out/part-debug.txt" "$out/part-release.txt" | tee -a "$out/summary.txt"
say "all: $(( $(date +%s) - start )) s, $([ $rc = 0 ] && echo passed || echo FAILED)"
exit $rc
