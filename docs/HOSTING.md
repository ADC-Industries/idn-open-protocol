# Hosting IDN in your own program

This page is for a program that runs parts of IDN inside its own process: the Site
Manager, the mixing desk, or the IDN Node (and, on its own, a TV over HDMI-CEC). It covers how each starts and stops, what its
handle offers, backups, remote access, and which calls block.

| Part | Crate | Entry point |
|---|---|---|
| Site Manager | `idn-site-manager` | `idn_site_manager::host::start(Config, say) -> io::Result<Handle>` |
| Mixing desk | `idn-mixer` | `idn_mixer::Console::start(ConsoleConfig) -> io::Result<Console>` |
| IDN Node | `idn-node` | `idn_node::host::start(Config) -> io::Result<Handle>` |
| A TV over HDMI-CEC | `idn-cec` | `idn_cec::Tv::open(Which) -> Result<Tv, String>` |

The HTTP APIs, the push channels and every command body are in
[MEDIA-API.md](MEDIA-API.md). The protocol library itself (outputs, inputs, discovery) is
in [INTEGRATION.md](INTEGRATION.md). The examples below are short sketches, not complete
programs. Runnable ones are `media/idn-mixer/examples/desk_integration.rs` and
`media/idn-node/examples/hosted_link.rs`.

## 1. Hosting the Site Manager

`idn_site_manager::host` runs the site authority, the discovery server, the Site
Manager's HTTPS API, the mDNS announcement, the site's events and, if you ask for it, the
link component, all in your process.

```rust
pub fn start(cfg: Config, say: impl Fn(String) + Send + Sync + 'static) -> io::Result<Handle>
```

`say` gets the lines the program would print: what it did, and the authority's events
(join requests, approvals, refusals).

### `Config`

`Config` has no `Default`: give every field.

| Field | Type | What it does |
|---|---|---|
| `dir` | `PathBuf` | The Site Manager's folder: the site's keys, users, templates, audit, saved routes. |
| `passphrase` | `Option<String>` | The keys' passphrase, when they are kept encrypted. |
| `discovery_port` | `u16` | The discovery server's port (`idn_open_protocol::discovery::ds::DEFAULT_PORT`, 5959). `Handle::discovery_port()` says the port bound. |
| `api_port` | `Option<u16>` | The HTTPS API (`idn_site_manager::PANEL_PORT`, 29202). `None`: no API. `Some(0)`: a free port. No other port is ever tried. |
| `announce` | `bool` | Announce the site on mDNS. |
| `open_new_site` | `Option<Duration>` | A site with no machines yet opens its window for machines this long at the start. |
| `password` | `Option<String>` | The site password, set at the start. One that is refused (too short) is logged; the site keeps its own. |
| `restored` | `bool` | A backup was put in the folder just before. This machine's certificate is made from the restored keys for its Node. |
| `host` | `Option<(String, String)>` | This machine for that certificate: its device key's SPKI (hex) and its name. `None`: read from `IDN_SITE_HOST_SPKI` / `IDN_SITE_HOST_NAME`. |
| `voice` | `bool` | IDN Voice (§SM.12): its HTTPS on `IDN_VOICE_HTTPS` (default port 29203; `off`: none), and at `/voice` on the link's HTTP port when the link runs. |
| `link` | `Option<LinkComponent>` | The link component (§SM.2.5): machines from outside, and the `/api/…` API on HTTP. `None`: none. |

`LinkComponent` has three fields:

- `http: SocketAddr`: the HTTP address (`/healthz`, `/idn/link`, `/api/…`, `/mqtt`,
  `/voice`). This is what a tunnel points at. The program's default is `0.0.0.0:8080`.
