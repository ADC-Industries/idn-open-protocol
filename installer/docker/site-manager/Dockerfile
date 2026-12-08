# IDN Site Manager (spec/extensions/idn-site-manager.md §SM.2.1) as a container, built from
# the sources: the site authority, its discovery server and LAN API, and the link
# (machines from outside over QUIC and the WebSocket, the application's API, the MQTT
# broker). From the repository's root:
#   docker build -f installer/docker/site-manager/Dockerfile -t idn-site-manager .
FROM debian:12 AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl build-essential pkg-config \
 && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.99.1
WORKDIR /src
COPY . .
ARG IDN_BUILD=docker
# On a small machine: --build-arg CARGO_BUILD_JOBS=2
ARG CARGO_BUILD_JOBS
RUN --mount=type=cache,target=/opt/cargo/registry --mount=type=cache,target=/src/target \
    IDN_BUILD="$IDN_BUILD" IDN_BUILD_DATE="$(date '+%Y-%m-%d %H:%M')" \
    cargo build --locked --release ${CARGO_BUILD_JOBS:+--jobs $CARGO_BUILD_JOBS} \
      -p idn-site-manager --features postgres --bin idn-site-manager \
 && cp target/release/idn-site-manager /usr/local/bin/

FROM debian:12-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --system --uid 10001 --home-dir /data idn \
 && mkdir -p /data && chown idn /data && chmod 700 /data
COPY --from=build /usr/local/bin/idn-site-manager /usr/local/bin/idn-site-manager
USER idn
ENV IDN_DATA=/data IDN_HTTP=0.0.0.0:8080 IDN_QUIC=[::]:29206
VOLUME ["/data"]
# The LAN API (HTTPS), the discovery server, Voice over HTTPS (29203), the site's door
# (29206/udp: the machines' QUIC link, Voice's link for handsets, site media), HTTP (the
# link API, the WebSocket link at /idn/link, /mqtt, the screen viewer: what a tunnel
# points at), MQTT when the broker is on.
EXPOSE 29202/tcp 5959/tcp 29203/tcp 29206/udp 8080/tcp 1883/tcp
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD ["/usr/local/bin/idn-site-manager", "healthcheck"]
STOPSIGNAL SIGTERM
# IDN_SITE_PASSWORD: the LAN API's site password (at least 8 characters), set at each start.
ENTRYPOINT ["/usr/local/bin/idn-site-manager", "--trust-dir", "/data"]
