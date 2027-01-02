# idn-voice-server

IDN Voice's server: the library that starts Voice and keeps it running, and the program
`idn-voice-server`, which runs it beside a Site Manager instead of inside one. Talks, calls and
the phones connected then go on while that Site Manager restarts or is updated.

Voice itself is `idn-voice`; its API is in [docs/VOICE-CLIENT.md](../../docs/VOICE-CLIENT.md).

## Running it

1. Start the Site Manager with Voice elsewhere: `voice: 'elsewhere'` for an endpoint in Node.js,
   `voice_elsewhere: true` beside `voice: true` in Rust (`host::Config`, `SidecarOptions`),
   `IDN_VOICE=elsewhere` for the program `idn-site-manager`.
2. Start `idn-voice-server --data DIR` with the same folder, as the same account, on the same
   machine. In your own program: `idn_voice_server::run(Config::new(DIR))`; the `Server` it
   returns runs until it is stopped (`stop()`) or dropped. It blocks: from async code call it on a
   thread that may wait.

Voice's data stays where it was (`DIR/voice/`, or the schema beside the Site Manager's in
Postgres): nothing is converted, and going back is the option set back, once `idn-voice-server` is
stopped. Only one of the two can have the store open: the other waits and tries again. A second
`idn-voice-server` on the same folder ends with an error and changes nothing there
(`voice/server.lock` is held locked by the one that runs).

The very first start needs the Site Manager once: Voice starts as soon as that answers. After that
`idn-voice-server` starts without it, on what it last knew.

| Setting | Default | What |
|---|---|---|
| `IDN_DATA`, `--data DIR` | the Site Manager's usual folder | the Site Manager's folder |
| `IDN_VOICE_HTTPS` | port 29203 on every address | Voice's HTTPS for handsets: `ADDR:PORT`, a port, or `off` |
| `IDN_VOICE_LINK` | the HTTPS port's number, UDP | IDN's link for handsets, a port of Voice's own |
| `IDN_VOICE_LINK_PUBLIC` | the site's outside names, with that port | where that link is reached from outside (`HOST:PORT`, comma separated), when it is forwarded as another port or at another name |
| `IDN_VOICE_LOCAL_PORT` | 29205 | the port on 127.0.0.1 for programs on this machine; 0: a free one. The default taken by another program: a free one, said in the log |
| `IDN_VOICE_URLS` | none | more addresses for handsets (a tunnel straight to this program). The Site Manager's own public ones are known without it |
| `IDN_VOICE_SITE_REFRESH_S` | 5 | how often the Site Manager is asked what changed |
| `IDN_VOICE_SITE_AWAY_S` | 600 | how long its last answer is believed; 0: for ever |
| `IDN_VOICE_SITE_RECORD_TRIES` | 10 | how often a record the Site Manager fails to take is tried, once at each look, before the ones after it are tried in its place |
| `IDN_VOICE_START_TOLD_S` | 30 | how long Voice may take to start, tried again meanwhile, before the event `voice_failed` says that it couldn't (0: at once; a wrong setting or a damaged database: always at once) |
| `IDN_VOICE_TRANSCRIPT_MODELS`, `_WORKER`, `_IN_PROCESS`, `_THREADS` | off | transcripts of its recordings, as at the Site Manager, in a build with the feature `transcripts` |
| `IDN_STORE` and what goes with it | `voice.redb` | as the Site Manager's, with its store in Postgres |

