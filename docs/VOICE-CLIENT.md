# IDN Voice: the client protocol

For developers of Voice clients: a handset app (such as an Android app for the Inrico
B01), a console, a program. Everything here is what the server (`core/idn-voice`:
`http.rs`, `http/handsets.rs`, `http/people.rs`, `ws.rs`, `link.rs`, `session.rs`, `hub.rs` and `hub/`)
does; the design is spec/extensions/idn-voice.md (§V.8 the protocol, §V.13 handsets and
drivers, §V.14 Voice over IDN's link).

**Handsets: IDN's link (QUIC, §12) first, the WebSocket (§4) as the fallback.** Both
carry the same messages and the same session; QUIC keeps the connection when the phone
moves between Wi-Fi and cellular.

**Native apps: use the client library.** `core/idn-voice-client` is this protocol as a
library (Rust, with a C ABI for JNI and Swift: `include/idn_voice_client.h`): QUIC first,
the WebSocket as the fallback and the move back to QUIC, resume with `have`, Opus coding
(24 kbit/s, FEC; 20 or 10 ms frames, the talk's `frame_ms`), a jitter buffer per talker, concealment and mixing, every
timing from `hello`, and talk through dead zones: while the link is down the microphone's
packets are held (`hold_mic_s`, 30 s) and kept after sending until a `pong` confirms
them; after the resume the talk is started again and they go first, in order, at 4× real
time (listeners hear the held speech in full, late, as a burst their jitter buffers
catch up on; at worst about a second twice after a silent drop). The same when the server
ends a talk with "no sound" through a dead zone the QUIC connection survives; the app
keeps recording through `talk` off "link lost"/"no sound" while the button is held. The
app's other commands are kept until confirmed and sent again after a drop too, within
limits the app can set: one that waited longer than `hold_cmd_s` (30 s; a message
`hold_message_s`, 600 s; an SOS `hold_sos_s`, 3600 s) is dropped, not sent late, and
past `hold_cmds` (100) waiting the oldest goes, an SOS only when no other is left. Joins
and leaves are never dropped, and they and what is sent already don't count. The app gets an `error` event for each one dropped. What
`hello` says of the link is believed only over a pinned connection. The app gives it the
enrolment answer and the credential, pushes
microphone PCM and pulls speaker PCM (48 kHz mono), and gets events as JSON. App data
(small texts between the app and the site's program) goes by its `request_data`, at most
once, and comes as `data` events. An app that ran again after a sleep says so (`awake`), and
the link is checked and made again at once if it died meanwhile. It is the
recommended way for every native client (an Android app links it through JNI);
its README covers the threads, the C API and building for Android. What follows is for
clients that speak the protocol themselves; the library does all of it.

## 1. Where the server is

One IDN Site Manager serves Voice (spec/extensions/idn-site-manager.md §SM.12):

| Where | Base URL (`BASE` below) | WebSocket |
|---|---|---|
| On the site's network | `https://HOST:29203/voice` (`IDN_VOICE_HTTPS`; its own self-signed certificate) | `wss://HOST:29203/voice/ws` |
| Through the site's tunnel | `https://NAME/voice` (the tunnel's certificate, from a public authority) | `wss://NAME/voice/ws` |
| Plain HTTP on the link's port | `http://HOST:8080/voice`: site users' sign-in (cookie, login) and guests only; a handset's or person's credential and a site token get 403 unless the site turned `plain_handsets` on | `ws://HOST:8080/voice/ws` (same rule) |

Voice may run in a program of its own beside the Site Manager (`idn-voice-server`,
[its README](../core/idn-voice-server/README.md)). Then it has ports of its own (HTTPS and the
link, 29203 by default), as the Site Manager's `GET /api/v1/voice` says. `/voice` on the link's
port and through the tunnel is passed on to it: `not_reached` (503) while the Voice server doesn't
answer. While the Site Manager is away for a moment, sessions on Voice's own ports, handsets and
site tokens go on (a connection through the Site Manager's address ends with it: connect again, at
Voice's own first); signing in with a name and password is refused with `site_away` (503): keep the
credential and try again. `busy` (503) to a sign-in is the same: whose it is couldn't be asked in
time. Only `not_signed_in` says that a credential is no good.

IDN's link (QUIC, §12) is on the site's door, UDP **29206** (the Site Manager's one
internet port, `IDN_QUIC`; idn-nat.md §NAT.6), beside the machines' link. Through a
tunnel there is no UDP: there the WebSocket is the way. A Site Manager without its link
(`--no-link`) has no door: no QUIC for Voice, handsets on the WebSocket. A handset is told its addresses at enrolment (§3: `urls`,
the one it enrolled through first; `link`, the QUIC ones) and in `hello` (`link.quic`).
Each QUIC address is a whole `HOST:PORT`: dial it at its own port, which may not be the
door's (`link.quic.port`) where the door is forwarded from another port.

Errors over HTTP are `{"ok": false, "error": "why", "code": "bad_request"}`
(`Content-Type: application/json`, the format of every IDN program's API). `code` is one
word of a closed list ("Refusal codes" in MEDIA-API.md): act on it and show `error`. The
statuses: 400 (a bad request), 401 (sign in, or a credential that isn't one), 403 (not
allowed), 404 (no such thing), 408 (the body wasn't whole within 30 s), 409 (not as things
are now), 413 (a body over 2 MiB, or a thing too large), 422 (a JSON
body with a field missing or of the wrong kind; `bad_request`, as 400 is), 429 (too many
tries, wait a minute; or, with the code `busy`, an export while another is made) or 5xx (a
failure, or something this server doesn't have). A change to a channel, handset, driver,
person or the settings that the site's store didn't take is a 500, `internal`: nothing has
changed, unless `error` says what has, so ask again. Every administrators' route asks for
the sign-in before it reads the body. Every request that changes something needs the header
`X-IDN-Voice: 1` or an `Authorization` header (a browser page of another site can send
neither); without it the answer is 403, signed in or not.

## 2. Signing in

- **A handset**: `Authorization: Bearer idnv1.<handset id>.<secret>` on the WebSocket
  upgrade and on HTTP, **over HTTPS only**. Never put it in a URL. Over plain HTTP (the
  Site Manager's port 8080) it is refused with 403 "handsets only over HTTPS", unless it
  came through the site's tunnel or the site turned `plain_handsets` on. A handset is
  never an administrator: every administrators' route answers it 401.
- **Who a handset is**: its **key**, `driver:<driver id>` (a driver assigned) or
  `handset:<handset id>`, given in `hello.me.key` and presence. Its name is only shown:
  two drivers may share one, and one may be named like a site user without being them.
  Call or message a handset by its key; a site user by their name.
- **A site user**: the Site Manager's session cookie, or Voice's own login
  (`POST BASE/api/login {"user", "password"}` → cookie `idn_voice`, 12 hours or
  `IDN_LOGIN_HOURS`; five wrong passwords a minute per address). Voice checks four
  passwords at once, sign-ins' and channels' together; one that gets no turn within 10 s is
  refused as `busy` (a sign-in: 503 with `Retry-After: 1`) and not counted as wrong: try
  again in a moment. So is a sign-in whose check failed to run, or whose password couldn't be
  checked because the site's users or its password couldn't be read. More right passwords at once
  from one address than its limit wait for each other within the same 10 s, 32 at most.
  A session lasts as long as the login it was opened with: once that is logged out or past
  its time (checked every 5 s) the server ends it with `bye` (`your sign-in expired`). Sign
  in again, then connect.
  `POST BASE/api/logout` (with `X-IDN-Voice: 1`) ends Voice's own login and clears its
  cookie; the answer is `{}`. It doesn't end a Site Manager session.
- **A program**: the Site Manager's API key (`IDN_API_KEY`, or a named key, §SM.13.1)
  as `Authorization: Bearer KEY`: an administrator. Its key and name are `key:link`, a named
  key's `key:ID` (its id). Its session is one of a signed-in person for app data (§4.5): it
  can send, is listed among the sessions, and is pushed to by that key.
- **An app as a site user**: a Site Manager site token for Voice, from
  `POST /api/v1/token {"aud": {"engine": "app:voice"}, "scope": "read"}` on the Site
  Manager (signed in as the user; on the link's HTTP port `POST /api/token` with the
  user's `app:site-manager` access token), as `Authorization: Bearer idn1.…` on the
  WebSocket upgrade or as the link's `auth` `credential` (§12). The session is that
  user with their role now, capped by the token's scope: `read` signs in a viewer;
  `control` (operators and administrators may have it for `app:voice`) the user's own
  role. A name that is no site user (one a host program issued the token for, such as
  `phone:alice`) signs in as a viewer (`read`) or an operator (`control`), never an
  administrator. So an operator in a channel for operators, or an administrator who
  must hear a talkback channel's members, asks for `"scope": "control"`. Like a
  handset's credential, a site token is taken only over HTTPS (Voice's own port, or the
  site's tunnel) or on IDN's link (QUIC, §12): over plain HTTP it is refused with 403
  (unless the site turned `plain_handsets` on), and it
  is never taken on Voice's REST routes (`BASE/api/…`), only on the WebSocket upgrade
  and the link's `auth`. Don't send it to a plain `http://`/`ws://` address on the
  network at all: idn-voice-client leaves such addresses out unless its configuration
  says `"allow_plain": true`. The token is checked again every 5 s: once it expires or
  is withdrawn (or the user is removed) the session ends with `bye` "your sign-in token
  expired or was withdrawn"; get a new token (they live 12 hours at most) and connect
  again before then.
- **A person the site's program signs in** (its own dispatcher in a browser, a driver
  on a shared tablet; §5): the credential `POST BASE/api/person` gave the program,
  `idnp1.<id part>.<secret>`, as a handset's: `Authorization: Bearer idnp1.…` on the
  WebSocket upgrade, the link's `auth` `credential` (§12), or the first message (below).
  **Over HTTPS only**, as a handset's (403 "handsets only over HTTPS" otherwise). Its key
  is `person:<id>` (the program's id), given in `hello.me.key` and presence; its name is
  the one the program gave, only shown. It is never a site user (a channel's `user` entry
  never names one, whatever its name) and never an administrator: Voice's REST routes
  don't take its credential, but `GET BASE/api/me`. It works until the program withdraws
  it, gives the person again with a new one, or its time passes (`ttl_s`, 12 hours by
  default); then its sessions end with `bye` "your sign-in was withdrawn", "your sign-in
  was replaced" or "your sign-in expired" and it is refused. A person may be signed in on
  several devices at once (each its own session); a person's session never resumes:
  connect again.
- **Signing in by the first message** (a browser can't set a header on a WebSocket, and
  a credential never goes in a URL): `GET BASE/ws?auth=first`, then within 10 s the
  first text message `{"t": "auth", "credential": "…"}` (a handset's also with `resume`
  and `have`, §6), taken as the link's `auth` is: a person's credential, a handset's, a
  site token, the API key. Refused, you get
  `{"t": "error", "what": "auth", "error": "why", "code": "…"}` (`code`: §4.2), then the
  socket is closed. Go by `code`, not by the text: `not_signed_in`: the credential isn't
  one, or is no longer good: don't try again with it. `bad_request`: the first message was
  something else, or none came in time. `not_allowed`: a credential that crosses HTTPS only,
  on a socket that didn't come by HTTPS.
  A credential that crosses HTTPS only is refused on a socket that didn't come by HTTPS
  (Voice's own port, the site's tunnel). At most `auth_waiting` (64) sockets wait to sign
  in at once, `auth_waiting_per_address` (8) from one address (IPv6 by /64; behind the
  site's tunnel, the client's own): one more is refused with 429 at the upgrade.
- **A guest**: `GET BASE/ws?guest=NAME` (Guest and password channels only). A name (a guest's,
  a channel's, a handset's, a person's) has no control characters, and none that turn the
  text's direction or show nothing.
- **From a web page**: a request with an `Origin` header that changes something, a guest's
  WebSocket and one signed in by its cookie are taken only from the site's own pages and from
  the origins the site lists: `IDN_VOICE_ORIGINS` (`https://app.example.com`, comma-separated),
  `VoiceConfig::origins`, or `Voice::set_origins` (a Site Manager's
  `Handle::set_voice_origins`, the Node.js binding's `setVoiceOrigins`) while Voice runs. Any other is refused with
  403 `a page of another site`. Without the header (an app, a handset, a program) nothing
  changes. A page whose `Origin` is `null` (opened from a file) can't be listed.

`GET BASE/api/me` → a handset: `{"name", "admin": false, "dispatch", "handset": {"id",
"name", "driver"}, "cert_sha256"}`; a person (its Bearer): `{"name", "admin": false,
"dispatch", "person": {"id", "name"}, "expires_ms"}`; a user `{"name", "admin",
"dispatch"}`; nobody `{"name": null}`.

## 3. Enrolment and the site's certificate

**The code.** An administrator (or the dispatch system) makes a handset and gets a one-time code, its
link and the link's QR code:

```
POST BASE/api/handsets            {"name": "Truck 12", "url": "https://192.168.1.5:29203/voice"}
→ {"handset": {…}, "code": "K7MPQ-2XHWD", "expires_ms": 1764230400000,
   "link": "https://192.168.1.5:29203/voice/api/enrol?code=K7MPQ2XHWD&fp=3F1A…(64 hex)&link=192.168.1.5:29206&link_fp=9C04…(64 hex)",
   "qr": "<svg …>"}
```

`url` (optional) is the address to put in the link; else the first of the server's
configured addresses (`IDN_VOICE_URLS`), else the one the request came by. One that can't be
an address (not `http(s)://…`, or with spaces, `?` or `#`) is refused with 400. `fp` is left
out where the server has no certificate of its own (§3.2). `link` (`HOST:PORT`,
comma-separated) and `link_fp` (64 hex digits) are where IDN's link is and its
certificate's SHA-256 (§12), left out where it isn't offered. The code: 10 characters by
default (the site's `code_length`, 10–16) from `23456789ABCDEFGHJKLMNPQRSTUVWXYZ`,
valid 24 h (`code_hours`), once. `POST BASE/api/handsets/{id or name}/code` (body optional:
`{"url"}`) makes a new one for an existing handset; enrolling with it replaces the
handset's credential.

**The app enrols** (no sign-in; from the QR code: everything before `/api/enrol` is
`BASE`):

```
POST BASE/api/enrol   {"code": "k7mpq-2xhwd", "device": "Inrico B01 / Android 9"}
→ 200 {"handset": {"id": "h4kq2x7ma", "name": "Truck 12"},
       "credential": "idnv1.h4kq2x7ma.n3…",
       "urls": ["https://192.168.1.5:29203/voice", "https://voice.example.com/voice"],
       "cert_sha256": "3F:1A:…",
       "link": ["192.168.1.5:29206", "voice.example.com:29206"],
       "link_cert_sha256": "9C:04:…",
       "link_server_name": "3f1a…(32 hex).site.idn" }
→ 403 {"ok": false, "code": "code_wrong", "error": "wrong or expired code"}
→ 429 {"ok": false, "code": "too_many", "error": "too many tries; wait a minute"}   (5 wrong a minute per address, IPv6 by /64; 60 for the whole site)
→ 403 {"ok": false, "code": "not_allowed", "error": "handsets only over HTTPS …"}       (plain HTTP)
```

The code is typed in any case, with or without the dash. Keep the credential in the
device's protected storage (Android Keystore-backed); it is shown once. An earlier
credential of that handset stops working and its sessions end.

**Provisioned by the dispatch system** (no code): `POST BASE/api/handsets {"name": "Truck 12",
"issue": "credential"}` (the API key) → `{"handset": {"id", "name"}, "credential",
"urls", "cert_sha256", "link", "link_cert_sha256", "link_server_name"}`; `POST BASE/api/handsets/{handset}/credential` gives an existing
handset a new one (the old one stops working at once).

### 3.2 Pinning the certificate

- `cert_sha256` (and the QR code's `fp`, the same 64 hex digits without colons) is the
  SHA-256 of the DER of the **leaf certificate** the Voice server presents. Check it on
  every TLS connection to that server, from the enrolment request itself on: compute
  SHA-256 over the server's first certificate and compare all 32 bytes; accept that
  certificate whatever its name or issuer (the Site Manager's is self-signed, on an
  address);
  refuse anything else, and say "the site's certificate changed: enrol again".
- The Site Manager's Voice port (29203) has its own self-signed certificate (made once,
  kept in the Site Manager's data, valid to 2046): pin it as above; its SHA-256 is in
  the Site Manager's log and the enrolment answer. Enrolled through the tunnel, the
  answer's `cert_sha256` is still that port's: pin it for the `urls` on the site's
  network, and check the tunnel's own (public authority) certificate the ordinary way.
- `cert_sha256: null` (a server with no certificate of its own, e.g. HTTPS turned off
  behind a tunnel): check certificates the ordinary way.
- **IDN's link** presents the same certificate as the Voice HTTPS port: one pin for
  both. `link_cert_sha256` (the QR code's `link_fp`) is that certificate's SHA-256, the
  same as `cert_sha256`; check it the same way on every QUIC connection. `hello`'s
  `link.quic.cert_sha256` repeats it (over the pinned connection), so an app enrolled
  before QUIC was offered learns it there. Without Voice's HTTPS port
  (`IDN_VOICE_HTTPS=off`, or an application's own endpoint, the Node.js binding's, which has none) QUIC
  is still served with that certificate: `cert_sha256` is then absent and
  `link_cert_sha256` (or `link.cert_sha256` in the Site Manager's answer about Voice)
  is the only pin, for QUIC alone.
- **The link's server name.** `link_server_name` (`hello`'s `link.quic.server_name`, the
  Site Manager's answer's `link.server_name`) is the name to send as the TLS server name
  (SNI) on IDN's link: the site's name, `<32 hex>.site.idn`. It names the site, it isn't
  checked against the certificate (the pin is). Absent where the server tells none.
- **When it changes**: today the certificate is made once (valid to 2046) and never
  renewed; it changes only if the Site Manager's files are lost (a site backup carries
  them). A changed certificate means enrolling again (a new code, or a new credential
  from the dispatch system), which pins the new one. There is no signed "certificate changed"
  message.

## 4. The control WebSocket

`GET BASE/ws` with the sign-in (§2), or `?auth=first` and the sign-in as the first
message (§2); `?resume=TOKEN&have=…` for a handset coming back (§6); `data_ack=1` and
`data_from=TOKEN` for a client that acknowledges app data (§4.5). JSON text messages each way, each an object with `t` (its type); sound as binary
messages (§7). A message to the server is 64 KiB at most; one from it, 4 MiB at most
(`history`, `missed`, a large site's `presence` or `hello` pass 64 KiB: allow for
them). The server never drops a JSON message; it sends waiting ones between sound
frames. A client 10,000 messages or 8 MB behind (a guest's: 2 MB; not reading) is closed with
`bye` "too far behind"; one that takes nothing for `link.idle_timeout_s` (30 s) is closed with no
`bye` (it couldn't read one). A handset resumes after either (§6).

### 4.1 Keep-alive

Send `{"t": "ping"}` every `link.ping_s` (10 s) from `hello`; the server answers
`{"t": "pong"}`. A session that sends nothing (text or sound) for `link.idle_timeout_s`
(30 s) is ended (a handset's waits for its resume, §6). Signing off on purpose: send
`{"t": "bye"}`, then close.

A `ping` with no `pong` is how a client sees that nothing it sends arrives, also while it
still hears the others. IDN's clients give up the connection, and resume, once a ping has
waited `link_connect_ms` (at least 2 s) with nothing heard from the server either, or three
times that whatever is heard; both counted from when what was sent ahead of the ping and
isn't yet confirmed is out at 32 kbit/s, each message with 60 bytes of framing besides its
own, and counted again from each `pong`. They ping every second while sound they sent is
unconfirmed.

### 4.2 Server → client

**`hello`** (first, and again when a handset's driver changes, a person is given again
with another name, roles, dispatch, default talk channel or direct-talk rules, or a
handset resumes):

```json
{"t": "hello", "sid": 17,
 "me": {"name": "Dan Smith", "user": true, "admin": false, "dispatch": false,
        "roles": ["driver"], "handset": {"id": "h4kq2x7ma", "name": "Truck 12"},
        "driver": {"id": "D1042", "name": "Dan Smith"}, "key": "driver:D1042",
        "talk_default": 3},
 "features": {"voice": true, "messaging": true, "data": true},
 "channels": [ {CHANNEL}, … ],
 "joined": [{"channel": 3, "may_talk": true}],
 "users": ["ann", "Dan Smith", "Handset Truck 7"],
 "settings": {"instant_from": "anyone"},
 "latency": "standard", "frame_ms": 20,
 "link": {"ping_s": 10, "idle_timeout_s": 30, "resume_s": 120,
          "jitter_start_ms": 200, "jitter_max_ms": 2000,
          "link_connect_ms": 3000, "link_retry_s": 60, "link_keepalive_ms": 5000,
          "data_max_bytes": 16384, "data_piece_bytes": 4096,
          "quic": {"port": 29206, "addrs": ["voice.example.com:29206"],
                   "cert_sha256": "9C:04:…",
                   "server_name": "3f1a…(32 hex).site.idn"}},
 "resume": "q3…", "resumed": false, "backlog": 0}
```

`latency` (`standard`, `low` or `datagram`) and `frame_ms` (20 or 10): how the site's
sound travels and the Opus frame length to encode (§7), the default: each channel's own
is in its entry (below), and an all-call, a call and a talk to a person use these. A
later `settings` message (§4.2's table) brings new values, taken for your next talk. `me.key`: who you are for calls and direct messages (a site user's name; a handset's
`driver:…` or `handset:…`). Sound always travels in the connection's own messages
(§7: on the WebSocket or IDN's link). `link.quic`: where IDN's link is (§12), `null` where it isn't offered; try
the host you reached the server by at `port` first, then `addrs`. `resume`, `resumed` (and `backlog` when resumed): handsets
only; keep the newest `resume` of every `hello`. `data_from`: only to a client that said
`data_ack` (§4.5). A second `hello`
replaces what the client knew of itself (identity, rights, channel list, `joined`).
`features`: whether voice and text messages are on for you on this site (§11, "Switches"),
each channel's own aside. With `voice` false make no audio and don't ask for the
microphone; with `messaging` false show no texts. `data`: whether app data (§4.5) is on for
the site. A `features` message brings a change.
`users` is empty for a guest. A handset without a driver is `"Handset NAME"` with the
role `handset`. A person's `me` has `"person": {"id", "name"}` (null for everyone else)
and `key` `person:<id>`; `handset` and `driver` null, no `resume`. `me.talk_default`: the id
of the channel the assignment names as its default talk channel (§5), where it is in it
and may talk there; else null (no assignment, none named, a name that is no channel).
It is only a hint for the client's talk button: the server talks nowhere by itself.
`settings`: the session's own (`instant_from`), or `{"instant_from", "instant_fixed":
true}` where its assignment sets who may talk to it straight away (§5): show it, don't
offer to change it.

**CHANNEL** (in `hello` and `channels`; only those the session may enter):

```json
{"id": 3, "name": "Dispatch", "description": "",
 "kind": "walkie", "half_duplex": true, "limit_s": 60,
 "access": "auth", "allow": [{"role": "dispatcher", "talk": true}],
 "record": true, "as_source": false, "talkback": false, "dispatch_line": false,
 "latency": "standard", "frame_ms": 20,
 "jitter_start_ms": 200, "jitter_max_ms": 2000,
 "may_talk": true, "needs_password": false, "voice": true, "messaging": true}
```

`voice` and `messaging`: whether each is on for you in this channel, every level counted
(the site's, the channel's, yours). `may_talk` is your right to talk there alone: a talk
needs `voice` too. A channel with `voice` false can still be joined, for its texts.

`latency` and `frame_ms`: the channel's mode in effect (its own, else the site's) and
the Opus frame length to encode a talk into it in; a talk there goes as datagrams on
the link (§12) only when `latency` is `datagram`.

`kind`: `walkie` (`half_duplex`, `limit_s`: a talk's limit in half duplex, 0 none) or
`iem` (`source`: `SOURCE`, or `SOURCE|ch=N` for its channels N and N+1; listen-only,
stereo). `access`: `guest`, `open`, `password`, `auth`
(`allow`: `user` or `role`, `talk`). Optional: `talk_source`, `store_forward_s`.
`jitter_*_ms`: what to use in this channel (its own, else the site's; the start
already lowered in the low-latency modes). `talkback`: members talk but hear nobody in
it (their talk goes to the desk through the channel's IDN source, and to administrators
who joined); talk into it, expect no sound back. `dispatch_line`: drivers and dispatch,
no driver hearing another (§4.4).
`needs_password`: send `password` with `join`.

| Message | Fields | When |
|---|---|---|
| `channels` | `channels` [CHANNEL], `talk_default` (as `hello.me`'s, as it is now) | the list changed, or what the session may do in it |
| `features` | `voice`, `messaging`, `data` | what is on for you changed (as `hello.features`); `channels` follows with each channel's. Turned off: your talk, calls and feeds have ended, or texts are no longer sent or read (take those shown away: they are kept, and in `history` once it is on again). You stay signed in and in your channels: turned on again, everything works at once |
| `presence` | `users` [site users' names], `handsets` [{`id`, `name`, `key`, `driver` {`id`, `name`} or null, `dispatch` (whether its driver, or the handset without one, has the dispatch permission), `state` `on`/`reconnecting`}], `people` [{`id`, `name`, `key`, `dispatch`}] (people the program signed in, each once however many sessions) | someone came or went, or the dispatch permission changed (signed-in sessions only) |
| `joined` | `channel`, `may_talk` | joined (also for a driver's assigned channels) |
| `left` | `channel`, `why`: `left`, `access changed`, `channel removed`, `your role changed`, `driver changed` | out of a channel (`driver changed` to a handset, `access changed` to a person whose assignment changed) |
| `rejoined` | `channels` [id] | a fresh handset connection took over its earlier session's channels |
| `members` | `channel`, `members` [name], `who` [{`name`, `key`, `dispatch`}]: the same sessions in the same order, `key` as in `talkers`, `dispatch` whether they have the dispatch permission; a guest is told the names alone (every `key` null, no `dispatch`) | a channel's members changed, or their names or dispatch permission (each tick, 250 ms) |
| `talkers` | `channel`, `talkers` [{`sid`, `name`, `key`}]: `key` who the talker is for good (a site user's name, a handset's `handset:<id>` or `driver:<id>`, as `presence` and `instant` give it), the same through a rename and apart from a namesake; null for a guest or a program, and every one when you are a guest | who talks there |
| `talking` | `on`, `n` (the talk start's number, as your `talk` gave it; present when talking goes off too), `latency` and `frame_ms` (on: the talk's mode and frame length, its channel's, else the site's; encode in this length if you guessed otherwise), `left_out` [{`channel`, `by`}] (on, an all-call with `dispatch_waits_for_dispatch` only: channels it doesn't reach, another dispatcher talking there), `why` (off): `released`, `replaced`, `time limit`, `too long`, `no sound`, `taken`, `left`, `access changed`, `your role changed`, `driver changed`, `talk switched off`, `link lost`, `driver left` (§4.4), `call ended` (your talk into a call: the call ended), `voice switched off`, `a new recording` | your own talk started or ended |
| `busy` | `channel`, `by` | half duplex: someone has the floor (you weren't sent); to a dispatcher only where another dispatcher has it and `dispatch_waits_for_dispatch` is on |
| `taken` | `channel`, `by` | dispatch took your floor (your talk ended) |
| `instant` | `from` (their key: answer with `talk {user: from}`), `name`, `on` | someone talks to you directly |
| `ring` | `call`, `from` (key), `name` | a call for you |
| `call` | `call`, `state` (`ringing`, `answered`, `answered elsewhere`, `ended`), `with` (the other's key), (ended) `why` (`hung up`, `declined`, `no answer`, `link lost`, `driver changed`, `access changed`, `voice switched off`), `missed` | a call's state |
| `message` | `message` {MESSAGE} | a text message for you |
| `history` | `to` {`channel`, `user`}, `messages` [MESSAGE] | answer to `history` (the newest 100) |
| `missed` | `transmissions` [TRANSMISSION] | answer to `missed` (200 at most) |
| `data_answer` | `id` (your request's), `status` (the program's own word), `payload` (a text; may be left out) | the site's program answered your `data` (§4.5) |
| `data` | `topic`, `payload` (a text) | pushed by the site's program (§4.5) |
| `data_part` | `n`, `i`, `of`, `s` | on the WebSocket: a piece of a long `data_answer` or `data` (§4.5) |
| `replay_end` | `id` | a replay's last frame was sent, or it was stopped: the session is another person now (a handset's new driver), may no longer hear the recording (a channel left, the dispatch permission lost), or is ending (sent before its `bye`). Once for each replay. A handset whose connection was lost, or that resumed on another, gets it after the `hello` of its resume (ask for the `replay` again to hear the rest); after a fresh `hello` (`resumed: false`) none comes for a replay of the session before: count it as over |
| `settings` | `settings` {`instant_from`} (with `instant_fixed`: true where the assignment sets it) | answer to `settings` |
| `settings` | `latency`, `frame_ms`, `link` {as `hello`'s} (no `settings` field) | the site's sound settings changed (then `channels` with each channel's mode and jitter in effect): the frame length from your next talk (a talk on keeps its own), whether it goes as datagrams and the `link` block's jitter settings at once |
| `users` | `all` [name] | the site's users (signed-in sessions) |
| `sos` | `sos` {SOS}, `realert` (true when sent again) | dispatch: an SOS (§9) |
| `sos_sent` | `id` | your SOS reached the server |
| `sos_ack` | `id`, `by`, `time_ms` | an SOS was acknowledged |
| `error` | `what` (the command), `error` (why, in words), `code` (why, as a word of the closed list: below), `ref` (the command's, where it had one), `channel` (a `join`'s) | a command refused |
| `bye` | `why` (e.g. `this handset was revoked`, `this handset expired`, `this handset connected again`, `resumed on another connection`, `your account was removed`, `too far behind`, `QUIC is off on this site`, `not an enrolled handset`, `your sign-in was withdrawn`, `your sign-in was replaced`, `your sign-in expired`) | the server ends the session |
| `pong` | | answer to `ping` |
| `link` | `link` {as `hello`'s `link`} | on the WebSocket: the site's `link` setting changed (§12 step 5) |

In a dispatch line (§4.4) `talkers`' entries, `talking`, `busy`, `taken`, MESSAGE and
TRANSMISSION have `conversation` and `conversation_name` too: the driver's key and name.

A `settings` message so comes in two shapes: the answer to yours, with the `settings`
object; and the site-wide one, sent to every session when the latency mode or the
link's timing changes, without it. Tell them apart by the field: a client must not
assume `m.settings` is there (read `latency`/`frame_ms`/`link` when it isn't).

Errors to commands come in the order the commands were sent: the server handles one
command at a time. Any command may carry a `ref`, a number or a text of at most 64 bytes:
the error that answers it has it too. (An answer that isn't an error has none.) App data's
errors are the exception: they come whenever the answer is known, and `ref` is the
request's `id` (§4.5).

An error's `code` is a word of the list HTTP answers use ("Refusal codes" in MEDIA-API.md);
act on it, and show `error`. Here: `turned_off` (voice or messaging is switched off, for the
site, the channel, you, or the person you call), `not_signed_in` (no session, or a sign-in
that isn't good), `not_allowed`, `not_found` (no such channel, person, call, recording or
SOS), `code_wrong` (a wrong channel password), `too_many` (the channel is full, too many
tries, texts, talk starts or calls in a minute, over 120 joins or twice the site's channels,
over 120 of `history`, `missed` and `users` together, a guest's 60, or over 30 replays),
`conflict` (someone who isn't on, a call
you aren't in), `busy` (a recording is playing already; a channel password that got no turn to be
checked: join again in a moment), `bad_request`, `not_running`,
`internal`.

**MESSAGE**: `{"seq", "conv": "c:3" (a channel) or "d:A\nB" (two people's keys,
sorted), "from", "text", "time_ms", "handset", "from_id"}` (`handset` only when a
handset sent it, `from_id` when a handset or a person did: `from` is then the name shown,
`from_id` its key). A guest gets names alone: no `from_id`, `handset_id` or `conversation`, in
a MESSAGE or a TRANSMISSION.
**TRANSMISSION**: `{"id", "channel" (or none: a call or instant talk), "to" [keys],
"from", "from_id", "start_ms", "end_ms", "frames", "handset"}`, and `cut_short: true` where
the recording's sound ends before the talk did (a full disk, the server killed during the
talk, a recording at its largest, 16 MB) or lacks a piece of it (a disk too slow); left out
otherwise; `end_ms` is where the sound ends. `missed` leaves out what is for administrators: its waveform,
where its sound lies in the site's bucket, and who protected it (`GET /api/recordings`,
§10, has them).

### 4.3 Client → server

The client library refuses a `talk` start whose target the server could not read (not
exactly one of: `channel` a number, `user` a text, `all` true, `call` a number; or
`channel` and `user` together, §4.4) instead of sending it.

| Message | Fields | Answer |
|---|---|---|
| `ping` | | `pong` |
| `join` | `channel`, `password` (password channels; five wrong a minute per address) | `members`, `joined`, `talkers`; or `error` (`wrong password`, `not allowed in this channel`, `the channel is full`, `no such channel`, `busy: try again in a moment`; `turned_off` only where voice and messaging are both off for you there) |
| `leave` | `channel` | `left` (also when you aren't in it) |
| `talk` | `on`: true with one target: `channel` (id), `user` (a key: instant talk), `all`: true (dispatch: every channel you may talk in), `call` (id), or `channel` with `user` (one driver of a dispatch line, §4.4); `n`: your number for this start (u32, nonzero, a new one each time you send a start, again after a reconnect too; wrapping past 0 to 1) | `talking`, or `busy`, or `error` (`you can't talk in this channel`: a listen-only channel too; `KEY takes calls only`; `not allowed to talk to them directly`: your assignment's `talk_to`, §5; `turned_off`) |
| `talk` | `on`: false | `talking` (`released`) |
| `call` | `user` (a key) | `call` (`ringing`); the callee gets `ring`; or `error` (`not allowed to call them`: your assignment's `call_to`, §5; `turned_off`) |
| `answer` | `call`, `accept` (default true) | `call` (`answered` / `ended`) |
| `hangup` | `call` | `call` (`ended`); or `error` (`not_found`: no such call of yours, or it ended meanwhile: nothing to show) |
| `message` | `channel` or `user` (a key), or both (§4.4), `text` (1–2,000 characters; 30 a minute) | `message` to everyone it is for; or `error` (`turned_off`) |
| `history` | `channel` or `user` (a key), or both (§4.4) | `history`; or `error` (`turned_off`) |
| `missed` | `since_ms` | `missed` (transmissions you may hear, not your own, among the site's newest 20,000; none where voice is off) |
| `replay` | `id` | binary frames kind 2 in real time, then `replay_end`; one at a time |
| `settings` | `settings` {`instant_from`: `anyone`, `dispatch`, `never`} | `settings`; `error` `set by your organisation` where the assignment sets it |
| `users` | | `users` |
| `sos` | `position` {`lat`, `lon`} (optional, degrees), `text` (optional, 500 characters) | `sos_sent`; handsets, and people the program signed in |
| `sos_ack` | `id` | `sos_ack` to dispatch and whoever raised it; dispatch only, and a person for their own |
| `data` | `id` (a number or a text of at most 64 bytes), `topic`, `payload` (a text) | `data_answer`, or `error` (§4.5) |
| `data_part` | `n`, `i`, `of`, `s` | on the WebSocket: a piece of a long `data` (§4.5) |
| `bye` | | the session ends now (a handset's doesn't wait for a resume) |

A command that can't be read (a field missing or of another type) or that the server doesn't
know is answered with `error`, `code` `bad_request`, `what` its `t` and its `ref`; a message
that is not JSON with an empty `what`.

Each `talk` start is answered once, in the order sent: `talking` on (with its `n`), `busy`
or `error`. `busy` and `error` carry no `n`: they are about the oldest start not yet
answered, which may be one the client has replaced since (the newer one then stands).

A refused `join` is about that join only. A channel the session is in already stays
joined, also when the refused `join` named it again: a client that joins its channels
again after a reconnect keeps it, with the password it got in with. One refused while
being joined again is not tried again, unless its `code` is `busy` or `too_many`: join it
again after a wait, a few times (IDN's client libraries try 4 times more, after 1 to 2 s
for `busy` and 30 to 60 s for `too_many`, each next wait twice as long), and stop once the
user leaves the channel. A first join refused is the application's to try again.

Examples:

```json
{"t": "join", "channel": 3}
{"t": "talk", "on": true, "channel": 3}
{"t": "talk", "on": false}
{"t": "message", "channel": 3, "text": "Loaded, leaving the plant"}
{"t": "missed", "since_ms": 1764140000000}
{"t": "sos", "position": {"lat": 53.3498, "lon": -6.2603}, "text": "slid off the road"}
```

### 4.4 A dispatch line

A channel with `dispatch_line` true is for drivers who talk with dispatch and never with
each other: one a site, its members that site's drivers and the dispatchers covering it.
A member with the dispatch permission (`dispatch` in `members`; the site's `dispatch` list,
an administrator, or a person given `dispatch`, §5) is a dispatcher there, anyone else a
driver. Several dispatchers may be in a line, and one in several lines.

| Who talks, to what | Who hears |
|---|---|
| a driver, `{"channel": 3}` | every dispatcher in the line |
| a dispatcher, `{"channel": 3, "user": "driver:D1042"}` | that driver and every other dispatcher in the line |
| a dispatcher, `{"channel": 3}`: an announcement | everyone in the line |
| a dispatcher's all-call (`{"all": true}`) | everyone in the line, as an announcement |

The channel's IDN source (`as_source`) has everything, and everything is recorded where the
channel records. A person signed in twice hears their conversation on both.

**The conversation.** What a driver says, and what a dispatcher says to them, is one
conversation, named by the driver's key: `conversation`, with `conversation_name` (null for
an announcement) in `talkers`' entries, `talking`, `busy`, `taken`, messages,
transmissions, the recordings' and markers' lists and `talk_start`/`talk_end`. A message or
a transmission without one has no such field in `message`, `history` and `missed`. The
key to answer is the `conversation` of the talk in `talkers`; the server keeps no "last
driver": a client notes it (the browser library's `lastDriver`).

**What a driver is told** follows the same rule: `talkers` has the talks of their own
conversation and announcements (nothing is sent when another's changes); `members` the
dispatchers and themself; `message`, `history`, `missed` and `replay` their own conversation
and announcements. `presence` is the site's as everywhere: it names who is on, not who
talks. Dispatchers are told everything. `history` with `channel` and `user` gives a
dispatcher one conversation (that driver may have left).

**Text messages** take the same targets: a driver's to the line reaches dispatch; a
dispatcher's one driver, or everyone. One posted by the site's program (`POST
/api/messages`) reaches everyone in the line.

**The floor** is each conversation's, not the line's: two drivers may talk at once and the
dispatchers hear both. A driver starting while a dispatcher talks to them is `busy`; a
dispatcher starting to a driver who talks takes their floor (`taken`); to one another
dispatcher talks to, it takes it, or is `busy` where `dispatch_waits_for_dispatch` is on. An
announcement or an all-call waits for nobody and ends nobody's talk: a driver who is
talking then talks on, and hears it at the same time (half duplex decides who may talk; what
comes in is played during one's own talk, in every channel). An app that mutes its speaker
while the button is held misses it until the button is let go. `limit_s` holds for each talk.
A talk ends after 10 minutes in any channel, with or without a `limit_s` (`too long`). A
call nobody answers ends after 30 s (`no answer`). A session may start 120 talks and 30
calls a minute; one more is refused `too_many`. A channel holds 200 members (`too_many`,
"the channel is full"), a site 1000 handsets.

**Refused** (`error`): `channel` with `user` from a driver, in any other channel, or for a
key that is no driver in the line now. An all-call is dispatch's alone, so a driver has
none.

**Changes while someone talks.** A member taken out of the line, or its talk right, ends
their talk as in any channel. The driver talked to leaving the line (off shift, moved to
another site, signed out; not a handset whose link is down and may resume), or given the
dispatch permission, ends the dispatcher's talk: `why` `driver left`. A talker given or
losing the dispatch permission has theirs ended (`access changed`). A handset given another
driver gets none of the sound kept for the one before, and a replay under way stops
(`replay_end`); so does the replay of one who may no longer hear the recording.

**Setting one up**: `dispatch_line: true` with `kind` `walkie` and `access` `auth`; it is
half duplex by itself, and can't be a talkback channel or have a `talk_source`. Leave `allow`
empty and give the line with each assignment (§5): a driver the line of their site, a
dispatcher the lines they cover, again (`credential` `keep`) when that changes. A line keeps
drivers apart in the line only: to keep them from calling each other too, give them the
`direct` rules in §5. A channel made a line, or an ordinary one again, ends the talks in
it; conversations recorded or written before stay with those who could hear them.

**Not kept apart on the site's broker.** The rules above are for Voice's sessions. Every login
of the site's MQTT broker can read all of `idn/site/voice/…` (§10): the text of every message in
every line with its `conversation` and `conversation_name`, and who talks to whom in `events`.
Give a broker login only to a program that may know all of it, never to a driver's app.

### 4.5 App data

The site's program (the application Voice runs in) and a signed-in person's app exchange
small texts on this same connection: the app asks and gets an answer, the program pushes.
What is in them is theirs: Voice reads, keeps and logs none of it. It needs no channel, and
works with voice and messaging both switched off; `data_on` (§11) is its own switch, for the
whole site. Guests have none (`not_signed_in`).

```json
{"t": "data", "id": 12, "topic": "orders/list", "payload": "{\"day\":\"today\"}"}
{"t": "data_answer", "id": 12, "status": "ok", "payload": "[…]"}
{"t": "data", "topic": "orders/changed", "payload": "{\"order\":881}"}
```

The first is yours, the second its answer (`status` is the program's own word, 1 to 32 of
`a-z 0-9 _`; `payload` may be left out), the third a push (no `id`, no answer expected; with a
`seq` if you acknowledge them, below).
`topic`: 1 to 64 of `A-Z a-z 0-9 . _ / -`. `payload`: any text, at most `data_max_bytes`
(16384) of UTF-8 either way. `id` is given back as it came, a number or a text; Voice doesn't
look for repeats, so a program that must not act twice looks at the `id` (an app that tries
again sends the same one). Answers come in any order, and other commands don't wait for them.

Refused: `{"t": "error", "what": "data", "error", "code", "ref"}`, `ref` your `id` (left out
where it couldn't be read):

| `code` | |
|---|---|
| `turned_off` | the site has app data off |
| `too_large` | your payload, or the answer's, is over `data_max_bytes` |
| `too_many` | over `data_per_min` (600) requests in a minute from this session; or, at a Site Manager, 4096 requests of the whole site wait for the program's answer, or the program has left half its room for notices (`inbox.voice_notices`) unread |
| `bad_request` | the topic, `id`, payload or a piece isn't as above |
| `not_running` | no program is listening |
| `timeout` | no answer within `data_timeout_s` (10 s), an answer whose `status` isn't as above, or one that couldn't be queued for you (more than 4 MiB of answers would wait): the program may have acted all the same |
| any other | the program refused it, with its own code and words: only a program that uses the Voice crate itself can (`DataReply::refuse`). One behind a Site Manager (`answer_data`, `answerData`, `POST /api/voice/data/{request}/answer`) can only answer, and says no by its `status` |

At most once, both ways. A request isn't kept over a dropped link; the answer to one made
before a resume comes on the new connection if it is there in time. A push goes to every
connected session of the person, and for a client that acknowledges pushes it is kept until
it has.

**Acknowledging pushes.** Say so as you connect: `data_ack=1` in the WebSocket's query, or
`"data_ack": 1` in the `auth` message (§2, §12). `1` is the version, the only one. A server
that does it gives a `data_from` in its `hello`, the name of your app's stream of pushes, and
each push then has a number that counts up in that stream:

```json
{"t": "hello", …, "data_from": "n7…"}
{"t": "data", "seq": 5, "topic": "orders/changed", "payload": "{\"order\":881}"}
{"t": "data_ack", "seq": [5, 6, 7]}
```

- Acknowledge every push that has a `seq`, once the app has it: exact numbers, several in one
  message where they come together (at most 1024). On IDN's link send it on the data stream
  while that is open, else on the first; either is taken.
- **Keep** the numbers you had and the `data_from`. A push not acknowledged is sent again on
  the next connection, in order, also when only the data stream closed: drop one whose number
  you had, and acknowledge it again. Look at each number, not at the highest alone: on IDN's
  link one sent on the first stream may overtake one on the data stream. The last 1024 are
  enough; take one further back as had.
- Give the `data_from` you hold at every connection (`data_from=TOKEN`, `"data_from"` in
  `auth`). A handset that resumes its session has its stream with it. Anyone else gets a new
  session at each connection, and by that name what was kept for the one before.
- If a connection's first `hello` names another stream than yours, yours is gone: forget its
  numbers. If it names none, the server doesn't do this: forget both, and there is nothing to
  acknowledge. A later `hello` on the connection without it changes nothing. It is a secret as
  the `resume` token is.

A push is kept for `data_keep_s` (60 s) from when it was made, at most `data_keep_count` (32) and
`data_keep_bytes` (512 KiB) for one app; past those the oldest goes. So a device that slept
for 20 s has on waking what was pushed meanwhile. **Lost** is a push older than that, one
past those limits, one to an app that wasn't there within the last `data_keep_s`, signed
off (`bye`) or had its session ended by the server (an account removed, a password changed), and, for a client that doesn't acknowledge, every push to a device asleep: it
still counts as connected until the server notices the silence (up to 30 s). So an app asks
the program anew for what it shows after a `hello` with `resumed: false` and after a longer
sleep. One end by the server loses nothing kept: `the site's Site Manager hasn't answered for
too long`. What was pushed waits as after a lost link; sign in again with your `data_from` once the
Site Manager is back. The first request right after waking may still end with `machine_offline` or `timeout`;
ask again once `connected`.

For a client that doesn't acknowledge, at most 32 pushes wait for a slow connection, then the
oldest are dropped. `data_dropped` in the status counts those, the kept ones dropped
unacknowledged, and the answers that couldn't be queued (`timeout` above).

`data_max_bytes` and `data_piece_bytes` are in `hello`'s `link`, and in the `settings` message
when they change.

**On the WebSocket: pieces.** A `data` or `data_answer` whose JSON is longer than
`data_piece_bytes` (4096) comes in pieces, and yours goes so too (a message to the server is
at most 64 KiB):

```json
{"t": "data_part", "n": 5, "i": 0, "of": 3, "s": "{\"t\":\"data_answer\",\"id\":12,…"}
```

`n` numbers the sender's messages on this connection (u32), `i` counts the pieces from 0 to
`of` − 1, `s` is a slice of the message's JSON text, cut between characters. Join the `s` of one
`n` in order and take the result as the message. A piece out of order, or another `n` before
the last piece, drops the unfinished message. Other messages come between pieces: send
yours between them too. Only app data is sent in pieces.

Sound and every other message go first: a piece is sent only when none of them waits, and
after `data_piece_bytes` of app data the server waits for the client's answer to a WebSocket
ping (browsers and libraries answer by themselves) before the next, at most 2 s: with no
answer by then it sends on. One connection carries one thing at a time, so on a slow link
sound, or an SOS, can still wait for the app data already on its way: a piece, and less than
`data_piece_bytes` of short messages just before it. A piece is JSON inside JSON, its quotes
and backslashes escaped again, so it can take about twice its size: with the default 4096
up to about 8 KiB, and about 12 KiB with short messages before it. More can lie ahead on a
link so slow that the ping's answer takes over 2 s. Where that matters use IDN's link with
the stream below, or a smaller `data_piece_bytes`.

**On IDN's link: a stream of its own.** After `hello`, open a second bidirectional stream; its
first frame is `{"t": "data_stream"}` (within 10 s). From then on `data`, `data_answer`, the
pushes, your `data_ack` and app data's errors go there, whole, in the same frames as on the first stream (§12).
Without it, or once it has ended, they go on the first stream, whole; it can be opened
again. A frame on it that is wrong ends that stream alone.

Sound and commands don't queue behind app data there, but both streams share the connection
and what it may have on the way. So the server gives this stream a lower priority and writes
to it in parts of 16 KiB, each given its time on the path (at most 1 s) before the next: on a
slow link sound can still wait a little for a part already on its way. Give your side of the
stream a lower priority too. On the first stream app data isn't paced: sound waits behind a
message already written.

A frame of yours on this stream may be up to 200,705 bytes (its kind byte, and a message of
200,704: room for the largest `data_max_bytes` with every character escaped). On the first
stream the limit is 64 KiB as for any frame, its JSON's escapes counted, and a longer one ends
the connection: check the length before you send there. The Rust client keeps to 64 KiB on
both, as a request may have to go on the first: a longer one it refuses itself, `too_large`.

**In the native library** a request that waits when the link goes ends with `machine_offline`
before the app hears of the loss (`reconnecting`), and isn't sent again: once `connected` has
come the app tries again with the same `id`. A phone that slept may hold a link that is long
gone; `awake` (`idn_voice_awake`) asks the server at once and connects again when no answer
comes within `awake_ms` (1500). A client of your own should send a `ping` then too, and wait for
its `pong` no longer than that.

**For the program**: `Voice::set_data_host` takes a `DataHost`: `request`, answered through the
`DataReply` it is given (`send` or `refuse`, from any thread), and `session`, told as each
person's session starts, resumes and ends (a handset given another driver: ended for the one,
started for the other, under the same number). `Voice::send_data(keys, topic, payload)` pushes
and answers `sessions` (how many it was handed to), `push` (its id) and `kept` (for how many
apps away now it is kept); `Voice::data_sessions()` lists those there now. What became of a
push is told once for each session it was for, by `DataHost::delivered`, and can be asked for
by its id for `data_state_s` (300 s; the last 4096 pushes at most) with `Voice::data_state`:

| state | |
|---|---|
| `delivered` | the app acknowledged it |
| `not_in_time` | not acknowledged within `data_keep_s`, or dropped before: past the limits kept, signed off, the session ended by the server (not for a Site Manager that doesn't answer: kept as after a lost link), app data switched off. It may have arrived all the same, its acknowledgement lost |
| `no_ack` | handed to the connection of a client that doesn't acknowledge (or `data_keep_s` is 0): no more is known |
| `waiting` | only when asked for: kept, not acknowledged yet |

`session` there is the one the push was made for; an app back on a new session may have had it
on that. An app that never comes back (a page closed without `bye`) is `not_in_time` for what
was pushed within `data_keep_s` of its going.
A program behind a Site Manager has the same as calls (HOSTING.md, "App data on Voice's
connection") and, where it reads its endpoint's event stream over HTTP, as routes:
`POST /api/voice/data/{request}/answer`, `POST /api/voice/data`, `GET /api/voice/push/{push}`,
`GET /api/voice/sessions` (MEDIA-API.md §5). They are the endpoint's own API's, not under `BASE`.

**In the client libraries** (the browser's and the Rust one) a request made while not connected,
or whose link was lost before the answer, ends with the code `machine_offline`: the library
says it, not the server. The program may have had the request. Both acknowledge pushes by
themselves, once the app's listener has run, and drop one that comes again.

## 5. Drivers and people (the dispatch system)

A handset's identity is its driver's, assigned by the dispatch system per handset (by its id or
name). HTTP (`X-IDN-Voice` or `Authorization`; an administrator, or the API key):

```
POST BASE/api/driver
{"handset": "Truck 12",
 "driver": {"id": "D1042", "name": "Dan Smith", "roles": ["driver"],
            "channels": ["Dispatch", {"name": "Yard", "talk": false}],
            "talk_default": "Dispatch",
            "direct": {"instant_from": "dispatch", "talk_to": "nobody",
                       "call_to": "dispatch"}}}
→ {"handset": {…}, "channels": ["Dispatch", "Yard"], "past_gates": ["Dispatch"],
   "unknown_channels": []}

POST BASE/api/driver   {"handset": "Truck 12", "driver": null}      (off shift)
```

This is the only way in: nothing is commanded over MQTT, where Voice only publishes.
Driver: `id` 1–128 characters, `name` 1–64, at most 32 `roles` and as many `channels` as
the site may have (§11's `max_channels`). Any other field is refused (422, by its name; so
for a person, below). A
driver assigned to a second handset leaves the first.

**An assignment** (a driver's, a person's below) says:

- `channels`: each a channel's name (any case), to join and talk in, or `{"name",
  "talk": false}` to join and listen in only (its talk refused there, `may_talk` false,
  whatever the channel's `allow` gives). A name given twice counts once (the first).
  Names are kept as given and looked up again whenever channels change.
- `talk_default` (optional): a channel's name, the one the client's talk button should
  use when nothing else is chosen; given to the session as `hello.me.talk_default` and
  `channels`' `talk_default` (its id, or null where it is no channel the session is in
  and may talk in). Only a hint: the server talks nowhere by itself.
- `voice`, `messaging` (optional): their own switches (§11, "Switches"): `true`, `false`,
  or `null` for their roles'. Left out: as they were. They are kept by the driver's or
  person's key, not with the assignment, so they hold over the next one.
- `direct` (optional, each field optional; any other field is refused):
  `instant_from` (`anyone`, `dispatch`, `never`): who may talk to them straight away
  (instant talk), fixed: their own `settings` can't change it (`error` "set by your
  organisation") and `hello.settings` says `"instant_fixed": true`. `talk_to`
  (`anyone`, `dispatch`, `nobody`): whom they may talk to straight away (otherwise
  `error` "not allowed to talk to them directly"; answering back into instant talk they
  just had from someone is always allowed, for the 10 s it stays open). `call_to` (`anyone`, `dispatch`,
  `nobody`): whom they may call (otherwise `error` "not allowed to call them").
  `dispatch` means someone with the dispatch permission (§11's `dispatch`, or a person
  given `dispatch`). Someone with the dispatch permission may always talk to and call
  anyone, theirs aside (the target's `instant_from` `never` still holds). Left out:
  `instant_from` as the session's own setting, the others `anyone`. Drivers kept to
  dispatch: `{"instant_from": "dispatch", "talk_to": "nobody", "call_to": "dispatch"}`.

**A person the site's program signs in** (its own dispatcher in a browser, a driver on a
shared tablet: no handset, no enrolment):

```
POST BASE/api/person
{"person": {"id": "U17", "name": "Lee Ann", "roles": ["dispatcher"],
            "channels": ["Dispatch", {"name": "Yard", "talk": false}],
            "talk_default": "Dispatch", "dispatch": true,
            "direct": {"call_to": "anyone"}},
 "ttl_s": 43200, "credential": "new"}
→ {"person": {"id": "U17", "name": "Lee Ann", "key": "person:U17"},
   "credential": "idnp1.pk3m9x2qa.…", "expires_ms": 1764230400000,
   "channels": ["Dispatch", "Yard"], "past_gates": ["Dispatch", "Yard"],
   "unknown_channels": []}

DELETE BASE/api/person/U17           → {}   (404 for an id it doesn't know)
GET BASE/api/people                  → [{"id", "name", "key", "roles", "channels",
                                         "dispatch", "talk_default", "direct",
                                         "since_ms", "expires_ms", "connected"}]
```

An administrator or the API key, as the driver route, and over HTTPS only (the answer
carries a credential; 403 otherwise, as for handsets). `person`: an assignment (above:
`id` 1–128 characters, the program's own, `name` 1–64, `roles`, `channels`,
`talk_default`, `direct`) and `dispatch` (true: the dispatch permission, whatever the
site's `dispatch` list says). `ttl_s`: how long the credential works, 60 s up to the
site's `person_ttl_max_s` (24 h), by default its `person_ttl_s` (12 h). The credential
is shown once (keep it as a secret: it is all a session needs); the server keeps only
its hash. Give it to the browser or tablet, which signs in with it (§2), as often and
on as many devices as it likes until it ends.

Given again (the same `id`): what was given before is replaced. `credential` `new` (the
default): a new credential; the old one stops working and its sessions end (`bye` "your
sign-in was replaced"). `keep`: the credential stays (the answer's `credential` null)
and so do its sessions, which become who the person is now as a handset's do when its
driver changes (below): `left` (`access changed`, also the reason a talk or call of
theirs ends)/`joined` and `talk` as the channels say now, a new `hello`
where the name, roles, `dispatch`, `talk_default` or `direct` changed, else `channels`.
`ttl_s` (or the default) counts again from now either way. `DELETE` withdraws the
person: its sessions end (`bye` "your sign-in was withdrawn") and it is forgotten. Past
its time it is forgotten too, its sessions ending with `bye` "your sign-in expired".
`connected`: its sessions on now. At most 10,000 people at once. Every change is
audited (`voice.person.assign`, `voice.person.remove`, `voice.person.expired`), never the
credential. A `DELETE` the store didn't take is answered 500 and audited
(`voice.person.remove_failed`): the person is still signed in.

A person's sessions join its channels at once, past their passwords and Auth lists,
as a driver's do; their messages and talk carry `person:<id>` as `from_id`/`key`.

What the handset sees, at once if connected: its talk and calls end; `left` (`driver
changed`) for every channel the previous assignment put it in and those the driver may
not be in; a new `hello` (the driver's name, key, roles, `driver`, a new `resume`);
`joined` for each assigned channel, entered past its password or Auth list (those
channels alone). Cleared: `left` for every channel the assignment put it in (Open ones
too), `hello` as "Handset NAME". A channel renamed, made or removed is looked up again
in the assignment (left or joined to match). Messages, recordings and channel events carry the driver in `from` and
the handset in `handset`.

## 6. Dropped links: resume, store-and-forward, missed

- When a handset's connection ends without `bye` (an error, the idle timeout, a close),
  its session **waits** `link.resume_s` (120 s): still a member of its channels, shown
  `reconnecting` in presence; its talk ends (its floor is freed) and calls end.
- **Resume**: connect again with the credential and
  `?resume=TOKEN&have=TALKER:SEQ,TALKER:SEQ` — `TOKEN` the newest `resume` you got in a
  `hello`, `have` the last `seq` you received from each talker (the binary frames'
  talker and seq fields, §7). The answer is a `hello` with `resumed: true`, `joined` (no
  need to join again), `backlog` (sound frames to send) and a **new** token; then
  `members` and `talkers` of each channel; then the backlog's binary frames, then live
  sound. A wrong or expired token gives a fresh session (`resumed: false`; start your
  `have` counts again). The token you resumed with keeps working until you use a newer
  one, so a lost `hello` costs nothing.
- **Why `have`**: a link that dies without a word (cellular) is noticed only at the idle
  timeout, and what was written into it meanwhile never arrived. The server keeps each
  frame it sent a handset for its window and sends again every one past your `have`.
  Without `have` it assumes you got everything it sent.
- **The backlog** is that, plus the sound that came while the link was down (each frame
  kept for the site's `store_forward_s`, 30 s, or the channel's own; older ones were
  dropped and are never sent). It is sent as fast as the link takes, with replies and
  events between frames. Play it straight away, in order, at normal
  speed — let the jitter buffer grow to hold it — then catch up to live by playing a
  little faster (up to about 1.25×) or skipping silent frames until the buffer is back
  at its target. Don't pace it by its original timing.
- **Past the window**, or for what is older than the backlog: `missed` with the time of
  the last sound heard, then `replay` each (kind 2 frames, paced in real time).
- **A fresh connection** (no token: the app restarted) takes over the handset's earlier
  session: that one gets `bye` (`this handset connected again`), and its channels are
  joined again for the new one (`rejoined`). One session per handset.
- **Sessions signed in with a site token** (a phone's talkback, a program) are not
  resumed: after a reconnect the session is new, with no channels. Join your channels
  again before you restart a held talk (idn-voice-client does this for you). A talk-only
  app may also ignore incoming sound altogether (idn-voice-client's `listen: false`).
- **Reconnect** at once after a drop, then back off (1, 2, 4… up to 10 s, each wait
  up to 30 % shorter at random, so a site's clients don't all return at once), always
  with the latest token while within `resume_s`: QUIC first, then the WebSocket (§12).
  The token and `have` work across transports. A try begun while the network is gone (a
  dead zone) can wait out its whole timeout after the network is back; so while one
  still waits, start another every few seconds (the library: `retry_overlap_ms`, 3000,
  at most three at once) and take the first that connects. Don't overlap tries that
  are refused at once: those back off.

## 7. Sound over the WebSocket or IDN's link (handsets: always)

Handsets send and receive sound in the connection's own messages: binary messages on
the WebSocket, kind 1 frames on IDN's link (§12), the same bytes. Both are reliable:
nothing is lost; a slow link gets it late. (In a `datagram` talk, a channel's or the
site's mode, a client on the link sends and gets sound as QUIC datagrams instead, which
may be lost: §12.)

- **Codec**: Opus, 48 kHz, frames of the talk's `frame_ms` (its channel's entry, else
  `hello`'s; `talking` on confirms it: 20 ms, 960 samples; 10 ms, 480 samples, when the
  mode is `low` or `datagram`), mono, 24 kbit/s; in-band FEC on
  if the encoder has it (Opus codes it only when told to expect about 10 % loss or more;
  the client library's `fec_loss_pct`, default 10). IEM channels (kind 3) are stereo (96 kbit/s): decode with two
  channels. The server never decodes: it forwards each packet unchanged.
- **Sending** (while `talking` is on): each Opus packet as one binary message (on the
  link, one kind 1 frame): one byte
  `1`, then the packet (at most 4,000 bytes). Send packets as they are encoded, one every
  `frame_ms`. A talk that brings no packet for `talk_silence_s` (3 s; before its first,
  `talk_first_s`, 10 s) is ended by the server (`talking` off, `no sound`), a channel's
  talk source's too (its desk may be gone); only an IEM channel's feed goes on through
  its source's silence.
- **Receiving**: each binary message (on the link, each kind 1 frame's payload) is one
  frame:

| Bytes | Field |
|---|---|
| 0 | kind: 1 talk, 2 replay, 3 IEM |
| 1–4 | talker: the talking session's `sid` (u32, little-endian; 0 for a replay) |
| 5–8 | channel id (u32 LE; 0 for a call or instant talk) |
| 9–12 | seq (u32 LE): the talker's packet number, one more each packet |
| 13– | the Opus packet |

  Decode one stream per (talker, channel) (and one for replay), mix them yourself, each
  channel at its own volume. Packets may be 10 or 20 ms in any mode (a web client's
  encoder stays at 20 ms where the browser can't make 10 ms frames; a talk may start
  before a mode change reached its talker): decode
  each by its own duration. A gap in `seq` is a packet the server didn't get (or
  dropped for a link too slow for `ws_queue_s`): use the decoder's loss concealment.
  A web client has no decoder to ask: it fills a lost packet itself from the last
  sound played, mirrored at the joint and fading.
- **Jitter buffer**: adaptive, in ms (not in frames). Start at the channel's
  `jitter_start_ms` (200 ms by default; in the `low` and `datagram` modes the server
  gives the smaller start in effect, 20 ms by default, possibly below 20), grow after a stall (an underrun) up to `jitter_max_ms` (2000 ms), and shrink
  back slowly (a few ms a second, by dropping silence) while the link is steady.
- **A slow link**: the server keeps each frame for the site's `ws_queue_s` (10 s) and
  drops the oldest beyond; replies and events are never held up by sound.

A talker's sound is taken up to 64 kB a second (a channel's program: 256 kB), two seconds' worth
at once; packets past it are dropped, counted in the status (`stream_sound_dropped`,
`datagrams_dropped`). A handset's backlog may go at four times real time and 128 kbit/s.

## 8. WebRTC: none

Voice has no WebRTC: sound travels in the connection's own messages, on the WebSocket
(§7) or IDN's link (§12), the browser's too. (The section's number is kept so the ones
after it keep theirs.)

## 9. SOS

From a handset, or a person the program signed in (§5): `{"t": "sos", "position": {"lat",
"lon"}, "text"}` → `{"t": "sos_sent", "id"}`. Dispatch gets:

```json
{"t": "sos", "sos": {"id": 4, "handset": {"id": "h4kq2x7ma", "name": "Truck 12"},
  "person": null, "from": "Dan Smith", "driver": "D1042", "first_ms": 1764141000000,
  "time_ms": 1764141000000, "position": {"lat": 53.3498, "lon": -6.2603},
  "text": "slid off the road", "count": 1}}
```

An alert names one of two: `handset` {`id`, `name`} (`driver` its driver's id, or null),
or `person` {`id`, `name`, `key`} (`handset` and `driver` null then); the other is null.
`from` is the name to show either way. Each handset or person has one open alert at most.

Presses within `sos_merge_s` (5 s) are the same alert (`sos_sent` with the same id; not
sent to dispatch again). Later presses while unacknowledged send it again (`count` up);
unacknowledged, dispatch gets it again every `sos_realert_s` (30 s) with `realert: true`,
and every dispatcher who connects gets it. Dispatch is told of one handset's or person's
presses `sos_per_min` (10) times a minute at most. No press is refused: one past it counts in
the open alert, or raises one that dispatch gets as soon as the minute has room. Acknowledged (`{"t": "sos_ack", "id"}` from a
dispatcher; `POST BASE/api/sos/{id}/ack`, with an optional body `{"by"}` where a program
acknowledges for a person; any other field is refused, 400, and nothing is acknowledged): dispatch and the handset or person get `{"t": "sos_ack", "id",
"by", "time_ms"}`. A person may clear their own alert with `sos_ack` too, with no dispatch
permission (`by` is then their own name); a handset can't.
An SOS, its text included, goes through whatever is switched off (§11, "Switches"), and has
no switch of its own.
`GET BASE/api/sos` lists open alerts. Every alert is also kept, raised and acknowledged, for
the site's `keep_days`: the recordings' timeline shows them (`GET BASE/api/markers`, §10),
after a restart too. Alerts not acknowledged, last pressed within `sos_restore_h` (24
hours), are open again after a restart: every dispatcher who connects gets them, they are
sent again as any open one, and MQTT gets `sos_realert` with `restored: true`. Alert ids
go on after the highest one kept.

## 10. The site's program: HTTP and MQTT

Administrators (a site user's session) or the API key:

| Method, path | Body | Answer |
|---|---|---|
| `GET /api/handsets` | | [{`id`, `name`, `device`, `created_ms`, `enrolled_ms`, `last_seen_ms`, `revoked`, `enrolled`, `code_expires_ms`, `driver`, `talk_off` (channel ids where its talk is off), `expires_ms` (Unix ms, or `null`: never), `at_expiry` (`revoke` or `delete`), `connected`}] |
| `POST /api/handsets` | `name`, `issue` (`code` default, `credential`), `url`, `expires_ms` (optional, a time ahead), `at_expiry` (`revoke` default, `delete`) | code: `handset`, `code`, `expires_ms` (the code's), `link`, `qr`; credential: `handset`, `credential`, `urls`, `cert_sha256` |
| `PUT /api/handsets/{handset}` | any of `name`, `expires_ms` (a time ahead sets it, `null` clears it, left out keeps it), `at_expiry` | the handset; 400 for an expiry in the past or an `at_expiry` that isn't `revoke` or `delete` (nothing changed) |
| `DELETE /api/handsets/{handset}` | | `{}` (its sessions end) |
| `POST /api/handsets/{handset}/code` | `url` (optional) | as `issue: code` |
| `POST /api/handsets/{handset}/credential` | | as `issue: credential` |
| `POST /api/handsets/{handset}/revoke` | | the handset (its sessions end; its credential is kept, refused) |
| `POST /api/handsets/{handset}/reinstate` | | the handset, a revoked one active again with the credential it had (no new enrolment); 400 where it isn't revoked, was never enrolled (give it a new code) or its expiry has passed (clear or move it first) |
| `POST /api/handsets/{handset}/talk` | `channel` (id), `on` | the handset: its talk in that channel switched off (a talk there ends at once, `why` `talk switched off`; it stays in the channel listening, `may_talk` false in its `channels`) or on again; kept with the handset (`talk_off`) |
| `POST /api/driver` | `handset`, `driver` or null | §5 |
| `POST /api/person` | `person`, `ttl_s`, `credential` (`new`, `keep`); over HTTPS only | §5: `person` {`id`, `name`, `key`}, `credential` (null where kept), `expires_ms`, `channels`, `past_gates`, `unknown_channels` |
| `DELETE /api/person/{id}` | | `{}` (its sessions end); 404 for an id it doesn't know |
| `GET /api/people` | | [{`id`, `name`, `key`, `roles`, `channels`, `dispatch`, `talk_default`, `direct`, `since_ms`, `expires_ms`, `connected`}] |
| `GET /api/sos`, `POST /api/sos/{id}/ack` | | §9 |
| `GET /api/settings`, `POST /api/settings` | the fields to change | §11 |
| `GET /api/status` | | sessions, `users`, talking, calls, channels, `handsets`, `people`, `frames_dropped`, `frame_bytes`, `budget_dropped`, `datagrams_dropped`, `stream_sound_dropped`, `data_dropped` (app data, §4.5), `sos`, `recordings` (`{store, waiting, waiting_bytes, last_error, uploaded, delete_failed, delete_waiting}`: see "Recordings and backups" below), `store` (`{waiting, failing_since_ms, last_error, lost}`), `records_unread` (records the retention can't read and leaves), `set_aside` (`{files, bytes, moved}`), `recordings_cut_short`, `guests_unrecorded` ([{`limit`, `since_ms`}]: the limits on guests' recorded talk reached today, §11), `settings_error` (text or null): see "When the store fails" below |
| `GET /api/presence` | | the same |
| `GET /api/recordings` | query, all optional: `since_ms`, `until_ms` (started from, and before), `channel` (id or name), `from_id` (who talked: `driver:…`, `handset:…`, `person:…` or a user's name), `handset` (id or name), `conversation` (a dispatch line's, by its driver's key, §4.4), `protected` (`1`: the protected ones only), `peaks` (`1`: each with its waveform), `limit` (200; at most 1000), `before_id` (only ids below it, for the next page back), `order` (`asc`, `desc`) | [TRANSMISSION + `duration_ms`, `loudness_db` (always there; `null` for silence or before it is worked out), and `bytes` (its file's size while its file is there, else its object's in the bucket); `object` (its key in the bucket) once it was sent there; `place` (always there: `{location, folder}`, the storage location's id and the folder its object was put in; `null` while its sound is on the Site Manager's machine, and with an `object`: the place was never noted, see below); `transcripts` (the languages of the transcripts kept of it, `[]` for none); `conversation` and `conversation_name` (always there; `null` outside a dispatch line and for an announcement); `peaks` only with `peaks=1`]: the newest `limit` that match, oldest first; newest first with `order=desc` or `before_id` (page back with the last id you got). 400 for a channel name that isn't one |
| `GET /api/recordings/{id}/sound` | `?format=raw` (optional) | the recording as an Ogg Opus file (`audio/ogg; codecs=opus`, `inline; filename="voice-ID.opus"`): a browser's `<audio>` or any player plays it. Sent as it is read, the whole file each time (no `Range`). `format=raw`: its Opus packets as stored, each a u16 LE length then the packet (`application/octet-stream`). Read from its file while there is one, else from the `place` it was put in, whatever the setting says now. Audited (`voice.recording.sound`, with the id and `ogg` or `raw`). 404 for an unknown id, a recording whose file and object are gone, one whose location isn't in the list now, or one whose place was never noted and that isn't in the store in use (`error` says which); 502 when its place can't be read now, or gives nothing or less than the recording's size |
| `DELETE /api/recordings/{id}` | | `{}` (its index entry and file gone at once; its object removed from the `place` it was put in, tried until that can be reached; one refused there is tried a few times (default 3) and then left: see below); 409 while it is protected, 404 for no such recording |
| `POST /api/recordings/{id}/analyse` | | the recording with `peaks` and `loudness_db`, made now from its sound and kept (one from before they were made); 404 as for `/sound`, 502 when the bucket can't be read, 501 on a server built without Opus |
| `POST /api/recordings/{id}/protect`, `DELETE …/protect` | | the recording, `protected` true with `protected_by` and `protected_ms`, or unprotected; 404 for an unknown id |
| `POST /api/recordings/{id}/listened` | `user`, `ms` (optional: how much was played) | the entry kept: `{seq, at, id, user, machine, how, ms}`; 404 for an unknown recording, 422 without `user`, 400 for an empty one or one over 200 characters |
| `GET /api/recordings/listened` | query, all optional: `id`, `user`, `from`, `to` (Unix seconds, both in it), `after` (only `seq` above it: the last page's `next`), `limit` (100; at most 1000) | `{on, entries: [{seq, at, id, user, machine, how, ms}], next}`, oldest first: see "Who listened" below |
| `POST /api/recordings/export` | `ids` (1 to 1000 recordings), or a range: `since_ms`, `until_ms`, and optional `channel` (id or name), `from_id`, `handset`, `conversation`; with either, optional `format` (`wav` default, `opus`), `mode` (`real` default, `packed`), `level_match` (true), `packed_gap_ms` (250; 0–60000) | the file (`audio/wav` or `audio/ogg; codecs=opus`, `attachment; filename="voice-YYYYMMDD-HHMMSS-to-YYYYMMDD-HHMMSS.wav"`), with `X-Voice-Export-Clips`, `X-Voice-Export-Missing`, `X-Voice-Export-Duration-Ms`; 400, 422 (a field it doesn't know, by its name: a misspelt filter is never passed over), 404 (no talk in the range, or an unknown id), 413, 429, 501: see "Exporting a time range" below |
| `POST /api/recordings/{id}/transcript` | all optional: `language` (`en`, `es`, … or `auto`; the site's `transcript_language`), `model` (one the host installed; the site's `transcript_model`, else the host's choice), `again` (true: made again though one is kept) | 200 `{"id", "transcript": TRANSCRIPT}` when one is kept in that language (`auto`: any kept); 202 `{"id", "job": JOB}` once queued, or the job under way already; 400 for a language or model the host's transcriber hasn't (the reason lists the models installed), 404 for an unknown recording, 429 with the queue full, 501 without a transcriber: see "Transcripts" below |
| `GET /api/recordings/{id}/transcript` | `?language=` (optional: the site's `transcript_language` when kept, else the first kept) | 200 `{"id", "transcript"}`; 202 `{"id", "job"}` while one is made (its `progress` and `text` so far); 404 for neither (saying why the last try failed, if it did) |
| `DELETE /api/recordings/{id}/transcript` | `?language=` (optional: all of them) | `{"id", "removed": [languages], "cancelled": N}` (the jobs of it stopped too); 404 for an unknown recording |
| `POST /api/recordings/transcripts` | `ids` (at most the site's `transcript_bulk_max`) or a range: `since_ms`, `until_ms` (optional) with `channel`, `from_id`, `handset`, `conversation` (optional) and `limit` (the site's `transcript_bulk_max`, at most that); `language`, `model`, `again` as for one | `{"queued": [JOB], "kept": [ids], "already": [ids], "missing": [ids], "more", "full", "language", "model"}`: see "Transcripts" below |
| `GET /api/recordings/transcripts/jobs` | | `{"jobs": [JOB], "waiting", "queue", "jobs_at_once", "bulk_max", "language", "model", "models": [{"name", "english_only"}]}`: the jobs not ended in the order they run, then the last 200 ended, newest first; 501 without a transcriber |
| `DELETE /api/recordings/transcripts/jobs/{job}` | | `{"job": JOB}` stopped (`cancelled`); 404 for an unknown job, 409 for one ended |
| `GET /api/recordings/search` | query: `text` (1–200 characters), all optional: `whole_word` (`1`), `language`, and the list's `since_ms`, `until_ms`, `channel`, `from_id`, `handset`, `conversation`, `limit` (50; at most 1000), `before_id`, `order` | [`{"id", "recording", "language", "model", "segments": [{"start_ms", "end_ms", "at_ms", "text"}]}`]: see "Transcripts" below |
| `GET /api/markers` | query, all optional: `since_ms`, `until_ms`, `channel` (id or name), `handset` (id or name), `conversation` (a driver's key, §4.4), `kind` (comma-separated), `limit` (1000; at most 10000) | [MARKER] by time: see "The timeline's markers" below |
| `POST /api/markers` | `at_ms`, `end_ms` (optional), `text`, `channel` (optional, id or name), `kind` (optional, `note` by default) | the MARKER made, its `id` `note:N` |
| `DELETE /api/markers/{id}` | | `{}`; `note:N` (or `N`) only, 400 for another kind, 404 for no such note |
| `POST /api/messages` | `channel` (name or id), `text`, `from` | the message; 403 `turned_off` while messaging is off for the site or the channel |
| `PUT /api/switches/{key}` | any of `voice`, `messaging`: `true`, `false`, or `null` (their roles') | one person's own switches as they are now: `key`, `voice`, `messaging` (`{}` changes nothing: it reads them); followed at once (§11, "Switches"). `key` (URL-encoded): a site user's name, `driver:ID`, `handset:ID` or `person:ID`; 404 for a name that is no site user |
| `POST /api/links` | `user` | `{"path", "expires_s"}`: a console sign-in link, the server's address put in front of `path` (`https://HOST:29203` + `/voice/api/link/…`); it works once, within `expires_s` (300) seconds |
| `GET/POST /api/channels`, `DELETE /api/channels/{id}` | a channel | channels. To change one, its `id` with `name`, `kind` and `access`; every other field left out keeps what the channel has (one that belongs to another `kind` or `access` than it had starts as in a new channel). A new channel: `description` empty, `half_duplex` false, `limit_s` 60, `allow` empty (administrators and people put in it only), `record` true (false for an `iem` or a `talkback` channel), `as_source` false, no `talk_source` (`null` takes it off), `talkback` false (`store_forward_s`, `jitter_start_ms`, `jitter_max_ms`: a number sets, `null` unsets, left out keeps; `latency`: `standard`, `low` or `datagram` sets the channel's own mode, `null` unsets (the site's), left out keeps; `dispatch_line`: true or false, left out keeps, §4.4; `voice` and `messaging`: true or false, left out keeps, on for a new channel, §11 "Switches"; an IEM `source` may be `SOURCE|ch=N`, N 1–63). A `talkback` channel must be a full-duplex `walkie` and takes no `talk_source` (400 otherwise), and is always an IDN source, whatever `as_source` says. `limit_s` is 3600 at most (more is taken as 3600), `description` 500 characters (the rest is cut) |

`{handset}` is its id or its name (URL-encoded). Every change is audited. A revoke or a
removal the store didn't take is answered 500 (`internal`) and audited too
(`voice.handset.revoke_failed`, `voice.handset.remove_failed`): the handset **still signs
in**, so ask again. 404 is only for a handset that isn't there.

A handset's expiry: once `expires_ms` has passed it is revoked (`at_expiry` `revoke`; it
may be reinstated once its expiry is cleared or moved) or removed (`delete`), its
sessions ending with `bye` `this handset expired`; its credential is refused from that
moment. A new code or credential isn't given to a handset past its expiry.

MQTT on the site's broker (`idn/site/voice/…`):

| Topic | |
|---|---|
| `presence` (retained) | `{"users", "handsets", "people", "time_ms"}` |
| `messages/CHANNEL` | each MESSAGE in a channel |
| `events` | `talk_start`/`talk_end`: `{"event", "from", "key", "handset", "target", "why", "time_ms"}`: `key` who talks for good, as `talkers` gives it (null for a guest or a program), `handset` its name (handsets only), `target` `{"channel", "channel_id"}` (the name as it is now and the id), `{"all": true}`, `{"user"}` or `{"call"}`, `why` (`talk_end`) as `talking`'s, in a dispatch line (§4.4) `conversation` and `conversation_name`, `target` with the `user` a dispatcher named; `sos`, `sos_realert`: the SOS (§9) with `"event"`, its `position` and `text` as they were sent (null and empty when none were; `restored: true` for one open again after a restart); `sos_ack`: `{"event", "id", "handset", "person", "from", "by", "time_ms"}`; `transcript`: `{"event", "job", "id" (the recording), "language", "model", "state", "progress", "error", "by", "time_ms"}` when a job is queued, starts, every 2 s or so while it runs, and when it ends |

These are Voice's own topics, to read: `idn/site/…` is the Site Manager's subtree and no
client publishes there. Any login of the broker reads all of them (there are no limits by
topic): each channel's message texts, a dispatch line's conversations, who talks to whom,
and an SOS with its position; not direct messages, nor any sound.
While the broker is slow, 256 messages and events wait for it at most: past that the oldest
goes, one of an SOS only when no other is left.
Voice takes no commands over MQTT — a program posts a message,
assigns a driver, signs a person in or acknowledges an SOS over the HTTP API above.

**A Site Manager run as an application's endpoint** (the sidecar, the Node.js binding)
has no broker its application reads: there the same publications come on its event
stream (`GET /api/stream`, the binding's `stream()`) as live notices, beside the inbox's
items and the journal's events: `{"msg": "voice", "type", "body"}`, `type` one of
`voice.sos`, `voice.sos_realert`, `voice.sos_ack`, `voice.talk_start`, `voice.talk_end`,
`voice.transcript` (an `events` publication: `voice.` and its `event`), `voice.message` (`messages/CHANNEL`)
and `voice.presence` (`presence`, sent when it changes), and `body` exactly what the
broker gets. They are not journaled and nothing acknowledges them; a stream that connects
later gets none of those before it, so at its start read the state with `GET
BASE/api/presence` and `GET BASE/api/sos`. A reader that falls behind by more than the
room (`IDN_STREAM_VOICE_NOTICES`, the binding's `inbox.voice_notices`: 1024) loses the
oldest, never holding Voice up: the endpoint's `GET /api/health` counts them in
`voice_notices_dropped`. `voice.sos`, `voice.sos_realert` and `voice.sos_ack` have as much
room of their own, so talk never pushes an SOS out. A full Site Manager publishes on its broker as before.

**Recordings and backups.** Each recording is two things: its entry in Voice's store (the
`transmissions` table of `voice/voice.redb` in the Site Manager's folder, or with a
database store the schema `<schema>__voice`) and its sound. They are kept for the site's
`keep_days` (§11), then the entry and the sound go together (the file, and the object in
the bucket). The days are counted by Voice's own looks at the clock, once an hour, beside the
recording's times, so a clock that jumps removes nothing: more than a day between two looks, more
than 8 days from a stop to the next start, or a clock that went back count as no time at all, and
what is kept stays that much longer (and a day longer at most otherwise). The same goes for
messages, SOS alerts, notes, the log of who listened and the files set aside. A record that can't
be read is never removed by its age (`records_unread` in the status). Where the sound is kept is the host's setting, one of two:

| Store | Where the sound is | In the database's copy of the folder |
|---|---|---|
| `database` (the default) | a file `<data>/voice/rec/ID.vfr` | yes, with the other state files (with a database store; else the folder is the store) |
| `location` | a file in a storage location the host names: a folder, an S3-compatible store, an SMB share, a Google Drive (docs/MEDIA-API.md, "Storage locations"). They lie there as plain `.opus` files. Called *the bucket* below, whatever it is | only the files of recordings whose sound is still in the folder: those made before with `database`, those waiting to be sent, and `unlisted/` |

With `location`, a talk still records to `voice/rec/ID.vfr`; once it has ended and its entry is
written, the file is made into an Ogg Opus file and sent to the bucket, and the file is
removed only once the bucket has confirmed it. The entry then carries `place` (the location's
id and the folder in it) and `object`, the key:
`<site>/<yyyy-mm-dd>/<channel name or "direct">/<HHMMSS>-<who>-<id>.opus` (the
date and time UTC, from the talk's start; `who` the talker's stable id, never the name
shown: its `from_id` (`person:ab12` → `person-ab12`, `driver:…`, `handset:…`), a site
user's name where there is none; `site` the host's name for it, by default the
first 16 hex digits of the site CA's fingerprint; each part lower case letters, digits,
`-`, `_` and `.`, anything else `-`, at most 64 characters). While the bucket can't be
reached, recordings wait in `voice/rec/` and are tried again (5 s at first, twice as long
each time up to 5 minutes; also after a restart). One the bucket keeps refusing waits by
itself in the same steps, and the others go on. `GET /api/status` says how it goes:
`recordings` is `{"store", "waiting", "waiting_bytes", "last_error", "uploaded",
"delete_failed", "delete_waiting"}` (`waiting`: recordings in the folder not yet sent, `waiting_bytes` their
files' size; `last_error`: the bucket's last failure, until a call works again;
`uploaded`: sent since the start; `delete_failed`: objects left in the bucket, below;
`delete_waiting`: objects of removed recordings still to be taken out of their place),
and the Site Manager's `GET /api/health` gives the same as `voice_recordings`. Removing a
recording (`DELETE`, `keep_days`) removes its entry and file at once; its object is
removed too, from the place it was put in, whichever is in use now. While that place can't be
reached, it refuses the sign-in, or its location isn't in the list, the removal is
owed: counted in `delete_waiting` and tried again (after the same waits, also after a restart) until it is done. A bucket with
versioning or an object lock may refuse it (or only hide the object): a removal refused is
tried a few times (the host's setting, default 3) and then the object is left there for good,
counted in `delete_failed` and said once in the log. Playing a recording (`/sound`, `format=raw`, a message's
replay) reads its file while there is one, else its object; an object's sound has no gaps
where the talk paused (its packets play one after another). Changing the store later
leaves recordings where they were put, and they are played and removed there: those in
`voice/rec/` from there (a database store keeps its copy of their files as long as their
entries are there, and a start on an empty folder writes them back), the others from their `place`, as long as that location is
in the host's list.

**Recordings with no place noted** (`object` there and `place` null: a version that didn't
note it made them). At each start with a location, they are looked for in the location and
folder now set, in the background, and those found there have their place noted; one played from
there has too. Recordings made in several places: start once with the store set to each of
them. Until then such a recording answers 404 and its `error` says so; its removal is owed
(`delete_waiting`), also when the store refuses to say whether it is there (S3 does for a
missing object when the key may not list), and tried again at the next start. The log has one
line for each start with such recordings: how many were found, how many are left.

Backups: the Site Manager's own backup file (§SM.8) leaves `voice/rec/` out (it is large
and written while talks are recorded): copy that folder beside it, or back the data folder
up whole; an endpoint's snapshot (`POST /api/snapshot`) copies it with the rest, unless
asked with `"voice_recordings": false` (`snapshot(dir, { voiceRecordings: false })`). A
snapshot put back over a folder (`restore-snapshot DIR --replace`, `restoreSnapshot()`) leaves the
recordings it doesn't hold in place: those the restored database doesn't know are listed
again at the next start from the note beside each file (`voice/rec/ID.talk`), protected as they
were; one without a note is moved to `voice/rec/unlisted/` and deleted there after `keep_days`.
With
`location` the bucket is the recordings' backup: the folder only holds those still waiting.

**Who talked.** A recording's `from` is the name shown when the talk started (a handset's
driver's then, or `Handset NAME`), `from_id` who talked for good (`driver:…`,
`handset:…`, `person:…`; none for a site user, whose name is `from`), `handset` the
handset's name then and `handset_id` its id. A driver changing on a handset ends its talk,
so one recording is never two people's. Filter by person (`from_id`), by handset
(`handset`: its id, its name, or its key) and by channel independently; messages carry the
same four fields.

**Waveforms and loudness.** Once a talk's recording is written, the server decodes it
(48 kHz mono) on a thread of its own and keeps two things with it: `peaks`
`{"per_s", "pairs"}`, `pairs` base64 of signed bytes, a (lowest, highest) pair for every
`48000 / per_s` samples (full scale ±127, low values rounded down and high ones up, so a
quiet talk still shows), `per_s` the site's `peaks_per_s` (50) or fewer for a long talk so
that one waveform stays under 200 kB (a 30-minute talk: 41 a second); and `loudness_db`,
its integrated loudness (EBU R128, gated), LUFS to one decimal, `null` for silence or a
talk under 400 ms. `analysed` is true once both were worked out. A recording from before
(or one the thread missed: it keeps 1024 waiting at most) gets them with `POST
…/{id}/analyse`. A server built without Opus decodes nothing: recordings carry neither,
and `analyse` and `export` answer 501.

**Protecting a recording.** `POST …/{id}/protect` keeps it whatever the retention
(`keep_days` passes it by) and refuses its removal (409) until `DELETE …/protect`. Both are
audited (`voice.recording.protect`, `voice.recording.unprotect`); `?protected=1` lists the
protected ones.

**Who listened.** The site's program says who listened to a recording (`POST
…/{id}/listened` with `user`, now; `ms` how much of it was played) and reads it back oldest
first, a page at a time: give an answer's `next` as `after` for the next page (`null` once
there is no more). Entries, filters and pages are the media library's listened-to log's
(MEDIA-API.md, "Archive tier"), so one piece of code reads both. In an entry `at` is in
Unix seconds, `id` the recording's number as text, `how` is `play`, `machine` is empty
(Voice isn't told it) and `ms` is left out when it wasn't given; `on` is always true. For
the newest, ask from a time (`from`). These entries are kept for the site's `listened_keep_days` (365; 0: until deleted), also
after the recording itself is gone.

**The timeline's markers.** `GET /api/markers` gives what happened beside the recordings,
by time (`at_ms`, then `id`): each MARKER is `{"id", "kind", "at_ms", "end_ms"}` and what
its kind has (`null` where it has none):

| `kind` | `id` | What it has |
|---|---|---|
| `sos` | `sos:N` | `at_ms` its first press, `end_ms` when it was acknowledged (`null` while open), `by`, `from`, `from_id`, `handset` (its name), `handset_id`, `driver`, or for a person's `person` (their name) and `person_id`, `last_ms`, `count`, `position`, `text` |
| `message` | `msg:N` | `at_ms`, `text`, `from`, `from_id`, `handset`, `handset_id`, `channel` (its id), `to` (the two people of a direct message), `conversation`, `conversation_name` (a dispatch line's) |
| `note` or the program's own word | `note:N` | `at_ms`, `end_ms`, `text`, `channel` (or `null`: the whole site), `by`, `made_ms` |

A marker is listed when any part of it is in `[since_ms, until_ms)`. `channel` keeps that
channel's markers and those of no channel (SOS alerts, notes for the whole site);
`handset` keeps that handset's SOS alerts and messages only; `conversation` the messages of
that conversation (§4.4) and its driver's own SOS alerts only; `kind` lists the kinds to
keep (`note` matches notes of kind `note` only). SOS alerts are kept for `keep_days`;
messages as long as the retention keeps them; notes for `keep_days` from their end. A
note's `kind` is `note` or a word of `a`–`z`, `0`–`9`, `-` and `_` (32 at most; not `sos`
or `message`); its text 1 to 2000 characters. Adding and removing notes are audited
(`voice.marker.add`, `voice.marker.remove`).

**Exporting a time range.** `POST /api/recordings/export` makes one file of the talks
that started in `[since_ms, until_ms)` (one channel's, talker's, handset's or conversation's when asked;
with no `channel`, a talk recorded into several channels at once is taken once): decoded
and mixed on one 48 kHz mono timeline from the first talk's start, `real` keeping the time
between talks, `packed` shortening each gap longer than `packed_gap_ms` to it (talks over
each other stay so). With `level_match` (the default) each talk is brought toward the
site's `export_target_db` (−20 LUFS) from its `loudness_db`, by `export_range_db` (12 dB)
at most either way (a talk without one as it is); a limiter holds the mix under
`export_ceiling_db` (−1 dBFS). A chapter marks each talk, named `WHO · CHANNEL` (the
channel as it is called now, in a dispatch line ` to DRIVER` after it for a dispatcher's
answer; `to A, B` for a talk to people): in a WAV (16-bit) as a
`cue ` chunk and `LIST`/`adtl` labels, in Ogg Opus as `CHAPTER001=HH:MM:SS.mmm` and
`CHAPTER001NAME=…` comments. A talk whose sound can't be read is silence in its place
(`X-Voice-Export-Missing` counts them). Limits, the host's (not site settings): a range of
4 hours at most and 2 hours of sound at most (413 with the limit in its message; ask a
shorter range, one channel, or `packed`); one export at a time per site (429 with the code
`busy` while one is made and sent).

In place of the range, `ids` names the recordings: 1 to 1000 of them (the host's
`export_max_ids`), in any order, one named twice taken once. Not both `ids` and a range,
and none of `channel`, `from_id`, `handset`, `conversation` with `ids` (400). Every recording named is in
the file: two recordings of one talk (it went into several channels) are both mixed in, so
name one of them. An id no recording has refuses the whole export (404, naming the first
few). The range's limit doesn't apply; the 2 hours of sound do, and `real` counts the time
between the talks: for talks far apart (hours, days) ask for `packed`. The file's name has
the first talk's start and the last one's end. The rest is as for a range.

The file is written in Voice's folder as `export-….tmp` while it is made and sent, and
removed after (one left by a stop is removed at the next start). Audited
(`voice.recording.export`; with `ids`, the first 100 of them, and `ids_more` how many
others).

**When the store fails.** A message, a recording's entry or an SOS record that the store
can't take is kept and tried again (after 0.5 s, growing to 15 s). It is also saved to
`voice/waiting.jsonl` and written at the next start. About 32 MB can wait: past it a text
message is refused (its sender gets an error); recording entries and SOS records are kept
up to twice that, then counted in `store.lost`. Meanwhile removing or protecting a
recording answers 500, and a recording that isn't found may answer 500 instead of 404.

While a talk is recorded, and until its entry is in the store, a note of whose it is lies
beside its sound file (`voice/rec/ID.talk`, JSON). A recording whose entry never reached the
store (the database gone at the stop, a crash) is listed at the next start from that note
and the file: it ends where its sound does, and has `cut_short: true` when the program ended
without a stop. Sound is written to the file every 200 ms, so a killed program loses at most
about that much of a talk. It isn't synced to the disk: a power cut also loses what the
operating system hadn't put there yet (some seconds, up to about half a minute, by the
system's own settings).

`recordings_cut_short` in the status counts the recordings whose sound ends before their talk
did, since the start: those the disk didn't take whole (kept with `cut_short: true`, or not
kept at all when nothing could be written), those with packets left out (the log says how
many) and those listed with `cut_short: true` at this start.

Beside each recording's file there is a note (`voice/rec/ID.talk`: its entry, with who
protected it and when), kept for as long as the file is there. A file whose entry the database
doesn't have (an older database put back) is listed again from it at the next start. A
recording's file with neither an entry nor a note that can be read, or with no sound in it that
can be read, is moved to
`voice/rec/unlisted/YYYY-MM-DD/` (UTC, the day it was set aside), not deleted. It is moved
once: the same sound coming back into `voice/rec` (written again from the database's copy of
the folder) is removed there. The file set aside is deleted for good `keep_days` after that day
(0: never), whether or not the recording was protected: protection is in the entry. The action
is audited (`voice.recordings.set_aside`); an empty file is deleted. A file that can't be looked
at stays where it is and is said in the log. No recording is written over a file that is there:
it takes the next free number.

The Site Manager's `GET /api/health` has the same states in `voice`, without the errors'
texts, and names what is wrong in `voice.problems`, the recordings' disk almost full
(`disk_low`) among it (docs/HOSTING.md).

**Transcripts.** A recording's speech written out, made only when asked (nothing is
transcribed by itself), by the transcriber the host program gives Voice: whisper, run in
a worker process at the lowest priority so it never takes the machine from the sound, one
job at a time by default. Once made a transcript is kept with its recording, so asking
again answers at once; it goes with the recording (`DELETE`, `keep_days`), stays while
the recording is protected, and may be removed by itself (`DELETE …/transcript`). A
recording may have one in each of several languages; its entry lists them
(`transcripts`).

A TRANSCRIPT is `{"language", "model", "made_ms", "duration_ms", "text", "segments":
[{"start_ms", "end_ms", "text"}]}`: `language` the one it was made in (for `auto`, the one
whisper heard), `made_ms` when, `duration_ms` the recording's length, `text` the whole of
it, and each segment's times from the recording's start (add its `start_ms` for the
clock). Lines whisper is known to make up over silence or noise are left out.

A JOB is `{"job", "clip" (the recording), "language", "model", "state", "progress",
"text", "error", "by", "queued_ms", "started_ms", "ended_ms"}`: `state` `queued`
(waiting its turn), `running`, `done`, `failed` (`error` says why: the worker process
ended, the sound can't be read, the recording was removed meanwhile, …) or `cancelled`;
`progress` 0 to 1; `text` what is made so far (its last 4000 characters). A job runs to
its end whoever asked it and whether they wait: poll `GET …/transcript` or the jobs, or
follow the `transcript` events (§10's MQTT, or `voice.transcript` on an endpoint's
stream). Asking for one already under way gives that job, not another; a job for `auto`
counts for any language until it ends. Voice keeps its own queue (`transcript_queue`,
200 jobs; past it 429) and hands the transcriber `transcript_jobs` (1) at a time; a
worker that dies fails that job with the reason, and the next one runs. A recording
asked by itself goes before those of a call for many (below), first come first served
among each; asked by itself while such a call has it waiting, its job moves up. A job
already handed to the transcriber is not interrupted. The jobs are listed in the order
they run. Cancelling a job, or removing a recording or its transcript, stops it within a
few seconds. Jobs are not kept over a restart: ask again (those finished are kept).
Making, removing and cancelling are audited (`voice.recording.transcript`,
`voice.recording.transcripts`, `voice.recording.transcript.remove`,
`voice.recording.transcript.cancel`).

The language is whisper's code (`en`, `es`, `fr`, `de`, …) or `auto`; the model one of
`tiny`, `base`, `small`, `medium`, `large-v3-turbo` (every language) or `tiny.en`,
`base.en`, `small.en`, `medium.en` (English only, better at it), as the host installed
them. With none named the host's transcriber picks one it has that hears the language
(English: an English-only one first; `auto`: one of every language). A language or model
it hasn't is refused (400) with the models it has in the reason.

Many at once: `POST /api/recordings/transcripts` with `ids`, or a range (`since_ms`,
`until_ms`, and the list's filters). For a range only those with none kept in the
language (`auto`: none at all) and none under way are taken, the newest `limit` of them,
queued oldest first; `more` true says others were left: ask again (those queued now are
passed by). By `ids` each is said for: `queued`, `kept` (one is kept: none made), `already`
(under way) or `missing`. A call for many leaves a tenth of the queue free (at least one
place, unless the queue is 1) for recordings asked by themselves: with the default queue
of 200 it adds jobs only while fewer than 180 wait or run. `full`: that room was taken
before all were queued.

Searching: `GET /api/recordings/search?text=…` looks through the transcripts kept, any
case (`whole_word=1`: as whole words, no letter or digit just before or after), filtered
and paged as the list is (`limit` counts recordings). Each hit is a recording and one of
its languages: its entry (`recording`), and the segments that have the text (two side by
side where it runs from one into the next), each with `at_ms`, its time on the clock.

Where the models are is the host's: IDN's hosts keep them in the `models` folder of the
state directory, one file each, `ggml-NAME.bin`, the same files live captions use. Nothing
is downloaded for a transcript: install a model first (`idn captions … --model NAME`
fetches it once, or copy the file in; each is checked against its known size and hash
before its first use). A server whose host gave no transcriber, or one built without
Opus, answers 501 to the calls that make transcripts and to the jobs' list, saying why;
those kept can still be read, searched and removed.

## 11. Settings

`POST BASE/api/settings` with only the fields to change (each checked; 400 outside its
range, for a name that isn't a setting, or for a `dispatch` entry with a field other than
`user`, `role` and `talk` or naming neither a user nor a role); `GET` gives `{"settings", "users", "quic",
"settings_error"}` (`quic`: where IDN's link is offered, as in `hello`, or `null`).

While the site's settings can't be read, `settings_error` says why, Voice runs on the
defaults, removes no recording by itself and tries again every 30 s (a `DELETE` of a
recording still works). A `POST` then answers 409 unless it gives both `keep_days` and
`listened_keep_days`: the save replaces all settings. A damaged record is kept beside the
new one.

| Setting | Default | Range | |
|---|---|---|---|
| `voice_on` | true | | voice on this site ("Switches" below) |
| `messaging_on` | true | | text messages on this site |
| `role_switches` | {} | | `{ROLE: {"voice", "messaging"}}`, each true, false or left out: voice and messaging by role; the object given replaces the one there |
| `data_on` | true | | app data on this site (§4.5) |
| `data_max_bytes` | 16384 | 1024–32768 | an app data payload at most, either way |
| `data_per_min` | 600 | 10–6000 | app data requests a session may send a minute |
| `data_timeout_s` | 10 | 1–60 | the site's program has this long to answer one |
| `data_piece_bytes` | 4096 | 1024–16384 | app data longer than this goes over a WebSocket in pieces of this size |
| `data_keep_s` | 60 | 0–3600 | a push is kept this long for an app that acknowledges them and hasn't yet; 0: none is kept |
| `data_keep_count` | 32 | 1–256 | pushes kept for one app at most |
| `data_keep_bytes` | 524288 | 32768–8388608 | and bytes of them (one alone may be longer) |
| `data_state_s` | 300 | 10–3600 | what became of a push can be asked for this long |
| `keep_days` | 30 | | recordings and messages kept (0: until deleted) |
| `dispatch` | [] | | users and roles with dispatch (`[{"user"} or {"role"}]`) |
| `dispatch_waits_for_dispatch` | false | | a dispatcher doesn't cut another off: a half-duplex channel where one talks is `busy` for the others, and their all-calls leave it out (false: the last to talk takes the floor); in a dispatch line for each conversation (§4.4) |
| `max_channels` | 100 | 1–2000 | channels the site has at most, and an assignment names at most (those there stay when it is set lower) |
| `resume_s` | 120 | 0–3600 | a dropped handset's session waits (0: not at all) |
| `store_forward` | true | | keep sound for a handset whose link is down |
| `store_forward_s` | 30 | 0–300 | ... this long (a channel's own wins), and 5 s more for the handset's reconnect after an outage that long |
| `ws_queue_s` | 10 | 1–60 | sound kept for a slow WebSocket link (a handset's: the longer of this and `store_forward_s`, and kept after sending) |
| `frame_budget_mb` | 64 | 8–4096 | sound queued for all sessions together; one session holds an eighth at most, a guest's a 64th (64 kB at least); past any of them its own oldest go. A quarter more is kept for sessions that hold little, so those that don't read take nobody else's sound |
| `code_hours` | 24 | 1–720 | an enrolment code's life |
| `code_length` | 10 | 10–16 | an enrolment code's characters |
| `enrol_per_minute` | 5 | 1–100 | wrong codes a minute per address (IPv6: per /64) |
| `enrol_all_per_minute` | 60 | 1–10000 | ... for the whole site |
| `plain_handsets` | false | | accept handset credentials, enrolment and provisioning over plain HTTP (people's credentials and site tokens too) |
| `person_ttl_s` | 43200 | 60 – `person_ttl_max_s` | a person's credential works this long when the program gives no `ttl_s` (§5) |
| `person_ttl_max_s` | 86400 | 60–2592000 | ... and at most |
| `guests_per_address` | 10 | 1–1000 | guests connected at once from one address (behind a trusted proxy, the client's) |
| `guests_all` | 200 | 1–10000 | guests connected at once on the whole site; from one IPv6 /64 a quarter of them (50), or `guests_per_address` where that is more |
| `guest_record_session_min` | 60 | 0–1440 | minutes of one guest's session's talk recorded. Past this or one of the next two guests talk on unrecorded (`guests_unrecorded` in the status, and the audit's `voice.guests_unrecorded`, once a day each); 0 in any: guests are never recorded. More than 64 kbit/s counts as more time |
| `guest_record_channel_min` | 480 | 0–100000 | ... of all guests' in one channel, a day (24 hours from the first) |
| `guest_record_all_min` | 1440 | 0–100000 | ... of all guests' in all channels, a day (at most 700 MB) |
| `auth_waiting` | 64 | 1–10000 | WebSockets (`?auth=first`) waiting for their sign-in at once |
| `auth_waiting_per_address` | 8 | 1–1000 | ... from one address (IPv6: per /64) |
| `sos_merge_s` | 5 | 0–60 | SOS presses this close are one |
| `sos_per_min` | 10 | 1–600 | times a minute dispatch is told of one handset's or person's presses (§9) |
| `sos_realert_s` | 30 | 0–3600 | an open SOS sent to dispatch again (0: never) |
| `sos_restore_h` | 24 | 0–720 | after a restart, unacknowledged alerts last pressed within this many hours are open again (0: none) |
| `talk_silence_s` | 3 | 1–60 | a talk without sound ends |
| `talk_first_s` | 10 | 1–120 | ... before its first packet |
| `jitter_start_ms` | 200 | 20–5000 | clients' jitter buffer to start |
| `jitter_max_ms` | 2000 | start–20000 | ... and at most |
| `latency` | `standard` | `standard`, `low`, `datagram` | 20 ms frames; 10 ms frames and a small jitter start; as `low` plus sound as QUIC datagrams on the link (§12); the default of channels without their own |
| `low_jitter_start_ms` | 20 | 10–5000 | in `low` and `datagram`, the jitter start at most |
| `idle_timeout_s` | 30 | 20–600 | a silent session ends |
| `ping_s` | 10 | 2 – half the idle timeout | how often clients ping |
| `link` | true | | IDN's link (QUIC, §12) offered where the Site Manager runs its listener |
| `link_connect_ms` | 3000 | 500–30000 | give QUIC this long to connect, then use the WebSocket |
| `link_retry_s` | 60 | 5–3600 | on the WebSocket, try QUIC again this often |
| `link_keepalive_ms` | 5000 | 1000–60000, below the idle timeout | QUIC keep-alive (its idle timeout is `idle_timeout_s`) |
| `peaks_per_s` | 50 | 1–200 | each recording's waveform: pairs a second (a long one's fewer, §10) |
| `listened_keep_days` | 365 | 0–3650 | who listened to which recording kept (0: until deleted) |
| `export_target_db` | −20 | −40 to −10 | an export's talks brought toward this loudness each (`level_match`), LUFS |
| `export_range_db` | 12 | 0–24 | ... by this much at most either way, dB |
| `export_ceiling_db` | −1 | −12 to 0 | an export's peaks held under this, dBFS |
| `transcript_language` | `en` | `auto` or a language's code | a transcript's language when the request names none |
| `transcript_model` | empty | a model's name | ... and its model (empty: the host's choice) |
| `transcript_queue` | 200 | 1–10000 | transcript jobs waiting or under way at most; past it a request gets 429 (a call for many stops a tenth sooner) |
| `transcript_jobs` | 1 | 1–8 | transcript jobs handed to the host's transcriber at once |
| `transcript_bulk_max` | 100 | 1–1000 | recordings one `POST /api/recordings/transcripts` queues at most |

Clients take `ping_s`, `idle_timeout_s`, `resume_s`, the jitter values and the `link_*`
values from `hello` (`link`, and each channel's own), not from constants.

The host program sets an export's limits, not the site (`VoiceConfig`):
`export_max_range` (4 hours), `export_max_sound` (2 hours) and `export_max_ids` (1000
recordings named by their ids).

### Switches: voice and messaging

Voice and text messages can each be off, at four levels:

| Level | Where | Default |
|---|---|---|
| the site | `voice_on`, `messaging_on` (settings) | on |
| a channel | its `voice`, `messaging` | on |
| a role | `role_switches` (settings) | no rule: on |
| a person | `PUT BASE/api/switches/{key}`, or with an assignment (§5) | `null`: their roles' |

Something is on for someone where the site, the channel and the person all have it on. A
person's own switch goes before their roles'; of several roles with a rule, one that is on
is enough. Administrators have no exception.

- **Voice off:** no talk, call, in-ear feed, talk source, IDN source or replay. Sign-in,
  presence, joining channels and texts go on. A talk or call under way ends (`why`
  `voice switched off`); an all-call goes on in its other channels. Recordings made before
  stay listed for administrators.
- **Messaging off:** no text is sent (`POST BASE/api/messages` and the MQTT `messages/…`
  too) or read. Those kept stay kept until their time, and are there again once it is on. A
  text to someone who alone has it off is kept for them and not told.
- **Both off:** sign-in, presence and SOS. A channel can't be joined then; who is in one
  stays in it.
- **SOS** works in every combination, with its text.
- **App data** (§4.5) has a switch of its own, `data_on`, for the whole site alone: neither of
  these touches it. Off, requests and pushes are refused (`turned_off`) and what waits is
  dropped; `features.data` tells the clients.

A change counts at once: sessions stay, each client whose own has changed gets `features`
and `channels`, and on again needs no new sign-in or join. What is refused has the code
`turned_off` and says for whom: "messaging is switched off for this site", "… for this
channel", "… for you".

## 12. IDN's link (QUIC): the handsets' first choice

Voice over IDN's link (spec §V.14): QUIC (TLS 1.3) with **connection migration**, so a
phone moving between Wi-Fi and cellular, or a truck changing tower, keeps its
connection with nothing to resume. The same session as the WebSocket's, in the same
messages.

**Connecting.** UDP to each `HOST:PORT` in turn: the host you reached the server by at
`link.quic.port`, then `link.quic.addrs` (at enrolment: the answer's `link`). ALPN
`idn-voice/1`; as the TLS server name (SNI) send `link_server_name` (`link.quic.server_name`)
when you have it, else any name (the certificate is checked by its pin, not its name);
no client certificate. A program that hosts several sites on one UDP port (a shared door)
gives each connection to the site its server name names: one that sends another site's
name, an address or no name there reaches no Voice (the handshake fails), so a client
of your own must send it. On a site's own port any name is taken. Check the server's leaf certificate against `link_cert_sha256`
(§3.2) and refuse anything else. Keep-alive every `link.link_keepalive_ms` (5000); idle
timeout `link.idle_timeout_s`. No 0-RTT. Take QUIC datagrams (advertise a datagram
receive buffer): they carry sound in the `datagram` mode (below).

**The stream.** Open one bidirectional stream (a second is for app data alone, §4.5). Each direction is a sequence of frames:

| Bytes | Field |
|---|---|
| 0–3 | length (u32, little-endian) of what follows: the kind byte and the payload |
| 4 | kind: 0 JSON, 1 sound |
| 5– | payload: kind 0, one JSON message as on the WebSocket (UTF-8); kind 1, one sound message as the WebSocket's binary one (§7) |

A frame (kind and payload) to the server is 1 byte to 64 KiB; from the server, up to
4 MiB (`history`, `missed`, a large site's `presence` or `hello` pass 64 KiB). Longer
or empty ends the connection (CONNECTION_CLOSE code 2). Unknown kinds are skipped. The
server takes at most 256 KiB ahead of its reading, on the whole connection (this stream and
app data's together): a client that writes faster waits (QUIC flow control). It has at most
256 KiB sent to you and not yet acknowledged, both streams together too; the rest waits in
its own queues. A client that stops reading has
its connection closed (code 0, the reason `too far behind` or `not reading`): resume.

**Datagrams (the `datagram` mode).** While a talk's mode is `datagram` (its channel's
entry says `"latency": "datagram"`; for an all-call, a call or a talk to a person,
`hello` or the latest `settings`), send its sound as QUIC datagrams instead of kind 1
frames:
each datagram is a `2`, the talk start's number `n` (as your `talk` on gave it) and the
packet's `seq` in that start (both u32 little-endian), then the Opus packet (no length,
no frame kind). `seq` counts from 0 at each start sent and goes up by one for every
packet of it, the ones sent as kind 1 frames included. Send a start's first packets as
kind 1 frames until the server's `talking` on with that `n` has come (and none of
them still waits to be written), then datagrams: one sent before the server has that
start would be dropped (datagrams with `n` 0, or an `n` not the talk's, always are).
The server forwards your packets in your `seq` order: a gap is passed on to listeners
as a loss, a late or repeated packet dropped. At most 200 datagrams a second are taken
from a connection (twice the mode's 10 ms frames); more are dropped. It sends a `datagram` talk's sound to you as datagrams too,
each exactly the binary message of §7 (kind, talker, channel, seq, packet), if you
advertised datagram support. Nothing is resent: treat a `seq` gap as a loss (Opus
concealment or skip). A message larger than the path's datagram size
(`max_datagram_size`) goes as a kind 1 frame instead (its `seq` still counted); JSON
always goes on the stream. In other modes don't send datagrams (the server drops them,
from the moment a channel's mode changes away from `datagram` too), and a client on the
WebSocket keeps the reliable way (held through a drop) whatever the mode. Sound that
came as datagrams is not kept for a resume; sound made while the link is down is
dropped, not held.

**Signing in.** Open the stream and send the first frame within 10 s of connecting
(one deadline for both):

```json
{"t": "auth", "credential": "idnv1.h4kq2x7ma.n3…", "resume": "q3…", "have": "17:204,23:9",
 "data_ack": 1, "data_from": "n7…"}
```

`resume` and `have` as on the WebSocket (§6), only when coming back; `data_ack` and
`data_from` only from a client that acknowledges app data (§4.5). An app signed in
as a site user gives its site token (`idn1.…`, §2) as `credential`; a person the site's
program signed in, its credential (`idnp1.…`, §5); the site's program may give its
Bearer token (the API key); no cookies, no guests. The WebSocket takes the same frame
as its first message with `?auth=first` (§2).
The answer is `hello` (§4.2), then everything as on the WebSocket; or
`{"t": "error", "what": "auth", "error": "…", "code"}`: close the connection then (the server
closes it with code 1 after 2 s). Errors: `not an enrolled handset (revoked, or enrolled
again)`, `not a sign-in of this site (withdrawn, replaced or expired)` (a person's),
`not a credential of this site`, `the first frame is auth`, `QUIC is off on
this site: use the WebSocket`. With `code` `internal` (`your settings can't be read now; try
again`) nothing is wrong with the sign-in: connect again later, as after a lost link. The
WebSocket answers so too, in place of `hello`.

**Busy.** A port with many connections not yet signed in has no room for more for a
moment: 64 in all or 8 from your address (the connection is refused: QUIC's
`CONNECTION_REFUSED`), or, on a port several sites share, 16 for one site (closed right
after the handshake with application code `0x11`, reason `busy: try again`). Nothing is
wrong with the path: try QUIC again soon, at random (so a site's handsets coming back
together spread out), 1–5 s after the first such answer and 2–10 s after each next, up
to 5 in a row; only then count it as QUIC failing (step 2 below). The library does this
by itself (`link_busy_first_ms`, `link_busy_then_ms`, `link_busy_tries` in its
configuration), connecting and while on the WebSocket alike, so a rush of handsets past
the limit all get in without anyone's help.

**Fallback and retry.**

1. Try QUIC first, giving it `link.link_connect_ms` (3000 ms; before the first `hello`,
   3000) across the addresses.
2. Not connected (UDP blocked, a carrier dropping it, `quic: null`, an auth error saying
   it's off, a busy port past its tries): use the WebSocket (§4) as before. A busy answer
   within its tries is tried again soon instead (above).
3. On the WebSocket, try QUIC again every `link.link_retry_s` (60 s) in the background
   (a busy answer: again soon, as above).
   When it connects, sign in with the newest resume token and your `have`: the session
   moves to QUIC (`hello` `resumed: true`) and the server ends the WebSocket (`bye`
   "resumed on another connection"); then close the WebSocket.
4. QUIC that dies (the idle timeout, a phone that slept): reconnect at once with resume
   and `have`, QUIC first, then the WebSocket (§6's back-off). A path can die without a
   word (UDP blocked mid-talk) while QUIC's idle timeout still runs: the library treats
   a `ping` unanswered for `link_connect_ms` (at least 2 s), with nothing else from the
   server meanwhile, or for three times that whatever comes (only the way up may be
   dead: the others are heard, and nobody hears you), as a dead link, and a client of its
   own should do the same. Give
   a ping also the time the data sent ahead of it takes on a slow uplink (the library:
   at 32 kbit/s, for what isn't yet confirmed, with 60 bytes of framing a message), or a held talk's burst on a slow
   uplink looks like a dead link, and the burst is sent again and again.
   A session ended with `bye` "resumed on another connection" or "this handset
   connected again" just after it connected was taken by one of the client's own
   overlapping tries: resume at once, but only for as many in a row as your own tries
   can explain (one fewer than you start at a time); more is another copy of the app
   connecting at the same moments, so wait your growing back-off before each next try.
   A link that drops with no `bye` was not taken: don't count it as one.
   "resumed on another connection" later, over and
   over: another copy of the app holds the session; stop (the library: after three in
   a row).
5. The site turns `link` off: QUIC sessions end with `bye` "QUIC is off on this site";
   resume on the WebSocket at once (and stop retrying QUIC until `hello` or a `link`
   message offers it again). When the setting changes (off or on again), every session
   on the WebSocket gets `{"t": "link", "link": {…}}`, the same block as `hello`'s
   `link`: with `quic` offered again, try it within a few seconds (the library: 1–5 s,
   spread so a site's handsets don't sign in at once) rather than at step 3's next
   retry.

On a `bye`, close the connection (the server waits up to 2 s for you to, so the `bye`
isn't lost under its close). Signing off: send `{"t": "bye"}` and close.
