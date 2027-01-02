# Hosting IDN in your own program

This page is for a program that runs parts of IDN inside its own process: the Site
Manager, the mixing desk, the video switcher, or the IDN Node (and, on its own, a TV over
HDMI-CEC). It covers how each starts and stops, what its handle offers, backups, remote
access, and which calls block.

| Part | Crate | Entry point |
|---|---|---|
| Site Manager | `idn-site-manager` | `idn_site_manager::host::start(Config, say) -> io::Result<Handle>` |
| Mixing desk | `idn-mixer` | `idn_mixer::Console::start(ConsoleConfig) -> io::Result<Console>` |
| Video switcher | `idn-switcher` | `idn_switcher::service::Service::start(ServiceConfig) -> Result<Arc<Service>, String>` |
| IDN Node | `idn-node` | `idn_node::host::start(Config) -> io::Result<Handle>` |
| A TV over HDMI-CEC | `idn-cec` | `idn_cec::Tv::open(Which) -> Result<Tv, String>` |

The HTTP APIs, the push channels and every command body are in
[MEDIA-API.md](MEDIA-API.md). The protocol library itself (outputs, inputs, discovery) is
in [INTEGRATION.md](INTEGRATION.md). The examples below are short sketches, not complete
programs. Runnable ones are `media/idn-mixer/examples/desk_integration.rs`,
`media/idn-node/examples/hosted_link.rs` and, for a Site Manager and a Node in one program,
`media/idn-node/examples/hosted_site.rs`.

## 1. Hosting the Site Manager

`idn_site_manager::host` runs the site authority, the discovery server, the Site
Manager's HTTPS API, the mDNS announcement, the site's events and, if you ask for it, the
link component, all in your process.

```rust
pub fn start(cfg: Config, say: impl Fn(String) + Send + Sync + 'static) -> io::Result<Handle>
```

`say` gets the lines the program would print: what it did, and the authority's events
(join requests, approvals, refusals).

**Cargo features.** The crate builds with the store in a file. `postgres` adds the Postgres
store (without it an `IDN_STORE` that names a database, or a `store.at` that does, is refused).
`transcripts` adds Voice's transcripts in this process (it needs a C++ compiler and CMake).

### `Config`

`Config` has no `Default`: `Config::new(dir)` is one with nothing more asked for (no API, no
link component, no Voice), and `Config { api_port: Some(29202), ..Config::new(dir) }` gives the
rest. A field added in a later version then needs no change in your program.

