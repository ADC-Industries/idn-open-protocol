# idn-site-manager

The IDN Site Manager: the site's central service. One per site. It holds the site CA and
the machines' trust, the machines' records, health and pushed settings, routing and
presets, IDN Voice, the MQTT broker, monitoring and the site's log, backups, users and
the audit, remote support, and updates (delivering the carrying application's signed
release). It has no pages: its state and settings are on its API, and the application
that carries it shows them, a machine's screen too (its pictures and input over a
WebSocket, spec §SM.10.8).

Spec: spec/extensions/idn-site-manager.md (ways to run it §SM.2, ports §SM.2.5, the API
§SM.11); idn-link.md (machines from outside the LAN); idn-site-manager-sidecar.md,
idn-site-manager-tenants.md, idn-site-manager-napi.md; idn-store.md §ST.10 (Postgres).

## Ways to run it

- **On its own:** the program `idn-site-manager`, configured by environment variables,
  as a service or in a container. It needs no FFmpeg and no sound libraries.
- **Run by a Node:** the Node's `sitemanager.on` setting (`idn node set
  sitemanager-on=true`). Its folder is `site-manager` in the Node's state, or
  `%ProgramData%\IDN Site Manager` on Windows.
- **Embedded:** the library's `idn_site_manager::host` runs it inside another program's
  process.
- **As a sidecar** (`IDN_SIDECAR=on`): one tenant's Site Manager beside an application.
  The inbox goes to the application's event stream instead of MQTT.
- **As tenants** (`IDN_TENANTS`): several sites in one process, each request routed by
  its host name.
- **Inside Node.js:** the napi binding `@adc-industries/idn-site-manager`
  (scripts/build-napi.sh).

## Settings

Environment variables include `IDN_DATA` (the state folder), `IDN_HTTP`, `IDN_QUIC`,
`IDN_PUBLIC_URLS`, `IDN_API_KEY`, `IDN_TRUST_PROXY`, `IDN_MQTT`, `IDN_VOICE`
(`elsewhere`: in the program `idn-voice-server` beside it, core/idn-voice-server/README.md),
`IDN_MESSAGING` (text messages in IDN Voice: as `IDN_VOICE` unless set), `IDN_STORE`
(`postgres://…` with the `postgres` feature), `IDN_SIDECAR`, `IDN_TENANTS` and
`IDN_SITE_MANAGER_ARGS` for the LAN side (e.g. `--no-announce` off the site's network).
Files and streams over the link: `IDN_FILE_MAX_GB` (one file, default 16),
`IDN_FILES_MAX_GB` (all held, 100), `IDN_FILES_MACHINE_SHARE` (percent of it one machine's
files and offers may hold, 50), `IDN_FILE_FETCHES` (4 per link each way),
`IDN_FILE_RATE` (bytes/s per link each way, at least 65536, or `off`),
`IDN_LINK_STREAMS` (64 per link), `IDN_STREAM_IDLE_S` (1800, at least 10) and
`IDN_LINK_SERVICES` (idn-link.md §L.9.2, §L.9.3). `IDN_PUBLIC_URLS` holds at most 16
addresses (the tunnel's counts as one); tokens carry the first 8.
One machine's limits: `IDN_REQUESTS_PER_MACHINE` (requests waiting for an answer, 16),
`IDN_VALUES_PER_MACHINE` (retained values, 10000) and `IDN_SEEN_PER_MACHINE` (ids of its items
kept for a day to tell a repeat by, 1000000). The HTTP port's connections:
`IDN_HTTP_CONNECTIONS` (1024) and `IDN_HTTP_PER_ADDRESS` (256).
installer/linux/idn-site-manager.env is a commented sample of the common ones.

**A Postgres store holds the site's keys** (its CA key, the API key, the users, the backup
passphrase). On the same machine (a Unix socket or `localhost`) nothing more is needed. A
database reached over the network needs `sslmode=verify-full` in `IDN_STORE` (with
`IDN_STORE_CA` or `sslrootcert` for your own authority): with libpq's default (`prefer`)
or `require`, anyone on the path could read them. The Site Manager logs a warning at its
start when it connects that way (idn-store.md §ST.2).

`GET /healthz` answers for Docker, Komodo and Kubernetes. `idn-site-manager healthcheck`
does the same check for a container that has no curl.

## Reaching it from off site

A machine joined on site (a laptop) keeps working elsewhere when the addresses in
`IDN_PUBLIC_URLS` can be reached from the internet. Machines get the current list at
every link connection and keep it, so a list changed here reaches every machine the
next time it connects (idn-link.md §L.4.5).

- **Use a DNS name, not an IP:** `IDN_PUBLIC_URLS=idn://idn.example.org:29206,wss://idn.example.org/idn/link`.
  When the site's public IP changes, only the name has to follow it.
- **Keep the name current**, one of:
  - the router's own DDNS client (most routers have one);
  - `ddclient` (or any DDNS client) on this host;
  - the built-in updater: `IDN_DDNS=dyndns2|cloudflare|duckdns`, `IDN_DDNS_HOST`
    (the names), `IDN_DDNS_TOKEN` (password or API token, a secret), and for dyndns2
    `IDN_DDNS_SERVER` (e.g. `members.dyndns.org`, `dynupdate.no-ip.com`) and
    `IDN_DDNS_USER`. It uses the public IPv4 address a STUN server sees, updates only
    when that address changes (or the name's DNS answer stays wrong), and shows its state
    in `GET /api/site` (`ddns`). Cloudflare's token needs Zone → DNS → Edit on the zone.
    `IDN_DDNS_IPV6=on` keeps the names' IPv6 (`AAAA`) too. `IDN_DDNS_CHECK_S` (default
    300, 60–86400) is how often it looks. Don't point it at a name a Cloudflare tunnel
    uses: that name is a CNAME, and the updater stops rather than change it.
- **Let the traffic in:** forward UDP 29206 (QUIC) on the router, or turn on
  `IDN_PORTMAP` to have the router asked; put the WebSocket (TCP 8080) behind a TLS proxy
  for `wss://`.
- **Behind carrier-grade NAT** (the router's WAN address is `100.64.x.x`, or doesn't match
  what websites see) nothing from outside reaches the site, and DDNS can't help: use a
  tunnel (Cloudflare Tunnel to `http://localhost:8080`, or a VPN) and put the tunnel's
  name in `IDN_PUBLIC_URLS` as `wss://…/idn/link`. The link starts on the WebSocket and
  moves to QUIC by hole punching where the networks allow it.
- **Or let the Site Manager run the tunnel** (install `cloudflared` first; it isn't
  bundled):
  - `IDN_TUNNEL=token`, `IDN_TUNNEL_TOKEN=<the tunnel's token from Cloudflare's
    dashboard>`, `IDN_TUNNEL_HOST=<the public name you gave it>` (pointing at
    `http://localhost:8080` in the dashboard): it runs `cloudflared`, starts it again if
    it ends, and gives machines `wss://<name>/idn/link`.
  - `IDN_TUNNEL=quick`: a throwaway `*.trycloudflare.com` name, no account needed, for
    trying it. The name changes whenever `cloudflared` starts again; machines linked
    through the old name lose the link and can't learn the new one, so set
    `IDN_PUBLIC_URLS` as well (a LAN or forwarded address) for anything but a test.
  - `IDN_CLOUDFLARED` if the program isn't found by itself: it is looked for on the
    `PATH`, and on Windows also at `cloudflared\cloudflared.exe` under
    `%ProgramFiles(x86)%` and `%ProgramFiles%` (where its installer puts it), again
    every minute until it is there. A program that hosts the Site Manager can say where
    it is instead (`link::server::Config::off_site.cloudflared`), also for a tunnel set through
    the API. Its state: `GET /api/site`
    (`tunnel`).

## Ports

| Port | What |
|---|---|
| TCP 5959 | the Discovery Server and the site's trust connections |
| TCP 29202 | the HTTPS API for the LAN (`/api/v1/…`) |
| TCP 29203 | Voice over HTTPS (the API's port + 1; `IDN_VOICE_HTTPS`) |
| TCP 29205, this machine only | Voice for programs here, when `idn-voice-server` runs it (`IDN_VOICE_LOCAL_PORT`) |
| UDP 29206 | the site's door (`IDN_QUIC`): the machines' link and Voice, over QUIC |
| TCP 8080 | HTTP (`IDN_HTTP`): the API (`/api/…`), the link's WebSocket `/idn/link`, `/mqtt`, `/voice` |
| TCP 1883 / 8883 | the MQTT broker, plain / TLS |

## Building

```sh
cargo build --release -p idn-site-manager                      # the program
cargo build --release -p idn-site-manager --features postgres  # with the Postgres store
```

Containers (built from the sources, at impl/):

```sh
docker build -f installer/docker/site-manager/Dockerfile -t idn-site-manager .
docker build -f installer/docker/site-manager-sidecar/Dockerfile -t idn-site-manager-sidecar .
```

The full image runs with the host's network (mDNS on the site's LAN), with `/data` as its
volume. The sidecar image is static, `FROM scratch`, with `IDN_SIDECAR=on`.
Neither image is a release asset: build the one you carry from its Dockerfile.

As a service on Linux: installer/linux/idn-site-manager.service and .env
(docs/LINUX-COMPONENTS.md section 8). On Windows: docs/WINDOWS-COMPONENTS.md.

## Licence

MIT OR Apache-2.0.
