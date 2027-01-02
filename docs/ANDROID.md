# IDN display on Android

An Android TV device behind a screen becomes an IDN display: it receives an IDN source,
decodes it in hardware straight to your app's `SurfaceView`, plays its sound over HDMI in
step with the picture, and serves the same display API as a desktop display box (IDN Media
API, `docs/MEDIA-API.md` §9). Your app draws its own screens (not connected, identify, the
logo); the library tells it when.

(A musician's phone as an in-ear monitor is another library: `docs/ANDROID-IEM.md`.
What the device's outbox keeps while it is offline, and how your app queues its own
messages, values and files in it: `docs/ANDROID-OUTBOX.md`.)

- **Library:** `idn-android-VER-TAG.aar`, a release asset of IDN, not on Maven.
  - It holds the Kotlin API `org.idn.android.IdnDisplay` and the native library for
    arm64-v8a, armeabi-v7a (many TV devices run 32-bit Android) and x86_64 (the emulator).
  - The 64-bit libraries are aligned for 16 KB memory pages (Android 15 devices, and
    Google Play's rule from `targetSdk` 35).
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
    implementation(files("libs/idn-android-0.4.60-Beta95.aar"))
}
```

The AAR's manifest adds these permissions:
- `INTERNET`;
- `ACCESS_NETWORK_STATE`;
- `ACCESS_WIFI_STATE`;
- `CHANGE_WIFI_MULTICAST_STATE`.

It also says Wi-Fi is optional (`<uses-feature android:name="android.hardware.wifi"
android:required="false"/>`), so stores don't hide the app from devices on Ethernet only.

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
        val mode = display!!.mode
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
        // close() waits for the network and for any call still under way: not on the main
        // thread, where Android would end the app for it.
        val (display, wifi) = idn to lock
        thread { display.close(); wifi.release() }     // kotlin.concurrent.thread
        super.onDestroy()
    }
}
```

- **Keep it running:** run the display in a foreground service, or Android may stop it
  in the background.
- **Threads:** any thread may call the API, but these talk to the network or wait for it,
  up to 30 s for a join by token, so call them off the main thread:
  - `joinWithCode`, `joinWithToken`, `askToJoin`;
  - `leave`;
  - `close`: it also waits for a call another thread is still in;
  - `queueMessage`, `queueValues`, `queueFile`: they wait for the disk, and a file while
    it is copied.
