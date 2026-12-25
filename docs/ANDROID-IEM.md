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
- **Requirements:** Android 14 (API 34) or later; Kotlin's standard library, which your
  Kotlin app already has.
- **Sound:** played by AAudio in its low-latency mode, an exclusive stream where the
  device gives one, with a buffer of two bursts that grows by one at each underrun.
  Headphones plugged in or out, or a Bluetooth device coming or going, reopen the stream
  by themselves. (Bluetooth adds its own latency, often 100 ms or more: wired
  headphones or a USB adapter are what musicians use.) Or play the mix with your own
  output through `render()`.

## Adding it

```kotlin
// app/build.gradle.kts
dependencies {
    implementation(files("libs/idn-iem-0.4.54-Beta89.aar"))
}
```

The AAR's manifest adds `INTERNET`, `ACCESS_NETWORK_STATE`, `ACCESS_WIFI_STATE` and
`CHANGE_WIFI_MULTICAST_STATE`, and says Wi-Fi is optional. Talkback with the library's
microphone needs `RECORD_AUDIO` as well: your app declares it and asks the user. If your
app shrinks its code, the AAR's `proguard.txt` keeps the API's classes.

## Playing a mix

```kotlin
// Off the main thread: connect waits for the desk (5 s at most by default).
val iem = IdnIem.connect(
    IdnIemConfig(
        desk = "192.168.1.20",           // the desk's machine; port 29215 (HTTPS)
        token = token,                   // a site token: iem:<mix>, or iem:<mix>,<mix>
        caDer = siteCaDer,               // pin the site CA (or caSha256 = the desk's)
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
- **Transport:** `AUTO` takes multicast when the desk sends it and it arrives, unicast
  otherwise, and tries multicast again when the desk starts again; `setTransport()`
  changes it while playing.
- **Status:** `status()` is JSON: `session`, `transport`, `buffer_ms`, `loss_pct`,
  `latency_ms` (the desk's tap to the phone's output), `playing`, … .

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
// In your output's callback (48 kHz, stereo, float):
iem.render(buf, framesPerBurst)
iem.setOutputLatencyMs(outputLatencyMs)   // counted in status()'s latency_ms
```

`render()` paces the jitter buffer: call it from the output's callback, at its rate. Use
`play()` or `render()`, not both.

## Talkback

```kotlin
val tb = IdnIemTalkback.connect(voice = voiceInfo, token = voiceToken, channel = "Band talkback")
tb.setListener { e -> /* {"type": "ready", "may_talk": true}, {"type": "talking", "on": true}, … */ }
button.setOnTouchListener { _, ev ->
    when (ev.action) {
        MotionEvent.ACTION_DOWN -> tb.press()     // the microphone opens, the talk starts
        MotionEvent.ACTION_UP -> tb.release()     // the talk ends, the microphone is let go
    }
    true
}
```

`voiceInfo` is the Site Manager's `GET /api/v1/voice` answer; the token's audience is
`app:voice`. The talkback channel reaches the desk as an ordinary input, with who is
talking. With your own microphone: `talkStart()`, `feed(pcm, frames, rate)`,
`talkStop()`.

## The test app

`idn-iem-demo-VER-TAG.apk` (in the lab handoff, not a product) connects, plays and logs
its status once a second; its `DemoActivity.kt` says how to drive it from `adb`.

## Not yet

- **Bluetooth latency** is the device's: the library can't shorten it.
- **iOS** uses the C ABI (`media/idn-iem/include/idn_iem.h`); there is no Swift package
  yet.