| Field | Type | What it does |
|---|---|---|
| `dir` | `PathBuf` | The Site Manager's folder: the site's keys, users, templates, audit, saved routes. |
| `passphrase` | `Option<String>` | The site's passphrase: any machine that knows it joins by itself, with no window, code or person asked. `None`: machines need a code, a token or approval. It does not encrypt the site's keys: those are protected by the folder's permissions alone, with or without it. At least 8 characters (a shorter one fails the start), because someone listening on the network can try words against it at their leisure. After a machine is removed from the site it lets nobody in until it is changed (`status.site.passphrase_join`). |
| `discovery_port` | `u16` | The discovery server's port (`idn_open_protocol::discovery::ds::DEFAULT_PORT`, 5959). `Handle::discovery_port()` says the port bound. |
| `discovery_public` | `Vec<SocketAddr>` | Where machines reach the discovery server besides this machine's own addresses: a container's published port, an address forwarded here. A machine follows the site to an address announced on its network only when it is the Site Manager's own or one of these. The program reads it from `IDN_DISCOVERY_PUBLIC`; empty: none. |
| `api_port` | `Option<u16>` | The HTTPS API (`idn_site_manager::PANEL_PORT`, 29202). `None`: no API. `Some(0)`: a free port. No other port is ever tried. |
| `announce` | `bool` | Announce the site on mDNS. |
| `open_new_site` | `Option<Duration>` | A site with no machines yet opens its window for machines this long at the start. |
| `password` | `Option<String>` | The site password, set at the start. One that is refused (too short) is logged; the site keeps its own. It replaces a stored one that can't be read. |
| `restored` | `bool` | A backup was put in the folder just before. This machine's certificate is made from the restored keys for its Node. |
| `host` | `Option<(String, String)>` | This machine for that certificate: its device key's SPKI (hex) and its name. `None`: read from `IDN_SITE_HOST_SPKI` / `IDN_SITE_HOST_NAME`. |
| `node` | `Option<String>` | The endpoint of this machine's Node, when it isn't where programs look by themselves (a Node in the same program): the `IDN_NODE` of the programs the Site Manager runs. `None`: as the environment says. |
| `voice` | `bool` | IDN Voice (§SM.12): its HTTPS on `IDN_VOICE_HTTPS` (default: the API's port + 1, so 29203 beside the default 29202, and 29203 without the API; `off`: none), and at `/voice` on the link's HTTP port when the link runs. |
| `voice_elsewhere` | `bool` | With `voice` or `messaging` on: Voice runs in the program `idn-voice-server` on the same folder ("Voice in a program of its own" below). |
| `voice_https` | `Option<Option<SocketAddr>>` | Voice's HTTPS address in place of `IDN_VOICE_HTTPS`: `Some(None)` none, `Some(Some(addr))` that one, `None` as `voice` says. |
| `messaging` | `Option<bool>` | Text messages in IDN Voice. `None`: as `voice`. `Some(true)` with `voice` off: Voice runs with messages alone ("Voice and messaging" below). |
| `programs_dir` | `Option<PathBuf>` | IDN's programs folder (`idn-codec`, `rclone`) when it isn't your program's own; one a process, set before Voice looks. The same as a hosted Node's. Another than is set already, or one that isn't there, fails the start (one that wasn't there isn't kept: start again with the right one). |
| `log_name` | `Option<String>` | The name its log lines start with (`[name] …`), with or without the link component. `None`: the link component's `log_name`, when it has one. |
| `link` | `Option<LinkComponent>` | The link component (§SM.2.5): machines from outside, and the `/api/…` API on HTTP. `None`: none. |

`LinkComponent` has three fields (`LinkComponent::new(http, api_key)`: `server` by default):

- `http: SocketAddr`: the HTTP address (`/healthz`, `/idn/link`, `/api/…`, `/mqtt`,
  `/voice`). This is what a tunnel points at. The program's default is `0.0.0.0:8080`.
- `api_key: String`: the application's key for `/api/…` (`Authorization: Bearer …`). A
  blank one is refused: the link doesn't run, and `link_error()` says so.
  `idn_site_manager::link::api_key(dir, log_name)` gives `IDN_API_KEY`, or else the key
  kept in `<dir>/api.key` (made the first time; that line in the log after `log_name`,
  the link server's `Config::log_name`, when there is one).
- `server: idn_site_manager::link::server::Config`: the settings of the link part, in
  groups (each has its own `Default`, so `Config { door, ..Default::default() }` is a
  whole one):
  - `door: Door`: the UDP port for QUIC links (`Door::Own(addr)`; `Door::Shared(door)`:
    one several Site Managers in the process share, see below; `Door::None`: WebSocket
    only);
  - `listen: Listen`: `public_urls` (the addresses tokens give machines:
    `idn://HOST:PORT`, `wss://HOST/idn/link` or `ws://…`; any other is refused), `mqtt` (the
    broker's TCP port), `mqtt_commands`, `http`, `discovery`;
  - `off_site: OffSite`: how machines off the site reach the door: `quic_public`,
    `stun`, `portmap`, `portmap_gateway`, `ddns`, `tunnel`, `cloudflared`;
  - `link: LinkLimits`: `timings`, `per_address`, `ipv6_block`, `sample`, `test_mb`,
    `test_time`, `test_busy_kbps`, `services`, `stream_max`, `stream_idle`;
  - `inbox: InboxLimits`: `max_items`, `max_mb`, `dead_max_per_machine`,
    `dead_max_age`, `downlink_retry`, `downlink_tries`, `tokens_kept`, `voice_notices`
    (Voice's live notices held for the event stream's reader), `requests_max`,
    `values_max` and `seen_max` (one machine's requests waiting for an answer, its retained
    values, and the ids of its items kept for a day to tell a repeat by);
  - `files: FileLimits`: `max_gb`, `store_max_gb`, `machine_share` (percent of the store
    one machine's files and offers may hold), `rate`, `fetches`, and the file
    index's `index_still`, `index_rewalk`, `index_names`, `index_changed`,
    `index_watch`;
  - `store: StoreAt`: `at` (an `idn_store::Backend`: `Backend::from_env(file)`, or with the
    `postgres` feature `Backend::Postgres(PgConfig::new(url, schema)?)`) and `schema`, where the site's store is kept when the program
    names it (else as `IDN_STORE` says). It is the store of the whole Site Manager, not of
    the link alone. In a file it is the folder's `site.redb`: another file is refused;
  - `voice_recordings: VoiceRecordings`: where Voice's recordings are kept (below);
  - `storage_folders: Vec<PathBuf>` and `storage_raw_rclone: bool`: what a storage location
    made over an endpoint's HTTP API may be (below, "Storage locations of an embedded Site
    Manager");
  - `data_dir`, `log_name`, `node`, `endpoint` (an application's own endpoint) and
    `snapshot_dirs`.

  Its `data_dir` is always the Site Manager's, whatever you put there, and the site's
  store, authority and users are shared with it. `node` counts only where `Config::node`
  says nothing, and `listen.discovery` is always this Site Manager's own discovery server.
  `endpoint` is for `link::server::SiteManager::start`: `host::start` refuses one. `Default` gives no listeners and the
  default timings. `link_from_env()` fills it from `IDN_QUIC_PUBLIC` (public
  `host:port` addresses, comma separated), `IDN_STUN`, `IDN_PORTMAP`, the tunnel's
  `IDN_TUNNEL…` and the rest (its doc comment lists them); not from `IDN_PUBLIC_URLS` nor `IDN_QUIC`: give
  `listen.public_urls` and `door` yourself. Every range is checked each
  time the Site Manager starts, whoever set the value (the environment, a host, a tenants
  file); with one out of range the link doesn't run, and `link_error()` names the field
  (`inbox.max_items: 0: items, 1 to …`).

**Voice and messaging.** IDN Voice runs when `voice` or `messaging` is on, in `host::Config`,
in an endpoint's `SidecarOptions`, in the Node.js binding's options and as `IDN_VOICE` and
`IDN_MESSAGING`:

| Given | At the first start |
|---|---|
| neither, or both off | Voice isn't run |
| `voice` on | voice and messaging on |
| `messaging` on alone | messaging only |
| `voice` on, `messaging` off | voice only |

They set the site's switches `voice_on` and `messaging_on` (docs/VOICE-CLIENT.md §11,
"Switches"). At a later start an option counts only where it differs from the one Voice last
started with, so a switch changed while it ran outlives a restart with the same options; a
start without Voice doesn't count as one. To change them while it runs, both off included:
`Handle::set_voice_features(voice, messaging, data, by)`, an endpoint's
`SiteManager::set_voice_features`, the binding's `setFeatures({ voice, messaging, data })`, or
`POST /voice/api/settings`. What isn't given stays; the answer is all as they are now.
With Voice in a program of its own the options are still the Site Manager's: that program takes
them from it when either starts, by the same rule.
`data` is app data's switch (`data_on`, on by default; below): it has no option at the start.
Audited as `voice.settings`; refused with `not_running` while Voice isn't running, and with
`conflict` while the site's Voice settings can't be read. From async Rust, call it on a
blocking thread. `voice_info()`, `GET /api/v1/voice` and the health say them as `features`.

**Voice in a program of its own.** With `voice_elsewhere: true` beside `voice: true`
(`host::Config`, `SidecarOptions`; the binding's `voice: 'elsewhere'`; `IDN_VOICE=elsewhere` for
the program), the Site Manager doesn't run Voice: the program `idn-voice-server` does, started on
the same folder by the same account, or your own program with `idn_voice_server::run`. Talks,
calls and phones then stay while the Site Manager restarts. It answers what that program asks of
the site (on a loopback port of its own, with a key it writes to `voice/host.key`), passes on what
comes under its own `/voice` (the API and WebSockets, the credential unchanged), and tells phones
where Voice is: `GET /api/v1/voice` and `voice_info()` have `elsewhere: true`, and `local`, the
address on this machine whose `/api/…` takes the site's API key. `{"enabled": false, "elsewhere":
true}` until that program has said where it is; after that the last it said, over restarts.
`set_voice_features`, `set_voice_origins`, `voice_sessions` and app data work as with Voice in the
same process. While the Voice server doesn't answer, these and `/voice` are refused with
`not_reached` (503). `voice_https`, `voice_recordings` and the door aren't Voice's then: its
settings are `idn-voice-server`'s
([core/idn-voice-server/README.md](../core/idn-voice-server/README.md), with what goes on while
the Site Manager is away, backups, and what isn't there yet). One Voice server runs on a folder: a
second one there ends with an error and changes nothing.

A Voice server that is stopped says of each session that it ended. One that was killed, or whose
machine lost its power, can't: your program hears no `ended` for the sessions of before, and the
new one's session numbers begin at 1 again, so a number may name somebody else. When Voice is back
(`voice_elsewhere.reached` is true again, or the event `voice_failed` with `part: "away"` comes with
`over`), read `voice_sessions` (`voiceSessions()`) again and take that for all there are. The site's
retained `presence` on MQTT stays as it was before until the new one has written its own.

**App data on Voice's connection.** The host's program and a signed-in person's app can
exchange small texts of their own on the connection the app has to Voice. The engine doesn't
read, log or store them. It works while Voice runs, with voice and messaging both switched off
too; the site's switch is `data_on`, the limits are Voice settings (`data_max_bytes`,
`data_per_min`, `data_timeout_s`, `data_keep_s`, `data_keep_count`, `data_keep_bytes`,
`data_state_s`: VOICE-CLIENT.md §11).

- **A request of the app** comes on the endpoint's event stream (the binding's `stream()`,
  `SiteManager::event_pump` in Rust) as `{"msg": "voice", "type": "voice.data", "body":
  {request, id, from: {key, session, name}, topic, payload}}`. `from` is told by the engine
  from the session's sign-in, never by the app. The program answers with `answerData(request,
  status, payload)` (`answer_data`), `status` a word of its own. The app is told `timeout`
  when no answer came in `data_timeout_s` (10 s), and a later answer is refused `not_found`;
  `not_running` at once when no stream is open; `too_many` when 4096 requests wait or the
  reader has left half its room for notices (`inbox.voice_notices`) unread.
- **A push of the program**: `sendData(keys, topic, payload)` (`send_data`) to every session
  of those people connected now. It answers `sessions`, how many it was handed to, `push`, its id,
  and `kept`, for how many apps away now it is kept. An app on one of IDN's client libraries
  acknowledges each push; until it does the push is kept in memory, 60 s at most (`data_keep_s`),
  and sent again once the app is back after a lost link.
- **What became of a push**: a `voice.data_delivered` notice `{push, key, session, state}` for
  each session it was for, `state` `delivered`, `not_in_time` or `no_ack` (a client that doesn't
  acknowledge); or asked for, `dataState(push)` (`data_state`), for five minutes
  (`data_state_s`), `waiting` among them. Notices are left out while half the reader's room is
  unread: ask then.
- **Who is there**: `voiceSessions()` (`voice_sessions`), then `voice.session` notices
  `{what, key, session, name}`, `what` `started`, `resumed` or `ended`. A program that starts
  opens its stream first and reads the sessions after the stream's hello.
- **Over HTTP**: an application that reads the endpoint's stream there (`GET /api/stream`)
  answers with `POST /api/voice/data/{request}/answer`, pushes with `POST /api/voice/data`, asks
  what became of a push with `GET /api/voice/push/{push}` and lists the sessions with
  `GET /api/voice/sessions`, with the API key: the same checks and
  refusals (MEDIA-API.md §5, "App data on Voice's connection"). The stream takes no answers.

Everything is at most once and nothing is stored: no such notice is journaled, sent again to a
stream that connects later, audited, published on the broker or in a backup. An app told
`timeout` can't know whether its request was handled. It asks again with the same `id`; the
engine doesn't remove repeats, so the program does, by that id. A push `not_in_time` may have
arrived all the same, and pushes kept are gone when Voice is started again: one that must arrive
has an id of the program's own in its payload, and is sent again until it is `delivered` or the
app says it has it.

A whole Site Manager (`Handle`) has `send_data`, `data_state`, `voice_sessions` and `answer_data` too; its
requests come to a reader of its link component (`Handle::link()`, `event_pump`).

**The store in the health.** `GET /api/health` is answered within about half a second
whatever the database does, so a check with a limit of a few seconds tells a program that is
dead from one whose database is away. `store.failing_since_ms` says since when the store, or the
MQTT broker's, doesn't work (ms; null while it does): its database gives no answer, or its reads
or writes fail, on redb too (a full disk). With the state in Postgres,
`store.files_behind_since_ms` says since when the database's copy of the state folder isn't up to
date (null while it is) and `store.files_behind` how many files it is known to lack; the event
`store_files_behind` tells of it after two minutes, and the log names the files. A new container
started then would come up without them. Figures read from the store
that aren't there in time are the last ones read; those that can't be read are null
(`inbox_waiting`, `inbox_oldest_age_ms`), and `machines` keeps counting those last known.
`ok` is about the program alone: it stays true while only the database is away.

What happens meanwhile (a machine going offline, say) is written to the event journal, in
order, once the database is back. Until then up to 10,000 events are held in memory and in
`events-late.json` in the state folder, so a restart loses none; a request's payload is left
out of the file. Only a host whose state folder doesn't last loses them with it.

A database that is gone without a word (its packets lost, its server frozen) is noticed in
about 8 to 11 s: a call that has waited `IDN_STORE_ANSWER_TIMEOUT` (5 s) has the server asked, over
a connection of its own and before any sign-in, whether it is there, and 3 s without an answer
mean it isn't. Every call waiting then fails with the same database error, the ones after it at
once, and the server is asked again every second at most until it answers. A server that does
answer is only slow, and its statement is waited for (up to `IDN_STORE_STATEMENT_TIMEOUT` for a
writer's). The connections themselves have TCP keepalives (idle 5 s, every 2 s, 3 tries) and a
TCP user timeout of 10 s where the URL sets none.

**Connections to Postgres.** Each store (the Site Manager's, its Voice's, each tenant's) has one
connection that writes, open for good: it holds the lock on the store's schema. Reads go over
connections that the stores of one process share when they connect to the same database with the
same settings (address, database, user and password, TLS, options, application name, and the
switches here): `IDN_STORE_POOL` at the most, 8 by default. One of them stays open, the others are
opened as reads need them at once and closed after `IDN_STORE_READER_IDLE` unused. So budget
**the number of stores + 8** for a process: 16 tenants, each with Voice, are 32 stores, 33
connections at rest and 40 at the most. A read made inside another read or a write while all are
busy has a connection of its own, closed as it ends: leave a few spare. One store never has the
last connection of the pool, so a long read of one tenant's doesn't stop the others. A read that
finds none free waits, in turn, as long as a statement may run (`IDN_STORE_STATEMENT_TIMEOUT`; 60 s
when that is 0), then fails: raise `IDN_STORE_POOL` if the log or the health shows that. A pooler
in between must pool by session. With `IDN_STORE_POOL=0` each store has its own readers: two
connections at rest and six at the most for each store.

**Voice in the health.** `GET /api/health` has `voice_error`: `not_started` when the Voice asked
for couldn't start, `https_off` when it runs without the HTTPS port asked for, `link_off` when it
runs without IDN's link on the site's door, else null (the log says why). The last two are tried
again, 2 s to a minute apart, until they are there. A Voice that couldn't start is tried again too,
5 s to 5 minutes apart: `voice_retry_at_ms` says when next (ms since 1970; null while a try is under
way). It stays null when trying again can't help: a setting is wrong, or Voice's database is damaged;
put that right and start the Site Manager again. Meanwhile `/voice` and the calls that need Voice
answer `not_running`. With Voice in a program of its own these are what that program says of itself,
and there is one more, `voice_away`: it was there once and isn't heard for
`IDN_VOICE_SERVER_AWAY_S` seconds (30). `voice_elsewhere` is `{reached, heard_ms}` then (null
otherwise): whether it is heard now, and when it last was. It has `voice` (null while Voice isn't
running, or isn't heard),
whatever the recordings' store: `features` (`voice`, `messaging`, `data`: what is on for the site), `store` (`waiting`: messages, recordings' entries and SOS
records not written yet; `failing_since_ms`: since when writing fails, or the recordings' disk
doesn't answer, null while both work;
`lost`: entries and SOS records lost since the start), `settings_unread` (true while the
site's Voice settings can't be read: Voice runs on the defaults and removes no recording by
itself), `records_unread` (messages, recordings' entries, SOS records, notes and listens that
can't be read, damaged or written by a newer version, at the retention's last look: it leaves
them where they are, whatever their age), `set_aside` (`files`, `bytes`: recordings' files that
can't be listed (no entry and no note beside them), in `voice/rec/unlisted/`, each deleted for good once it was there for the site's
`keep_days`; `moved`: those moved there at this start), `recordings_cut_short`
(recordings whose sound ends before their talk did, since the start: files the disk didn't
take whole or in time, those that reached 16 MB, and those a killed program left, listed at
this start) and `problems`, what is wrong now
(empty: nothing), each `{problem, level, text}`:

| `problem` | `level` | When |
|---|---|---|
| `voice_store_failing` | `error` | writing to Voice's store fails now |
| `voice_entries_lost` | `error` | `store.lost` isn't 0 |
| `voice_settings_unread` | `warning` | `settings_unread` |
| `voice_records_unread` | `warning` | `records_unread` isn't 0 |
| `voice_files_set_aside` | `warning` | `set_aside.files` isn't 0: put back what you want to keep before the site's `keep_days` are over |
| `voice_guests_unrecorded` | `warning` | guests' talk isn't recorded any more today where a limit on it is reached (`text` names the settings: `guest_record_all_min`, `guest_record_channel_min`, `guest_record_session_min`); gone when the day they are counted over is up |
| `disk_low` | `warning`, `error` | the disk of `voice/rec/` is almost full: a warning under 5 GB or 5%, an error under 1 GB, until over 10 GB and 10% are free. Looked at from Voice's start, the disk asked about once a minute, while voice is on for the site; also with a storage location, as each recording is written there first. Has `path` (the folder), `free_gb` and `free_bytes` too |

No error's text is in it (a store's may name its database): Voice's `GET /api/status` and
the log have that.

**Where Voice's recordings are kept.** `server.voice_recordings.store` is one of:

- `RecordingsStore::Database` (the default): files in `<dir>/voice/rec/`, copied into the
  store with the other state files (with a Postgres store; on redb the folder is the
  store);
- `RecordingsStore::Location(RecordingsLocation)`: a storage location of this Site
  Manager's (docs/MEDIA-API.md, "Storage locations"): a folder on this machine or on a
  mounted share, an S3-compatible store, an SMB share, a Google Drive or any other rclone
  remote. `RecordingsLocation` has `location` (its id), `folder` (the folder in it; default
  `voice`, `""` its top), `site` (the files' site part; `None`: the site CA's fingerprint's
  first 16 hex digits) and the sender's `uploads` (at once, default 2), `retry_min` (5 s),
  `retry_max` (5 min), `timeout` (one recording, 120 s) and `delete_tries` (3: a store with
  versioning or an object lock may refuse a removal; after the last try the file is left
  there, counted in the health's `delete_failed`; a location out of reach, or one
  that refuses the sign-in, isn't counted as a try: the removal is owed, `delete_waiting`,
  until it is done).

  Each recording is sent as an Ogg Opus file once its talk ended, and its file here removed
  once the location has it whole: plain `.opus` files, readable without IDN. While the
  location can't be reached, isn't set up yet, or transfers are paused (`storage.live`),
  recordings wait in the folder and are tried again (after a restart too). Removing a
  recording or its retention removes its file there too. Changing the store later leaves
  recordings where they are: each notes its location and folder, and is played and removed
  there as long as that location is in the list. Those made with `Database` stay files in
  `<dir>/voice/rec/`, and a Postgres store goes on keeping its copy of them until they are
  removed, as it does of recordings waiting to be sent: a host without a lasting state folder
  gets them back at its next start. A talk still being recorded isn't copied while the store is
  a location (it is with `Database`). (Recordings of a version that didn't note
  it: start once with the store set to each location and folder they were made in.) docs/VOICE-CLIENT.md §10 has the names and the rest.

  The address, the sign-in and the speed limit are the location's, set once and shared with
  whatever else uses that location. A location changed while Voice runs is followed with no restart.

`GET /api/health` says how it goes in `voice_recordings`: `store` (`database` or
`location`), `location` (its id) and `state` (how the location does, whatever uses it: `ok`,
`refused`, `not_mounted`…, or `no_location` until one with that id is added; both null for the
database), `waiting`, `waiting_bytes`,
`last_error`, `uploaded`, `delete_failed`, `delete_waiting`. An outage is told once by the location's own events,
`storage_location_failed`, at its end with `over: true`.

`Config::check()` refuses a `location` store that names none, a folder that isn't a plain
path and a number out of range, naming the field (`voice_recordings.location: …`). Whether
the location is there is not asked: it may be added later. `link_from_env()` reads
`IDN_VOICE_REC_STORE` (`database`, `location`), `IDN_VOICE_REC_LOCATION`, `_FOLDER` (`/`: the
location's top), `_SITE`, `_UPLOADS`, `_RETRY_MIN_S`, `_RETRY_MAX_S`, `_TIMEOUT_S` and
`_DELETE_TRIES`. A Site Manager without the link component reads the same variables. The
Node.js binding takes the same as `voiceRecordings` (`{ store: 'location', location, folder,
site, uploads, retryMinS, retryMaxS, timeoutS, deleteTries }`, and `transcripts:
{ modelsDir, worker, inProcess, threads }` for transcripts on request; a Site Manager
program reads the same from `IDN_VOICE_TRANSCRIPT_MODELS`, `_WORKER`, `_IN_PROCESS` and
`_THREADS`, which the binding does not read; the models' folder is left out of a Postgres
store's copy of the state folder), checked by its
constructor.

**What an endpoint doesn't run.** An application's own endpoint (the Node.js binding's, or
`Config::endpoint`) is the link part alone: it makes no scheduled site backups, no cloud copies
and no cloud restores, so it has no status of them. Those are the whole Site Manager's
(`Handle::backups_status()`, `Handle::restore_status()`). An endpoint's own are `snapshot()`,
`restoreSnapshot()` and `markRestored()`, and its storage locations (below).
A snapshot put back over a state folder that isn't empty (`restoreSnapshot()` with `replace`, or
`idn-site-manager restore-snapshot DIR --replace`) deletes nothing: what is there is moved into
`restore-pending.before-DATE-TIME` in that folder (in it, as the folder may be a volume of its own),
but for `backups/` and Voice's recordings that the snapshot doesn't hold, which stay. A copy that
fails puts it all back. Delete the folder set aside once the site runs as it should: it holds the
site's keys, and no backup or snapshot takes it in. There must be room for the snapshot beside it.
A snapshot holds no machine revoked after it was made: see "Revocations after a restore" below. An
application that keeps its own list of revoked machines applies the whole of it after every restore
(`POST /api/revocations/apply`).

**Storage locations of an embedded Site Manager.** One with the LAN API has the `storage.…`
commands. One that hands its inbox to the event stream (a sidecar, the Node.js binding) has
them on its link server: `GET /api/storage` (`{locations, live, worst}`), `POST /api/storage
{name, remote, limit?, id?}` → `{ok, id, location}`, `PUT /api/storage/{id} {name?, remote?,
limit?, moved?}`, `DELETE /api/storage/{id}` (refused while something uses it; `?force=true`:
removed all the same, unless a transfer to or from it is under way) and `POST
/api/storage/{id}/test`; changes and tests for admins. The binding's `storageLocations`,
`addStorageLocation`, `changeStorageLocation`, `removeStorageLocation` and
`testStorageLocation` are these. The locations are this machine's; sign-ins are write-only.
In a change's `remote`, a setting left out stays and `null` clears it (a folder's `mount`, a
share's `domain`); another user or another server needs its sign-in given with it
(docs/MEDIA-API.md, "Storage locations"). A `remote` that is another place (another folder, bucket, share or host) is refused while
something uses the location, unless `moved` is `true` (it must be `true` or `false`); a new sign-in is
always taken.

An admin of an endpoint may be a tenant's, who must not reach your machine's files. Over this
API, whoever calls (your API key too), a location is held to two settings of the host's:

| `server::Config` | Node.js binding | Environment; in a tenants file, each tenant's own | Default |
|---|---|---|---|
| `storage_folders` | `storageFolders` | `IDN_STORAGE_FOLDERS` (comma separated); `storage_folders` | none: no location of kind `folder` |
| `storage_raw_rclone` | `storageRawRclone` | `IDN_STORAGE_RAW_RCLONE`; `storage_raw_rclone` | off: none of kind `rclone` |

A folder must end inside one of `storage_folders` once every link and `..` in its path is
followed, and so must a `ca` file an S3 location names; what isn't allowed is answered 403, and so is
a network path (`\\server\share`) and a folder the Site Manager can't look into. A folder of
`storage_folders` may be one still to be made. Give
full paths, each tenant's its own, that only the Site Manager writes to, and never one its state
folder is in. A location you made elsewhere stays usable, and an admin may rename it. Your
program's own calls are held to neither: `addStorageLocation` and `changeStorageLocation` in the
binding (its `request()` and `requestRaw()` are held to them, so tenants' requests can be passed
on), `idn_storage::Storage` or a request with `link::http::HostCall` in its extensions in Rust,
and the `storage.…` commands of a Site Manager with the LAN API.

**A machine of the site can obtain the sign-in of any of the site's locations.** Each machine
says itself which locations its features use, and is sent those with their sign-ins; the Site
Manager can't tell a wrong word from a right one. Give a location that only one machine may use
the scope `machine`: no other is ever sent it.

Two ways to set the recordings up: add the location, keep its `id`, start with it; or start
with an `id` of your own and add the location with that `id` afterwards.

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
use idn_site_manager::link::server::{Door, Listen, OffSite};

let http: std::net::SocketAddr = "0.0.0.0:8080".parse().unwrap();
let link = LinkComponent {
    http,
    api_key: idn_site_manager::link::api_key(&dir, None)?,
    server: idn_site_manager::link::server::Config {
        // The machines' UDP port. Without it they link over the WebSocket alone.
        door: Door::Own("0.0.0.0:29206".parse().unwrap()),
        listen: Listen {
            http: Some(http), // a quick tunnel reaches this address
            // Where machines find the site: what a token tells them. With none, and no
            // tunnel whose address is known, making a token is refused (`conflict`).
            public_urls: vec!["wss://site.example.org/idn/link".into()],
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
        api_port: Some(idn_site_manager::PANEL_PORT),
        voice: true,
        link: Some(link),
        ..Config::new(&dir)
    },
    // (Not `eprintln!`, which panics when standard error can't be written.)
    |line| idn_open_protocol::log::to_stderr(&format!("site manager: {line}")),
)?;
let api_error = site.api_error().map(str::to_owned);
let link_error = site.link_error().map(str::to_owned);
for why in [api_error, link_error, site.voice_error()].into_iter().flatten() {
    // The site runs without that part: show `why`.
}
```

**What fails the start, and what doesn't.** `start` returns `Err` when the folder or its
store can't be opened (`in_use`: another Site Manager has it), when the discovery port can't
be bound, when `IDN_TOKENS_PER_USER` is out of range, when `programs_dir` isn't there or
another is set in the process, when the link component's `endpoint` is set or its `store.at`
is another file, or when Voice's recordings are to go to a storage location and
`IDN_VOICE_REC_LOCATION` names none (without the link component). When the API's port is taken, `start` still
succeeds: the site runs without its API, `Handle::api()` is `None` and
`Handle::api_error()` says why. When the link component can't start (a setting out of range, a blank API key) or can't bind its
HTTP port, `start` is `Ok`, the link doesn't run and `Handle::link_error()` says why. When the Voice asked for doesn't start, or runs
without its HTTPS port or IDN's link, `Handle::voice_error()` says why, and the event `voice_failed`;
each is tried again until it is there (`Handle::voice_retry_at_ms()`: when a Voice that didn't start
is), but for a Voice with a wrong setting or a damaged database, which waits for the next start of the
Site Manager. The Site Manager's TCP ports are tried
for 2 s, so one just let go of by a program that stopped is taken; the site's MQTT port is tried
again for as long as MQTT is on (`error` in its settings says why meanwhile).

**A site that was set up before** is started with `host::start_existing(Config, say)`, the same
but for one thing: with no site in the folder nor in the database it makes none, and refuses. A
folder whose disk isn't mounted yet looks like a new one, and `host::start` makes a new site
there, with keys none of your machines know. `Handle::new_site()` says whether this start made
the site; the log says it too.

### `Handle`

| Method | What it gives |
|---|---|
| `authority()` | The site authority: machines, approvals, options, keys (`idn_authority::Authority`). |
| `settings()` | The site's one settings store (§SM.5.4): options, module files, templates. |
| `new_site()`, `voice_error()`, `voice_retry_at_ms()` | Whether this start made the site; why Voice doesn't run, or has no HTTPS port or link now (`Option<String>`); when a Voice that couldn't start is tried again (Unix ms). |
| `discovery_port()`, `api()`, `api_error()` | The ports bound. `api()` is `Some((port, certificate SHA-256))`. |
| `link()`, `link_http()`, `link_error()` | The link component's Site Manager side (machines, tokens, inbox, broker) and its HTTP address. |
| `events(since)`, `events_wait(since, timeout)` | The site's typed events after place `since`, as `SiteEvents { events, next, missed }`: at most the newest 500 (`IDN_EVENTS_PAGE`), `missed` when there were more. `events_wait` waits up to `timeout` when there is none yet, and `stop` can't be called meanwhile. 100,000 are kept (`IDN_EVENTS_KEPT`): older ones by pages with `GET /api/v1/events/recent?after=&limit=`, or `link()`'s `journal_after(after, n)`. |
| `events_reader()` | An `EventsReader` for a thread of your own: its `wait(since, timeout)` is `events_wait`, and gives `None` once the Site Manager stops. |
| `device_health()` | `Vec<DeviceHealth>`: each machine, online and how (`trust`, `link`), last report, build, services, update, health values, `relay`, `attention`. A machine on the link alone: its build from its hello, `last_seen` when the link last heard from it, its services as its Node sends them there. |
| `run(user, &SiteCommand)`, `run_from(user, &Caller, &SiteCommand)` | A change made as `user`: their role is checked and it is audited as theirs. `run_from` adds the caller's address and client to the audit. Needs the API. |
| `cloud_status()` | The status's `cloud` part, as `GET /api/v1/status` has it (§SM.8.2): the settings (`location`: the storage location's id; `location_error`), `machine` (this machine's folder), `here` (this machine's own copy and its `jobs`, its programs' folders among them; null until it first ran), `machines` (each other machine by fingerprint: `online`, `folder`, its last `answer`, `at`), `now_at`, `copies`, `verify`, `rclone` (the rclone version IDN pins, as a text: not whether an rclone program is there; one that is needed and missing is said in the location's health). Needs the API. Changed with `run`: `SiteCommand::CloudBackup`, `CloudBackupNow`, `CloudBackupVerify`. |
| `backups_status()` | `{backups, cloud}`: those two parts of `GET /api/v1/status`, the scheduled site backups (§SM.8.1: the schedule, `passphrase_set`, the last run, `sent_at`, `unsent`, `files`) and what `cloud_status()` gives. A read: no user, nothing changed or audited. Needs the API (refused with `not_running` without). |
| `restore_status()` | The status's `cloud.restore`: `{site: {running, last}, machines: {FOLDER: {running, last}}}`, a restore or a look (a preview) under way and the last one ended. A read, as `backups_status()`. A new machine's list of copies and `take_place` are answered by `SiteCommand::RestoreSources` with no place given (a command: audited). |
| `issue_token(user, &TokenAud, scope, ttl)` | An engine token (§SM.3.5) for one of the host's users. No role is checked here. `ttl` at most 12 hours. Works without the API. |
| `verify_token(token, app)` | Checks a token for the host's own API (audience `app:<app>`): signature, audience, life, withdrawal. Gives `SiteToken` with its claims and the holder's role. |
| `join_own_site(dir, name, role)` | A service of the host on this machine joins the site, approved at once without a click. Waits up to 15 s. |
| `waiting()` | Everything that waits for a person's answer: machines asking to join, on the LAN or with a waiting enrolment token, and programs asking for a key. As `GET /api/v1/waiting`; needs no API. |
| `key_requests()`, `approve_key_request(…)`, `deny_key_request(…)` | Pairings relayed through another machine of the site (§N.42.3), with the PIN each client typed. Approving needs the API. |
| `api_keys()`, `withdraw_tokens(user)`, `set_password(p)` | Named API keys (needs the API); a user's tokens withdrawn; the site password (every API session ends). |
| `remote_access()`, `set_remote_access(ra)`, `reach()` | Off-site reach (§SM.17.2). `None` / `NotConnected` without the link component. |
| `voice_port()`, `voice_info()` | IDN Voice's HTTPS port, and the answer of `GET /api/v1/voice` for this machine, with or without the API. |
| `set_voice_features(voice, messaging, data, by)` | IDN Voice's three switches for the site changed while it runs ("Voice and messaging" above). |
| `set_voice_origins(origins, by)` | The other origins whose web pages may use Voice, in place of those listed until now (an endpoint's `SiteManager::set_voice_origins`, the binding's `setVoiceOrigins(origins)`). Until Voice stops: its next start takes `IDN_VOICE_ORIGINS`'s again. Audited as `voice.origins`; `bad_request` for one that isn't an origin, nothing changed. |
| `send_data(keys, topic, payload)`, `data_state(push)`, `answer_data(request, status, payload)`, `voice_sessions()` | App data on Voice's connection ("Voice and messaging" above). `not_running` while Voice isn't running. |
| `log(line)` | A line for the Site Manager's log: the process's logger (`idn_open_protocol::log::set_logger`), after its `log_name`, and the last 200 lines its API gives (`log` in `GET /api/v1/status`). |
| `backup(passphrase)`, `stage_restore(…)` | See "Backup and restore". |
| `stop()` | Stops it and waits for its database to close. |

`run`, `backups_status`, `restore_status`, `issue_token`, `verify_token`, the key requests'
calls, `withdraw_tokens` and `waiting` refuse with `idn_site_manager::SiteError { code, text }`. Act on `code`
([the list](MEDIA-API.md#refusal-codes)); `to_string()` is the text for a person. The calls
that return an `io::Error` carry the same code: `idn_common::code::code_of(&e)`.

`SiteEvent` is `#[non_exhaustive]`: match it with a `_` arm. After `missed`, read
`authority().pending()` and `devices()` once, then go on from `next`.

```rust
use idn_site_manager::host::SiteEvent;
use idn_site_manager::typed::SiteCommand;

// From here on; then who waits already.
let mut next = site.events(u64::MAX).next;
for p in site.authority().pending() {
    // Show `p.name` and `p.code`, as below.
}
// On a thread of its own: it ends when the Site Manager stops.
let events = site.events_reader();
while let Some(got) = events.wait(next, Duration::from_secs(30)) {
    for e in &got.events {
        if let SiteEvent::JoinRequested { id, name, code, .. } = &e.event {
            // Show `name` and `code`; on the operator's click:
            let cmd = SiteCommand::Approve { id: *id, name: Some("Stage left".into()) };
            if let Err(e) = site.run(idn_site_manager::users::ADMIN, &cmd) {
                // Over meanwhile, or not taken: show `e`, and go on.
            }
        }
    }
    next = got.next;
}
```

Events are kept over a restart: read from 0, they begin with those of earlier runs, whose
requests are gone. A request's `id` is a random number no later request gets, in this run or
another, so approving an old one is refused (`not_found`) and admits nobody else.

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
- The parts of a stop share one limit, `host::PARTS_MOST` (10 s), whatever the database
  does. A Postgres that gives no answer within `host::STORE_ANSWER_MOST` (2 s, a second more
  for each megabyte of a file sent) isn't asked again. What Voice couldn't write then waits
  in its folder for the next start: messages, entries and SOS records in
  `voice/waiting.jsonl`, and each recording beside its sound file (docs/VOICE-CLIENT.md,
  "When the store fails").
- With the store in Postgres, a stop sends what changed in the state folder to it a last time,
  once Voice's recordings are finished (talks still going on are ended), so a start on an empty
  folder has everything. While it runs, files that libraries write reach the store within 30 s:
  a process that is killed may leave the last of those out. A stop that can't send them, or not
  in time, says so in the log. `SiteManager::shutdown()` (the link part alone, an endpoint)
  then answers `false`, and `close()` of the Node.js binding has `files` in its `late`.
- `close()` of the Node.js binding always closes the endpoint; its `closed` says whether every
  database was let go of by the end (the same folder or schema can be opened again at once),
  not whether everything was written, which `late` says. A Postgres that is stopped (it refuses
  connections) and one that doesn't answer both give `{closed: true, late: ["files"]}`, within
  about 2 to 4 s. On a very slow disk it waits for them until 9 s after the call; `closed:
  false` after that has a line in the log that names what was still open (the Site Manager
  itself, `site store`, `broker`, `Voice`).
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
  files (without `idn_site_manager::backup_skip()`: crash reports, logs, the audit,
  releases, the broker's store, a staged restore, scheduled backups, Voice's recordings,
  the link's file store) and a consistent copy of the open database (and of Voice's).
- **Stopped:** `idn_site_manager::backup_stopped(dir, passphrase)`, the same contents from
  a stopped Site Manager's folder.
- With Voice in a program of its own that program is asked for the copy of Voice's store; when it
  gives none the backup is made without it, and the log says so (a snapshot's answer too, as
  `voice_left_out`). Stop `idn-voice-server` before a restore, and start it again once the Site
  Manager runs on what was restored: while it runs, a Site Manager started with a restore staged,
  and `restore-snapshot`, are refused with `in_use` and change nothing. A backup staged while it runs
  says so already then: `stop_first` in the answer, and the log's line.
- After putting a database backup back, mark each restored schema before the start, so
  the Site Manager renews what a restore must renew (a new stream id, unused tokens
  voided, the backup's named API keys and login tokens switched off: people sign in again,
  and programs need new keys): `INSERT INTO meta (key, value) VALUES ('restored', '1') ON CONFLICT (key) DO NOTHING;`
  run in that schema. Or with a call instead of SQL: `idn_store::Store::mark_restored(&backend)`
  from Rust, `markRestored(store)` from the Node.js binding (the endpoint's own `store`
  option). Both take the schema's lock, so they are refused while a Site Manager or endpoint
  runs on it (stop it first), and make nothing in a schema without the store's tables.
- Both are refused when the state is in Postgres (`IDN_STORE`). Back up the database
  instead and mark it restored (idn-store.md §ST.10.3).
- With Postgres, a state folder that is older than the database (an old copy of its volume put
  back) takes the database's files at the start; its own that differ are set aside in
  `old-files.bad-TIME` there.
- A Site Manager doesn't start on a folder a command line's restore was cut off in (run the
  restore again, with `--replace`), nor on one that has the site's keys but has lost its
  `site.redb`: a new, empty one would forget which machines are revoked.

**Do not use `idn_open_protocol::backup::make` or `stage` on a running Site Manager's
folder.** The Site Manager holds `site.redb` open while it runs. A copy of the file made
as it is written may be caught mid-write; `Handle::backup` copies the store through a read
transaction instead. `backup::stage` holds the machine list against `devices.tsv`, a file
the Site Manager no longer keeps (its list is in its store), so a restore staged that way
is set aside at the next start.

**Restoring:**

```rust
pub fn stage_restore(&self, backup: &[u8], passphrase: &str,
    keep_api_keys: bool, keep_login_tokens: bool) -> io::Result<idn_site_manager::host::Staged>
```

- It checks the passphrase and that the backup is a Site Manager's, then stages it to take
  the folder's place at the next start. Stop the Site Manager and start it again to
  finish. It returns `Staged`: `backup`, the backup's `Manifest` (`kind`, `created`, `build`,
  `files`; read from `Staged` itself too), and `stop_first`, what else to stop before that start, in
  words: `Some` while `idn-voice-server` runs on the folder, else `None`. `POST /api/v1/restore` and
  `restore/take_place` have `stop_first` too (`null` without one).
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
  folders this machine's programs tell the Node for the cloud backup are then copied by that
  Site Manager (`cloud_status()`'s `here`), with no other call to make. The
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
  joined after it was staged, or when it was staged over a week ago. This machine's own
  members don't count here either: a service joined with `join_own_site` after the staging
  doesn't stop it. A staged site that wasn't used is said: a line to the host's log at
  that start ("the staged restore was NOT used (…)"), and `unused` in the answer of
  `restore/sources` (`RestoreSources`): `{at, reason, kept, backup}`, `reason` one of
  `machines_joined`, `too_old`, `part_restored`, `kept` the folder it was set aside in, `backup`
  which backup it was (when it was made, by which build); `null` otherwise, and again once
  another is staged. `part_restored`: it couldn't be put in place at three starts (a full disk,
  a folder in a file's place), each of which stopped, and the fourth went on without it. The site
  then isn't as it was: its folder may hold some of the backup's files and the others from
  before. The line in the log says so; clear what was in the way and restore the backup again.
- While a Site Manager still runs on the folder, a start with a restore staged is refused
  `in_use` and nothing is changed. A staging that fails part way leaves nothing staged, also
  not one staged before it (a backup refused before that, such as for a wrong passphrase,
  leaves an earlier one staged).
- The storage locations entered in this Site Manager until that start are kept, also those
  added or changed after the backup was staged. They win over the backup's with the same
  id, whose sign-ins only the machine it was made on can open.
- When it is put in place, the backup's named API keys are switched off (listed as
  revoked) unless `keep_api_keys`, and every person's login tokens issued until then are
  refused unless `keep_login_tokens`. Users, paired devices and enrolled machines are not
  touched. The store is renewed (a new stream id; unused enrolment tokens voided). The
  link's own key (`IDN_API_KEY`, `api.key`) is not one of the switched-off keys.
- This machine gets a certificate from the restored keys (`host-issued-ca.der`,
  `host-issued.der` in the folder) for its Node, from `Config::host` or the
  `IDN_SITE_HOST_*` variables.

**Revocations after a restore.** A backup, a snapshot and a copy of the database hold the machines
revoked until they were made. One revoked after that counts as let in again in the restored site,
until a machine that holds a newer revocation list connects, over its link or on the LAN: the
machines never forget a revocation, and the Site Manager takes back what its own list lacks (the site's CA signed it, so a
machine can't make one up), revokes those machines again and writes `revocations.taken_back` to the
audit. Until then, and where no such machine comes back (all are off, or were away since before
those revocations), nothing brings them back by itself:

- revoke again, right after the restore, the machines you know were revoked since the backup;
- an application that keeps its own list of revoked machines must apply it again, the whole list
  (`POST /api/revocations/apply`), before it lets links in. `unlisted` in the answer counts the
  machines beyond the 6000 the revocation list has room for: the Site Manager refuses them, the
  site's other machines aren't told of them;
- a machine revoked, cleared and joined again, all after the backup, may be revoked once more:
  clear it and let it join again.

The restore says so too: the command prints it, and a start on a restored folder logs it.

`Config::restored = true` is for a folder you replaced yourself just before `start` (as
the program's `--restore` does). It leads to the same renewal and the same certificate.
A restore staged by `stage_restore` doesn't need it: the start notices it.

### Remote access and the tunnel

`Handle::remote_access()` gives the whole setting (`RemoteAccess`: `quic_public`, `stun`,
`portmap`, `ddns`, `tunnel`, `site_media`), tokens left out. `set_remote_access(ra)`
changes it as a whole. `reach()` says how the site is reached now. A setting saved through
the API wins over the start settings. `tokens_error` is there while the saved tokens
can't be read: DDNS and the tunnel then keep running as they are, or start once the tokens
can be read, and any change is refused `busy`. It is there too when a saved token was given for
other settings than those saved (a change cut off by a power loss): that token isn't used, and
its DDNS or tunnel stays off until the setting is saved again with the token.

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
  `IDN_DOOR_HANDSHAKES` set them through `DoorOptions::from_env`. The places for one site are
  counted for each service apart (machine links, joins, Voice). Of those in all, an address
  gets a quarter of its places once many are taken, the last quarter is kept for
  addresses a machine linked from in the last day, and a handshake then has 3 s. Joins have
  places of their own after it: 128 in all, 16 an address, 10 s each.
- A Site Manager that stops (`shutdown`) leaves the door: its connections there end, the
  door stays open for the others. The door closes when the last `Arc<SharedDoor>` is
  dropped (each Site Manager holds one in its `Config`), or at `close()`. `shutdown()`
  deletes the router's mapping first (1 s at most).
- The health's `door` says `shared`, `addr`, `public` (offered now), `learned` (STUN) and
  `turned_away` (`busy` for this site; `unknown_site` and `refused`, no place before the
  handshake, for the whole door).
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
`Default` (name "Mixer", 32 channels, 64 inputs, 64 outputs). Set `node` to the machine's IDN Node (`Arc<idn_open_protocol::node::Node>`) for
inputs from the routing matrix, `state_dir` to keep the desk and its snapshots (`None`:
in memory only), and `mdns: Some(false)` for a headless test. The plugin host is
`plugin_host`, else the one `IDN_PLUGIN_HOST` names, else the helper `idn-plugin-host` (§6). It
must be of the same build as the desk. `keep_up` (`KeepUpConfig`) says how the desk keeps up on a
machine short of processor: `catch_up`, how late a block may start and still be made (50 ms;
later, the desk goes on from now), and `breathe`, how often its clock pauses for a moment while it
has blocks to make all the time (50 ms).

One running desk a `state_dir`: starting another on the same folder is refused (`in_use`)
until the first is dropped, in another program of the machine too (the running desk holds the
file `desk.lock` in the folder locked). To start a desk again, drop the old one first
(`self.desk = None; self.desk = Some(Console::start(cfg)?);`): in `self.desk =
Console::start(cfg)?` the new one starts while the old one still runs.

The desk owns its clock thread and its other threads. Dropping the `Console` stops them
(joined), saves the desk and withdraws its output.

Ask `state()`, `meters()` and `settings()` as often as your panels need, from any thread:
they read values the desk publishes (the settings and the plugins' latency as each change
is made, the meters each block) and don't hold the desk for them, which the clock thread
takes every block. A state still asks the desk which channels are in use, for a moment. On
Linux a thread that holds the desk while the clock waits for it runs at the clock's priority
until it lets go. The same values are there for a `Desk` run without a `Console`:
`Desk::said()`.

Unix: a program that sets file-size limits (`ulimit -f`) must ignore SIGXFSZ itself
(`idn_open_protocol::shutdown::file_size_limit_is_an_error()` does), or a recording that
reaches the limit ends the program; the `idn mixer` program does.

### Commands

| Call | Checks |
|---|---|
| `command(cmd, &json)` | Runs `POST /api/v1/<cmd>`'s body. Does **not** check the lock or a scope; not audited. Answers nothing but whether it was done. |
| `run(Command)` | The same, typed: `idn_mixer::Command` serializes to `{"cmd", "body"}`. |
| `command_as(&idn_web::Who, cmd, &json)` | Checks the caller's scope and the lock (a locked desk takes only `lock`; a musician's own IEM mix: `iem_mix`, `iem_playing`; `identify_input`, `identify_receiver` (without a tone), `latency_test`, `osc_clients`; the markers: `record_marker`, `marker_add`, `marker_set`, `marker_delete`; the track player: `player_load`, `player_play`, `player_pause`, `player_stop`, `player_next`, `player_jump`, `player_loop`, `player_count_in`, not `player_patch`; and `recording_desk`, `peaks_make`, `moves`, `edit_get`, `edit_history`), and writes the audit. |
| `command_answer_as(…)` | As `command_as`, with the answer HTTP gives: the new one's `id` (`iem_mix_add`, `endpoint_add`, `render`), the recording's name and how much of it can wait for its disk (`record_start`) and how it went (`record_stop`), the marker, the moves or the edit list, the measurement (`latency_test`); `{}` for a command without one. |

Commands with many keys take a struct you build with `..Default::default()`, so a key added
later doesn't break your program: `Command::Desk(DeskPatch { block: Some(64),
..Default::default() })`, and `TalkbackPatch`, `RenderAsk` and `EditStep` (all in
`idn_mixer::engine::typed`). A `match` on a `Command` needs a `_` arm. A key added to one of
the other commands still breaks a program that builds that variant, at its next compile:
`command(cmd, &json)` with only the keys you set is the form that never does.

`idn_web::Who::host(user)` is the hosting program's own caller (full control, audited as
`user`). Helpers on `Console` cover common live changes: `set_fader`, `set_mute`,
`rename_channel`, `set_bus_fader`, `set_bus_mute`, `set_dca_fader`, `set_mute_group`,
`set_talkback`, and more. Channels and buses count from 1.

`restart` is refused in a hosted desk: it works only when the IDN Node started the desk
(`IDN_SUPERVISED`). Start the `Console` again yourself, with the number of channels chosen by the
command `channel_count` (`Console::start` takes `channels` as given, and doesn't look):

```rust
channels: idn_mixer::saved_channel_count(&state_dir).unwrap_or(32),
```

### The HTTP API, OSC, a control surface and cues

`Console::start` starts none of these; the `idn mixer` program does. With the desk in an
`Arc<Console>`:

| Call | What it gives |
|---|---|
| `idn_web::engine::handle_as(&desk, request, who)` | The answer to one request of the desk's HTTP API (MEDIA-API.md §4), from your own web server, as `who`: scope, lock and audit as over HTTP. |
| `idn_mixer::osc::Osc::start(desk.clone(), port, allow)` | OSC on a UDP port, from the addresses in `allow`; **an empty list lets every machine on the network move the desk** (OSC has no password; the state's `osc.open` says so). |
| `idn_mixer::surface::Surface::start(desk.clone(), name)` | A MIDI control surface, by part of its port's name. `alive()` says when it was unplugged: start it again. |
| `idn_mixer::cues::Cues::start(desk.clone())` | Snapshots recalled by the switchers' cue lists over IDN. |

Keep what each returns for as long as it is to run. They hold the desk: drop them before your
last `Arc<Console>`, or the desk plays on.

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
  playout}]`.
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
  list, optional `name`, `at`), `remove` (`index`), `move` (`index`, `to`), `bypass`
  (`index`, `on`) or `sleep` (`index`, `when_silent`: true, false or null, below). Places count from 0. `plugin_set` takes the same strip key with
  `index`, `param` and `value`; `plugin_window` takes it with `index` to open or close the
  plugin's own window (`open`, absent: the other way round; `parent`: `x11:ID` or
  `hwnd:ID`, the application's window to show it in).
- A plugin that can't be loaded leaves its strip without its plugins (the sound passes dry)
  and is in the state's `plugins.errors`, the `plugin_failed` event and problem:
  `{strip, error, index, name, key, scope}` (`index` from 0; `index`, `name` and `key` only where
  one plugin is known; one entry a plugin). `scope` is `strip` then: the whole strip is without
  its plugins; `plugin` where that one alone is out and the strip's others run (one left out by
  the setting below, one bypassed as it crashed the host, one that couldn't be started again);
  absent where all still run. It is tried again by itself: whenever the plugin host is started
  again, and after 5 s, then twice as long each time up to a minute
  (`ConsoleConfig::plugin_retry`), so a file put back is loaded without an edit. Two are not
  tried in a running host, as the other strips would lose their plugins: one whose loading
  crashed the host or never ended is tried once more, with a later start of the host (at least a
  minute on), and after a second time in a row not until the strip's plugins change (bypass and
  back is a change); one that crashed the host or hung while it played waits for a change.
