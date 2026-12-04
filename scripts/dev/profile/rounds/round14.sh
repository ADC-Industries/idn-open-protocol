#!/bin/bash
# Profile round 14 (2026-12-02): after items 1–14, two bug runs and the refactor into
# common code (one HTTP error format, Sessions, Version, the QUIC close ordering). Round
# 10's set, to compare like with like: lanes fixed and adaptive, the switcher's compositor
# SDR and HDR, the HDR CPU paths, the desk, one 1080p30 output's CPU, four outputs with
# receivers under load. Builds are capped (build-kit/capped.sh, CAP_CPU 200%); run it
# under the heavy-build lock with the host otherwise idle, once per tree:
#   flock /tmp/heavy-build.lock round14.sh LABEL [TREE] [TARGET_DIR]
# e.g. LABEL=beta29 TREE=a worktree at v0.3.9-Beta29, TARGET_DIR=its own target folder.
set -u
S=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)
IMPL=$(cd "$S/../../../.." && pwd)
LABEL=${1:?label}
TREE=${2:-$IMPL}
T=${3:-$TREE/target}; mkdir -p "$T"
export CARGO_TARGET_DIR=$(cd "$T" && pwd)
CAPPED=$IMPL/../build-kit/capped.sh
OUT=$IMPL/../build-kit/profile/round14
mkdir -p "$OUT"
cd "$TREE" || exit 1
R=$OUT/$LABEL.txt
: > "$R"
say() { echo "$*" | tee -a "$R"; }
build() { CAP_CPU=200% "$CAPPED" "prof14-$LABEL" 16G 2 build --release -q "$@" > "$OUT/$LABEL.build.log" 2>&1 \
  || { tail -20 "$OUT/$LABEL.build.log"; exit 1; }; }
build -p idn-open-protocol --example bench_lanes --example bench_output --example bench_load
build -p idn-switcher --features gpu --example compose_bench
build -p idn-mixer --example desk_bench
build -p idn-cli   # bench_output runs the `idn` program
CAP_CPU=200% "$CAPPED" "prof14-$LABEL" 16G 2 test --release -q -p idn-ffmpeg --lib --no-run \
  > "$OUT/$LABEL.build.log" 2>&1 || { tail -20 "$OUT/$LABEL.build.log"; exit 1; }
E=$CARGO_TARGET_DIR/release/examples
say "== $LABEL ($(git -C "$TREE" log --oneline -1)) $(date '+%F %T') load: $(cut -d' ' -f1-3 /proc/loadavg)"
for mode in fixed adaptive; do
  say "lanes 1x12ch $mode: $("$E/bench_lanes" 12 20 $mode 1 | tail -1)"
  say "lanes 32x2ch $mode: $("$E/bench_lanes" 2 20 $mode 32 | tail -1)"
done
"$E/compose_bench" 2>&1 | grep -E "GPU|hdr" | tee -a "$R"
for t in scale_p216_speed untransform_speed; do
  cargo test --release -q -p idn-ffmpeg --lib "$t" -- --ignored --nocapture 2>&1 \
    | grep -E "ms" | tee -a "$R"
done
"$E/desk_bench" 2>&1 | tail -8 | tee -a "$R"
say "output 1080p30 (quic):"
TRANSPORT=quic "$E/bench_output" 15 2>&1 | tail -3 | tee -a "$R"
say "4 outputs + receivers, 2 hog threads (quic):"
TRANSPORT=quic "$E/bench_load" 4 15 2 2>&1 | tail -6 | tee -a "$R"
