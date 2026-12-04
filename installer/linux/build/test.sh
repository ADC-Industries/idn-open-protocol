#!/bin/bash
# The Linux release zip on Debian 12, Ubuntu 24.04 and Ubuntu 26.04 (containers, without
# systemd running: the Node isn't started there): its DEPENDS.txt installed with apt, the
# zip unpacked, every program and plug-in's libraries found and every symbol bound
# (FFmpeg's included), each program started far enough to show its version or help.
#   installer/linux/build/test.sh idn-linux-x64-VER-TAG.zip
set -euo pipefail
ZIP="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
DOCKER=$(command -v docker || command -v podman)
for img in debian:12 ubuntu:24.04 ubuntu:26.04; do
  echo "== $img"
  "$DOCKER" run --rm -v "$ZIP:/release.zip:ro" "$img" sh -ec '
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -qq >/dev/null
    apt-get install -y -qq unzip >/dev/null
    mkdir -p /opt/idn && cd /opt/idn && unzip -q /release.zip && cd */
    deps=$(sed "s/([^)]*)//g; s/|[^,]*//g; s/,/ /g" DEPENDS.txt)
    # Ubuntu 24.04 on: a library renamed for 64-bit time (libasound2 -> libasound2t64) is
    # only a virtual package under its old name, which apt-get install refuses.
    deps=$(for p in $deps; do
      if apt-cache policy "$p" | grep -q "Candidate: [^(]"; then echo "$p";
      elif apt-cache policy "${p}t64" | grep -q "Candidate: [^(]"; then echo "${p}t64";
      else echo "$p"; fi
    done)
    apt-get install -y -qq $deps >/dev/null 2>&1 || { apt-get install -y $deps; exit 1; }
    missing=$(for f in bin/* plugins/cwASIO/*.so plugins/clap/IDN.clap; do ldd $f | grep "not found" | sed "s|^|$f: |"; done)
    [ -z "$missing" ] || { echo "$missing"; exit 1; }
    # Every symbol bound at the start, not when first used.
    export LD_BIND_NOW=1 PATH=$PWD/bin:$PATH
    idn --version | head -1; idn-node --version | head -1; idn-site-manager --version
    idn-switcher --version 2>&1 | head -1; idn-codec --version 2>&1 | head -1
    # Screen and webcam capture: the bundled libavdevice loads (and its libavfilter).
    idn-codec capture devices >/dev/null
    idn-aoip --help | head -1
    echo ok
  '
done