- `desk {"plugins_run_without_failed": true}` (`Settings::plugins_run_without_failed`, false by
  default; kept with the desk, not in snapshots) has the strip play with its other plugins while
  one can't be loaded: that one alone is out (`scope` `plugin`), its place passes the sound, its
  settings are kept, and `plugin_params`, `plugin_set` and `plugin_window` refuse it. It is tried
  again as above and joins the strip while the others play on. A plugin whose loading crashes the
  host or never ends when the strip is built keeps the whole strip out with the setting on too,
  and one just added that can't be loaded is still refused. The setting works at once both ways.
- A plugin comes in and goes out (bypass, a plugin that joins, one that comes back after
  it was started again) over 20 ms, not from one sample to the next. One with latency has the passing sound delayed by as
  much for the change, so it takes that much longer.
- Plugins on a silent strip sleep: they aren't run once the strip has been silent for
  `desk {"plugins_sleep_after_s": 10}` (1–3600 s) and the plugins' tails are over, and run again
  from the first block with sound, in its place in time. Only where every plugin of the strip
  may: by the tail it reports, or marked with `insert`'s `sleep` (`Insert::sleep_when_silent`).
  A plugin that reports no tail always runs unless marked `true`; `false` keeps one always
  running. `desk {"plugins_sleep": false}` turns it off. The state's `plugins.asleep` lists the
  strips asleep now. Both settings are kept with the desk, not in snapshots.
