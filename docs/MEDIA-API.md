# The `/api/v1` API: the Node, the Site Manager and the engines they run

For developers of the application that is IDN's UI and anyone driving
IDN from code. IDN has no user interface of its own (no Node panel, no Site Manager pages,
no tray): each computer's IDN Node, its switcher, sound desk, the Site Manager, IDN Data,
listening and viewing are engines with APIs. A host either **embeds** them (Rust libraries, in its own process)
or **talks to** them (HTTP/JSON and a push channel), on the same computer or across the
network. The site's MQTT broker (§8) is where outside systems meet the site; the engines
themselves are driven through this API. The Site Manager's second API, for machines on
its link (`/api/…` on HTTP port 8080, the application's API key: tokens, machines,
values, commands, the inbox, remote support's screen sessions), is in
spec/extensions/idn-site-manager.md §SM.11 and, for a sidecar,
idn-site-manager-sidecar.md.

**API version: v1** (`/api/v1/…`). Additions keep v1; a change that breaks a client gets
v2 beside it. Every surface answers `GET /api/v1/schema` with the JSON schema of its
commands (generated from the Rust types, so it always matches the build).

## 1. The surfaces

| Surface | Library (embed) | HTTP (this computer / network) | Push |
|---|---|---|---|
| IDN Node (each computer) | `idn_node::host::{start, Config}` → `Handle`; clients: `idn_open_protocol::node::Node::connect_to` | 127.0.0.1:29200 (a session from a one-time token) / 29201 (LAN password, or site tokens in a site) | `GET /api/v1/events` |
| Session agent (each desktop session) | `idn_open_protocol::node::session::{Agent, Config}` | — (`idn-session`, `idn session`) | callbacks |
| Site Manager (one a site) | `idn_site_manager::host::{start, Config}` → `Handle` (`run(user, SiteCommand)`) | 29202 (HTTPS `/api/v1/`, site password / users); 8080 (HTTP `/api/…`, the API key: the link's machines) | `GET /api/v1/events`; `/api/stream` (sidecar) |
| Switcher | `idn_switcher::service::{Service, ServiceConfig}` (`command`, `run(Command)`, `state`, `handle`, `handle_as`) | 127.0.0.1:29210 / 29211 (`--lan-password`, or site tokens in a site) | `GET /api/v1/events` |
| Sound desk | `idn_mixer::{Console, ConsoleConfig}` (`command`, `command_as`, `run(Command)`, `state`, `meters`) | 127.0.0.1:29214 / 29215 (as the switcher); the network desk 29219 / 29220 | `GET /api/v1/events` |
| IDN Data | — (program `idn data`) | 127.0.0.1:29212 (the Node's one-time token, or a site token) / 29221 (site tokens) | long poll |
| Display service | — (program `idn display --service`) | 127.0.0.1:29222 / 29223 (site tokens only) | `GET /api/v1/events` |
| Listening on phones | `idn_ffmpeg::whep::Viewer` (`ViewerConfig::listen`) | 29216 (WHEP) | — |
| In-ear mixes on phones (the musician's app) | `idn_iem::receiver::Receiver` (C ABI `include/idn_iem.h`; `media/idn-iem/README.md`) | the desk's 29214 / 29215 (`GET /api/v1/iem`, the push channel) + UDP 29224, multicast 29253 | the desk's `GET /api/v1/events` |
| Watching in a browser | `idn_ffmpeg::whep::Viewer` | 29218 (WHEP) | — |
| IDN Voice | `idn_voice::Voice` (the client protocol: [VOICE-CLIENT.md](VOICE-CLIENT.md)) | the Site Manager's port + 1 (`/voice/api/…`, `/voice/ws`) | its WebSocket |

The Node runs the others as its **services** (child processes it supervises): tick them in
its settings (`apps.switcher`, `apps.mixer`, `apps.display`, `sitemanager.on`, `listen.*`, `data.on`, …;
`idn-node set …`). A host that embeds the Node gets the same: `host::start(Config {
programs_dir, place, … })`, then the services it names run from IDN's programs folder.

- Node `Config::service`: true only when the host runs as the machine's `idn-node` service (normally `place.system`).
- Node `Config::product`, `Config::release_key` and `Config::product_version`: the host's release product, its signing key and its own version; the host carries the Node and installs its own releases (`host::on_host_release`; an install not returned when the process ended is decided at the next start by `product_version`; idn-site-manager.md §SM.9).
- Node `Config::diagnostics`: false keeps the host's own stderr and panic hook (true: copied into the Node's log, crash reports written).
- Site Manager `Config::host`: `Some((spki_hex, name))`, this machine for its certificate after a restore, and at a start where the site never had it (its Node in the site with no code or approval: the Node's `Handle::set_own_site_manager`); `None`: `IDN_SITE_HOST_SPKI` / `IDN_SITE_HOST_NAME`, after a restore only.

## 2. Conventions

- **JSON** both ways. A refusal or failure: a 4xx/5xx status and `{"ok": false, "error":
  "…"}` (`Content-Type: application/json`; the error is a sentence for a person), in
  every IDN program (Voice and the link API too, since 2026-12-02). A refusal also has
  `code`, for the program to act on ("Refusal codes" below). The status: 401 not
  logged in (no credential, or one expired or refused: log in again), 403 logged in but
  not allowed (a role, a token's scope, the change header missing, another site's page),
  400 bad input, 404 nothing such, 421 the wrong host name, 423 locked, 429 too many
  tries, 503 `busy` or not running now, any other 5xx a failure.
- **Commands:** `POST /api/v1/<command>` with a JSON body; answered `{"ok": true, …}` (what
  the command answers beside `ok`). The same commands over the push channel and, in a
  library, as `run(Command::…)`.
- **State:** `GET /api/v1/state` (the switcher, the desk, IDN Data, the display service,
  the Site Manager, the Node: `?after=VERSION` waits up to 20 s for a newer one; the
  Site Manager's and the Node's is their `GET /api/v1/status` with a `version`). Every
  state carries a `version` that grows with every change. In the Site Manager's and the
  Node's pushed `state`, the live figures (uptime, CPU, clock offset, `last_seen`) refresh
  about every 10 s rather than as they tick (their version moves then too); a `GET`
  returns the current ones. The switcher's version moves each second while a timer runs.
- **State schemas (2026-11-19):** `GET /api/v1/state_schema` (the desk, the switcher,
  the display service, the Site Manager (also its `status_schema`), the Node
  (`idn_node::panel_state::NodeStatus`)): the state's JSON
  schema. The desk's, the display service's and the Site Manager's states are made from
  these types (each key typed, deeper parts JSON where they are the engine's own); the
  switcher's is typed down to its inputs and their sources, scenes' layers, buses,
  transitions, mixes, streams and problems, and those parts are made as the types
  (`idn_switcher::service::state_schema::SwitcherState`, which reads a state with
  `serde_json::from_value` and skips keys added later). Tests check every key given is
  declared.
- **One command contract:** the desk checks every command against its typed form
  (`GET /api/v1/schema`) before it runs, from any way in (HTTP, the push channel, OSC, a
  host): an unknown name is `no such command "x"`, a wrong field `cmd: …` (400). An aux
  bus's number may be text (`"bus": "5"`), as a form sends it.
- **Changes need a header** a cross-site page can't send: `X-IDN-Switcher: 1`,
  `X-IDN-Mixer: 1`, `X-IDN-Display: 1`, `X-IDN-Node: 1` (Node API and Site Manager). A browser that sends
  `Origin` must be on the API's own origin.
- **Logins:** on this computer the switcher and the desk need none; the Node's API takes a
  session from a one-time token: the IPC request `panel_token` answers a `url`
  (`http://127.0.0.1:29200/api/v1/session?t=…`), whose `GET` within 60 s answers
  `{"session"}`, sent as `X-IDN-Session` (or `?session=` for a WebSocket); on the
  network a caller shows a **site token** (below), or, on a machine not in a site, logs in
  with `POST /api/v1/login {"password"}` (the Site Manager also `{"user", "password"}`)
  and keeps its cookie (12 hours, or `IDN_LOGIN_HOURS`). Each program part checks four
  passwords at once; a login that gets no turn within 10 s, or whose check
  fails to run, is answered 503 (`busy`, `Retry-After: 1`) and not counted as a wrong
  password: try again in a moment. Five wrong passwords in a minute from one address are
  429 (`too_many`). Right ones sent at once from one address wait for each other within
  the same 10 s, 32 at most (one more: `busy`).
- **Certificates (TLS on the network ports):** on a machine in a site, the network ports
  (Node LAN API 29201, switcher 29211, desk 29215 / 29220, IDN Data 29221, display
  service 29223) present the machine's certificate signed by the **site CA**, with the CA
  after it (spec idn-extensions.md §E.10.11). A client pins the site CA alone: get it
  from the Site Manager, `GET /api/v1/site_ca` (PEM, no login; its key's SHA-256 is the
  status's `site.ca`), or `host::Handle::authority().ca_pem()` in-process. Verify the
  chain to it as usual; the certificate names the machine's host name (and `.local`),
  `localhost`, its LAN IPv4 addresses, 127.0.0.1 and ::1, so a client reaching it by
  address checks the address (an IP SAN) and by name the name. It also carries
  `urn:idn:lan:<machine fingerprint>` for a client that wants to know which machine.
  The key is Ed25519 (TLS 1.3): rustls and other TLS libraries take it, browsers mostly
  don't, so a client offering no Ed25519 (a browser) is given the program's own
  self-signed certificate instead. Renewed by itself (7 days' life, renewed at half);
  joining, leaving and renewals apply without a restart; a revoked machine's lapses within
  7 days. A machine **not in a site** presents the program's self-signed certificate: pin
  the fingerprint the program prints. (It is made once. While its key file can't be read
  the port stays off the network and the log says why; a damaged key is set aside and a new
  certificate made, to be pinned again.) (A phone pinning a desk's own certificate stops
  connecting once that machine joins a site: pin the site CA instead.) The Site
  Manager's own port (29202) stays self-signed.
- **Comparison codes** (a machine joining the site, two computers linking): six digits,
  sent and kept as `"482913"`; show them as `482 913` and never call them a PIN (they are
  compared by two people, not typed in elsewhere). Where one is sent back (the Node's
  `pairs/answer` and `pairs/confirm` `code`), it is taken with or without the space. The
  Site Manager's pending joins (`status`) and the Node's `status` (`code` while pending or
  to confirm) carry it; the library: `trust::show_code`, `trust::same_code`.

### Refusal codes

A refusal of the Site Manager or the Node has `code` beside `ok` and `error`: `{"ok": false,
"error": "no such machine", "code": "not_found"}`; over a machine link it is `{"error",
"code"}`. Act on the code and show the text; the text's words may change. The list is closed:
a client that meets a code it doesn't know (a newer program's) shows the text. In Rust it is
`idn_common::code::Code`, and `idn_common::code::Refusal {code, text}` the error with one: the
Site Manager's hosting calls return it as `SiteError` and the Node's as `NodeError`,
`code::code_of` reads it from an `io::Error`. The Node.js binding's `IdnError` has it as `code`. Where the Node says it: "Why
the Node refuses" (§6).

| `code` | It means |
|---|---|
| `not_signed_in` | No sign-in, no key, or a session, key or access token that isn't (or is no longer) good |
| `not_allowed` | The caller is known but may not do this |
| `needs_approval` | This program waits for approval on the Node, or is blocked there |
| `site_locked` | The machine is locked by its site: change it at the Site Manager |
| `not_found` | No such request, code, user, machine, file, release or page |
| `bad_request` | Something in the request is missing or wrong |
| `machine_offline` | The machine isn't online or connected, or runs no Node; from a Voice client library, it isn't connected to Voice or the link was lost before an answer |
| `machine_refused` | The machine answered, and said no |
| `timeout` | No answer in time |
| `code_wrong` | A join or link code, a PIN or a token's proof doesn't match |
| `code_used` | The join code or token was used already |
| `code_expired` | The join code or token is past its time |
| `code_revoked` | The join code or token was taken back, or the machine was removed or refused |
| `no_link` | This Site Manager or Node runs no link |
| `no_site` | This machine is in no site |
| `in_site` | This machine is in a site already |
| `in_use` | The name, id, port or thing is taken or used by something |
| `conflict` | The right request, but not in the state things are in now |
| `busy` | The same work, or too much work, runs now: try later |
| `too_many` | Too many tries, or too many of a thing |
| `too_large` | Over a size limit |
| `no_room` | The store is full |
| `not_running` | The program or part asked isn't started, is starting or is stopping |
| `turned_off` | The site has switched this off (IDN Voice: voice, messaging or app data), for all of it, for that channel, or for the caller |
| `unsupported` | This build, system or older machine can't do it |
| `outside_failed` | Something outside failed: a storage place, a DNS or tunnel service, a router, a database, a driver |
| `archived` | The file is in the archive: restore it first |
| `ffmpeg_not_found` | FFmpeg is missing |
| `internal` | A fault of IDN's own |

The code is the same at every door of the Site Manager; the HTTP status is not always:

| Refused because | LAN API (`/api/v1/…`, 29202) | Link API (`/api/…`, 8080) |
|---|---|---|
| A field is missing, unknown (old names too) or of the wrong kind | 400 `bad_request` | 422 `bad_request` where the body is read as a whole (`POST /api/updates` with `scope`, `POST /api/users` with `username`); 400 for a value it doesn't take, and for a body that isn't JSON |
| The body isn't sent as `application/json` | not looked at | 415 `bad_request` |
| No such machine | 404 `not_found` | 404 `not_found` |
| The machine is known but isn't connected | 400 `machine_offline` (`link_test`: 503) | 503 `machine_offline` |
| The machine didn't answer in time | 400 `timeout` (`rollback`: 504) | 504 `timeout` |
| An update is offered while one is under way | 400 `busy` | 409 `busy` |
| No staged update to stop | 409 `conflict` | 409 `conflict` |
| Not signed in; not allowed | 401; 403 | 401; 403 |

Most other refusals of a LAN command are 400 whatever their code, so go by the code.

### The push channel

`GET /api/v1/events`, a WebSocket (same login as the API). One JSON message per frame.

- From the server: `{"type": "state", "version", "state"}` at once and on every change
  (every server: the switcher, the desk, the display service, and since 2026-11-19 the
  Site Manager and the Node, whose state is their status; they sent `{"type": "status",
  "status"}` each second before); after `{"subscribe": [names]}`: `{"type": "meters", …}`
  (switcher every 100 ms, desk every 50 ms), the Site Manager's `network_devices`,
  `levels`, `matrix`, `reports` (`{"type": name, name: …}`), the desk's `iem_meters`
  (`{"type": "iem_meters", "seq", "ch"}`, `iem_meter_hz` times a second; §4, In-ear
  monitoring), and everywhere `audit` (`{"type": "audit", "entries"}`: the lines written
  from then on); `{"unsubscribe":
  [names]}` stops them. `{"type": "error", "error"}` when a session ended. Typed failure
  events as they happen, unasked (`{"type": "event", "event", "level", "text", …}`; see
  "Events and problems" below).
- From the client: `{"id": 1, "cmd": "cut", "body": {…}}` → `{"type": "reply", "id": 1,
  "ok": true, "result": {…}}` or `{…, "ok": false, "error", "code"}`, in the order sent (the
  reply has no `id` when the message had none). A command refused (403) is also followed
  by a `denied` event on that channel only.

### Events and problems

Every engine says what goes wrong three ways (idn-node.md §N.41): typed events on its push
channel, `problems` in its state (what is wrong now), and lines in the Site Manager's
log (through the Node; the same event about the same thing once a minute at most, with
`repeats`). Not on MQTT.

- An event: `{"type": "event", "event", "level": "error"|"warning"|"info"|"ok", "text",
  "at", …fields}`. A problem ending: the same event with `level` `ok` and `over: true`
  (or `recovered`, `desk_link`).
- A problem: `{"problem", "level", "text", …fields}` in `problems`.
- `GET /api/v1/events/recent?n=` (switcher, desk, Site Manager): the newest events first
  (the desk's: not for a bus's or an IEM mix's token). The Site Manager's also takes
  `?after=&limit=`: the events after that number, oldest first, 500 at most.
- The Site Manager keeps every event in one journal, its own and the machines' (with
  `fingerprint` and `app`): `GET /api/v1/events/recent` and the push channel give the same
  entries. A program's alert without a name of its own is a `note`. `GET reports` has the
  crash reports and logs, no alerts. An entry's `id` is the journal's own; the id of what
  an event is about (a join request or code, a storage location, a machine's event that
  came with an `id`) is `ref`. An event about a machine has the machine's `name` for
  people (not `site_link_*`, `cloud_backup_*` and what a machine says of its own sites,
  whose `machine` or `fingerprint` says it).
- Library: `idn_web::problems` (`Events`, `LogForward`, `event`,
  `problem`, `denied`, `loss_cause`), `Node::event`.

| Engine | Event | Fields |
|---|---|---|
| all | `denied` | cmd, error (to the refused caller's channel only) |
| switcher | `lost` | input, label, reason, cause (`other_site`, `refused`, `not_found`, `unreachable`, `ended`, `other`) |
| switcher | `other_site` | input, label, reason |
| switcher | `reconnecting` | input, label, attempt, reason |
| switcher | `recovered` | input, label |
| switcher | `gone` | input, source (`over` when listed again); with no source listed at all, only for inputs not connected |
| switcher | `renamed` | input, source, to |
| switcher | `format_mismatch` | input, label, size, fps, program {size, fps}, rate; the size of an input received smaller (`inputs[].small`) is not looked at |
| switcher | `camera_unreachable` | input, label, error (`over`) |
| switcher | `desk_link_lost`, `desk_link` | output, desk |
| switcher | `overloaded` | part (`compositor`, `encoder`), frame_ms, late_frames (`over`) |
| switcher | `delay_short` | input, label, by (`pictures`, `memory`: what cuts it), hold_ms, reached_ms, held, held_mb, held_mb_most: an input's picture delay is cut short by the most it may hold (`over`, with input and label alone) |
| switcher | `stream_auth_expired` | destination, name, error |
| switcher | `stream_failed` | destination, name, error |
| switcher | `dropped_frames` | destination, name, dropped, skipped_pictures, dropped_total, skipped_total |
| display | `lost` | screen, feed, reason, cause |
| display | `other_site` | screen, feed, reason |
| display | `reconnecting` | screen, feed, attempt, reason |
| display | `fallback` | screen, feed, show, reason, gave_up |
| display | `recovered` | screen, feed, after_s |
| display | `decoder_trouble` | screen, feed, failed, failed_total, decode, reason (pictures failed to decode, or GPU → CPU decoding, while playing) |
| display | `playing`, `hidden`, `shown`, `format`, `routed`, `screens`, `stopped` | as §9 |
| desk | `lost` | source, label, inputs, reason, cause (`not_found`, `unreachable`) |
| desk | `recovered` | source, label, inputs |
| desk | `failover` | channel, name, input, backup (`over`: back on its first input) |
| desk | `plugin_failed` | strip (`host`: the plugin host crashed and was started again, with restarts; not one that ended with no plugin in use), error, and where it is one plugin its index on the strip (from 0, as `insert` counts), name and key, as the strip's `inserts` in the state have them; one event a plugin (`over`, with the same index, name and key) |
| desk | `recorder_failed` | folder, path, error. Level `error`: the recording stopped; `warning`: it goes on, but part of it may not be on the disk |
| desk | `disk_low` | folder, path, free_gb, free_bytes (`over`) |
| desk | `x32_unreachable` | address, error (`over`) |
| desk | `card_lost` | part (`input`, `output`, `network`), device, error, errors (`over`) |
| desk | `clock_device_missing` | device: the transmitter chosen as the clock isn't followed (not received, or stopped) for 6 s (`over`) |
| desk | `overloaded` | part `dsp`, block_ms, period_ms, dsp_load_pct, late_blocks, slow_blocks (`over`) |
| desk | `behind` | now, count, last_ms, worst_ms, total_ms, threshold_ms, samples_run (`now` false: times, lasted_ms, episode_worst_ms): the desk started (`now` true) or stopped (`now` false, after 1 s within the threshold) being behind, blocks started more than `behind_ms` late; on a change only; no `over` |
| desk | `iem_phone_dropped` | mix, peer, client, user, reason (`timeout`, `token`), error (why the token no longer holds; null for `timeout`) |
| desk | `feedback` | bus, strip, name, hz, level_db, notch_db (null in `detect` mode); `over` (a ring gone, or cleared): bus, strip, name, hz |
| desk | `osc_client` | what (`joined`, `left`, `subscribed`, `unsubscribed`) and the sender as `osc_clients` lists it (`info`; §4) |
| listening | `listener_dropped` | channel, peer, reason (on the Node's channel and log) |
| Node | `join_denied`, `join_code_expired`, `join_code_burned` | none (`text` says it) |
| Node | `site_error` | error |
| Node | `join_code_wrong` | tries_left (again at each wrong try) |
| Node | `already_in_site` | server (a join code typed for the site the machine is already in: refused) |
| Node | `site_switched` | from, to, from_name, to_name, why (`hand`, `auto`): another remembered site made active (§N.43) |
| Node | `site_revoked` | site, server (`over`): the site removed this machine, said once; once more with `over: true` when it is let in again. The only event for it: a site that refuses a machine it had before is this too, not `join_denied` |
| Node | `site_record_damaged` | site, slot: what this machine kept of a remembered site was damaged and set aside: its address, passphrase and pushed settings are gone until the machine reaches it again |
| Node | `too_many_sites` | max: joining another refused until one is forgotten |
| Node | `site_manager_unreachable` | for_s |
| Node | `two_sites` | sites |
| Node | `clock_unlocked` | state (a lock lost; `over` when locked again) |
| Node | `offline_desk_unsent` | recording, folder, files: mix versions or edit lists made on the offline desk that the site's library doesn't have yet (§4) |
| Node | `offline_desk_discarded` | recording, folder, files: that work discarded on request, one event per folder (`info`; §4) |
| Node | `storage_location_failed` | id (the location's), name, kind, state, code, error, since, last_ok, used_by: a storage location stopped working on this machine (`error`), once until a use or a test of it works again (`ok`, `over`, `since` when the outage began); one tried out that never worked and that nothing uses is not told of |
| Node | any program's event | its fields, `app` |
| Site Manager | `online`, `offline` | fingerprint, name, machine (its MQTT topic level); `online` over the link also tags, version, transport, address, clock_offset_ms, compat, on the LAN transport (`trust`): a machine's first connection and the end of its last, one entry each however it is connected; a machine whose WebSocket link ends and that is linked again within a second has neither (its move to QUIC is no outage), though the machine list shows it away meanwhile; a machine that stays connected over a restart of the Site Manager isn't `online` again (an orderly stop of the Site Manager closes the links, so a machine connected only by its link is `offline` at the stop and `online` after it), one not back 60 s after it (`IDN_EVENTS_BACK_S`) is `offline`; none beside a `left` or `revoked` |
| Site Manager | `joined` | fingerprint, name, machine, kind, method (`code`, `approval`, `token`) |
| Site Manager | `left`, `revoked` | fingerprint, name, machine: a machine left the site by itself; was removed from it |
| Site Manager | `compat_changed` | fingerprint, name, machine, tags, from, to (`ok`, `too_old`, `too_new`, `unknown`), version, previous_version, engine, min, max, reason: a machine's version started or stopped working with this Site Manager, once per change (the problem `version_mismatch` stays in the lists while it lasts). Also when this Site Manager itself was updated and works with other versions than when it last ran: at its start, once for each machine that changes by it (`version` and `previous_version` the same then) |
| Site Manager | `service_failed`, `update_failed`, `update_rolled_back` | fingerprint, machine, name, service/line, version/error (`over`) |
| Site Manager | `clock_unlocked` | fingerprint, name, state (`over`): told by the machine or by site monitoring, whichever sees it first, once |
| Site Manager | `clock_offset`, `link_down`, `link_slow`, `stream_loss` | fingerprint, name, link / stream (`over`) |
| Site Manager | `join_denied`, `join_refused` | machine, name, fingerprint. `join_refused`: a machine denied or removed before asks to join again; told once while it goes on asking (a machine left switched on does, every few seconds), and again after `clear` or once a day. It has no `over` |
| Site Manager | `join_code_wrong` | machine, name, address, tries_left |
| Site Manager | `join_code_burned` | ref (the code's), why |
| Site Manager | `join_code_expired` | ref (the code's) |
| Site Manager | `join_code_used` | ref (the code's), machine, name, fingerprint |
| Site Manager | `join_requested` | ref (the request's), machine, name, kind, fingerprint, code, address, by_code: a machine asks to join and waits to be approved |
| Site Manager | `join_cancelled` | ref: that request was withdrawn |
| Site Manager | `join_withdrawn` | machine, name, fingerprint: a machine withdrew, its code wasn't confirmed on it |
| Site Manager | `key_requested` | ref, client, machine, name, fingerprint (the last three: the machine the request came through), pin, code_ok: a program asks to pair |
| Site Manager | `key_request_cancelled` | ref: that pairing ended unanswered |
| Site Manager | `join_waiting` | fingerprint, machine, name, token (the enrolment token's id), tags: a machine asks to join with a token and waits to be admitted |
| Site Manager | `join_waiting_ended` | fingerprint, machine, name, token, admitted: it was admitted or refused |
| Site Manager | `site_link_slow` | machine, fingerprint, reasons (`rtt`, `loss`, `test_up`, `test_down`), rtt_ms, bandwidth: a machine's link to the Site Manager counts as slow, once as it starts (`warning`) and once as it ends (`ok`, `over`) |
| Site Manager | `site_link_tested` | machine, fingerprint, transport, test: a link test ended (`info`; `warning` under what was needed; `error` failed) |
| Site Manager | `site_backup_failed` | error, last_ok: a scheduled site backup couldn't be made (said at once, not when the next is due, when no passphrase is set), once until one is made again (`ok`, `over`, with `file`); one made but not sent shows in the location's event. Also said once when the schedule's file was damaged and set aside: scheduled backups are off until set again |
| Site Manager | `cloud_backup_failed` | machine, fingerprint, job, folder, error, failed_at, retry_at, last_ok, no_files?: a cloud backup copy failed after its last finished run (not for an outage of its storage location: that has its own event), once until it finishes again (`over` then; `gone` when the copy is no longer made); with `job` and `folder` empty, the whole backup: it is on with no storage location to copy to (none chosen, or not in the list), once until it has one or is turned off (`over`); `no_files: true` when its machine holds no files for it now (a disk not attached, a folder emptied) |
| Site Manager | `cloud_backup_overdue` | machine, fingerprint, job, folder, last_ok, days, since: a copy not finished for `overdue_days` (`over` when it finishes; `gone` as above) |
| Site Manager | `cloud_backup_verify_failed`, `cloud_backup_verified` | copies, failed, files, checked, bytes, missing, mismatched, unreadable, took_ms, error, only {job, machine}, folders (the copies not whole) |
| Site Manager | `cloud_backup_restored`, `cloud_backup_restore_failed` | job, machine (its folder; "" for the Site Manager), fingerprint, mode, as_of, fetched, bytes, aside, beside_count, failed_count, error: a cloud restore ended (`info`; `error` when it couldn't be done or some files couldn't be restored; nothing for a look or one stopped) |
| Site Manager | `storage_location_failed` | ref (the location's), name, kind, state, code, error, since, last_ok, used_by: a storage location stopped working on the Site Manager's own machine (a machine's own comes from its Node) (`error`), once until a use or a test of it works again (`ok`, `over`, `since` when the outage began); one tried out that never worked and that nothing uses is not told of |
| Site Manager | any machine's event | its fields, fingerprint, app, name (the machine's, unless the event has its own); not a machine's `join_denied` or `join_code_*`, which the Site Manager tells itself |
| Site Manager | `note` | fingerprint, app, name: a program's alert without a name |

`problems` per engine: switcher `lost`, `format_mismatch`, `camera_unreachable`,
`desk_link_lost`, `gone`, `renamed`, `overloaded`, `delay_short` (`{input, label, by, hold_ms,
reached_ms, held, held_mb, held_mb_most}`), `stream_auth_expired`,
`stream_failed`, `stream_trouble` (`{destination, health, why}`: a stream or recording in trouble
for more than 4 s, or at once when its rate was lowered: reconnecting, behind, nothing to send,
pictures skipped, a disk that can't keep up; `health` `warning` or `error`, the problem's level
too; until it is well again; not one that is `stream_auth_expired` or `stream_failed`; a problem
only, no event), `disk_low` (`{destination, path, free_gb, free_bytes}`: a recording's disk almost
full, a warning under 5 GB or 5%, an error under 1 GB, until over 10 GB and 10% are free or the
recording stops; a problem only), `setting_not_restored` (`{input, label, setting, error}`: a saved setting
that couldn't be given back; a problem only, no event), `input_not_restored` (`{input, label,
uid, error}`: a saved input that isn't here yet, at the start or from a setup: a file not there,
or a network address or the site's library that hasn't answered, which neither waits for. It is
among the inputs with its id and place, its `source` `{"waiting": why}`, so what names it
stays; kept in the saved inputs and tried again every 30 s, and once the Node is there, a
long fetch or a silent server holding up none of the others; a problem only), `state_not_saved`
(`{file, error}`: a file of what the switcher keeps between runs couldn't be written, such as on
a full disk, so a restart would bring back what it had before; until that file is saved; a problem
only), `gpu_read_failed` (`{input, error}`,
the input's `read_back_error`: its pictures, kept on the GPU, can't be read back from there and
the last one read stays; a problem only), `file_failed` (`{input, path, error}`: a file, or a
list's item, that can't be read; its last picture stays and a looped one is opened again until
it can be, the same error as the input's entry in `media`; for a list, `path` is the skipped
item's, whatever the list does since, until that item plays or leaves the list; a problem only);
display `lost`/`gave_up`, `screen_failed`, `card_lost`; desk `lost`, `failover`,
`plugin_failed`, `recorder_failed`, `disk_low`, `x32_unreachable`, `card_lost`,
`clock_device_missing`, `overloaded` (with `for_s`), `state_not_saved` (`{file, error}`: a file
of what the desk keeps between runs (its settings, its switcher inputs, the last snapshot's
name) couldn't be written, such as on a full disk, so a restart would bring back what it had
before; until that file is saved; a problem only); Node (`status.problems`) as its events above; Site Manager
`status.attention` (below).

The desk sends its typed events only to callers that see the whole desk (not a bus's or
an IEM mix's token); `denied` goes to any caller refused (read-only, outside its scope,
the desk locked). A desk's push channel sends a state only when what that caller sees
changed, its `version` aside: an IEM mix's phone isn't sent anything for a FOH fader
(spec idn-mixer.md §M.27).

### Per-control sequence numbers

A change may name its control and a number that only grows for it: over the push channel
`"control": "ch1.fader", "seq": 57` beside `cmd`; over HTTP the headers `X-IDN-Client`
(the client's own id), `X-IDN-Control`, `X-IDN-Seq`. A change older than the last applied
for that control (a late arrival) is answered `"skipped": true` and not applied. Without
them, changes apply in arrival order.

- Over the push channel every server honours them, counted per connection. The HTTP
  headers are honoured by every server: the switcher, the desk, the display service, the
  Site Manager and the Node.
- A refused change (a locked desk, an error) does not use up its number: the same number
  may be sent again.
- A control not changed for 30 seconds is forgotten, so a client that starts again may
  count from 1.

### Who may do what: tokens, scopes, the audit

(idn-site-manager.md §SM.3.5, idn-site-manager.md §SM.3.6.) The **same computer** (127.0.0.1) stays open: everything,
written in the audit as `local`. **Callers on the network** show a token the Site
Manager signed with the site's own key; the engines check it with the site's
certificate their IDN Node holds. A machine not in a site keeps its LAN password.

- **Getting one:** `POST /api/v1/token {"aud": {"engine", "machine"?}, "scope", "ttl_s"?}`
  on the Site Manager, logged in (`SiteCommand::Token`), answers `{ok, token, scope, aud,
  iat, exp, jti}`. `engine`: `desk`, `switcher`, `display`, `data`, `node`, or
  `app:<name>` for a hosting program's own API (`app:myapp`; it checks them with
  `host::Handle::verify_token(token, "myapp")`: the site's signature, the audience, the
  life, the user's tokens not withdrawn; the answer is a `SiteToken` (`claims`, reached
  through it too: `t.sub`, `t.scope`, and `role`: a site user's role now at most the
  token's, a name of the host's own a viewer (`read`) or an operator (`control`), never
  an administrator; a named key its scope's); issue them for any machine. A program of the
  site's on one machine (a display box's own API) issues them for that machine's
  fingerprint and checks them there with
  `web::TokenCheck::from_enrollment("app:NAME", membership).pinned()`: another machine's
  token is refused ("the token is for another machine"), and so is one for any machine
  (`*`, `TokenError::NotPinned`). With an embedded Node:
  `Handle::token_check("app:NAME").pinned()` (it follows the membership as the Node
  replaces it); IDN's engines refuse `app:` tokens and the app refuses theirs. A named API key it
  checks has its `last_used` noted, at most once a minute, as the Nodes report keys
  used elsewhere. A host makes and revokes keys through its handle too:
  `run_from("admin", &caller, &SiteCommand::ApiKey { name, aud, scope })`, answered once
  with `{id, key, …}`, `SiteCommand::ApiKeyRename { id, name }` and
  `SiteCommand::ApiKeyRevoke { id }`);
  `machine`: a machine's fingerprint, none or `*` for any of the site's; `ttl_s` up to
  43200 (12 hours, the default).
  - By role: a viewer gets `read`; an operator anything but `control` of the Node or of
    a program's engine (`app:*`, e.g. `app:myapp`: that amounts to the host's site
    administrator), `app:voice` excepted (its `control` keeps the operator an operator
    in Voice, never more); an administrator anything.
  - On the link API, `POST /api/token` (a site user's `app:site-manager` access token as
    Bearer) never issues `app:site-manager` itself (403: a token can't renew itself),
    and the new token's `exp` is capped at the presenting token's.
  - A host in-process: `host::Handle::issue_token(user, &TokenAud, scope, ttl)` (or
    `issue_token_from(user, &Caller, …)`, audited with the caller's address and client)
    for its own users (no role checked: the host asks for the scope its user may have), and
    `Handle::withdraw_tokens(user)` (with or without the LAN API). Issue them under a
    name per user or client, not `admin`: one person's tokens can then be withdrawn
    alone, and setting the site password withdraws every `admin` token. The name: 1 to
    64 characters, no control characters, no space at either end, not
    starting with `key:` (the API key's caller is `key:link`), `handset:` or `driver:`, not ending with ` (guest)`, ` (feed)`
    or ` (source)` (refused otherwise: those are IDN Voice's own principals'; `phone:alice`
    and `app:pc1` are fine). Making a site user withdraws tokens issued earlier under
    the same name.
- **Scopes:**
  - `read`: GETs, the state, meters, the push channel's topics, the audit; every change
    refused, 403 `read-only`.
  - `control`: everything.
  - `bus:<bus>` (the desk; a streaming program's bus): one bus, `bus:main`,
    `bus:aux:N`, `bus:group:N`, `bus:matrix:N`, or by name `bus:name:NAME` / `bus:NAME`
    (`bus:stream`: the bus named "Stream", found each time the token is used). It
    changes the channels' sends into that bus and the bus's master, nothing else (403
    `outside this token's bus (…)`), and sees that bus alone. Details in §4 below.
    Another engine treats it as `read` (changes: 403 "…not supported yet").
  - `iem:<mix id>` (the desk; a musician's phone): `iem_mix` on that mix alone (also
    while the desk is locked); every other change 403 `outside this token's IEM mix
    (…)`. It reads the IEM channels and its mix (`state`, the push channel), the IEM
    channels' meters, `controls`, `schema` and `GET /api/v1/iem`; other pages 403; no
    audit. It may take the IEM flow (idn-iem.md). Details in §4.
    Another engine treats it as `read`. A token may name several mixes,
    `iem:<mix>,<mix>,…` (at most 64): `iem_mix` on each of them, and the phone switches
    between them without reconnecting.
- **Showing one:** `Authorization: Bearer idn1.…` on any request. On the push channel the
  same header, or `?token=` on the upgrade, or a first message `{"token": "idn1.…"}`
  (answered `{"type": "token", "ok", "user", "scope"}`; nothing is sent before it, and
  the channel ends after 10 s without one). The channel ends when its token expires or is
  withdrawn.
- **Refused (401):** a forged token, another site's, another engine's or machine's, one
  expired (60 s of clock difference allowed), one issued before its user's "not before",
  one revoked by its id.
  No credentials at all: 401 `not logged in` too (was 403 until 2026-12-02).
- **Withdrawn:** removing a user, or changing their role or password (the site password:
  `admin`), sets their "not before" now; every machine gets it as the site option
  `tokens.not_before.<id>` and refuses their earlier tokens at once.
- **Revoked one by one:** a single token, by its id (`jti`), from the Site Manager's
  command line only: `idn-site-manager tokens [--user NAME]` lists the live ones (id,
  user, issued, expires, engine, machine, scope; from a record of what was issued kept in
  the site's store, never the tokens themselves), and `idn-site-manager revoke-token ID
  [ID…]` revokes those (an id not in the record, or expired, is refused and nothing is
  written). `admin-password` offers the same for the administrator's tokens (the
  "advanced" answer, or `--revoke-tokens ID,ID…`). The command line marks them; the Site
  Manager sets the site option `tokens.revoked.<jti>` (its value the token's expiry)
  before anything is served at its next start, or while it runs within 5 seconds; every
  machine gets it and refuses that token, the user's other tokens going on. A mark past
  its token's expiry stops nothing and is dropped. With the built-in database
  (`site.redb`), `tokens` and `revoke-token` need the Site Manager stopped (it holds the
  database open), and the marks are a file in its folder, read at its next start. With
  the state in Postgres (`IDN_STORE`, `IDN_STORE_SCHEMA`), they connect to its database as
  it does, running or not, and the marks are notes there: taken by the running Site
  Manager within 5 seconds (with its panel or not, a sidecar or a tenant too), else at
  its next start. Run as root, the command line gives what it writes in the folder to
  the folder's owner (the service's).
- **The site password reset from the command line:** `idn-site-manager admin-password
  [--keep-tokens | --remove-tokens | --revoke-tokens ID,ID…]` (the password from
  `IDN_SITE_PASSWORD`, else the first line typed; a flag not understood is refused with
  the usage). The administrator's tokens are kept unless `--remove-tokens` (or the
  answer `remove` at a terminal) withdraws them all: a running Site Manager does so within
  5 seconds, else its next start. The choice holds for that one reset only. With the
  state in Postgres the password and the choice also go into its database as a note, so
  a Site Manager whose folder isn't the command line's takes them too, the same way. The reset
  replaces a password file that can't be read, as does `IDN_SITE_PASSWORD` at a start (which
  then withdraws the administrator's tokens); a change in the panel or the API is refused
  meanwhile.
- **The record of what was issued:** at most 10,000 tokens, and at most
  `IDN_TOKENS_PER_USER` (default 200, 10 to 10,000) of one user's. Past either, that
  user's own that end soonest leave the record; only a user with none other there pushes
  out the soonest ending of anyone's. A token left out still ends at its time and with
  its user's "not before", but can't be revoked by its id (said in the log).
- **Format:** `idn1.<base64url(claims)>.<base64url(Ed25519 signature)>`; library:
  `idn_open_protocol::trust::token` (`Claims`, `Scope`, `sign`, `verify`, `peek`),
  `web::TokenCheck`, `web::Who`, `web::PasswordGate::with_tokens`/`tokens_only`.
- **The audit (every engine):** `audit.jsonl` in its state folder, one line per change in
  the Site Manager's format: `{at, user, peer, client, action, ok, error, detail}`
  (`detail` the body with secrets cut, `client` the `X-IDN-Client` header). `user` is
  `local`, `lan-password`, the token's user, `osc ADDR`, `surface` or `cue`
  (the Site Manager: the user logged in). `action` is the command's name (`cut`,
  `route`; the Site Manager's were its paths, `/api/v1/route`, until 2026-11-19).
  Refused changes are written too. A control moved continuously by one caller (a fader)
  is one line with its last value and `repeats`. Kept two years or 50,000 lines.
  `GET /api/v1/audit?n=` (newest first, default 200, up to 5000); on the push channel
  `{"subscribe": ["audit"]}` → `{"type": "audit", "entries": […]}`. Library:
  `Service::audit()`, `Console::audit()`, `web::audit::Audit`.
- **The Site Manager's audit** is the site's one (idn-site-manager.md §SM.3.3): with its
  link component (how it runs by default) the store's `audit` table, the same records on
  `GET /api/v1/audit?after=&n=` and `GET /api/audit?after=&n=` (one read: newest first,
  after `seq` `after`, default 200, up to `IDN_AUDIT_PAGE`, 5000), each with `seq`,
  `time_ms` and `machine` besides the fields above; with `--no-link`, `audit.jsonl` as
  the engines'. Every operation both Site Manager APIs offer answers the same, with the
  same status for the same refusal (idn-site-manager.md §SM.11.1). A program
  keeping its own store gives its `web::audit::Audit` a `web::audit::Sink`
  (`Audit::set_sink`).
- **Embedding:** the switcher's `Service::handle_as(request, who)`, `command_as(who, …)`,
  `run_as(who, Command)`, `events_as(ws, who)`; the desk's `Console::command_as`,
  `events_as`, `command_answer_as`, and for a bus or IEM token `permits`, `state_for`,
  `meters_for`, `controls_for`; `Service::token_check()` / `Console::token_check()` for a network
  front of the host's own (`web::lan::front`); a switcher whose Node may come later
  (`Service::attach_node`): `Service::token_check_to_come()`, which refuses every token until then.
- **OSC and the desk's Mackie surface** stay full control on the LAN (OSC limited by
  `--osc-allow`, no token), written in the audit as `osc ADDR` and `surface`.

## 3. The switcher

Library: `idn_switcher::service::Service::start(ServiceConfig { switcher, dir, inputs,
node, rate, machine_rate, recordings })` (several may run in one process, each with a `dir`
of its own; `recordings`, the program's `--recordings DIR`: the folder recordings go in,
default `Videos/IDN Recordings`), then `command(name, &json)`,
`run(Command::…)` and its typed helpers, `state()`, `handle(request)` (the whole HTTP API
in-process), `events(websocket)`, `close(within)`. `SwitcherConfig::local_cue_web` (the
program's `--local-cue-web`): cues' web requests and OSC messages may go to this machine.
The files in `dir` are the running service's: what the state shows of them (setups, shows,
destinations, the next format) is read once, and again when the service writes them. The
engine alone:
`idn_switcher::Switcher` (no saving, shows, players or streams).

HTTP `GET`: `state`, `schema`, `meters`, `multiview.jpg`, `input.jpg?id&w`,
`monitor/listen?from=N` (8-byte first frame number, then 16-bit stereo PCM at
`X-IDN-Rate`), `cards`, `addresses`, `screens`, `fonts`, `title_templates`,
`filters_schema`, `events`.
Commands: see `GET /api/v1/schema` (`Command`): the buses and transitions, inputs and
their editors (titles, scenes and their layers, global layers, slideshows, lists, PTZ,
virtual shots), sound and monitor, the multiview, screens, captions, the show and
Planning Center, setups and undo, mixes, streams and recordings, starters.

The OBS model (spec §S.3, §S.5, §S.7, §S.12):
- **Only scenes go on the buses.** `program`, `preview`, `cut`/`auto`/`tbar` (on them),
  `mix_program` and `mix_preview` take a scene; an input is refused ("put it in a
  scene"). The first scenes added fill program and preview; inputs fill nothing. Saved
  data (a cue, a saved show, a mix in `mixes.json`) that puts an input
  on a bus fails as the command does (a saved mix's bus stays empty).
- **Layers.** A scene's `items` are its layers, bottom to top, at most 16, each with a
  stable `id`, `name`, `volunteer` (volunteers may toggle it; a flag for the UI), `fade`
  (seconds, default 0.5) and `global` (a global layer's copy, or null). `scene_items {id,
  items}` still replaces the list; a layer sent with an `id` the scene has keeps it (also
  when its input was removed since), one without gets a new id. `scene_layer_visible {scene, layer, on}` shows or hides one layer
  by id, fading over its `fade`; live (not an undo step). `scene_item_sound`
  takes `layer` (the id) or `item` (the place).
- A scene of one full-frame layer passes its input through: the bus shows the input's
  own picture, fitted as before (no drawing, no added latency).
- **Global layers** (they replace the 8 overlays: `overlay*` commands and the state's
  `overlays` are gone). `global_layer {layer, add_to_scenes?}` defines one (a layer object;
  with an existing `id`, changes it) and answers its `id`; it is added to every scene made
  from then on (as `layer.visible` says), with `add_to_scenes: true` also on top of every
  scene there is. A change reaches every scene's copy, which keeps its place and
  visibility. `global_layer_remove {id}` removes it and its copies. State
  `global_layers`. At most 16. Undoable.
- **No input limit.** An input not in use doesn't receive: in use is in a scene (shown or
  hidden layers) on program, preview or a mix, on the multiview while it is drawn (at its
  tile's size), a stinger or luma pattern, recorded, heard, soloed, a network-controlled
  camera, or `keep_active {id, on}` (kept for that input). Unused for 10 s, it disconnects.
  State `inputs[].active` (receiving now) and `inputs[].keep_active`; `inputs[].program`
  and `preview` are its tally (shown there, through a scene too).
- **Multiview.** `multiview_layout {tiles}` sets a layout: tiles `{kind: program|preview|
  input|scene|mix, id, rect: [x, y, w, h] (fractions), label, tally}` in drawing order, at
  most 128; `tiles: null` the default (preview and program on top, every input and scene
  below, growing). `multiview {output}` sends it as `NAME Multiview` or stops, at run
  time. Scenes are drawn at their tile's size. State `multiview {tiles, output, custom}`.
  Kept (`multiview.json`).

What a UI no longer works out for itself:
- `title_templates`: the built-in styles (`lower`, `two`, `caption`, `centre`, `corner`,
  `clock`, `count`, `score`; `"built_in": true`, `label`, `about`) with the saved ones (a
  saved one of the same name wins). `add_input {template, text?, label?}` makes a title
  from one (label from `text`, cut at 24 characters; text needed but for clock/count/score).
- A title referring to `{timer:countdown}` makes a 300 s "countdown" timer if none.
- `filters_schema`: `{filters: [{type, name, settings: [{key, kind: number|colour|file|
  check, default, min, max, step, about}]}], max}`, the parser's own ranges and defaults.
- `slide {action, n?}`: the slideshow or list on program (in its scene), else preview,
  else the first.
- `input_delay {id, picture_ms?, sound_ms?}` (lip sync; one not given stays): an input's
  pictures shown `picture_ms` later (0 to 2000) with its own sound, and its own sound
  `sound_ms` later than its picture (−500 to 2000; below zero its picture waits
  instead). The state's `inputs[].delay {picture_ms, sound_ms, held, held_mb,
  held_mb_most, hold_ms, reached_ms, cut_short}` (the pictures held now and their
  memory as allocated; the most an input may hold, `IDN_SWITCHER_HELD_MB`, each input's
  own; the hold asked for and the one reached; while the most held cuts the hold short,
  `pictures` or `memory`, and a `delay_short` problem). Kept for that input (not by its
  label: two inputs of one label each have their own); comes back at start and when undo
  brings the input back. An input a host program adds with `Switcher::add_input` is known
  by its label and keeps them over restarts. The sound that
  comes without pictures (a desk's mix, a card) has `audio {delay_ms}` (0 to 2000),
  the same whichever input shows; it holds no input's own sound.
- Setups (`setup_save`/`setup_load {name}`) also keep the inputs' sound offsets, the
  program's transition (a luma wipe's pattern by label), the 8 stingers, the global layers,
  the multiview and the inputs kept active (`setup_save` answers an error, and saves
  nothing, when one of the switcher's files is there but can't be read); `setup_load`
  applies them before it answers (the state after it shows them). A setup saved before these
  leaves them as they are. Mixes keep their transition's wipe edge and luma pattern too.
  `setup_load` answers `{"missing": [{part, name, error, waiting}]}`: what isn't here as the
  setup has it (empty: all of it is). `part`: `input`, `scene`, `global_layer`, `mix`,
  `multiview`, `timer`, `program`, `show` or `setting` (an input's filters or other setting,
  `name` the input's label); `waiting: true`: it is kept as saved and comes by itself once
  it can (a file or server not there yet). A setting whose file takes longer than half a
  second to fail isn't in the answer: it is a `setting_not_restored` problem.
- State: `transition.soft` and `mixes[].transition.soft` (a wipe's edge),
  `mixes[].transition.luma` (as the program's `transition.luma`).
- `iso_add` without `file`: the input's label (`_` for other characters) + `.mp4`.
- `timer` `seconds`: a number or `"m:ss"`/`"h:mm:ss"`; `until`: `"HH:MM"`.
- Slideshows' and lists' `from`: files split at `|`, or one folder (no file extension).
- A slideshow's picture that can't be read leaves the last one showing, and is read again every
  5 s while it is the one to show.
- Title field names with `{` or `}` are refused.
- Cues: `cue_add {cue?, at?}` (answers `n`), `cue_update {n, cue}` (the keys given),
  `cue_delete {n}`, `cue_move {n, to}`; these and `show_set` take `if_version` (refused if
  the show changed) and answer the new `version`; all undoable. Headers can't be fired or
  stood by.
- State: `show.version`; `inputs[].summary` (a title's text, fields filled, 40
  characters); `inputs[].source.virtual.crop`/`to_crop` (`[x, y, w, h]`, the engine's);
  `streams[].kind` (`stream`|`recording`) and `streams[].sent_history` (`[{at, kbps}]`,
  every 2 s, 2 minutes); `network_sources` without this switcher's outputs.
- State: `media[id].list.items[]` have an `id` (`list_items` takes them back, so a file
  listed twice stays the item it was), and `media[id].list.skipped` (`{id, path, error}`) is
  the last item that couldn't be played, until it plays or leaves the list.
- State: `streams[].disk_cuts` (a recording: files ended and begun again because the disk
  couldn't keep up; a warning while above 0). A stopped recording whose file couldn't be
  finished stays in `streams` as `failed`, with `stream_failed`, until removed again.
- State: how each stream and recording does now is its `health` (`ok`, `warning`, `error`) and
  `why`, a recording's disk its `disk_free` and `disk_total`; what is wrong and lasts is in
  `problems` ("Events and problems", §2). There is no list of past alerts: they go to the log
  and to the Site Manager.
- Addresses in the state (inputs, media and lists, titles, filters, the show's cues) and in
  errors are shown without their secrets: `user:***@` (a login without a password, such as a
  token, as `***@`), `token=***` (and the other key words in a query),
  `rtmp://host/app/***`. One sent back as shown through `title`, `filters`, `list_items`,
  `title_template`, `show_set` or a cue command keeps the secret it had; `add_input` does
  not, so send it the whole address.
- A `file` input may be an address this side listens at (`tcp://0.0.0.0:9000?listen=1`):
  `add_input` then answers only when a sender has come, and nothing ends that wait. SRT that
  listens (`srt://…?mode=listener`) is a `stream` input, not a `file`: as a file it is given
  up after `IDN_MEDIA_OPEN_WAIT_S`.
- `address_whole` answers one of those addresses whole, as `address`, for an operator to
  type into an encoder: `{input: id or label}`, `{destination: id}`, `{stream: id}` (a
  running one; a backup has its own id), `{cue: n}` (from 1) or `{template: name}`, one of
  them. Where the place holds several, `at` says which, as a JSON pointer: an input's as
  the state has it (`/source/title/data/from`, `/filters/0/file`) with its entry of the
  state's `media` under `/media` (`/media/stream/url`, `/media/path`,
  `/media/list/items/2/path`); `/url` or `/backup` of a destination; `/actions/0/body/url`
  of a cue; `/data/from` of a template. Without `at` and with several, the error lists them.
  Only for an administrator: this machine without a token, the hosting program, or a login
  with the switcher's password. A site token gets 403, whatever its scope, and a cue can't
  run it. `Service::command` has no caller to check: a program that passes on its own
  users' commands uses `command_as` or checks them first. The audit says who asked, not the
  address; don't keep or log the answer.
- Labels may repeat. A command that names an input by label takes the first.
- The program's transition, stingers, sound and captions' settings are kept between runs.
  What is on program and preview comes back only after the switcher's own restart for a
  new `format`.

**Added 2026-11-18.** `add_mix {format, name, follow: true}`: a version of
the program in another shape (its scenes and transitions, centre-cropped; its own bus
commands refused). `destination_save {id?, name, body}` → `{id}` (body: as `stream_add`; a `size` in it, as in
`stream_add`, has even sides of 64 to 8192, else `bad_request`),
`destination_remove {id}`, `go_live {ids}` → `{started, errors}` (one that runs already isn't
started again: `already running` in `errors`); the state's
`destinations: [{id, name, kind, target (no key), codec}]`. `streams[].live_since` (Unix
s) and, for recordings, `disk_free`/`disk_total`. `GET /api/v1/scene.jpg?id=N&w=320`.
`scene_snapshot {id, desk, snapshot}` (inputs' `on_air_snapshot`). `scene_layer_visible
{…, fade}`. `captions {on, layer}`. Layers' `locked`. `cpu_percent`.

## 4. The sound desk

Library: `idn_mixer::Console::start(ConsoleConfig { … })`, then `command(name, &json)`,
`run(Command::…)` and its typed helpers, `state()`, `meters()`, `events(websocket)`; the
program around it (`idn mixer`) adds HTTP. HTTP `GET`: `state`, `schema`, `meters`
(`ch[i]` = [in peak, in RMS, out peak, out RMS, gate, comp, limiter, de-esser gain
reductions], `out[j]` = [peak, RMS], `bus_gr`, `lufs` [M, S, I]), `spectrum?channel`,
`plugins`, `plugin_levels`, `plugin_params`, `routing`, `routing/levels`, `recordings`,
`controls`, `feedback`, `events`. Commands: `GET /api/v1/schema`. Locked (`lock`), only these are
taken: `lock`; a musician's own IEM mix (`iem_mix`, a phone's `iem_playing`);
`identify_input` and `identify_receiver` (without a tone: a tone is refused while locked),
`latency_test`, `osc_clients`; a recording's markers (`record_marker`, `marker_add`,
`marker_set`, `marker_delete`); the track player (`player_load`, `player_play`,
`player_pause`, `player_stop`, `player_next`, `player_jump`, `player_loop`,
`player_count_in`; not `player_patch`); and `recording_desk`, `peaks_make`, `moves`,
`edit_get`, `edit_history`.

State, for drawing the desk without knowing its layout:
- `strips`: every strip in order (channels, main, aux 1–16, groups, matrices, FX,
  headphones, DCAs), each `{kind, index, label, number, short, command, plugins, meter,
  bus_ext, outputs}`; `command` is the address to change it (`{"cmd": "group", "group": 2}`),
  `meter` where its levels are in `meters` (`{"ch": i}` or `{"out": [a, b], "bus_gr": k}`);
  channels add `lead`, `linked`, `input`, `on_b`; DCAs `members`.
- `desk_sizes` (aux, groups, matrices, fx, dca, mute_groups 8, buttons, eq_bands 8,
  geq_bands 31, …), `matrix_sources` (a matrix's `sources` in order: name, label, bus_strip).
- Snapshots (saved desk states; "scenes" before 2026-11-18): `snapshots` (their names),
  `snapshot` (`{name, changed}`: the one last saved or recalled, and whether the desk has
  changed since); commands `snapshot_save`, `snapshot_recall` (with an optional `scope`),
  `snapshot_delete`; a user button's action `snapshot:NAME`.
- Derived: `buttons_lit`, `any_solo`, `dsp_load_pct`, `latency_ms`, `pending_restart`
  with `restart_for` (`rate`, `block`).
- Whether each source is locked to the desk's clock, in words to show beside it: `lock`
  `{state, detail, why_stopped}` in each of `lanes` (a routed transmitter's, `tx`, or an
  in-process feed's, `feed`) and in `cards.input` and `cards.output`. `state`: `locked`
  (the samples pass through untouched; `detail` says how many ms were adjusted) or
  `correcting N ppm` (the drift measured, resampled); `why_stopped`: why passing through
  last stopped (`the source paused`, `a jump in time`, `the clocks drifted`, `the site
  clock came or went`, `the latency held changed`, `the sound moved against the clock`),
  `it has not been locked yet` for a lane
  that never was, null while it is locked for the first time. The figures behind it:
  `through`, `through_fixed_ms`, `calm_drift_ppm`, `through_ended` (empty if it never
  ended), `correction_ppm`.
- What each of those lanes' latency follows, beside `lock`: `adaptive`, `target_ms`,
  `jitter_ms` (how late its blocks arrive) and `card_late_ms` (how late the consumer's
  callbacks run), both the latest of the last 30 s. `target_ms` comes down to what the two
  need together with a fifth more (no lower than the most that was in the last 15 minutes),
  1 ms every 5 s, resampled in at 200 ppm
  (`LaneConfig::slew_ppm`); a lane is `correcting` for all of that way and `locked` again
  15 s after it ends. In sound with quiet moments a locked lane stays locked and takes each
  step in one of them. More than 10 ms above the need it comes down up to four times as fast
  (1 ms every 1.25 s, 800 ppm), `correcting`; the latency held is then up to about 6 ms
  behind `target_ms`.
- When such a lane runs dry (`underruns`), `target_ms` rises by up to 2 ms, or to what was
  measured to be missing when that is up to 8 ms, and doesn't come down below that for
  10 minutes. When it runs dry again (after 30 s or more of calm, and within twice that
  time) the rise is 4 ms and held for 20 minutes, then 8 ms and 40 minutes.
- What a stall looks like there. The sender or the network: `jitter_ms` jumps by its length,
  `card_late_ms` doesn't. The receiving program: both jump. Its sound card alone:
  `card_late_ms` only. `target_ms` rises to `jitter_ms` and a fifth more once blocks were
  late in two seconds of the last 30.
- What each of those lanes costs, beside `lock`: `cost` (`LaneStats::cost`; null in
  `cards.input` while it has no lane). Smoothed over the last few seconds:
  `push_us_per_s` (µs spent taking blocks in per second of sound pushed),
  `pull_us_per_s` (µs spent handing sound to the desk per second of sound played) and
  `pct` (the two as a share of one processor, %). Since the lane was made: `push_ns`,
  `push_blocks`; by state `correcting_ns`, `correcting_blocks`, `correcting_us_per_s`
  (resampled) and `through_ns`, `through_blocks`, `through_us_per_s` (passing through
  untouched); `pull_ns`, `pull_calls` (calls that played something), `pull_mean_us_per_s`.
  Time, not CPU time (a thread put aside while it works counts too); the clock is read
  at a block's start and end, and once per playing lane in the callback.
- `GET /api/v1/controls` (`idn_mixer::engine::controls()`): each control's min, max, step,
  default, unit, scale (`lin`, `log`, `db`), choices and grammars (EQ shapes with
  `has_gain`, effects, GEQ bands, output taps and sources, button actions, rates, blocks).
  −144 dB is off (−∞).

A Behringer X32's preamps over Ethernet (spec §M.23.1), with the X32's X-USB card as the
desk's card (`--card-in x32`):
- **Setting** `desk {"x32": {"address": ""|"auto"|"IP[:port]"}}` (or `--x32`). It is kept
  with the desk and is not in snapshots.
- **State**:
  - `preamp[i]`: channel i+1's X32 preamp `{usb, input, headamp, gain_db, phantom,
    invert, x32_channel}`, or null where the hardware has none. Its strip carries it too.
  - `x32`: `{address, endpoint, connected, error, info {model, firmware, name,
    local_preamps, aes50}, usb [{usb, source, label, via, headamp, x32_channel,
    preamp}]}`, or null.
  - A change made on the X32 is a new state version.
- **Command** `preamp {"n", "gain_db"?, "phantom"?, "invert"?}`: gain −12…+60 dB in 0.5 dB
  steps.
  - It is not a channel setting: never saved, snapshotted or copied.
  - Refused while the desk is locked, or when the channel's input carries no X32 preamp.
  - `invert` is the **X32 polarity**: it acts on the X32's own channel strip, not on what
    the desk receives over USB. The channel's own `polarity` changes the desk's sound.
- **OSC**: `/ch/N/preamp/gain|phantom|invert`.

Who is on the desk's OSC port (spec §M.38; `--osc PORT`), for a panel's "is my
controller connected?":
- **A client** is a sender's address and port the desk took a message from. It is
  remembered from its first message until `osc_client_keep_s` after its last (a desk
  setting: `desk {"osc_client_keep_s": 300}`, 10–86400 s, 300 by default; kept with the
  desk, not in snapshots), or while it subscribes. At most 64 at once: the one heard
  longest ago and not subscribing is forgotten first. Nothing is kept across a restart.
- **Command** `osc_clients {}` (works while locked) answers `{"port", "clients":
  [{"address", "port", "first_heard", "last_heard", "ago_s", "messages", "last",
  "subscriber", "meters", "subscribed_for_s", "held"}], "refused": [{"address",
  "last_heard", "ago_s", "messages"}]}`. Times in Unix ms, `ago_s` and
  `subscribed_for_s` (what is left of its subscription; null when not subscribing) in
  seconds. `last` is the address pattern of its last message (`/ch/3/fader`, never its
  arguments); `held`: its address's send budget is holding answers or changes back.
  `refused`: the 16 senders heard last whose messages were not taken (not on
  `--osc-allow`, or not on this network). With OSC off: `{"port": null, "clients": [],
  "refused": []}`. Library: `Console::osc_clients()`.
- **State** `osc {port, clients, subscribers}` (counts; `port` null with OSC off). It
  changes only when a client comes or goes or a subscription starts or ends, never for a
  message.
- **Event** `osc_client {what, …the client as listed}`: `joined`, `left` (forgotten),
  `subscribed`, `unsubscribed` (asked, or not renewed).

The desk's clock and its falling behind (spec §M.39), for an application that places
things in desk time:
- **State** `samples_run`: the sample frames the desk's clock has run since the desk
  started, at its `rate` (blocks processed, and those passed on silent while an export has
  the desk; not the blocks skipped after a stall, which `late_blocks` counts).
- **State** `behind {now, count, worst_ms, last_ms, total_ms, threshold_ms}`
  (`idn_mixer::engine::BehindState`), since the desk started. A block is behind when its
  processing starts more than `threshold_ms` after it was due: the moment the clock the
  desk follows (its card, site time, a transmitter or its own timer) reached the block's
  first frame, that clock's start plus the frames before it at the desk's rate. Blocks
  skipped after a stall are behind, by how late the first of them was; the block just as
  site time stepped, and those an export runs, aren't counted. `count`: times the desk
  fell behind (blocks behind one after another count once; a block on time ends it);
  `worst_ms`: the latest any block behind started; `last_ms`: the latest in the newest
  time (0 before the first); `total_ms`: the blocks behind and those skipped, as time;
  `now`: the last block was behind.
- **Setting** `desk {"behind_ms": 5}`: `threshold_ms`, 0.5–50 ms, 5 by default; kept with
  the desk, not in snapshots.
- **Event** `behind`, on a change only. Start (warning): `{now: true, count, last_ms,
  worst_ms, total_ms, threshold_ms, samples_run}`. Stop (ok), once the desk has stayed
  within the threshold for 1 s: `{now: false, count, times, lasted_ms, episode_worst_ms,
  worst_ms, total_ms, threshold_ms, samples_run}` (`times`, `lasted_ms`,
  `episode_worst_ms`: the episode's). A shorter return is part of the episode: no stop
  and start. Not a problem: no `over`, nothing in `problems`.

Channel patches: `hpf_on` / `lpf_on` switch a filter at its last frequency (`hpf_last`,
`lpf_last`; first 80 Hz / 12 kHz). A linked pair's second channel keeps its name, inputs
and `safe`; the rest of its patch goes to the pair's first (the DSP plays the pair with
it). `channels` (`{"n": [1, 2], …patch}`) patches several at once, all or none.

One bus for another program (a `bus:` token, spec §M.25; a streaming program's bus):
- **Naming the bus:** `bus:main`, `bus:aux:N` (1–16), `bus:group:N` (1–8),
  `bus:matrix:N` (1–8), `bus:name:NAME` or `bus:NAME`. A name is matched on letters and
  digits, case ignored (`bus:name:live-stream` = "Live Stream"), each time the token is
  used; no bus or two buses by that name: nothing allowed (`error` in its state).
- **It may change:**
  - an aux bus: each channel's send into it, `channel {"n": 3, "sends": [null, null, null,
    null, {"level": -6, "on": true}]}` (only that aux's element; `on`, `level`, `pre`,
    and `pan` into a stereo aux); `channels {"n": [1, 2], …}` alike;
  - a group: `channel {"n", "groups": [null, true]}`; the main bus: a channel's `main`;
    a matrix mix: its own `sources`;
  - the bus itself (`bus {"bus": 5}`, `group`, `matrix`): `fader`, `mute`, `eq_on`, `eq`,
    `comp`, `limiter`, `geq` (not groups).
- **Refused** (403 `outside this token's bus (aux 5): …`, in the audit): everything else
  (channel faders, other buses, the bus's name, plugins, snapshots, the lock, settings,
  the output patch, recording, routing, …).
- **What it reads:** `GET state` → `{version, name, locked, scope, bus {kind, index,
  number, label, color, stereo, pre, command, settings}, channels [{n, name, color, lead,
  linked, active, send}], error}`; `GET meters` → `{ch, bus: [[peak, RMS], [peak, RMS]],
  bus_gr, lufs (main only)}`; `GET controls` → the bus's and a send's limits; `schema`.
  The push channel sends the same state and meters and takes the same commands; no
  `audit` topic. Every other page: 403.
- **`send {"n", "bus", "level"?, "on"?, "pan"?, "pre"?}`**: one channel's send into one
  aux bus without the `sends` list's nulls (a bus token's into its own aux only).

In-ear monitoring (spec §M.26; the wire format for phones: idn-iem.md):
- **Marking:** a channel's `iem: true` (a linked pair as one). The flow carries every
  marked channel after its processing, before its fader and mute (the FOH fader never
  touches it). The desk mixes nothing: each phone mixes the flow itself.
- **The flow:** an IDN audio source `HOST (<desk> IEM)` for wired listeners (labels `Name
  (ch N)`), and an Opus copy for phones, multicast (UDP 29253) and unicast (UDP 29224).
  `GET /api/v1/iem` → `{flow, layout, channels [{id, name, color, pair, side}],
  idn_source, multicast {group, port}, unicast {port, max_phones}, session, codec,
  latency}`; channel `id` = the desk channel's number.
- **The multicast copy's interface:** `IemConfig::interface` / `--iem-interface IPV4`;
  else the Node's chosen interface, else the one towards the Site Manager, else the
  default route's (a machine on a LAN and an overlay such as wt0 sends on the LAN). The
  state's `iem.multicast.interface` says which.
- **Mixes** (`settings.iem_mixes`, at most 64): `{id, name, master_db, channels {"<id>":
  {level_db, pan, mute, solo}}}`.
  - `iem_mix_add {"name", "id"?}` → `{"ok": true, "id"}` (id from the name:
    `lead-vocal`);
  - `iem_mix {"id", "name"?, "master_db"?, "channels"?: {"3": {"level_db": -6}, "4":
    null}}`: partial; null takes a channel out; works while locked;
  - `iem_mix_delete {"id"}`.
  The push channel carries every change to the sound person and the musician alike.
- **Meters for the phones** (idn-iem.md §I.7.1): a push channel that sends
  `{"subscribe": ["iem_meters"]}` gets `{"type": "iem_meters", "seq", "ch": {"<id>":
  [peak_db, rms_db]}}`: every flow channel as the flow carries it (after its processing,
  before its fader and mute), dB (−144: nothing), one decimal; `seq` counts the blocks
  measured and stands still while no audio flows. Measured only while some channel reads
  them. Their rate is `desk {"iem_meter_hz": n}`: messages a second to each subscribed
  channel, one of 0, 1, 2, 4, 5, 10, 20 (default 10; 0: none to any phone, subscriptions
  stay), exactly that rate whatever else the phone sends; kept with the desk, not taken
  from snapshots; in the state's `settings`. A bus token's channel gets none. A
  subscribe list carries on past a topic that is refused (the others are subscribed).
- **State** `iem {channels, layout, mixes (with who), phones, unicast, max_phones, port,
  multicast, source, frames, packets, …}`; `snapshots_iem`.
- **An `iem:<mix>` token's state:** `{version, name, locked, scope, channels, layout, mix,
  mixes, error}` (`mixes`: each of its mixes on the desk, in the token's order; `mix` the
  first; `error` when none is on the desk); its meters `{ch}` (the IEM channels' rows in flow order). Its push channel
  gets a state only when this changes (not for every desk change).
- **Which mix a phone plays:** `iem_playing {"client", "mix"}` (the phone library sends
  it; `client` the session's id in hex, as `iem.phones` lists it): the session must be the
  caller's user's, and an `iem:` token's mix one of its own. Until then an `iem:` token's
  session plays its first mix. The mixes' `who`, `iem.phones[].mix` and the events below
  follow it.
- **A phone dropped** (no keepalive within the timeout, or its token withdrawn): an
  `iem_phone_dropped` event `{mix, peer, client, user, reason, error}`. `reason` is
  `timeout` (no keepalive within the session timeout) or `token` (its token no longer
  holds: withdrawn, as by `withdraw_tokens`, revoked, or expired; also a `control`
  token once the desk's `iem_control` is off); `error` says why for `token` (null for
  `timeout`). A session's token is checked again at each of the phone's keepalives
  (every second) and every 2 s besides, so a phone whose token is withdrawn or expires
  stops getting the flow, leaves `iem.phones` and raises the event within about 2 s
  (within a second while it sends keepalives); the phone is told at once
  (`TOKEN_REFUSED`, or `NOT_ALLOWED` for a control token, with why), its keepalives are
  answered the same way for the session timeout and its subscribes with that token are
  refused, so the IEM receiver's status shows `session: false` and the error. A fresh
  token subscribes again.
- **Snapshots:** `snapshot_save {"name", "include_iem": true}` holds the mixes and marks;
  its recall restores them; otherwise a recall leaves the desk's.
- **Talkback from phones** goes through IDN Voice (a talkback channel), not the IEM flow:
  route the channel's program output (`voice-out`) to a desk input like any IDN source.
- **Where each input's sound comes from** (idn-mixer.md §M.28.3): the state's
  `input_sources`, one per desk input, `{input, kind (idn|net|card|null), label, via,
  via_channel, machine, origin: {kind, device, channel} | null, talkers?, talkers_ids?}`:
  e.g. an IDN route from `FOH (Stage box)` channel 5 whose origin is `{network_device,
  "Stage Box Left", "Mic 5"}`, or a network-audio ring input `via` the local device with
  the device and channel its receive channel subscribes to. `talkers` (only for a transmitter that
  sends `<idn_talkers>` metadata, such as a Voice channel's `voice-out`): who is talking
  on it now, `["Alice", "Bob"]`, `[]` while nobody; while not empty the input's name in
  `input_names` and `label` is `"<usual name>: Alice, Bob"`. `talkers_ids` (with
  `talkers`, same order): each talker's lasting id, `["alice", "handset:7"]`, the same
  through a rename and apart from a namesake (a site user's name, a handset's
  `handset:<id>` or `driver:<id>`, as Voice's `talkers` give it as `key`); null for a
  talker the sender gave none (a guest, an older sender): match your own rows by it, not
  by name. Forgotten when the route goes. Typed: `idn_mixer::engine::InputSource`
  (`talkers: Option<Vec<String>>`, `talkers_ids: Option<Vec<Option<String>>>`).
- **The phone's side** is IDN's mixing library, `idn_iem::receiver` (Rust) with a C ABI
  for Kotlin and Swift (`media/idn-iem/include/idn_iem.h`): connect with the desk's
  address, a token and the site CA (`Trust::Certificate`, from `GET /api/v1/site_ca`;
  the desk presents the site's certificate for its machine), `render` stereo 48 kHz from
  the app's audio callback,
  `set_level`/`set_pan`/`set_mute`/`set_solo`/`set_master`, status and events; `set_meters(true)` subscribes to `iem_meters` and `meters()` holds the latest
  (each channel's peak/RMS, the desk's `seq`, and the phone's own output, which falls
  away when `render` stops being called; a refused subscription shows there as refused;
  C `idn_iem_set_meters`, `idn_iem_meters_json`; `idn_iem_free`'s rules in the header).
  Push-to-talk is the same crate's `idn_iem::talkback` (feature `talkback`, on by
  default; C `idn_iem_talkback_connect`/`_start`/`_feed`/`_stop`/`_status_json`/`_free`):
  given the Site Manager's `GET /api/v1/voice` answer, a site token for `app:voice` and
  the talkback channel's name, it signs in to IDN Voice and talks in that channel (the
  microphone at any rate, made mono 48 kHz). Spec idn-iem.md §I.8 (talkback §I.8.5);
  embedding guide `media/idn-iem/README.md`; a test listener `idn iem listen`.

**Stream bus, endpoints, clock (2026-11-18).** `bus {bus: "stream", …}` and each channel's
`stream` send (`send {n, bus: "stream"}`); `meters.stream_lufs`; the `bus:stream` token.
`endpoint_add {name, outputs: [desk outputs from 1]}` → `{id}`, `endpoint {id, name?,
outputs?}`, `endpoint_remove {id}`; the state's `endpoints: [{id, name, source,
channels}]` (`source`: the IDN output to receive). Endpoint ids are `e1`, `e2`, …: a
saved desk's are normalised to unique `eN` ids when it loads. Endpoints are kept with
the desk, not taken from snapshots (recalling one doesn't mark the desk changed).
`desk {clock:
"auto"|"card"|"site"|"own"|"device", clock_device: "HOST (name)"}` ("device" follows an IDN
audio transmitter the desk receives, its clock measured from its sound's arrivals and
used once the readings span 20 s, a card's after 5 s; it needs `clock_device`). Gaps are
filled from the stream's timecode: lost or dropped blocks count as time passed, a
sender's timecode re-sync or a jump in its timeline doesn't; a step in the device's rate
clears the readings and keeps the last good rate meanwhile. Desks on site time share
exact block edges. The state's `clock: {source, chosen, device, ppm}` (`ppm`: the followed
card's or device's rate against its label; `source` what it follows now: `card`,
`device`, `site` or `own`). `"device"` is refused without `clock_device`, and clearing
`clock_device` while `"device"` is chosen is refused; both are kept with the desk, not
taken from snapshots. When the named transmitter isn't followed for 6 s the automatic
choice stands in and the problem `clock_device_missing` is raised. 16 DCAs.

**Multitrack recording and virtual soundcheck.** `record_start {"channels": [1, 2, 5] |
null, "name": "Sunday"}` (null: the channels on the desk) records each chosen channel's
input as it arrives, before any processing, to its own 32-bit float WAV, one folder a
recording (the program's `--recordings DIR`, default `recordings` in its state folder);
crash-safe to the last two seconds. `record_stop` ends it; `GET /api/v1/recordings` lists
them. `soundcheck {"name": "Sunday" | null}` plays a recording in place of the live
inputs, `soundcheck_transport {"action": "play" | "pause" | "locate" | "loop", "seconds",
"on"}` moves it, and `soundcheck_live {"n", "live": true}` keeps a channel live.
`soundcheck_loop {"from": 30, "to": {"marker": 4}, "speed": 0.75}` loops a section
(seconds or markers) at 0.5–1.5× with the pitch kept, every track on one timeline, until
`{"on": false}` lets it go; the state's `soundcheck.position` stays in recording time and
`soundcheck.section` shows the loop. Details: `media/idn-mixer/README.md`.

**Markers in a recording** (spec §M.13). `record_marker {"name", "color", "kind", "data",
"ago_ms"}` (all optional) places a marker in the recording being made, at the sample it
is at now, less `ago_ms` for a press that came late. `marker_add {"recording", "at"
(seconds), "name", "color", "kind", "data"}`, `marker_set {"recording", "id", …, "at"}`
(only the keys given change; `""` clears a colour or kind, `"data": null` the data) and
`marker_delete {"recording", "id"}` work on any recording; a place past a finished
recording's end is refused. A marker is `{id, at_samples, at_s, name, color, kind, data,
by}`: `id` never changes and is never used again in that recording, no name gives
"Marker N", `data` is your own JSON (at most 1 KB), `by` the caller's name. Each command
answers `{"marker": …}` and is an event on the push channel: `marker_added`,
`marker_changed`, `marker_deleted` with `recording` and `marker`. They work while the desk
is locked. `GET /api/v1/recordings` gives each recording's `markers` and `start_site_ns`
(the site time of its first sample, ns; null without a site clock); the state's `record`
gives the current recording's. The start is the moment the first block was due on the desk's
clock, not the moment it was handled. Samples that never came (blocks the desk's clock
skipped after a stall, blocks the writer could not take in time) are written as silence
where they were lost, so what follows stays in time with pictures and other recordings;
the state's `record.silence_s` says how much (beside `dropped_blocks`). One gap has at most
`desk {"record_gap_max_s": 60}` seconds of silence (1–3600, 60 by default, from the next
recording; kept with the desk): a longer one (the machine slept) ends the recording there,
its files finished, with `record.error` and the event `recorder_failed` saying why;
`record_stop` closes it. Markers are in `markers.json` beside `session.json`
(synced at each change: they survive a crash), and at the stop and after each change to a
finished recording in each track WAV's `cue ` and `LIST`/`adtl` `labl` chunks, which
other audio editors show. Hosted: `Console::record_marker`, `marker_add`, `marker_set`,
`marker_delete`, `markers`; typed: `Command::RecordMarker`, `MarkerAdd`, `MarkerSet`,
`MarkerDelete`.

**Track player** (spec §M.32). Plays prepared stems (click, guide, band parts) onto desk
channels in place of their inputs. A track is a folder of WAV stems plus `track.json`
(`name`, `tempo_bpm`, `time_signature`, `count_in` `"own" | "desk"`, `stems [{file, role,
name, channels}]`, `sections [{name, at, kind, color}]`) in the tracks folder (`--tracks
DIR`, default `tracks` in the state folder); `GET /api/v1/tracks` lists them. Each stem in
that answer and in the state's `player.tracks` carries `{name, role, channels, file}`:
`file` is the stem's WAV, by name in the track's folder. Another rate is converted on
load. `player_patch {"role", "channel": n | null}` puts a stem role on a channel
(kept with the desk); `player_load {"tracks": ["Song A", "Song B"]}` loads a set list (`[]`
unloads), then `player_play {"track", "section"}`, `player_pause`, `player_stop
{"fade_s"}`, `player_next` (no gap), `player_jump {"section", "now"}` (at the bar line, or
at once), `player_loop {"section", "on"}` (sample-exact) and `player_count_in {"bars"}`
(the desk's click on the click role's channel). The player and a soundcheck are one at a
time. A channel's `iem_only: true` feeds the IEM mixes only: never main, groups, auxes,
fx, stream, matrix or a recording (for the click and guide). The state's `player` gives
the set, position, section, loop, queued jump, `unpatched` roles and `underruns`; the push
channel's `player` topic sends the position about ten times a second while playing;
events `player_track`, `player_section`, `player_ended`, `player_failed`. Hosted:
`Console::player_load`, `player_play`, … `player_patch`, `player_state`, `tracks`; typed:
`Command::PlayerLoad` … `PlayerPatch`.

**Offline desk and exports** (idn-mixer.md §M.33). `Console::start_offline(OfflineConfig
{ recording, state_dir, card_out, exports, library, .. })` (or `idn mixer --offline <recording's
folder>`) starts a second desk on a recording: at the recording's rate, on the settings
saved with it (`desk.json`), the recording loaded in the soundcheck player. It takes every
desk command. It has no Node, no in-ear flow, no X32, and no output of its own on the
network; give it one with `endpoint_add {name, bus: "main" | n}`, which makes an ordinary
IDN source of that mix (nothing takes it in by itself). `render {recording?, from?, to?,
what, format, loudness?, fades?, name?, tags?, chapters?}` (`Console::render`,
`Command::Render`) makes an export in a new folder of the exports folder, faster than real
time: `what` is one or a list of `"main"`, `{"bus": n}`, `"stems"`, `"tracks"`; `format`
`"wav"`, `"mp3"`, `"opus"`, `"flac"` (the last three need the `ffmpeg` program, in IDN's
programs folder or on the `PATH`: without it `render` is refused with `"code":
"ffmpeg_not_found"` beside the `error`, as is an export's end when it went meanwhile); `from`/`to` are seconds or `{"marker": id}`. Progress: `GET
/api/v1/render` or `Console::render_state()`; end: events `render_done` / `render_failed`;
`render_cancel {id?}` gives one up. Every file is the range to the sample, whatever the
desk's plugins and noise suppression delay. While an export runs, changes of the desk
(plugins, snapshots, OSC and cues too) and of that recording's edit lists are refused (409
over HTTP). A desk doesn't do both at once: `render` is refused while it records, and
`record_start` while an export runs or waits (another desk's recording can be exported as it
grows). An export only waiting in the queue keeps the edit list as asked for. Desk
settings, snapshots and presets saved meanwhile are the desk's own, not the export's. An
export cut short by a crash is told at the desk's next start: `render_failed` with
`interrupted: true`, `cancelled: false`, an `error` and, if some was written, its `folder`.
Where a mixdown goes is a choice, `store`
(`Command::Render { store, .. }`): `"local"` (the default), a new folder of the desk's
exports folder, on this machine only; or `"library"`, a new folder of the media library's
`Exports/` named as the export (` (2)`… when taken), with its `export.json` as any export
has it. Stored in the library, the mixdown is written there once, straight in: while it
is made, in a hidden folder beside it (`Exports/.NAME.part`, which the library's look
passes over), given its name once done, so the library never takes in half a file; a
failed or cancelled export leaves nothing there (a hidden folder a killed desk left is
taken away by the next export of that name, once nothing in it changed for a minute).
The library's look takes the files in as items of their kind (`sound`), listed as local
only (below). The end (`render_done`, the state's `last`, and `export.json`) says
`store`, and stored in the library also `library`: `{"folder": "Exports/NAME", "items":
[{"what", "file", "path"}]}` (library paths, the sound files only; the item ids are the
library's: find them by path in its catalog once its look has taken them in); `folder` is
the folder on the disk either way. Refused at once, nothing made: `"library"` on a desk
with no media library (`OfflineConfig::library`, `idn mixer --offline … --library DIR`),
and `"local"` when the exports folder lies inside the library (give the desk an exports
folder outside it: local means this machine only), and a `"library"` field (`library:
use store`: `store` says where). A track the recording's `session.json` names whose file isn't there is left
out of an export (no stem or track of silence for it) and named in the end's `missing`. A plugin the
machine doesn't have passes sound through and is listed in a `plugins_missing` event.

**Following a recording being made** (idn-mixer.md §M.36). An offline desk started on a
recording another desk is still making (its `recording.lock`, and something of it changed
within the last 10 s: `record::GONE_AFTER`, `record::being_made`) follows it: its length is
the shortest track's on the disk, looked at again every 500 ms (about 1–2 s behind the
recording desk); the state's `soundcheck.following` and `soundcheck.seconds` say so (no
event for growth). Playing waits at the end of what is there (`soundcheck.waiting: true`,
silence) and goes on by itself as more arrives; a locate past the end goes to the end, and
`soundcheck_loop` must lie in what is there. The recording desk's markers are read as they
change (the usual `marker_added`, `marker_changed`, `marker_deleted` events);
`marker_add`, `marker_set` and `marker_delete` on the follower are refused while it
follows. `render`'s `from`/`to` are held to what is there when the export starts (refused
when nothing of the range is there). When the recording stops, or nothing of it changes
for 10 s with its mark still there (its desk was killed: the recording desk writes its
tracks as they come and their headers every 2 s), the final lengths come from the files'
sizes (short of a finished track's marker chunks, so all that was written is played, the
seconds a killed desk's headers never caught up included), `following` goes false, a
waiting soundcheck stops at the end, and an event `recording_finished {recording,
seconds}` is sent; nothing is reloaded. A recording left so is opened with the same
lengths later (exports included), and its peaks say `growing: false`. Once nothing of it
changed for a minute (the library's rule for a stale mark), its tracks' headers are put
right where it lies (`idn_library::recording::finish_abandoned`): each track file's RIFF
and data sizes (and a float file's sample count) rewritten in place to what the file
holds, in whole frames, and the mark removed; the library does so in its periodic look
for the recordings in its `Recordings/`, and a live desk when it opens a recording of its
own recordings folder. Copies made after that (a backup, a mirror on another machine, a
file manager's) are read right by any program. Only the recorder's own plain WAVs are
touched: a file whose header agrees, or with chunks after its sound (a finished track's
markers), is left as it is. A track the
manifest names whose file isn't there plays silence on its input (the soundcheck's
`missing` lists those files; a recording with none of its files there is refused); while
following, the file is taken in once it is there and as long as the others are where the
desk reads. `Console::following()` says whether a desk follows. A desk never follows a
recording a desk of its own program is making (`start_offline` refuses it).

**Mix moves** (idn-mixer.md §M.35). While a desk records, every change of its settings
is written beside the recording in `moves.jsonl`: a first line `{"at": 0, "rate", "base":
"desk.json"}`, then one `{"at": SAMPLE, "set": PATCH}` a change, `PATCH` a JSON merge patch
of the settings with only what changed (an array's elements by their index from 0:
`{"channels": {"2": {"fader": -6.0}}}`), no plugin states and nothing kept with the desk.
`moves {recording, from?, to?, channel?, control?}` (`Console::moves`) reads them;
`moves_set {recording, changes: [{"at" | "at_s", "set"}], replace?}` (`Console::moves_set`)
adds or replaces them, refused while that recording is being made. An offline desk plays
the loaded recording's moves as the soundcheck plays and in its exports (`moves_play
{on}`, on by default); `moves_ignore {channel?, control?, on}` leaves a channel or a
control to the hand; `moves_record {on}` writes changes made by hand while it plays into
the recording's moves, replacing the old moves of each control touched over the time it
was touched. The state's `moves` says what is loaded; `GET /api/v1/recordings` entries
say `"moves": true` when a recording has them; failures are `moves_failed` events.

**Mix versions** (idn-mixer.md §M.36). A recording can have any number of mixes over its
recorded moves, each a file `mix.NAME.jsonl`: lines `{"at", "set"}` as moves, and `{"at",
"release": ["channels.2.fader", …]}`, which gives controls back to the recorded moves from
there. Played back, a control the version has set follows the version until it is
released, then the recorded moves again; the recorded moves' file is never written for a
version. A version is kept in one of two places, as the operator chooses, and nothing
goes to the library by itself: **local** (on this machine only, in the machine's
versions folder, `versions/ID/mix.NAME.jsonl`, one for every desk of the machine; `ID` is
the recording's, `id` in its `session.json`, so another recording that gets its name later
has none of them; a recording without an `id` goes by its folder's name:
`ConsoleConfig::versions`, `OfflineConfig::versions`, the program's state folder by default: never in the recording's folder, never sent
to the library's copy, not seen by other machines; a new version starts here) or
**library** (with the recording, in its folder: for a recording of the media library, or
its mirror on another machine, the library's copy: the Node sends a version stored there
to the library, and takes one out of the library's copy when it is taken away on the
mirror, stored locally or deleted, without fetching it again; one taken away at the
library, from another machine, is removed on the mirror too unless it was changed there
since it was last sent). `mix_store {recording?, name, to:
"library" | "local", replace?}` (`Console::mix_store`) moves one between the two (written
whole there, then removed where it was), refused over a version of that name already there
(another machine's) unless `replace` (the one replaced kept as its `.bak`); the version
open goes on from its new place, a touch under way too; event `mix_stored {recording,
name, store}`. `mix_open {name, store?}` (`Console::mix_open`, or `OfflineConfig::mix`,
`idn mixer --offline DIR --mix NAME`) opens one on an offline desk, where the recording has
it (a `store` that isn't that is refused); a new one is made at its first write, in
`store` (default `"local"`). It is played over the recorded moves, in exports too, and
`moves_record` writes the touch into it (every 5 s while it goes on): a control changed by
hand keeps the hand's value from its first change until the touch ends (`moves_record`
off, or the desk stops), then follows the recorded moves again. `mix_open {}` goes back to
the recorded moves. `moves {…, version}` reads a version's lines (its answer's `store` says
where it is), `moves_set {…, version}` writes them wherever it is (a name the recording has
nowhere is made locally; its changes may be `{"at_s", "release": […]}`), `mix_delete
{recording, name}` deletes one wherever it is; the state's `moves.version` and
`moves.store`, and each recording's `"mixes"` in `GET /api/v1/recordings` (`[{"name",
"store"}]`, both places, by name) say what there is. A desk following a recording that is
still being made always mixes a version (`follow` when none is named: local, unless
the operator stored it with the recording). A recording's
local versions stay with it when it is renamed or moved; deleting one of the desk's own
folder deletes them too (not while a copy with the same `id` is there).

**Clip editing** (idn-mixer.md §M.37). An offline desk cuts, moves and fades the loaded
recording through an **edit list**, a file `edit.NAME.json` (`NAME` as a mix version's)
that says which part of which track plays where on the timeline (samples at the
recording's rate from 0); the recorded files are never changed. With a list open the
soundcheck plays the timeline (place, `soundcheck.seconds`, locate and loops on it; an edit
is heard within a few blocks), `render` exports through it and the waveform data can be
read on it (below). A time-stretched region plays slower or faster with its pitch kept
(its peaks are the recorded ones spread over its length).
The recorded mix moves follow the sound: a channel's own controls go with its track's regions, the others (main, buses, groups) with the cut lane's; a mix version made with a list open is on that list's timeline (its first line says `edit`).
Such a version moves with the sound when a ripple moves it, after each step, undo and
redo, wherever it is kept: a ripple of every lane (`"all"`, or a cut-lane region's)
moves every line from its place on (the lines in a span it closes go to the cut, none
before 0); a ripple of track lanes moves only the controls of those tracks' channels (a
line of others too is split). A version in recording time is left as it is.
A track's channel hears, at each timeline place, its lane's region there with the
region's gain and fades (silence where none is); an edge with no fade of its own is
played with a short one so a cut doesn't click (the desk setting `edit_cut_fade_ms`, 5 by
default, 0–50; not where the next region goes on exactly where this one stops). A list has a **lane**
for each recorded track (by its number: the manifest's `channel`, as `peaks` has it) and the cut lane `"all"` (no sound: the timeline's map to recording time
for what belongs to no one track); a lane holds **regions** (`{"id", "lane", "in", "out",
"at", "gain_db"?, "mute"?, "name"?, "colour"?, "fade_in"?, "fade_out"?, "speed"?,
"markers"?}`: `in`/`out` in the lane's recording, `out: null` growing with a recording
still being made, `at` on the timeline). A new list holds one region a lane, the whole of
it. Lists are kept as mix versions are: a new one is made only where `edit_open` gives
`store`, `"local"` on this machine only (the machine's
versions folder, `versions/ID/edit.NAME.json`, its history beside it as
`edit.NAME.undo.jsonl`) or `"library"` with the recording (its folder); one that exists is
opened where it is kept; a name in both places is the local one. Opening never makes a
list: a name the recording hasn't, with no `store`, is refused, so a list another machine
made a moment ago, not here yet, is never shadowed by an empty one of its name. Nothing
goes to the library by itself: `edit_store` moves a
list. **One desk edits a list:** the desk that has a list open holds it (an advisory lock
on `edit.NAME.lock` beside it, let go when the list is closed, another is opened, another
recording is loaded or the desk stops; a desk killed holds nothing): another desk of the
machine is refused `edit_open`, `edit_rename`, `edit_delete` and `edit_store` of it
meanwhile ("the edit list NAME is open on another desk of this machine"). **One machine
edits a library list:** a list kept with the recording in the library is held by the
machine that has it open; the library keeps who that is. On every other machine
`edit_open`, `edit_rename`, `edit_delete` and `edit_store` of it are refused meanwhile
("the edit list NAME is open on MACHINE"), and nothing of the list is sent to the library
from there. It is free again when that machine closes it, or 45 s after that machine
was last heard. Two machines that open one list within about a second of each other:
the later one's is closed again (event `edit_opened {"name": null, "closed": NAME,
"held_by": MACHINE}`; an edit command in that moment answers "the edit list NAME is open
on MACHINE: closed here"). A list not open on a machine follows the library's copy, so
it opens as the last machine left it. A list changed on two machines while one could not
reach the library is never written over: the machine whose copy the library refuses
keeps its own as a list of its own, `NAME-kept` (`NAME-kept2`, …), stored like any
other, and takes the library's under the old name; the IDN Node's log says so. Commands, all
an offline desk's on its loaded recording (a live desk refuses them; with no recording
loaded they are refused):

- `edit_open {name, store?}` (`Console::edit_open`, `edit_open_in`, `OfflineConfig::edit`,
  `idn mixer --offline DIR --edit NAME`): opens a list where it is kept. When the
  recording has none of that name it is made where `store` says: `"local"` (on this
  machine only) or `"library"` (with the recording, in its folder, as `edit_store` puts
  it there); with no `store` it is refused and nothing is made ("name: the recording has
  no edit list NAME (give store to make one)"; `Console::edit_open` never makes one,
  `edit_open_in` with a store does). For a list that exists, `store` is where it is
  kept: another is refused ("the edit list NAME is stored … (edit_store moves it)").
  A name another machine has open (known here by its mark, the list itself here or not)
  is refused with no `store` and with `"local"` too ("the edit list NAME is open on
  MACHINE"): no second list of that name is made here. On a mirror the IDN Node keeps
  (`OfflineConfig::mirror`, `--mirror`; the Node starts its desk so), the library's
  machine is asked first about a name this machine hasn't (who has it open, and is it
  there now: at most 5 s, else "the library was not asked in time …; try again" and
  nothing made), so a list another machine made a moment ago is found, or refused by
  that machine's name, whatever `store` says. `{}` or `{"name": null}`: none,
  the recording as recorded. The answer is `{"made": true}` when the list was made, else
  `{}`. Event `edit_opened {name, made?}` (`made: true` only for a list made). Loading
  another recording closes it (`edit_opened {name: null}`). A desk started again has no
  list open until `edit_open` (one the IDN Node starts too; `--edit NAME` opens one at
  the start, and makes none: a desk started on a name the recording hasn't has no list
  open and says so in its log). A list opened while the
  recording was being made has its open-ended regions closed at what was recorded when
  the recording finishes (saved, no step of the history, its `rev` the same).
- `edit {ops: [OP, …], description?, rev?, gesture?}` (`Console::edit_ops`): the ops all
  done or none, one step of the history. With `rev`, refused when the list's is another:
  the refusal's text is `stale (the list's rev is N)`, over HTTP a `409 Conflict` (the
  client reads the list again). Commands that follow each other with one `gesture` (a drag's id,
  1–40 characters) are one step, each in place of the one before; another command, an
  undo or `edit_open` ends it. The answer: `{"rev", "changed": [ID], "removed": [ID],
  "added": [ID], "markers", "places", "description"}`. Places are samples on the
  timeline, or seconds with `_s` after their name (`at_s`, `from_s`). The ops (each
  `{"op": NAME, …}`): `split {at, lanes, snap?: "zero", snap_ms?, snap_lane?}`, `trim
  {region, start?, end?, ripple?, snap?}`, `slip {region, by}`, `stretch {region, speed |
  length | end, ripple?}` (0.5–1.5, pitch kept), `move {region, at | by, ripple?}`, `delete
  {region, ripple?}` or `delete {from, to, lanes, ripple?}`, `duplicate {region, at,
  ripple?}`, `insert {lane, in, out, at, ripple?}`, `set {region, gain_db?, mute?, name?,
  colour?, fade_in?, fade_out?}` (a fade `{"len", "curve": "linear" | "power" | "s"}`),
  `crossfade {left, right, len, curve?}`, `marker_add {at, name, color?}`, `marker_set
  {marker, at?, name?, color?}`, `marker_delete {marker}`, `region_marker_add {region, at,
  name}`, `region_marker_set {region, marker, at?, name?}`, `region_marker_delete {region,
  marker}` (a marker's `color` and the 200 characters its name may have are those of a
  recording's marker; a region has `colour`, and 80 for its name). A region placed or
  moved over another trims what is underneath (the only overlap is a crossfade);
  `ripple: true` closes or opens the gap on the same lanes, `"all"` on every lane; a region
  of the cut lane given to `trim`, `move`, `delete` or `duplicate` means its span on every
  lane. Limits: 20 000 regions and 2 000 markers a list, 32 lists a recording.
- `edit_undo {steps?}`, `edit_redo {steps?}` (`Console::edit_undo`, `edit_redo`): answered
  as a step; each moves `rev` on. `edit_history` (`{"steps": [{n, description, at_ms,
  ops}], "position"}`). The history keeps the desk's `edit_history_max` steps (a `desk`
  setting, 500 by default, 1–10000, from the next list opened).
- `edit_get {name?, lanes?, from? | from_s?, to? | to_s?}` (`Console::edit_get`): the list
  open, or another read where it is kept (not opened), or its regions of `lanes` (a list of
  `"all"` and track numbers) that touch a span: `{"edit", "rate", "rev", "frames",
  "regions", "markers", "store"}`. `edit_get` and `edit_history` work while the desk is
  locked.
- `edit_copy {from, to}` (the copy made on this machine, without the history),
  `edit_rename {from, to}` (where it is kept, its history with it; the one open goes on
  under the new name), `edit_delete {name}` (refused for the one open).
- `edit_store {name, to: "library" | "local", replace?}` (`Console::edit_store`): moves a
  list with its history between this machine and the recording, as `mix_store` moves a
  version (the one in the other place is the one moved; written whole there, then
  removed where it was; refused over one of that name there unless `"replace": true`,
  the one replaced kept as `.bak`; already there, nothing to do; refused while the
  recording is being moved). The one open goes on from its new place (its `store` in the
  state). Event `edit_stored {recording, name, store}`.

The state's `edit`: `{name, rev, seconds, can_undo, can_redo, undo, redo, store}` (`undo`,
`redo`: the descriptions of the steps an undo or a redo would do now, for a menu's words;
`store`: `"local"` or `"library"`), null with none open. Events on the push channel:
`edit_changed {edit, rev, changed, removed, added, markers, description, by}` (ids only;
`by`: the caller's name when known) after each step, undo and redo, and `edit_opened
{name}`. `GET /api/v1/recordings` lists each recording's `"edits": [{"name", "store"}]`.

Exports and waveform data through a list:

- `render {…, edit?}`: absent, made through the list open on the recording (when one is;
  else as recorded); `false`, as recorded; `"NAME"`, through that list of the recording
  (this machine's first, then the recording's folder; refused when it has none). The list
  is taken as it is when the export is asked for: a later edit doesn't change it. `from`,
  `to` and the chapters are on the timeline: a recorded marker shows where its part of
  the recording is placed (not at all when cut away, twice when used twice), the list's
  timeline markers are chapters too, and `{"marker": "mN"}` names one of them in `from`
  or `to` (`{"marker": N}` a recorded one, refused at the end when it is cut away).
  `tracks` exports each lane as edited (silence in its gaps). The answer (`{"id",
  "edit", "edit_rev"}`), the state's exports, `render_done` and `export.json` say
  `"edit"` (null: as recorded) and `"edit_rev"`.
- `GET /api/v1/peaks?recording=NAME&track=N&edit=LIST&level=…&from=…&to=…`
  (`Console::peaks(…, Some("LIST"))`): the track's waveform data on that list's timeline
  (`from`, `to` and `frames` on it), made from the recorded peaks by region with the gain
  and fades applied, overlapping regions (a crossfade) added up, silence in gaps; accurate
  to a pair, nothing written. The answer adds `"edit"` and `"edit_rev"`; 404 when the
  recording has no list of that name.

**An offline desk on a chosen machine** (idn-node.md §N.49). A program that doesn't host
the desk asks a Node to start one as a process: `Handle::offline_desk(&json!({"recording":
NAME_OR_ITEM_ID, "start": true}))` on this machine, `Handle::offline_desk_on(machine, …)`
on another machine of the site (through the Node's connection: `<offline_desk json="…"
[to="MACHINE"]/>`). The answer is `{"state": "none" | "fetching" | "starting" | "running" |
"failed", …}`. A start is answered at once, with `starting` (or `fetching`): ask again with
`{}` until it is `running`, or `failed` with its `error`. The same recording asked for
meanwhile gets the same answer, another is refused. Running, it has the API's `port` on that machine, and `address`, `lan_port` and `key`
for reaching it from another: `https://ADDRESS:LAN_PORT/api/v1/…` with a site token for
the desk, or logged in with the key (`POST /api/v1/login {"password": KEY}`). A recording
the machine doesn't hold is fetched from the site's library first (`fetching`, with `done`
and `size` bytes; ask again): the desk starts once every track has its first 10 s there.
A track the recording's `session.json` names that the library doesn't have is waited for
20 s at most once the others are ready (not at all for a finished recording), then the
desk starts without it; the answer's `missing` (in `fetching`, and in `running`'s
`mirror`, which stays while one is missing) names those files. A recording still being
made of which nothing changes at the library for 10 s is taken as finished (its desk
stopped), as a desk following it on its own machine takes it. `{"start": false}` stops it, one
still starting too; `{}` tells how it is. One per
machine, and one recording fetched at a time: opening another removes the one before, once
the mix versions and edit lists made on it are in the site's library. Those that can't be
sent (the library away) stay on the machine without the sound, are named in every answer
(`"unsent": [{"recording", "folder", "files"}]`, absent when there are none) and by the
Node's event `offline_desk_unsent`, and go to the library the next time their recording, or
another, is opened with the library there. Work that is no longer wanted, or whose recording
was deleted from the library (it can never be sent), is discarded with `{"discard": FOLDER}`,
FOLDER a `folder` exactly as `unsent` lists it, or `{"discard": "all"}` for every one listed:
the folder is removed for good, with the copy of the sound when it is still there. The answer
is how the desk is, with `"discarded": [{"recording", "folder", "files"}]` (empty when `"all"`
found none), and the Node raises `offline_desk_discarded` for each. A folder not in the list
is refused, and so is the running desk's. One being sent, or whose desk is starting or ending,
is waited for up to 5 s, then the request is refused with nothing removed: ask again. `unsent`
doesn't say whether the recording is still in the library. That machine needs the `idn` program in IDN's programs folder (and `idn-plugin-host`
for plugins, `ffmpeg` for MP3, Opus and FLAC exports). Its exports stored locally go in
the Node's state folder (`offline-desk/exports`), never the media folder; when the media
folder is the site's library the desk is started with it as its library, so `render`'s
`store: "library"` writes a mixdown into the library's `Exports/`. Started beside a live desk it runs all the same, says `beside_live`,
and the Node raises `offline_desk_beside_live`.

**Recordings: format, desk settings, waveform data, place** (spec §M.34). The desk's
`record_format` is `"float32"` (default) or `"pcm24"`, fixed for a recording at its start
(`session.json`'s `format`). Each recording keeps the desk's settings as it started and as
it stopped, also when the desk closes while it records (`desk.json`, `desk-end.json`, as a
snapshot holds them; at a close, a plugin that takes over a second to answer has its last
saved state): `recording_desk
{"recording", "end"}` answers `{"desk": …}`, `snapshot_from_recording {"recording",
"name", "end", "include_iem"}` saves them as a snapshot. Each track has a peaks file
(`NN Name.peaks`: min/max of every 256 samples, 8-bit), written as it records;
`GET /api/v1/peaks?recording=NAME&track=N&level=4096&from=S&to=S` → `{"rate", "level",
"from", "frames", "growing", "min", "max"}` (`&edit=LIST`: on an edit list's timeline,
§M.37 above; 404 when missing; `peaks_make {"recording"}`
makes them in the background: `peaks_done` / `peaks_failed`). With a media library
(`ConsoleConfig::library`, `--library DIR`, else the Node's media folder when it is the
site's library; `Console::use_library`) new recordings go in its `Recordings/` while
`recordings_place` is `"library"` (default; `"folder"`: the desk's recordings folder),
marked growing (`recording.lock`) while they record. `GET /api/v1/recordings` lists both
places, each entry with `place` and `peaks`; `recording_move {"recording", "to": "library"
| "folder"}` moves a finished one (`recording_moved` / `recording_move_failed`); it is in
the new place whole or not at all, and a move cut short by a crash can be done again. A new
recording whose name either place has gets the next free one (`NAME (2)`); one that can't be
started leaves no folder. An entry
also has `growing` (the one being made is listed too), `channels` (`[{"channel", "name",
"input", "file", "files", "bytes"}]`: `channel` is the number `peaks` takes as `track`),
`bytes`, `format` and `start` (as `idn_library::recording::facts` gives them).
`recording_rename {"recording", "name"}` and `recording_delete {"recording"}` rename and
delete (for good) a finished recording of the desk's own folder: refused while it is
being made, loaded in the soundcheck, moved or having its peaks made, while an export of it
runs or waits (as `recording_move` is: the answer names the export), and for one in the
library (an item of the library, renamed and deleted there). The rename refuses names
Windows can't hold: one with `/ \ < > : " | ? *` or a control character, a leading dot, a
dot at its end, a space at either end, a Windows device name such as `CON`, or more than 200
bytes. A soundcheck of the recording the desk is still making is refused, saying so. On an
offline desk whose recording is still being fetched to its machine, the state's
`soundcheck.seconds_whole` is the length it will have: a locate up to it is taken, and
playing waits there
(`waiting`) until the fetch reaches the place. A channel kept live with
`soundcheck_live` stays live in the next soundcheck too, until it is set back or the desk
restarts. Hosted: `Console::recording_desk`, `snapshot_from_recording`, `peaks`,
`peaks_make`, `recording_move`, `recording_rename`, `recording_delete`, `use_library`;
typed: `Command::RecordingDesk`, `SnapshotFromRecording`, `PeaksMake`, `RecordingMove`,
`RecordingRename`, `RecordingDelete`.

**Who listens to each output.** The state's `listeners`: `{"desk": [...], "<endpoint id>":
[...]}`, the desk's own output and each endpoint's, every receiver connected as `{name,
kind, transport}`. `kind` is what the receiver says in its `stats/1` reports: `program`,
`sound_card`, `asio_driver`, `network_device`, `desk`, `switcher`, else `other` (not said,
a kind this version doesn't know, or a receiver in its first second); `transport` is
empty until its first report. Typed: `Console::listeners() -> Vec<(Option<String>,
Vec<Listener>)>` (`None`: the desk's own output, then each endpoint by id).

**Identifying a device** (spec §M.30; `identify/1`, idn-extensions.md §E.29). The chosen
device shows where it is (its log, a lamp, its machine's screens) for a few seconds, and
beeps three times on its outputs only when the tone is asked for and it plays sound.
Identify is opt-in per program (`InputConfig::identify`, `OutputConfig::identify`,
`RouterConfig::identify`, default false): idn-audio (`send`, `recv`, `recv --routable`,
and `mic` without a tone) and idn-display announce `identify/1`; every other program
(OBS, the switcher, the desk, ASIO, the plugins, …) answers that it doesn't support
identify. A router passes on at most one request per transmitter a second.
- `identify_input {input, seconds?, tone?}`: the IDN transmitter routed onto desk input
  `input` (from 1). Errors: `input: a desk input, 1 to N`; without a Node, that there is
  none; `no transmitter on input 3` when nothing routed feeds it; the transmitter's name
  with `not received here`, `not connected to the source` or `the source doesn't support
  identify`.
- `identify_receiver {output?, receiver?, seconds?, tone?}`: receivers of the desk's own
  output (`output` absent, `"desk"` or `""`) or of an output endpoint (its id); the one named `receiver`
  (as `listeners` names it) or every one. With `tone` it must name one receiver. Errors:
  `no endpoint "e9"`; `NAME isn't receiving that output`; `NAME: the receiver doesn't
  support identify`; `nothing is receiving that output`; `none of that output's receivers
  supports identify`.
- `seconds` 1 to 60 (absent: 10; outside: refused, `seconds: 1 to 60`); `tone` absent:
  false. Both are taken while the desk is locked (they change nothing on it), but a tone
  is refused then. They are audited like other commands; a bus's or an IEM mix's token
  can't send them.
- Library: `Console::identify_input(input, seconds, tone) -> Result<(), String>`,
  `Console::identify_receiver(output: Option<&str>, receiver: Option<&str>, seconds,
  tone) -> Result<usize, String>` (how many were asked); typed `Command::IdentifyInput`,
  `Command::IdentifyReceiver`.

**Processing additions (2026-11-19).** In a channel patch:
- `gate {hold (ms), mode: "gate"|"expander"|"ducker", ratio (expander, 1–10), key
  (channel from 1; 0 its own), key_hpf, key_lpf (Hz; 0 off)}`;
- `comp {mix (%, 0–100: parallel), detect: "peak"|"rms", auto_release, key, key_hpf}`;
- `hpf_slope`, `lpf_slope`: 6, 12 (default), 18, 24, 36 or 48 dB/octave;
- each send's `tap`: `input` (before the trim), `pre_eq`, `post_eq`, `pre_fader`,
  `post_fader` (null: as `pre` says).
Buses: `dim_db` (−60–0, default −20). Talkback: `dim_main` (the main down this much while
talking, −40–0) and `to_iem` (its microphone a lane of the IEM flow, heard there while
talkback is on); `iem_mixes` (the IEM mixes it reaches, ids; `[]` or `"all"`: every
mix), `iem_db` (its level on those phones, −40–+10, default 0: played over the
musician's own mix, whatever they set for that channel) and `iem_dim_db` (the rest of
their mix down this much while it is heard, −40–0, default −10). Talk to one musician:
`talkback {"on": true, "iem_mixes": ["bass"]}`; a reached mix's state then has
`"talkback": {"on": true, "level_db", "dim_db"}`. IEM mixes: at most 64. DCAs and mute groups: `color` (`#rrggbb`). Commands: `channel_reset {n}`
(fresh processing, levels and sends; name, colour, inputs, failover, place and link
kept); `snapshot_recall {name, scope: {…, parts: ["levels"|"sends"|"processing"|
"inputs"|"names"]}, fade_s (0–10)}`; `snapshot_order {names}` (the state's `snapshots`
in that order, the rest after by name). Each IEM mix in the state has `who`: the phones
on it now (`{name, user}`).
Also: `denoise_amount` (%), `insert_point` (`post` | `pre`), EQ band shape `veq` (a
bell whose width follows its gain); `channel_count {n}` (from the next start; the
state's `channels_next`) and `restart {}` (under the IDN Node: saved and started again;
the state's `restartable`); the routing view's `network: [{name, channels}]`.
The round trip: the state's `latency {input_ms, block_ms, plugins_ms, denoise_ms,
output_delay_ms, total_ms, measured}`; `latency_test {output, input}` sends a click out
of a desk output (silent otherwise while it runs) and listens for it on a desk input
looped back to it (cable, card loopback or a network route), answering `{ms, samples}`
within about 2 s.

**Feedback detection** (spec §M.31). Each bus strip's `feedback`: `off`, `detect` (a ring
reported) or `notch` (reported, and a narrow notch placed at it, apart from the bus's EQ);
default `detect` on aux 1–16, `off` elsewhere. A ring is a narrow peak (60 Hz–16 kHz)
standing above its neighbours and the spectrum's average, with no harmonic family, at one
frequency for `persist_ms`, and growing; music, speech and noise are not.
- The desk's settings: `desk {"feedback": {min_level_db (−50), above_neighbours_db (15),
  above_average_db (10), harmonics_db (25), rise_db (3), persist_ms (250), release_ms
  (1000), notch_db (9), notch_max_db (18), notch_q (30), notch_hold_s (0: kept until
  cleared), notches (6, at most 6)}}`; ranges in `controls` (`desk.feedback`). Mode and
  settings are kept with the desk, not taken from snapshots.
- State `feedback {buses: [{strip, bus, name, mode, rings: [{hz, level_db}], notches:
  [{hz, depth_db}]}]}` (each watched bus, and any still holding a notch); also `GET
  /api/v1/feedback`.
- Event `feedback` (warning), text `feedback at 2.5 kHz on Monitor 2` (`: notched 9
  dB` in `notch` mode); over or cleared: level `ok`, `over: true`.
- `feedback_clear {bus? | group? | matrix? | fx?}`: that bus's notches lifted (they glide
  out) and its rings ended, or every bus's with none named. Notches are never saved
  (snapshots, the desk's file); they survive a recall and are gone on a restart.
- Library: `Console::feedback() -> FeedbackView`, `Console::clear_feedback(Option<usize>)`;
  typed `Command::FeedbackClear`, `FeedbackPatch`.

## 5. The Site Manager

Library: `idn_site_manager::host::start(Config { dir, passphrase, discovery_port,
api_port, announce, open_new_site, password, restored, host, voice,
messaging, link }, |line| …)` → `Handle`. `voice`, `messaging`: IDN Voice beside the API (on
its port + 1), with voice, text messages or both (HOSTING.md, "Voice and messaging"); the crate's `voice`
feature (on by default) builds it in, and `default-features = false` leaves it out with
its WebRTC stack (str0m, aws-lc-sys and the cmake it needs). The site password
(`Config::password`, `Handle::set_password`) needs 8 characters, as users' passwords do;
a new user's name is letters, digits and `. _ - @`. Dropping a `Handle` without `stop()`
(in async code too) stops it all. The `Handle`:
`authority()` (machines, approvals, options, keys), `run(user, &SiteCommand::…)` (that
user's role checked, audited as theirs; needs the API), `backups_status()` and
`restore_status()` (reads, as `GET status` has them; need the API), `set_password`, `api()`,
`voice_port()`, `stop()`, and:
- `api_port`: `Some(0)` takes a free port the system picks; no other port is ever tried.
  When the port asked for can't be bound (another program has it), `start` still returns
  `Ok` and the site runs without its API (the discovery server's port taken is an `Err`):
  `api()` is `None` and `api_error()` says why.
  `api()` gives the port actually bound and the certificate's SHA-256.
- `run_from(user, &Caller { address, client }, &SiteCommand::…)` and
  `issue_token_from(user, &Caller, …)`: the audit entry has the caller's address and client
  (`peer`, `client`), as a change over HTTP has. (`run` and `issue_token` leave them empty.)
- `events(since)` / `events_wait(since, timeout)`: the site's typed events after place
  `since` (0: all still kept) as `SiteEvents { events: [SiteEventEntry { seq, at, level,
  text, event }], next, missed }`. `SiteEvent`: `JoinRequested { id, name, kind,
  fingerprint, code, address, by_code }`, `JoinCancelled { id }`, `DeviceJoined`,
  `JoinDenied`, `JoinRefused`, `JoinWithdrawn`, `DeviceRemoved`, `DeviceOnline`,
  `DeviceOffline` (`fingerprint`, `name`), `CodeUsed { id, fingerprint, name }`,
  `CodeExpired { id }`, `CodeBurned { id, replaced }`, `CodeWrong { name, address,
  tries_left }`, and `Other { name, fields }` (a machine needing attention and its end,
  a version mismatch, the machines' own events: idn-node.md §N.41). Ask again from
  `next`. Only the newest 500 are kept: `missed` says some after `since` were dropped
  (read `authority().pending()`, `devices()`, `join_codes()` once, then go on from
  `next`). The same list as the push channel's events; it works without the API too
  (then without `CodeExpired` and the roll-up's events, which the API's monitoring makes).
- **Pairing relayed through another machine** (a client app pairing at a box without the Site
  Manager; idn-node.md §N.42.3):
  - The relay box: `Enrollment::request_key(client, pin)` returns a ticket, and
    `key_answer(ticket)` returns `None` while waiting, then a `KeyGrant { approved, id,
    key, scope, engine, error }`. This works through the box's IDN Node as well; a ticket
    the Node no longer knows (it was restarted) is answered too: `approved` false, `error`
    why. Ask for a new one then.
    `withdraw_key_request(ticket)` takes a waiting request back (a client that typed a
    wrong code and asks again): it leaves the host's list (`KeyRequestCancelled`).
  - The host: `SiteEvent::KeyRequested { id, client, via, via_fingerprint, pin }` tells
    it a request is waiting. `key_requests()` lists them with the PIN typed. It answers
    with `approve_key_request(id, user, &caller, &TokenAud, scope, days)`, which makes the
    named key here and sends it back through the relay, or `deny_key_request(id, user,
    &caller, why)`. `KeyRequestCancelled { id }` means the relay went away, or 10 minutes
    passed.
  - The relay keeps nothing, and its keys outlive it. Approval levels are the host's to
    apply.
  - The pairing code a relay shows comes from the site: `Enrollment::pairing_code(timeout)`
    returns `(code, until)`, six digits valid for 10 minutes (until used, or burnt by 5
    wrong tries): the same codes as join codes (`trust::codes`). The client types it on the relay, which passes it as `request_key`'s
    PIN. The site checks it, and the host sees `code_ok` (`SiteEvent::KeyRequested {
    code_ok }`, `KeyRequest::code_ok`), so a host's PIN-only level can pair it with no click.
    A wrong code is told to the relay at once: `Enrollment::key_status(ticket)` returns
    `KeyStatus::Waiting { code_wrong: true }` (the request still waits for a person), and
    `pairing_code_left(timeout)` also returns the seconds a code has left.
  - Only a machine the site marked as a pairing relay gets codes:
    `SiteCommand::Relay { fingerprint, on }` (admins;
    `Authority::set_relay`), shown as `DeviceHealth::relay` and `EnrolledDevice::relay`.
    On any other machine `pairing_code` fails (`PermissionDenied`, "isn't a pairing
    relay"), and a request through it is never `code_ok`: it waits for a person. Mark
    each box that relays pairings once (otherwise any machine of the site could ask for
    its own code and verify its own request). On a relay machine its IDN
    Node gives the code, and passes a request's PIN, only to the program hosting the Node
    (the same process: the host with the Node embedded) or an administrator; another
    program's request goes without its PIN (it waits for a person). Through the Node the
    errors keep their kind (`PermissionDenied`, `AlreadyExists`, …).
- **A host's media library** (v2, idn-extensions.md §E.12.11.1). On this box:
  `let lib = LibraryServer::open(dir, "MyLibrary")?; let _ch =
  lib.serve(handle.join_own_site(member_dir, "MyLibrary", DeviceRole::App)?)?;`, optionally
  `lib.set_prober(Arc::new(move |p| idn_ffmpeg::media::library_facts(p, &ffmpeg)))`,
  `lib.make_previews(true)` and `lib.make_thumbnails(true)` (preview copies and
  thumbnails made by the library itself, below) and `lib.serve_links(listener,
  base_url)` (play links, below).
  `LibraryServer::close()` stops it and returns once saved, and a second `open` on a
  folder waits for the first's end; `Library::marked(holder)` and `LibraryServer::marked`
  read a holder's marks without changing them; the usual endings are taken (mpg, m2ts,
  3gp, ogv, flv, tga, heif, jfif and others), and `library::take_endings(&["r3d"],
  "video")` adds a host's own.
  The host itself can also call `lib.import`, `lib.catalog`, `lib.delete`, `lib.marks`,
  `lib.changes`, `lib.set_info` and the rest directly.
  - Titles and tags live in the index (`Library::set_info(id, title, tags)`, request
    `idn.library.set`); `Library::move_item(id, folder, confirm)` (`idn.library.move`)
    moves an item with its id kept, refused while held in use unless `confirm` types back
    its file's name or id, like a delete. Every catalog item has its lasting id and its
    `path`; a catalog's `version` is the index's place, not a time.
  - An item keeps its id when its file is moved or renamed by hand in the library's folder,
    seen by the file's size and time, with the file's name where several files share these (a
    folder renamed). Files that can't be told apart so (several of one size, written in the
    same second, and renamed) are recognised by their content: each shows under a new id for a
    moment, until its SHA-256 is worked out in the background, then under its own again
    (`removed` for the new id and `added` for the old one in the changes; `merged` with `into`
    when the new id was marked in use or put in a set meanwhile: it answers as the old one).
    The SHA-256 of an item moved by hand is checked in the background too: when the file has
    other content after all, it becomes an item of its own (`removed`, then `added` with
    another id). An item with no SHA-256 yet (new files are hashed in the background at 40
    MiB/s, a fixed rate: about 7 hours a TB) and a recording, which never has one, are held to
    their file's first and last 64 KiB instead (a recording: of its `session.json`), read soon
    after the file is found: a file of the same size and time whose ends differ is a new item.
    (Two files that differ only between their ends can't be told apart so.) An item whose file is away is kept aside for 24 hours (at most 10,000 of
    them); one with a SHA-256 for as long as a file of its size is still to be read, which
    may be it (at most 100,000 of these). Meanwhile it stays in its sets, and marks naming
    it are kept.
  - **Checking a library's items.** Before items were told apart by content, files of one size
    written in the same second could take one another's id, title, tags, sets and SHA-256 when
    they were renamed or moved together; such a library stays so until it is checked. Signs of
    it: a title on the wrong clip, a fetch that fails with "SHA-256 mismatch", a backup check
    that goes on saying `mismatched`. Run the check once after updating a library where that may
    have happened: `Library::check("start")`, `LibraryServer::check_start()`, the request
    `idn.library.check {"how": "start"}`, or `{"op": "check", "how": "start"}` of the Node's
    local `library` request (not with a read-only token). Every file with a SHA-256 is read
    again in the background, after new files and at most 40 MiB/s: about 26 s a GB, 7 hours a
    TB. Nothing changes until all are read; then, in one step, each file whose item carries
    another file's SHA-256 is given the item its bytes are, with its id, title, tags, data and
    sets, or a new id when there is none, and an item whose own file isn't found is kept aside
    for 24 hours in case the file comes back.
    A file edited in place with its size and time kept (some tag editors do) is not seen by the
    looks at the folder; the check finds it, and it keeps its item: id, title, tags, data and
    sets, with the new SHA-256 (told as `changed`, counted in `edited`). Only where that is
    certain: the item's SHA-256 was read from the file at that place before, no item has the new
    bytes, no other file has the old ones, and no file of that size waits to be read; else the
    file gets a new id, as above. The library keeps with each item whether its SHA-256 was read
    from the file at its place. Items from before this was kept don't have it: they have it once
    a check has found item and file alike, so run a check once on an existing library, before
    files are edited so. An item loses it when it is told by size and time alone (renamed or
    moved by hand, away and back), or when a file of its size and time goes away, until its
    file is read again: after a move by hand by itself, else by the next check. Marks and sets go on naming the same item, so an
    item in use may have another file afterwards: run it while no show plays from the library.
    Recordings and archived items are left as they are.
    `check("status")` (`{"how": "status"}`, or no `how`) answers `{"state": "none" | "running" |
    "finishing" | "done" | "stopped", "files", "hashed", "bytes", "hashed_bytes", "skipped",
    "put_right", "new_ids", "edited", "kept_aside", "started", "ended"}`; `start` and `stop`
    answer the same. `skipped` counts files that changed meanwhile or couldn't be read. `start` is refused
    while a check is under way; `stop` ends one with nothing changed. A check ends with the
    program: start it again after a restart. The items' changes are told in the changes as any
    other, and one line in the log says how it went.
  - `Library::upload(path, folder, progress)` puts a file into the library, checked by
    its SHA-256. A push cut part way (a connection lost or stalled) is sent again after a
    short wait (1 s, doubling up to 8 s), from the bytes the library already holds, up to
    5 times (`Library::set_upload_retries`); a refusal (no room, not allowed, a bad name)
    is not tried again. Once the tries are used up the error ends "(the bytes sent are
    kept for 15 minutes: upload again to go on)": calling `upload` again with the same
    file and folder from the same machine within 15 minutes goes on from the bytes the
    library already holds, after a cut or a push that stalled (no byte for a minute)
    alike. Nothing is kept through a restart of the library: an upload then starts from
    the beginning.
  - Sets, copies, kinds and revisions (idn-extensions.md §E.12.11.3): `Library::sets`,
    `set_make`, `set_change`, `set_items`, `set_delete` (ordered, nested lists of items,
    with rights and an optional owning program); `Library::duplicates` and `merge` (keep
    one copy, the others' ids answer as it for ever) and `restore_as(id, "new" |
    "unmerge")`; `attach`, `detach`, `item_data` (your program's own JSON on an item, up
    to 8 KB, nested at most 16 deep, at most 32 programs' data on one item), `fonts`, and every item's `kind`. Pass the `rev` you last saw
    (`set_info_rev`, `move_item_rev`, `delete_rev`): a change made elsewhere since is
    refused as `changed_elsewhere` with the item as it is now; send it again with
    `overwrite` to replace it. `Library::set_share(name, write, all_files)` sets an
    indexed folder's switches (admins). `Library::catalog_of(&["font"])` and
    `changes_of(since, wait, &[..])` filter by kind. `attach`, `detach`, `item_data` and
    `set_kind` take a `Rev` like `set_info_rev`. An overwrite keeps what it replaced:
    `Library::replaced(of)` lists those versions and `replaced_restore(id)` gives one
    back. Each item says when it was last fetched or played (`Item::used`; also in
    `duplicates`).
  - Entries and folders in a set (idn-extensions.md §E.12.11.6), for a program that
    keeps presentations, playlists and the like in the library: an entry is `{"id",
    "kind", "name", "item"?, "data"?, "rev"}` (`kind` your word, 1–32 of `a-z 0-9 -`;
    `item` the library item that is its content, uploaded as any file; `data` your JSON,
    8 KB, 16 deep); folders `{"id", "name", "parent"?, "data"?, "changed"}` (`data` as an
    entry's; 8 deep, 2 000 in a set). An entry answers the `folder` it is in. A set
    answers `entries`, `folders`, `layout` (`{"": [ids], FOLDER: [ids]}`: every entry,
    folder and media item in one list) and `layout_at` (Unix ms); its `items` stay the
    media items, in layout order. Entries and media items together: at most 50 000 in a
    set. **At those limits** (measured: one set of 50 000 small entries in 2 000
    folders, a release build on a small desktop processor with an SSD): `set_entries`
    for 1 000 ids 11 ms (163 kB answered), for the whole set 115 ms (6.9 MB); the set's
    full answer 250 ms (8.1 MB); the brief list of sets 2 ms; one entry made or changed
    about 1 ms, saved (only what changed of the set is written; the index is 4.5 MB on
    disk); the Node holds about 130 MB more for such a set. Times grow with the set,
    roughly in step with its size.
    `Library::set_entry_make(set, kind, name, {"item", "data", "folder", "at"})`,
    `set_entry_change(set, id, {"rev", "overwrite", "name", "kind", "item", "data",
    "folder", "at"})` (`null` takes `item` or `data` away; `folder` moves it there, at
    `at` or the end, without raising its `rev`; a stale `rev` is `changed_elsewhere` with
    the entry as it is now), `set_entry_delete(set, ids, holder)` (the items stay),
    `set_folder_make(set, name, {"parent", "data", "at"})`, `set_folder_change(set, id,
    {"name"?, "data"?, "holder"?})` (`data` `null` takes it away),
    `set_folder_delete(set, id, with_contents, holder)` (by default what is in it moves
    up a level, in its place), `set_layout(set, {"move": [ids], "to", "at"?})` or
    `set_layout(set, {"folder", "order": [ids]})` (no `rev`: the last one holds; send the
    `layout_at` you saw and a list's order given since comes back as `"replaced": {"at",
    "by", "folder"}`, so you can tell the person (`by` is `{"holder"?, "user"?}`, empty
    when the caller named neither); a move alone replaces nothing) and
    `set_entries(set, kinds, folder)`; requests
    `idn.library.set_entry_make`, `set_entry_change`, `set_entry_delete`,
    `set_folder_make`, `set_folder_change`, `set_folder_delete`, `set_layout` and
    `set_entries`, each with `"set"` and `"holder"?` (rights and holder as for the set's
    other changes). `idn.library.sets {"id", "kinds"}` answers only entries of those
    kinds (and `entries_all`, how many the set has; its `layout` and `folders` come
    whole, so the layout may name entries not answered). `set_entries {set, kinds?,
    folder?}` answers every entry asked for in one answer (no paging: `folder` narrows
    it to one folder, and `set_changes {since}` keeps a listing up to date); `set_items` takes `"folder"` for where `add` puts new items.
    An entry whose item is in the trash answers `"missing": true`; a merged item's
    entries follow the kept item; the item's `sets` (in `duplicates`) name the sets where
    it is an entry's content. A set kept by an overwrite keeps its entries, folders and
    layout, and `replaced_restore` gives them back.
  - Sets for a program that keeps many (idn-extensions.md §E.12.11.7):
    `idn.library.set_entries {"ids"}` (at most 1 000, of any sets) answers `{"entries":
    [entry + "set"], "missing": [ids]}` (`Library::set_entries_by_id`; an entry of a set
    you may not see is missing). `sets {"brief": true}` (with or without `"id"`) answers
    each set without `items`, `entries`, `folders` and `layout`, with `"counts":
    {"items", "entries", "folders", "kinds": {KIND: n}}` (`Library::sets_brief`,
    `set_brief(id)` with a `SetCounts`). Each thing in a set keeps when it was put in its
    list, each list when its order was given, each folder when it changed
    (`Set::placed_at`, `ordered_at`, `folder_changed_at`); `layout_at` is the newest of
    them. Every entry answers `"changed"`: when it was last made or changed (Unix ms;
    `null` when not known), set by `set_entry_make`, `set_entry_change` (also with a
    file) and putting a version back, never by a merge. Feed:
    every `set_changed` carries `"set"`, `"rev"` and `"seq"`; `{"what": "entries",
    "added": [{"id", "rev"}], "removed": [ids], "changed": [{"id", "rev"}]}` and
    `{"what": "layout", "moved"?, "ordered"?, "folders"?: {"added", "changed",
    "removed"}, "replaced"?}`; more than 1 000 ids come as several events, all but the
    last with `"more": true`. `idn.library.set_changes {"since", "set"?}` answers the
    sets' events after `since` (`{"events", "seq"}`), or `{"reset": true, "seq"}` when
    some are no longer kept (the last 20 000, not kept through a restart): read the sets
    again then (`Library::set_changes(since, set)`).
  - New bytes for an item (idn-extensions.md §E.12.11.7): `Library::replace(id, path,
    rev, overwrite, progress)` and `replace_bytes(id, bytes, rev, overwrite)`; request
    `idn.library.replace {"id", "rev"?, "overwrite"?, "content": BASE64}` (at most
    `MAX_INLINE_BYTES`, 4 MB) answers the item, or `{"id", "rev"?, "overwrite"?, "size"}`
    answers `{"token", "file_id"}` and the file is pushed as an upload is. The item keeps
    its id, name, place, title, tags, kind, sets, entries and data; its size and SHA-256
    change and its `rev` goes up (feed `changed {"what": "file"}`). `rev` is checked when
    asked and again once the bytes are in (stale: `changed_elsewhere`, the pushed bytes
    dropped, unless `overwrite`). The old bytes stay as a version for the trash's days
    (`replaced` lists it with `"file": true, "size"`; `replaced_restore` puts them back,
    itself a replace) and count as trash for room. The same bytes as now change nothing.
    Not for a recording, nor in a share whose `write` is off; a viewer may not. The host:
    `LibraryServer::replace_from(id, path, rev, by)`.
  - An entry and its file at once: `set_entry_make` and `set_entry_change` take
    `"content": {"name", "folder"?, "base64"}` (item and entry written together, as one
    journal record) or `{"name", "folder"?, "size"}` (answers `{"token", "file_id"}`; the
    entry is made or changed only once the pushed file is in, and `upload_state` then
    answers `"entry"`; a push given up leaves neither). A change of an entry that has an
    item replaces that item's bytes, the entry's `rev` the check; otherwise a new item is
    made in `folder` under `name` (the item's file keeps its name and place from then;
    an entry's name is not its file's). `base64` is the standard alphabet with padding
    (RFC 4648 §4; white space ignored; the URL-safe alphabet is refused). A pushed file
    comes from a machine of the site: the library's host program gives a path instead,
    for a file of any size (`LibraryServer::set_entry_make_from(request, path)` and
    `set_entry_change_from(request, path)`: the request as `set_entry_make`'s or
    `set_entry_change`'s without `item`, `"content": {"name"?, "folder"?}` for the
    item's file name (none: the file's own) and library folder, `"as": {"role", "user"}`
    for who it is made for; the file is copied in and stays where it is; item and entry
    are one journal record). `Library::set_entry_make_with_file(set, kind, name, path, folder,
    more, progress)` and `set_entry_change_with_file(set, id, path, folder, change,
    progress)`. `set_entry_delete {"ids", "with_items": true}`
    (`Library::set_entry_delete_with_items`) also puts into the trash each of their items
    no entry or set holds then (`"trashed": [ids]`, `"kept": [{"id", "why"}]?`).
  - The index is kept as `.library/index.cbor` plus a journal `.library/index.log`
    (CBOR); an index from an earlier release is brought over at the next save, the old
    one kept as `index.json.old`. `idn-node library dump FOLDER` prints it as readable
    JSON.
    While the library is open it writes only to the index it read: when another is found in
    the folder (a disk mounted there since), that one is taken in at the next look and
    `changes` answers `missed`; when the index is gone (the disk away), the items stay as
    they were and nothing is written until it is back or the library is opened again.
  - Shared index (idn-extensions.md §E.12.11.4): an indexed share's index can be kept on
    the share for every server indexing it (`roots {share, shared_index: true}`).
  - Moving a set: `idn.library.set_change {"id", "parent"?, "at"?}`
    (`Library::set_change(id, {"parent", "at"})`). `parent` is the set to move it under, `null` or
    `""` the top level; `at` its place among that parent's sets (0 first; none: last);
    `at` alone reorders it where it is. The set keeps its id, entries, folders, layout
    and the sets under it (feed `set_changed {"what": "moved", "parent"}` for it and
    `order` for each parent that changed). Moved to the top level it keeps the rights it
    had; moved under a set it follows that set's. Refused: under itself or a set under
    it, deeper than 16 levels.
  - Recordings (idn-extensions.md §E.12.11.5): a folder directly in the library's
    `Recordings/` that holds a `session.json` (a desk's multitrack) is one item of kind
    `recording`, its path the folder's, its size the folder's total; the files in it are
    not items. `Item::recording` holds its facts (`rate`, `tracks` with each track's
    `files` and `bytes`, `seconds`, `bytes`, `format`, `marker_count`, `start`,
    `start_site_ns`, `growing`, `desk`); its `duration` is its `seconds`. The markers
    themselves come with `Library::recording(id)` (its `recording.markers`), not with
    every listing. From another
    machine of the site: `Library::recording(id)` (facts and files),
    `recording_files(id)` (each file's path in it and bytes), `recording_link(id, file)`
    (a link with byte ranges, as `link`'s) and `recording_fetch(id, file, to, progress)`
    (file id `lib:ID/FILE`). A path out of the folder (`..`, absolute, a link leading
    out) is refused. A recording can't be merged. A recording and any file in the
    library's top-level `Exports/` (`idn_library::index::EXPORTS`, its name in any case;
    a desk's exports published there) are listed `"local_only": true`
    (`Item::local_only`, else false), known from their place, so a look at the folder
    and a reopen keep it. Both are in the cloud backup like any other file. It goes into the trash
    and back as a whole folder; it stays in `Recordings/` (a move elsewhere is refused);
    nothing is moved or uploaded into its folder. While the desk writes it
    (`idn_library::recording::mark_growing(dir)` / `clear_growing(dir)`, the file
    `recording.lock`; stale after a minute with no file written) it is `growing`: delete
    and move are refused and the cloud backup leaves it out of that copy.
  - Show boxes use `Library::find(member)` and `library::cache::Cache`.
    `Cache::pins(holder, "set"|"add"|"remove", ids)` pins items per holder (an item stays
    while any holder pins it; at most 10,000 per holder and 64 holders; `pin(ids)` is
    holder `""` with `set`); `pin_kinds(holder, ["font"])` keeps every item of those
    kinds, new ones included. An id merged into another answers as the kept item's copy.
    `state(id)` says `local`, `fetching {done,total}`, `waiting`, `missing`, `failed
    {why}` or `not_local` (`ItemState::to_json`); `path(id)` answers at once, `None` when
    not here, and `want(id)` fetches now. `space()` / `space_of(holder)` gives `{pinned,
    local, not_local, copies, bytes_used, cap}`. Over the cap, unpinned copies go, least
    recently used first. Without its list (`cache.json`
    missing or unreadable) the cache keeps the copies in its folder; set the pins again at
    each start. Such a copy is served while the item's SHA-256 isn't known; once it is, the
    copy is read against it first (`waiting` meanwhile), and fetched anew when it differs.
    In a site with more than one library (the host's
    box and an IDN Node's media folder), `Library::find_on(member, fingerprint, timeout)`
    reaches a given machine's, `find_named(member, "MyLibrary", timeout)` one by its own
    name, and `Library::list(member, timeout)` lists them (`LibraryInfo { name, machine,
    fingerprint, items, v2 }`).
  - A box off site, joined by the machine link alone, has no channel to the library's
    machine. The program hosting the Site Manager serves its library over the link
    (`site.link()…serve_library(&library)` on the link's `SiteManager`), and the box uses
    `node.link().library(timeout)`: the same `Library` (catalog, changes, fetches,
    uploads, a `Cache` on it), each operation one link stream, files sent behind
    everything else on the link. `Library::link` (a play address on the library's own
    network) is the one call that doesn't apply there. Where the library is on another
    machine than the Site Manager's, that machine's program calls
    `node.link().serve_library(&library)` and the Site Manager's program
    `serve_library_on(Some("MACHINE"))`: the boxes' calls stay the same.
  - A show box with its own channel (`Channel::start` with its own handler) can use that
    channel for the library: `Library::find_named_via(channel, "MyLibrary", timeout)`,
    `find_on_via` and `list_via`. The box then has one endpoint toward the library's
    machine. Where the box's IDN Node holds the machine's endpoint, start the channel with
    `client_only: true`. The library's box can then send it requests with
    `channel.request(box_fingerprint, …)`: a request tries the box's endpoints in turn
    until one knows the type, so two channels of one box don't replace each other's
    connection.
  - Previews: on the library's box, the host serves them itself from `lib.path_of(id)`; from an
    IDN Node's library, or a host's that serves links (`serve_links`, below), a site
    member asks `lib.link(id)` (a link with its own token, for a while). There are no
    links opened with a host program's long-lived key: the key would cross the network
    in plain HTTP.
  - Preview copies (added 2026-12-15): on an IDN Node's library, IDN Data makes a small
    copy of each video for scrubbing: H.264 + AAC in MP4 with its index at the front, at
    most 540 lines high (aspect kept, never scaled up), about 1500 kbit/s, a keyframe
    every second, the first sound track as stereo AAC 128 kbit/s; one at a time, at the
    lowest priority, taking up to about three cores while a copy is made. A video no higher than a copy and at most about twice its bit rate gets
    none (it is its own preview); pictures and sound get none. Every item says
    `Item::proxy`: `null` (none known), or `{state: "making" | "ready" | "failed" |
    "none", size?, height?, error?}` (`ready`: its bytes and lines; `making`: the bytes
    made so far, once there are some; `failed`: why; a
    refusal by ffmpeg is not tried again until the file changes, running out of time or
    room is tried again after an hour, doubling to a day; a video ffprobe can't read, or
    one looked at on a machine without FFmpeg's `ffmpeg` and `ffprobe` programs, is
    `failed` saying so, and is looked at again once the programs are there; a video file
    with sound alone gets none). It is made again when the item's file or the settings
    change, and removed with the item. The copies use libx264 when the machine's ffmpeg
    has it, else OpenH264 (the LGPL FFmpeg shipped with IDN). Low priority keeps them
    out of the desk's way only while the machine has free cores: on a machine held to a
    CPU quota (a VM or container capped by its cgroup), the copies take from the same
    quota and the desk can run late, so turn previews off there or give it more room.
    `Library::proxy_link(id)` (`idn.library.proxy`) gives a link to it, `{url, expires,
    size}`, with the same token, life and byte ranges as `link`; an error while there is
    none. The settings are the library's: `Library::set_previews(on, height, kbps)`
    (administrators; `idn.library.settings {"previews": {"on"?, "height"?, "kbps"?}}`;
    defaults on, 540 lines (144–1080), 1500 kbit/s (200–8000)), shown in `space()` as
    `previews`. A copy is kept at `.library/proxies/HASH.mp4`
    (`idn_library::proxy_file(dir, id)`, the thumbnail's name, so it goes with a moved
    item).
  - A host serving a library of its own makes the copies itself once it calls
    `lib.make_previews(true)` (`false` stops making new ones): the same copies, rules and
    settings as above, one at a time on a thread of the library's, the copy under way
    stopped when the library closes (and made again at its next start). Call
    `idn_common::paths::set_programs_dir(dir)` at start: `ffmpeg` is used from IDN's
    programs folder, else from the `PATH`. A video's facts come from `set_prober`; without
    a prober the library reads them with `ffprobe` (and lists them in the catalog too).
    When a program is missing, `make_previews(true)` returns an error naming it (an
    `ffmpeg` without an H.264 encoder too); copies stay on, none is attempted until the
    program is there (looked for again every 20 s), and `space()`'s `previews` says so:
    `{"on", "height", "kbps", "made_here": true, "error"?, "code"?}` (`code`: `ffmpeg_not_found`; also in an
    item's `proxy` that failed for it) (`lib.preview_maker()`: `None`
    not made here, `Some(Err(why))` waiting). The copies' states are kept with the
    prober's facts (`.library/facts.json`) and shown in `Item::proxy` as above. Without
    links served (below) such a library gives no play links: the host serves a copy
    itself from `lib.preview_file(id)` (the MP4's path, `None` while there is none), with
    `idn_library::proxy::file_answer(method, range, &path, "video/mp4",
    idn_library::proxy::CHUNK)` for `GET`/`HEAD` with byte ranges. Over the site,
    `idn.library.proxy` from it answers `{state: "ready", size, height}` without a `url`
    (an error while there is none), and `Library::proxy_link` says there is no link.
    Another machine of the site gets the copy's bytes with
    `Library::proxy_fetch(id, to, progress)`: a fetch like an item's (resumed, checked
    whole), by the file id `libproxy:<id>`; "not found" while there is none. It works
    from any library, one with links too. An item IDN Data has looked at is left to IDN Data; the IDN Node never makes copies
    itself. A video whose `ffprobe` runs out of time (30 s: a slow share, a disk spinning
    up) is not kept without details: it is probed again after 20 s, then after longer
    waits up to 10 minutes, as IDN Data does. Every `ffmpeg` and `ffprobe` the library
    starts ends with the host's program, even killed or crashed (Linux: the parent-death
    signal; Windows: a job that ends with it), so no copy goes on as an orphan.
  - Thumbnails made by the host's library itself: `lib.make_thumbnails(true)` (`false`
    stops making new ones). The same thumbnails as IDN Data's: a JPEG 320 pixels wide of
    each video (a tenth of the way in, at most a minute), picture, and sound file with a
    cover, kept at `.library/thumbs/HASH.jpg` (`idn_library::thumb_file(dir, id)`),
    made one at a time with the library's background work once the item's facts are read
    (from `set_prober`, else `ffprobe`), again when its file changes, removed with the
    item. A thumbnail that can't be made is tried again only when the file changes.
    `Item::thumb` says which items have one, and `idn.library.thumb` (`Library::thumbnail(id)`)
    answers the JPEG from then on, as from an IDN Node's library ("no thumbnail" while
    there is none, with the program missing named after it when that is why). The host reads one itself from `lib.thumbnail_file(id)`. A program
    missing: `make_thumbnails(true)` returns an error naming it, thumbnails stay on and
    none is attempted until it is there (looked for again every 20 s), and `space()` says
    so: `"thumbnails": {"made_here": true, "error"?, "code"?}` (absent while thumbnails aren't made
    here; `lib.thumbnail_maker()`: `None` not made here, `Some(Err(why))` waiting). The
    states are kept with the prober's facts. An item IDN Data has looked at is left to
    IDN Data.
  - Play links from the host's library: `lib.serve_links(listener, base_url)` serves
    them on a `std::net::TcpListener` the host binds (plain HTTP, where the site's
    machines reach it), `base_url` (`http://HOST:PORT` as clients reach it; a path after
    it too) the start of every link. From then on `idn.library.link`,
    `idn.library.recording_link` and `idn.library.proxy` from that library answer as an
    IDN Node's library does: `{url, expires}` (`size` too for a recording's file and a
    preview copy; the copy's `state` and `height` with it), a link
    `BASE/lib/TOKEN/NAME` with a 128-bit token good for 12 h, answering `GET` and `HEAD`
    with byte ranges (a range asked for: `206`, at most 8 MiB an answer; none: `200` with the whole file; `416` for a range that doesn't
    fit, `404` for a token never given or a file gone, `403` once the link has ended), so
    `Library::link`, `recording_link` and `proxy_link` work. It stops when the library
    closes (its port free then). Once per run: a second call is refused
    (`AlreadyExists`), and a `base_url` that isn't `http://` or `https://` with a host
    (`InvalidInput`). The token is the key and the bytes aren't encrypted: bind it on the
    site's own network.
  - **Archive tier.** A library can keep items' bytes in a bucket while the folder stays
    its working store. The host gives it with `lib.set_archive(ArchiveSettings {
    location, folder, library, after_days, recordings_after_days, restore_on_open,
    restore_on_open_max_mb, .. }, &storage)` (`lib.clear_archive()`: no archive any more;
    checked first, nothing asked of the location then). `location` is the id of a storage
    location ("Storage locations" below) of `storage`, an
    `Arc<idn_storage::Storage>` (`Storage::at(state folder)`): a folder, an S3-compatible
    store, an SMB share, a Google Drive, any rclone remote. The files go into the folder
    `folder` in it (default `idn-library`, `""` its top) as plain files under their keys,
    readable without IDN. The address, the sign-in and the speed limit are the location's,
    shared with whatever else uses it on the machine. It is opened when first needed (an
    rclone, for the kinds that use one, is started on the archive's thread then), opened
    again once the location was changed, and let go of when the library closes. Until it
    answers (not set up yet, rclone missing, the share not mounted, the folder not there,
    the sign-in refused) every job waits, the reason in the status's `last_error` and the
    location's health in `location_state`; while transfers are paused (`storage.live`) they
    wait where they are. What a person waits for (an item played or opened from the archive)
    is held to neither the limit nor a pause. A Node's own library:
    `IDN_LIBRARY_ARCHIVE_LOCATION` (the id; unset: no archive), `IDN_LIBRARY_ARCHIVE_FOLDER`
    (`/`: the top) and `IDN_LIBRARY_ARCHIVE_NAME` (`library`). `lib.archive_settings()` gives
    the settings as said. A store of your own, or a test double, is given with
    `lib.set_archive_bucket(settings, Arc<dyn idn_library::Bucket>)`.
    - An archived item's object is at `LIBRARY/FOLDER/NAME (ID-RANDOM).EXT` (`LIBRARY`:
      `library`, else the library's name; `FOLDER/NAME.EXT`: its place when archived;
      `RANDOM`: 8 hex digits, new for each time it is archived; the name is cut to 230
      bytes, the id, the random part and the ending kept), so no item takes another's
      object, nor does another library with the same item (one restored from the other's
      copy) archiving to the same place. Items archived before keep the key stored with
      them, whatever its form: read a key from the library, don't build it. The file is as it is: the bucket
      is readable without IDN; each object is sent with its type by its name
      (`video/mp4`, `audio/wav`, …), so a plain read of it plays in a browser. The file
      leaves the folder; its catalog entry stays (`archived: true`, `archived_at`, its
      `size` and `sha256` as they were), with its thumbnail, preview copy and facts.
      Moves, titles, tags, sets, versions and marks go on working; a move leaves the
      object where it is.
    - Recordings: a recording's sound files (its tracks, and any other sound in its
      folder) go to the bucket, each at `LIBRARY/PATH (ID-RANDOM)/FILE`, each checked as an
      item's file is; its manifest, markers, waveforms, edit lists, mix versions and
      other small files stay in its folder, so it still lists and draws.
      `idn.library.recording` answers `"archived": true`, its facts as they were when it
      was archived (its length, tracks, format; its markers as they are now), and its
      files in the bucket listed with the others, each `"archived": true`. A track plays
      from the bucket (`idn.library.recording_link`); fetching one over the file channel
      brings the recording back (below). Never archived: a recording being made or
      fetched, one with an edit list open (on this machine, or held by another), and one
      whose files were read within `recording_idle` (10 min: a machine following it, a mix
      of it being exported, a play link asked for or a segment of it fetched), asked by hand or by the rule, with why. It follows the
      archived lifecycle as an item: restored, moved, trashed with its small files, its
      objects deleted once the trash's days are up (but not those of one that came from a
      copy: below). Progress (`archive_progress`,
      `restore_progress`) counts its bytes over all its files.
    - Reading: `idn.library.link` answers a link as for any item (`size` too) that
      streams from the bucket through the library, ranges of at most 8 MiB fetched as
      asked with a small read-ahead cache (`cache_ranges`, 4).
    - Restore on open (`restore_on_open`, on by default; `IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN=off`):
      a fetch over the file channel (`Library::fetch`) of an archived item, or of an
      archived recording's track (the recording opened), queues its restore ahead of the
      others and is refused meanwhile with an error starting `restoring`:
      `restoring: DONE of TOTAL bytes back from the library's bucket (ask again shortly)`
      (`idn_library::restoring_progress(text)` reads `(DONE, TOTAL)`), the
      `restore_progress` events flowing; ask again once `restored` comes. An item bigger
      than `restore_on_open_max_mb` (0, the default: no limit;
      `IDN_LIBRARY_ARCHIVE_RESTORE_ON_OPEN_MAX_MB`) is refused with `archived: N MB …:
      restore it first`, for the application to ask the person, then call
      `archive_restore`; one whose restore failed lately is refused with `archived:
      bringing it back failed: WHY`. While the bucket doesn't answer the refusal starts
      `bucket unreachable` (never "no such file": the file channel carries the reason).
      Links and ranged reads keep reading from the bucket meanwhile. With it off, a fetch
      is served from a copy fetched first (a slower start; the copy kept an hour after its
      last use, `stage_keep`). What needs the file itself
      is refused with an error starting `archived` until the item is restored: a replace,
      a merge that would drop it, `LibraryServer::local_path(id)` (a desk playing it from
      the folder), an IDN Node's `media_send` (error code `archived`). While the bucket
      doesn't answer, a read fails saying `bucket unreachable`
      (a link answers `503`); items in the folder are not touched.
    - Moving: `Library::archive(id)` / `archive_folder(folder)` (`idn.library.archive
      {"id"} | {"folder"}`, `""` the whole library) and `archive_restore(id)` /
      `archive_restore_folder(folder)` (`idn.library.archive_restore`) queue jobs and
      answer `{"queued": [ids], "skipped": [{"id", "why"}]}`. Never archived: a
      recording in use (above), an item of an indexed folder (`@NAME/…`), one whose SHA-256
      isn't worked out yet, one whose new bytes are being uploaded. Before an item is sent its file's
      SHA-256 is worked out again and checked against the index's; after, the object's
      size is checked; only then is the file removed. A restore fetches the object
      beside the library (carried on from where a stopped try left off), checks its size
      and SHA-256, puts it back at the item's place with its time, and deletes the
      object. One job at a time, at most `queue_max` (1000) waiting, within the
      location's speed limit; `Library::archive_stop()`
      (`idn.library.archive_stop`) stops the job under way and drops the rest:
      `{"stopped", "dropped"}`. A bucket that doesn't answer is waited for: 5 s
      (`retry_min`), doubling to 5 min (`retry_max`), its job tried again first, under the
      key it began with. The wait ends early, within a second or so, once the location has
      another address or sign-in or comes to this machine, and once another use or a test of
      it works (`retry_min` after the last try at the soonest). A job that failed or was
      stopped lets go of its key: archived again, the item gets a new one.
      An S3 store that is busy (408, 429) or refuses the sign-in (a key replaced, a clock that
      is wrong) is waited for the same way, deletes too. For a refused
      sign-in `last_error` says `bucket unreachable: the sign-in is refused: …` with the
      store's code, and `location_state` is `refused`.
    - A file put by hand at an archived item's place in the folder: the next look at the folder
      (`idn.library.rescan`, or the one every 20 s) takes it in as an item of its own there,
      and the archived item is listed beside it, `NAME (2).EXT` (`changed` for it, `added` for
      the file), with its id, its object, its title, tags, data, marks and sets;
      `archive_restore` brings it back to that place. A folder made there moves it so too, and,
      where the disk takes names that differ only in case for one, a file so named. A file of
      the item's size is read whole first (40 MiB/s; the look waits for it): with the item's
      own bytes it is that item again, archived no more (`restored`), and its object is deleted
      from the location and folder it was put in, also when the archive has been set to another
      since. While that location doesn't answer or isn't on the machine, or the library has no
      archive set, the delete waits (`delete_waiting`), over restarts too; it is a use of the
      location until then. Each is said in the log.
    - The rule, off by default: `after_days` (`IDN_LIBRARY_ARCHIVE_AFTER_DAYS`) archives
      the items not read and not changed for that many days, at least `min_bytes` big
      (1 MiB; `IDN_LIBRARY_ARCHIVE_MIN_MB`), looked for every `rule_every` (1 h).
      Recordings go by their own days, `recordings_after_days`
      (`IDN_LIBRARY_ARCHIVE_RECORDINGS_AFTER_DAYS`; 0, the default: the rule never
      archives a recording). It
      leaves a pinned item and one held in use (marks). `Library::pin(id)` /
      `unpin(id)` (`idn.library.pin`, `idn.library.unpin`) answer the item
      (`pinned: true`); asked by hand, a pinned item is archived.
    - Deleting an archived item puts it in the trash with its object kept; once the
      trash's days are up the object is deleted, then the entry leaves the trash (an item
      that came from a cloud copy: its object is left, see below). A delete
      the bucket refuses (versions kept, a locked object) is tried `delete_tries` (3)
      times, then left in the bucket, counted (`delete_failed`) and said once in the log.
    - Restored from a cloud copy (a new machine, or this one): the copy has no file of an
      archived item, but its entry. The item is listed again at once, `archived: true`,
      with its id, title, tags, programs' data and sets; an archived recording once its
      small files are back. It plays and is brought back as any archived item when this
      library's archive is set to the same location and the same folder as the one the copy
      was made of (the location's id may be another). With no archive set, a link or a
      fetch of it is refused with `bucket unreachable: the library has no bucket set`, and
      `archive_restore` with `the library has no bucket set`.
    - The object of an item that came from a copy is never deleted by this library, not when
      the item is brought back and not when it leaves the trash: the library the copy was
      made of may still run and have its item there. When that library is gone for good,
      such objects stay in the bucket; delete them there by hand. Archived again, the item
      gets an object of its own, under a new key; no archived item is ever sent over an
      object that is in the bucket already.
    - Restored as of an older day, an item may be listed as archived whose object has been
      deleted since (it was brought back, or left the trash, after that day). Bringing it back
      then fails with `its archived copy isn't in the bucket`.
    - `Library::archive_status()` (`idn.library.archive_status`; also `space()`'s
      `archive`): `{"location", "folder", "location_state",
      "archived_items", "archived_bytes", "queued", "running": {"id", "what", "done",
      "total"} | null, "waiting_s", "last_error", "delete_failed",
      "delete_waiting"}` (`location_state`: how the location does, as "Storage locations" has
      it: `ok`, `failing`, `never_used`…, or
      `not_here`: the machine doesn't have it yet, and jobs wait for it;
      `archived_bytes`: a recording's sound files counted; `last_error`: null again once
      a job goes through, and one of the bucket not answering also once the location works
      again or has another address or sign-in; `waiting_s`: how long jobs wait yet for a bucket
      that didn't answer, `null` when they don't, and as soon as the location is put right;
      `delete_failed`: deletes the bucket refused that were given up on, since the start;
      `delete_waiting`: objects of items whose own files were put back by hand, still to be
      deleted).
      Events on the changes feed:
      `archived` (`{"key", "at"}`, a recording's with `"files"`), `restored`, `archive_progress` and
      `restore_progress` (`{"done", "total"}`, every 2 s at most) and `archive_failed`
      (`{"what": "archive" | "restore", "error"}`).
    - The catalog takes `"archived"`, `"protected"` and `"pinned"` (`true` / `false`):
      only items so, or not so. Each item has `archived`, `archived_at`, `pinned` and
      `protected` (`{"by", "at"}` or none).
    - Protect: `Library::protect(id)` / `unprotect(id)` (`idn.library.protect`,
      `idn.library.unprotect`) answer the item. A protected item can't be deleted (here
      or everywhere), replaced, merged away or removed by a rule (an error starting
      `protected: kept by WHO`); archiving it is still allowed. A viewer's token can't
      protect; an administrator, or whoever protected it, unprotects it.
    - The listened-to log, off by default: `lib.set_listened(true, keep_days)` (365 by
      default; a Node's own library: `IDN_LIBRARY_LISTENED=on`,
      `IDN_LIBRARY_LISTENED_KEEP_DAYS`) writes each play link made and each fetch begun:
      who (the machine and its token's user), when, the item, how (`link` or `fetch`),
      in `.library/listened.jsonl`, kept its days (a small index in memory lets a page
      or a time range start near its first entry). `Library::listened(id, from, to,
      after, limit)` (`idn.library.listened {"id"?, "from"?, "to"?, "after"?,
      "limit"?}`, administrators only) answers `{"on", "entries": [{"seq", "at", "id",
      "user", "machine", "how"}], "next"}`: give `next` as `after` for the next page
      (`null` once there is no more).
    - A Node's Send To (`media_send`) of an archived item is refused with `archived`:
      restore it first.
  - **Playing a recording in a browser.** A finished recording plays in a web page's
    `RecordingPlayer` (`@adc-industries/idn-voice-web`): every track at once, or its mix,
    a segment at a time over HTTP, nothing fetched whole.
    - Describe it: `idn.library.recording_play {"id", "mode"?, "per_s"?}`
      (`Library::recording_play(id, mode, per_s)`; `LibraryServer::recording_play(v,
      base)` for a host) answers what the player's `load` takes, with its links:
      `{"id", "version", "name", "mode", "durationMs", "segmentMs", "segments",
      "sampleRate": 48000, "rate", "mix": {"channels": 2, "source": "mixdown" | "sum",
      "path"?, "peaksUrl"}, "tracks": [{"id", "name", "channels", "peaksUrl"}],
      "missing", "markers": [{"id", "kind", "atMs", "text"}], "urls": {"segment",
      "peaks", "description"}, "expires"}`. `mode` is `"tracks"` (the default) or
      `"mix"`; `per_s` the waveforms' density in their links (100 by default, 1 to
      1000). A track's `id` is its place in the recording (0 for the first, as `transcribe`'s `track`), not its desk channel; `rate` the
      recording's own; `missing` the tracks whose files aren't there (not played);
      `markers` the recording's markers in milliseconds from its start, `text` their
      names; `peaksUrl` is `null` for a track without a waveform file. It needs the
      library's links: an IDN Node's library always has them, a host's once it calls
      `serve_links` (else refused, as `recording_link` is).
    - The links (one 128-bit token for the description, good for 12 h as play links
      are; `expires` in Unix seconds), `GET` and `HEAD`, each answered with
      `Access-Control-Allow-Origin: *` so a page on another origin plays them:
      - `BASE/lib/TOKEN/VERSION/TRACK/INDEX.opus`: segment `INDEX` (from 0) of track
        `TRACK` (its `id`, or `mix`), `audio/ogg`. Segment `i` is `[i × segmentMs, (i +
        1) × segmentMs)` from the recording's start, the last one ending at its end;
        every track and the mix are cut at the same 48 kHz samples. Each is one Ogg Opus
        stream of its own (its own `OpusHead` and `OpusTags`; mono for a mono track,
        stereo for a stereo one and for the mix) that decodes by itself to exactly that
        stretch: it is coded from `preroll_ms` (80) before its start (silence before the
        recording's start), the header's pre-skip drops that pre-roll and the encoder's
        delay, and the last page's granule position ends it at its last sample. The
        sound is resampled to 48 kHz on the samples' own positions, so a recording at
        44.1 or 96 kHz stays sample-exact across tracks. `Cache-Control: private,
        max-age=86400, immutable` and an `ETag` (`If-None-Match` answered `304`): a
        link's answer never changes. `503` with `Retry-After: 2` while it is still
        being coded after `wait_s`; ask again.
      - `BASE/lib/TOKEN/VERSION/TRACK/peaks?per_s=N`: its waveform, `{"per_s",
        "pairs"}` (base64 of signed bytes, a low and a high a pair, `per_s` pairs a
        second, the recording's whole length), as the player's `peaks` and `setPeaks`
        take it, read from the track's `.peaks` file. The mix's is the widest of its
        tracks' (`"of": "tracks"`).
      - `BASE/lib/TOKEN/VERSION/recording.json?mode=&per_s=`: the description again.

      `VERSION` is worked out from the recording's track files (names, sizes, times),
      its mixdown and the settings that shape the sound: when any changes the next
      description names another version, and a link to the old one answers `410` (the
      recording changed: describe it again). So does a link given before the recording was
      archived, restored or moved, for a segment not made yet (its files are no longer
      where they were). A token never given is `404`, an ended one
      `403`.
    - In the page: `sound: (id, fromMs, toMs, {signal, index}) =>
      fetch(urls.segment.replace('{track}', id).replace('{index}', index), {signal})`
      (on `503`, wait and fetch again), `load({mode, durationMs, segmentMs, mix,
      tracks, markers})` from the description, and each track's `peaksUrl` fetched into
      `setPeaks`.
    - The mix: the newest mixdown of the recording's main mix in the library's
      `Exports/` (an offline desk's `render` stored in the library, a WAV of its whole
      length, not through an edit list; `"source": "mixdown"`, `path` its place),
      else every track summed at unity, mono tracks on both sides, with a soft clip
      above −1 dB (`"source": "sum"`).
    - Waveforms alone, over the site: `idn.library.recording_peaks {"id", "track": N |
      "mix", "per_s"?}` (`Library::recording_peaks(id, track, per_s)`) answers the same
      `{"per_s", "pairs"}`; at most 4,000,000 pairs an answer (fewer a second for a
      very long recording).
    - Refused: a recording still being made (`growing`: it plays once it is finished)
      and a copy of one still coming in. An archived recording plays from the library's
      bucket, its tracks read a range at a time, and isn't brought back; playing it
      counts as reading it, so it isn't archived while played. WAV tracks only.
    - Made once, kept a while: segments are coded on threads of their own below normal
      priority (`encodes` at once), once however many ask for one, and kept in
      `.library/play-cache/` (made again when missing, so a backup need not carry it)
      up to `cache_mb`, the least
      lately used going first, and none unused longer than `cache_days`. Settings:
      `lib.set_play_settings(PlaySettings {..})` (checked; `play_settings()`), a Node's
      own library from the environment: `segment_ms` (10000; 1000 to 60000;
      `IDN_LIBRARY_PLAY_SEGMENT_MS`), `preroll_ms` (80; 80 to 1000;
      `_PREROLL_MS`), `kbps_mono` (64; 16 to 256; `_KBPS_MONO`), `kbps_stereo` (96; 24
      to 510; `_KBPS_STEREO`), `cache_mb` (2000; 64 to 1,000,000; `_CACHE_MB`),
      `cache_days` (30; 1 to 365; `_CACHE_DAYS`), `encodes` (half the machine's CPUs, 2
      at least; 1 to 64; `_ENCODES`), `wait_s` (60; 5 to 600; `_WAIT_S`), `per_s` (100;
      1 to 1000; `_PER_S`). A setting refused is said in the log and the defaults kept.
    - A host serving the library's links itself (as an IDN Node does on its own port)
      hands a request for a token it didn't give to `lib.play_answer(&request)`
      (`Some(answer)` when it is a recording's).
  - **Transcripts.** A sound item's speech, a recording's mix's or one of its tracks',
    written out with each part's times, made **on request only**: no rule, scan, import
    or recording ever makes one. The library queues the job, hands it to the
    transcriber its host gave it and keeps the result beside its subject, so the next
    ask is answered at once.
    - The transcriber: `lib.set_transcriber(Some(Arc<dyn idn_library::Transcriber>))`
      (`None`: no more made; jobs waiting fail; jobs already handed to a transcriber
      run on with it, and are stopped by it). IDN's is whisper:
      `idn_captions::Transcriber`, handed over in an `Arc` as it is (its clones share one
      queue; IDN Voice takes the same), its models (`ggml-NAME.bin`) installed beforehand
      in its models folder by the host; nothing is downloaded. An IDN Node built with its
      `transcripts` feature (off by default) hands its library whisper's with the models
      in `<state>/models`; any host may give its own (`NodeCore::
      set_library_transcriber`, `host::Handle::set_library_transcriber`). Without one,
      making is refused with `transcripts are not available on this machine: …`; those
      kept are still read, searched and removed.
    - Make: `idn.library.transcribe {"id", "track"?, "language"?, "model"?, "again"?}`
      (`Library::transcribe(&v)`). `track` is for a recording: a track's number (its
      place in the recording's manifest, as the player's and peaks' `track`; a number
      or a string of its digits) or `"mix"`
      (the default: the mix as the browser player plays it, the newest whole-length
      mixdown in `Exports/`, else the tracks summed). `language`: `auto` (whichever is
      spoken) or a code of 2–3 letters (`en`, `es`, …; the settings' `language` when
      none). `model`: an installed model's name (the transcriber's default when none).
      Answers `{"id", "track"?, "transcript"}` when one is kept in that language,
      else `{"id", "track"?, "job"}`: the job queued, or the one already under way for
      that subject and language. `"again": true` makes it anew; the new one replaces
      the one kept. Several at once: `{"subjects": [{"id", "track"?}], "language"?,
      "model"?, "again"?}` (1 to `bulk_max`) answers `{"queued": [job], "kept":
      [{"id", "track"?}], "already": [job], "refused": [{"id", "track"?, "why"}],
      "full", "language", "model"}` (`full`: the queue filled; the rest not asked).
      Every answer gives the item's own `id` (one asked by an alias: the item it was
      merged into); a subject not found, the id as asked.
    - Read: `idn.library.transcript {"id", "track"?, "language"?}` answers
      `{"id", "track"?, "transcript": {"language", "model", "made_ms",
      "duration_ms", "text", "segments": [{"start_ms", "end_ms", "text"}]}}` (no
      language: the settings' one if kept, else the first kept), or `{"id", "track"?,
      "job"}` while one is made; else refused (saying why the last try failed, when it
      did).
    - Remove: `idn.library.transcript_remove {"id", "track"?, "language"?}` answers
      `{"id", "track"?, "removed": [{"track"?, "language"}], "cancelled"}`: the
      subject's transcripts in that language removed (no language: all of them) and its
      jobs that would make one cancelled, `cancelled` how many (a language: its jobs
      asked in it and those asked as `auto`; none: all its jobs). `"track": "all"`:
      every part of a recording, every job of the recording cancelled, whether any of
      its parts has a transcript kept or not. `"language": "auto"` removes nothing: it
      cancels the jobs asked as `auto` only.
    - Jobs: `idn.library.transcript_jobs {}` answers `{"available", "jobs", "waiting",
      "settings", "models": [{"name", "english_only"}]}`; a job is `{"job", "id",
      "track"?, "language", "model", "state" (queued, running, done, failed,
      cancelled), "progress" (0 to 1), "text" (its end so far), "error", "by",
      "queued_ms", "started_ms", "ended_ms"}`: those not ended in the order asked, then
      the 200 that ended last, the last first; jobs are not kept across a restart (the transcripts are). `idn.library.transcript_cancel
      {"job"}` answers `{"job"}`.
    - Search: `idn.library.transcript_search {"text", "whole_word"?, "language"?,
      "id"?, "in"? ("items" | "recordings"), "limit"? (50; 1 to 500), "from"?}` (text 1
      to 200 characters, any case) answers `{"hits": [{"id", "track"?, "path", "title",
      "language", "model", "duration_ms", "segments": [{"start_ms", "end_ms",
      "text"}]}], "next"}`: for each subject and language, the segments that have the
      text (a phrase running from one segment into the next: both), by path; give
      `next` as `from` for the next page (`null`: none).
    - Making, removing and cancelling need a token that may change the library (not a
      read-only one); reading and searching, one that may read it.
    - The sound: a sound item's WAV (16-, 24- or 32-bit integer or 32-bit float, any
      rate) or Ogg Opus file (one or two channels, read a piece at a time: no size
      limit), mono; an archived one's read from the bucket by ranged reads when its turn
      comes. A recording's mix and tracks at 48 kHz,
      read 10 s at a time. Refused, saying why: video, other sound formats (MP3, FLAC,
      AAC, Ogg Vorbis, …: convert them first), other kinds, a recording still being
      made (`growing`) or fetched, a track it hasn't.
    - Kept: a sound item's in `.library/transcripts/ID.LANG.json`, a recording's in its
      own folder, `Transcripts/mix.LANG.json` and `Transcripts/track-K.LANG.json`: they
      move, go into the trash, come back and are backed up with their subject. An
      item's go once it leaves the trash for good; one whose bytes change (replaced, or
      another file put in its place) keeps none (those of its old sound are no longer
      given and are removed at the next tidy, when the library opens and hourly). A
      recording's mix's and tracks' are of their sound as it was: the mix's of its
      mixdown file (its path, size and time) or of the tracks summed (each track's files,
      sizes and times), a track's of its files. Once that changes (a newer whole-length
      mixdown lands in `Exports/`, the mixdown goes and the tracks are summed, a track's
      file changes) it is no longer given nor listed, and the next tidy removes it (one
      of a recording being made or fetched is given and kept as it is; one of a track
      whose files aren't there now is not given but kept). A recording's transcripts
      are read from its folder whenever its `Transcripts/` folder isn't as it was when
      they were last read (the recording new in the library, back from the trash, moved,
      or its folder copied in with them), so they are listed and given at once.
    - The catalog: each item's `transcripts`, the languages it has one in (a
      recording's: its mix's); a recording's facts (in the catalog and
      `idn.library.recording`) have `transcripts` (its mix's) and each track's
      `tracks[K].transcripts`.
    - The changes feed: `transcript` events `{"id", "job", "track"?, "language",
      "model", "state", "progress", "error", "by"}` as a job is queued, starts, goes
      on (at most every 2 s) and ends; a transcript made or removed is the item's
      `changed` with `"what": "transcripts"`.
    - Settings, for a host: `lib.set_transcript_settings(TranscriptSettings {..})`
      (checked; `transcript_settings()`): `queue` (jobs waiting or under way, 256; 1 to
      10,000), `jobs_at_once` (with the transcriber, 1; 1 to 8), `bulk_max` (100; 1 to
      1,000), `language` (`en`), `model` (none: the transcriber's default).
- `join_own_site(dir, name, role)`: a service on the Site Manager's own machine (such as a host's library)
  joins the site as a member, approved at once, and gets its `Enrollment` (for
  `channel/1`). Its identity and certificate live in `dir`. After a site restore (or a
  new site) its old membership is set aside in `dir/old-site-ID/` and it joins the site
  it is now, with the same identity: call it at every start.
- `api_keys()`: the named keys as `ApiKeyInfo { id, name, engine, machine, scope,
  created, by, expires, revoked, revoked_at, last_used, last_machine }`.
  `SiteCommand::ApiKey { name, aud, scope, days }`: `days` 1–3650, for a shorter life
  (none: 10 years). At most 500 keys are active.
- `SiteCommand::Approve { id, name }`: `name` is the machine's name
  in the site instead of the one it asked with. Its certificate is issued under it, so
  `authority().devices()`, `device_health()` (until its Node reports another) and the
  site's directory show it, and the machine reads it with `Enrollment::name_in_site()`.
  A machine with an IDN Node gets it as its Node's name too. (Library: `Authority::
  approve_as(id, name)`.) A program enrolled by itself gets it too, not only a Node.
- Leaving: a machine's IDN Node leaving the site tells the site first. The machine is no
  longer listed (`SiteEvent::DeviceLeft`) and may join again. A program with its own
  enrolment calls `Enrollment::tell_leaving()` before forgetting its membership.
- Removing: `POST revoke {fingerprint}` (the link API's `POST /api/machines/{fp}/revoke`)
  takes the machine out of the site and keeps it out: no join code, token, passphrase or
  approval lets it in again until `POST clear {fingerprint}` (admin; `Authority::
  clear_denied`), which lets it ask to join; it doesn't join it.
- `device_health()`: each machine of the site (not removed), however it is connected
  (the LAN trust connection, the link, or both: once), as `DeviceHealth {
  fingerprint, name, kind, online, connections, last_seen, version, node_started, machine,
  restarting, services, updating, update_managed_by, health, attention, relay }`.
  `online`: connected one way or the other; `connections`: `["trust"]`, `["link"]`,
  both, or none. `health`: its `health/` values (the Node's health module,
  idn-node.md §N.47.1), from the link and from its Node's report alike, by name,
  `{value, time_ms, quality}`. `update_managed_by`: the
  application carrying its IDN Node, whose releases it takes (below, "Releases of the
  carrying application"). `relay`: a pairing relay. `machine`:
  `DeviceMachine { cpu, cpus, gpus, os, os_version, kernel, boot_time, memory_total,
  memory_free }` as its Node last reported (CPU model and logical CPUs, GPU adapter
  names, system name and version, kernel release or Windows build, the machine's start
  in Unix seconds, memory in bytes; what its system doesn't say is empty or `None`;
  `memory_free` isn't given on macOS). `None` when no Node has reported or the Node is
  older. `node_started`: when its Node started (Unix seconds); with `boot_time` it says
  whether the machine or only the Node restarted. `services`: `DeviceService { id, name, state }`, as
  its Node last reported: `id` is what `SiteCommand::Restart { fingerprint, service }`
  takes, `name` its name for people, `state` `running`, `starting`, `restarting`,
  `failed`, `off`, `unset`, `unsupported` or `no_session` (empty: no Node has reported).
  `last_seen` (Unix seconds) and `version` (its Node's build) are as its Node last
  reported, kept after it goes offline (none for an app enrolled by itself, or a machine
  not heard from since this start); `restarting`: its services stopped and starting
  again; `updating`: an update's state while one runs; `attention`: its problems
  (`DeviceProblem { problem, level, text, fields }`: `offline`, `service_failed`,
  `version_mismatch`, `clock_unlocked`, … as the state's `attention`).

HTTP (HTTPS 29202): `GET site_ca` (the site CA certificate, PEM, no login: what clients
pin for the machines' network ports); `POST login` / `logout`; `GET status` (machines, pending joins, audio
routes, options, templates, presets, streams, updates, MQTT, the log), `levels`,
`machines`, `network-devices`, `network-devices/settings?device`, `users`, `reports`, `report?fingerprint&name`, `logfile?…`, `audit?n`,
`schema`, `events`; changes: `GET /api/v1/schema` (`SiteCommand`), plus `backup`
(answers the file), `restore` (`{passphrase, data}` base64), `release/piece?offset` (raw)
and `release/done`. Roles: viewer (reads), operator (routes, latency, network devices,
presets, logs, join codes), admin (everything else).

Joining (extensions §E.10.10, idn-node.md §N.11.8):
- **Join mode:** the site option `join.mode`, one of `approval`, `code_or_approval` (new
  sites) or `code_and_approval`. Set it with `POST option {"scope": "site", "key":
  "join.mode", "value": …}` (admin). Read it as `status.site.join_mode`; an unset option
  reads `approval`.
- **Join code:** `POST join_code {}` (admin, as approving is: in `code_or_approval` a code lets a machine in; `SiteCommand::JoinCode {cancel: None}`)
  answers `{ok, id, code: "482913", shown: "482 913", expires}`, with `expires` in Unix
  seconds.
  - Show `shown` once. The code is single use, lasts 10 minutes and burns after 5 wrong
    tries. At most 4 wait; a fifth burns the oldest.
  - `POST join_code {"cancel": id}` takes one back.
  - `status.site.join_codes` lists `[{id, expires, tries_left, issuer}]`, never the
    digits.
  - A pending join from a machine that typed a code (`code_and_approval`) has `by_code:
    true` and an empty `code`.
  - A code alone doesn't let a machine back in that was removed from the site or denied
    before: its join is refused (`code_revoked`) until an administrator clears it with
    `POST clear {"fingerprint"}`. Then it joins as any other.
  - The audit has the issue (the request), and the site's own `join_code/use`,
    `join_code/wrong` and `join_code/burn`.
- **Library:** `Authority::join_mode`, `set_join_mode`, `issue_join_code`, `join_codes`,
  `cancel_join_code`, and the events `CodeUsed`, `CodeWrong` and `CodeBurned`.

What a UI needs worked out, served (the page's logic once):

- `status.me.capabilities`: the change paths (under `/api/v1/`) this user's role may use;
  `me.capabilities_limited`: those it may use in part (an operator: `routing_preset` save
  and recall, `apply` with `routers.route` only). `reports`: each crash has `app`.
- `GET matrix` (also a push-channel topic, `matrix`): `{read_only, read_only_on,
  transmitters, receivers, devices}`, IDN's and the network's devices in one table.
  Transmitters: `id` (= `name`), `kind` `idn` (`known` false: a guess or a route's unlisted
  one) | `network` (`DEVICE (network audio)`, `device`, `devname`, `own`) | `unmatched`
  (read only, `unread`: subscriptions to channels no list has). Receivers: `id`
  `idn/FINGERPRINT/NAME` or `net/DEVICE` (`net`, `readonly` for plain routes); routes
  `{ch, tx, tx_ch, state, words}` (`through`: a pool's source), pool routes drawn in the
  device's / IDN transmitter's column. `devices`: `{name, instance, own, read_only,
  renamable, outputs_renamable, read_by, …}`.
  - How each route's sound arrives (idn-routing.md §A.16): `via` (`machine`: this
    machine's shared-memory ring; `network`), `cast` (`multicast`/`unicast`),
    `transport`; null before sound comes.
  - Whether a playing route's lane is locked to its source: `lock` `{state, detail,
    why_stopped}`, as the desk's (§4), when the receiving program says (every IDN
    receiver does: the desk, the switcher, `idn-audio receive` and its virtual
    microphone, OBS's IDN Routed Audio, the ASIO driver, the network audio bridge and
    the DAW Return plugin); null otherwise (no lane playing it yet; the switcher's
    while nothing takes its routed sound). The Node's `status` carries it in
    `audio.receivers[].routes` too. It moves all the time, so it alone never moves the
    status's version: it is fresh with the next change, at the latest every 10 s (the
    Site Manager's copy with the machine's 30 s report).
  - What a playing route's lane costs: `cost`, the desk's lanes' figures (§4:
    `push_us_per_s`, `pull_us_per_s`, `pct`, the totals), beside `lock` and said and
    refreshed the same way (routes from one transmitter share its lane, so they say
    the same); null otherwise.
  - Receivers: `rx_kind` (`program`, `sound_card`, `asio_driver`, `network_device`,
    `desk`, `switcher`, `other` when the program didn't say).
  - Transmitters: `origin` `{kind, device, channels}` (the card and its inputs behind
    `idn-audio send`; a pool's source: `network_device`, `DEVICE/CHANNEL` per channel;
    null when not said), and `received_by`: `[{machine, fingerprint, program, receiver,
    receiver_id, kind, via, channels: [{ch, tx_ch, state, via, through}]}]` — who
    receives it.
- `GET audio_receivers`: `{transmitters: [{id, name, machine, kind, channels, labels,
  origin, received_by}]}`, the matrix's "who receives me" by itself.
- `GET voice` (idn-site-manager.md §SM.12; the link API's `GET /api/voice` for Bearer
  callers; both also for a valid `app:voice` token): where phones find Voice, `{enabled:
  true, urls: [base addresses], https: "https://HOST:29203", cert_sha256, link: {port,
  addrs, cert_sha256}, features: {voice, messaging, data}, latency: "standard"|"low"|"datagram",
  talkback: [channel names]}`
  (`features` what is on for the site; `urls` the address the request came by first when it is HTTPS or loopback, then the
  configured public ones;
  `HOST` as the request reached the Site Manager, a DNS name or a dialable IP address,
  else the machine's name; `https` and `link` only where served), `{enabled: false}`
  while Voice isn't running. In-process, without the LAN API too:
  `host::Handle::voice_info()` (the same answer for the machine's name; `None` while
  Voice isn't running). A phone signs in to Voice with a token from `POST token
  {"aud": {"engine": "app:voice"}, "scope": "read"}` (any role; `"control"` for
  operators and administrators, keeping their own role; on the link API `POST
  /api/token` with a site user's `app:site-manager` access token; the session is that
  site user with their role now, at most the token's scope's: `read` a viewer, `control`
  their own role; a name that is no site user a viewer or operator).
- `GET machines` (= `status.machines`, and the link API's `GET /api/machines`): every
  machine of the site once, however it is connected: `{fingerprint, name, enrolled_as,
  kind, admin, revoked, online, connections, version, compat, node, link, health,
  node_values, down_waiting, attention}`. `name`: the machine's one name in every list and
  event: the name it joined by, until one is set on purpose (on the machine or here); a
  token used later, and the computer's name a Node without a name of its own offers, don't
  change it. (Such a Node says so on the wire to the Site Manager: the attribute
  `name_default` of its report, and of the link's hello. No API answer has a field of that
  name. A program on the machine sees it in the Node's settings, the local API's `GET
  /settings` or `Handle::settings()`: they have `name` only when one was set, there or by the
  site.) `enrolled_as`: the label it was enrolled
  under (a token's name). `connections`: `trust` (the LAN trust connection), `link`;
  `node`: its Node's last report (null without one); `link`: its record on the link
  (`topic`, `tags`, `version`, `carrier`, `enrolled_ms`, `last_seen_ms`, `left`, `online`
  with its transport, `rtt_ms` and `bandwidth` (see "Link bandwidth" below); null without
  one); `compat`: its version against this Site Manager
  (null without a link record); `health` / `node_values`: its `health/` and `node/…`
  values by name, `{value, time_ms, quality}`; `down_waiting`: the `to/` items kept for
  it until its link is back (0 without a link); `attention`: its problems, as below.
- `status.attention`: machines needing attention, `[{fingerprint, machine, problems}]`
  (`offline`, `service_failed`, `update_failed`, `update_rolled_back`,
  `version_mismatch`, `clock_unlocked`, `site_link_slow`, and the Node's own problems);
  `status.versions`
  `{site_manager, build, mismatched: [{fingerprint, machine, version, build}]}`;
  `status.rollout` `{version, state, sent, ok, failed, waiting}` (null with no rollout).
- `POST route_cell {receiver_id, ch, tx_id, tx_ch, on?}` (operator; `on`: wanted state,
  none toggles): device↔device a subscription (`network-devices/do`), device output →
  IDN receiver or IDN transmitter → device input through the pool
  (`network-devices/pool`; cleared: the IDN route / the subscription), IDN↔IDN a `route`.
  Answer `{did: path, body}` or `{did: "nothing", why}`. Not clickable: unmatched columns,
  a machine's own device's outputs to IDN, network cells on a read-only site.
- `GET settings_schema`: `{groups: [{id, title, hint, fields: [{key, type
  (check|text|lines|select|number|password), label, placeholder, options, other, min,
  max, machine_own}]}], machine_own, copy_default}`; `GET machine_settings?fingerprint` →
  the machine's values, `{key: text}` (never the PIN; a machine on the link alone is
  read over the link, a 5 s wait: 404 when it is offline, 502 when it answers with an
  error; `copy_settings` reads its source the same way). `other: true` (only on a select
  that has it, today `captions.gpu`): values outside `options` are valid (a GPU's number
  or name); a UI shows such a value as an extra choice and keeps it, never clearing it or
  replacing it with the first option.
- `POST copy_settings {from, to, groups?, pin?}` and `apply_template {name, to}` (admin):
  a machine's own keys (`clock_protocol`, `netaudio.device`, `netaudio.interface`,
  `audio_rate`, `sitelink.mode`, `data.library`, `capture.screens`, `captions.gpu`) never copied nor kept in a template. A copy never carries the source
  machine's PIN (`pin`, with the panel group, sets theirs); `apply_template` sends the
  template's saved PIN (`panel_pin`, a hash), if it has one. `template` keeps the saved
  PIN when a save of the Simple mode group gives none. In `apply`, `template` and `node`, a PIN of `none` (any case) is no
  PIN and an empty one is unchanged (left out). A `from` the site doesn't know answers
  `not_found`; one that isn't reporting, `machine_offline`.
- `POST node {fingerprint, …}`: its yes/no fields (`require`, `site_lock`, `clock`,
  `pin_off`, `pin_site_only`, `lan_off`) take a boolean or `"true"`/`"on"`/`"false"`/
  `"off"`; `audio_rate` is 44100, 48000 or 96000 (empty: the site's); a key that is no
  setting of `node` is refused, and so is a value the machine refuses (on the link too).
  `user {action: "set", name, role?, password?}`: no `role` keeps the user's
  (a new user: viewer). `mqtt {on?, listen?}`: either left out stays as it is.

**Added 2026-11-18.** `POST api_key {name, aud: {engine, machine?}, scope}` (admin) →
`{id, key}` (the key shown once; lives up to 10 years), `POST api_key_revoke {id}`, `POST
api_key_rename {id, name}` (admin: the name the list shows, 1 to 60 characters, trimmed;
refused for a key not listed, revoked or ended; the key goes on working), `GET
api_keys` (the link's own key, `IDN_API_KEY` or `api.key`, listed first when there is
one: `{id: "link", name: "IDN_API_KEY", kind: "link", scope: "admin", revocable: false}`;
its callers are audited as `key:link`). `POST restart {fingerprint, service}` (admin), `POST identify {fingerprint,
seconds}` (operator), `approve {id, name}` (`name`: the machine's name in the site, its
certificate's: see `SiteCommand::Approve` below). Releases list `product` and `track`; a machine's
track is the device option `update.track` (`stable`/`beta`). Machines: `node.uptime_s`,
`node.cpu_percent`, `node.last_seen_s`; `pending[].asked_at`.

**What waits for a person's answer** is one list, `GET /api/v1/waiting` (administrators; on
the link API `GET /api/waiting`), the longest waiting first. Each entry has `kind`, `id`,
`name`, `fingerprint` and `asked_at` (Unix seconds):
- `lan`: a machine that asked to join on the LAN, with `device`, `code`, `address` and
  `by_code`. `id` is a number, for `POST approve` and `POST deny`.
- `token`: a machine that asked with a waiting enrolment token, with the token's `tags`.
  `id` is the token's, a text: `POST approve` and `POST deny` take it too, as the link API's
  `POST /api/tokens/{id}/admit` and `…/refuse` do.
- `program`: a program that asked for a key through a machine, with `via` (that machine's
  name; `fingerprint` is its) and `code_ok`. The hosting program answers it
  (`Handle::approve_key_request`, `deny_key_request`).

A machine whose enrolment token was withdrawn is told `code_revoked` until the token would
have run out, then `not_found`, as for a token that never was.

**Releases of the carrying application** (idn-site-manager.md §SM.9, idn-node.md §N.12).
IDN makes no releases of its own: the Site Manager delivers the signed releases of the
application that carries IDN on each machine, and that application installs them.
- A machine's carrier: the program hosting its Node (`host::Config::product`, installing
  with `host::on_host_release`), or the application whose installer registered itself
  (`idn-node update carrier PRODUCT --key HEX --run "COMMAND {package}"
  --installed-version V`, as root / an administrator, written to the Node's state). The machine
  reports `<update managed_by="PRODUCT" managed_by_source="host|carrier"/>`:
  `status.machines[].node.update.managed_by` (and `managed_by_source`),
  `DeviceHealth::update_managed_by`. No carrier: no `managed_by`, and every offer is
  refused.
- A release (`idn-release make --product PRODUCT`) is taken only if it is signed by its
  product's carrier key: IDN has no release key of its own. The carriers' keys are
  `IDN_RELEASE_KEYS=PRODUCT:HEX,…`, or `PRODUCT HEX` lines in `carrier-keys.txt` in the
  Site Manager's folder. Releases are kept by product and version.
- `POST update {product, version, to, when, staged}` and `POST release/delete {product,
  version}` name the release by both. `to` is `"all"`, `"machine:<fingerprint>"`,
  `"tag:<key>=<value>"` or a list of fingerprints; `when` `now` (the default) or `restart`.
  `staged` is `true` unless set: one machine first, the others once its install is done;
  `false`: all at once. `POST update/stop` stops a staged one (409, `conflict`, when none is
  under way). The link API's `POST /api/updates` and `POST /api/updates/stop` are the same.
  Any other field is refused by its name (`bad_request`), and another update while one is
  under way as `busy` (the statuses: "Refusal codes", §2).
  `POST update` sends it only to the machines its product carries: the others each in
  `job.sent` with `ok: false` and why (`carried by other-app, not example-player: its
  releases only`, `no carrier registered: …`; every machine chosen refused: a 400 with the
  reasons). The machine checks it again (the signature by its carrier's key, the
  product), fetches its package, and hands it to its carrier.
- `POST rollback`: the machine hands its carrier the package of the release it installed
  before (kept); none kept: refused with why.

**Added 2026-11-26: a machine's apps and services in the status** (idn-node.md §N.11.3).
`status.machines[].node.settings.apps` (`switcher`, `mixer`, `display`, `display_boot`:
"true"/"false"), and `services_list[]` has `auto` (starts by itself) and `runs`
(`session`, or `node`: from boot by the Node) beside `id`, `kind`, `title`, `on`. A
display box's mode: the `display` service's `runs` and `on`. The settings form's
"Switcher, mixer and screens" has `apps.display` and `apps.display_boot`; a headless box
needs both on (`display_boot` only says where it runs, Linux only). Values through Apply:
"on"/"off", "true"/"false" or JSON booleans.

**Added 2026-11-26: network audio device settings** (roadmap R.32 stage 2,
idn-aoip-controller.md K.14). Another maker's device's settings, changed through the Node
of a machine that reads it. **Each command is offered only once it has been checked on
real equipment in the lab**; until then the Node answers "WHAT: not checked on real
equipment yet (lab N)". A Node started with the lab switch `IDN_NETAUDIO_UNCHECKED=1`
offers them all (lab runs only).
- **What is offered:** `GET network-devices` has per machine `commands` (the ops its Node
  offers now; none on a read-only site) and `unchecked`, and per device `commands` (none
  for a machine's own IDN device).
- **Read first:** `GET network-devices/settings?device=NAME&machine=FINGERPRINT` (any
  logged-in user; `machine` optional) → `{name, machine, commands, unchecked, read_only,
  rate, rates, rate_fixed, encoding, encodings, encoding_fixed, aes67, aes67_now,
  aes67_reboot_needed, clock_source (internal|word_clock|aes|…), preferred_leader,
  leader_fixed, clock_fixed, word_clock_state (unknown|none|invalid|valid|missing),
  latency_ms, latency_choices_ms, can_identify, can_rate, can_encoding, can_aes67,
  word_clock_read_only, heard}`. A key the device didn't say is left out; offer a rate,
  encoding or latency only from its lists. About 3–5 s; the same device's read again
  within 5 s is the one kept (a change to it drops it).
- **Change:** `POST network-devices/do {op, device, value?, confirm?, machine?}`
  (operator; audited) → `{ok: true, did}`, `did` saying what the device reads back
  ("Stage-Box sample rate 96000 Hz (it says so)"), or, when it doesn't confirm it in time,
  "Stage-Box sample rate 96000 Hz: sent; the device doesn't confirm it yet (…)"; a 400
  with the reason when refused or contradicted. Stage 1's ops (subscribe, unsubscribe,
  renames) answer `{ok, did}` too.
  `op` and `value`: `set_latency` (ms, one of `latency_choices_ms`), `set_rate` (Hz, one
  of `rates`), `set_encoding` (one of `encodings`), `set_aes67`, `set_preferred_leader`,
  `set_word_clock` (`true`/`false`), `identify`, `reboot`, `factory_reset`,
  `clear_config` (`all` or `keep_ip`). A rate or encoding change can take up to 20 s.
  `set_word_clock true` is refused when the device says its word clock input is "none"
  or "missing"; with any other state but "valid" it needs `confirm` (the device's name),
  and the refusal says the state. A machine makes two settings changes or reads at once;
  a third is answered busy (stage 1's changes have their own four).
- **Reboot, factory reset and clear configuration** need `confirm`: the device's current
  name, exactly as the list has it (have the person type it). One device a request.
- Read only (`netaudio.read_only` on any machine) refuses every change; reading still
  works. The device list shows the new value within a few seconds (the Node has it read
  again).

### Storage locations

A storage location is a place files are kept in (a folder, an S3 store, an SMB share, a
Google Drive, any rclone remote), set up once under a name, with its sign-in. A site has one
list, kept by its Site Manager; a machine in no site has its own. What keeps files names a
location by its id and a folder in it, and holds no sign-in or limit of its own:

| What | Its settings | Named in `used_by` |
|---|---|---|
| The cloud backup | `cloud_backup {location, folder}` (default folder `IDN`) | `cloud copy` |
| The scheduled site backups | `backup_schedule {location, folder}` (no location: they stay on the machine) | `site backup` |
| A media library's archive tier | `ArchiveSettings {location, folder}`, a Node's `IDN_LIBRARY_ARCHIVE_LOCATION` and `_FOLDER` (default `idn-library`) | `media library archive (NAME)` |
| Voice's recordings | `voice_recordings {store: "location", location, folder}`, `IDN_VOICE_REC_LOCATION` and `_FOLDER` (default `voice`) | `voice recordings` |

Several may use one location: they share its limit on each machine, and its outage is told
once, not once by each. A change of a location (its address, sign-in or limit) is followed by
all of them with no restart. A location that is used isn't removed, nor taken elsewhere, unless
the call says so (`force`, `moved`, below).

A location is `{"id", "name", "remote", "scope", "machine"?, "limit"}`:

- `id`: made when it is added, the same for good, whatever the location is renamed to.
- `name`: at most 80 characters, no two alike.
- `remote`: what it is and how it is signed in to, by its `kind`:
  - `{"kind": "folder", "path", "mount", "create"}`. For one on a share or a disk that can be
    gone, give its mount point as `mount`: it is then used only while that is mounted. Without
    a `mount`, the first file put in the folder leaves a small file `.idn-place` at its top; from
    then on, a folder that is empty without it, or that is on another device without it, is taken
    for the mount point left behind: state `not_mounted`, nothing written. For a new, empty disk
    in its place, put an empty file of that name there.
  - `{"kind": "s3", "endpoint", "region", "access_key", "secret_key", "bucket", "path",
    "path_style"?, "ca"?}`. Without `path_style` the bucket goes in the path for an address
    of your own and in the host name for Amazon's; `ca` is a PEM file on the machine that
    uses the store, for one with a certificate of its own.
  - `{"kind": "smb", "host", "port"?, "user", "pass", "domain"?, "share", "path"}`
  - `{"kind": "drive", "token" or "service_account", "folder", "shared_drive"}`: signed in
    to as a person (`storage.drive_start`; scope `drive.file`: only what IDN made), or as a
    Google service account with the text of its JSON key file (scope `drive`: what is shared
    with it; having no room of its own, it writes in a shared drive, `shared_drive` its ID);
    one of the two
  - `{"kind": "rclone", "fs"}`: any other rclone remote with its options, as rclone writes one
    (`:sftp,host=…,user=…,pass=…:folder`; `pass` as `rclone obscure` prints it). Refused: a
    folder of the machine (`/srv/x`, `:local:`; use `folder`), the kinds `alias`, `union`,
    `combine`, `archive` and `cache`, an option that starts a program (`ssh`, any that ends in
    `command`), names a file of settings or the kind (`shared_credentials_file`,
    `config_file`, `type`) or is one of rclone's own (`global.…`, `override.…`). The `remote`
    of a `crypt` and its like is checked the same way
- `scope`: `site` (any machine may use it) or `machine` (one does: `machine` is its
  fingerprint, `site-manager`, or `this-machine` on one in no site). A folder is always one
  machine's. Left out: a folder is the machine's that is asked, another kind the site's.
- `limit`: the most one machine's transfers take to and from it, all of them together,
  whichever programs make them (`5M`, `1M:off` for up and down, empty for none). Transfers to
  other locations take nothing from it. A change reaches transfers under way.

**A sign-in is write-only.** It is kept sealed with the machine's key and shown nowhere: the
list has `has_sign_in` in its place. A change that leaves it out keeps it for the same user on
the same server:

- **Another server** needs it given again in the same change: a new SMB `host` or `port`, or S3
  `endpoint` (or `provider`, with no `endpoint`), needs the `pass`, or the `access_key` and
  `secret_key`. Another share, bucket or folder does not.
- **Another user** needs their own: a new SMB `user` its `pass`, a new S3 `access_key` its
  `secret_key`, a new Drive `client_id` its `client_secret`; else the change is refused. A
  change to the SMB user `guest`, or to no `client_id`, drops the one kept. For a named user
  with no password, give `pass` as `""`. (An SMB `domain` alone is no other user.)

**What a change's `remote` leaves out stays; `null` takes it away**, as if it had never been
set (for the same `kind`; another `kind` is given whole):

| `kind` | `null` clears |
|---|---|
| `folder` | `mount`, `create` (to `false`) |
| `s3` | `endpoint`, `region`, `path`, `path_style`, `ca`, `provider` |
| `smb` | `port` (to 445), `domain`, `path` |
| `drive` | `folder` (to `IDN`), `shared_drive`, `client_id` (its `client_secret` too) |

`null` for a setting that is needed (`path` of a folder, `host`, `user`, `share`, `bucket`, `fs`)
is refused. For a secret (`pass`, `access_key`, `secret_key`, `token`, `service_account`,
`client_secret`) it is the same as leaving it out; `"pass": ""` takes a password away. A folder's
`mount` left out stays while the folder is inside it: with a `path` elsewhere it is cleared.

The Site Manager's commands (`POST /api/v1/COMMAND`; the list for viewers, `storage.live` for
operators, the others for admins):

| Command | Body | Answer |
|---|---|---|
| `storage.locations` | | the list, as below; the status's `storage` is the same |
| `storage.location_add` | name, remote, scope?, machine?, limit?, id? | `{ok, id, location}`; `id` only for one entered again under the id the settings still name (after a restore without a recovery file); refused when one has it |
| `storage.drive_start` | client_id?, client_secret? | `{ok, url}`: Google's consent page, to open in a browser on any machine |
| `storage.drive_finish` | url (the address the browser ends on, pasted back), and name, folder? (`IDN`), shared_drive?, limit?, or id (with moved? as below) | `{ok, id, location}`: a new location, or the Drive `id` signed in to again; with the `client_id` and `client_secret` the sign-in was started with, if any |
| `storage.location_change` | id, and the fields to change; in `remote` only the settings to change, `null` to clear one (above; another `kind`: all of them); force?, moved? | `{ok, location}`; refused while it is in use as below |
| `storage.location_remove` | id, force? | `{ok}`; refused while a feature uses it, the error says which and where. Nothing in the place itself is touched |
| `storage.location_test` | id, machine? | `{ok, machine, health}`, once done (a minute or so at most): a small hidden file written, read back and removed. One of the site's is tested on a machine only where something uses it: no other is sent its sign-in. An S3 store must list with `ListObjectsV2`; one that doesn't is refused here |
| `storage.recovery_export` | passphrase | `{ok, name, data}`: the recovery file, base64 |
| `storage.live` | mode, limit?, lift_after_s?, machine? | `{ok, live}` |

**A location in use.** The Site Manager keeps what each machine last said it uses, over a
restart too, so a machine that is away counts:

- `storage.location_remove` is refused while a feature uses the location, here or on a machine,
  and while a machine of the site it is for has never said what it uses (`NAME: not known`; it is
  asked as soon as it is connected). `"force": true` removes it whatever the machines use.
- `storage.location_change` with another `scope` or `machine` is refused when a machine that uses
  the location would lose it. `"force": true` changes it all the same.
- What the Site Manager's own features use (the cloud backup, the site backups, Voice's
  recordings) is refused in both with `force` too: give them another location first. (Over
  `/api/storage` of an embedded Site Manager, whose locations only its own features use, `force`
  is for those: below.)
- `storage.location_change` with a `remote` that is another place (a folder's `path`; a share's
  host, port, share or path; a store's address, bucket or path; a Drive's folder or shared drive;
  an rclone remote's name, options or path) is refused while anything uses the location.
  `"moved": true` says that the files were moved there, or that the old ones may be left behind:
  nothing is copied. A change of the sign-in alone (user, password, keys, token) is always taken.

These are admins' calls, and the audit has them with `force` and `moved`.

The list is `{"locations": [the location, "state", "used_by", "machines": {MACHINE: health}],
"worst", "live": {"site", "machines", "now"}, "signing_in": a Google sign-in is
under way, "machine_errors": {MACHINE: error}}`. A health is
one machine's: `{"state", "since", "last_ok", "next_retry", "error", "code", "space": {"used"?,
"free"?, "total"?} | null, "used_by": [name]}`. `last_ok` is the last test or use that worked.
`next_retry` is when a feature that failed there tries again (Unix seconds); `null` when none
waits to, and never a time that has passed: a try runs now, or the next one is only made when it is due anyway (the cloud backup's
next hours) or asked for. The cloud backup and the sending of scheduled site backups say it, each
only its own: the end of one's wait leaves the other's time. The site backups' is `null` while
transfers are paused, and is said again after a restart. It is only in a machine's health, as each
machine tries by itself: the location has no `next_retry` of its own beside its `state`. A
machine tells the health of its cloud copy's location within about 2 seconds of a try's beginning
and end; the rest of its healths are asked for every 30 seconds (every 5 minutes on a site whose
locations are all single machines').
`space` is in bytes; what a place can't tell is left out, never 0 (an S3 store tells nothing).

`state`, from bad to good; `worst` is the worst of all locations, for one sign:

| State | Means | `code` |
|---|---|---|
| `refused` | the sign-in or the access was refused, or the sign-in can't be opened on this machine and is to be entered again | `refused`, `sign_in_unreadable` |
| `not_there` | the folder, share or bucket isn't there | `not_there` |
| `not_mounted` | the share its folder is on isn't mounted | `not_mounted` |
| `failing` | it can't be reached, or something else went wrong | `not_reached`, `bad_path`, `not_installed` and `not_started` (rclone), `other` |
| `never_used` | neither tested nor used yet, or not since a failing one got another sign-in or address | |
| `no_location` | no location has the id a feature names: it waits until one is added under that id. Only in what a feature says of its location (the health's `voice_recordings.state`), never in the list; no failure, and no event | |
| `ok` | the last test or use worked | |

A change of a location's `remote` (its sign-in or its address) drops a failure at once, in the
list and on each machine as it takes the change: `never_used` until the next use or test says
how it does (`storage.location_test` asks now). A new name, limit or scope drops none. The
outage's end, `storage_location_failed` with `over: true`, is told when a use or a test works, not at the
change; one that still fails is the same outage, and not told of again.

**While the site is live**, `storage.live` with `mode` `pause` holds transfers where they are
(what a file has done is kept; a trickle keeps its connection), `slow` with `limit` keeps each
location to that at most, `resume` ends either. It is for the whole site, or for one
`machine`, whose own order wins there; an order for the site replaces the machines' own.
Transfers under way follow: a machine hears of it within seconds, and a held one goes on within
about 10 seconds of the end. It holds for whatever uses a location. An order lifts by itself
after `lift_after_s` (60 to 604800; 6 hours when left out), so a host that ends without a
`resume` doesn't leave copies paused for ever. Until then it holds over a restart of the Site Manager,
and in a container made again from its state folder. `live.now` is what holds on each machine:
`{mode, limit?, since, lifts_at}`.

**The recovery file** holds every location with its sign-in, encrypted with a passphrase of
at least 8 characters. Keep it away from the machine: with it a new machine reaches the
backups. Without the passphrase nobody opens it. Give it the passphrase the site's own backups
are made with: `restore/take_place` then asks for one passphrase only.

**Machines** are sent the locations they use, with the sign-ins, over the link, and seal them
with their own key: those that are their own, and of the site's only the cloud backup's, on a
machine that has something to copy, and those a feature on the machine names (its library's
archive tier). A machine that uses none of the site's is sent none of their sign-ins. **Which ones
its features name is the machine's own word: any machine of the site can obtain the sign-in of
any location of the site's by naming its id.** A location that only one machine may use should
have the scope `machine`. The Site Manager asks each machine what its features name every 30 seconds, so a location named now
comes within about 40 seconds, and one no longer used is gone from the machine, its sign-in
with it, as soon. Until it comes, what waits for it says so and begins by itself. They all go
when the machine leaves the site or is revoked. A machine's own locations stay all the while: one
of the site's with the id of one of them isn't taken there, and the machine's answer names it in
`clashes`.

An embedded Site Manager with no LAN API has its locations on its link server,
`/api/storage` (docs/HOSTING.md). `DELETE /api/storage/{id}` is refused (`in_use`) while a feature
uses the location; `?force=true` removes it all the same and answers `{"ok", "used_by": [name]}`,
who still names it (in the audit too). Only a transfer to or from it under way refuses that
(`busy`; one held by a pause is under way): ask again once it has ended. Nothing in the place
itself is touched. Voice's recordings then wait in the state folder (a Postgres store keeps a copy
of those waiting, as of those made with `database`), the reason in the health's
`voice_recordings.last_error` once one is tried, until a location is added under the same `id` or
the setting names another. Recordings put in the location before can't be played (404, saying
that it isn't in the list) and removals of them are owed (`voice_recordings.delete_waiting`)
until it is added under the same `id`; those in a location the setting no longer names don't
count as a use of it, so its removal isn't refused for them.

On the Node's local API (29208): `GET /storage/locations` (`{"locations": [the location,
"health", "of_site"], "worst", "live"}`), `POST /storage/locations/{id}/test`, and on a machine
in no site `POST /storage/locations`, `PUT /storage/locations/{id}`, `POST
/storage/recovery_export {"passphrase"}` (`{"data"}`) and `POST /storage/live`; in a site those
answer 403, as the list is the site's. `DELETE /storage/locations/{id}` removes one of the
machine's own, in a site too.

From Rust, `idn_storage::Storage::at(state folder)` is a program's list, with `open`, `test`,
`report_ok`/`report_failed`, `set_use` and `set_live` (rustdoc).

### Link bandwidth (idn-link.md §L.4.9)

Per machine on the link, what its link to the Site Manager carries, loses and takes for a
round trip, and on demand a short test of what it can carry: a program reads them before
it starts a service on that machine and warns when the connection is too slow. **Up** is
what the machine sends to the Site Manager, **down** what it receives. Units: kbit/s
(1000 bits), ms, %.

- In `GET machines`, `link.online`: `rtt_ms` (the Site Manager's ping, ms) and
  `bandwidth {up_kbps, down_kbps, up_loss_pct, down_loss_pct, sample_ms, at_ms, slow,
  slow_since_ms, test}`. `up_kbps` / `down_kbps`: the traffic the link carried over the
  last sample (not what it could carry; an idle link reads near 0). Loss: QUIC links only,
  none for a way that sent fewer than 20 packets in the sample. Sampled every
  `IDN_LINK_SAMPLE_S` (10 s by default, 2 to 300); `sample_ms` is the last sample's
  length, `at_ms` when it was taken (0: none yet). `slow`: why the link counts as slow
  (`rtt`, `loss`: over the site's limit two samples in a row; `test_up`, `test_down`: the
  last test under what it needed; empty: not slow), `slow_since_ms` since when.
- `POST link_test {fingerprint, need_up_kbps?, need_down_kbps?}` (operator; the link
  API's `POST /api/machines/{fp}/link-test {need_up_kbps?, need_down_kbps?}`, 202) starts
  a test and answers at once: `{ok, started_ms, max_bytes, max_ms, need_up_kbps,
  need_down_kbps}`. Down then up, one way at a time, each a burst at bulk priority (live
  media first) ending at `IDN_LINK_TEST_MB` (16 MiB by default, 1 to 1024) or
  `IDN_LINK_TEST_MS` (5000 ms by default, 200 to 30000), whichever comes first. Its result
  goes into `bandwidth.test {state ("running", "done", "failed"), started_ms, ended_ms,
  max_bytes, max_ms, need_up_kbps, need_down_kbps, up, down, enough, error}`, each way
  `{kbps, bytes, ms, limited_by ("bytes", "time")}` (`kbps` null when too short to say),
  `enough` true when both ways reached what was needed (null with nothing needed), and a
  `site_link_tested` event. Refused (409): a test of that machine running, two running on
  the site, or the link carrying more than `IDN_LINK_TEST_BUSY_KBPS` either way (2000
  kbit/s by default; 0: never refused for it); 503 the machine not on the link; 404 no
  such machine; 400 a need over 100000000 kbit/s.
- What the site needs of a link: `POST link_need {up_kbps?, down_kbps?, rtt_ms?,
  loss_pct?}` (admin; those given change; answered with all four) or the link API's `PUT
  /api/site {"link_need": {…}}`; `GET /api/site` says it. Defaults: `up_kbps` 0,
  `down_kbps` 0 (0: not judged), `rtt_ms` 500, `loss_pct` 5. A test given no needs is
  judged on the site's.
- Warning before a service: start a test with the service's `need_up_kbps` /
  `need_down_kbps`, then read `bandwidth.test.enough` (or wait for `site_link_tested`);
  or watch `site_link_slow` and the machine's `attention`.
- Library (hosting the Site Manager): `SiteManager::link_test(fp, &ask)` (refused with
  `TestRefused`), `link_need()`, `set_link_need(&LinkNeedChange)`; typed
  `SiteCommand::LinkTest`, `SiteCommand::LinkNeed`.

### Live streams over the link (idn-link.md §L.9.3)

A live byte stream between a program at a machine and one at the site, over the link
(its NAT traversal, certificates and reconnection): an application's own HTTP,
WebSocket or protocol, unchanged. Nothing is stored; a link that drops ends its streams.

- **The site's services** (what machines open): `IDN_LINK_SERVICES` =
  `name=target[@tag|tag],…`, each target a `host:port` the Site Manager connects to,
  `machine:NAME/service` (that machine's service, relayed; it sees
  `{"from": {"fp", "name"}}`) or `handler` (the hosting program's); `@tags`: only machines
  with one of these tags (`role=stage`, or `role` for any value). In-process:
  `server::Config::link.services` (`Service { name, target: Target::Tcp | Machine | Handler,
  tags }`) and `link().serve_streams(name, class, |StreamIncoming { machine, name, service,
  payload, stream }| …)` (a service of that name in the list sets its tags; without one,
  every machine may; `class` its side's place on the link unless the opener asked
  another).
- **A machine's services** (what the application opens): `link().open_stream(fp,
  service, class).await` → a `LinkStream` (`AsyncRead + AsyncWrite`), or over HTTP the
  WebSocket `GET /api/machines/{fp}/streams/{service}?class=realtime|normal|bulk` (port
  8080, the API key or an Operator's token; `class` normal when left out, 400 for another
  word; binary messages carry the bytes; a text message `{"class": "realtime"|"normal"|"bulk"}`
  changes the class of the application's bytes after it and is answered with the text
  message `{"class": NAME, "at": BYTES}` (the bytes sent before it); any other text
  message is answered `{"error": "class: realtime, normal or bulk"}` and otherwise
  ignored).
- **Classes** (`idn_link::stream::Class`: `Realtime`, `Normal`, `Bulk`): a stream's place
  on a busy link, realtime before normal before bulk (files are bulk), so a live preview
  isn't held behind a file. Both sides send in the opener's class (it goes along in the
  stream's opening item); idn-link.md §L.9.3. Either side may change its own sending class
  mid-stream (`LinkStream::set_class`; on the WebSockets above, the text message), the
  bytes keeping their order; the other side keeps its own. Refusals before the upgrade:
  404 no such service, 403 refused (too many streams), 503 not linked, 502 its target
  unreachable.
- **Limits:** `IDN_LINK_STREAMS` (64 open streams per machine's link, both ways; more are
  refused, "too many streams"), `IDN_STREAM_IDLE_S` (1800: a stream with no bytes either
  way that long is ended). Each open and refusal is logged; the audit has `stream.open` and
  `stream.refused` once a minute per machine and service.

### Large files over the link (idn-link.md §L.9.2)

Files of any size up to the limits, in the background, resumable, both ways; kept in
`<data_dir>/files/` (on disk only, also with a Postgres store). An operator's.

- **From a machine:** a program offers a file at its Node (local API `POST
  /files?name=`, or `Handle::link().send_file` / `send_file_path`). Up to 64 KiB it
  comes inside its item as before (`f/file.NAME`, the bytes). Larger, the Site Manager
  fetches it over the link (resuming after drops, when the machine is next online),
  checks its SHA-256, and only then hands the application its event: type `idn.file`
  (MQTT `idn/<machine>/f/idn.file`; the sidecar's stream `op: file`, `payload` JSON) with
  `{id, name, size, sha256, download}`; `download` is `/api/files/{id}`. The machine's
  copy goes once the Site Manager has it whole.
- **To a machine:** `PUT /api/files/{id}?name=` (the body streamed to disk; `id` 1–64
  letters, digits, `-`, `_`; answers `{id, name, size, sha256, time_ms}`; an upload's id
  may be uploaded again, a machine's file's can't: 409), then `POST
  /api/machines/{fp}/files {"file": id, "name"?}` → `{id, file}` (`id` the message's):
  the offer goes down as `idn.file.offer` (store and forward). A file a machine sent can
  be offered to another the same way. The machine fetches it; only machines it was
  offered to may.
- **The store:** `GET /api/files` → `[{id, name, size, sha256, from?, time_ms}]` (`from`:
  the machine's fingerprint), `GET /api/files/{id}` (HTTP ranges, `ETag` the SHA-256),
  `DELETE /api/files/{id}` (204). Nothing is ever deleted for room or by age.
- **Limits:** `IDN_FILE_MAX_GB` (16; larger: 413, or the machine's offer refused),
  `IDN_FILES_MAX_GB` (100, the store in all: 507 when a new upload or offer doesn't fit),
  `IDN_FILE_RATE` (bytes per second each way; off by default), `IDN_FILE_FETCHES` (4 at
  once per machine each way). File streams have the lowest priority on a QUIC link.
  In-process: `server::Config::files.{max_gb, store_max_gb, rate, fetches}`,
  `SiteManager::{put_file, files, file, delete_file, offer_file}`.

### A machine's screen (idn-site-manager.md §SM.10.8)

The Site Manager serves no screen viewer: the application draws the machine's screen
and sends the mouse and keys itself, over one WebSocket per session. On the HTTP port
(8080), with the API key or a user's login:

1. `POST /api/machines/{fp}/screen {control?, notify?, monitor?, fps?, bitrate?,
   pointer?}` (viewers; `control: true` needs an operator) → `{session, width, height,
   ticket, ws}`. Refused at the machine (the person there said no, nobody there to ask):
   403 `{"ok": false, "refused": true, "error", "reason"}`. `monitor` counts the
   machine's monitors from 0 (the first by default; `GET /api/machines/{fp}/monitors`
   (viewers) lists them: `{"monitors": [{index, id, name, width, height, primary, placeholder?}]}`; a machine
   whose Node can list no monitor (no desktop, or a Node built without screen capture)
   answers one stand-in of 1280×720 with `"placeholder": true`,
   `index` the number to give); `fps` 1–60 (15), `bitrate` in bits a
   second (4000000). `GET /api/screens` lists the sessions running.
2. Open `ws` (`/api/screen/{session}/ws?ticket=…`) as a WebSocket within 60 s. The ticket
   works once; 401 without a valid one. A session nobody opens within 30 s ends.
3. **Pictures:** each binary message is one picture: byte 0 is 1 for a keyframe (SPS and
   PPS in front of the IDR) and 0 otherwise, bytes 1–8 the time in milliseconds since the
   capture started (i64, little-endian), then the H.264 in Annex B form. The first
   picture is always a keyframe. In a browser, WebCodecs' `VideoDecoder` decodes them:
   the codec string is `avc1.` and the three bytes after the SPS's NAL header in hex
   (profile, constraint flags, level); give it `optimizeForLatency: true`, each chunk's
   type from byte 0 and its timestamp in microseconds.
4. **Input** (only when the session was started with `control: true`): text messages
   `{"events": [...]}`, each event one of `{"t": "move", "x", "y"}` (0–65535 of the
   picture across and down), `{"t": "button", "button": "left"|"middle"|"right"|"back"|"forward",
   "down"}`, `{"t": "wheel", "dx", "dy"}` (notches, `dy` positive up), `{"t": "key",
   "code", "down"}` (`KeyboardEvent.code`: `KeyA`, `Enter`, `ControlLeft`, …; one the
   machine doesn't know is skipped, and said once in its log), `{"t":
   "cad"}` (Ctrl+Alt+Del), `{"t": "clipboardset", "text"}` and `{"t": "clipboardget"}`.
   A `clipboardget` is answered with the text message `{"clipboard": "…"}`; a clipboard
   too large (over 256 KiB) with `{"error": "…"}`. At most 512 KiB a message.
5. **The end:** `POST /api/screen/{session}/stop`, or close the socket (the last viewer
   leaving ends the session). The Site Manager closes the socket when the session ends at
   the machine or the machine goes away; treat any close as the end.

There is no resize message (positions are fractions of the picture, so scale it as you
like) and no keep-alive of IDN's own. Chat is `POST /api/machines/{fp}/chat {text}`
(operators); the station's replies are the audit's `chat` records under the user
`station`. The whole protocol, with the defaults, is idn-site-manager.md §SM.10.8.

### App data on Voice's connection (idn-site-manager-sidecar.md §SC.3.4)

For an application that reads its endpoint's event stream over HTTP (`GET /api/stream`): a
person's app asks it something (`voice.data`), and it answers, pushes and lists the sessions
by these routes on the same port. They do what the Node.js binding's `answerData`, `sendData`
and `voiceSessions` do, with the same limits and refusals. An administrator's: the API key, or
a named key or access token with that role. The stream itself takes no answers.

| Route | Body | Answer |
|---|---|---|
| `POST /api/voice/data/{request}/answer` | `{status, payload?}` | 204: handed on, not that it arrived |
| `POST /api/voice/data` | `{keys: [person keys], topic, payload}` | `{sessions}`: how many connected sessions it was handed to; 0 is no error |
| `GET /api/voice/sessions` | | `[{key, session, name, connected}]`: `connected` false while it may still resume |

The stream's notice, its answer, a push, and the list:

```
← {"msg": "voice", "type": "voice.data", "body": {"request": 7, "id": "r-1",
     "from": {"key": "person:U17", "session": 3, "name": "Ann"},
     "topic": "orders/list", "payload": "{\"day\":\"today\"}"}}

POST /api/voice/data/7/answer   {"status": "ok", "payload": "[881, 882]"}
→ 204

POST /api/voice/data   {"keys": ["person:U17"], "topic": "orders/changed", "payload": "{\"order\":881}"}
→ {"sessions": 1}

GET /api/voice/sessions
→ [{"key": "person:U17", "session": 3, "name": "Ann", "connected": true}]
```

`{request}` is the notice's `request`, not the app's `id`. `status`: 1 to 32 of `a-z 0-9 _`;
`topic`: 1 to 64 of `A-Z a-z 0-9 . _ / -`; `payload`: a text, at most `data_max_bytes` (16384)
of UTF-8.

| Refused | |
|---|---|
| 400 `bad_request` | the status word, the topic, or a `{request}` that is no number (a body with a field missing or of the wrong kind: 422) |
| 403 `turned_off` | a push while the site has app data off |
| 404 `not_found` | the request isn't waiting: unknown, answered already, or later than `data_timeout_s` (10 s) |
| 409 `unsupported` | not an application's endpoint: a program that runs a whole Site Manager calls its `Handle` |
| 413 `too_large` | the payload is over `data_max_bytes` |
| 503 `not_running` | IDN Voice isn't running here |

After 400, 413 and 422 the request still waits for its answer. Each endpoint has its own key,
people and request numbers: one tenant's key reaches no other tenant's. None of the three is
audited, and no payload is logged.

## 6. The Node

Every IDN program is a Node client: `Node::connect(app)` (the machine's) or
`connect_to(endpoint, app)` (a hosted one), then `status()`, `request(Element)`
(settings, routes, pairing, `panel_token`, `data_panel`, …). `status()` needs no token
or approval, so a user's own tray program can show the link and the SQL module from it:
`<site_link>` carries the outbox's `queued`, `queued_bytes`, `dropped` and
`limit_bytes`, and `<sql>` one `<query name state last_run_ms last_ok_ms rows/>` per
query (no error text, SQL or connection; those are on the local API's `GET /status`);
`node::status::{SiteLink, SqlQuery}` read them (WINDOWS-COMPONENTS.md, section 4).
The Node's HTTP API (`http://127.0.0.1:29200/api/v1/`) answers `status`, settings changes and `events`; the
IDN Node has no pages (since 2026-12-03): the application that carries it shows them.
Its `route {receiver, changes: [{ch, tx, tx_ch}]}` and `receiver_latency {receiver, ms}` are for
this machine's receivers: a `fingerprint` that isn't this machine's is refused (404 `not_found`;
other machines are routed at the Site Manager). A `receiver` no program offers yet is taken and
its routes kept, for a machine set up before its programs run: a misspelt name is not refused, it
is listed as `offline`.
`panel_token` gives a session's one-time token (Logins, §2). Its `status.problems` and the push channel's typed events: "Events and problems"
(§2). A routable receiver says what it is with `AudioReceiver::register_as(…, kind)`; an
output says where its sound comes from with `Output::set_audio_origin`.

#### Why the Node refuses: `code`

Every refusal of the Node carries a word of the list in §2 ("Refusal codes") beside the
sentence for a person: the panel's API and the local API (29208) as `{"ok": false, "error",
"code"}`, a program request as `<error id code text/>` (in the library: `node::Refused`, its
`code` an `idn_common::code::Code`; the word is in brackets at the end of the error's text), a
setting pushed by the Site Manager as `error` and `code` of its `idn_node_set_result`, and an
answer over the machine link as the payload `{"error", "code"}`. The HTTP statuses are as in
§2. Here `machine_offline` is also said of the Site Manager when it can't be reached, and with
`machine_refused` the sentence is the other machine's own.

A few fields named `code` are not this: the digits people compare or type (a program
approval's, a link's, `<site_join code/>`), and `<key_answer code="wrong">`. And the states of
a machine's own join (`state`: `pending`, `code_needed`, `code_accepted`, `wrong_code`,
`code_expired`, `denied`) are not refusal codes: on the trust connection `state` says where
the join is and `code` beside it why something was refused. `state="code_expired"` is a
typed join code the site no longer has, and the machine may be given another;
`code="code_expired"` is the answer to one request.

Joining with a code from the Site Manager (idn-node.md §N.11.8):
- The ways in: `POST /api/v1/site/join {"code": "482 913"}` (the Node's API),
  `POST /join {"code": "482 913"}` (the local API on 29208), `<site_join code/>` or `<site_join token/>` (IPC),
  or `idn-node join CODE`. Both HTTP joins also take a token instead,
  `{"token": "IDNJ1-…"}` (one join for either; 2026-12-07, consolidation E2).
- The local API (29208): `GET /status` answers the same status as `GET /api/v1/status`
  (`NodeStatus`), with `tags` and `sql` added; `NodeStatus` now has `link`, the link to
  the Site Manager (`connected`, `transport`, `quic_via`, `address`, the outbox's
  `queued`/`dropped`/`queued_bytes`/`limit_bytes`, `last_error`; null while the link
  isn't running). `POST /enrol` is gone (use `POST /join {"token"}`, which answers
  `{"ok", "link"}`); `POST /leave` leaves the active site, as `POST /api/v1/site/leave`.
- The status's `state` then says the answer:
  - `code_accepted`: waiting for approval;
  - `wrong_code`, with `code_left`;
  - `code_expired`;
  - `code_needed`: the site wants a code;
  - `enrolled`: joined.
- `join_mode` is the site's mode (empty when not known).
- In the library: `Enrollment::join_with_code` and `site_join_mode`, and `TrustState`'s
  `CodeNeeded`, `CodeAccepted`, `WrongCode { left }` and `CodeExpired`.

Leaving the site, or cancelling a join still waiting (idn-node.md §N.42):
- `POST /api/v1/site/leave` (the Node's API; not with a session from a program's
  `panel_token` while programs need approval),
  `<site_leave/>` (IPC; while programs need approval, root or an elevated administrator
  only), `idn-node leave`, or `NodeCore::leave_site` (a host).
- The site's certificates on the machine are forgotten, its address cleared and site
  search turned off; the status's `state` is `none`. The site's cloud backup plan is
  deleted, and the machine's copy through the site's remote stops. Refused on the machine running the
  site's Site Manager. The site lists the machine until its admin removes it.
- The status's `site_devices`: the site's device count from its directory (in a site;
  null until known).

Scheduled backups (§N.42): the Site Manager's `backup_schedule {on, every_hours, keep,
location, folder, passphrase}` and `backup_now` (admins); the status's `backups` (never the
passphrase): `{on, every_hours, keep, location, folder, sent_at, unsent, made_in,
passphrase_set, last_at, last_file, last_error, files}`. `backup_schedule` with none of its
fields changes nothing, is not audited, and answers `{ok: true, backups}` with that same
`backups` (admins, as any `backup_schedule`); a host in-process reads it and `cloud` with
`Handle::backups_status()`. Each is made in the state folder's
`backups` (`made_in`) and, with a `location` (a storage location's id; `""`: none), sent on to
its `folder` (`""`, the default: the location's top; give one, as the whole of it is listed)
soon after; the newest `keep` are kept in both. They are made on time whatever sending does (a
slow or hung location, transfers paused while live); during a pause none is begun to be sent. A
backup's name is `site-backup-HOST-SITE-YYYYMMDD-HHMMSS.idnsite`, `SITE` the site's id: the newest
`keep` are counted over all the site's own, whatever the host was called when each was made (a
container made again, a new machine in the lost one's place), and files of another site in the
same folder, or named otherwise, are never removed. One whose time is more than 26 hours ahead
(the clock was wrong) counts as the oldest. One that couldn't be sent stays `unsent` and is
tried again; why is in the location's health and its event, not in `last_error`. The passphrase is kept sealed with a key of the Site Manager's machine and is in
no backup: on another machine, or when that key is gone, scheduled backups fail with a clear
reason until it is given again. A scheduled backup that fails is tried again after 1 minute, then after a wait
doubled each time (at most 15 minutes), and emits `site_backup_failed` once. With backups on
and no passphrase that is said at once, not when the next is due, and a backup is made soon
after the passphrase is given. While the schedule's file can't be read, the status shows it
as last read, with the reason in `last_error`, and a change answers `busy`.
Backup to the cloud (idn-site-manager.md §SM.8.2): `cloud_backup {on, location, folder,
from_hour, to_hour, keep_days, hold_back_percent, leftover_hours, overdue_days, site, library,
recordings, settings}` (each field checked whenever it is given, also with the backup off:
hours 0–23, `keep_days` 1–3650, `hold_back_percent` 0–100, `leftover_hours` 1–8760, `overdue_days` 0–365, the
others text or true/false; one that is wrong is refused and nothing is changed) and
`cloud_backup_now`. `location` is the id of a storage location ("Storage locations" above),
where the sign-in and the speed limit are; `folder` the folder in it (default `IDN`). A
folder location is one machine's, so with one only that machine's copies can be made. The status's
`cloud` (never a sign-in). The site's backups, each machine's media library, its
recordings and (with `settings`, off by default: they may hold sign-ins such as a stream's
key) the daily copies its programs keep of their settings are copied each night inside the hours set: to a folder or an S3 store by
IDN's own code (no rclone program needed), to a Google Drive, an SMB share or a raw
rclone remote through the rclone shipped beside the programs. Files are copied in the same
order everywhere: a changed file's old version leaves `current` only once the new one is
whole in the destination, so a run that is stopped leaves the old or the new version there.
A folder location's
`path` must be there as a folder (`{"kind": "folder", "path", "mount", "create"}`): it is
never made unless `create` is true (default false), and then only when a copy starts and
its `mount`, if named, is mounted; a verify or a listing never makes it (one not there
reads as holding no copy). What is under it is made as needed. A run is held back when
the folder has no files at all while its copy has some, or, with 10 files or more in
the copy, has none of them or lost more than `hold_back_percent` (0–100, default 50) of
them: it fails, sends nothing and moves nothing away (a disk that isn't
mounted looks like that). Files moved to other folders don't count. With 0, or a copy of
fewer than 10 files, only a folder with no files at all is held back. A run cut short may
leave a file half sent: in a folder one named `NAME.XXXXXXXX.partial`, in an S3 store an
upload in parts that was never ended; a changed file or one renamed there may be left as
`NAME.XXXXXXXX.new.partial`. The next run of the same copy removes its own half-sent files at
once, however young (a machine makes one copy at a time, so none of them is on its way then).
What any machine left, one that is gone too, is removed as a round begins once nothing came to
it for `leftover_hours` (1–8760, default 24), in the copies under the plan's `folder` and
nowhere else: in a folder or an S3 store by every machine that copies there, in the other
kinds of location (SMB, Google Drive, rclone) by the Site Manager alone, when it copies the
site's backups (`site` on, with a backup to copy). A file another machine is finishing just
then is left alone, and so are a file of your own whose name only ends in `.partial` and a
`.new.partial` whose `NAME` isn't there (it is whole, and may be the only copy; the next run
of that copy gives it its name, or moves it to `removed`). So it is with a folder
left as `NAME.XXXXXXXX.new.partial`: it is never removed, and the next run of that copy gives it
its name.

A file or a folder renamed here only in its letters' case gets its new name in the copy too.
Where the location takes both names for one (an SMB share, a folder on such a disk) nothing is
sent again for it, and every file is whole there under one name throughout. Folders come last in a run,
each by way of a name of its own (`NAME.XXXXXXXX.new.partial`): in one step where the location
moves folders, else file by file. Where that can't be done the folder keeps its old letters in
the copy, the job's `warning` names it, and the next run tries again; a check or a merging
restore takes the two for the same, but a restore into an empty folder brings the old letters.
Of two files here whose names differ only in their letters' case (`A.txt`, `a.txt`), such a
location can hold one: the first in byte order (capitals before small letters) is copied, and
the job's `warning` names the other, with the one it clashes with. Of two folders that differ
so, all of the second is left out. The run doesn't fail for it; rename one to have both copied.

An rclone
remote that can neither move nor copy a file by itself gets a new file under its own name
at once: one cut short is removed again, unless the program was killed (the next run then
sends it again). The location's `limit` is shared on each
machine by all that uses that location there; a change of it holds for transfers under way.
A machine is sent the plan (the
location by its id; its sign-in comes with the machine's locations, and only to a machine
sent the plan or using that location for something else) only when its
answer says it holds something to copy (files in its media library, recordings, copies of
settings; the status's `cloud.machines[fp].answer.has`: `library`, `recordings`,
`settings`); one holding
nothing is sent none and drops one it had (a copy of it that finished before stays
watched, failing: see below). Each machine's copies go to `<folder>/<job>/<machine name
(fingerprint)>/current`, removed files to `…/removed/<date>/<time>`; the library's copy
carries its index as `.library/index-readable.json`. A program hosting the Site Manager
that serves its library (`serve_library`) has it copied too. The status's
`cloud.location` is the location's id, and `cloud.location_error` why the backup can't be
made with it from here ("" when it can: it is gone, or its sign-in is to be given again);
meanwhile machines keep the plan they hold, and `cloud_backup_now` and settings changes other
than turning the backup off are refused. A job that failed because of its location has
`location_failed` true: the location's health and event say so, once for all that use it, and
no `cloud_backup_failed` is made of it. A copy that fails is tried again after 1 minute, the
wait doubling to at most 15 minutes, while the hours last (the job's `retry_at`, 0 when it
doesn't wait; never a time that has passed: 0 while it is tried). One asked for with `cloud_backup_now` is tried again once, or, when it failed
because of its location, with the same waits until it works, the next hours begin (their own
round then goes on with it), or the backup is turned off or its plan changed; ask again to try
at once. While a job waits for its location, the time is the `next_retry` of the location's
health too. A backup that is on with no location to copy to (none
chosen, or one not in the list) is said by `cloud_backup_failed`, once, with `job` and `folder`
empty and why in `error`; it ends (`over`) when a location is set or the backup is turned off.

After an update from a version whose settings had a `remote` (cloud backup) or a `folder` on
the machine (scheduled backups), these are not taken over: set `cloud_backup {location}` and
`backup_schedule {passphrase}`. Until then nothing is copied and no site backup is made, and
the two events above say so. If the schedule had a folder of its own, first move its
`site-backup-*.idnsite` files into `backups` in the Site Manager's state folder: else the first
run of the cloud copy moves the old backups at the destination aside, or is held back when ten
or more are gone at once.

Each job may carry a `warning` (a file that can't be sent within the
hours; files passed over for a name a copy can't keep, not UTF-8 or with a `\`, or for one that
differs only in its letters' case from another's in a location that takes the two for one;
folders that keep their old letters there), also
after a run that finished; a job with a `note` (and an empty `folder`) says why there is
nothing to copy for it (no site backups yet, scheduled backups on without a passphrase, or the
state in Postgres; on a machine, a
folder that isn't there, or no program that has said where its recordings are). Each job's `failed_at` is when its
last run failed (0: it didn't; `last_error` says why). `running` is true while its copy
runs, from the look at its location on. A machine tells these by itself within about 2 seconds of a
try's beginning and end (one shorter than that may show only its end), so
`cloud.machines[fp].answer.backup` is up to date while the machine is `online`; `bytes` and `files`
of a running copy are as of `cloud.machines[fp].at`, asked for about every 30 seconds. `held` is true, and `running` false, when a restore on that machine stopped the copy
under way: it goes on after the restore, with nothing said to have failed.

The folders a machine's programs have for the cloud backup are said by the programs
themselves, not looked for: on its Node's IPC, `<folders>` with a `<folder name="…"
path="…"/>` each (`idn_open_protocol::node::folders`, `Node::keep_telling_folders`), from an
approved program. The mixer (`recordings-desk`, `settings-desk`), the switcher
(`recordings-switcher`, `settings-switcher`) and the display service (`settings-display`)
say theirs as they start; a program of your own may say others under `recordings-…` or
`settings-…` names. The Node keeps them, so they are copied while the program doesn't run
too. A folder that isn't there any more and that no program has said for 14 days is dropped
from the status; said again, or there again, it goes on in the same copy as before. What is
at the destination stays. A machine whose programs haven't run with this Node yet has no recordings to copy, and
its status says so (`note`).

The machine that runs the Site Manager is sent no plan: its Node hands the folders its
programs told it to that Site Manager (`host-folders.json` in the Site Manager's state folder,
kept by the Node; a host has only to start its Node with `own_site_manager`, or the Node to
run the Site Manager itself). They are copied with the Site Manager's own, in its folder at the
destination (`cloud.machine`), and are among the jobs of `cloud.here`, not in `cloud.machines`.
New ones are taken up within about a minute, and by a `cloud_backup_now` at once. A folder in or
around the Site Manager's own is never copied (its job's `note` says so). A machine's answer also has `plan_error`: why the plan it keeps
can't be used ("" when it can).

Cloud backup that tells people: the Site Manager watches every copy (its own and each
machine's) and emits `cloud_backup_failed` (level `error`, with the copy's reason) once
when a copy fails after its last finished run, and `cloud_backup_overdue` (`warning`)
once when a copy hasn't finished for `overdue_days` (a `cloud_backup` setting: default
2, 0 turns the check off, at most 365; counted from the copy's last finished run, or from
when it was first seen if it never finished). Each ends with the same event, level `ok`
and `over: true`, when the copy next finishes. A copy that finished before whose machine
now holds no files for it (a disk not attached, a folder emptied: the machine is sent no
plan and lists no such copy) is not dropped: it stays in `cloud.copies` with its last
finished run, failing (`no_files: true`, `last_error` "MACHINE holds no files for JOB now
(its copy has some): a disk not attached, or the folder emptied?"), `cloud_backup_failed`
is emitted once (with `no_files: true`), it goes overdue like any other, and both end
when its files are back and a run finishes. A machine that holds files and has no plan it can
use yet (its answer `has` them, `backup` `null`) hasn't lost them: its copies stay as they
were. A copy without files is let go of (`over`, `gone`)
when its machine leaves the site, the backup or its job (`library`, `recordings`) is
turned off, the plan's `folder` changes, or after 90 days without files. A copy that
never finished is let go of at once, and a machine that never had a copy and holds
nothing is not listed. A program can follow these on the push
channel, `GET /api/v1/events/recent`, `Handle::events` or the broker's `idn/site/events`
to tell an administrator. What each copy last did survives a restart of the Site Manager
and of the machines; the status's `cloud.copies` lists it (`[{folder, job, machine,
fingerprint, last_ok, failed_at, last_error, failing, overdue, since, no_files}]`) beside
`cloud.overdue_days`.

A restore rehearsal: `cloud_backup_verify {job?, machine?}` (admins) reads the copies in
the remote back without restoring them, on a thread of its own, and answers at once
(`{"ok": true, "started"}`; refused while a check, a look or a restore runs there, or with
no location set). Every copy
under the plan's folder is checked (or those of one job's folder, `library`, or one
machine's folder, its name as in the remote or its fingerprint): its files listed, each
read back whole (one that can't be read is `unreadable`), and a library's copy checked
against the index it carries (`.library/index-readable.json`): every item there must be
in the copy (`missing`), of its size and SHA-256 (`mismatched`); an index that can't be
fetched or read fails the copy. A folder or an S3 store is read by IDN's own code, each
file's SHA-256 worked out as it comes; any other remote through an rclone started for
the check, which (without an index) also compares the hash read with the one the remote
keeps, where it keeps one cheaply, and fetches the index into a temporary folder removed
after. Nothing is written in the remote. The status's
`cloud.verify` is `{running: null | {started, job, machine, done, of, copy}, last}`,
`last` the last report: `{ok, started, took_ms, stopped, error, copies, failed, files,
checked, bytes, missing, mismatched, unreadable, not_copied, results: [{job, machine, folder, ok,
index, files, listed, checked, bytes, missing, mismatched, unreadable, missing_paths,
mismatched_paths, unreadable_paths, not_copied, not_copied_files: [{path, reason}],
error}]}` (at most 50 paths per list). `not_copied` counts a library's items left out because
their name differs only in its letters' case from another's (`reason`: `not copied: its name
differs only in case from A.txt`): they are not among the `missing`, and don't fail the check. A
finished
check emits `cloud_backup_verified` (`info`) or `cloud_backup_verify_failed` (`error`).
It reads every byte of the copies, within the location's speed limit; the Site Manager's stop ends
it promptly (a call under way ends first). A copy being made while it runs may show files changed
under it as `mismatched`. The desk, the switcher and the display service also copy their settings
once a day into `settings-backups/YYYY-MM-DD/` in their folders (14 days kept).

A restore from the cloud: `cloud_backup_restore {do, job, machine?, mode?, as_of?, from?,
keep_free?, location? | remote? | recovery?, folder?}` (admins) brings one copy back (`from` on: see
"Restore onto a new machine" below). `do` is one of:

- `look`: what a restore would do, changing nothing. Its `preview`: `copy_files`,
  `copy_bytes` (in the copy), `here_files` (here now), `same`, `missing`,
  `missing_bytes` (to fetch), `differing`, `differing_bytes` (here with other content),
  `only_here` (here, not in the copy), `items` (a library's: the items in the copy; else
  null), `archived` (a library's items, recordings among them, whose files are in the archive
  and so not in the copy: they come back listed as archived; 0 when none); `room` (`need`, `free`, `keep_free`, `fits`: the bytes to fetch against those free on
  that folder's disk, of which `keep_free`, 2 GiB unless given, stay free); and `days` (a list, empty when there are none), the days `as_of` gives another result than now for (the day before each day a run changed the copy).
- `start`: the restore, with `mode` (required, no default; ended with an error starting `no
  room:`, nothing changed, when it can't fit): `merge` brings in what is
  missing; a file that differs comes in beside the one here as "NAME (2).EXT"; nothing
  here is changed. `replace` first puts aside what differs or isn't in the copy (a
  library moves it to its trash, a plain folder into `.replaced/DATE-TIME/` inside it;
  nothing is deleted), then brings the copy's files in.
- `stop`: stops the one running.

`as_of` (`YYYY-MM-DD`, optional): the copy as it was at the end of that day, made from
what later runs moved to `removed/`; without it, the copy as it is now. A file made and deleted again after that day is left out (on an S3 store, which keeps no file's own time, it can't be told from an older one and is brought back). A program should
`look` first, show the preview, and when `here_files` > 0 ask merge or replace before
`start`.

A folder destination keeps each file's own time, which tells a file here from the copy's
(with its size). An S3 store doesn't: there the SHA-256 noted with each object
(`x-amz-meta-sha256`, noted by copies made from this version on) is compared with that of
the file here whenever the two have the same size, so a look reads those files whole, one
after the other (a large copy already here takes as long as its disk needs to read it), and
asks the store about 16 of them at a time. An
object without one goes by its size and the time it was sent.

When the destination goes away during a restore, it is waited for (up to 5 minutes, `stop`
ends the wait) and the restore goes on. If it stays away the restore ends, with one line
about it in `failed`; run it again later for the files left.

What a restore didn't fetch is kept in a list on the machine (`cloud-restore-owed.JOB.json`
in the program's folder), and copies leave those files alone. When that list can't be read,
the job's copy fails (`last_error` names the file) and a restore of the job is refused. When
the file reads but is damaged, copies fail in the same way until the job is restored again:
that restore goes ahead, sets the damaged file aside (`….json.bad-…`) and makes the list
anew. Don't remove the file by hand: without the list, files not yet restored count as
deleted.

`job` `site` is the Site Manager's own backups: restored here, one at a time, into the
scheduled backups' folder (`machine`: another Site Manager's folder in the remote, for a
machine taking over; default its own). The files fetched are site backups like any
other: nothing applies by itself; apply one with a site restore (`POST
/api/v1/restore`), before the next scheduled backup, which keeps only the newest
`keep` files there. While it runs, the Site Manager's copies to the cloud wait: one under
way ends first, and goes on after. `job` `library` with no `machine` is the library served
with the Site Manager (its host program's): restored here into the open library, in the
same way and under the same rules as a machine's. `recordings-…` or `settings-…` of a program
of the machine the Site Manager runs on is restored here too, into the folder that program told
its Node, with no `machine`, or with this one's (`cloud.machine`, or its fingerprint); `from` a
lost machine's folder as anywhere. One no program here has told of is refused with `not_found`
when this machine is named. `job` `library`, `recordings-…`
(`recordings-switcher`, `recordings-desk`) or `settings-…`
with `machine` (its fingerprint or its folder's name) is passed on to
that machine, which must be connected and does the restore itself; a refusal comes back
as the command's error. One that has just joined is waited for up to 5 s until its link is up,
then refused with `NAME has joined; its link isn't up yet: try again in a few seconds`. The Site Manager sends the plan with the request, a place typed in
with its sign-in: the machine uses it for that restore only and does not keep it. So a machine
restores also with no plan of its own, with the backup turned off (a location must be set, or given),
for a folder not ticked in the settings, and into a folder that isn't there yet (a
program's folder once that program has run there with its Node: it says where it is). A library's items come back as the same items (ids, titles,
tags, programs' data, sets) from the index the copy carries, recordings among them. An
item that is in the trash here comes back under its own id, and the trash entry takes a
new one; in a `merge`, an item only moved here still comes in as a second item at its old
place. After the files, the restore fetches the items' transcripts, thumbnails, preview
copies and facts that aren't here. Items of this library whose files are in the archive tier
are left alone, archived recordings too. The copy's archived items that aren't here come back
listed as archived, an archived recording with its small files. An archived item (not a
recording) deleted here that is still in the trash with the same archived file stays there, in
a `replace` too, and is named in `done`'s `left`: restore it from the trash before the trash's
days end, when that file may be deleted. The sound and files of all of them stay in
the archive (see "Archive tier" above: on a new machine, set it to the same location and
folder). `archived`, in the preview and in `done`, counts the copy's archived items. An
archived recording that an earlier restore brought in as a recording with no sound is put right
by a `merge` run again from the copy that lists it as archived (the old machine's): it takes
that one's place under its own id. Another recording at its place (one with sound of its own, in
use, or not known to be the same) is left, and named in `done`'s `left` (`path: why`).
The machine's backup waits while its restore runs. Voice's recordings
(`recordings-voice`) are not restored this way: Voice only keeps recordings its database
knows. That database comes back with a restore of the site; the recordings themselves are
not in a site backup and are put back by hand: restore the site first, then, with the Site
Manager stopped, copy the files of `recordings-voice/MACHINE/current` (in the backup's
folder at the destination) into `voice/rec` of the Site Manager's folder. Do it before new
talks are recorded: a recording made after that backup has no entry in it, and Voice moves
its file aside (`voice/rec/unlisted`). While Voice sends its recordings to a storage
location, only those from before that (which stay in the folder) are copied as
`recordings-voice`, not those waiting to be sent; with none, the job has a `note` and no
copy. Refused with no remote set, while
the Site Manager stops, for an unknown job or machine, and while a restore, a look or a
check of the copies runs here.

The answer is at once: `{"ok": true, "restore": {running, last}}`. The status's
`cloud.restore` is `{site: {running, last}, machines: {FOLDER: {running, last}}}` (only
machines that say one; a host in-process: `Handle::restore_status()`). `running`: `null` or `{do, job, mode, as_of, started, bytes,
file, now}` (`now`: `null`, or the file on its way, `{item, file, bytes, of}`: the library item
it is of (`null` for a file of none), its path here, its bytes here so far and its size; a
library's also `items`: `{of, here, coming, owed_bytes}`; `from` where asked with
it); `last`: `null` or `{do, job, mode, as_of, started, ended, stopped, error,
preview, days, done}`, `done` (a start) `{fetched, bytes, side_files, archived, aside, beside: [[here, came in
as], …], beside_count, failed, failed_count, left, left_count, stopped, owed, before}` (at most 50 per list; `owed`: how many
files it meant to fetch and didn't). A
start that ends emits `cloud_backup_restored` (`info`) or `cloud_backup_restore_failed`
(`error`: it couldn't be done, or some files couldn't); a look or one stopped is not
said.

#### Restore onto a new machine

A new machine can take the place of a lost one with nothing but the site's **recovery file**
(`storage.recovery_export`) and its passphrase; or with the backup's destination and its
sign-in, and for the site the passphrase its backups are made with. Three calls: list what
the destination holds, restore the site, restore the folders and the media. Each takes the
destination in its body, `folder` (the copies' folder in it, `IDN` by default; `""` its top)
and one of:

- `{"recovery": the file as base64, "passphrase", "name" or "id": which of its locations
  (its only one needn't be said), "keep"?}`. With `keep: true` all its locations are put into
  this machine's list, each under its own id (refused by a Node in a site: the list is the
  site's);
- `{"remote": {"kind", …, with its sign-in}, "limit"?}`: a place typed in;
- `{"location": id}`: a storage location this machine has already (of the site's, one it uses;
  the Site Manager's own restore commands reach any).

A sign-in and a passphrase typed in are used for that call and not kept (but see
`take_place`), and are in no status, log or audit. **The order**: the site, then the hosting
program's own settings folders, then the media (which may take days, and can be used
meanwhile).

Where the calls are:
- **On the Site Manager** (admins): `POST /api/v1/restore/…`, or `SiteCommand::Restore…` with
  `Handle::run`. A site need not be set up beyond the new, empty one the Site Manager starts
  with.
- **On a machine's Node**, with no site at all: the IPC request `<restore json="{op, …}"/>` →
  `<ok json="{sources, restore}"/>` from an approved program (`Node::restore`). `op`:
  `sources`, `preview`, `start`, `first`, `stop` (the list, look or restore running) and `state`
  (nothing more than the answer). `sources`, `preview` and `start` need the destination; `preview` and
  `start` need `from`. A raw rclone remote (`{"kind": "rclone"}`) is refused here, typed in or in
  a recovery file.

1. **What it holds**: `restore/sources {DESTINATION, folder?, job?, machine?}` (the Node's
   `op: "sources"`) lists the copies there, all or those of one job or machine's folder. The
   answer's `sources` is `{running, last}`: `running` `null` or `{started, done, of, copy}`;
   `last` `null` or `{started, ended, stopped, error, copies}`, each copy `{job, machine (its
   folder), name, kind, files, bytes, newest, days}`. `kind`: `site`, `library`, `recordings`,
   `settings` (a program's own folder) or `other`; `files` and `bytes`: the copy as it is now;
   `newest`: its newest file's time; `days`: as a look's. A list not done in 2 s goes on: ask
   `GET /api/v1/restore/sources` (the Node's `op: "state"`) until `running` is null. `{do:
   "stop"}` ends it. Nothing is written there.
2. **What a restore would bring**: `restore/preview {job, machine?, from?, as_of?, keep_free?,
   DESTINATION?, folder?}` (the Node's `op: "preview"`): a `look` as above, begun at once; its
   result is the restore state's `last` (`preview`, `room`, `days`). It lists the copy once
   (with `as_of`, `removed` too) and reads its index once; files here are read only for an S3
   store's copy, as a restore would.
3. **The site**: `restore/take_place {DESTINATION, folder?, from, as_of?, passphrase,
   backup_passphrase?, keep_api_keys?, keep_login_tokens?}` on a new Site Manager that no other machine has joined.
   It fetches the newest `.idnsite` file (as of the day `as_of`) of the lost Site Manager's
   folder `from` and stages it. The answer is `{ok, take_place: {running, last}}`, within 2 s:
   `running` `null` or `{from, started}`; `last` `null` or `{from, started, ended, stopped,
   error}`, and once it is staged also `restart: true, created, file, folder_known`. While
   `running` isn't null, ask `GET /api/v1/restore/sources`, whose answer has the same
   `take_place`. The same call made again meanwhile starts nothing and is answered the same; one
   for another `from` is refused. A call that is wrong in itself (no such location, no
   passphrase, machines joined) is refused at once; what goes wrong after is in `error`, and
   then the storage locations are as they were before. `restore/sources {do: "stop"}` ends it.
   A staged site that the next start did not put in place (a machine joined in between,
   or it was staged over a week ago) is in `unused` of the same answer: `{at, reason, kept}`,
   `reason` `machines_joined`, `too_old` or `failed`; `null` otherwise.
   With `restart: true`, restart the Site Manager: it is the lost one's site from then on, as
   after `POST /api/v1/restore`.
   - **With a recovery file nothing has to be typed again**: all its locations are kept here
     under their ids, so the site's cloud backup, scheduled backups and voice recordings find
     theirs after the restart; its passphrase opens the site's backup and is kept, sealed, for
     the scheduled backups to go on with. `backup_passphrase` gives the site backups' own where
     the two differ. (A folder location of another machine stays that machine's.)
   - **Without one**, `passphrase` is the site backups' and is not kept: give it again
     (`backup_schedule {passphrase}`). The locations' sign-ins are sealed with the lost
     machine's key and don't come back: the locations are listed, in state `refused` with code
     `sign_in_unreadable`, and `storage.location_change {id, remote}` gives each its sign-in. Or
     enter them at any time before the restart, with `storage.location_add` and the `id` each had: ids are
     made at random, so the same settings alone don't give the same id. An `id` already here is
     refused.
   - **The storage locations at the restart**, after this and after `POST /api/v1/restore`: those
     entered here, before or after the backup was staged, are kept, and win over the backup's
     with the same id (unless this machine can't open their sign-in); the backup's others are
     added.

   The Site Manager then goes on copying into the lost one's
   folder, which the site's settings name (`folder_known: false`: they don't; give it with
   `restore/adopt_machine {old_folder}` once restarted). Don't start the lost one again: two
   Site Managers would run one site.
4. **The programs' folders**: on the machine, `op: "start"` with `job` (`settings-…`,
   `recordings-…`), `from` (the lost machine's folder), `mode` and, for a program that has not
   run on this machine yet, `to`: the full path of the folder to restore into. Refused in or
   around the Node's own folder, the media library and another program's folder, for a folder of
   the system and one on another computer; also when a program here has already said another
   folder for that job. `to` can't be given through the Site Manager. Restore it before the
   program's first start; from then on the program says its folder itself. On the machine that
   runs the Site Manager, restore a folder a program has told of with `cloud_backup_restore`
   (above) and not with the Node's request once the cloud backup is on: only the Site Manager's
   own restore holds its copies until it is done.
5. **The media**: `cloud_backup_restore {do: "start", job: "library", machine, from, mode:
   "merge"}`, or the Node's `op: "start"`. `machine` is the new machine; `from` the lost one's
   folder (or its fingerprint, where the site knows it). The items of the copy's index are
   listed **at once**, before their files are here:
   - in the catalog, an item still to come has `coming`: `{files, owed_files, bytes,
     owed_bytes, fetching}` (null for any other); `{"coming": true}` lists only those. It has
     its name, size, kind, tags and folder. Fetching or playing it is refused with `coming: the item's
     files are still being restored`. It is in its sets once it is here;
   - **a progress bar under each**: `(bytes - owed_bytes) / bytes`. `owed_bytes` falls while a
     file is on its way, at most about twice a second, whatever the kind of destination;
     `fetching` is true for the item whose file is on its way now, false for those waiting.
     A file that was cut is fetched from its beginning: `owed_bytes` goes up again by what had
     come of it. (An item of 0 bytes has `bytes` 0.) The steps are **not** told on the change
     feed: ask the catalog with `{"coming": true}` about once a second while the restore runs
     and something shows them. For the file on its way alone, the restore state's
     `running.now` is enough; a machine's, through the Site Manager's status, is up to about
     3 s old;
   - on the change feed it is `added` when it is listed, and `changed` when its files are in: an
     item as any other from then on (within about 2 s);
   - items whose files didn't come (the restore stopped, or a file failed) are `removed` from
     the list at its end; run it again to go on.
   - `restore/first {items: [ids], machine?}` (the Node's `op: "first"`) fetches those items
     next, in that order, with what is attached to them; the file on its way is finished first.
     A second call takes the place of the first. Ids the library doesn't know are an error that
     names them, and change nothing. Without `machine`: the library served with the Site
     Manager.
6. **The machine's folder in the destination**: a machine that joins has a new identity, so it
   would copy into a new folder. `restore/adopt_machine {old_folder, machine}` gives it the lost
   one's; `machine` is its fingerprint, folder or name (none: the Site Manager itself). The
   answer: `{ok, machine, folder, was}`. Refused while the lost machine is connected. Do it once
   the media restore has **ended whole** (`owed` files are held back from the copy, but a
   machine that has restored nothing yet has nothing to copy). Once the new machine copies
   into that folder its own index takes the lost one's place, and the old one is kept in
   `removed` for `keep_days` days only. The copy's archived items (`archived` in the preview
   and in `done`) are in the new machine's list by then, as archived items.

Errors are a sentence, starting with the field it is about where there is one (`from:`, `to:`,
`remote:`, `machine:`, `as_of:`, `passphrase:`). One job runs at a time on each machine: a call
while a list, look, restore, fetch or check runs there is refused and says which.

Sending a media file to another machine (§N.25): `<media_send to="FP|NAME" path="…"
| file="NAME" replace="true"/>` answers `<ok to offer/>` (`offer`: the transfer's id).
*Added 2026-11-26:* `replace="true"` replaces a finished file of the same name on the
receiving machine once the new one is whole and its SHA-256 checked (without it: kept
beside it as "NAME (2).EXT"); a receiver from before Beta14 refuses such an offer. The
sender's `<media>` transfer (`way="out"`, by `offer`) goes `offered` → `sent` (the
receiver fetched it all, `done` = `size`) or `failed: …`; the receiving machine's own
(`way="in"`): `receiving` → `received` or `failed: …`.

Media files in-process (`idn_ffmpeg::media`, rustdoc): `probe` (*added 2026-11-26:*
`VideoInfo::avg_frame_rate`, `base_frame_rate`, `variable_frame_rate`, `field_order`,
`interlaced`, `bit_rate`; `MediaInfo::bit_rate`), `thumbnail`, `VideoReader`,
`AudioReader`, and *new* `convert(input, output, &ConvertConfig, &ffmpeg, progress,
&cancel)`: an MP4 of H.264 (or HEVC) 8-bit 4:2:0 at a constant rate (the source's as a
common rate, or `frame_rate`), deinterlaced where interlaced, turned upright, fitted in
`max_size`, AAC stereo at `audio_rate` (48 kHz); the GPU's encoder where there is one,
else the CPU's; progress about four times a second, `cancel` stops it (an `Interrupted`
error); written as `OUTPUT.part` and renamed when whole (removed when it can't be); at a
low priority on a thread of its own, `progress` called on the caller's. `ConvertResult`
says the encoder, size, rate, frames repeated, dropped and deinterlaced, and `notes`
(HDR made SDR without tone mapping, alpha left out).

The programs' logs (§N.42): `GET /api/v1/logs` lists `{programs: [{app, file}]}` (each
program's newest log it told the Node of); `GET /api/v1/logs?app=NAME&lines=N` gives its
last lines (default 200, at most 2000). A host: `NodeCore::program_logs` /
`program_log_tail`.

### Embedding the Node in a product

A product that ships no separate IDN Node (its server, its display program) runs the
Node in its own process. It is the machine's Node then: site identity and enrollment,
keys, the site clock, routes, the Site Manager's settings, and the endpoint IDN's other
programs (the OBS plugin, `idn` tools) connect to.

```rust
use idn_node::host::{self, Config, Place};

if let Some(endpoint) = host::running_node() {
    // A Node runs here already (IDN's service, or another program hosting one):
    // be its client, don't start a second.
    let node = idn_open_protocol::node::Node::connect_to(&endpoint, "my-product")?;
} else {
    let place = Place {
        state: data_dir.join("idn-node"),
        endpoint: idn_open_protocol::node::system_endpoint(),
        system: true,
    };
    match host::start(Config::hosted(place)) {
        Ok(node) => { /* node.clock(), node.site_address(), node.site_status() */ }
        Err(e) if host::already_running(&e) => { /* started meanwhile: be its client */ }
        Err(e) => return Err(e),
    }
}
```

- **`Config::hosted(place)`:** no HTTP API (the product is the UI), no releases taken,
  the product's own stderr and panic hook. Change fields after: `panel: true` for the
  HTTP API (`panel_port`, `Some(0)`: any free port), `programs_dir` for IDN's programs,
  `product` (and `release_key`) for the product's releases: the Site Manager offers this
  machine that product's signed releases (`managed_by`, source `host`) and
  `host::on_host_release` installs them (called again, the new one takes its place). Without the API, `panel_token` is refused (`not_running`) and the status reports
  `panel_port` 0 and no LAN API, so the Site Manager offers no link to it.
- **The link in-process** (idn-link.md §L.9.1): `Config::hosted` runs the link to the Site
  Manager and the modules (`link: true`) with no local API (`local_api: None`): no port on
  29208, so nothing else on the machine can enrol it into another site. The product uses
  `node.link()` instead (blocking calls; from async code use `spawn_blocking`):
  `status()`, `enrol("IDNJ1-…")`, `leave()`, `send_message(type, payload)`,
  `send_values(&[Value])`, `request(type, payload, timeout)`, and
  `next_command(wait).await` for the Site Manager's commands (answer each with
  `answer(ok, payload)`). Set `local_api: Some(service::listen_default())` to also serve
  the machine's other programs.
- **Live streams over the link** (idn-link.md §L.9.3): `node.link().open_stream(service,
  class).await` opens a site service (a `LinkStream`, `AsyncRead + AsyncWrite`; `NotFound` no
  such service, `PermissionDenied` refused, `ConnectionRefused` its target unreachable; the
  error carries the other side's code too, `code::code_of`);
  `serve_streams(name, class, |Incoming { service, payload, stream }| …)` serves one the
  site opens (`class` as above) (`Incoming::from_machine()`: the machine a relayed stream comes from). Programs on the
  machine use the local API's WebSocket `GET /streams/{service}?class=realtime|normal|bulk`
  (the API token; `class` normal when left out, 400 for another word; binary messages
  carry the bytes; a text message `{"class": ...}` changes the class of the program's
  bytes after it, the site's side keeping its own, and is answered `{"class": NAME,
  "at": BYTES}`; another text message `{"error": "class: realtime, normal or bulk"}`). In `node.toml` (the machine's own files only, not pushed):
  `[[service]] name, target` (a loopback `host:port` the site may open),
  `[[forward]] listen, service` (a loopback listener; each TCP connection opens the
  service: a program talks plain HTTP to `127.0.0.1:29280` and the link carries it;
  any other address is refused) and `[streams] max` (64), `idle_s` (1800). Forwards
  restart when the settings change.
- **Large files over the link** (idn-link.md §L.9.2): `node.link().send_file(name,
  bytes)` and `send_file_path(path, name)` (copied into `<state>/files/out/` first)
  offer a file to the Site Manager; up to 64 KiB it goes inside its item, larger the Site
  Manager fetches it (resumed after drops) and the copy goes once it has it whole, or when
  the machine changes or leaves its site.
  Files the Site Manager offers (`POST /api/machines/{fp}/files`) are fetched into
  `<state>/files/in/`, checked, and kept until deleted: `files()`, `file_path(id)`,
  `delete_file(id)`, `file_events()` (a broadcast of each one as it arrives). Programs on
  the machine use the local API: `POST /files?name=` (the body streamed to disk; 413
  over `max_gb`, 507 when `files/` is full), `GET /files`, `GET /files/{id}` (HTTP
  ranges), `DELETE /files/{id}`; the local MQTT endpoint publishes `idn/local/file`
  `{id, name, size, sha256}` on arrival. In `node.toml` (the machine's own): `[files]
  max_gb` (16), `keep_gb` (50, all of `files/`; nothing deleted for room), `max_rate`
  (BYTES per second each way, e.g. `20000000` for 20 MB/s; none; below 64 KiB/s the log
  warns).
- **One Node a machine:** `running_node()` before starting; `start` refuses with an
  error `already_running(&e)` recognises (on its endpoint, checked before anything of
  the Node starts but its diagnostics: with `diagnostics: true` its log and panic hook
  are set up first). A Node this account may not reach (the service's socket, the
  product's user not in group `idn`) counts as running too: `start` refuses rather than
  take its endpoint. Never stop an installed `idn-node` service from a program; offer to
  remove it in the product's installer instead. Two programs of a product on one machine:
  the second is the first's client.
- **Its place:** the state folder may be the product's (`<data>/idn-node`). For IDN's
  other programs to find it, the endpoint is the machine's (`node::system_endpoint()`,
  `system: true`): on Linux `/run/idn-node/node.sock`, made 0660 for group `idn`. The
  product's systemd unit then has `RuntimeDirectory=idn-node` with
  `RuntimeDirectoryPreserve=yes` (without it systemd deletes `/run/idn-node`, and with it
  the socket of IDN's own `idn-node` service if one runs, whenever the product's unit
  stops; or make the folder with a `tmpfiles.d` entry instead), its user in group `idn`,
  and `AmbientCapabilities=CAP_NET_BIND_SERVICE` for the site clock's PTP ports 319/320
  (without it the clock moves to 10319/10320, which only IDN machines use). On Windows
  `\\.\pipe\idn-node` (remote clients refused): the product's service must run as
  LocalSystem for IDN's desktop programs to reach it (they take only a pipe SYSTEM owns);
  under any other account the pipe is that account's and SYSTEM's alone, and serves only
  that account's own programs. Any other endpoint works too; IDN's programs then need
  `IDN_NODE=<endpoint>`.
- **The handle:** `endpoint()`, `panel_port()` (the HTTP API's port; 0 without it), `clock()` (the site
  clock: state, lock, grandmaster, offset, mapping), `site_address()` (this machine's
  address as the site sees it), `site_status()`, `enrollment()` (the machine's current
  site membership, to secure the product's own senders and receivers with: the Node
  makes a new one whenever its membership starts again, so ask again rather than keep
  it), `token_check(engine)` (a `TokenCheck` that reads the current membership at every
  check, `.pinned()` for tokens for this machine alone), `stop()` (also on drop). The site
  clock also reaches `idn_open_protocol::node::clock` (`site_now`, `status`) in the
  process, so the product's own senders and receivers are on site time without
  connecting to itself (cleared when the Node stops: `site_now()` is `None` then); so do
  the machine's audio rate (`node::rate::machine`) and video settings
  (`node::video::machine`). Joining a site, as a standalone Node does: `set_site(Some("HOST[:PORT]"))` (or
  a site from `sites_found()`, `search_sites()` to look again), then
  `join_with_code("482 913")` with a code from its Site Manager; `site_status()` says the
  answer (`code_accepted`, `enrolled`, `wrong_code`, `code_expired`). `leave_site()`
  leaves it or cancels a join still waiting. `set_name("Vestry Desk")` names the machine
  and `set_settings(&json)` changes its other settings, as an administrator does in the
  panel (the panel's settings body, only the keys to change).
- **Several sites** (idn-node.md §N.43): the Node remembers every site it joins, one
  active at a time. `set_site` with another site's address joins that one and keeps the
  active one remembered (it no longer has to leave first); `set_site(None)` leaves every
  site inactive, still remembered. `sites()` lists them (`RememberedSite`: `slot`, `id`
  (the `site` of its tokens), `name`, `server`, `last_address`, `role` admin/member,
  `active`, `found`, `locked`, `revoked`, `damaged` (what was kept of it was damaged: its
  address, passphrase and settings are gone until the machine reaches it again), `joined`,
  `last_active`); `switch_site(which)` makes one active without asking it again (a slot, id or name); `forget_site(which)`
  deletes one not active. Each site's pushed settings apply only while it is active.
  The `site_switched` notice (`from`, `to`, `from_name`, `to_name`, `why`: `hand` or
  `auto`) and the notices `site_revoked` (once a revocation; once more with
  `over: true` when the site let the machine in again) and `too_many_sites` come through
  `notices_since`. When the active site is out of reach for two minutes and exactly one
  other remembered site's Site Manager is found on the network, the Node switches to it;
  `Config::auto_switch = Some(false)` stops that while the host runs (a server whose
  screens mustn't move mid-service). A client holding API keys from several sites picks
  the one for a machine with `trust::token::site_of(key)`.
  A product that finds an installed Node running (and so is its client, not its host)
  has the same through `node::Node`: `sites()`, `hold_site(reason)` (no switching by
  itself while this connection lasts; `release_site()`, or it ends when the product
  disconnects), and `notices_since(after)` for the notices.
- **Local pictures and sound** don't need the Node: a receiver on the same machine reads
  an output's shared-memory rings by itself (`machine/1`, `InputConfig::machine`, on by
  default), and in the same process takes it without any copy over a connection
  (`InputConfig::local`). The product's service user and the desktop user both in the
  `idn` group: rings both ways between them, read-write, on Linux and Windows
  (INTEGRATION.md §6, "On one machine").
- **The Node's services** (the site link, AES67, IDN Data, captions, the Site Manager,
  the Dante-compatible endpoint, OMT) are IDN's programs it starts from `programs_dir`
  when its settings turn them on; ship them with the product for those. Routers run in
  the Node itself. Not there when embedded: the HTTP API (unless turned on),
  the display service (unless its program is shipped), the session agent unless the
  product runs the Node as the machine's service on Windows (`Config::service = true`:
  the hosted Node then starts `idn-session` in every logged-on session, through the
  product's helper program when it set one, as the `idn-node` service does; otherwise a
  desktop session's `idn-session`, or `idn_node_support::session::Agent` in the
  product's own tray app).
- **One a process:** its log, crash reports and programs folder are process-wide.
- **Licences:** IDN's crates are MIT OR Apache-2.0 (the OBS plugin crate `idn-obs`, not in
  the Node or the release, GPL-2.0-or-later); NOTICE lists the copies (statime, quinn-proto, rubato). FFmpeg
  (LGPL, linked dynamically) comes in only through `idn-ffmpeg`. List the dependencies'
  licences in the product's notices (`cargo about`, `cargo deny`).

### A test site in one call

For a product's own tests, `idn-test-site` (a `[dev-dependencies]` crate, never in a
program) starts a Site Manager, Nodes joined to it and the media library in the test's
process, each on a port the system picks, in a folder of the site's own removed on drop
([media/idn-test-site/README.md](../media/idn-test-site/README.md)):

```rust
let site = idn_test_site::TestSite::builder("my-test").nodes(1).library(true).start()?;
let node = site.node(0); // in the site, connected, reporting
let program = idn_open_protocol::node::Node::connect_to(node.endpoint(), "my-program")?;
let token = site.token("desk", Some(node.fingerprint()), "control")?;
let catalog = site.library()?.catalog()?;
```

`start()` returns once the site is ready (polled, no fixed sleeps); a timeout says what
wasn't. The Nodes join only that Site Manager (their site address set before they start,
`auto_site` and the site clock off); nothing is announced on mDNS and the environment
isn't changed. `https_api()` gives the API's address and certificate to pin,
`admin_token()` the built-in administrator's token for it, `http_api()` (with
`.http_api(true)`) the link component's `/api/…` and its key, `member(name)` a
membership of the test's own. Several sites run side by side in one process.

## 7. IDN Data, listening, watching, Voice

- **IDN Data:** log in with the Node's one-time token (`Node::request(<data_panel/>)` →
  `t`, then `GET http://127.0.0.1:29212/?t=T` sets the session cookie), or show a site
  token (engine `data`); on the network, port 29221 (HTTPS) takes site tokens only. Then
  `GET /api/v1/state`, `library`, `thumb`, `proxy`, `audit`, `POST upload` and `POST
  /api/v1/<command>` (feeds, downloads, the library, sending to machines). It has no push
  channel. The state's `problems` has an `ffmpeg_not_found` (`program`: which one) for
  each of `ffmpeg` and `ffprobe` that is missing, and a download that failed for it has
  that as its `code`; so has the `404` of `thumb` for an item that has no thumbnail
  because of it (`{"ok": false, "error", "code": "ffmpeg_not_found"}`; an item that has
  none anyway: no `code`). Its library is the Node's media folder with the Node's index (the same
  lasting ids as `idn.library.*`): `thumb?id=`, `proxy?id=` and
  `lib_item`/`lib_move`/`lib_delete` take those ids; `GET proxy?id=` (and `HEAD`) is the
  item's preview copy (`video/mp4`) with byte ranges: a range asked for: `206` with `Content-Range`, at most
  8 MiB an answer; none: `200` with the whole copy, `416` for a range past its end, `404` when it has none;
  `lib_previews {on?, height?, kbps?}` → `{ok, previews}` changes the copies' settings;
  `lib_delete {id, confirm?, reason?}` puts the item in the trash and is
  refused while a program holds it in use unless `confirm` types back its file's name
  or id (`overridden` names the holders); `lib_move {id, folder, confirm?}` keeps the id
  and answers `{id, path}`; `lib_item` answers the item. Changes need the Node (without
  one they're refused).
- **Listening on phones:** `GET /api/v1/state` (`title`, `channels` with `listening`
  and `dropped` counts — listeners whose connection was lost, each a `listener_dropped`
  event —, `locked`, and `url`: this server's own address as the asker reached it —
  this machine's network address when asked on the machine itself — for the page to
  build its link and QR code from; no page is served there); `POST /whep/CHANNEL`
  (WHEP: an SDP offer, `201` with the answer and `Location`), `DELETE /whep/session/ID`.
- **Watching:** the same at 29218 with any source (`POST /whep/SOURCE`; its state:
  `sources`, `watching`, `locked`).
- **From a page on another origin** (e.g. a host application's own server): with no password, both
  answer CORS on `/whep/*`, `/api/v1/state` and `/api/v1/report` — the `OPTIONS`
  preflight, `Access-Control-Allow-Origin` (the request's `Origin`), `-Methods` (GET,
  POST, DELETE, OPTIONS), `-Headers` (Content-Type), `-Expose-Headers` (Location). With
  a password (its login a cookie of that server's): same-origin only, no CORS.
- **Voice:** its API under `/voice/api/…` and `/voice/ws` (spec
  `spec/extensions/idn-voice.md`). A
  sign-in link (`/voice/api/link/TOKEN`) sets the session cookie and answers `{ok, user}`
  (a Site Manager that serves Voice's web client redirects to it instead).
  Handsets (radios, phone apps: enrolment with a code or a credential at once, Bearer
  sign-in, the certificate's fingerprint to pin), drivers put on handsets by the site's
  program, SOS, resume after a dropped link, and every WebSocket message with its
  fields: [VOICE-CLIENT.md](VOICE-CLIENT.md). Every Voice timing is a site setting
  (`POST /voice/api/settings`, only the fields to change). Voice and text messages can each
  be switched off, for the site too while it runs (`voice_on`, `messaging_on` there;
  `Handle::set_voice_features`, the Node.js binding's `setFeatures`). App data (`data_on`,
  the same calls) goes between a person's app and the program that embeds the Site Manager:
  its notices (`voice.data`, `voice.session`) come on the event stream of an endpoint, or of
  a whole Site Manager's link component, and the program uses `answerData`, `sendData` and
  `voiceSessions`, or an endpoint's three HTTP routes (§5, "App data on Voice's connection").
  At most once, nothing stored ([HOSTING.md](HOSTING.md), "App data on Voice's connection").

## 8. MQTT

The Site Manager's broker (port 1883, logins it holds): `idn/site/…` (machines, events)
and Voice's `idn/site/voice/…`, all of it published by the Site Manager for clients to
read. IDN acts on nothing published there — the engines (switcher, desk) and Voice have
no MQTT commands: outside software (Node-RED, an application, …) reads the broker and calls the
API. Each machine has a topic of its own: a name with nothing a level can keep, or one
two machines share, takes part of the machine's fingerprint (`booth-2-ff99ee`,
idn-site-manager.md §SM.6). A machine keeps its topic when it is renamed, when the Site
Manager starts again and whichever way it connects; `idn/site/machines` gives each machine's `name` beside its `topic`.

The broker's logins for clients on other computers are changed with one command
(admins; audited, the password left out), with the link component or without it
(`--no-link`): `POST /api/v1/mqtt_user {username, password}` adds or changes one,
`{username, remove: true}` removes one (404 when there is none); the status's
`mqtt.users` lists them (administrators only). `POST /api/v1/mqtt {on?, listen?}` turns
the broker on and off. (The `/api/mqtt-users` paths are gone.)

**A login reads everything on the broker.** There are no limits by topic: any login can
subscribe to all of `idn/site/…`, and so to `idn/site/voice/#`, which carries who is on, who
talks to whom, each SOS with its position, and the text of every message in a Voice channel,
with the driver's `conversation` and `conversation_name` in a dispatch line, whose drivers
are kept from each other in Voice itself (VOICE-CLIENT.md §4.4). Make a login only for a
program that may read all of that.

While the broker can't save a session that outlives its connection (its disk is full), a
SUBSCRIBE of that session is refused (reason 0x80, in MQTT 3.1.1 too) and changes nothing:
check the SUBACK, and subscribe again later.

## 9. The display service

One per computer (idn-display.md §D.8): each screen of the computer shows a **feed** (a
source, or a routing source it follows), set through this API; a host application provides
its UI. The Node runs it in the desktop session when `apps.display` is on (`idn-node set
apps-display=on`; by hand `idn display --service`). For each screen given a feed it runs
an `idn-display` full screen on that screen; screens with no feed keep the desktop.

- **Where:** `http://127.0.0.1:29222/api/v1/` on this computer (open, audited as
  `local`); on the network `https://HOST:29223/api/v1/` once the computer is in a site,
  **site tokens only** (engine `display`; a `read` token reads and is refused changes).
  Changes carry `X-IDN-Display: 1`.
- **HTTP `GET`:** `state` (`?after=VERSION`), `schema`, `audit`, `stats`, `events`,
  `thumbnail?screen=N|NAME&width=W` (a JPEG of what the screen shows now, overlays and
  fallback included; width 16–1920, default 480; 404 for a screen showing nothing).
- **State:** `{service, version, build, machine, error, screens: [{id, name, number,
  connected, width, height, refresh_hz, x, y, feed, routed_to, running, error,
  identify, adapter, status: {state, showing, reason, attempts, gave_up, for_s},
  stats, settings, label, feed_by, feed_at, test_pattern, dropped_last_min, modes, tv}],
  problems, sound_cards, lan: {on, available}}`.
  - `tv`: the screen's TV over HDMI-CEC, `{power, volume?, muted?, error?}` (`power`:
    `on`, `standby`, `turning_on`, `turning_off`, or null when it didn't answer;
    `volume` 0–100 and `muted` only where the TV says them: many TVs answer only while
    their own speakers play, some never, and that is not an error), asked every 10 s
    and 2 s after a `tv` command; missing where no HDMI-CEC adapter is the screen's (see
    `tv` below).
  - `label`: the screen's name for people (`label`); `feed_by` / `feed_at`: who set the
    feed (as the audit says them) and when. `modes`: `[{width, height, refresh_hz}]` the
    screen offers. `dropped_last_min`: pictures dropped over the last minute.
  - `sound_cards`: `[{name, id, default, channels}]` that play (null until listed; again
    each minute); `settings.audio.device` takes a `name`.
  - `problems` (as §5) add `screen_smaller` (info: the feed is larger than the screen's
    mode, shown smaller; not for a wall) and `dropping` (warning: 60 or more pictures
    dropped in the last minute) and `card_lost` (warning, `{screen, device, error}`: the
    screen's sound card isn't open, so it is silent; gone once the card is).
  - `id`: the screen's name as the desktop gives it (`DP-2`, `\\.\DISPLAY1`); settings
    are kept by it. `number`: from 1, in the desktop's order. A screen saved but not
    plugged in is listed with `connected: false`.
  - `status.state`: `idle` (no feed), `connecting` (a new feed; the picture before it
    held), `playing`, `hidden` (an Android display whose app is in the background: the
    feed comes and its sound plays, but nothing is on the screen; `showing` is `black`),
    `lost` (the last picture held), `fallback`. `showing`: `feed`,
    `last`, `logo`, `black`, `slideshow`. `reason`: why it lost the feed or shows the
    fallback (`gave up after N attempts` once the cap is reached). `attempts`: attempts
    to reach the feed again since it was lost.
  - `stats`: `bitrate_kbps`, `received`, `shown`, `dropped`, `late`, `fps`, `decode`
    (`gpu`|`cpu`), `source_size` and `screen_size` (`[w, h]`), `frame_rate`,
    `transport` (`squic`, `quic`, `tcp`, `udp`, `multicast`, `machine`, …),
    `encrypted`, `site_trust`, `reconnects`, `decode_errors` (pictures that failed to
    decode since the feed was set), `sync` (`{group, mode, delay_ms, late}` on a wall),
    `sound` (`{by_time, latency_ms, late_ms, lock, cost}` while it plays sound: whether
    by the site's time, whether its lane is locked to the source, and what the lane
    costs, as the desk's lanes say it (§4)), `sound_card` (`{device, state, error?}` when
    one is set: `state` `open`, `lost` (it stopped taking sound) or `missing` (it couldn't
    be opened: an HDMI output or a USB card not there yet); one that isn't open is tried
    again after 3 s, then less and less often, up to every minute), `pictures`
    (`{by_time, refresh_ms, early, on_time, late, skipped, mean_ms, worst_ms}` on a
    wall: whether each picture is shown at the refresh nearest its moment (a screen
    driven directly; `IDN_DISPLAY_BY_TIME=0` turns it off), the refresh period measured,
    and how far each picture's refresh was from its moment, against half a refresh).
- **Commands** (`POST /api/v1/<command>`, the push channel, `GET /api/v1/schema`):
  - `feed {screen, source}`: `screen` a number or an `id`; `source` `HOST (name)`, a
    routing source (the screen follows wherever it is switched; the state's
    `routed_to` says where, null while the feed is lost), or `address:port`; `""`:
    nothing (the screen goes back to the desktop). The picture on the screen
    stays until the new feed's first picture: no black between, and the screen's window and process stay.
  - `settings {screen, rotation?, overscan?, fit?, audio?, fallback?, wall?, mode?,
    idle?, cec?, decode_limit?}`: the fields given (each of `audio`, `fallback`, `wall` as
    a whole):
    - `decode_limit` (Android displays; desktop displays ignore it): the most the
      device's decoder is asked to take: `auto` (no more than the screen's size, then
      stepped down while the device can't keep up), `none`, or a limit (`2160p30`,
      `1080p60`); `""`: the app's own choice. The screen's status says the limit in force
      (`stats.decode_limit {limit, why, since}`); `docs/ANDROID.md`, "Keeping up".
    - `cec`: the HDMI-CEC adapter the screen's TV is reached by: `auto` or `""`
      (default: the adapter on the screen's connector, or the computer's only one when it
      has one screen), `off`, or a device (`/dev/cec0`) for a USB adapter or a
      connector the adapter doesn't name.
    - `mode {width, height, refresh_hz}` (one of the screen's `modes`; the nearest
      refresh at that size) or `null` (the desktop's): the screen taken whole in that
      mode while it shows (Windows, X11, macOS; a Wayland desktop keeps its own mode).
    - `idle`: `desktop` (default: a screen with no feed shows the desktop) or
      `fallback` (its logo or slideshow instead: never the desktop).
    - `rotation`: 0, 90, 180, 270 (clockwise); `overscan`: 0–20 (% of each edge the
      screen hides; the picture is kept inside the rest); `fit`: `fit` (default),
      `fill` (edges cut), `stretch`.
    - `audio {device, channels, volume_db, mute}`: `device` a sound card (`""`: the
      system's; null: no sound), `channels` the feed's channels on the card's first
      outputs (default `[0, 1]`, at most 8), `volume_db` −60 to +12.
    - `fallback {after_s, show, logo, slideshow, slide_s, reconnect_cap}`: when the feed
      goes, the last picture is held `after_s` (default 5), then `show`: `logo`
      (default), `last`, `black` or `slideshow`. `logo`: a PNG or JPEG in the
      computer's media folder or the service's folder (empty: the site's, `logo.png` or
      `logo.jpg` at the media folder's top, else black); `slideshow`: a folder there,
      each picture `slide_s` (default 8). `reconnect_cap`: attempts before giving up
      (0, the default: never). The feed's pictures coming back end the fallback at once.
    - `wall {rows, cols, row, col, bezel_mm: {h, v}, screen_mm: {w, h}, group?}` (or
      `null`): this screen's tile of a wall (row and column from 0). The picture is
      placed over the whole wall (`fit` applies to the wall) and this screen shows its
      part; `bezel_mm` (needs `screen_mm`, the picture area of one screen) leaves out
      the part behind the bezels so lines run straight across. The wall's screens
      present each picture together (`sync/1`, group `wall:FEED` unless `group` is
      given; up to a refresh apart without genlock).
  - `identify {screen | "all", seconds?}`: the screen's number, name and feed, large,
    for `seconds` (default 5).
  - `forget {screen}`: drops a screen's saved feed and settings.
  - `label {screen, label}`: its name for people (at most 60 characters; `""`: none);
    shown on identify above its own name, with the computer's name and addresses.
  - `test_pattern {screen | "all", on, seconds?}`: colour bars, a grey ramp, the edges
    and the centre over the whole screen, for `seconds` (1–3600) or until `on: false`;
    `status.showing` is `test_pattern` meanwhile.
  - `restart {screen}`: the screen's process started again (feed and settings kept);
    event `restarted`.
  - `lan {on}`: the API on the network on or off (kept across restarts); off, the
    network port answers 503; on this computer it stays open.
  - `tv {screen, power?, input?, volume?, steps?, mute?}`: the screen's TV over
    HDMI-CEC. `power`: `on` or `standby`; `input: true` turns it on and switches it to
    this computer. `volume`: `up` or `down`, the remote's volume key pressed `steps`
    times (1–20, default 1; only with `volume`); `mute`: `true`, `false` or `"toggle"`
    (the remote's mute key; for `true` or `false` the TV, then a sound bar or receiver
    on it, is asked first and the key pressed only when it differs; where neither says
    the sound, the remote's Mute Function or Restore Volume Function key sets it). At least one of them; `standby` with `input`, `volume` or `mute`
    is refused (a TV in standby takes no keys). Several are asked in order: power and
    input, then the volume, then the mute; the first the TV didn't take ends it.
    Answered `{screen, asked?, volume?, steps?, mute?}` (`asked`: `on`, `input` or
    `standby`, when a power or input was given) once the TV took the messages; 400 with
    why otherwise (no HDMI-CEC on this computer, none for the screen, no TV on the
    output, the TV not answering). There is no
    volume set to a number (HDMI-CEC 1.4 has no such message): step it and read the
    state's `volume`. The keys go to the TV; one that plays through a sound bar or
    receiver passes them on. Linux only, with a CEC adapter (a graphics card's own or a
    USB one; the service's user in the `video` group); an adapter with no address takes
    one as a player named `IDN Display`. Windows and macOS have none; Android leaves
    HDMI-CEC to system apps. A program of your own on the TV's computer can do the same
    without the service: the `idn-cec` library (docs/HOSTING.md).
- **Push channel** (`GET /api/v1/events`): `{"type": "state", …}` on every change (not
  the figures); typed events `{"type": "event", "event", "screen", "at", …}`:
  - `lost {feed, reason}`; `reconnecting {feed, attempt, reason}` for each new attempt;
  - `fallback {feed, show, reason, gave_up}`; `recovered {feed, after_s}`;
  - `hidden {feed}`: the feed comes, but the app showing it is in the background (Android
    displays); `shown {feed}`: it is on the screen again;
  - `playing {feed}` (a new feed's first picture); `format {feed, from, to}` (the
    feed's size or frame rate changed, each `{size, frame_rate}`); `routed {feed, to}`;
  - `screens {added, removed}`; `stopped {error}` (the screen's process ended; started
    again after 3 s).
  - `tv {power?, was?, volume?, muted?}`: the TV's power, volume or mute changed from
    one known value to another, with the fields that changed (`power` and `was`
    together); `tv_asked {ask?, volume?, steps?, mute?}` after a `tv` command (`ask`:
    `on`, `input` or `standby`).

  After `{"subscribe": ["stats"]}`: `{"type": "stats", "screens": [{id, stats, for_s}]}`
  each second; `["audit"]` as the other engines.
- **The screens' own processes:** `idn-display --commands --screen NAME` takes JSON
  lines on its standard input (`{"t": "feed"|"settings"|"identify"|"thumbnail", …}`)
  and answers on its standard output (`ready`, `status`, `thumbnail`); the service
  speaks it, a host needs only the HTTP API.
- **Display power** over DDC-CI (a monitor's own control line) isn't in it; HDMI-CEC
  is (`tv`).