- `api_key: String`: the application's key for `/api/…` (`Authorization: Bearer …`).
  `idn_site_manager::link::api_key(dir, log_name)` gives `IDN_API_KEY`, or else the key
  kept in `<dir>/api.key` (made the first time; that line in the log after `log_name`,
  the link server's `Config::log_name`, when there is one).
- `server: idn_site_manager::link::server::Config`: the settings of the link part, in
  groups (each has its own `Default`, so `Config { door, ..Default::default() }` is a
  whole one):
  - `door: Door`: the UDP port for QUIC links (`Door::Own(addr)`; `Door::Shared(door)`:
    one several Site Managers in the process share, see below; `Door::None`: WebSocket
    only);
  - `listen: Listen`: `public_urls` (the addresses tokens give machines), `mqtt` (the
    broker's TCP port), `mqtt_commands`, `http`, `discovery`;
  - `off_site: OffSite`: how machines off the site reach the door: `quic_public`,
    `stun`, `portmap`, `portmap_gateway`, `ddns`, `tunnel`, `cloudflared`;
  - `link: LinkLimits`: `timings`, `per_address`, `ipv6_block`, `sample`, `test_mb`,
    `test_time`, `test_busy_kbps`, `services`, `stream_max`, `stream_idle`;
  - `inbox: InboxLimits`: `max_items`, `max_mb`, `dead_max_per_machine`,
    `dead_max_age`, `downlink_retry`, `downlink_tries`, `tokens_kept`, `voice_notices`
    (Voice's live notices held for the event stream's reader);
  - `files: FileLimits`: `max_gb`, `store_max_gb`, `rate`, `fetches`, and the file
    index's `index_still`, `index_rewalk`, `index_names`, `index_changed`,
    `index_watch`;
  - `store: StoreAt`: `at` and `schema`, where the store is kept when the program names
    it;
  - `voice_recordings: VoiceRecordings`: where Voice's recordings are kept (below);
  - `data_dir`, `log_name`, `endpoint` (an application's own endpoint) and
    `snapshot_dirs`.

  Its `data_dir` is always the Site Manager's, whatever you put there, and the site's
  store, authority and users are shared with it. `Default` gives no listeners and the
  default timings. `link_from_env()` fills it from `IDN_QUIC_PUBLIC` (public
  `host:port` addresses, comma separated), `IDN_STUN`, `IDN_PORTMAP`, the tunnel's
  `IDN_TUNNEL…` and the rest (its doc comment lists them). Every range is checked each
  time the Site Manager starts, whoever set the value (the environment, a host, a tenants
  file); a value out of range is refused with a text naming the field
  (`inbox.max_items: 0: items, 1 to …`).

**Voice in the health.** `GET /api/health` has `voice` (null while Voice isn't running),
whatever the recordings' store: `store` (`waiting`: messages, recordings' entries and SOS
records not written yet; `failing_since_ms`: since when writing fails, null while it works;
`lost`: entries and SOS records lost since the start), `settings_unread` (true while the
site's Voice settings can't be read: Voice runs on the defaults and removes no recording by
itself), `set_aside` (`files`, `bytes`: recordings' files without an entry, kept in
`voice/rec/unlisted/`; `moved`: those moved there at this start), `recordings_cut_short`
(files the disk didn't take whole, since the start) and `problems`, what is wrong now
(empty: nothing), each `{problem, level, text}`:

| `problem` | `level` | When |
|---|---|---|
| `voice_store_failing` | `error` | writing to Voice's store fails now |
| `voice_entries_lost` | `error` | `store.lost` isn't 0 |
| `voice_settings_unread` | `warning` | `settings_unread` |
| `voice_files_set_aside` | `warning` | `set_aside.files` isn't 0 |

No error's text is in it (a store's may name its database): Voice's `GET /api/status` and
the log have that.

**Where Voice's recordings are kept.** `server.voice_recordings.store` is one of:

- `RecordingsStore::Database` (the default): files in `<dir>/voice/rec/`, copied into the
  store with the other state files (with a Postgres store; on redb the folder is the
  store);
- `RecordingsStore::Folder`: the same files, left out of the store's copy (what it held
  of them is taken out at its next pass);
- `RecordingsStore::S3(S3Settings)`: an S3-compatible bucket (Garage, MinIO, AWS S3).
  `S3Settings` has `endpoint` (`https://…`, or `http://…` on the site's own network),
  `region` (default `us-east-1`), `bucket`, `prefix` (the keys' first parts; default
  none), `site` (the keys' site part; `None`: the site CA's fingerprint's first 16 hex
  digits), `access_key`, `secret_key`, `path_style` (default `true`, what Garage and
  MinIO take), `ca` (a PEM file of the authority the service's certificate is checked
  against, handed to the S3 client as it is; it must exist at the start), and the
  sender's `uploads` (at once, default 2), `retry_min` (5 s), `retry_max` (5 min),
  `timeout` (one call, 60 s) and `delete_tries` (3: a bucket with versioning or an object
  lock may refuse a removal; after the last try the object is left there, counted in the
  health's `delete_failed`). Its `Debug` never shows the
  secret, and the bucket's errors are cleaned of it before the log or the health sees
  them.

  Each recording is sent as an Ogg Opus file once its talk ended, and its file removed
  once the bucket confirmed it; while the bucket can't be reached recordings wait in the
  folder and are tried again (after a restart too). `GET /api/health` says how it goes in
  `voice_recordings` (`store`, `waiting`, `waiting_bytes`, `last_error`, `uploaded`,
  `delete_failed`). Removing a recording
  or its retention removes the object too. Changing the store later leaves recordings
  where they are. docs/VOICE-CLIENT.md §10 has the object names and the rest.

  The bucket is reached with IDN's own S3 client (`idn-s3`: signature version 4, no
  newer checksum headers), made in `clip_store()` in the Site Manager's `voice.rs`.
- `RecordingsStore::Remote(RemoteSettings)`: a Google Drive or an SMB share, which
  rclone serves as a bucket on this machine (`idn_rclone::ServeS3`: `127.0.0.1` only,
  keys made for each run, every sign-in in rclone's environment and never on a command
  line), or a folder, written directly by IDN's own code (`idn_rclone::FolderStore`: no
  rclone program needed). `RemoteSettings` has `to` (an `idn_rclone::Remote` of kind `drive`,
  `smb` or `folder`) and `sending` (an `S3Settings` of which `bucket`, the folder in the
  destination, default `voice`, `prefix`, `site` and the sender's settings are used).
  Recordings go there as for a bucket and lie there as plain `.opus` files under the
  same names, readable without IDN (a folder's: `<path>/<bucket>/<key>`, each file
  written under a `.part` name and renamed when whole). A folder may name the mounted
  share it is on (`Remote::Folder { path, mount, create }`, an NFS mount for one): while
  that share isn't mounted, or while the folder `path` isn't there, nothing is written or
  read, and recordings wait as for a bucket that can't be reached, instead of landing on
  the disk under the mount. With `create` (`"create": true`; default `false`) a folder
  that isn't there is made at the first recording sent, once its mount (if named) is
  mounted, never under one that isn't; until then a read finds no recording in it and
  makes nothing. For a Drive or a share, rclone is the one IDN pins (its
  SHA-256 is checked): in IDN's programs folder or at `IDN_RCLONE` (below); it is started
  at the first recording sent, kept running, and its work files
  (`<dir>/voice/rec-store/`) are left out of the store's copy. A Drive may be a shared
  drive: `shared_drive` its ID (`{"kind": "drive", "token", "folder", "shared_drive"}`;
  empty or left out: the person's own Drive). A Drive is reached as a person (`token`,
  the sign-in rclone gave, scope `drive.file`: only what IDN made) or as a Google service
  account (`service_account`, the text of its JSON key file, scope `drive`: what is shared
  with that account, a folder or a shared drive it is a member of; no sign-in by a
  person; it has no storage of its own at Google, so what it writes goes in a shared
  drive, `shared_drive`): one of the two, never both. The key is a secret as the token is: given to
  rclone in its environment (`service_account_credentials`), never logged or shown (the
  public form says only `"service_account": true` and the key's `client_email`).

`Config::check()` refuses an `s3` store without its address, bucket or keys, or with an
address that isn't `https://` or `http://`, naming the field
(`voice_recordings.s3.bucket: …`). `link_from_env()` reads `IDN_VOICE_REC_STORE`
(`database`, `folder`, `s3`, `remote`); for a `remote` destination `IDN_VOICE_REC_REMOTE`
(the destination as JSON, `{"kind": "drive" | "smb" | "folder", …}` with its sign-in),
`IDN_VOICE_REC_REMOTE_BUCKET`, `_PREFIX` and `_SITE`; for a bucket, `IDN_VOICE_REC_S3_ENDPOINT`, `_REGION`,
`_BUCKET`, `_PREFIX`, `_SITE`, `_ACCESS_KEY`, `_SECRET_KEY`, `_PATH_STYLE`, `_CA`,
`_UPLOADS`, `_RETRY_MIN_S`, `_RETRY_MAX_S`, `_TIMEOUT_S` and `_DELETE_TRIES`. A Site Manager without the link
component reads the same variables. The Node.js binding takes the same as
`voiceRecordings` (`{ store, s3: { endpoint, region, bucket, prefix, site, accessKey,
secretKey, pathStyle, ca, uploads, retryMinS, retryMaxS, timeoutS, deleteTries } }`, or
`{ store: 'remote', remote: { to, bucket, prefix, site, … } }`; and `transcripts:
{ modelsDir, worker, inProcess, threads }` for transcripts on request; a Site Manager
program reads the same from `IDN_VOICE_TRANSCRIPT_MODELS`, `_WORKER`, `_IN_PROCESS` and
`_THREADS`, which the binding does not read; the
models' folder is left out of a Postgres store's copy of the state folder),
checked by its
constructor.

`server.off_site.cloudflared: Option<PathBuf>` is where `cloudflared` is installed. A host
that installs it gives its path here instead of setting an environment variable (see
"Remote access" below).

For a host that moved over from the flat settings, the fields are named as follows
(`link_from_env()` and the environment variables are unchanged):

| Old | New |
|---|---|
| `quic: Option<SocketAddr>` | `door` (`Door::Own(addr)` or `Door::None`) |
| `public_urls`, `mqtt`, `mqtt_commands`, `http`, `discovery` | `listen.<same>` |
| `quic_public`, `stun`, `portmap`, `portmap_gateway`, `ddns`, `tunnel`, `cloudflared` | `off_site.<same>` |
| `link` (`LinkTimings`) | `link.timings` |
| `links_per_address`, `link_ipv6_block`, `link_sample` | `link.per_address`, `link.ipv6_block`, `link.sample` |
| `link_test_bytes` (bytes) | `link.test_mb` (MiB) |
| `link_test_time`, `link_test_busy_kbps` | `link.test_time`, `link.test_busy_kbps` |
| `services`, `stream_max`, `stream_idle` | `link.<same>` |
| `inbox_max_items`, `inbox_max_bytes` (bytes) | `inbox.max_items`, `inbox.max_mb` (MiB) |
| `dead_max_per_machine`, `dead_max_age`, `downlink_retry`, `downlink_tries`, `tokens_kept` | `inbox.<same>` |
| `file_max_gb`, `files_max_gb` | `files.max_gb`, `files.store_max_gb` |
| `file_rate`, `file_fetches` | `files.rate`, `files.fetches` |
| `file_index_still`, `file_index_rewalk`, `file_index_names`, `file_index_changed`, `file_index_watch` | `files.index_still`, `files.index_rewalk`, `files.index_names`, `files.index_changed`, `files.index_watch` |
| `store_at`, `store_schema` | `store.at`, `store.schema` |
| `sidecar` | `endpoint` |
| `authority`, `store` (an opened store), `users`, `journal`, `updates` | not settings any more: the Site Manager shares its own |

```rust
use idn_site_manager::host::{self, Config, LinkComponent};
use idn_site_manager::link::server::{Listen, OffSite};

let http: std::net::SocketAddr = "0.0.0.0:8080".parse().unwrap();
let link = LinkComponent {
    http,
    api_key: idn_site_manager::link::api_key(&dir, None)?,
    server: idn_site_manager::link::server::Config {
        listen: Listen {
            http: Some(http), // a quick tunnel reaches this address
            ..Default::default()
        },
        off_site: OffSite {
            cloudflared: Some(install_dir.join("cloudflared").join("cloudflared.exe")),
            ..Default::default()
        },
        ..Default::default()
    }
    .link_from_env()?,
};
let site = host::start(
    Config {
        dir: dir.clone(),
        passphrase: None,
        discovery_port: idn_open_protocol::discovery::ds::DEFAULT_PORT,
        api_port: Some(idn_site_manager::PANEL_PORT),
        announce: true,
        open_new_site: None,
        password: None,
        restored: false,
        host: None,
        voice: true,
        link: Some(link),
    },
    |line| eprintln!("site manager: {line}"),
)?;
```

**What fails the start, and what doesn't.** `start` returns `Err` when the folder or its
store can't be opened, when the discovery port can't be bound, or when
`IDN_TOKENS_PER_USER` is out of range. When the API's port is taken, `start` still
succeeds: the site runs without its API, `Handle::api()` is `None` and
`Handle::api_error()` says why. When the link component can't start or can't bind its
HTTP port, `Handle::link_error()` says why.

### `Handle`

| Method | What it gives |
|---|---|
| `authority()` | The site authority: machines, approvals, options, keys (`idn_authority::Authority`). |
| `settings()` | The site's one settings store (§SM.5.4): options, module files, templates. |
| `discovery_port()`, `api()`, `api_error()` | The ports bound. `api()` is `Some((port, certificate SHA-256))`. |
| `link()`, `link_http()`, `link_error()` | The link component's Site Manager side (machines, tokens, inbox, broker) and its HTTP address. |
| `events(since)`, `events_wait(since, timeout)` | The site's typed events after place `since` (0: all still kept), as `SiteEvents { events, next, missed }`. `events_wait` waits up to `timeout` when there is none yet. |
| `device_health()` | `Vec<DeviceHealth>`: each machine, online and how (`trust`, `link`), last report, build, services, update, health values, `relay`, `attention`. A machine on the link alone: its build from its hello, `last_seen` when the link last heard from it, its services as its Node sends them there. |
| `run(user, &SiteCommand)`, `run_from(user, &Caller, &SiteCommand)` | A change made as `user`: their role is checked and it is audited as theirs. `run_from` adds the caller's address and client to the audit. Needs the API. |
| `cloud_status()` | The status's `cloud` part, as `GET /api/v1/status` has it (§SM.8.2): the settings (the remote's sign-in masked), `machine` (this machine's folder), `here` (this machine's own copy and its `jobs`; null until it first ran), `machines` (each other machine by fingerprint: `online`, `folder`, its last `answer`, `at`), `now_at`, `copies`, `verify`, `signing_in`, `rclone` (the rclone version IDN pins, as a text: not whether an rclone program is there; one that is needed and missing is said in `here.program`). Needs the API. Changed with `run`: `SiteCommand::CloudBackup`, `CloudBackupNow`, `CloudBackupVerify`, `CloudDriveStart` (answers `{url}`), `CloudDriveFinish`. |
| `issue_token(user, &TokenAud, scope, ttl)` | An engine token (§SM.3.5) for one of the host's users. No role is checked here. `ttl` at most 12 hours. Works without the API. |
| `verify_token(token, app)` | Checks a token for the host's own API (audience `app:<app>`): signature, audience, life, withdrawal. Gives `SiteToken` with its claims and the holder's role. |
| `join_own_site(dir, name, role)` | A service of the host on this machine joins the site, approved at once without a click. Waits up to 15 s. |
| `key_requests()`, `approve_key_request(…)`, `deny_key_request(…)` | Pairings relayed through another machine of the site (§N.42.3), with the PIN each client typed. Approving needs the API. |
| `api_keys()`, `withdraw_tokens(user)`, `set_password(p)` | Named API keys (needs the API); a user's tokens withdrawn; the site password (every API session ends). |
| `remote_access()`, `set_remote_access(ra)`, `reach()` | Off-site reach (§SM.17.2). `None` / `NotConnected` without the link component. |
| `voice_port()`, `voice_info()` | IDN Voice's HTTPS port, and the answer of `GET /api/v1/voice` for this machine, with or without the API. |
| `log(line)` | A line for the Site Manager's log. |
| `backup(passphrase)`, `stage_restore(…)` | See "Backup and restore". |
| `stop()` | Stops it and waits for its database to close. |

`SiteEvent` is `#[non_exhaustive]`: match it with a `_` arm. After `missed`, read
`authority().pending()` and `devices()` once, then go on from `next`.

```rust
use idn_site_manager::host::SiteEvent;
use idn_site_manager::typed::SiteCommand;

let mut next = 0;
loop {
    let got = site.events_wait(next, Duration::from_secs(30));
    for e in &got.events {
        if let SiteEvent::JoinRequested { id, name, code, .. } = &e.event {
            // Show `name` and `code`; on the operator's click:
            let cmd = SiteCommand::Approve { id: *id, name: Some("Stage left".into()) };
            site.run(idn_site_manager::users::ADMIN, &cmd).map_err(io::Error::other)?;
        }
    }
    next = got.next;
}
```

**Naming a machine at approval.** `SiteCommand::Approve { id, name }`: `name` is the
machine's name in the site instead of the one it asked with. It goes into its
certificate (the authority's devices, the health list, `Enrollment::name_in_site` on the
machine), and the machine's Node takes it once it is in. `None` keeps the name it asked
with.

**Pairing relays.** `SiteCommand::Relay { fingerprint, on }` (administrators) marks a
machine as a pairing relay, or not. Only a relay gets the site's pairing codes, so only a
client pairing through one is PIN-verified (`KeyRequest::code_ok`). Through any other
machine a request waits for a person. Mark each box whose program relays a client app's
pairings. It shows as `DeviceHealth::relay`.

`SiteCommand` lists every change the API takes as `POST /api/v1/<path>`;
`idn_site_manager::typed::schema()` is its JSON schema.

### Stopping, and starting again in one process

- `Handle::stop()` stops the link, Voice, the API, the announcement, the discovery server
  and the events thread. Its database (redb) is closed when `stop` returns. A part still
  ending is waited for, `host::STORE_CLOSE_MOST` (15 s) at most, and the log says so when
  it took over a second, with the process's thread names. `start` on the same folder then
  works at once.
- A stop ends every wait for a machine's answer at once (a machine being named, an
  update being sent): none keeps the site's files open after it.
- A `Handle` that is only dropped stops the same way, **without** that wait. Call
  `stop()` when you mean to start again.
- `start` must not run on an async task. With the link component it starts the link on
  a runtime of its own with `block_on`, which tokio refuses inside an async context. Call
  it from a plain thread, or from `tokio::task::spawn_blocking`.
- `stop()` (and a drop) may run inside an async context. The link's stop then runs on a
  thread of its own and is waited for, so the port and the store are free afterwards. On
  a multi-thread runtime the wait uses `block_in_place`. On a current-thread runtime it
  waits on that thread, at most about 6 s, and logs when it took longer. Either way the
  worker is blocked meanwhile. The simplest is `spawn_blocking(move || site.stop())`.

### Backup and restore

A backup is the Site Manager's folder in one file, encrypted with a passphrase of at
least 8 characters, 512 MB at most (§SM.8).

- **Running:** `Handle::backup(passphrase) -> io::Result<Vec<u8>>`. It holds the folder's
  files (without `idn_site_manager::BACKUP_SKIP`: crash reports, logs, alerts, the audit,
  releases, the broker's store, a staged restore, scheduled backups, Voice's recordings,
  the link's file store) and a consistent copy of the open database (and of Voice's).
- **Stopped:** `idn_site_manager::backup_stopped(dir, passphrase)`, the same contents from
  a stopped Site Manager's folder.
- After putting a database backup back, mark each restored schema before the start, so
  the Site Manager renews what a restore must renew (a new stream id, unused tokens
  voided): `INSERT INTO meta (key, value) VALUES ('restored', '1') ON CONFLICT (key) DO NOTHING;`
  run in that schema. Or with a call instead of SQL: `idn_store::Store::mark_restored(&backend)`
  from Rust, `markRestored(store)` from the Node.js binding (the endpoint's own `store`
  option). Both take the schema's lock, so they are refused while a Site Manager or endpoint
  runs on it (stop it first), and make nothing in a schema without the store's tables.
- Both are refused when the state is in Postgres (`IDN_STORE`). Back up the database
  instead and mark it restored (idn-store.md §ST.10.3).

**Do not use `idn_open_protocol::backup::make` or `stage` on a running Site Manager's
folder.** The Site Manager holds `site.redb` open while it runs. A copy of the file made
as it is written may be caught mid-write; `Handle::backup` copies the store through a read
transaction instead. `backup::stage` holds the machine list against `devices.tsv`, a file
the Site Manager no longer keeps (its list is in its store), so a restore staged that way
is set aside at the next start.

**Restoring:**

```rust
pub fn stage_restore(&self, backup: &[u8], passphrase: &str,
    keep_api_keys: bool, keep_login_tokens: bool) -> io::Result<idn_open_protocol::backup::Manifest>
```

- It checks the passphrase and that the backup is a Site Manager's, then stages it to take
  the folder's place at the next start. Stop the Site Manager and start it again to
  finish. It returns the backup's `Manifest` (`kind`, `created`, `build`, `files`).
- It is refused once machines other than this one have joined the site. This machine's
  own members don't count: the machine named by `Config::host` (else
  `IDN_SITE_HOST_SPKI`), and the services you joined with `join_own_site`. After the
  restore, call `join_own_site` again: each service joins the restored site anew, with
  the same identity. It is refused on Postgres too.
- A program that runs its own IDN Node beside the Site Manager should pass the Node as
  `Config::host`: its key (`idn_node::host::device_spki_hex(&place)` before the Node
  starts, or `Handle::device_spki_hex()` once it runs) and its name. Otherwise the Node
  counts as another machine, and it gets no certificate from the restored keys. Tell the
  Node which Site Manager is its own: start the Node with
  `Config::own_site_manager = Some((site_manager_dir, "127.0.0.1:5959".into()))` (the
  folder and the address of its Discovery Server), then start the Site Manager. The
  Node knows it before it can join or pick any other site; it doesn't ask to join a site
  it finds on the network meanwhile. (`node.set_own_site_manager(Some((&dir, server)))`
  does the same for a Site Manager started later.) The Node is then in the site with no
  code or approval: the Site Manager issues it a certificate at the first start where
  the site never had it, and the Node takes it in. After a restore it takes the
  certificate from the restored keys the same way, and the restored site becomes its
  active site, with the same key. While that site is active, leaving it, switching to
  another (by hand or by the auto-switch) and a token join are refused: this machine
  runs it. Say it at every start: the address given counts at each start (a Site
  Manager on another port this time is reached there), found by the site's CA the Site
  Manager leaves in its folder.
- At the next start it is put in place before anything in the folder is opened. It is
  **not** used, but set aside as `restore-pending.not-used-…` and logged, when a machine
  joined after it was staged, or when it was staged over a week ago.
- When it is put in place, the backup's named API keys are switched off (listed as
  revoked) unless `keep_api_keys`, and every person's login tokens issued until then are
  refused unless `keep_login_tokens`. Users, paired devices and enrolled machines are not
  touched. The store is renewed (a new stream id; unused enrolment tokens voided). The
  link's own key (`IDN_API_KEY`, `api.key`) is not one of the switched-off keys.
