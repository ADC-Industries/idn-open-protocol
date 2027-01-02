# IDN in-ear monitoring on Android

A musician's phone becomes an in-ear monitor: it takes the desk's IEM flow (every channel
marked for IEM, Opus, a few milliseconds a packet) over Wi-Fi and mixes it itself by the
musician's own mix, which is saved on the desk. The sound person sees and changes that
mix from the desk, and the musician from the phone; both sides follow each other. The
phone can also talk back to the desk through IDN Voice. The wire format, the mixes and
the C ABI for iOS: spec `idn-iem.md`, `media/idn-iem/README.md`. The desk's side:
`docs/MEDIA-API.md` §4.

- **Library:** `idn-iem-VER-TAG.aar`, a release asset of IDN, not on Maven.
  - It holds the Kotlin API (`org.idn.iem.IdnIem`, `org.idn.iem.IdnIemTalkback`) and the
    native library for arm64-v8a, armeabi-v7a and x86_64 (the emulator), the 64-bit ones
    aligned for 16 KB memory pages.
  - It is separate from the display library (`idn-android-VER-TAG.aar`,
    `docs/ANDROID.md`): a phone app carries no video code.
- **Requirements:** Android 10 (API 29) or later; Kotlin's standard library, which your
  Kotlin app already has. (The display library needs Android 14.)
- **Sound:** played by AAudio in its low-latency mode, an exclusive stream where the
  device gives one, with a buffer of two bursts that grows by one at each underrun.
  Headphones plugged in or out, or a Bluetooth device coming or going, reopen the stream
  by themselves. (Bluetooth adds its own latency, often 100 ms or more: wired
  headphones or a USB adapter are what musicians use.) Or play the mix with your own
  output through `render()`.
- **Older and simpler phones** may refuse the exclusive or the low-latency mode. The mix
  plays all the same, but later; `status()`'s `output` says what the phone gave
  ("The phone's sound output" below).

## Adding it

```kotlin
// app/build.gradle.kts
dependencies {
    implementation(files("libs/idn-iem-0.4.60-Beta95.aar"))
}
```

The AAR's manifest adds `INTERNET`, `ACCESS_NETWORK_STATE`, `ACCESS_WIFI_STATE` and
`CHANGE_WIFI_MULTICAST_STATE`, and says Wi-Fi is optional. Talkback with the library's
microphone needs `RECORD_AUDIO` as well: your app declares it and asks the user. If your
app shrinks its code, the AAR's `proguard.txt` keeps the API's classes.

## Playing a mix

```kotlin
// Off the main thread: connect waits for the desk (5 s at most by default, for the whole
// call: finding the desk's name, its description, the session and the mix).
val iem = IdnIem.connect(
    IdnIemConfig(
        desk = "192.168.1.20",           // the desk's machine; port 29215 (HTTPS)
        token = token,                   // a site token: iem:<mix>, or iem:<mix>,<mix>
        caDer = siteCaDer,               // pin the site CA (or caSha256 = the desk's)
        machine = deskFingerprint,       // and the desk's machine, as the site lists it
    ),
    context,                             // holds a Wi-Fi multicast lock while connected
)
iem.setListener { e -> Log.i("iem", e.toString()) }   // {"type": "mix_changed"}, …
iem.play()
// …
iem.close()
```

- **The token** comes from the Site Manager (`POST /api/v1/token` for engine `desk`):
  `iem:<mix>` lets the phone play and change that mix only; `iem:<mix>,<mix>,…` several
  (a musician who plays more than one). A `read` token listens to any mix named in
  `IdnIemConfig.mix` but changes none. Renew it before it expires with `setToken()`.
- **A certificate is needed** (`caDer` or `caSha256`) for any desk but one on the phone
  itself: else `connect` throws `config`, as the token would cross the network in clear.
  `plain = true` allows it, **unsafely**: only on a network of your own under test, or in a
  tunnel that encrypts.
- **The app and the desk are updated together** when the flow's version changes: `connect`
  then throws `http` naming both versions. (Version 3: every packet is tagged with keys the
  library gets over HTTPS; none is taken without.)
- **Transport:** `AUTO` takes multicast when the desk sends it and it arrives, unicast
  otherwise, and tries multicast again when the desk starts again; `setTransport()`
  changes it while playing.
