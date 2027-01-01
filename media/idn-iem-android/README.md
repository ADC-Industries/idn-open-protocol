# idn-iem-android

IDN in-ear monitoring on Android: the phone mixing library (`idn-iem`'s receiver and
talkback) as `libidn_iem_android.so` with a Kotlin API (`org.idn.iem.IdnIem`,
`org.idn.iem.IdnIemTalkback`) and the phone's sound played and the microphone taken by
AAudio in its low-latency mode. `scripts/build-android.sh` builds it into
`idn-iem-VER.aar` (Android 10, API 29, or later) with a test app; the app developer's guide is `docs/ANDROID-IEM.md`.

- `src/lib.rs`: the handles the Kotlin objects hold (`Phone`, `Talk`) and the JNI
  methods; errors are thrown as `IdnIemException(code, kind, message)` with the C ABI's
  codes (`media/idn-iem/include/idn_iem.h`).
- `src/sound.rs`: AAudio out (a data callback that renders the mix; an exclusive stream
  where there is one; the buffer grows by a burst at each underrun; a stream the system
  ends is opened again) and in (talkback). Each block is rendered with its own time to the
  ear, from the stream's timestamps. What the phone really gave (sharing and performance
  mode, burst) is the status' `output`. Off Android there is none. How a stream is opened and
  kept is `idn_audio::aaudio`, shared with the display library.
- `android/`: the Kotlin API, the AAR's manifest, and the test app (`demo/`).

On other systems the crate builds without sound, so its tests run with the workspace's.