Voice and messaging, or voice alone, is the Site Manager's to say, by its own options (`messaging:
false`, `IDN_MESSAGING=off`): the Voice server takes them from it when either starts, by the rule
they have with Voice in the Site Manager. An option counts where it differs from the last start's,
so a switch changed since stays over a restart with the same options. `IDN_VOICE` and
`IDN_MESSAGING` in the Voice server's own environment say nothing.

`IDN_NODE`, `IDN_VOICE_ORIGINS` and `IDN_LOG_JSON` count too. Give `IDN_TRUST_PROXY` the same value
at both programs: a request the Site Manager passes on is judged here, by the address it came from
there. The Site Manager's `settings.env` isn't read.

With the store in Postgres, `DIR/voice/` still needs a disk that lasts: what is known of the site,
the records that wait for the Site Manager, the certificates handsets have pinned and the
recordings are files there, and this program doesn't copy them into the database.

## Where it is reached

Handsets use its HTTPS port and its link. The Site Manager's `GET /api/v1/voice` (an endpoint's
`GET /api/voice`, `voiceInfo()`) tells where Voice is, as its server last said it, with
`"elsewhere": true` and `local`.

`/voice` on the Site Manager's own ports, and through its tunnel, goes on working: requests and
WebSockets are passed on with their credential as it is, so a program that makes its channels with
the site's API key there needs no change. While the Voice server doesn't answer they get
`not_reached` (503). A phone connected that way loses its connection when the Site Manager
restarts; one on Voice's own HTTPS port or link doesn't.

`local` is `http://127.0.0.1:29205/voice`: the administrators' API for programs on this machine
(`local` + `/api/channels`, …), with the Site Manager's API key as `Authorization: Bearer`. It
answers while the Site Manager is away too. The same API is on the HTTPS port.

`setFeatures()`, `setVoiceOrigins()`, `voiceSessions()` and app data at the Site Manager are asked
of the Voice server, and refused with `not_reached` while it doesn't answer.

## While the Site Manager is away

- Sessions, talks, calls, recordings, handsets and people the site's program signed in: as ever.
- Site tokens (`app:voice`) sign in, checked with the site's public key. So do tokens for names on
  no user list (`phone:7`), which are never taken for removed users.
- The site's API key, and people signed in at the Site Manager (their cookie), go on when Voice's
  server had seen them before, however long ago, for all of `IDN_VOICE_SITE_AWAY_S`, and over a
  restart of the Voice server meanwhile. One it hasn't seen is refused with `site_away` (503).
  (While the Site Manager is there, one that couldn't be asked about in time, 3 s, is refused with
  `busy`. Neither says that the key is wrong.)
- What needs no asking is refused as ever, `not_signed_in` (401): a token (`idn1.…`) that isn't whole,
  that the site didn't sign, that is for another site or program, that is past its date, or that was
  withdrawn when the Site Manager was last heard. A key of any other form and a cookie say nothing of
  themselves, and whether a named key of the site is good only the Site Manager knows.
- A name and password can't be checked: `site_away` (503).
- App data has nobody to go to: a request is refused with `site_away` at once. What became of pushes
  made before isn't told either; the program asks for it (`dataState()`) when the Site Manager is back.
- Audit records and publications wait in `voice/host-queue.jsonl` (at most 10,000 and 2,000; past
  that the oldest go, an SOS last) and are handed over in order. One that waited has `happened_ms`
  in its detail. Each is taken once, a Site Manager killed while it takes some included: an audit
  record's detail says which it is (`record`). An SOS that was just being taken then comes again
  rather than be lost. Audit records and an SOS are synced to the disk as they come; a power cut may
  cost the last of the other publications. With an older copy of the folder put back, all that
  comes from then on is handed over as ever.
- A record the Site Manager answers for but can't take holds up those after it for
  `IDN_VOICE_SITE_RECORD_TRIES` looks. Then it is tried once more, and the next one in its place; once
  that is taken the first is left out and named in the log. Only a record that was itself tried that
  often is left out, and a try counts only when the Site Manager takes records right after it (it is
  asked with an empty list). While it takes none, all wait, however long. Records that wait, or that it
  takes long over, hold up no sign-in: they are handed over on a thread of their own.
- A damaged line of `host-queue.jsonl` is left out, with a copy of the file kept beside it
  (`host-queue.jsonl.bad-…`) and a line in the log; a file that can't be read at all is moved aside
  under such a name.
