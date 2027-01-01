#!/bin/bash
# Inside the builder (installer/linux/build/build.sh starts it): the Linux release's
# programs, against Debian 12's C library and the bundled FFmpeg (/ffmpeg), into /target.
# The programs look for FFmpeg beside them first ($ORIGIN/../lib).
set -euo pipefail
cd /src
# The programs and crates (one list with scripts/package.sh).
# shellcheck source=../../../scripts/programs.sh
source /src/scripts/programs.sh
export FFMPEG_DIR=/ffmpeg Vulkan_INCLUDE_DIR=/vulkan-include
export CARGO_TARGET_DIR=/target IDN_BUILD="$IDN_BUILD" IDN_BUILD_DATE="$IDN_BUILD_DATE"
# DT_RPATH, not RUNPATH (--disable-new-dtags): RUNPATH serves only a program's own
# libraries, so libavcodec's libswresample was looked for on the system (idn-session,
# which doesn't load it itself, found none on a clean Debian 12).
# $ORIGIN/lib too: the lab's handoff has the programs and lib/ in one folder.
export RUSTFLAGS="-C link-arg=-Wl,-rpath,\$ORIGIN/../lib:\$ORIGIN/lib -C link-arg=-Wl,--disable-new-dtags"
# The sources named as in every build (scripts/remap.sh), not by the container's folders.
RUSTFLAGS+=" --remap-path-prefix=/cargo-home/registry/src=/cargo --remap-path-prefix=/src=/idn"
# As package.sh: the GPU programs in a cargo run of their own (wgpu stays out of the rest).
# Not here: the OBS plugin (it links each system's own OBS and FFmpeg).
# The Site Manager (and the Node that runs one) with the Postgres store (idn-store.md
# §ST.10): a site may keep it in an application's database.
REST=(--workspace "${GPU_EXCLUDES[@]}" "${OBS_EXCLUDES[@]}" "${CARDLESS_EXCLUDES[@]}"
  --features idn-site-manager/postgres)
GPU=("${GPU_ARGS[@]}")
cargo build --locked --release "${REST[@]}"
cargo build --locked --release "${GPU[@]}"
# The ASIO driver and the audio plugin, one run each: without sound card code, which the
# runs above turn on in idn-audio for every program in them.
for crate in "${CARDLESS_CRATES[@]}"; do
  cargo build --locked --release -p "$crate" --lib
done
cards_absent --locked
# The lab's tools (the handoff), with the same packages and features as above, so only
# they are compiled; one that doesn't build is left out, not the build.
cargo build --locked --release "${REST[@]}" --example avsync --example lab_avsync --example stream_log \
  --example beep_offset --example mqtt --example mqtt_watch \
  --example modbus_sim --example hosted_link --example hosted_site --example site_viewer --example handset --example app_data \
  --example sm_library --example desk_bench || echo "lab tools: some left out" >&2
cargo build --locked --release "${GPU[@]}" --example va_gpu_check --example decode_bench \
  --example compose_bench --example gateway_feed || echo "lab tools (GPU): some left out" >&2
cargo build --locked --release -p idn-open-protocol --features gpu --example gpu_recv \
  || echo "lab tools: gpu_recv left out" >&2
# The helper host (the Node, the switcher and the display in one program), in a run of
# its own: the switcher's GPU features stay out of the other runs. With the Node's ODBC,
# as the Node program has it (the SQL module's workers are this program too).
cargo build --locked --release -p idn-cli -p idn-node --features idn-node/odbc \
  --example helper_host \
  || echo "lab tools: helper_host left out" >&2
# A library with whisper as its transcriber, for the lab.
cargo build --locked --release -p idn-captions --example library_lab \
  || echo "lab tools: library_lab left out" >&2
# The Node with the SQL module's ODBC (unixODBC, libodbc2); the helper with remote
# support's real screen capture (FFmpeg, from lib/). Each in a run of its own, so the Node
# doesn't link FFmpeg (as on Windows) and the helper not libodbc.
# For the lab alone, a Node with the library's transcripts (whisper, as library_lab has
# it): the program in the zip is built without them, a host that wants them builds them
# in. Built first and put aside, as the same program's name is built again below.
rm -f /target/release/idn-node-transcripts
{ cargo build --locked --release -p idn-node --features odbc,transcripts --bin idn-node \
  && cp /target/release/idn-node /target/release/idn-node-transcripts; } \
  || echo "lab tools: idn-node-transcripts left out" >&2
cargo build --locked --release -p idn-node --features odbc --bin idn-node
cargo build --locked --release -p idn-node --features capture --bin idn-session
# Neither of the two libraries loads the system's sound card libraries.
for lib in libidn_asio.so libidn_audio_plugins.so; do
  headers="$(objdump -p "/target/release/$lib")"
  if grep -E 'NEEDED +lib(asound|jack)' <<<"$headers" >&2; then
    echo "$lib: linked with sound card libraries" >&2
    exit 1
  fi
done
# What the programs need of the system, by Debian's names (Ubuntu's renamed libraries
# provide them): dpkg-shlibdeps over our programs. Not over FFmpeg's libraries: BtbN's
# need only glibc 2.28, but call a few of its private resolver functions, for which dpkg
# would pin glibc to exactly this version (test.sh checks they load on each system).
mkdir -p /target/work/debian && cd /target/work
printf 'Source: idn\n\nPackage: idn\nArchitecture: amd64\n' > debian/control
printf '%s\n' 'libavcodec 62 idn' 'libavformat 62 idn' 'libavutil 60 idn' \
  'libswscale 9 idn' 'libswresample 6 idn' > debian/shlibs.local
R=/target/release
# idn-release brings libpcsclite1 (its YubiKey over PC/SC).
dpkg-shlibdeps -O -xidn -l/ffmpeg/lib "${PROGRAMS[@]/#/$R/}" \
  $R/libidn_audio_plugins.so $R/libidn_asio.so 2>/target/work/shlibdeps.log \
  | sed 's/^shlibs:Depends=//' > $R/DEPENDS.txt || { cat /target/work/shlibdeps.log; exit 1; }
echo "DEPENDS.txt: $(cat $R/DEPENDS.txt)"
