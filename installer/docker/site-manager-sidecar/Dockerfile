# IDN Site Manager as an application's own endpoint, one tenant per container (a sidecar:
# spec/extensions/idn-site-manager-sidecar.md, IDN_SIDECAR): a static musl build in an
# image with nothing else in it. From the repository's root:
#   docker build -f installer/docker/site-manager-sidecar/Dockerfile -t idn-site-manager-sidecar .
# arm64: add --platform linux/arm64 (the build stage is Alpine's, native on each).
#
# The build stage is Alpine, so Rust's host target there is musl
# (x86_64-unknown-linux-musl / aarch64-unknown-linux-musl), static by default; ring's C
# parts need only build-base, libopus (Voice decodes its recordings: waveforms, exports)
# CMake too. No other C library is linked (no OpenSSL, no FFmpeg, no ODBC: those are the
# Node's).
FROM alpine:3.22 AS build
RUN apk add --no-cache build-base cmake curl ca-certificates
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.99.1
WORKDIR /src
COPY . .
ARG IDN_BUILD=docker
# On a small machine: --build-arg CARGO_BUILD_JOBS=2
ARG CARGO_BUILD_JOBS
# The Site Manager with its Postgres store (IDN_STORE), and the fake machine for an
# application's tests (§SC.9), in two cargo runs (the fake machine is the Node's crate).
RUN --mount=type=cache,target=/opt/cargo/registry --mount=type=cache,target=/src/target \
    IDN_BUILD="$IDN_BUILD" IDN_BUILD_DATE="$(date '+%Y-%m-%d %H:%M')" \
    cargo build --locked --release ${CARGO_BUILD_JOBS:+--jobs $CARGO_BUILD_JOBS} \
      -p idn-site-manager --features postgres --bin idn-site-manager \
 && IDN_BUILD="$IDN_BUILD" IDN_BUILD_DATE="$(date '+%Y-%m-%d %H:%M')" \
    cargo build --locked --release ${CARGO_BUILD_JOBS:+--jobs $CARGO_BUILD_JOBS} \
      -p idn-node --bin idn-fake-machine \
 && cp target/release/idn-site-manager target/release/idn-fake-machine /usr/local/bin/ \
 && for b in idn-site-manager idn-fake-machine; do \
      if readelf -d /usr/local/bin/$b | grep -q NEEDED; then echo "$b isn't static" >&2; exit 1; fi; \
    done \
 && mkdir -p /out/data /out/snapshots /out/tmp && chmod 700 /out/data /out/snapshots \
 && chmod 1777 /out/tmp

# Nothing but the programs: no shell, no package manager.
FROM scratch
COPY --from=build /usr/local/bin/idn-site-manager /idn-site-manager
# The fake machine for an application's tests (§SC.9); not started here.
COPY --from=build /usr/local/bin/idn-fake-machine /idn-fake-machine
COPY --from=build --chown=10001:10001 /out/data /data
# Where snapshots go (IDN_SNAPSHOT_DIR in the compose example): the program's user's, so
# an empty named volume mounted here starts as this folder (owner and mode) and the
# snapshots can be written. (The backup worker that reads them runs as uid 10001 too:
# a snapshot keeps the CA's keys readable by their owner alone.)
COPY --from=build --chown=10001:10001 /out/snapshots /snapshots
COPY --from=build /out/tmp /tmp
# Not root; nothing written but /data (the state volume), /snapshots (when asked) and
# /tmp (a tmpfs in the compose example), so the root filesystem can be read-only.
USER 10001:10001
ENV IDN_DATA=/data IDN_HTTP=0.0.0.0:8080 IDN_QUIC=[::]:29206 IDN_SIDECAR=on
VOLUME ["/data"]
# HTTP: /idn/link (what the tunnel's route points at), the API and its event stream
# (the application's, on the private network), /healthz. UDP: the link's QUIC upgrade.
EXPOSE 8080/tcp 29206/udp
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD ["/idn-site-manager", "healthcheck"]
# Stops within 10 s of SIGTERM (§SC.7).
STOPSIGNAL SIGTERM
ENTRYPOINT ["/idn-site-manager"]