- FX buses: `to_main` sends the return into the main bus after its fader (on for a new
  desk's FX and group buses). `aux_sends` are the return's sends into aux 1–16, after its
  fader (16 places of `{on, level}`): an effect in a monitor mix.
- Any bus strip's `loudness: true` meters its loudness (`bus_lufs` above); the main and
  stream buses are always metered. `loudness_reset` starts every integrated value again.
- A matrix mix's `sources` has 33 places, in this order: main, aux 1–16, groups 1–8,
  FX 1–8 (`desk::MATRIX_SOURCES`). The state's `matrix_sources` names them.

### Calls that wait

`wait_change` waits up to its timeout. `latency_test` waits for its click, about 2 s at
most. `spectrum(n)` sleeps briefly when it starts listening to a channel. `routing()` and
`route` ask the Node. Dropping the `Console` joins its threads.

## 3. Hosting the IDN Node

`idn_node::host` runs the machine's Node in your process. One machine has one Node, and one
process hosts at most one: its log, crash reports and programs folder are the process's.

- `running_node() -> Option<String>`: the endpoint of a Node that already answers here.
  Be its client (`idn_open_protocol::node::Node::connect_to`) instead of starting one.
- `start(cfg) -> io::Result<Handle>` starts the Node on a thread of its own and returns
  once it is up. When another Node took the endpoint meanwhile, `already_running(&e)` is
  true for its error.
- `Handle::ended() -> Option<String>`: why the Node's own work has ended though nobody stopped it
  (the listener for programs failed, a panic); `None` while it runs. Look now and then: `stop()`
  the handle, which gives the same error, and `start` again.
- `Config::hosted(place)` is the preset for a product: no HTTP API, no releases taken,
  the product's own stderr and panic hook, the link to the Site Manager on, no local API.
  Change fields after it.

`Config` fields: `place` (`state`, `endpoint`, `system`; `Place::system()`,
`Place::user(…)`), `programs_dir`, `panel_port`, `lan_panel_port`, `service`,
`diagnostics`, `panel`, `product`, `release_key`, `product_version`, `auto_switch`,
`auto_site`, `link`, `local_api`, `own_site_manager` (the Site Manager this program runs beside the
Node: its folder and its Discovery Server's address, said before anything can join a
site; see the restore above, and below what it changes). `start` refuses a `local_api` that isn't a loopback
address, a `product` that isn't a release product's name (a-z, 0-9, -) or comes without
its `release_key` (the only key its releases are checked against), and a `programs_dir`
that differs from one already set in the process.

A Node in no site and with no address set looks for Site Managers on the network every 30 s
and, finding exactly one, asks it to join; it joins once that site approves. This is on in the
preset too. A product with a "join a site" page of its own sets `Config::auto_site:
Some(false)` (for this run, whatever the settings say), or changes the setting for good with
`set_document({"auto_site": false})`.

A product's releases (`product`, `release_key`, `product_version`) are installed by the
function the program gives to `host::on_host_release`: `Fn(&Manifest, &Path) ->
io::Result<()>`, the release's manifest and its checked package.

- `Ok(())` means installed: the release is told as `done`, and a rollout goes on to the next
  machines. Return it only once the install has ended, not when an installer was merely
  started. An `Err` is `failed`, with its text.
- An installer that replaces the running program doesn't return: it ends the process. The next
  start decides by `product_version`: changed is `done`, the same `failed`.
- Give it before `start`: a release kept for the next start is handed to it inside `start`,
  which waits for it. With none given by then, the release stays kept for a later start.

`device_spki_hex(&place)` gives this machine's key (its SPKI, hex) before the Node starts
(made the first time), for the Site Manager's `Config::host`; the order is: start the
Node with `Config::own_site_manager`, then the Site Manager with `Config::host =
Some((spki, name))`.

`Handle`: `endpoint()`, `panel_port()` (0 without the API), `link()` (the link in-process,
idn-link.md §L.9.1), `link_error()` and `local_api_error()` (why the link, or the local API,
isn't running, while it is tried again), `clock()`, `site_address()`, `enrollment()` (the membership now; ask
again rather than keep it), `token_check(engine)`, `set_site(server)`,
`join_with_code(code)`, `leave_site()`, `sites_found()`, `search_sites()`, `sites()`,
`switch_site(which)`, `forget_site(which)`, `site_status()`, `device_spki_hex()`,
`set_name(name)`, the settings, the settings files and secrets, `notices_since(seq)` and
`problems()` (the Node's events and what is wrong now, typed), `program_logs()` and
`program_log_tail(app, lines)`, `set_own_site_manager(Some((dir, server)))` (for a Site
Manager started after the Node; see the restore above), `set_library_transcriber(t)` (what
makes the media library's transcripts on request; `None`: none are made), `offline_desk` and
`offline_desk_on`, and `stop()`, which returns once
the Node and its services have stopped. Dropping the handle stops it too.

The settings come two ways:

- `settings()` and `set_document(json)` share one shape: the Node's keys of its settings
  document (`node.toml`, idn-node.md §N.45) as JSON, as the local API's `GET /settings`
  shows them. `settings()` leaves the secrets out (the site's passphrase key, the LAN
  password's and the PIN's hashes); `set_document` takes one key, a few, or all of them
  (what `settings()` gave is taken back as it is), as `PUT /settings/node` does: checked
  as a whole first, nothing taken when one is wrong, null or "" clears an optional one,
  a key that isn't the Node's refused; a LAN password or PIN given in clear is hashed.
- `set_settings(json)` takes the body of the HTTP API's `POST settings` (its keys:
  MEDIA-API.md §6, "The Node's settings body"): only the keys to change; "" or null clears an
  optional one, null leaves any other; a value of another type than its setting's is refused
  (`bad_request`, naming the key), nothing changed; a key that is no setting is ignored. In a
  program of your own, use `set_document`.

After the first start the machine's own settings are also kept in `own.toml`, beside
`node.toml`: `node.toml` is made again from it, with the active site's settings over it, at
each join, switch and leave, and a backup is taken from it. So change the Node's own keys with
the calls above, `idn-node set` or the local API. One edited by hand in `node.toml` (the Node
stopped) has to be edited in `own.toml` too, or it is undone at the next change of site. (The
modules' tables, `[mqtt]`, `[files]`, …, are in `node.toml` alone.)

The modules' files and secrets, as the local API sets them, each change taken up at once:
`settings_files()`, `set_module(name, json)`, `switch_module(name, on)`,
`remove_module(name)`, `secret_names()`, `set_secret(name, value or None)`,
`settings_backup()` and `restore_settings(backup, replace)`. Storage locations are
`idn_storage::Storage::at(state folder)`'s.

Both are refused on a machine its site locked (its settings come from the Site Manager
then), with why (`site_locked`).

**Whose program names a folder.** The Node works with its own account's rights. A program of
another account than the Node's (the Node as the system's service, a person's program beside it)
may not start a cloud restore, name a folder as a restore's place, or name a recording's folder for
the offline desk (`not_allowed`), and the folders it tells for the cloud backup, or has a restore
looked at into, must be its own: it makes the folder first when the one above belongs to another account. The
account the Node runs as, root and an elevated administrator are not held to this, so a Node in
your own process takes all of it from your program, as before. No account's folder is copied when it is one
of the system's, a whole home folder, or one with the Node's state folder in it.

**Another site, or none**: the remote sessions of the site left end at once, a question on the
screen too. While the person at the machine is asked to allow a session, no other session's input
is taken (`busy`).

`join_with_code`, `leave_site`, `switch_site`, `forget_site`, `set_name`, `set_settings`,
`settings`, `set_document`, the modules' calls, `offline_desk` and `offline_desk_on` refuse with
`idn_node::NodeError { code, text }`. Act on `code`
([the list](MEDIA-API.md#refusal-codes)); `to_string()` is the text for a person. The calls
that return an `io::Error` (`start`, `set_site`, the link's) carry the same code:
`idn_common::code::code_of(&e)`.

`link().library(timeout)` is the site's media library over the link, for a machine off
site: the same `idn_library::Library` as on the site's network, served by the program
that hosts the Site Manager (`site.link()` → `serve_library(&library)`). Its calls block.
A library kept on another machine: that machine calls `link().serve_library(&library)`,
and the Site Manager's program `serve_library_on(Some("MACHINE"))`.

A library's archive tier (items' bytes kept in a bucket, beside its folder or in place of it)
and its listened-to log are the host's to set on the `LibraryServer` it opens:
`set_archive(ArchiveSettings { location, folder, .. }, &storage)` (`clear_archive()`: none
any more) and `set_listened(on, keep_days)`; MEDIA-API.md, "Archive tier". Where the bucket
is: the storage location `location` (its id) of `storage`
(`idn_storage::Storage::at(state folder)`), in its folder `folder` (default `idn-library`).
Any kind of location will do; the files lie there as plain files under their paths,
readable without IDN. Its sign-in and its speed limit are the location's. For a Drive, an SMB
share or a raw rclone remote, rclone (the pinned version IDN ships, found as for cloud
backup) is started on the archive's thread, not as the library opens. While the location
can't be reached, its share isn't mounted, or it isn't set up yet, nothing is written and
jobs wait, said in `archive_status()`'s `last_error` and `location_state`; a location changed
is followed with no restart, and the wait ends then. In a site, `location` may name one of the site's: the Node tells
the Site Manager that it is used here, and it comes, with its sign-in, within about 40 seconds
(`location_state` is `not_here` until then). A machine is sent no location it doesn't use, and
one it no longer uses is taken from it.

There are two ways to run it. **The host decides**, per item: `archive_copy` sends a copy and
keeps the file, `archive` leaves the item only in the bucket (with no upload when it has its
copy), `archive_restore` with `keep` brings the file back and keeps the copy, `pin` keeps the
file here; `archive_order` says which restores come first, `archive_hold_uploads` keeps the line
free during a service. **Or the library does**, by settings that are all off by default:
`copy_after_min` (with `copy_kinds`), `after_days` and `free_min_gb`, with `keep_copy_on_restore`.
Each item says where it is (`Item::cloud`), and `archive_status()` how many are where (`totals`).

A host that plays an item's file from its path tells the library: `let hold = lib.hold(&id,
"on air")?`, play `hold.path()`, and drop `hold` when done. The library can't see a file opened
by another, and `local_path(id)` alone promises nothing: without a hold the file may be archived
under the player once nothing was read through the library for `drop_idle` (60 s). While there is
a hold the file stays; for an item only in the bucket the call is refused with `cloud`:
`archive_restore` it first. A host that serves local programs of its own gives each a number:
`local_of(program, &request)` for its requests, `program_gone(program)` when it disconnects, which
ends its holds (the Node does this for its own). The switcher takes holds itself through the
machine's Node; a host that runs it with no Node, beside a library of its own, holds what it gives
the switcher to play.

On a new machine after the old one died: restore the library from its backup, set the archive to
the same location and folder, and once it is certain that the old library will never run again
call `archive_take_over(by)`. Until then the restored items' objects are read, never deleted.

Recordings go into the tier too: their sound files move to the bucket, their small files
(manifest, markers, waveforms, edit lists) stay, and a recording in use (being made or
fetched, an edit list open, its files read in the last `recording_idle`) is left. The rule
archives them only with `recordings_after_days` set (0 by default). A fetch of an archived
item over the file channel, or of an archived recording's track, brings it back by itself
(`restore_on_open`, on by default; above `restore_on_open_max_mb` it is refused with
`archived` for the application to ask first): the fetch is refused with `restoring: DONE of
TOTAL bytes …` until it is back, so a player retries.

The Node's own library takes them from the environment (`IDN_LIBRARY_ARCHIVE_LOCATION`, the
id of one of the machine's storage locations, those the site sends it included;
`IDN_LIBRARY_ARCHIVE_FOLDER` (`/`: the location's top), `_NAME`, `_AFTER_DAYS`,
`_RECORDINGS_AFTER_DAYS`, `_MIN_MB`, `_COPY_AFTER_MIN`, `_COPY_KINDS`, `_FREE_MIN_GB`,
`_DROP_IDLE_S`, `_SMALL_FILES_AFTER_S`, `_KEEP_COPY_ON_RESTORE`, `_VERIFY_BEFORE_DROP`,
`_DROP_NEEDS_CONTENT_CHECK`, `_RESTORE_ON_OPEN`, `_RESTORE_ON_OPEN_MAX_MB`,
`IDN_LIBRARY_LISTENED`, `IDN_LIBRARY_LISTENED_KEEP_DAYS`); a setting it refuses is said in
the log and the library runs without an archive. A program that embeds the Node reaches that
library with `idn_node::media::index_of(folder)` (its `archive_status()`, `set_archive` and
the rest), once the Node's media folder is open.

Finished recordings play in a web page (MEDIA-API.md, "Playing a recording in a
browser") from segments the library codes and keeps under `.library/play-cache/` (2 GB by
default). The Node's own library takes its settings from `IDN_LIBRARY_PLAY_SEGMENT_MS`,
`_PREROLL_MS`, `_KBPS_MONO`, `_KBPS_STEREO`, `_CACHE_MB`, `_CACHE_DAYS`, `_ENCODES`,
`_WAIT_S` and `_PER_S` (a value refused: said in the log, the defaults kept); a host's
library from `set_play_settings`. The browser fetches the segments from the library's
links, so the page's machine must reach the links' port (a host's: the one it gave
`serve_links`), or a proxy in front of it passing `GET` and `HEAD` under `/lib/`.

A Node stopped with `stop()` can be started again in the same process, with its link.
`stop()` closes the media library first: a long request of it (a large file being taken in,
a folder walked) ends at its next step with `not_running: the library is closing`. It waits
at most 5 s for programs' requests still being worked on; one that takes longer (at a share
that no longer answers) is logged, goes on by itself and holds the media library until it
ends: a Node started again on the
same folder meanwhile waits up to 10 s for the library and may then run without it.

An enrolment token is an approval: the machine that joins with it is a machine of the
site at once and is sent what any machine is. For a machine you do not trust yet, mint
the token with `SiteManager::mint_token_waiting(name, tags, ttl)` (`POST /api/tokens
{"waiting": true}`): its `enrol` then returns with the status's `waiting` set, the
machine holds no certificate and is sent nothing, and it asks again every 10 s.
`SiteManager::waiting()` lists such requests; `admit_waiting(token_id)` lets it join at
its next asking, `refuse_waiting(token_id)` ends it (the status's `waiting_error`).
The request outlives a restart of the machine: its token is kept meanwhile in the state
folder, in `waiting-join.json`, a file for the machine's account alone. `waiting_error` with
`waiting` still set: the site admitted the machine, and its certificate couldn't be kept here
(a full disk); it is tried again.

A machine its site revoked is told so when its link next connects, and lets go of the site: it
asks it no more, also after a restart. A link client on its own (`LinkClient` with no `sites`)
then has `revoked` set in its status, until it joins a site again; items still in its outbox for
that site are deleted, as when it leaves. A `SiteStore` of your own does this in `revoked`.

The link's calls that wait (`enrol`, `request`, `send_*`) block; from async code run them
with `spawn_blocking`. Until the link has started they answer `NotConnected` (try again;
`link_error()` says why when a start failed), and once the Node has stopped the code
`not_running` (try no more). See
`media/idn-node/examples/hosted_link.rs` and MEDIA-API.md, "Embedding the Node in a
product".

### A Site Manager and a Node in one program

`media/idn-node/examples/hosted_site.rs` is a whole program that runs both in one process:

```text
cargo run -p idn-node --example hosted_site -- STATE_DIR [--restart N] [--help]
```

With `--voice-elsewhere` it runs with Voice in a program of its own: start `idn-voice-server --data
STATE_DIR/site-manager` beside it. `token NAME` and `withdraw NAME` on its standard input show
`issue_token` for `app:voice` and `withdraw_tokens`, for a name that is no site user's too.

What it does, in order:

1. `idn_common::memory::tune()` and the process's one logger, before any thread (the first
   one set stays). A program that ships IDN's programs in a folder of its own gives it to both
   parts, `Config::programs_dir` of each (`--programs DIR`): whichever starts first sets it,
   the same one said again is no change, and another one is refused with both named.
2. `idn_node::host::device_spki_hex(&place)`: this machine's key, before the Node runs.
3. `idn_site_manager::host::start` with `Config::host = Some((spki, name))`, in a folder of
   its own beside the Node's, never inside it. `start` succeeds without the API or the link
   component when their port is taken: it asks `api_error()` and `link_error()`.
4. `idn_node::host::start` with `Config::own_site_manager` naming that folder and
   `127.0.0.1:` with `Handle::discovery_port()`. The Node is in the site with no code and no
   approval. (The Node may also be started first, when the Discovery Server's port is a fixed
   one.)
5. It waits until both sides agree: `site_status()` says `enrolled` and `connected`, and
   `device_health()` has the machine `online`.
6. At Ctrl+C or SIGTERM (the program's to watch: neither hosted part takes signals) it stops
   the Node, then the Site Manager. `--restart N` does all of this again in the same process.

Every one of these calls is made on a plain thread with a longest wait; each part has its own
runtimes. A new Node's `node.toml` is written with `auto_site = false`, so it never asks to
join another site on the network.

With `own_site_manager` set, the Node runs no Site Manager of its own: `[sitemanager] on` in
its settings is ignored (one line in the log says so), and switching it on, giving it a
password or making a new site is refused (`conflict`). It touches nothing of the hosted one's
folder but the certificate issued to it. Its local MQTT endpoint is on 127.0.0.1:1885 by
default, as the site's broker has 1883. That is decided as the Node starts: a program that
says its Site Manager later (`set_own_site_manager`) sets `[mqtt] loopback` itself, and keeps
the Site Manager's folder elsewhere than `site-manager` in the Node's state folder (on
Windows, `IDN Site Manager` beside it).

What the Node gives the process goes with it at `stop()`: the site clock, the machine's rate
and video settings (your own senders are back on the defaults until a Node runs again), its
direct links to other machines, and your program as the carrier of its releases. The installer
given with `host::on_host_release` stays, and is called only while a Node runs or starts; call it again
before the next start to put another in its place.

**Transfers paused while the site is live.** Each part follows its own order (`storage.live`),
kept in its own state folder, as two programs would: the Node stopping, leaving its site or
being told to go on changes nothing for the Site Manager's transfers, and the other way round.
An order for the whole site reaches both. A stopped part's order holds for nothing else in the
program; started again on the same folder, it follows it on until it lifts. A location's speed
limit is still the machine's: both parts share it.

**The Node's endpoint for the Site Manager's programs.** The Node tells its own programs where
it listens. Those of the Site Manager (the site media gateway, the programs of Voice's
channels) look where every program does (`IDN_NODE`, else the service's endpoint, else the
user's): with a Node on an endpoint of its own, name that endpoint in the Site Manager's
`Config::node`.

**Settings from the environment.** `idn_site_manager::host::start` reads them at each start and
never reads the folder's `settings.env`. `idn_site_manager::config::load_settings_file` puts
that file into the environment of the whole process, once: it is for a program that is one Site
Manager and nothing else. A program that starts more than one part, or another folder later,
gives the settings in `Config` instead.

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
- An adapter that was unplugged (a USB one) is looked for again at each next ask, as `open`
  looked for it, so a `Tv` and its `watch` go on once it is back. The kernel may give it
  another number then: `Which::Device("/dev/cec0")` doesn't follow it, `Auto` and
  `Connector` do.
- Linux only (the kernel's CEC framework, `/dev/cecN`; the program's user in the `video`
  group). On Windows, macOS and Android every call answers `idn_cec::NO_CEC` ("no
  HDMI-CEC on this machine") and `adapters()` is empty, so your program needs no `cfg`.

## 5. Shared notes

**Environment.** Every variable IDN reads is listed, with what it does, in
`core/idn-common/src/switches.rs`. They are read from your process's environment, so set
them before you start the part that reads them. The ones a host most likely meets:

| Variable | Read by |
|---|---|
| `IDN_STORE`, `IDN_STORE_SCHEMA` | The Site Manager's store: unset (`site.redb` in the folder) or Postgres (needs the crate's `postgres` feature). |
| `IDN_STORE_MIGRATE` | On Postgres: `on` lets the Site Manager make its schema and tables at the start (needs `CREATE` on the database). Off (the default): run the SQL in `migrations/postgres/` yourself first, in the store's schema and in Voice's (`<schema>__voice`). |
| `IDN_STORE_ANSWER_TIMEOUT` | On Postgres: how long a call waits, in seconds, before the server is asked whether it is still there; one that isn't fails every call at once until it is back, a slow statement is waited for (default 5; 0: never asked). |
| `IDN_STORE_CA` | On Postgres: a PEM file of the certificates to trust for the database's TLS, instead of the public authorities. |
| `IDN_STORE_POOL` | On Postgres: how many connections for reads the stores of one process share at the most (default 8, at least 2; `PgConfig::pool` wins). See "Connections to Postgres" above. 0: none are shared, each store has its own. |
| `IDN_STORE_READER_IDLE` | On Postgres: how long, in seconds, a connection beyond those at rest stays open unused (default 300; 0: for good). |
| `IDN_STORE_STATEMENT_TIMEOUT` | On Postgres: the longest one statement may run, in seconds (default 60; 0: no limit). |
| `IDN_STORE_KEY`, `IDN_STORE_KEY_OLD` | On Postgres: a key (64 hex digits) the state folder's files are sealed under in the database, and the key before it when changing or removing one. A folder that was sealed refuses a database that no longer says so; for one put back from before the sealing, `PgConfig::files_seal_again` (or remove `store-files-sealed.tmp` from the state folder). |
| `IDN_CLOUD_REACH_S` | Cloud backup: how long, in seconds, a store or a remote behind rclone has to say it is there before a copy begins, all that is asked of it together (default 60, 5 to 600). Past that it is `away` and the copy is tried again later. |
| `IDN_CLOUD_S3_UPLOADS` | Cloud backup: how many files are sent to an S3 store at once (default 4, 1 to 16). The speed limit is shared by them. |
| `IDN_CLOUD_SPEED_SHARE` | Cloud transfers: `off` lets this program keep a location's whole speed limit to itself. By default the programs of one machine share it. |
| `IDN_DATA_DOWNLOAD_MAX_GB`, `IDN_DATA_DOWNLOAD_KEEP_FREE_GB` | IDN Data: the biggest download, in GB (default 64; 0: no limit), and the room every download leaves on the media disk (default 2). |
| `IDN_TOKENS_PER_USER` | The Site Manager; out of range (10 to 10000) fails `start`. |
| `IDN_SITE_HOST_SPKI`, `IDN_SITE_HOST_NAME` | This machine for a restore, when `Config::host` is `None`. |
| `IDN_VOICE`, `IDN_MESSAGING` | The program's `voice` and `messaging` (a host gives them in `Config`). `IDN_VOICE=elsewhere`: `voice_elsewhere` too. |
| `IDN_VOICE_SERVER_AWAY_S` | With `voice_elsewhere`: after how many seconds without a word from the Voice server the health and an event say so (default 30). |
| `IDN_VOICE_LINK`, `IDN_VOICE_LINK_PUBLIC`, `IDN_VOICE_LOCAL_PORT`, `IDN_VOICE_SITE_AWAY_S`, `IDN_VOICE_SITE_REFRESH_S`, `IDN_VOICE_SITE_RECORD_TRIES`, `IDN_VOICE_START_TOLD_S` | `idn-voice-server`'s ([its README](../core/idn-voice-server/README.md)). |
| `IDN_LOG_QUEUE` | How many log lines may wait for the process's logger, in every program, and as many for its standard output (default 2000; 1 to 100000). More are left out, and the log says how many. The logger runs on a thread of its own: before ending the process other than by returning from `main`, call `log::before_exit()`. |
| `IDN_PICTURE_WAIT_MS` | How long an uncompressed picture may wait in one queue on its way, in ms, before the oldest goes when a newer comes, in every program (default 100; 20 to 5000; 0: limited by the queue's number of pictures only). What an input keeps for your program has its own, `InputConfig::queue_wait`. |
| `IDN_SOUND_SAFETY_PCT` | How much is waited on top of the delay a source's connection itself needs, in percent of that, never less than 0.3 ms, where your program plays received sound on a card (`idn-audio`'s `timed` and receivers), on displays, in plug-ins and in `idn audio recv` (default 5; 0 to 50; 0: the 0.3 ms alone; anything else counts as not set). A desk, a switcher and in-ears have `net_safety_pct` of their own. Read once. |
| `IDN_SOUND_THREADS` | The most threads one output's sound is sent by, in every program (default half the machine's cores, 8 at most; 1 to 32). One does it until it is busy for more than half the time its blocks play; then receivers go to further ones (`idn-sound-out-2` and on), and back once there is time enough again. Read once. |
| `IDN_SOUND_WAIT_MS` | How long an output's sound may wait for a receiver that is slow to take it, in ms, before the oldest is left out, in every program (default 500; 50 to 5000). Pictures go long before that. |
| `IDN_LOGIN_HOURS` | How long a login lasts, in hours, in every program and on Voice's page (default 12; 1 to 720). |
| `IDN_VOICE_HTTPS` | IDN Voice's HTTPS listener. |
| `IDN_DISCOVERY_PUBLIC` | The program's `discovery_public` (a host gives it in `Config`): `address[:port]` in numbers, comma separated, at most 8 (no port: 5959). Anything else stops the start. |
| `IDN_VOICE_ORIGINS` | Other origins whose web pages may use Voice, guests included (`https://HOST[:PORT]`, comma-separated; `VoiceConfig::origins`, `Voice::set_origins` and `Handle::set_voice_origins` while it runs). Unset: Voice's own pages alone. VOICE-CLIENT.md §2. |
| `IDN_VOICE_REC_STORE`, `IDN_VOICE_REC_LOCATION`, `IDN_VOICE_REC_FOLDER` | Where Voice's recordings are kept (`database`, or `location`: a storage location's id and the folder in it), through `link_from_env` or read at `start` without the link component; `location` with no id fails `start`. |
| `IDN_STORAGE_FOLDERS`, `IDN_STORAGE_RAW_RCLONE` | What storage locations made over an endpoint's `/api/storage` may be, through `link_from_env`: the folders they may lie in, and raw rclone remotes (section 1). |
| `IDN_LIBRARY_ARCHIVE_LOCATION`, `IDN_LIBRARY_ARCHIVE_FOLDER` | The storage location (its id) and the folder in it the Node's library archives to; unset: no archive. |
| `IDN_LIBRARY_SHARE_WAIT_S` | The library: how long, in seconds, one step of a change on an indexed folder's disk may take without going on (default 10, 3 to 120). Past that the folder counts as away and the change is refused with `busy`. |
| `IDN_API_KEY` | `link::api_key`. |
| `IDN_TUNNEL`, `IDN_TUNNEL_TOKEN`, `IDN_TUNNEL_HOST`, `IDN_CLOUDFLARED` | The tunnel, through `link_from_env` and the remote access setting. |
| `IDN_PLUGIN_HOST`, `IDN_DESK_BLOCK` | The desk's plugin host; its default block size. |
| `IDN_MEDIA_WORKER` | The program that reads and makes media files, started with `media-worker` (§6). |
| `IDN_STOP_WORD` | Set by IDN itself for each program it runs, not by you: the file it makes before it stops one for good. A program told to end without it was not stopped by anybody (the one that ran it ended, or is updated): a switcher goes back on air at its next start then. |
| `IDN_STOP_WAIT_MS` | How long a program of IDN's that is stopped may take to end cleanly before it is ended, in ms (default 2000, 100 to 60000). |
| `IDN_NODE` | The Node's endpoint that IDN's programs and `running_node()` look at. |
| `IDN_MDNS_FALLBACK` | A source whose name the site's Discovery Server doesn't have is looked for on the local network (mDNS) too, by every IDN program, and received without the site's encryption (default on; INTEGRATION.md §2, "A source the site doesn't know"). `off` for a site that takes only what its list has. Where a program is told by its own setting, that counts: the host's `SwitcherConfig::mdns_fallback` and `ConsoleConfig::mdns_fallback`, and over those what was set in the running program and kept (the switcher's `mdns_fallback`, the desk's `desk {"mdns_fallback": …}`). |
| `IDN_MALLOC_TUNE`, `IDN_MALLOC_ARENAS`, `IDN_MALLOC_MMAP_KB` | What `idn_common::memory::tune()` sets on Linux ("Memory over days" below): `off` leaves glibc's own behaviour; the most arenas (default 4, 1 to 64); the mmap threshold in KiB (default 256, 16 to 32768). |
| `IDN_VAAPI_DEVICE` | The render node VA-API uses, on a machine with more than one GPU. |
| `IDN_SWITCHER_SOFTWARE_GPU` | On: the switcher may use a software GPU. |
| `IDN_ROUTING_LOG` | On: each audio route's notes in the log. |
| `IDN_LINK_CC` | The site link's congestion control. |
| `IDN_SITE_LINK_SLEW_PPM` | `idn link`: how fast the times of a far source's pictures and sound are moved here, both together, to follow the source's clock and the way, in parts per million (default 500, 10 to 10000). |
| `IDN_MULTICAST_INTERFACE` | Every output that chose none itself (`McConfig::interface`): the network its multicast stream goes out on, as this machine's IPv4 address there. Without it: the program's own interface where it was given one, else as the system chooses. INTEGRATION.md, "Multicast". |
| `IDN_NETWORKS` | Every output that chose nothing itself: over how many networks at once it sends, `one` (default), `both` or `auto`, then, after a colon, the interfaces by name or address (`both:eth0,eth1`). INTEGRATION.md, "Two networks at once". |
| `IDN_SOURCE_ASK_MS`, `IDN_SOURCE_GONE_MS` | Every input on an IDN link: how long it may hear nothing, in ms, before the source is asked for a sign of life (default 500, 100 to 2000), and before it counts as lost although it was asked (default 3000, 1000 to 6000). INTEGRATION.md, "Reconnects". |
| `IDN_QUALITY_STEP` | Every output with adaptive quality (`adapt/1`): the qualities receivers are given lie this far apart, so that receivers in trouble share encodes (default 4, 1 to 20; 1 gives each its own). |

On/off switches take `0`, `off`, `false` or `no` (any case) as off.

**IDN's programs beside yours.** Some parts start one of IDN's own programs rather than
run in your process: IDN Voice's channels as sources (`voice-out`, phone talkback to the
desk) and its IEM feeds, the Site Manager's site media, and the switcher's stream, file and list
inputs and all its pictures (stills, slides, titles' pictures, masks; but for streams, unless
`ServiceConfig::clips_in_process`) run `idn-codec`, and so do a
library's thumbnails and preview copies and the desk's encoded exports (section 6); a storage
location that is a Google Drive, an SMB share or a raw rclone remote runs rclone
(`IDN_RCLONE`, else `rclone` in the programs folder; only the version IDN pins is run).
A location that is a folder or an S3 store is written
by IDN's own code: no rclone needed. (A backup has an S3 store copy a renamed file itself, where the
store can.) `idn-codec` is looked for in IDN's programs folder
only (not the `PATH`): the folder set with `idn_common::paths::set_programs_dir(dir)` (the hosted
Site Manager's and the hosted Node's `Config::programs_dir` set it; the Node.js binding's `setProgramsDir(dir)`), else
the folder of your process's executable.
Voice looks once, when it starts: set the folder before `host::start`, or in its `Config`. Build `idn-codec`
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
| Mixing desk | `Console::start`; `take_node` (it asks the Node); dropping the `Console`; `wait_change`; `latency_test`; `spectrum`; `routing` and `route`. |
| Video switcher | `Service::start`; `close`; `stop`; dropping the last `Arc<Service>`; `command*`, `run*` and `handle*` (a file, a card or an address may be opened, a setup loaded; an `add_input` of a `file` that listens for its sender answers within 2 s, before the sender comes); `events*` (for as long as the client is there); `recordings`; `use_library` and `attach_node` (up to 3 s each for a library that doesn't answer); `prepare_gpu*`. |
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
| `idn` | `idn_cli::main_at(3)`: its tools read the process's own arguments, so it takes how many come before `idn`'s (the program, your one flag and the name: 3). It links no FFmpeg |
| `idn-node` | `idn_node::program::main_at(3)`: the same, for the Node program (its service with `run` or `service`, its commands, the SQL module's worker with `sql-worker`, the polkit rule's `polkit-check`) |

A whole program of this kind, with a Node in it, is
`media/idn-cli/examples/helper_host.rs`.

Each call returns the helper's exit code. `IDN_PLUGIN_HOST`, or a desk's own
`plugin_host` path, still names the plugin host program to run as it is.

`idn-codec` stays a program of its own: ship it as the component guides say.

### The media worker

A library's file details, thumbnails and preview copies, the sound for its transcripts of
videos and of sound files other than WAV and Ogg Opus, and the desk's MP3, Opus and FLAC
exports, are made with FFmpeg in a process of their own, the media worker: one process a
job, at the lowest priority, killed at its time limit or when the job is given up, and
ended by itself when the program that asked dies. A file that crashes a decoder is a failed
file, never the end of your program. `idn-library`, `idn-data` and `idn-mixer` link no
FFmpeg for it; only the program that holds the worker's call does.

The program is looked for anew for each job, the first there is of:

1. the one `IDN_MEDIA_WORKER` names, started with the argument `media-worker`;
2. the one your program gave with `idn_common::media_worker::set_program(program, before)`,
   started with `before` and nothing more;
3. `idn-codec` in IDN's programs folder (never on the `PATH`), with `media-worker`.

**A host that already builds and ships `idn-codec` has the worker, with nothing more to do.**
(A program that carries IDN's helpers doesn't carry `idn-codec`: it is looked for in the
programs folder there too.) To carry the worker yourself instead, in your own executable or a
small one beside it, link `idn-ffmpeg` there with `default-features = false`:

```rust
use idn_ffmpeg::media::worker;

fn main() -> std::process::ExitCode {
    // The worker first, before any thread is started.
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--media-worker") {
        return worker::main_with(args);
    }
    let me = std::env::current_exe().expect("this program");
    worker::set_program(me, vec!["--media-worker".into()]);
    // … then start the parts of IDN.
    std::process::ExitCode::SUCCESS
}
```

A program without FFmpeg gives the small one's path the same way
(`idn_common::media_worker::set_program(path, vec![])` for one whose `main` is
`worker::main()`). What `set_program` gives counts for your process alone; helpers of yours
that make exports or previews (`idn` as the offline desk) find theirs by 1 or 3.

With no worker, or a program that isn't one, these are refused with the code
`no_media_worker` and the reason; WAV exports, transcripts of WAV and Ogg Opus files and of
recordings, and everything else go on, and nothing is ever
done in your process instead. `idn_common::media_worker::ready()` says whether there is one.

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

## 7. The video switcher: its shaders ahead of the first start

The switcher (`idn-switcher`) composites on the GPU, and the GPU's driver compiles its
shaders when a switcher starts. The driver keeps the result in a cache on disk, so only the
first start pays: on one GPU 2.7 s and about 800 MB for a moment, against 0.2 s and nothing
extra from a filled cache. Fill it beforehand, in a short-lived process:

```sh
idn-switcher prepare        # or: idn switcher prepare
```

It prints one line with the GPU and the time, and ends with status 0; without a usable GPU
(or in a build without the GPU compositor) it says so and ends with status 1. That is no
fault of the install: a switcher there composites on the CPU. What the GPU can't run of the
rest is said on standard error, and doesn't change the status.

From your own program, `idn_switcher::prepare_gpu()` does the same and returns a
`PrepareReport` (`adapter`, `took`, `left_out`) or why there is no GPU to use. A host that
gives its switcher a device (`SwitcherConfig::gpu_device`) calls
`idn_switcher::prepare_gpu_on(device, queue)` with one made the same way. Both block until
done; in a long-lived process the memory is that process's for the moment, so prefer the
command or a helper process (§6).

- **When**: once after an install, and after each update of IDN or of the GPU's driver (the
  driver doesn't use what another version of either left), before a switcher starts. Again
  does no harm: with the cache filled it takes a fraction of a second.
- **As whom**: the account the switcher runs as, with the same environment. The cache belongs
  to the account, the GPU and the driver's version; one filled by an installer running as
  `root` is of no use to a service with an account of its own.
- **Where the cache is** (Linux, Mesa's drivers): the folder in `MESA_SHADER_CACHE_DIR`, else
  under `XDG_CACHE_HOME`, else under `.cache` in the account's home. It must be writable and
  be kept: a service account without a home needs one of the two variables set, for
  `prepare` and for the switcher alike, and a container needs a volume there (else each new
  container compiles again).
- **What it costs** when the driver has to compile: seconds, and several hundred MB of memory
  for a moment, in that process instead of the switcher's.
- **Windows**: the graphics driver keeps a cache of its own, with nothing to set. The call is
  harmless there.

The program's size and SDR or HDR make no difference: everything is prepared for all of them.

## 8. Hosting the video switcher

`idn_switcher::service::Service` is the switcher as its program runs it: the engine with its
commands, saved setup, show, files, streams and recordings. (`idn_switcher::Switcher` is the
engine alone, which saves nothing.) Its commands and state are in MEDIA-API.md §3.

```rust
use idn_switcher::{SwitcherConfig, service::{self, ServiceConfig}};

let mut switcher = SwitcherConfig { name: "Main".into(), ..Default::default() };
// The format chosen with the `format` command the last time.
if let Some((width, height, fps, _name)) = service::saved_format(&dir) {
    (switcher.width, switcher.height, switcher.fps) = (width, height, fps);
}
let svc = service::Service::start(ServiceConfig {
    switcher,
    dir: Some(dir),
    node, // the machine's Node, or None and `attach_node` once it is there
    ..Default::default()
})?;
```

- **Start.** It returns once the saved setup is back. An input whose address, file or library
  doesn't answer isn't waited for: it holds its place, is tried again, and is a problem
  (`input_not_restored`) meanwhile. Two services at once each need a `dir` of their own.
- **Without its Node yet.** With `node: None` the outputs are sent unencrypted. When the
  machine has a Node that doesn't answer yet, wait for it before the start, or start with
  `switcher.secure: Some(SecureConfig::refusing())`: the outputs then take no receiver (the
  state's `waiting_for_node`) until `attach_node`, which gives them the Node's encryption
  while recordings and streams go on. When they can't take it (in the log),
  `switcher().waits_for_node()` stays true: call `attach_node` again later. Outputs started
  unencrypted stay so.
- **Its folder.** `dir` should be on its disk before the start. When the disk is mounted there
  only later, the setup on it is read and taken then, without a restart, as is a file that
  couldn't be read at the start: tried after 2 s, then at growing waits up to 30 s
  (`SwitcherConfig::state_retry`; the desk's `ConsoleConfig::state_retry`). Nothing is written over
  it before (the problem `state_not_saved`, the event `state_unread`). When the switcher had
  read a setup from the folder already, another disk mounted over it is neither read nor
  written until the switcher starts again.
- **Serve.** `handle` and `events` are for this machine's own clients and give full control.
  For the network, `handle_as` and `events_as` with the `Who` your front found
  (`token_check`).
- **Format.** After `format` answers `restart_needed`, stop the service and start another.
- **Stop.** First stop your web server, and let go of your own `Arc`s of the service and of
  `switcher()`; then `stop(within)`. It ends the push channels and long polls, finishes the
  recordings and waits for the engine's end, `within` and `SwitcherConfig::stop_wait` at most.
  `false`: something still runs, or a recording's file isn't finished (in the log, with the
  event `stream_failed`). A program that is ending anyway calls `close(within)` alone.