- This machine gets a certificate from the restored keys (`host-issued-ca.der`,
  `host-issued.der` in the folder) for its Node, from `Config::host` or the
  `IDN_SITE_HOST_*` variables.

`Config::restored = true` is for a folder you replaced yourself just before `start` (as
the program's `--restore` does). It leads to the same renewal and the same certificate.
A restore staged by `stage_restore` doesn't need it: the start notices it.

### Remote access and the tunnel

`Handle::remote_access()` gives the whole setting (`RemoteAccess`: `quic_public`, `stun`,
`portmap`, `ddns`, `tunnel`, `site_media`), tokens left out. `set_remote_access(ra)`
changes it as a whole. `reach()` says how the site is reached now. A setting saved through
the API wins over the start settings.

`quic_public` is a list of up to 8 `host:port` addresses (a forwarded port, a VPN
address …). Machines on the WebSocket try them one after another, in this order, each for
`quic_timeout_s` (5 s by default), then the router's mapping and hole punching: put the
address most machines reach first. An entry that isn't a `host:port` refuses the whole
setting, naming it; repeats are dropped. A setting saved by an older build as one address
still loads, as a list of one.

An entry `*:port` stands for this Site Manager's own public address as STUN learns it,
with that port: for a port forwarded by hand on an address that changes. Machines are
told the new address when it changes (looked at every `stun_every_s`, 300 s by default);
the entry is left out until an address is learned, and needs a STUN server set.

The tunnel runs `cloudflared`, which is installed separately. The program is found in this
order:

1. `link::server::Config::off_site.cloudflared`, where the host said it is;
2. the program of the start settings' tunnel (`link::server::Config::off_site.tunnel`);
3. `IDN_CLOUDFLARED`;
4. `cloudflared` on the `PATH`;
5. on Windows, `cloudflared\cloudflared.exe` under `%ProgramFiles(x86)%`, then under
   `%ProgramFiles%`.

A path given in 1–3 that isn't a file counts as not found; the `PATH` isn't searched then.
A program not found is looked for again every minute, so installing it later needs no
restart.

### Several sites on one QUIC port

A program that runs several link-only Site Managers (one per tenant, `SiteManager::start`)
can give them one UDP port for QUIC instead of one each. Open the door once, then give it
to each Site Manager:

```rust
use idn_site_manager::link::server::{Config, Door, DoorOptions, OffSite, SharedDoor, SiteManager};

// Inside the runtime its tasks (STUN, the router's mapping) are to run on.
let door = SharedDoor::open(
    "0.0.0.0:29206".parse()?,
    OffSite { quic_public: vec!["203.0.113.5:29206".into()], ..OffSite::default() },
    DoorOptions::default(), // or `from_env()` for IDN_DOOR_HANDSHAKES…
)?;
let a = SiteManager::start(Config {
    data_dir: "/srv/tenants/a".into(),
    door: Door::Shared(door.clone()),
    ..Config::default()
}).await?;
```

- Each machine sends its site's name on every QUIC connection:
  `<32 hex digits>.site.idn`, the first half of the SHA-256 of the site CA's public key
  (`idn_link::tls::site_name`; `SiteManager::door_site_name()` gives it). The door hands
  the connection to that site. A name the door doesn't serve gets no certificate.
  Machines of older builds don't send it: on a shared door they stay on the WebSocket
  (give their site a door of its own for QUIC).
- The door's public addresses, STUN servers, port mapping and router are the door's,
  taken from the `OffSite` given to `open` (its other fields aren't used). A Site
  Manager on it offers its machines the door's addresses, and sends its offer again when
  they change. Its own `off_site.quic_public` must be empty (`Config::check` refuses
  it). `set_quic_public`, `set_stun_servers`, `set_portmap`, and those three fields of
  `set_remote_access` when they differ from what the door has, answer
  "the door is shared: set on the process".
- `DoorOptions::handshakes_per_site` (16) and `handshakes` (64): connections being set up
  at once for one site, and in all. One more for a site is closed with code `BUSY`
  (`0x11`); one more in all is refused. A machine takes either as "try again soon" (after
  1–5 s, then 2–10 s, at most five times in a row), not as QUIC failing, and stays on the
  WebSocket meanwhile. The program's `IDN_DOOR_HANDSHAKES_PER_SITE` and
  `IDN_DOOR_HANDSHAKES` set them through `DoorOptions::from_env`.
- A Site Manager that stops (`shutdown`) leaves the door: its connections there end, the
  door stays open for the others. The door closes when the last `Arc<SharedDoor>` is
  dropped (each Site Manager holds one in its `Config`), or at `close()`. `shutdown()`
  deletes the router's mapping first (1 s at most).
- The health's `door` says `shared`, `addr`, `public` (offered now), `learned` (STUN) and
  `turned_away` (`busy` for this site, `unknown_site` for the whole door).
- The tenants program does the same with a top-level `"quic"` (and `"quic_public"`) in
  its file and `"quic": "shared"` for a tenant. The Node.js binding has
  `openDoor(addr, opts)`, `closeDoor()` and an endpoint's `quic: 'shared'`.
- A Site Manager's Voice (the binding's `voice: true` with `quic: 'shared'`) is served on
  the shared door too, for its site's name only. Handsets are told the name with the
  link's addresses and pin (`link.server_name` in `GET /api/v1/voice`, `link_server_name`
  in the enrolment answer, `server_name` in `hello`'s `link.quic`) and send it as the TLS
  server name; `idn-voice-client` does by itself, and tries again soon when the door
  answers busy (docs/VOICE-CLIENT.md §12). A handset that sends no name or another
  site's reaches no Voice on the shared door. A Voice on a door of its own tells the name
  too and takes any. (The tenants program runs no Voice.)

## 2. Hosting the mixing desk

`idn_mixer::Console::start(ConsoleConfig)` returns a running desk. `ConsoleConfig` has a
`Default` (name "Mixer", 32 channels, 64 inputs, 64 outputs, 10 ms input buffers, adaptive
lanes on). Set `node` to the machine's IDN Node (`Arc<idn_open_protocol::node::Node>`) for
inputs from the routing matrix, `state_dir` to keep the desk and its snapshots (`None`:
in memory only), and `mdns: Some(false)` for a headless test. The plugin host is
`plugin_host`, else `idn-plugin-host` beside your program, else `IDN_PLUGIN_HOST`.

The desk owns its clock thread and its other threads. Dropping the `Console` stops them
(joined), saves the desk and withdraws its output.

### Commands

| Call | Checks |
|---|---|
| `command(cmd, &json)` | Runs `POST /api/v1/<cmd>`'s body. Does **not** check the lock or a scope; not audited. |
| `run(Command)` | The same as typed: `idn_mixer::Command` serializes to `{"cmd", "body"}`. |
| `command_as(&idn_web::Who, cmd, &json)` | Checks the caller's scope and the lock (a locked desk takes only `lock`, `iem_mix`, `identify_input`, `identify_receiver`, `latency_test`), and writes the audit. |
| `command_answer_as(…)` | As `command_as`, with the answer (`{"id"}` for `iem_mix_add` and `endpoint_add`, the measurement for `latency_test`). |

`idn_web::Who::host(user)` is the hosting program's own caller (full control, audited as
`user`). Helpers on `Console` cover common live changes: `set_fader`, `set_mute`,
`rename_channel`, `set_bus_fader`, `set_bus_mute`, `set_dca_fader`, `set_mute_group`,
`set_talkback`, and more. Channels and buses count from 1.

