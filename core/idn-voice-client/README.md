# idn-voice-client: IDN Voice for handset apps

The client side of IDN Voice (spec/extensions/idn-voice.md §V.13–§V.14; the protocol in
docs/VOICE-CLIENT.md) as a library, so an app is a Voice client without writing the
protocol again. Made for a fleet app on Android, on the Inrico B01 (radios in concrete
trucks that change networks all day); any native app can use it.

- **Connects** over QUIC on IDN's link first (ALPN `idn-voice/1`, connection migration,
  the link's certificate pinned), the WebSocket over TLS (TCP) when QUIC doesn't
  connect or the network blocks UDP; while on the WebSocket it tries QUIC again and moves
  the session over when it connects.
- **Keeps the session** across dropped links: it reconnects at once (after a connection
  that lived 5 s; sooner than that counts as a failed try), then backs off (1, 2, 4…
  10 s), always resuming with the newest token and `have` (the 256 talkers heard most
  recently), so nothing sent meanwhile is lost (the server's store-and-forward window).
  A link that goes silent without a word is given up after `hello`'s `idle_timeout_s`.
- **Talks through dead zones**: a driver who talks while the link is down loses nothing
  (up to `hold_mic_s`, 30 s): see "A talk through a dead zone" below.
- **Sound**: the app pushes microphone PCM and pulls speaker PCM; the library cuts frames
  of the talk's length (its channel's `frame_ms` in the channel list, else `hello`'s:
  20 ms, 10 ms in the `low` and `datagram` modes; the server's `talking` confirms it),
  codes Opus (mono, 24 kbit/s, in-band FEC), sends only while talking,
  plays each talker at a delay of its own, decodes packets of either length (each by its own
  duration), conceals losses and mixes, at 48 kHz mono.
- **Latency modes** (each channel's `latency` in the channel list, else the site's, from
  `hello` and `settings` messages; a talk to a person, a call and an all-call have the
  site's; a change applies to the next talk's frame length, to whether it goes as
  datagrams at once, a `settings` message's jitter settings at once):
  `standard` and `low` send sound on the reliable stream or the WebSocket; `datagram`
  sends it as QUIC datagrams while on QUIC (a `2`, the talk start's number `n`, the
  packet's `seq` in the start, the Opus packet; a talk's first packets go on the stream
  until the server's `talking` on for that start, and one larger than the path's
  `max_datagram_size` goes on the stream, its `seq` counted all the same), with no hold
  and no resend: a packet that can't go now, or made while the QUIC link is down, is
  dropped, counted. A session on the WebSocket keeps the reliable way (held through a
  dead zone) on a `datagram` site too. Datagrams from the server are taken in always on
  QUIC; a gap in them is concealed as loss.
- **App data**: small texts between the app and the site's program: see "App data" below.
- **Talk only** (a phone's talkback): see "A talk-only app" below.
- **Everything else** (channels, talk, messages, SOS, calls, drivers) as commands and
  events, in the protocol's own JSON.

MIT OR Apache-2.0, © ADC Industries. Not published to crates.io.

## Threads

The library runs a small tokio runtime of its own: **two worker threads** (the session,
its connection's reader and writer, QUIC), and at most two more briefly for name
lookups. Nothing runs on the app's threads but the calls themselves.

- Every function may be called from any thread, together.
- `pull_speaker` is for the audio output thread: it plays and mixes there (packets are
  decoded on the library's threads as they come), and never waits for another thread or the
  network. While another thread keeps the speaker (a busy machine set it aside), the sound
  fades out and then goes on where it would be by now; `stats` counts it (`speaker_held`).
  An app that knows how long its output holds the sound says so with each pull
  (`pull_speaker_i16_at`): it is part of the delay in `stats` (`target_ms`, `buffered_ms`).
  An app whose output tells of underruns says so (`speaker_fault`): the talkers are back at
  their delays at the next pull, not a second or two later.
  `stats` also says how many talkers' packets come later than the most their channel allows
  for (`at_most`).
- `push_mic` is for the recording thread: it codes there (about 1 ms of a small core per
  20 ms) and queues the packet; it never waits for the network.
- **Events** come on the library's threads, one at a time. Hand them to the app's own
  thread; don't block in the callback. The callback may call the library (also `close`).
- `close` signs off (`bye`), stops the threads, and returns once no event will come.

## Rust

```rust
use idn_voice_client::{Client, Config, Event};

let mut cfg = Config::from_json(&enrolment_answer_with_the_credential)?;
let client = Client::connect(cfg, |e| match e {
    Event::Hello { resumed, hello } => { /* channels, me, joined */ }
    Event::Talking { channel, talkers } => { /* who talks */ }
    Event::Reconnecting { .. } | Event::Connected(_) => { /* link state */ }
    _ => {}
})?;
client.join(3, None);
client.talk_start(3u32);            // the PTT button down
client.push_mic_i16(&pcm, 48_000)?; // as the microphone gives it
client.talk_stop();                 // up
client.pull_speaker_i16(&mut out);  // in the audio output callback
client.sos(Some((53.3498, -6.2603)), None);
client.close();
```

Commands: `join`, `leave`, `talk_start`/`talk_stop`, `message`, `sos`, `call`, `answer`,
`hangup`, `request_data`, `send_json` (anything else in VOICE-CLIENT.md §4.3), `set_channel_volume`,
`network_changed`, `awake`. State: `transport`, `resume_state`, `stats` (with `latency`,
`frame_ms`, `datagrams_out`, `datagrams_in`), `channels`, `channel_id`, `data_on`.

Channels the app joined (`join`, or a `join` through `send_json`) are remembered once
the server answers `joined`: a session that has to start afresh (its resume window
over: a site-token or program session the server no longer holds) joins them again
before anything else, a held talk included (a join still waiting to go is sent once, in
its turn). A join the server refuses (`error`, `what` "join") is not remembered (one the
library sent again on a fresh session and refused as `busy` or `too_many` is tried 4 times
more, waiting longer each time); a channel the server takes the session out of (`left`),
one no longer in the channel list (deleted), or one a resumed session no longer has
(`hello`'s `joined`) is forgotten.

## App data

The app and the site's program (the one that embeds Voice) exchange small texts on the
connection Voice has. What is in them is theirs alone: neither the library nor the server
stores or logs one, and `Debug` says only how long one is.

```rust
client.request_data("orders/accept", r#"{"order": 12}"#, Some("accept-12"),
    Duration::from_secs(10), |r| match r {
        Ok(a) => { /* a.status: the program's word; a.payload */ }
        Err(why) => { /* why.code: Code::Timeout, …; why.text for a person */ }
    });
// What the program pushes: Event::Data { topic, payload }
```

- **At most once.** A request goes on the connection there is now; it is not held through a
  dead zone nor sent again, unlike the commands. Not connected, or the connection gone
  before the answer (a move from the WebSocket to QUIC too): `machine_offline`. No answer
  within the time given, or the program gave none in the site's: `timeout`. After either the
  program may have handled it: try again with the same `id` (told to the program), by which
  it knows the request. Without an `id` the library makes one, a number.
- **Pushes come once.** The library acknowledges each push when the event callback has returned;
  the program can learn that. One the server has no word of is kept there, 60 s unless the site
  says otherwise (`data_keep_s`) and 32 at most, and comes on the next connection, in order;
  one the app has had is dropped here. Lost are those kept longer than that, so ask the program
  for the present state after a longer time away. (An app started again with its `resume_state`
  may be told one again that it had just before it ended.)
- **When the link goes.** Requests that wait are told first, each once (`machine_offline`,
  "link lost before the answer"), then `Event::Reconnecting` comes. From `Event::Connected` on
  a request goes again (one made in between ends `machine_offline`, "not connected", at once).
  At a move from the WebSocket to QUIC there is no `Reconnecting`: the requests end, then
  `Connected` comes. The server may still give the lost request's answer on the new
  connection: it ends the app's new try if that has the same `id`, and is passed over
  otherwise. So the program sees an `id` twice at times, and must know it.
- **After the phone slept** call `awake` (below) before the first request: on a link that died
  meanwhile the request would wait for the link to be given up. (A request is no reason to ping
  sooner: a link that dies without a word is noticed at the next `ping_s`, 10 s, and
  `link_connect_ms`, 3 s, more; the request's own `timeout` may come first.)
- **Refused at once**: `turned_off` (off at the site: `data_on`), `too_large` (over the site's
  `data_max_bytes`, 16 KiB unless it says otherwise; or, on QUIC, a message that coded as JSON
  is longer than a frame, 64 KiB), `too_many` (32 waiting to be sent), `bad_request` (a topic
  that isn't 1 to 64 of `A-Z a-z 0-9 . _ / -`, an `id` that isn't 1 to 64 bytes or is still
  waiting). By the server: `not_running` (no program listens), and the same codes.
- **Sound and commands go first.** On QUIC app data has a stream of its own, of a lower
  priority; where the server doesn't give it (within 2 s) or ends it, it goes on the commands'
  stream. On the WebSocket a message longer than the site's `data_piece_bytes` (4 KiB) goes in
  pieces, one message at a time, and whatever else waits goes before the next piece.

## A dispatch line

A channel with `dispatch_line` true in the channel list (docs/VOICE-CLIENT.md §4.4) keeps
each driver's talk with dispatch to themselves. A driver's app talks into it as into any
channel (`talk_start(line)`). A dispatcher's answers one driver by their key, or talks to
the whole line:

```rust
use idn_voice_client::{Event, Target};

// Event::Talking { channel, talkers }: whose conversation each talk in the line is in.
let last = talkers.iter().find_map(|t| t.conversation.clone()); // Some("driver:D1042")
// The answer: that driver and the line's other dispatchers hear it.
client.talk_start(Target::Driver { channel: line, key: driver });
client.message(Target::Driver { channel: line, key: driver }, "gate 2");
client.talk_start(line); // an announcement to everyone in it
```

A driver who leaves the line ends a dispatcher's talk to them (`talk` off, `why`
`driver left`). In C, `idn_voice_talk(line)` is the driver's button and the announcement;
an answer is `idn_voice_send_json` with `{"t": "talk", "on": true, "channel": 3, "user":
"driver:D1042"}`.

## A talk-only app

A phone's talkback (media/idn-iem builds on this) only talks into a channel:

```rust
use idn_voice_client::{Client, Config};

// The Site Manager's GET /api/v1/voice answer and a site token for Voice
// (POST /api/v1/token {"aud": {"engine": "app:voice"}, "scope": "read"}; "control"
// keeps an operator's or administrator's own role in Voice, "read" is a viewer's).
let mut cfg = Config::from_voice_info(&voice_answer, &site_token)?;
cfg.listen = false;                   // nothing heard: nothing decoded or kept
let client = Client::connect(cfg, |e| { /* Event::Hello, Event::Talk, Event::Closed */ })?;
// After Event::Hello:
let ch = client.channel_id("Desk talkback").expect("a talkback channel");
client.join(ch, None);
client.talk_start(ch);
client.push_mic_f32(&samples, 48_000)?; // mono, at the microphone's own rate
client.talk_stop();
```

The credential may be a handset's (`idnv1.`), a program's API key or a Site Manager
site token (`idn1.`, up to 4,096 characters): the WebSocket sends it as `Authorization:
Bearer`, QUIC as the sign-in's `credential`. It never goes over plain `ws://`/`http://`
to another machine unless `allow_plain` is set: such addresses are left out (loopback
ones are kept). In C: `"listen": false` in the
configuration JSON, `idn_voice_channel_id`, `idn_voice_send_json` with a `join`,
`idn_voice_talk`, `idn_voice_push_mic_i16`, `idn_voice_stats_json`.

## The C ABI

`include/idn_voice_client.h` (hand-written to match `src/ffi.rs`):

```c
IdnVoiceClient *idn_voice_connect(const char *config_json, IdnVoiceEventCallback callback,
                                  void *user_data);
int32_t idn_voice_send_json(const IdnVoiceClient *client, const char *json);
int32_t idn_voice_request_data(const IdnVoiceClient *client, const char *id,
                               const char *topic, const char *payload,
                               uint32_t timeout_ms);
int32_t idn_voice_talk(const IdnVoiceClient *client, uint32_t channel, int32_t on);
int32_t idn_voice_push_mic_i16(const IdnVoiceClient *client, const int16_t *pcm,
                               size_t samples, uint32_t rate);
int32_t idn_voice_pull_speaker_i16(const IdnVoiceClient *client, int16_t *out,
                                   size_t samples);
int32_t idn_voice_pull_speaker_i16_at(const IdnVoiceClient *client, int16_t *out,
                                      size_t samples, float output_ms);
int32_t idn_voice_speaker_fault(const IdnVoiceClient *client);
int32_t idn_voice_network_changed(const IdnVoiceClient *client);
int32_t idn_voice_awake(const IdnVoiceClient *client);
int64_t idn_voice_channel_id(const IdnVoiceClient *client, const char *name);
char *idn_voice_stats_json(const IdnVoiceClient *client);
char *idn_voice_resume_state(const IdnVoiceClient *client);
void idn_voice_close(IdnVoiceClient *client);
void idn_voice_free_string(char *s);
```

Results are `IDN_VOICE_OK` (0) or negative: `IDN_VOICE_BAD_ARGUMENT`,
`IDN_VOICE_BAD_JSON`, `IDN_VOICE_BAD_RATE`, `IDN_VOICE_PANIC`, `IDN_VOICE_CODEC` (the
Opus encoder failed). No call unwinds into C.
Events are JSON, `{"event": NAME, …}`: `connected` (`transport`), `reconnecting`
(`attempt`, `why`), `hello` (`resumed`, `hello`), `driver`, `joined`, `left`, `talking`
(`channel`, `talkers`: each `sid`, `name`, `key`, and in a dispatch line `conversation`
and `conversation_name`), `talk` (`on`, `why`; `why` `busy` when half duplex refused the
start, with the server's `busy` after it as `other`), `message`, `sos`, `error` (`what`,
`error`, `code`: the server's word for why, null for the library's own, `channel`: a
refused join's, else null), `closed` (`why`: the session ended for good, e.g. revoked),
`data` (`topic`, `payload`: app data pushed), `data_answer` (`id`, and `status` and
`payload` or `error` and `code`: a request's end), `other` (any other server message,
whole). The string is valid during the callback only.

## JNI (the app's wrapper)

The JNI side is the app's: a small shim over the C ABI. A sketch:

```kotlin
object Voice {
    init { System.loadLibrary("idn_voice_client") }
    // Text goes as UTF-8 bytes: configJson.toByteArray(Charsets.UTF_8).
    external fun connect(configJson: ByteArray, listener: Listener): Long   // 0: refused
    external fun sendJson(h: Long, json: ByteArray): Int
    external fun talk(h: Long, channel: Int, on: Boolean): Int
    external fun pushMic(h: Long, pcm: ShortArray, n: Int, rate: Int): Int
    external fun pullSpeaker(h: Long, out: ShortArray, n: Int): Int
    external fun networkChanged(h: Long): Int
    external fun awake(h: Long): Int
    external fun close(h: Long)
    interface Listener { fun onEvent(json: ByteArray) }   // String(json, Charsets.UTF_8)
}
```

```c
// connect: keep a global ref to the listener; the callback attaches its thread, once,
// and the thread is detached when it ends.
static JavaVM *vm;                     // set in JNI_OnLoad
static jmethodID on_event_method;      // Listener.onEvent, "([B)V", looked up in JNI_OnLoad
static pthread_key_t attached;         // set (not null) on a thread this file attached
static void detach(void *unused) { (*vm)->DetachCurrentThread(vm); }
JNIEXPORT jint JNICALL JNI_OnLoad(JavaVM *v, void *reserved) {
    vm = v;
    pthread_key_create(&attached, detach);  // detach runs as an attached thread ends
    // … on_event_method = GetMethodID(…, "onEvent", "([B)V")
    return JNI_VERSION_1_6;
}
static JNIEnv *env_here(void) {
    JNIEnv *env = NULL;
    if ((*vm)->GetEnv(vm, (void **)&env, JNI_VERSION_1_6) == JNI_OK) return env;
    if ((*vm)->AttachCurrentThreadAsDaemon(vm, &env, NULL) != JNI_OK) return NULL;
    pthread_setspecific(attached, env);
    return env;
}
static void on_event(void *ud, const char *json) {
    JNIEnv *env = env_here();
    if (!env) return;
    jsize n = (jsize)strlen(json);
    jbyteArray b = (*env)->NewByteArray(env, n);                   // UTF-8, as it is
    if (!b) { (*env)->ExceptionClear(env); return; }
    (*env)->SetByteArrayRegion(env, b, 0, n, (const jbyte *)json);
    (*env)->CallVoidMethod(env, (jobject)ud, on_event_method, b);  // post to the UI thread
    if ((*env)->ExceptionCheck(env)) (*env)->ExceptionClear(env);
    (*env)->DeleteLocalRef(env, b);
}
JNIEXPORT jlong JNICALL Java_..._connect(JNIEnv *env, jobject self, jbyteArray cfg, jobject l) {
    jsize n = (*env)->GetArrayLength(env, cfg);
    char *c = calloc((size_t)n + 1, 1);                            // UTF-8, ended with a 0
    if (!c) return 0;
    (*env)->GetByteArrayRegion(env, cfg, 0, n, (jbyte *)c);
    jobject g = (*env)->NewGlobalRef(env, l);
    IdnVoiceClient *h = idn_voice_connect(c, on_event, g);
    free(c);                                                       // (it holds the credential)
    if (!h) (*env)->DeleteGlobalRef(env, g);
    return (jlong)(intptr_t)h;
}
// pullSpeaker: GetShortArrayElements / ReleaseShortArrayElements (or a direct ByteBuffer
// and GetDirectBufferAddress) around idn_voice_pull_speaker_i16, from the Oboe/AAudio
// callback (idn_voice_pull_speaker_i16_at where the stream's timestamp says how long until
// the block is heard). close: idn_voice_close(h), then DeleteGlobalRef the listener.
```

- **Detach every thread you attach**, as the sketch does (`pthread_key_create` with a
  destructor that calls `DetachCurrentThread`). Android ends the whole app when a native
  thread ends still attached, "as daemon" or not, and the library's threads (named
  `idn-voice-client`) end at `idn_voice_close`.
- **No `NewStringUTF` or `GetStringUTFChars`** for the JSON: they take Java's own form of
  UTF-8, in which an emoji (in anybody's message or name) is written another way. Pass
  bytes and make the `String` in Kotlin.
- Android audio: record with `AudioRecord` (or Oboe) at 48000 Hz mono 16-bit
  (`VOICE_COMMUNICATION` source for echo cancellation); play with Oboe/AAudio or
  `AudioTrack` at 48000 Hz mono, pulling 10–20 ms a callback.
- Call `networkChanged` from `ConnectivityManager.NetworkCallback` (`onAvailable`,
  `onLost`, `onCapabilitiesChanged` of the default network).
- Call `awake` when the app runs again after it was stopped (the screen on again, back from the
  background, out of Doze). The library's clocks may stand still while the phone sleeps, so by
  itself it notices a link that died meanwhile only some seconds after waking. The server is
  asked at once: with an answer nothing changes and no event comes; with none in `awake_ms`
  (1.5 s) the session is resumed on a new connection (`reconnecting`, `connected`, `hello`).
  While not connected it tries again at once. It costs one small message: call it freely.
- Save `idn_voice_resume_state` when the app goes to the background; give it as
  `resume`/`have` in the next configuration so a restart within `resume_s` (120 s) keeps
  the session.

## Building for Android

Pure Rust beside one C library, libopus 1.6, built from its bundled source with CMake by
`opusic-c`; TLS is rustls with ring (C and assembly from the NDK's clang). An app's
developers build it on their side with the NDK:

The crate is a Rust library (`rlib`), as idn-iem's: the C library is chosen at build
time with `cargo rustc --crate-type`, so IDN's own builds link no `.so` or `.a` they
don't use. The C ABI's functions are `#[unsafe(no_mangle)] extern "C"`, so a `cdylib`
exports them.

```sh
rustup target add aarch64-linux-android armv7-linux-androideabi
# Android (with cargo-ndk: the NDK's clang, ar and CMake toolchain), one ABI a run:
cargo ndk -t arm64-v8a rustc -p idn-voice-client --lib --release --crate-type cdylib
cargo ndk -t armeabi-v7a rustc -p idn-voice-client --lib --release --crate-type cdylib
# → target/<triple>/release/libidn_voice_client.so, into app/src/main/jniLibs/<abi>/
# or by hand: the target triple, and the NDK's compilers for the C parts
export ANDROID_NDK_HOME=/path/to/ndk
export CC_aarch64_linux_android=$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android24-clang
export AR_aarch64_linux_android=$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=$CC_aarch64_linux_android
cargo rustc -p idn-voice-client --lib --release --target aarch64-linux-android --crate-type cdylib
# A static library for C elsewhere (iOS, a desktop program):
cargo rustc -p idn-voice-client --lib --release --crate-type staticlib
```

minSdk 24 or later. Which ABI the B01 needs (`arm64-v8a` or `armeabi-v7a`)
follows its processor; on 32-bit ARM the TLS cipher is ChaCha20 (much quicker there).
Not built for Android in IDN's lab (no NDK here): it builds and is tested on Linux, and
uses nothing Linux-only (no desktop audio, no `/proc`, no Linux socket options).

## Configuration

```json
{"credential": "idnv1.h4kq2x7ma.n3…",
 "link": ["192.168.1.5:29206"], "link_cert_sha256": "3F:1A:…",
 "link_server_name": "3f1a…(32 hex).site.idn",
 "urls": ["https://192.168.1.5:29203/voice", "https://voice.example.com/voice"],
 "cert_sha256": "3F:1A:…",
 "resume": "q3…", "have": "17:204,22:9",
 "app": "Fleet Driver", "version": "2.4.0",
 "transport": "auto", "link_connect_ms": 3000, "link_retry_s": 60,
 "link_keepalive_ms": 5000, "ws_connect_ms": 10000, "retry_overlap_ms": 3000,
 "awake_ms": 1500,
 "hold_mic_s": 30, "hold_cmd_s": 30, "hold_message_s": 600, "hold_sos_s": 3600,
 "hold_cmds": 100, "fec_loss_pct": 10, "listen": true, "allow_plain": false,
 "link_busy_first_ms": [1000, 5000], "link_busy_then_ms": [2000, 10000],
 "link_busy_tries": 5}
```

`transport`: `auto` (QUIC first, then the WebSocket), `quic` or `websocket`.
`ws_connect_ms`: 1000–120000. `retry_overlap_ms`: 500–60000, or 0 for no overlap.
`awake_ms`: 200–30000, how long the server may take to answer after `awake`.

The enrolment or provisioning answer's fields keep their names: pass it with the
credential. `urls` may be base addresses (`https://…/voice`) or WebSocket ones
(`wss://…/voice/ws`). Plain `http://`/`ws://` to another machine carries the credential
in the clear: such addresses are left out (never dialled) unless `allow_plain` (default
false) is set, for a site that allows plain handsets on a network the app trusts;
loopback ones (`localhost`, `127.0.0.0/8`, `::1`) are always taken.
Fingerprints: 64 hex digits, colons optional. `hold_mic_s` (0–300, default 30): how much
of a talk is held while the link is down (below). `hold_cmd_s` (1–3600, default 30),
`hold_message_s` (1–86400, default 600), `hold_sos_s` (1–86400, default 3600, not below
the other two) and `hold_cmds` (1–10000, default 100): how long and how many other
commands wait to be sent (below). `fec_loss_pct` (0–50, default 10): the
loss the microphone's Opus plans its in-band FEC for; each packet then carries a coarse
copy of the one before, so a frame the server dropped for a slow listener is rebuilt
from the next (out of the same 24 kbit/s). Opus adds FEC only from about 10 %; 0 turns
it off. `listen` (default true): false lets sound that comes go at once (a talk-only
app). The Site Manager's `GET /api/v1/voice` answer is read too (`https`, Voice's
origin, `/voice` added; `link` as its object `{"port", "addrs", "cert_sha256",
"server_name"}`), so it may be passed with the credential added
(`Config::from_voice_info` in Rust). `link_server_name` (or `link.server_name`): the TLS
server name sent on the link, the site's name (below); else `hello`'s. The busy waits
(`link_busy_first_ms`, `link_busy_then_ms`: `[least, most]`, 0–60000 each;
`link_busy_tries`, 0–20): when QUIC's port, having no room now, is tried again (below).

## A talk through a dead zone

A truck drives into a dead zone while its driver talks. Nothing of the talk is lost:

- **Held**: while the link is down the microphone's packets are kept, in order with the
  talk's start and end (a driver who lets go meanwhile ends the talk after them), up to
  `hold_mic_s` (30 s) and 5 s more, the time a reconnect takes after an outage that
  long; past it the oldest go, counted (`Stats::mic_dropped`;
  `mic_held` is what waits). With `hold_mic_s` 0 nothing is held while the link is down.
- **Confirmed**: a cellular link can die without a word, and what was written into it
  then never arrives. So every packet is kept after it is sent until a `pong` confirms
  it (the server handles a connection's messages in order: a `pong` means everything
  sent before its `ping` arrived); while anything is unconfirmed the library pings every
  second. After a drop, what wasn't confirmed is sent again: at worst about a second
  is heard twice, never lost.
- **Noticed in seconds**: a ping unanswered for `link_connect_ms` (at least 2 s) with
  nothing else from the server meanwhile means the link died without a word (UDP
  blocked mid-talk, a dead path): the library connects again then (QUIC first, then the
  WebSocket) rather than waiting out `idle_timeout_s`. While talking it pings every
  second, so a talk moves within about `link_connect_ms` + 1 s. A ping behind a held
  talk's burst is given the time that burst takes at 32 kbit/s, so a slow uplink isn't
  taken for a dead one; a ping isn't sent while the connection's writer is full.
- **Back in seconds**: a try begun while the network is gone waits out its timeout
  (`ws_connect_ms`, 10 s) even if the network comes back meanwhile; so while one waits,
  another starts every `retry_overlap_ms` (3 s; at most three at once), and the first
  that connects is taken. Tries refused at once aren't overlapped: they back off. A new
  network (`network_changed`) starts a try on it at once. A session one of its own
  tries took over (`bye` "resumed on another connection" or "this handset connected
  again" just after connecting) is resumed at once. Resumed elsewhere later, three
  times in a row with nothing else between, means another copy of the app holds this
  session, and the client ends (`Closed`).
- **After the resume**: the server ended the talk when the link went ("link lost", or
  "no sound" after `talk_silence_s`), so the library starts it again before the held
  packets: each packet belongs to the talk it was made in, and that talk's own `talk` on
  goes once before its first packet (a talk with no packet before its end isn't started
  again). Then they go in order before the live microphone, at 4× real time (one every
  5 ms, 2.5 ms for 10 ms frames). (Not on a `datagram` site while on QUIC: nothing is
  held there.) The server forwards packets as they come (no pacing, no limit but a packet's
  size), and has no mark for late ones: they are an ordinary continuing talk. **What
  listeners hear**: the held speech in full, late, as a burst: their jitter buffer takes
  it at once, plays it at normal speed and catches up (skipping silence, up to 1.25×);
  IDN's web client plays it as it comes. A recording keeps the packets as they arrived
  (the held part closer together).
- **A dead zone the connection survives** (QUIC keeps its connection through a few
  seconds of nothing): the server ends the talk after `talk_silence_s` ("no sound") and
  drops the packets that come after for want of a talk. On that `talking` off the
  library sends again everything of the talk not yet confirmed, the talk started first:
  the same as after a reconnect (at most about a second heard twice).
- **The app keeps recording**: the `talk` event with `on: false` and `why` `link lost`
  or `no sound` is the server's view (also at a move between QUIC and the WebSocket);
  the library starts the talk again itself while the app holds it, whether or not any
  of its packets wait. Keep the microphone running while the button is held; stop only on
  the app's own release or another `why` (`time limit`, `taken`, `busy`…).
- **Which talk the server ended**: `talking` names none, so the library numbers the
  talks it starts and matches the answers in order. An end of an older talk (a time
  limit that comes late) drops only what waits of that one, never a newer talk the app
  started meanwhile. If the floor was taken (half duplex, `busy`) or the talk refused,
  its waiting packets are dropped and counted.
- **Other commands** (join, message, SOS, answer…) go in the same order and are kept
  until confirmed too, and sent again after a drop: none is lost to a silent drop or a
  move to QUIC. One sent in the second before a silent drop may arrive twice (an SOS
  twice is one alert: the server merges presses within `sos_merge_s`; a text message
  may show twice).
- **But not for ever**: a command not yet sent after `hold_cmd_s` (30 s; a message
  `hold_message_s`, 600 s; an SOS `hold_sos_s`, 3600 s) is dropped, not sent late (an
  "answer" a minute late is worse than none). Past `hold_cmds` (100) waiting, the oldest
  goes, an SOS only when no other is left. Joins and leaves are never dropped. Each one
  dropped comes as an `error` event (`what`: its `t`; `error` starting "not sent").

## Transports and trust

- **QUIC** (the link, VOICE-CLIENT.md §12): tried first, at the configuration's `link`
  addresses, then where `hello.link.quic` says (its `port` on each server host, its
  `addrs`); not where the site offers none (`quic: null`). The listener's leaf
  certificate (Ed25519) must hash to `link_cert_sha256`, or, when none is configured, to
  `hello.link.quic.cert_sha256`; no authority is ever asked. What `hello` says of the
  link (addresses and pin) is learnt only over a pinned connection: QUIC, or a WebSocket
  whose certificate matched `cert_sha256` (not over plain HTTP or a public authority's
  certificate, where anyone in the path could say it). The TLS server name is the site's
  name (`link_server_name`, else `hello.link.quic.server_name`; else the address's host):
  on a UDP port several sites share it picks the site's Voice, and is never checked
  against the certificate. No client
  certificate is needed (a throwaway Ed25519 one is shown if a listener asks); the first
  frame signs in: `{"t": "auth", "credential", "resume", "have", "app", "version"}`.
  One bidirectional stream, and a second for app data; frames are a u32 little-endian length, a kind byte (0 JSON,
  1 sound) and the payload (64 KiB at most). An `auth` refused for the credential ends
  the client; any other refusal (QUIC off) means the WebSocket. The site turning its
  link off or on again is told to sessions on the WebSocket (a `link` message, as
  `hello`'s): offered again, QUIC is tried within 1–5 s (spread between handsets), not
  at the next `link_retry_s`.
- **WebSocket**: `Authorization: Bearer CREDENTIAL`, `?resume=&have=` to come back. The
  server's certificate must hash to `cert_sha256`; one that doesn't (or no pin) is
  checked against public authorities (a tunnel's certificate), as VOICE-CLIENT.md §3.2
  says.
- **Busy**: a port with no room now closes the QUIC connection as busy (code `0x11`) or
  refuses it. That isn't QUIC failing: QUIC is tried again after a random 1–5 s, then
  2–10 s, up to 5 times in a row (`link_busy_*`), before the WebSocket; on the WebSocket
  a busy try is tried again as soon, not at the next `link_retry_s`. So a rush of
  handsets past a shared port's limit for one site all get in by themselves.
- **Fallback and moving over**: QUIC that doesn't connect in `link_connect_ms` (3 s) →
  the WebSocket; on the WebSocket QUIC is tried every `link_retry_s` (60 s) and the
  session moves over (resumed) when it connects. `network_changed` moves QUIC to a new
  socket (connection migration: no resume), asks the server at once whether it moved (no
  answer in `link_connect_ms`, at least 2 s: resumed on a new connection), and gives a
  WebSocket on the old network up at once.
- A credential refused (401, or `bye` with a revoked handset) ends the client: `closed`,
  no more tries. A 403 (e.g. "handsets only over HTTPS") tries the next address.

## Settings it follows

From `hello`'s `link` block (the configuration's values until the first `hello`):
`ping_s` (pings), `idle_timeout_s` (a silent link is dead; QUIC's idle timeout too),
`link_connect_ms` (also how long a ping may go unanswered), `link_retry_s`, `link_keepalive_ms`, `quic` (where the link is, or
off), and `jitter_start_ms`/`jitter_max_ms`, what is allowed for the network at first and at
most (each channel's own winning; 10 ms at the least). App data's `data_max_bytes` and `data_piece_bytes`
(16384 and 4096 where not told). From `hello` and `settings`: `latency` and `frame_ms`. Fixed in the
library: Opus at 24 kbit/s with FEC; the delay follows how late packets come (what is
learned of it is let go again once the link is steady); a missing packet is made up at its
playing time (from the next one's FEC, else by Opus's concealment for up to 60 ms, then the
sound fades out until there is more); a replay counting from 0 again is a new stream, `seq`
is compared as serial numbers (it may wrap); and a backlog is caught up on by skipping
silence and playing at up to 1.25×. At most 32 talkers' streams are decoded at once (the
one quiet longest goes).

## Example: a command-line handset

`examples/handset.rs` is a handset with no audio device, for lab checks and as a usage
example of the Rust API:

```sh
cargo run -p idn-voice-client --example handset -- handset.json \
    [--channel N] [--talk SECONDS] [--every SECONDS] [--tone HZ | --wav FILE] \
    [--out FILE.wav] [--for SECONDS]
```

`handset.json` is the configuration above. It connects, joins `--channel` (or stays in
the channels the server puts it in, talking in the first it may talk in), and every
`--every` seconds (10) talks for `--talk` seconds (3): a sine tone at -12 dBFS (`--tone`,
440 Hz) or a WAV file looped (`--wav`: 16-bit PCM, mono or stereo, at any rate),
pushed in 20 ms pieces in real time. The speaker is pulled in real time on its own
thread; `--out` writes what is heard (16-bit mono 48 kHz, written every second, so a
killed run leaves a valid file). It prints each event on one line with the time (UTC),
the loudness heard each second, and `stats()` every 5 s. `q` and Enter signs off
(`close`); so does `--for`.

## Example: app data by hand

`examples/app_data.rs` sends requests of app data as they are typed and prints what becomes of
them and of the link, for lab checks (a phone's sleep, a change of network, a server restarted):

```sh
cargo run -p idn-voice-client --example app_data -- handset.json \
    [--topic TOPIC] [--timeout SECONDS] [--for SECONDS]
```

`handset.json` is the same configuration. The commands, one a line: `send ID SIZE`, `again ID`
(the same id and payload once more), `burst N SIZE`, `awake`, `network`, `state`, `quit`. Every
line it prints begins with the ms since the start:

```text
0 connecting: 1 link address(es), 1 WebSocket address(es), transport Auto, awake_ms 1500
61 link up transport=quic before=none away_ms=0
5210 sent id=a1 size=16384 time=1 transport=quic
5243 answer id=a1 rtt_ms=32.8 status=ok size=16384 payload=as_sent
20007 sent id=a2 size=100 time=1 transport=quic
20410 told the library: awake
21950 failed id=a2 after_ms=1942.6 code=machine_offline: link lost before the answer
21950 link lost transport=quic try=0: no answer in 1500 ms after waking
22012 link back transport=quic before=quic away_ms=61
```

A payload is `ID|SIZE|` and the alphabet over and over, so both ends can check it: an answer is
`payload=as_sent` when the program gives the payload back, `payload=echo_as_sent` when it puts
`echo ` before it; a push made so says `pattern=ok` or `pattern=echo_ok`.
The site's program answers the topic (`lab/echo` unless `--topic` says another).

## Tests

`cargo nextest run -p idn-voice-client`: framing, the talkers played, the configuration,
Opus, the C ABI; against the real Voice server in-process over the WebSocket (two
handsets: one talks, the other hears it, level, pitch and delay checked; a link cut and
resumed with `have`, the missed sound played; a talker whose link is cut talking on,
heard in full after its resume; a link gone silent noticed by an unanswered ping and
resumed; revoked and unknown credentials); the outbox (held, confirmed, sent again
after a drop or a quiet end, one start per talk, the right talk restarted or ended,
bounded); against
a QUIC server of the tests' own (the pin, a client certificate when asked, sound both
ways, a wrong pin refused before the credential goes); against Voice's own QUIC listener
(`tests/all/quic_server.rs`: QUIC and WebSocket handsets hearing each other, a network change kept by connection migration, the link learnt
only from a pinned server and used when configured, a move after QUIC first failed).
