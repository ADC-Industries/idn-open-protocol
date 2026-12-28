# idn-iem: in-ear monitoring for phones

The desk's IEM flow (spec/extensions/idn-iem.md) and the **phone mixing library** that
takes it: a musician's phone receives the desk's IEM channels (one Opus stream each,
5 ms frames), mixes them itself by the musician's mix (saved on the desk, followed live
both ways) and plays them. Talkback goes the other way through the site's IDN Voice
server: the phone talks in a talkback channel that only the desk hears.

- `wire`, `codec`: the packets and the Opus coding (the desk and the phones share them).
- `receiver` (feature `receiver`, on by default): the phone mixing library.
- `talkback` (feature `talkback`, on by default): talkback through IDN Voice, on
  idn-voice-client (QUIC on IDN's link, the WebSocket as the fallback).
- `ffi`: their C ABI, `include/idn_iem.h`, for Kotlin (JNI) and Swift.
- `play` (feature `play`): the mix on the system's sound card with cpal (Linux,
  Windows, macOS); `idn iem listen` uses it.

MIT OR Apache-2.0, © ADC Industries. Not published to crates.io.

## Embedding it in a phone app

### Build

The library is Rust with one C library, libopus 1.6, built from its bundled source
with CMake by `opusic-c` (BSD-3-Clause). TLS is rustls with ring (no OpenSSL), the push
channel tungstenite; talkback adds idn-voice-client (quinn, tokio; built for Android as
it is). Nothing else is native.

**Android:** IDN builds it: `idn-iem-VER-TAG.aar` (a release asset; crate
`media/idn-iem-android`) holds it for arm64-v8a, armeabi-v7a and x86_64 with a Kotlin
API and low-latency AAudio sound in and out. Its guide: `docs/ANDROID-IEM.md`. Android
14 (API 34) or later.