- **Errors:** `start`, `command` (and `feed` and `identify`, which are commands),
  `joinWithCode`, `joinWithToken`, `askToJoin`, `leave` and the queue calls throw
  `IllegalStateException` with why not in its message. So does any of them after `close`.
  Catch it, or the app ends: a wrong token or a Site Manager that is off is an everyday
  thing.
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
| `show` | What is on the screen, in `showing`: `feed` or `last` (hide your cards), `black`, `logo` (`logo`: the full path of a file to show, or none: your own), `slideshow` (`slideshow`: the full path of a folder, each picture `slide_s` seconds), `test_pattern` (your app draws it). `reason` says why. `rotation` is the screen's turn, 0, 90, 180 or 270 degrees clockwise: turn what you draw in the picture's place by it (see "A screen on its side"). |
| `identify` | Show `lines` (the screen's number and name) large for `seconds`. |
| `place` | Lay the SurfaceView out at `picture` (`[x, y, width, height]` in the screen's pixels, maybe larger than the screen), clipped to `clip` (`[x, y, width, height]` too; all zeros: nothing to show). Overscan, fit, video-wall tiles and the screen's turn all come this way. `rotation` is the turn the decoder gives the picture (degrees clockwise): `picture` is already the turned picture's rectangle, so don't turn the view. |
| `thumbnail_wanted` | Call `idn.thumbnail(id, width)` with the event's `id` and `width`. It takes a PixelCopy of the attached view; where the device won't allow that, the library decodes the feed's latest keyframe instead. |
| `status` | Under `status`: `state` (`idle`, `connecting`, `playing`, `hidden` (the feed comes, but there is no Surface to show it on: your app is in the background), `lost`, `fallback`), `showing`, `reason`, `attempts`, `gave_up`, `for_s`, and the figures under `status.stats`: `fps`, `received`, `shown`, `dropped`, `late`, `decode_errors`, `bitrate_kbps`, `transport`, `encrypted`, `site_trust`, `found_by` (`site`, or `local_network` for a source the site's list doesn't have), `reconnects`, `source_size`, `screen_size`, `sync` (a wall), `decode_limit` (see "Keeping up"). While a new feed is being reached, `reason` says why it hasn't come yet (refused, not found), with the feed before it still on the screen. The same object as the display API's screen status (`docs/MEDIA-API.md` §9). |
| `site` | Joining and the site. Each has one key that says what: `trust`, `joined`, `left`, `file` or `file_error`. `trust.state` is named as the IDN Node names it: `pending` (show `trust.code` for the administrator to compare), `confirm` (`trust.code` to check against the Site Manager's), `waiting`, `enrolled` (`trust.connected`), `code_needed`, `code_accepted`, `wrong_code` (`trust.left`), `code_expired`, `denied`, `revoked`, `no_authority`, `starting` or `error` (`trust.error`). `revoked` comes once: the site removed the device, which let go of it as if it had left, and joins again only when asked to. `joined: "token"` (with the link's status in `link`) and `left: true` say the device joined or left; `file` (`{id, name, path}`) means a file arrived in the media cache, `file_error` (a text) that one couldn't be stored. |

## A screen on its side

The screen's `rotation` setting turns the picture 90, 180 or 270 degrees clockwise, for a
screen hung on its side or upside down. It is set with the other `settings`
(`docs/MEDIA-API.md` §9), as on a desktop display.

- **The feed's picture** is turned by the hardware decoder on its way to the SurfaceView
  (MediaCodec's `rotation-degrees`). Your app only lays the view out as `place` says. For
  a quarter turn, `picture` has the picture's width and height swapped: a landscape
  picture on a portrait screen fills it. Fit, fill, overscan and wall tiles apply to the
  turned picture.
- **A new turn** takes effect at the feed's next keyframe, usually within a second or
  two. The decoder starts again there, so the picture pauses briefly. Until then the
  picture and its `place` stay as they were; the next `place` comes with the turned
  picture.
- **What your app draws** follows the `show` event's `rotation`, which changes at once.
  Turn the logo, the slides and the test pattern by it, as a desktop display does. The
  identify lines and your own cards are up to you.
- **Thumbnails** show the picture turned. PixelCopy reads the view as laid out, and the
  library's own thumbnail from the latest keyframe is turned the same way.
- **Android's own orientation** is separate. Keep your activity in the display's own
  orientation (TV devices are landscape). The screen's size stays the display mode's,
  and the `rotation` setting alone turns the picture.

## Keeping up

The sender is always asked for no more than the screen's size (for a wall tile, the whole
wall in this screen's pixels; turned back for a screen on its side), so a 1080p screen
never gets 4K. Where the device's decoder can't keep up with what comes, the display
asks for less, one step at a time: 2160p60, then 2160p30, then 1080p60, then 1080p30
(a 1080p60 source goes straight to 1080p30). Fewer lines come as a smaller picture, a
lower rate as one picture in N from the sender's encoder (still a whole stream, and
without reconnecting).

- **When it steps down:** each 10 s window (after 3 s to settle from a start or a step)
  is behind when fewer than 95% of the pictures received were shown, 2% or more came too
  late to show, the decoder's input overflowed, or more than 30 access units piled up
  waiting for it. Two behind windows in a row step down once. A window with a loss or a
  reconnect on the network doesn't count, and the count starts again.
- **A decoder that stops** (pictures go in, none come out for 3 s, or 8 s for the first
  one) is not a slow one: it is opened again at a keyframe asked for from the sender, and the
  status says `lost` with "decoder: it stopped giving pictures" until the picture is back.
- **It never steps back up by itself.** The step is kept in `stateDir/decode.json`, by
  the decoder's name and the codec, for this system build: a system update
  (`Build.FINGERPRINT`) forgets it, and so does `idn.resetDecodeLimit()` or setting
  the limit to something else and then `auto` again.
- **Who sets it:** `IdnConfig.decodeLimit`: `auto` (default), `none` (the screen's size,
  whatever happens), or a fixed limit such as `2160p30` or `1080p60`. The screen's
  `decode_limit` setting (`docs/MEDIA-API.md` §9), when the site sets one, wins over the
  app's, as the site's settings do; set it to `""` to go back to the app's.
- **Status:** `status.stats.decode_limit` is `{limit, why, since}`: the limit asked for
  (`2160p30`, or `none`), why (`auto`: a step this device took, or none yet; `set`: the
  app's; `site`: the screen's setting; `none`), and since when (seconds since 1970).
- Off site through the Site Manager's gateway the same is asked of the gateway: it sends
  the device no more than the screen's size and the limit, and the device steps down
  there as on the site's network. One kind of source can't be asked for less: one whose
  pictures cross the gateway as they came (an NDI|HX camera). The device gets it as it
  is and doesn't step down on it. A Site Manager older than this request sends every
  source as it is.

## Joining a site

These calls are on the `IdnDisplay` object:
- `joinWithCode("482913")` joins with a pairing code from the Site Manager. The device
  and the Site Manager must be on the same network. It returns once the code was sent: the
  answer is the `site` event's `trust` (`code_accepted`, `wrong_code` …). A site that takes no
  codes is an `error` with that in `trust.error`, and so is one that lets no device in now.
  Whatever the site answers to the code, it isn't asked for approval instead, and not again by
  itself: the person types a code again, or call `askToJoin()` if approval is what they want.
  (Once `askToJoin()` was called, the device goes on asking for approval after a code that the
  site turned away, until it leaves. A connection lost before the code was used is made again,
  with the code.) It throws when the
  code isn't six digits, no site is found on the network, or the device is in a site already.
- `askToJoin()` asks the Site Manager on the network to let the device in. An
  administrator approves it there; show them the `site` event's `trust.code` to compare.
- `joinWithToken("IDNJ1-…")` joins with a join token made at the Site Manager. It works
  on the network or off-site, with no approval step. It returns once the device is in, and
  throws when the token is refused or the Site Manager isn't reached (after up to 30 s).
- `leave()` leaves the site.
- `state()` returns `{site, service, status}`:
  - `site`: `trust` (as the `site` event's; `state` is `none` while the device is in no
    site, `revoked` after its site removed it, until it joins again, leaves or is started
    again), `link` (the link's status: `enrolled`, `revoked`,
    `connected`, `site` (the site CA's fingerprint), `transport`, `address`,
    `last_error` …) and `fingerprint` (the device's key);
  - `service`: the display service's state, as `GET /api/v1/state` gives it;
  - `status`: the screen's status, as the `status` event's.

Once in a site, the device:
- **appears in the Site Manager's machine list** with its display service, its health
  (CPU, memory, temperatures) and its screen's state;
- **serves the display API** on HTTPS port 29223 (`IdnConfig.lanPort` for another) with
  the site's certificate. Callers need site tokens for the engine `display`, as for any
  display box. `IdnConfig.localPort` also opens the API on the device's loopback, with no
  tokens (any app on the device could use it): off unless you set it;
- **stores files the site sends** in its media cache under their names. The fallback's
  logo and slideshow are looked up there. The cache is looked over each minute, and a file
  that is missing from it, or older there than the site's, is put back; one your app wrote
  under the same name since stays;
- **finds its site again after a restart**: first at the address where it was last connected,
  then by looking on the network, and both again every 30 s until it is connected. So a network
  that drops multicast only matters for the first join, or when the Site Manager's address
  changes. The site's certificate decides whether it is the right one. Why it isn't found is in
  the log, once for each reason (not when you set `discoveryServer`: only that is asked);
- **follows its Site Manager to another address**, also on another network: when the connection on
  the network is down for a minute, the site is looked for every 30 s until it is found (not when
  you set `discoveryServer`). The link then tries the new address too.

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

## The rest of the API

- `IdnConfig`:
  - `cacheDir`: the media cache, where the site's files go (`stateDir/media` when null);
  - `codecs`: the decoders to offer, preferred first (`hevc`, `h264`); null: what
    `IdnDisplay.hardwareCodecs()` finds;
  - `discoveryServer`: the site's Discovery Server, `host:port`; null: looked for on the
    network;
  - `lanPort`, `localPort`: as above;
  - `decodeLimit`: `auto` (default), `none`, or a limit (`2160p30`); see "Keeping up";
  - `outboxMaxMb`: the outbox's limit in MB, 16 to 1024; null: 64
    (`docs/ANDROID-OUTBOX.md`);
  - `screenMs`: how long the TV itself takes to show a picture, in ms (0 to 500); null: 0.
    Android can't tell it: raise it if the sound comes before the picture;
  - `mdnsFallback`: whether a source whose name the site's Discovery Server doesn't have (a
    camera that announces itself by mDNS only) is looked for on the local network as well, and
    then shown without the site's encryption; null: on. `false`: only what the site's list
    has. Hold the multicast lock for it, as for finding sources without a site.
- `idn.queueMessage(type, payload)` (`payload` a `ByteArray`, a `String` or a
  `JSONObject`), `idn.queueValues(listOf(IdnValue(name, value)))`,
  `idn.queueFile(name, path)`: your app's own items for the site, kept in the device's
  outbox until the Site Manager has them. Each returns the item's id (32 hex digits), or
  throws `IllegalStateException` with why not. See `docs/ANDROID-OUTBOX.md`.
- `idn.resetDecodeLimit()`: forgets the steps down the decoder took (see "Keeping up").
- `IdnDisplay.version()`: the native library's version.
- `IdnDisplay.hardwareCodecs()`: the codecs this device decodes in hardware, preferred
  first. Software decoders don't count.
- `IdnDisplay.multicastLock(context)`: a Wi-Fi multicast lock, already held. Release it
  when the display stops. It isn't needed on Ethernet.
- `idn.detach()`: no Surface any more. The decoder closes, the feed is still received and
  its sound plays on.
- `idn.identify(seconds)`: the `identify` event, as the site's API sends it.

**Logo and slideshow files.** A name given in `settings` (`"logo": "church.png"`) is looked
up in the media cache, then in `stateDir`. A full path is taken only inside those
folders. The `show` event always gives the full path.

**When the Surface goes and comes back** (sleep, another app in front): the decoder lets
go of the Surface. The feed is still received and its sound keeps playing; stop the sound
yourself with `feed("")` if you want silence. Meanwhile the status's `state` is `hidden`
and its `showing` `black` (no `show` event: there is nothing for your app to draw), and the
device isn't judged on keeping up. When the Surface is back, the state is `playing` again
and the picture returns at the feed's next keyframe (usually within a second or two).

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
- **The site's name** isn't given, only its CA's fingerprint (`state().site.link.site`).
- **The site's sources** can't be listed from the device; the Site Manager lists them.
- **Starting at boot, HDMI-CEC:** left to your app. Android's CEC control is for system
  apps only.