`restart` is refused in a hosted desk: it works only when the IDN Node started the desk
(`IDN_SUPERVISED`). Start the `Console` again yourself.

### State and meters

`version()` grows with every change; `wait_change(after, timeout)` waits for one.
`state()` is the JSON of `GET /api/v1/state`, with `strips` (each strip in order, where
it is changed and metered), `desk_sizes` and `matrix_sources` added for a client.

`meters()` returns one JSON object. Levels are dB, one decimal.

| Key | Shape |
|---|---|
| `ch` | Per channel: `[in peak, in RMS, out peak, out RMS, gate GR, compressor GR, limiter GR, de-esser GR]`. |
| `out` | Per internal bus channel (main L/R, aux 1–16, headphones, groups, matrix, FX, stream; the output patch's `bus:J` order): `[peak, RMS]`. A strip's `meter.out` in the state gives its two places. |
| `late` | Per channel: blocks whose plugins didn't finish in time (passed on dry). On a linked pair's first channel. |
| `bus_late` | The same per bus strip, 43 places (below). |
| `bus_gr` | Per bus strip: `[compressor GR, limiter GR]`. |
| `bus_lufs` | Per bus strip: `[momentary, short-term, integrated]` LUFS where the strip is metered (main and stream always, another bus with its `loudness` on), `null` elsewhere. |
| `lufs` | The main mix: `[momentary, short-term, integrated]` LUFS. |
| `stream_lufs` | The stream bus: the same three. |
| `auto` | Per channel: what automix, the duckers and audio-follows-video do to it together, dB (0: nothing). |

`late` and `bus_late` are running counts since the desk started, never reset. A count
that grows is the warning.

`meters_view()` gives the same as typed values (`idn_mixer::MetersView`), not rounded:
`channels`, `outputs`, `buses` (each with its `name`, gain reduction, `late` and
`loudness`), `main` and `stream`. `view.bus("aux 3")` finds a strip by its name.

The bus strips, in the order of `bus_late`, `bus_gr` and `bus_lufs` (`idn_mixer::desk::BUS_STRIPS` =
43; `desk::bus_strip_name(k)` gives the words):

| Places | Strips |
|---|---|
| 0 | main |
| 1–16 | aux 1–16 |
| 17–24 | group 1–8 |
| 25–32 | matrix 1–8 |
| 33–40 | FX 1–8 |
| 41 | stream |
| 42 | headphones |

### Network routes

`routing()` gives the routing matrix as the desk sees it (an error without a Node):

- `audio.transmitters` and `audio.receivers`: this machine's, names without the machine's
  name; each receiver's `routes: [{ch, tx, tx_ch, state, signal, via, cast, transport,
  lock, cost}]`.
- `desk: {receiver, transmitter}`: the desk's own among them.
- `network: [{name, channels}]`: the network's sources by their full names, `HOST (name)`.

`routing_view()` gives the same as typed values (`idn_mixer::RoutingView`).

The `route` command (`Command::Route { receiver, changes }`) changes routes:

- `receiver`: the bare name, without the machine. For the desk's inputs use
  `desk.receiver` exactly as given.
- `tx`: the full source name, `HOST (name)`. Empty or absent clears the route.
- `ch`, `tx_ch`: channels **from 0** (0 to 255). The `idn-node route` command line counts
  the same channels from 1.
- All changes of one call are made, or none. The desk changes only its own routes: any
  source onto its receiver, and its own transmitter onto another receiver of this
  machine.

```rust
let routing = desk.routing_view()?;
desk.command("route", &json!({
    "receiver": routing.desk.receiver,
    "changes": [{"ch": 0, "tx": "STAGE (Box)", "tx_ch": 0}],
}))?;
```

### Plugins, FX buses, matrix mixes

- Every strip has a plugin chain: an `insert` command (`Command::Insert`) names it with one
  key, `{"channel": N}`, `{"bus": "main" | 1–16 | "stream" | "headphones"}`,
  `{"group": N}`, `{"matrix": N}` or `{"fx": N}`, and an `op`: `add` (`key` from the plugin
  list, optional `name`, `at`), `remove` (`index`), `move` (`index`, `to`) or `bypass`
  (`index`, `on`). Places count from 0. `plugin_set` takes the same strip key with
  `index`, `param` and `value`; `plugin_window` takes it with `index` to open or close the
  plugin's own window (`open`, absent: the other way round; `parent`: `x11:ID` or
  `hwnd:ID`, the application's window to show it in).
- FX buses: `to_main` sends the return into the main bus after its fader (on for a new
  desk's FX and group buses). `aux_sends` are the return's sends into aux 1–16, after its
  fader (16 places of `{on, level}`): an effect in a monitor mix.
- Any bus strip's `loudness: true` meters its loudness (`bus_lufs` above); the main and
  stream buses are always metered. `loudness_reset` starts every integrated value again.
- A matrix mix's `sources` has 33 places, in this order: main, aux 1–16, groups 1–8,
  FX 1–8 (`desk::MATRIX_SOURCES`). The state's `matrix_sources` names them.

### Calls that wait

`wait_change` waits up to its timeout. `latency_test` waits for its click, about 2 s at
most. `spectrum(n)` sleeps briefly the first time a channel is chosen. `routing()` and
`route` ask the Node. Dropping the `Console` joins its threads.

## 3. Hosting the IDN Node

`idn_node::host` runs the machine's Node in your process. One machine has one Node, and one
process hosts at most one: its log, crash reports and programs folder are the process's.

- `running_node() -> Option<String>`: the endpoint of a Node that already answers here.
  Be its client (`idn_open_protocol::node::Node::connect_to`) instead of starting one.
- `start(cfg) -> io::Result<Handle>` starts the Node on a thread of its own and returns
  once it is up. When another Node took the endpoint meanwhile, `already_running(&e)` is
  true for its error.
- `Config::hosted(place)` is the preset for a product: no HTTP API, no releases taken,
  the product's own stderr and panic hook, the link to the Site Manager on, no local API.
  Change fields after it.

`Config` fields: `place` (`state`, `endpoint`, `system`; `Place::system()`,
`Place::user(…)`), `programs_dir`, `panel_port`, `lan_panel_port`, `service`,
`diagnostics`, `panel`, `product`, `release_key`, `product_version`, `auto_switch`,
`link`, `local_api`, `own_site_manager` (the Site Manager this program runs beside the
Node: its folder and its Discovery Server's address, said before anything can join a
site; see the restore above). `start` refuses a `local_api` that isn't a loopback
address, a `product` that isn't a release product's name (a-z, 0-9, -), and a
`programs_dir` that differs from one already set in the process.

`device_spki_hex(&place)` gives this machine's key (its SPKI, hex) before the Node starts
(made the first time), for the Site Manager's `Config::host`; the order is: start the
Node with `Config::own_site_manager`, then the Site Manager with `Config::host =
Some((spki, name))`.

`Handle`: `endpoint()`, `panel_port()` (0 without the API), `link()` (the link in-process,
idn-link.md §L.9.1), `clock()`, `site_address()`, `enrollment()` (the membership now; ask
again rather than keep it), `token_check(engine)`, `set_site(server)`,
`join_with_code(code)`, `leave_site()`, `sites_found()`, `search_sites()`, `sites()`,
`switch_site(which)`, `forget_site(which)`, `site_status()`, `device_spki_hex()`,
`set_name(name)`, the settings, `set_own_site_manager(Some((dir, server)))` (for a Site
Manager started after the Node; see the restore above), and `stop()`, which returns once
the Node and its services have stopped. Dropping the handle stops it too.

The settings come two ways:

- `settings()` and `set_document(json)` share one shape: the Node's keys of its settings
  document (`node.toml`, idn-node.md §N.45) as JSON, as the local API's `GET /settings`
  shows them. `settings()` leaves the secrets out (the site's passphrase key, the LAN
  password's and the PIN's hashes); `set_document` takes one key, a few, or all of them
  (what `settings()` gave is taken back as it is), as `PUT /settings/node` does: checked
  as a whole first, nothing taken when one is wrong, null or "" clears an optional one,
  a key that isn't the Node's refused; a LAN password or PIN given in clear is hashed.
- `set_settings(json)` keeps taking the panel's settings body, as an administrator
  changes them in its panel: only the keys to change; a key that is no setting is
  ignored, as the panel ignores it.

Both are refused on a machine its site locked (its settings come from the Site Manager
then), with why.

`link().library(timeout)` is the site's media library over the link, for a machine off
site: the same `idn_library::Library` as on the site's network, served by the program
that hosts the Site Manager (`site.link()` → `serve_library(&library)`). Its calls block.
A library kept on another machine: that machine calls `link().serve_library(&library)`,
and the Site Manager's program `serve_library_on(Some("MACHINE"))`.

A library's archive tier (items' bytes kept in a bucket, the folder its working store)
and its listened-to log are the host's to set on the `LibraryServer` it opens:
`set_archive(Some(ArchiveSettings { .. }))` and `set_listened(on, keep_days)`;
MEDIA-API.md, "Archive tier". Where the bucket is, `ArchiveSettings::store`:

- `ArchiveStore::S3 { .. }`: an S3-compatible store reached directly (Garage, MinIO,
  AWS S3, Wasabi…).
- `ArchiveStore::Remote { remote, bucket }`: a Google Drive (its own or a shared drive,
  `shared_drive`) or an SMB share (a Windows share or a NAS, nothing mounted on the
  machine), reached through rclone on the machine, or a folder (on the machine, or on a
  share mounted on it), written directly by IDN's own code with no rclone program: the
  files land in folder `bucket` (default `idn-library`) there as plain files under their
  paths, readable without IDN. For a Drive or a share, rclone (the pinned version IDN
  ships, found as for cloud backup) is started on the archive's thread, not as the
  library opens, and stopped when the library closes. For a folder on a mounted share,
  name the mount (`Remote::Folder { path, mount: Some(..), .. }`): while it isn't mounted,
  or while the folder isn't there, nothing is written (the disk under it would fill) and
  jobs wait, said in `archive_status()`'s `last_error` and `store_state`. With `create`
  (`"create": true`) a folder that isn't there is made at the first item archived, once
  its mount (if named) is mounted; until then it reads as holding nothing. A Drive may
  be reached by a service account's key (`service_account`) instead of a person's
  sign-in, as for Voice's recordings above.

Recordings go into the tier too: their sound files move to the bucket, their small files
(manifest, markers, waveforms, edit lists) stay, and a recording in use (being made or
fetched, an edit list open, its files read in the last `recording_idle`) is left. The rule
archives them only with `recordings_after_days` set (0 by default). A fetch of an archived
item over the file channel, or of an archived recording's track, brings it back by itself
(`restore_on_open`, on by default; above `restore_on_open_max_mb` it is refused with
`archived` for the application to ask first): the fetch is refused with `restoring: DONE of
TOTAL bytes …` until it is back, so a player retries.

The Node's own library takes them from the environment (`IDN_LIBRARY_ARCHIVE_STORE`,
`IDN_LIBRARY_S3_*`, `IDN_LIBRARY_ARCHIVE_REMOTE`, `_BUCKET`, `_AFTER_DAYS`,
`_RECORDINGS_AFTER_DAYS`, `_MIN_MB`, `_RATE`, `_RESTORE_ON_OPEN`,
`_RESTORE_ON_OPEN_MAX_MB`, `IDN_LIBRARY_LISTENED`, `IDN_LIBRARY_LISTENED_KEEP_DAYS`); a
setting it refuses is said in the log and the library runs without a bucket. No sign-in (a
secret key, an SMB password, a Drive's token) is ever shown.

Finished recordings play in a web page (MEDIA-API.md, "Playing a recording in a
browser") from segments the library codes and keeps under `.library/play-cache/` (2 GB by
default). The Node's own library takes its settings from `IDN_LIBRARY_PLAY_SEGMENT_MS`,
`_PREROLL_MS`, `_KBPS_MONO`, `_KBPS_STEREO`, `_CACHE_MB`, `_CACHE_DAYS`, `_ENCODES`,
`_WAIT_S` and `_PER_S` (a value refused: said in the log, the defaults kept); a host's
library from `set_play_settings`. The browser fetches the segments from the library's
links, so the page's machine must reach the links' port (a host's: the one it gave
`serve_links`), or a proxy in front of it passing `GET` and `HEAD` under `/lib/`.

A Node stopped with `stop()` can be started again in the same process, with its link.

An enrolment token is an approval: the machine that joins with it is a machine of the
site at once and is sent what any machine is. For a machine you do not trust yet, mint
the token with `SiteManager::mint_token_waiting(name, tags, ttl)` (`POST /api/tokens
{"waiting": true}`): its `enrol` then returns with the status's `waiting` set, the
machine holds no certificate and is sent nothing, and it asks again every 10 s.
`SiteManager::waiting()` lists such requests; `admit_waiting(token_id)` lets it join at
its next asking, `refuse_waiting(token_id)` ends it (the status's `waiting_error`).

The link's calls that wait (`enrol`, `request`, `send_*`) block; from async code run them
with `spawn_blocking`. Until the link has started they answer `NotConnected`. See
`media/idn-node/examples/hosted_link.rs` and MEDIA-API.md, "Embedding the Node in a
product".

## 4. A TV over HDMI-CEC

`idn-cec` (`core/idn-cec`, nothing else of IDN's) turns the TV on the computer's HDMI
output on, to this computer's input, to standby, and its volume up and down, without the
display service (whose `tv` command is the same over its API).

- `idn_cec::adapters()`: the computer's adapters, `{device, name, connector,
  physical_address, claimed}` each (nothing claimed by asking).
- `Tv::open(Which::Auto | Which::Connector("HDMI-A-1") | Which::Device(path))`, or
  `Tv::open_as(which, "NAME")` (the name the TV shows for this computer, 14 characters at
  most; an adapter set up by another program is used as it is).
- `tv.on(input)`, `tv.standby()`, `tv.power()`, `tv.volume_up(steps)` and
  `tv.volume_down(steps)` (the remote's key, 1–20 times), `tv.mute(Some(true | false) |
  None)` (`None`: changed over), `tv.audio()` (`{volume: Option<u8>, muted}`; many TVs
  don't say, or only while their own speakers play), `tv.watch(every, f)` (the power and
  sound asked on a thread of its own, `f` called on a change). Each call blocks until the
  TV took the message (a TV that doesn't answer holds it about a second); errors are text.
- The sound is asked of the TV and of the sound bar or receiver it plays through (the
  Audio System), whichever answered last first: `audio()` gives the answer of either with
  `from: Tv | AudioSystem`, and two asks not answered hold about two seconds. Where
  neither says it, `mute(Some(true | false))` presses the remote's Mute Function or
  Restore Volume Function key, which sets the state without asking.
- Linux only (the kernel's CEC framework, `/dev/cecN`; the program's user in the `video`
  group). On Windows, macOS and Android every call answers `idn_cec::NO_CEC` ("no
  HDMI-CEC on this machine") and `adapters()` is empty, so your program needs no `cfg`.

## 5. Shared notes

**Environment.** Every variable IDN reads is listed, with what it does, in
`core/idn-common/src/switches.rs`. They are read from your process's environment, so set
them before you start the part that reads them. The ones a host most likely meets:

| Variable | Read by |
|---|---|
| `IDN_STORE`, `IDN_STORE_SCHEMA` | The Site Manager's store: unset (`site.redb` in the folder) or Postgres. |
| `IDN_STORE_MIGRATE` | On Postgres: `on` lets the Site Manager make its schema and tables at the start (needs `CREATE` on the database). Off (the default): run the SQL in `migrations/postgres/` yourself first. |
| `IDN_STORE_CA` | On Postgres: a PEM file of the certificates to trust for the database's TLS, instead of the public authorities. |
| `IDN_STORE_STATEMENT_TIMEOUT` | On Postgres: the longest one statement may run, in seconds (default 60; 0: no limit). |
| `IDN_STORE_KEY`, `IDN_STORE_KEY_OLD` | On Postgres: a key (64 hex digits) the state folder's files are sealed under in the database, and the key before it when changing or removing one. |
| `IDN_TOKENS_PER_USER` | The Site Manager; out of range (10 to 10000) fails `start`. |
| `IDN_SITE_HOST_SPKI`, `IDN_SITE_HOST_NAME` | This machine for a restore, when `Config::host` is `None`. |
| `IDN_VOICE_HTTPS` | IDN Voice's HTTPS listener. |
| `IDN_VOICE_REC_STORE`, `IDN_VOICE_REC_S3_*`, `IDN_VOICE_REC_REMOTE*` | Where Voice's recordings are kept (`database`, `folder`, `s3`, `remote`), the bucket and the `remote` destination, through `link_from_env` or read at `start` without the link component; a bucket missing its address, name or keys fails `start`. |
| `IDN_API_KEY` | `link::api_key`. |
| `IDN_TUNNEL`, `IDN_TUNNEL_TOKEN`, `IDN_TUNNEL_HOST`, `IDN_CLOUDFLARED` | The tunnel, through `link_from_env` and the remote access setting. |
| `IDN_PLUGIN_HOST`, `IDN_DESK_BLOCK` | The desk's plugin host; its default block size. |
| `IDN_NODE` | The Node's endpoint that IDN's programs and `running_node()` look at. |

On/off switches take `0`, `off`, `false` or `no` (any case) as off.

**IDN's programs beside yours.** Some parts start one of IDN's own programs rather than
run in your process: IDN Voice's channels as sources (`voice-out`, phone talkback to the
desk) and its IEM feeds, and the Site Manager's site media, run `idn-codec`; cloud backup
to a Google Drive, an SMB share or a raw rclone remote, and a served destination (Voice's
recordings or the library's archive tier in a Drive or on an SMB share) run rclone
(`IDN_RCLONE`, else `rclone` in the programs folder; only the version IDN pins is run).
A folder or an S3 store, for a backup, the archive tier or Voice's recordings, is written
by IDN's own code: no rclone needed. `idn-codec` is looked for in IDN's programs folder
only (not the `PATH`): the folder set with `idn_common::paths::set_programs_dir(dir)` (the hosted
Node's `Config::programs_dir` sets it; the Node.js binding's `setProgramsDir(dir)`), else
the folder of your process's executable.
Voice looks once, when it starts: set the folder before `host::start`. Build `idn-codec`
as the component guides say (`cargo build --release -p idn-ffmpeg --bins --features gpu,sound`)
and ship it with FFmpeg's shared libraries where it loads them: `lib/` beside `bin/` on
Linux (docs/LINUX-COMPONENTS.md), the DLLs beside it on Windows
(docs/WINDOWS-COMPONENTS.md). Without it, Voice says "needs idn-codec on this machine"
for those channels; the rest of Voice works. The helpers IDN starts by name can run from
your own executable instead (section 6).

**Memory over days (Linux).** IDN's own programs call `idn_common::memory::tune()` first
thing in `main`: it keeps glibc's allocator from holding on to freed memory (a fixed
mmap threshold and at most 4 arenas). A program that hosts IDN's parts for days should do
the same, before it starts any thread. Without it, memory grows with each thread that
allocates. One lab run of a hosted Node stopped and started 50 times grew by about
0.8 MB a round with glibc's defaults, and stayed nearly flat with one arena. Elsewhere
than Linux with glibc it does nothing.

**Thread names.** The threads the libraries start themselves are named `idn-…`, for
example `idn-site-link`, `idn-site-events`, `idn-sm-link-stop`, `idn-mixer-clock`,
`idn-mixer-plugins`, `idn-node-host` and `idn-node`. A Site Manager whose database stays
held after `stop` logs the thread names it sees.

**Calls that block.** Run these on a plain thread or with `spawn_blocking`, never on an
async worker:

| Part | Calls |
|---|---|
| Site Manager | `host::start`; `Handle::stop` (up to 15 s for the database); `events_wait`; `join_own_site` (up to 15 s); `backup`, `stage_restore`, `backup_stopped` (files and key derivation); `run`, `run_from`. |
| Mixing desk | `Console::start`; dropping the `Console`; `wait_change`; `latency_test`; `spectrum`; `routing` and `route`. |
| IDN Node | `host::start` (returns once the Node is up); `Handle::stop`; the link's `enrol`, `request`, `send_*`. |

## 6. Helpers in your own executable

Some parts start a helper of IDN's and talk to it: the mixing desk its plugin host, the
Node's service on Windows the session agent, the Node and the session agent `idn` for
their services, and the Node's SQL module the Node program for its workers; the Node's
`service install` registers the Node program as the machine's service. By default each
helper is a program of its own, found by name in IDN's programs folder (then on the
`PATH`). A product that ships one executable can carry the helpers in it.

`idn_common::paths::set_helper_program(program, before)` sets this once, before any part
of IDN starts. From then on every helper `NAME` is started as

```text
your-program your-args… NAME helper-args…
```

`before` is `your-args…`. Your program reads them first, then the helper's name, and
runs that helper's call with the rest. The helpers started this way get
`IDN_HELPER_PROGRAM` and `IDN_HELPER_ARGS` in their environment, so the helpers they
start in turn are found the same way. With nothing set, nothing changes.

A helper started by something other than IDN (a Linux autostart entry, a script, the
system's service manager) gets neither. So call `set_helper_program` first, before the
check for the helper's name, as below; or set `IDN_HELPER_PROGRAM` and `IDN_HELPER_ARGS`
(a JSON list) in that entry. The Node's service is such a helper: `your-program
your-args… idn-node service install` (or `idn_node::service::install()` called in your
program) registers `your-program your-args… idn-node run` (Linux; the unit also sets the
two variables) or `… idn-node service` (Windows), and the system starts it.

```rust
fn main() -> std::process::ExitCode {
    // First: the helpers this process starts are this program too, also in a helper's
    // process that the system started.
    let me = std::env::current_exe().expect("this program");
    idn_common::paths::set_helper_program(me, vec!["--idn-helper".into()]);
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--idn-helper") {
        let name = args.next().unwrap_or_default();
        return match name.as_str() {
            "idn-plugin-host" => idn_plugin_host::main_with(args),
            "idn-session" => idn_node::session_program::main_with(args),
            "idn" => idn_cli::main_at(3),
            "idn-node" => idn_node::program::main_at(3),
            // … one line for each helper below.
            _ => std::process::ExitCode::from(2),
        };
    }
    // … then start the parts of IDN.
    std::process::ExitCode::SUCCESS
}
```

| Helper `NAME` | The call to run (its arguments without the program's name) |
|---|---|
| `idn-plugin-host` | `idn_plugin_host::main_with(args)` |
| `idn-session` | `idn_node::session_program::main_with(args)` |
| `idn-switcher` | `idn_switcher::program::main_with(args)` |
| `idn-display` | `idn_display::main_with(args)` |
| `idn-aoip` | `idn_aoip::main_with(args)` |
| `idn` | `idn_cli::main_at(3)`: its tools read the process's own arguments, so it takes how many come before `idn`'s (the program, your one flag and the name: 3) |
| `idn-node` | `idn_node::program::main_at(3)`: the same, for the Node program (its service with `run` or `service`, its commands, the SQL module's worker with `sql-worker`, the polkit rule's `polkit-check`) |

A whole program of this kind, with a Node in it, is
`media/idn-cli/examples/helper_host.rs`.

Each call returns the helper's exit code. `IDN_PLUGIN_HOST`, or a desk's own
`plugin_host` path, still names the plugin host program to run as it is.

`idn-codec` stays a program of its own: ship it as the component guides say.

The captions worker is not started by name. With a helper program set, the captions
engine starts that program as its worker (with the worker's own first argument, not
`your-args…`): call `idn_captions::worker::serve_if_asked()` as the very first line of
`main`, before `set_helper_program` and before any thread is started. It returns at once
when the process is not a worker.

The SQL module's ODBC is a feature of the `idn-node` crate off Windows (`odbc`, linking
unixODBC's `libodbc`): turn it on in the program that carries the Node, or its SQL
workers answer "this build has no ODBC". Windows always has it.

A Node run inside your program with `idn_node::host::start` and no helper program set
starts the SQL module's workers from the program `idn-node` in IDN's programs folder.

**A helper is always a process of its own.** Never run a helper's call inside the process
that needs it, nor on a thread of your program's: run it only in the process started for
it, as above. A plugin that crashes then takes down the plugin host's process, not the
desk; the desk plays that sound dry and starts the host again. The calls also take over
what belongs to the whole process (the plugin host its standard output, the session
agent its log file).
