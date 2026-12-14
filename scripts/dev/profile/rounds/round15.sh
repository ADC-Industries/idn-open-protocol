#!/bin/bash
# Profile round 15 (2026-12-13): what changed since round 14 and round 14's set doesn't
# reach. Run after round14.sh on the same tree, under the heavy-build lock with the host
# otherwise idle:
#   flock /tmp/heavy-build.lock round15.sh [SCENARIO ...]
# Scenarios (default all, in this order):
#   lanes    sound lanes at small blocks (0.5, 1, 2 and 5.33 ms), 32 x 2 channels
#   desk     the desk with every bus's loudness metered and FX returns into the aux buses
#   sync     the switcher with four 1080p60 network inputs, frame synchroniser on and off
#   library  the media library over the link, at the Site Manager and relayed (CPU per GB)
#   link     the Site Manager with LINK_N (default 50) machines sending 25 messages a second
#   soak     round 5's whole 1080p30 service for SOAK_MIN (default 30) minutes
# Results: build-kit/profile/round15/results.txt (and each scenario's own files there).
S=$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd); source "$S/../../common.sh"
set -u
OUT=$K/profile/round15; export OUT; mkdir -p "$OUT"
R=$OUT/results.txt
say() { echo "$*" | tee -a "$R"; }
CAPPED=$ROOT/../build-kit/capped.sh
build() { CAP_CPU=400% "$CAPPED" prof15 16G 4 "$@" >> "$OUT/build.log" 2>&1 \
  || { tail -20 "$OUT/build.log"; exit 1; }; }
E=$ROOT/target/release/examples
H=$(hostname | tr a-z A-Z)
FF=${IDN_FFMPEG_LIB:-$ROOT/../build-kit/linux-ffmpeg/ffmpeg-n8.1.3-9-g29e619e767-linux64-lgpl-shared-8.1/lib}

s_lanes() {
  build build --release -q -p idn-open-protocol --example bench_lanes
  local b
  for b in 24 48 96 256; do
    say "lanes 32x2ch adaptive, $b-sample blocks: $("$E/bench_lanes" 2 20 adaptive 32 $b | tail -1)"
  done
  say "lanes 1x12ch adaptive, 48-sample blocks: $("$E/bench_lanes" 12 20 adaptive 1 48 | tail -1)"
}

s_desk() {
  build build --release -q -p idn-mixer --example desk_bench
  IDN_DESK_BENCH_NEW=1 "$E/desk_bench" 2>&1 | grep -E "loudness|fx.aux|busy \+ send|busy, −20" | tee -a "$R"
}

s_sync() {
  (
    source "$S/../lib.sh"
    export IDN_NODE=off IDN_CLOCK=off LD_LIBRARY_PATH=$FF
    PIDS=()
    local i mode sw
    for i in 1 2 3 4; do
      "$B/idn" send --no-node --no-mdns --port 779$i --size 1920x1080 --fps 60/1 --fourcc SHQ2 \
        --name P15In$i --seconds 200 > "$OUT/sync-in$i.log" 2>&1 & PIDS+=($!)
    done
    "$B/idn-switcher" --format 1080p60 --port 27971 --no-node > "$OUT/sync-sw.log" 2>&1 & PIDS+=($!); sw=$!
    until curl -s http://127.0.0.1:27971/api/v1/state >/dev/null 2>&1; do sleep 0.5; done; sleep 2
    for i in 1 2 3 4; do sw_post http://127.0.0.1:27971/api/v1 add_input "{\"network\": \"127.0.0.1:779$i\"}" >/dev/null; done
    sleep 2
    on_bus http://127.0.0.1:27971/api/v1 program 1; on_bus http://127.0.0.1:27971/api/v1 preview 2
    for mode in true false; do
      sw_post http://127.0.0.1:27971/api/v1 clock "{\"frame_sync\": $mode}" >/dev/null
      measure switcher-4x1080p60-framesync-$mode $sw 8 15 | tee -a "$R"
      curl -s http://127.0.0.1:27971/api/v1/state | python3 -c "import json,sys
s=json.load(sys.stdin); ins=s.get('inputs') or []
print('  frame_ms', s.get('frame_ms'), 'worst', s.get('frame_ms_worst_10s'), 'late', s.get('late_frames'),
      'sync_ms', [i.get('frame_sync_ms') for i in ins if isinstance(i, dict)])" | tee -a "$R"
    done
    for p in "${PIDS[@]}"; do kill $p 2>/dev/null; done; wait 2>/dev/null
  )
}

s_library() {
  build test --release -q -p idn-node --test link --no-run
  IDN_LIBRARY_BENCH_MB=${LIB_MB:-512} CAP_CPU=400% "$CAPPED" prof15 16G 4 test --release -q -p idn-node \
    --test link library_over_the_link_speed -- --ignored --nocapture 2>&1 | grep '^library' | tee -a "$R"
}

s_link() {
  (
    # Round 7's link scenario, LINK_N machines (round 7 had 20).
    local n=${LINK_N:-50} p15=$OUT
    source "$S/round7.sh"
    W=$p15/link OUT=$p15/link/out; export OUT; mkdir -p "$OUT"
    ism_start
    ism_machines "$n"
    local dirs="" i
    for i in $(seq "$n"); do dirs+=" $W/im$i"; done
    measure link-idle-sm-$n $ISM 5 10 | tee -a "$R"
    python3 "$S/../link_load.py" 25 60 $dirs > "$W/load.txt" 2>&1 & PIDS+=($!); local ld=$!
    measure link-load-sm-$n $ISM 10 10 | tee -a "$R"
    measure link-load-machine ${MACHINES[0]} 0 10 | tee -a "$R"
    wait $ld
    say "link-load-$n: $(tail -1 "$W/load.txt")"
    cleanup
  )
}

s_soak() {
  (
    local p15=$OUT
    source "$S/round7.sh"
    W=$p15/soak OUT=$p15/soak/out; export OUT; mkdir -p "$OUT"
    soak "${SOAK_MIN:-30}"
  )
  grep -E "^soak|summary|own " "$OUT/soak/out/results.tsv" 2>/dev/null | tail -20 | tee -a "$R"
}

say "== round 15 ($(git -C "$ROOT" log --oneline -1)) $(date '+%F %T') load: $(cut -d' ' -f1-3 /proc/loadavg)"
build build --release -q -p idn-cli -p idn-switcher -p idn-node -p idn-site-manager -p idn-display \
  -p idn-ffmpeg --bins
build build --release -q -p idn-node --example mqtt_watch
build build --release -q -p idn-open-protocol --features gpu --example gpu_recv
for s in ${@:-lanes desk sync library link soak}; do
  say "-- $s $(date +%T)"
  "s_$s"
done
say "== done $(date '+%F %T')"
