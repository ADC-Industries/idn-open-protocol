# IDN display on Android

An Android TV device behind a screen becomes an IDN display: it receives an IDN source,
decodes it in hardware straight to your app's `SurfaceView`, plays its sound over HDMI in
step with the picture, and serves the same display API as a desktop display box (IDN Media
API, `docs/MEDIA-API.md` §9). Your app draws its own screens (not connected, identify, the
logo); the library tells it when.

- **Library:** `idn-android-VER.aar`, a release asset of IDN, not on Maven.
  - It holds the Kotlin API `org.idn.android.IdnDisplay` and the native library for
    arm64-v8a, armeabi-v7a (many TV devices run 32-bit Android) and x86_64 (the emulator).
- **Requirements:**
  - Android 14 (API 34) or later.
  - A hardware H.264 or HEVC decoder. Every TV chip has one: Amlogic, MediaTek,
    Rockchip, Qualcomm, Nvidia Tegra and Allwinner are the families IDN supports.
  - Kotlin's standard library, which your Kotlin app already has.
- **Your server:** it must send compressed video (H.264 or HEVC) to the device. IDN does
  this by itself: the device says it takes compressed video only, and the server encodes
  for it.
  - It uses the server's GPU encoder.
  - With no GPU encoder, it uses the CPU's, about one core per 1080p60 stream.
  - A machine set to the GPU only never uses the CPU's.

## Adding it

```kotlin
// app/build.gradle.kts
dependencies {
    implementation(files("libs/idn-android-0.4.10.aar"))
}
```

The AAR's manifest adds these permissions:
- `INTERNET`;
- `ACCESS_NETWORK_STATE`;
- `ACCESS_WIFI_STATE`;
- `CHANGE_WIFI_MULTICAST_STATE`.

If your app shrinks its code, the AAR's `proguard.txt` keeps the API's classes.

## Showing a source

```kotlin
class ScreenActivity : Activity() {
    private lateinit var idn: IdnDisplay
    private lateinit var lock: WifiManager.MulticastLock

    override fun onCreate(saved: Bundle?) {
        super.onCreate(saved)
        val surface = SurfaceView(this)
        setContentView(surface)
        lock = IdnDisplay.multicastLock(this)          // Wi-Fi: finding sources (mDNS)
        val mode = windowManager.defaultDisplay.mode
        idn = IdnDisplay.start(IdnConfig(
            name = "Lobby left",                       // the device's name on the site
            stateDir = File(filesDir, "idn"),          // keys and settings: private storage
            width = mode.physicalWidth, height = mode.physicalHeight,
            refreshHz = mode.refreshRate.toDouble(),
        ))
        idn.attach(surface)
        idn.setListener { e -> onIdn(e) }              // on the main thread
        idn.feed("BOOTH (Program)")                    // or let the site's API set it
    }

    override fun onDestroy() {
        idn.close()
        lock.release()
        super.onDestroy()
    }
}
```

- **Keep it running:** run the display in a foreground service, or Android may stop it
  in the background.
- **Threads:** any thread may call the API, but these talk to the network or wait for it,
  seconds at worst, so call them off the main thread:
  - `joinWithCode`, `joinWithToken`, `askToJoin`;
  - `leave`;
  - `close`.
- **The screen's size** is the display mode's. When the mode changes, call
  `idn.screenSize(width, height)`. The SurfaceView's own size doesn't count: you lay it
  out as `place` says.
- **The feed:** `feed(source)` takes any of these:
  - a source name, `HOST (name)`;
  - a routing source, followed wherever it is switched;
  - `address:port`;
  - `""` for nothing.

## Events

Each event is a `JSONObject` with `t`.

