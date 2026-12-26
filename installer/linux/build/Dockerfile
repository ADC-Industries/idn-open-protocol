# The Linux release's builder (installer/linux/build/build.sh): Debian 12, the oldest
# system the programs are for, so they need no newer C library than it has (glibc 2.36:
# Debian 12, Ubuntu 24.04 and 26.04 all run them). The repository, the cargo cache, FFmpeg
# and the Vulkan headers are mounted at build time; nothing of them is in the image.
# unixodbc-dev: the Node's SQL module (`odbc` feature); libpcsclite-dev: idn-release.
FROM debian:12
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      build-essential pkg-config clang libclang-dev cmake curl ca-certificates xz-utils git \
      libasound2-dev libxkbcommon-dev libwayland-dev libudev-dev glslc patchelf dpkg-dev \
      unixodbc-dev libpcsclite-dev \
    && rm -rf /var/lib/apt/lists/*
ARG RUST=1.99.1
ENV RUSTUP_HOME=/opt/rustup PATH=/opt/cargo/bin:$PATH
# (scripts/ is the build's context: installer/linux/build/build.sh.)
COPY install-rust.sh /tmp/install-rust.sh
RUN CARGO_HOME=/opt/cargo sh /tmp/install-rust.sh $RUST
