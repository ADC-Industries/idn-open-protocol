# idn-site-manager

The IDN Site Manager: the site's central service. One per site. It holds the site CA and
the machines' trust, the machines' records, health and pushed settings, routing and
presets, IDN Voice, the MQTT broker, monitoring and the site's log, backups, users and
the audit, remote support, and updates (delivering the carrying application's signed
release). It has no pages: its state and settings are on its API, and the application
that carries it shows them. The one page it serves is the embeddable screen viewer.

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
`IDN_PUBLIC_URLS`, `IDN_API_KEY`, `IDN_TRUST_PROXY`, `IDN_MQTT`, `IDN_VOICE`, `IDN_STORE`
(`postgres://…` with the `postgres` feature), `IDN_SIDECAR`, `IDN_TENANTS` and
`IDN_SITE_MANAGER_ARGS` for the LAN side (e.g. `--no-announce` off the site's network).
installer/linux/idn-site-manager.env is a commented sample of the common ones.

**A Postgres store holds the site's keys** (its CA key, the API key, the users, the backup
passphrase). On the same machine (a Unix socket or `localhost`) nothing more is needed. A
database reached over the network needs `sslmode=verify-full` in `IDN_STORE` (with
`IDN_STORE_CA` or `sslrootcert` for your own authority): with libpq's default (`prefer`)
or `require`, anyone on the path could read them. The Site Manager logs a warning at its
start when it connects that way (idn-store.md §ST.2).

`GET /healthz` answers for Docker, Komodo and Kubernetes. `idn-site-manager healthcheck`
does the same check for a container that has no curl.

## Ports

| Port | What |
|---|---|
| TCP 5959 | the Discovery Server and the site's trust connections |
| TCP 29202 | the HTTPS API for the LAN (`/api/v1/…`) |
| TCP 29203, UDP 29203 | Voice over HTTPS, and Voice over IDN's link |
| UDP 29206 | the machines' link over QUIC (`IDN_QUIC`) |
| UDP 29207 | Voice's WebRTC |
| TCP 8080 | HTTP (`IDN_HTTP`): the API (`/api/…`), the link's WebSocket `/idn/link`, `/mqtt`, the screen viewer, `/voice` |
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
`scripts/package.sh --sidecar TAG` saves its archive and digest with the release.

As a service on Linux: installer/linux/idn-site-manager.service and .env
(docs/LINUX-COMPONENTS.md section 8). On Windows: docs/WINDOWS-COMPONENTS.md.

## Licence

MIT OR Apache-2.0.