- **Status:** `status()` is JSON: `session`, `transport`, `buffer_ms`, `net_ms` (what
  of it is waited for the network), `net_learned_ms` (what would be by itself), `brief_ms` (what is
  waited for some seconds only, since sound was held up a moment ago), `dead_moments`
  and `longest_dead_ms` (how often the network brought nothing for more than 200 ms and then all
  of it at once, and the longest time it did; no delay is made for that), `loss_pct`,
  `latency_ms` (the desk's tap to the phone's output), `playing`, … . `clock` is
  `"measured"` (frames placed by the desk's own times), `"estimated"` (by when they arrive) or
  `"not_believed"`: the desk's clock can't be right, and its sound is played by when it arrives.
  Worth showing: `clock_off_ms` says how old its times are (less than 0: ahead);
  `way_or_clock_ms`, if not null, that it may be the network instead, taking longer than that.
- **The phone's sound output:** `status()`'s `output` is what the phone really gave `play()`;
  `null` in the first tenth of a second, when not playing, with `render()`, and while a
  lost output can't be opened again.

  | Field | |
  |---|---|
  | `slow` | `true`: no low-latency output on this phone. Worth telling the musician |
  | `performance` | `"low_latency"`, `"none"` (the ordinary, slower way) or `"power_saving"` |
  | `sharing` | `"exclusive"` (the shortest path) or `"shared"` (mixed with other apps' sound; not slow by itself) |
  | `burst_frames`, `burst_ms` | what the phone takes at once (48 frames are 1 ms) |
  | `buffer_ms` | the output's own buffer now: two bursts, one more after each underrun (the `buffer_ms` beside `output` is the wait for the network) |

  How late the output is in all is `output_ms`. It can change when headphones are plugged in
  or out: read it again then.
- **The delay by hand:** `IdnIemConfig.netWait` is `"ceiling"` (the default: the wait for the
  network is learned, `netWaitMs` = 95 ms at the most), `"auto"` (learned, no ceiling) or
  `"fixed"` (always exactly `netWaitMs`: it never grows by itself; what comes later is
  covered). On top of it `netSafetyPct` percent of that wait are waited (5; 0 to 50; at least
  0.3 ms), so a packet a little later than was learned is still heard; `"fixed"` has the 0.3 ms
  alone. Both count from the next `connect`.
- **Events:** every type with its fields, and what to do about it: the table "Events" in
  `media/idn-iem/README.md`. An output that is lost and can't be opened again is an `error`
  event (`"error": "output"`) and `status()`'s `error` until the library has it again
  (`playing` stays true).
- **With the screen off or your app behind another:** run a foreground service of the type
  `mediaPlayback` while playing (`microphone` too for talkback from there), as every
  Android player does; without one the system may stop the app's sound and network. The
  library holds the Wi-Fi multicast lock only: no wake lock, no service.
- **The phone's output lost** (another app holds it, a Bluetooth device gone): the library
  opens it again by itself. When that takes over 2 s, an `error` event of the kind `output`
  says why, and `status()`'s `error` does until the sound is back. `playing` stays true
  meanwhile: you don't call `play()` again.

## The mix

- `mix()`: the mix as played (`{"id", "name", "master_db", "channels": {"<ch>":
  {"level_db", "pan", "mute", "solo"}}}`); `channels()`: the flow's channels (`[{"id",
  "name", "color", "pair", "side"}]`; a stereo pair by its first channel).
- `setLevel(ch, db)`, `setPan(ch, pan)`, `setMute`, `setSolo`, `setInMix`, `setMaster`:
  heard at once, sent to the desk (at most every 15 ms) and saved there. A change the
  desk refuses comes back as an `error` event and the desk's value.
- **Switching mixes:** `mixes()` lists the mixes the phone may play (its token's, or
  every mix for a `read` token); `setMix("keys")` plays another at once, without
  reconnecting (the sound goes on, a `mix_changed` event follows, and the desk shows the
  phone on its new mix).
- **Desk talkback:** when the sound person talks to the musicians, the library plays it
  over the mix at the level the desk sets, whatever the musician's own settings, and
  dims the rest of the mix; `mix()`'s `talkback` says so.
- **Meters:** `setMeters(true)`, then `meters()`: each channel's level at the desk and
  the phone's own output, `[peak, rms]` in dB.

## Your own audio output

```kotlin
val buf = FloatArray(2 * framesPerBurst)
iem.setOutputLatencyMs(outputLatencyMs)   // before the first render(), and when it changes
// In your output's callback (48 kHz, stereo, float):
iem.render(buf, framesPerBurst)
```

Call `render()` from the output's callback, at its rate: it fills what is heard
`outputLatencyMs` later (counted in `status()`'s `latency_ms`). Use `play()` or `render()`,
not both.

## Talkback

```kotlin
val tb = IdnIemTalkback.connect(voice = voiceInfo, token = voiceToken, channel = "Band talkback")
tb.setListener { e -> /* {"type": "ready", "may_talk": true}, {"type": "talking", "on": true}, … */ }
button.setOnTouchListener { _, ev ->
    try {
        when (ev.actionMasked) {
            // The microphone opens, the talk starts.
            MotionEvent.ACTION_DOWN -> tb.press()
            // The talk ends, the microphone is let go: also when the system takes the
            // touch away (a scroll, a dialog, another app in front).
            MotionEvent.ACTION_UP, MotionEvent.ACTION_CANCEL -> tb.release()
        }
    } catch (e: IdnIemException) {
        showWhyNot(e.kind, e.message)             // your own: tell the musician
    }
    true
}
```

- **`press()` throws** an `IdnIemException` when the talk can't start: kind `microphone`
  (it can't be opened, `RECORD_AUDIO` not granted among the reasons), `not_allowed` (this
  user may not talk there) or `closed`. Nothing is left open then. Not caught in a touch
  listener, it ends the app. `talkStart()` and `micStart()` throw the same; after `close()`
  every call throws `closed`, `release()` too.
- **Release on `ACTION_CANCEL` too**, and in the activity's `onStop()`: Android sends no
  `ACTION_UP` for a touch it takes away, and the microphone would stay open.
- **The microphone lost** during a talk (another device plugged in) is opened again by the
  library; while that fails, an `error` event says so.

`voiceInfo` is the Site Manager's `GET /api/v1/voice` answer; the token's audience is
`app:voice`. The talkback channel reaches the desk as an ordinary input, with who is
talking. When the library's microphone is lost while it is open and can't be opened again
for over 2 s, the event `{"type": "mic", "on": false, "why": "…"}` says so, and `"on": true`
when it is back or was let go meanwhile. With your own microphone: `talkStart()`, `feed(pcm, frames, rate)`,
`talkStop()`.

## The test app

`idn-iem-demo-VER-TAG.apk` (in the lab handoff, not a product) connects, plays and logs
its status once a second; its `DemoActivity.kt` says how to drive it from `adb`.

## Not yet

- **Bluetooth latency** is the device's: the library can't shorten it.
- **iOS** uses the C ABI (`media/idn-iem/include/idn_iem.h`); there is no Swift package
  yet.
