#!/bin/bash
# Removes the build folder's leftovers: copies of crates from earlier builds that no
# current build uses (each change leaves the old copy behind; target/ grew to 427 GB).
# What is kept is what cargo itself lists: each build below is asked for its artifacts
# (`--message-format=json` lists every unit, rebuilt or fresh), and in each profile's
# deps/, build/ and .fingerprint/ only the files and folders of those units stay. A
# build that is out of date is brought up to date on the way (as the next build would).
#   prune-target.sh            what it would remove, by folder
#   prune-target.sh --delete   removes it
# The builds are package.sh's for Windows (scripts/programs.sh has them for both), the test
# builds (debug and release, the library with `gpu`) and the clippy checks (Linux, Windows).
# Not package.sh's Linux build: a container makes it, in a target folder outside this one.
# What only a `cargo build` by hand made (an example, a program with other features) is a
# leftover here.
# It waits for the heavy-build lock and holds it to the end: a build running beside it
# could lose its files. Each build runs memory-capped, through IDN_CAP (default
# capped.sh): PRUNE_MEM (default 20G), PRUNE_JOBS (default 4).
S=$(cd "$(dirname "$(readlink -f "$0")")" && pwd); source "$S/common.sh"
# package.sh's program and crate lists, and its Windows builds.
# shellcheck source=../programs.sh
source "$S/../programs.sh"
# shellcheck source=../remap.sh
IMPL=$ROOT; source "$S/../remap.sh"
# shellcheck source=../lock.sh
source "$S/../lock.sh"
set -u
heavy_lock prune-target
# Its capped builds stop when this script is gone (capped.sh).
export IDN_CAP_OWNER="${IDN_CAP_OWNER:+$IDN_CAP_OWNER }$$"
CAP=${IDN_CAP:-$S/capped.sh}
delete=${1:-}
W=$(workdir prune)
keep=$W/keep.txt
: > "$keep"
cd "$ROOT"
# package.sh's stamps on its Windows programs: the builds below may make those anew.
rm -f target/x86_64-pc-windows-gnu/release/package-stamp \
  target/win-ffmpeg8/x86_64-pc-windows-gnu/release/package-stamp
KW=$K/windows
F8=$KW/$WINDOWS_FFMPEG8
export Vulkan_INCLUDE_DIR=$K/vulkan-include
[ -z "${PCSC_LIB_DIR:-}" ] && [ -d "$K/pcsc" ] && export PCSC_LIB_DIR="$K/pcsc"
WIN=(--release --target x86_64-pc-windows-gnu)
# One build's artifacts into the keep list: every hash in its artifacts' paths and out
# dirs. The builds' settings (NAME=VALUE), `cargo` and its arguments follow; `through`: what
# runs it, if anything.
failed=0 through=()
units() {
  echo "listing: $*" >&2
  local vars=()
  while [ "$1" != cargo ]; do vars+=("$1"); shift; done
  shift
  # (capped.sh's own lines in the output are no JSON: passed over below.)
  "${through[@]}" env "${vars[@]}" "$CAP" prune "${PRUNE_MEM:-20G}" "${PRUNE_JOBS:-4}" "$@" --message-format=json 2>/dev/null > "$W/units.json" || { echo "  that build failed: nothing is removed" >&2; failed=1; }
  python3 -c '
import json, os, re, sys
# A program or example is listed as its copy beside deps/ (target/release/idn), with no
# hash: its hash is that of the hard-linked original, in deps/ (programs) or beside it
# (examples); without it the next build would link every program again.
inodes = {}
def linked(path):
    try:
        st = os.stat(path)
    except OSError:
        return []
    d = os.path.dirname(path)
    found = []
    for c in (os.path.join(d, "deps"), d):
        if c not in inodes:
            m = {}
            try:
                for e in os.scandir(c):
                    if e.is_file(follow_symlinks=False):
                        m.setdefault((e.stat().st_dev, e.stat().st_ino), []).append(e.name)
            except OSError:
                pass
            inodes[c] = m
        found += inodes[c].get((st.st_dev, st.st_ino), [])
    return found
for line in sys.stdin:
    if not line.startswith("{"):
        continue
    m = json.loads(line)
    paths = m.get("filenames") or []
    if m.get("executable"):
        paths.append(m["executable"])
    if m.get("out_dir"):
        paths.append(m["out_dir"])
    for p in paths:
        hs = re.findall(r"-([0-9a-f]{16})(?=[./]|$)", p)
        if not hs:
            hs = [h for n in linked(p) for h in re.findall(r"-([0-9a-f]{16})(?=[./]|$)", n)]
        for h in hs:
            print(h)
' < "$W/units.json" >> "$keep"
}
units cargo test --release --workspace --no-run
units cargo test --release --features gpu -p idn-open-protocol --no-run
units cargo test --workspace --no-run
units cargo clippy --release --workspace --all-targets
# One of package.sh's Windows builds (its NAME there not needed), with the paths replaced as
# package.sh has them: other flags would be other units.
windows_unit() { # NAME [VAR=VALUE…] cargo ARG…
  shift
  through=(remapped x86_64-pc-windows-gnu)
  units "$@"
  through=()
}
windows_builds windows_unit "$KW"
# (Without the Node binding, whose build for Windows wants Node's own library, and the
# Android library, which is not for Windows.)
units CARGO_TARGET_DIR=target/win-ffmpeg8 FFMPEG_DIR=$F8 IDN_OBS_INCLUDE=$KW/include IDN_OBS_LIB=$KW/dll \
  cargo clippy "${WIN[@]}" --workspace --exclude idn-site-manager-napi --exclude idn-android --all-targets
sort -u -o "$keep" "$keep"
# A build that failed lists only part of what it uses: then nothing is removed.
[ "$failed" = 0 ] || delete=
echo "units kept: $(wc -l < "$keep")" >&2
# The leftovers: entries of deps/, build/ and .fingerprint/ named with a hash not kept.
python3 - "$keep" "$delete" <<'EOF'
import os, re, shutil, sys
keep = set(open(sys.argv[1]).read().split())
delete = sys.argv[2] == "--delete"
profiles = []
for root, dirs, _ in os.walk("target"):
    if os.path.basename(root) in ("debug", "release", "dist") and os.path.isdir(os.path.join(root, "deps")):
        profiles.append(root)
        dirs[:] = []
total = 0
for p in sorted(profiles):
    size = 0
    for sub in ("deps", "build", ".fingerprint"):
        d = os.path.join(p, sub)
        if not os.path.isdir(d):
            continue
        for name in os.listdir(d):
            m = re.search(r"-([0-9a-f]{16})(?:\.|$)", name)
            if not m or m.group(1) in keep:
                continue
            path = os.path.join(d, name)
            if os.path.isdir(path) and not os.path.islink(path):
                n = sum(os.path.getsize(os.path.join(a, f)) for a, _, fs in os.walk(path) for f in fs
                        if not os.path.islink(os.path.join(a, f)))
                if delete:
                    shutil.rmtree(path)
            else:
                n = os.lstat(path).st_size
                if delete:
                    os.remove(path)
            size += n
    total += size
    print(f"{p}: {size / 1e9:.1f} GB {'removed' if delete else 'to remove'}")
print(f"all: {total / 1e9:.1f} GB {'removed' if delete else 'to remove (--delete removes it)'}")
EOF