**iOS and other C hosts:** the C ABI below, built as a static library (the crate type is
chosen at build time, so IDN's own builds stay plain Rust libraries):

```sh
# iOS (Xcode's clang; wrap in an XCFramework with the simulator's aarch64-apple-ios-sim):
cargo rustc -p idn-iem --lib --release --target aarch64-apple-ios --crate-type staticlib
```

(Not yet built for iOS in IDN's lab: the host has no Apple toolchain. The C ABI is
checked on Linux, linked from C as a `staticlib`.)

Without the `play` feature (the default) there is no audio-output dependency: the app
plays the mix with its own low-latency output and pulls it with `idn_iem_render`.

### The C ABI in short

```c
IdnIemReceiver *rx = idn_iem_connect(
    "{\"desk\": \"192.168.1.20\", \"token\": \"idn1...\", \"machine\": \"ab12...\"}",
    site_ca_der, site_ca_len, &code, err, sizeof err);   // HTTPS, the site CA and the desk's machine pinned

// The audio callback (AAudio/Oboe, AVAudioEngine's source node): 48 kHz stereo float.
idn_iem_render(rx, buffer, frames);

// The UI.
char *mix = idn_iem_mix_json(rx);        // {"id","name","master_db","channels":{"3":{"level_db",...}}}
char *chans = idn_iem_channels_json(rx); // [{"id":3,"name":"Keys L","pair":4,"side":"L"},...]
idn_iem_string_free(mix); idn_iem_string_free(chans);
idn_iem_set_mix(rx, "keys");             // another of idn_iem_mixes_json's, no reconnect
idn_iem_set_level(rx, 3, -6.0f);         // a fader (a pair by either side)
idn_iem_set_pan(rx, 3, 0.25f);           // a pair: its balance
idn_iem_set_mute(rx, 5, 1); idn_iem_set_solo(rx, 2, 1); idn_iem_set_master(rx, -3.0f);
idn_iem_set_event_callback(rx, on_event, ctx);   // {"type":"mix_changed"}, ...
idn_iem_set_meters(rx, 1);               // then idn_iem_meters_json(rx): see Meters

idn_iem_free(rx);

// Talkback through IDN Voice: the Site Manager's GET /api/v1/voice answer, a token
// for app:voice, the talkback channel (left out: the site's only one).
IdnIemTalkback *tb = idn_iem_talkback_connect(
    "{\"voice\": {...}, \"token\": \"idn1...\", \"channel\": \"Band talkback\"}",
    on_talkback_event, ctx, &code, err, sizeof err);
idn_iem_talkback_start(tb);                       // push-to-talk pressed
idn_iem_talkback_feed(tb, mic, frames, 44100, 2); // the microphone, any rate and channels
idn_iem_talkback_stop(tb);                        // released
idn_iem_talkback_free(tb);
```

Results are `IDN_IEM_OK` (0) or a negative code (`include/idn_iem.h`): the refusals a
musician sees are `IDN_IEM_TOKEN_NEEDED`, `IDN_IEM_TOKEN_REFUSED` (expired, revoked),
`IDN_IEM_NOT_ALLOWED`, `IDN_IEM_FULL` (the desk's 32 unicast phones), `IDN_IEM_TLS`
(another certificate), `IDN_IEM_NO_MIX`.

**Kotlin:** a small JNI shim (`external fun connect(config: String, ca: ByteArray?):
Long` …) over these functions; render from an Oboe callback into a `FloatArray`
(or a direct `ByteBuffer`). **Swift:** import the header through a module map;
`idn_iem_render` from an `AVAudioSourceNode`'s render block.

A shim that hands events to Kotlin attaches the library's thread to the JVM, and **must
detach it before that thread ends** (Android ends the app when an attached thread ends);
strings go as UTF-8 bytes, not through `NewStringUTF`. `core/idn-voice-client/README.md`,
"JNI", has the code for both. `idn_iem_next_event`, read from a Kotlin thread of the app's
own, needs neither.

### Events

One JSON object each, from `idn_iem_next_event`, the callback, or Kotlin's `setListener`:

| `type` | Fields | What to do |
|---|---|---|
| `connected` | `transport` | The desk took the session (again). |
| `disconnected` | `reason` | The desk stopped answering or ended the session. The library tries again by itself; show it. |
| `transport` | `transport`, `reason` | The flow comes by unicast now, or by multicast again. Nothing. |
| `push_connected` | | The mix is followed live. |
| `push_disconnected` | `reason` | The mix isn't followed for now (the sound goes on); the library tries again. |
| `mix_changed` | | Read the mix again (`idn_iem_mix_json`). |
| `channels_changed` | | Read the channels again (`idn_iem_channels_json`). |
| `error` | `error` (its kind), `message` | By its kind, below. |

An `error`'s kinds: `token_needed`, `token_refused` (expired or revoked: get a fresh token and
give it with `idn_iem_set_token`), `not_allowed`, `no_mix` (the mix isn't on the desk any
more: choose another), `no_flow`, `full`, `busy` (tried again by itself), `desk` (the desk
refused a change; its value is back), `output` (the sound output stopped, `message` why),
`io`, `tls`, `http`, `bad`, `timeout`. More may come: show the `message` of one you don't
know. The talkback's events are under "Talkback".

### Connecting

- **Where:** the desk's address (`HOST`; port 29215 over HTTPS by default when a
  certificate is given, 29214 plain on the desk's own machine). The UDP port and the
  multicast group come from the desk's description (`GET /api/v1/iem`).
- **Trust:** on a desk whose machine is in a site (the usual case), pin the **site CA**
  certificate (DER or PEM; from the Site Manager, `GET /api/v1/site_ca`, no login): the
  desk's network port presents the certificate the site signed for its machine, with the
  CA after it (spec idn-extensions.md §E.10.11). The name in it isn't checked against a
  pinned CA (phones reach desks by address; the machine's LAN addresses are in it
  anyway). **Give the desk's machine too** (`"machine"`: its fingerprint, `fingerprint` in
  the site's list of machines): with the site CA alone, any machine of the site that
  answers at the desk's address is taken for the desk and sent the token. On a desk not in a site, pin the desk's own self-signed certificate, or give
  its SHA-256 fingerprint (`"ca_sha256"`) as the desk prints it; once that machine joins
  a site, its port presents the site's certificate instead, and only the site CA works.
- **No certificate:** only the desk's own machine is reached; another address is refused
  (`config`), as the token would cross the network in clear. `"plain": true` allows it all
  the same: **unsafe** (anyone on the way can use the token on the desk and put sound in
  the ears); for a network of your own under test, or a tunnel that encrypts.
- **Desk and library of one build:** every packet of the flow carries a tag made with keys
  the library gets from the desk over HTTPS, so another host on the network can't put its
  sound in the ears or end a session. A desk and a library whose flow versions differ refuse
  each other as they connect (`http`, both versions named): update the app and the desk
  together.
- **Token:** a site token from the Site Manager, `iem:<mix>` for a musician (its own mix
  only: the library learns which from the desk), or `iem:<mix>,<mix>,…` for one who
  plays several (the first unless `"mix"` names another). `control` and `read` tokens
  need `"mix"`. Renew it before it expires with `idn_iem_set_token`.
- **Switching mixes:** `idn_iem_mixes_json` lists the mixes it may play (`[{"id",
  "name"}]`: the token's, or every mix for a `read`/`control` token);
  `idn_iem_set_mix(rx, "keys")` plays another at once, with no reconnect (the sound
  keeps going, a `mix_changed` event follows, the desk shows the phone on its new mix).
  Changes to the old mix not yet sent (15 ms at most) are dropped.
- **Transport:** `auto` (multicast when the desk sends it and audio arrives within
  `multicast_wait_ms`, 1.5 s; unicast otherwise, or if multicast stops; multicast is
  tried again when the desk starts again or has another group), `unicast`, or
  `multicast`; `idn_iem_set_transport` changes it live. Multicast on a phone needs:
  Android a `WifiManager.MulticastLock` held while listening and the
  `CHANGE_WIFI_MULTICAST_STATE` permission; iOS the
  `com.apple.developer.networking.multicast` entitlement (Apple grants it on request).
  Without those, use `unicast` (or leave `auto` to fall back).

### Talkback

Talkback doesn't go to the desk over the IEM flow: the phone signs in to the site's IDN
Voice server and talks in a **talkback channel** (members talk, nobody but the desk,
through the channel's program input, and joined administrators hears them; several may
talk at once). What the app needs comes from the Site Manager, with the musician signed
in there:

1. `GET /api/v1/voice`: where Voice is (`https`, `cert_sha256`, `link` for QUIC), the
   site's `latency` and its talkback channels by name (`talkback`). `{"enabled": false}`
   when Voice is off.
2. `POST /api/v1/token` with `{"aud": {"engine": "app:voice"}, "scope": "read"}` (or
   `"control"`): a site token Voice takes as the sign-in. `read` signs a site user in as
   a viewer, `control` with their own role (operators and administrators use
   `control`); a name that is no site user (a phone's, a PC's, issued by the host) as a
   viewer or operator, never an administrator. Voice takes it only over HTTPS or IDN's
   link. Renew it before it expires (12 hours at most) by connecting again with a fresh
   one. The talkback session is talk-only (`listen` off).

`idn_iem_talkback_connect` takes both, the channel's name and, for a channel with a
password, its `password`; it connects in the background (QUIC first, the WebSocket when
QUIC doesn't connect; a dropped connection connected again, the channel joined again
and a held talk started again by IDN Voice's client library). Events: `connected`, `ready` (in the
channel, `may_talk`), `talking` (on/off and why), `refused` (the user may not talk
there, the channel isn't there, a talk refused), `lost` (connecting again), `closed`
(for good: the token refused or expired), `error`. `idn_iem_talkback_feed` takes the
microphone at any rate and channel count (made mono at 48 kHz); IDN Voice frames it as
the talkback channel's latency mode says (its own, else the site's: 20 ms, or 10 ms in
`low` and `datagram`; the status's `latency` and `frame_ms`) and codes Opus. Nothing is heard back.

### Threads

The library runs two threads of its own (the UDP session and audio; the push channel)
and a third while on multicast. `idn_iem_render` is for the audio thread: it decodes and
mixes there (one Opus decoder per channel in the mix: 24 channels took 2.3 % of one
core of the lab's x86 mini PC, `the_cost_of_24_channels`; expect a few % of a phone's big
core), allocates nothing of its own in steady state and holds a lock only to take the
next frame. Everything else may be called from any thread, but `idn_iem_free`: not
while any other call on the same handle is under way (`idn_iem_render` included: stop
the audio output first), and not from inside an event callback (called from one all the
same, that thread is let go rather than waited for, and the callback must not use the
handle after). The event callback runs on the library's threads: hand the JSON to the UI
thread.

### Latency budget

| Part | ms |
|---|---|
| The desk: its block, conversion to 48 kHz at other rates, a 5 ms frame, Opus's 2.5 ms look-ahead (`latency.desk_ms`) | ~10 |
| … and its channels' noise suppression (20 ms; the low-delay kind 5.3) and plugins (a block and the longest chain's delay), while any channel has them: every channel waits for them (`latency.processing_ms`, in `desk_ms`) | 0–25 |
| Wi-Fi (multicast on some access points waits for the beacon: use unicast there) | 2–10 |
| The jitter buffer: starts at 15 ms, grows on late frames, shrinks back after 10 s calm (10–100) | ~10–25 |
| Decoding and mixing | < 1 |
| The phone's sound output (AAudio/Oboe low-latency, AVAudioEngine) | 5–20 |
| **In all** (the design accepts +20–40 ms over the desk) | ~30–55 |

Measured over loopback in the tests: from the desk's tap to the frame starting to play
18–22 ms (the buffer settled at its 15 ms target). `idn_iem_status_json` reports
`buffer_ms`, `target_ms`, `rtt_ms`, `loss_pct`, and `latency_ms` (the desk's part, half
the round trip, the buffer and the output latency the app gives with
`idn_iem_set_output_latency_ms`). Its `counters.held` are frames concealed because another
thread was at the buffer at their turn (the audio callback never waits for it), and
`output_errors` the errors of the sound output (`play`'s card, a buffer run empty among
them).

### The jitter buffer

Frames are played by their number. A frame missing when later ones are there is lost
and concealed (Opus PLC); nothing there at all means the network is late: one frame is
concealed *without* moving on, so the buffer grows and keeps that much more from then
on. If those frames turn out lost when sound comes again, play moves past as many as it
waited (concealed already), as long as the target stays buffered. When a frame more than needed was always waiting for a second (the desk's clock
running ahead of the phone's), or three for 200 ms (after a burst), one frame is taken
out, crossfaded into the next. Playing starts with the newest frames; a stop of 200 ms
starts afresh.

### Following the mix

The desk's push channel carries every change of the mix (the sound person's at the
desk, the musician's on another device); the library applies them live. The phone's own
changes are heard at once and sent as partial `iem_mix` commands, at most every 15 ms a
control, each with its per-control sequence number; while one is on its way, the desk's
older value for that control doesn't pull the fader back. A change the desk refuses
comes back as an `error` event (`"error": "desk"`) and the desk's value returns.

### Meters

A meter per channel needs no other connection: `Receiver::set_meters(true)`
(`idn_iem_set_meters(rx, 1)`) subscribes the push channel to the desk's `iem_meters`,
which then come at the desk's `iem_meter_hz` (10 a second by default; 1, 2, 4, 5, 10
or 20; 0 turns them off for every phone). Each gives every flow channel's peak and RMS in dB, one
decimal, taken where the flow is: after the channel's processing, before its fader (the
musician hears the channel as the desk sends it, whatever the main mix does). A phone
that never asks costs the desk nothing; off again (`set_meters(false)`), it unsubscribes
and the desk's last are forgotten.

`Receiver::meters()` (`idn_iem_meters_json`) holds the latest: per channel id
`peak_db`/`rms_db`, the desk's `seq` (it stands still while no audio flows) and when
they came (`age_ms` in the JSON), and `output`: this phone's own mix as `render` plays
it, left and right, measured locally (a peak falling and an RMS over about 300 ms, as
the desk's; when `render` isn't called for more than 300 ms, the sound output stopped,
it falls as in silence, and is −144 dB after 2 s).

The desk answers the subscription (`{"type": "subscribe", "ok": …}`). Refused (a desk
that names what it refused in `"refused"`: when that holds `iem_meters`), `meters()`
says so: `on` false and `refused` the desk's reason; they are asked again when the push
channel reconnects, after `set_token` (the new token given to the channel first) or
`set_meters(true)`.

```c
idn_iem_set_meters(rx, 1);
char *m = idn_iem_meters_json(rx);
// {"on":true,"seq":5120,"age_ms":40,"channels":{"1":[-12.0,-15.1],"3":[-30.2,-34.0]},
//  "output":[[-9.5,-13.0],[-9.8,-13.2]],"refused":null}
idn_iem_string_free(m);
```

## Trying it on a computer

```sh
idn iem listen --desk 192.168.1.20 --ca site-ca.der --machine FINGERPRINT --token -   # token from stdin
idn iem listen --desk 127.0.0.1 --mix drums --unicast           # the desk's own machine
idn iem listen --desk 192.168.1.20 --plain --token -            # UNSAFE: plain HTTP, the token in clear
```

It plays the mix on the default sound card (`--device NAME`: a name or identifier, or a
part of one, in any case; or `--no-sound`) and prints the status every second. A sound card
lost while it plays is the status' `error` and an `error` event (`"error": "output"`); an app
with its own output can say the same with `Receiver::set_output_error`. While the card takes no
sound, the line begins with `STOP` (not `OK`) and ends with why; an app asks
`Receiver::output_stopped`.