- After `IDN_VOICE_SITE_AWAY_S` the site's users' sessions end and the API key is no longer taken.
  Pushes kept for their apps stay kept, `data_keep_s` from when each was made.
  Handsets, and tokens for names on no user list, go on. The time is counted by a clock that isn't
  set, so correcting the machine's changes nothing. Over a restart of the Voice server only the
  machine's own can tell: set forward or back in between, the time is that much shorter or longer.

**A token withdrawn while the Site Manager is away can still sign in until it is back**: the Voice
server learns of it with the next answer. The token's own expiry bounds that. The same goes for a
user removed and a password changed.

Keys and cookies are kept as their SHA-256. While the Site Manager answers, those used since the
Voice server started are confirmed at every look (5 s): a program's key for as long as the site knows
it, a person's cookie until 24 hours after its last use. One that is the site's no longer ends at
that look. One known from the disk alone is asked about when it is next used, and dropped 24 hours
after the site last confirmed it. While the Site Manager is away nothing is dropped. At most 1024
are kept, those unused for longest dropped first.

The Voice server's health (`Server::health()`, and `site` in Voice's `GET /api/status`) has
`site`: `reached`, `away_s`, `waiting_audit`, `waiting_events`, and `problem: "site_away"` after 30
seconds.

The other way round the Site Manager's health has `voice_elsewhere` (`reached`, `heard_ms`), the
Voice server's own problems in `voice` and `voice_error`, and `voice_error: "voice_away"` once a
Voice server that was there isn't heard for `IDN_VOICE_SERVER_AWAY_S` (30 seconds; the Site
Manager's setting). The event `voice_failed` with `part: "away"` says so too.

## Who stays signed in when the Voice server restarts

| Signed in with | |
|---|---|
| a site token (`app:voice`) | stays: checked with the site's public key |
| a handset's or a person's own credential | stays: in Voice's store |
| the site's API key, another program's key | stays |
| a login at the Site Manager (its cookie) | stays until the Site Manager restarts: those logins are in its memory |
| a name and password at Voice itself | **ends**: signed in again |

The last one is as with Voice in the Site Manager, where those logins end with each restart of the
Site Manager; here they outlast that one's restarts, and end with the Voice server's.

## Between the two programs

The Site Manager listens for its Voice server on a port of 127.0.0.1 of its own, over TLS. It
writes the port and the certificate's SHA-256 to `voice/host.addr` and, once, a random key to
`voice/host.key` (mode 0600; it keeps the key's SHA-256 only). The Voice server listens for the
Site Manager in the same way, with the same key, and says where in `voice/server.addr` while it
runs. The calls are in `src/wire.rs`; no other program is meant to make them.

## Backups

A backup or a snapshot of the site asks the Voice server for a consistent copy of its store. When
it gives none the backup is made without Voice's store and says so: in the log, and in a snapshot's
`voice_left_out`. A Voice server that is stopped has its store copied as before.

To restore: stop the Voice server, restore at the Site Manager and start that, then start the Voice
server again. While the Voice server runs a restore is not put in place: the Site Manager's start
(and `restore-snapshot`) is refused, and says to stop it. A backup staged while the Voice server runs
says so already then, in the answer (`stop_first`) and in the log.

## After it was killed

A Voice server that is stopped tells the site's program that each session ended. One that was killed
can't: the program hears no `ended` for them, and the new one numbers its sessions from 1 again. Read
the sessions again (`voiceSessions()`) when Voice is back. Pushes it kept for apps out of reach are
gone with it, untold. The site's retained `presence` on MQTT
stays as it was until the new one has written its own.

## Not there yet

- **Recordings to a storage location.** They stay in `voice/rec/` on this machine, whatever location
  is set at the Site Manager (its log says so), and those sent to one earlier can't be played until
  Voice runs in the Site Manager again.
- **The router's port mapping** for Voice's own link: forward its UDP port by hand, or let phones use
  the Site Manager's address.