| `t` | What to do |
|---|---|
| `show` | What is on the screen: `feed` or `last` (hide your cards), `black`, `logo` (`logo`: a file to show, or none: your own), `slideshow` (`slideshow`: a folder, each picture `slide_s` seconds), `test_pattern`. `reason` says why. |
| `identify` | Show `lines` (the screen's number and name) large for `seconds`. |
| `place` | Lay the SurfaceView out at `picture` (`[x, y, width, height]` in the screen's pixels, maybe larger than the screen), clipped to `clip`, turned `rotation` degrees. Rotation, overscan, fit and video-wall tiles all come this way. |
| `thumbnail_wanted` | Call `idn.thumbnail(id, width)`. It takes a PixelCopy of the attached view; where the device won't allow that, the library decodes the feed's latest keyframe instead. |
| `status` | The screen's state (`idle`, `connecting`, `playing`, `lost`, `fallback`) and its figures: frames per second, dropped, decode errors, bit rate, transport, encryption, wall sync. |
| `site` | Joining and the site. `trust.state` is named as the IDN Node names it: `pending` (show `trust.code` for the administrator to compare), `confirm` (`trust.code` to check against the Site Manager's), `waiting`, `enrolled` (`trust.connected`), `code_needed`, `code_accepted`, `wrong_code` (`trust.left`), `code_expired`, `denied`, `revoked`, `no_authority`, `starting` or `error` (`trust.error`). `joined` (`"token"`) and `left` say the device joined or left; `file` (`id`, `name`, `path`) means a file arrived in the media cache, `file_error` that one couldn't be stored. |

## Joining a site

These calls are on the `IdnDisplay` object:
- `joinWithCode("482913")` joins with a pairing code from the Site Manager. The device
  and the Site Manager must be on the same network.
- `askToJoin()` asks the Site Manager on the network to let the device in. An
  administrator approves it there; show them the `site` event's `trust.code` to compare.
- `joinWithToken("IDNJ1-…")` joins with a join token made at the Site Manager. It works
  on the network or off-site, with no approval step.
- `leave()` leaves the site. `state()` returns `{site, service, status}`.

Once in a site, the device:
- **appears in the Site Manager's machine list** with its display service, its health
  (CPU, memory, temperatures) and its screen's state;
- **serves the display API** on HTTPS port 29223 (`IdnConfig.lanPort` for another) with
  the site's certificate. Callers need site tokens for the engine `display`, as for any
  display box. `IdnConfig.localPort` also opens the API on the device's loopback, with no
  tokens (any app on the device could use it): off unless you set it;
- **stores files the site sends** in its media cache under their names. The fallback's
  logo and slideshow are looked up there.

## The display API from your app

`idn.command(name, body)` runs a display service command, the same as
`POST /api/v1/<name>` on the network. For example:

```kotlin
idn.command("settings", JSONObject()
    .put("screen", 1)
    .put("fallback", JSONObject().put("after_s", 5).put("show", "logo").put("logo", "church.png"))
    .put("audio", JSONObject().put("channels", JSONArray(listOf(0, 1))).put("volume_db", -6)))
idn.command("label", JSONObject().put("screen", 1).put("label", "Lobby left"))
```

The device has one screen, `1`, named `HDMI`.

## Off-site

A device that joined with a join token works away from the site's network too (another
building, a hotspot). Nothing changes in your app: the feed names are the same
`HOST (name)`.

- **Pictures and sound** come from the Site Manager's gateway, on the device's own link.
  The administrator turns on *site media* at the Site Manager (it needs `idn-codec` beside
  it). Only sources in site media's groups (`public` by default) are offered; any other
  shows as lost with "isn't offered over the link".
- **A direct path** is tried beside the gateway's copy when the source's machine runs an
  IDN Node and the site has a Discovery Server. When it works (within 8 s), the picture
  moves to it without black: the sender's own H.264 or HEVC, end to end with the site's
  certificates. A sender that only sends SpeedHQ, or a network that blocks the path,
  stays on the gateway's copy. A failed path isn't tried again for 5 minutes.
- **Control** goes through the Site Manager:
  `ANY https://SITE-MANAGER/api/machines/{fingerprint}/display/<path>`, for example
  `POST …/display/api/v1/feed`. Send the Site Manager's own credentials in
  `Authorization` (an Operator), the display token in `X-IDN-Display-Token`, and
  `X-IDN-Display: 1` on a change, as on port 29223. The device checks the token as it does
  there, and a user removed at the Site Manager loses access within seconds. The event
  socket isn't carried this way. Off site the device doesn't open port 29223 on the
  network it is on.
- When the device is back on the site's network, it finds the site within about 30 s and
  receives on the network again.

## Not yet

- **Off-site wall sync:** a wall group's devices off site aren't kept in step (no
  `sync/1` across the link).
- **Key storage:** the device key is a file in your app's private storage, not in the
  Android Keystore.
