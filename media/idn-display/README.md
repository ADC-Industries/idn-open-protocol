# idn-display

Shows an IDN or NDI-Compatible source full screen on a display: a projector, a confidence monitor,
a lobby screen (spec/extensions/idn-display.md). Usually started by the switcher (its
`screen` command); on its own:

```
idn-display SOURCE [--screen N|NAME] [--window] [--audio DEVICE] [--name NAME]
idn-display --list-screens
idn-display SOURCE --kms CONNECTOR          (Linux, no desktop)
idn-display SOURCE --virtual-camera [--camera-size WxH] [--camera-fps N] [--camera-device /dev/videoN] [--camera-name NAME]
```

- `SOURCE`: `HOST (name)` as the sources are listed, or `address:port`.
- `--screen`: a screen by number from 1 or by name (`--list-screens`); default the first.
  The picture fills it with its aspect kept, black around; the cursor is hidden.
- `--window`: in a window instead (Esc closes it).
- `--audio`: the source's sound on that sound card (`default`: the system's), e.g. an
  HDMI projector's speakers. One that isn't there yet, or goes away, is tried again
  after 3 s, then less and less often, up to every minute.
- `--kms`: on Linux with no desktop, straight on a display connector (`HDMI-A-1`, …; the
  user needs the `video` group).

**Virtual camera** (`--virtual-camera`): the source as a webcam for Zoom, Teams and
browsers, at one size (default 1920×1080 at 30), fitted, black while nothing arrives, in BT.709
SDR colours whatever the source's (BT.601, full range and HDR converted).
Linux: v4l2loopback (`sudo apt install v4l2loopback-dkms`, `sudo modprobe v4l2loopback
exclusive_caps=1 card_label="IDN Camera"`). The source is received only while an app reads
the camera (and 5 s after), black written meanwhile; with a v4l2loopback before 0.13, which
doesn't tell of its readers, or a pipe, all the time. Windows 11: "IDN Camera" appears while it
runs (its part, `idn_camera.dll`, registered by the carrying application's installer:
docs/WINDOWS-COMPONENTS.md section 8). `--camera-name NAME` lists it under another name for this
run (1 to 64 characters; Windows only: on Linux the name is the module's `card_label`, and the
option is refused). A product that carries the camera builds with a class id and a name of its
own (`IDN_CAMERA_CLSID`, `IDN_CAMERA_NAME`; same section), so that it doesn't share IDN's
registration with another product on the PC.

With the machine's IDN Node running it uses the site's encryption. It draws on the GPU
(Vulkan, DX12 or Metal), or a software renderer where there is none. SpeedHQ is made into
pictures by the GPU or the CPU, whichever measured better on this machine (kept in its state
folder; `IDN_SHQ_DECODE=gpu` or `cpu` fixes it). A step the GPU fails goes to the CPU and is
tried on the GPU again after a while (`IDN_GPU_RETRY_S`).

**Sources above 8 bits and HDR.** With a real GPU the display asks for all of a source's bits, makes
10-bit RGB from them there (PQ and HLG tone-mapped to SDR) and dithers it to the screen's 8 bits as it
draws, so slow gradients show no steps. An 8-bit SDR source is shown as it is. Settings, as
environment variables:

- `IDN_DISPLAY_DEEP=0`: 8 bits of every source, as without a GPU.
- `IDN_DISPLAY_TONE_KNEE` (0 to 1, default 1): how much of the SDR range is left as it is before
  brighter light is bent under white. At 1 everything above the SDR white is cut off there; at 0.75
  highlights keep some detail and the brightest quarter of the range is a little darker. On the GPU
  only.
- `IDN_DISPLAY_TONE_PEAK` (nits, 203 to 10000, default 1000): the light that becomes white with a knee
  below 1.

## The display service

`idn-display --service` (`idn display --service`; the IDN Node runs it in the desktop
session when `apps.display` is on) looks after this computer's screens for an embedding
application's screen-wall UI (spec §D.8, docs/MEDIA-API.md §9):

```
idn-display --service [--port N] [--lan-port N] [--no-lan] [--state-dir DIR] [--no-node]
```

- Its API is on `http://127.0.0.1:29222/api/v1/` (open on this computer) and, once the
  computer is in a site, on the network at `https://HOST:29223/` for site tokens of the
  engine `display` only. Changes carry `X-IDN-Display: 1`; every change goes into
  `audit.jsonl`.
- `POST /api/v1/feed {"screen": 1, "source": "BOOTH (Program)"}` shows a feed (a
  source, or a routing source it follows); `""` gives the screen back to the desktop.
  The picture stays until the new feed's first one, so changing it shows no black.
- `settings` sets rotation, overscan, fit / fill / stretch, the sound (card, channels,
  level), what to show when the feed goes (the last picture, then the site's logo after
  5 s by default) and a video wall's tile with its bezels. `"audio": {"net_wait": "fixed",
  "net_wait_ms": 15}` sets by hand how long the network is waited for (`"ceiling"`: learned,
  but no longer than that; `"auto"`, the default: as learned); `stats.sound` has the wait in
  force (`net_ms`), the learned one and the samples that came too late. On a wall, `"audio":
  {"hold_pictures": true, …}` (off by default) makes the group's pictures wait until this
  screen's sound can be on time with them, at most `hold_max_ms` (60) longer; the state's
  `stats.sync.sound_adds_ms` says how much that is, on or off. `identify` shows a screen's
  number and name; `GET /api/v1/thumbnail?screen=1` is a JPEG of what it shows.
- `"genlock": {"lock": "auto"}` (the default; `"off"`): the screen's refreshes in step with
  the site clock, so that all such screens refresh at the same moments (a wall with no line
  between two screens). It needs a screen driven directly (Linux with no desktop) that has
  variable refresh, and a mode a little faster than the pictures: 59.94 on 60 Hz, 50 on 60 Hz,
  60 on 120 Hz. `offset_ms` moves one screen against the others, `min_hz` (48) is the slowest
  the screen can refresh, `most_ppm` (2000) how much a refresh period may be changed on the way.
  `stats.genlock` says `locked` or why not, and how the screen runs against the site clock;
  events `refresh_locked` and `refresh_unlocked`. Any other screen shows each picture as before.
- `tv` drives the TV behind a screen over HDMI-CEC (Linux with a CEC adapter; the
  service's user in the `video` group): `{"screen": 1, "power": "on", "input": true}`
  turns it on to this computer, `"power": "standby"` sends it to standby, `"volume":
  "up"` (or `"down"`) with `"steps": 1`–`20` presses the remote's volume key, `"mute":
  true`, `false` or `"toggle"`. The state's `tv` says its power, and its `volume` and
  `muted` where the TV says them (many TVs don't, or only while their own speakers
  play); no volume can be set to a number. The screen's `cec` setting picks the adapter
  (`auto`, `off`, or `/dev/cec0`).
- Each screen given a feed (or identify) runs its own `idn-display --commands --screen
  NAME`, told what to show as JSON lines on its standard input; if it stops it starts again
  after 3 s, then after longer waits, up to a minute, while it keeps ending. The feeds and settings are kept by screen name in `screens.json` in
  the state folder (`display` in IDN's state folder).
- Not on a screen the switcher already drives (its Screens card): two windows would
  take the same screen. A computer with no desktop (`--kms`) isn't served yet.
