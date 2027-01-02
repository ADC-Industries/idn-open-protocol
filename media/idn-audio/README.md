# idn-audio

Sound cards for the IDN Open Protocol, as a separate optional crate (like `idn-ffmpeg`):

- **Capture:** a sound card's input becomes a source (an IDN output carrying audio), for
  a mixer feed, a microphone, or Dante through Dante Virtual Soundcard.
- **Playback:** a source's sound plays on a sound card's output, for monitoring, a
  foyer feed, or back into Dante.

WASAPI on Windows, CoreAudio on macOS, ALSA on Linux (`cpal`); JACK with the `jack`
feature; ASIO sound cards on Windows with the `asio` feature, **on by default**
(`IDN_AUDIO_HOST=asio`).

ASIO is IDN's own host (`src/asio_host.rs`, a cpal custom host) on IDN's interface
definitions (`core/idn-asio-abi`), written from the headers of cwASIO (MIT, © 2024 Stefan
Heinzmann; spec/extensions/asio-interface.md): no Steinberg SDK at build or run time, no
`CPAL_ASIO_DIR`, no bindgen. One ASIO driver runs at a time in a program (ASIO's own
rule); an input and an output stream on it share its buffers. Streams are f32; the
driver's 16/24/32-bit, float and 32-bit-container types are converted. On Linux and macOS
the feature compiles nothing. ASIO is a trademark of Steinberg Media Technologies GmbH.
The GPL OBS plugin links this crate only without the `cards` feature (below): nothing of ASIO,
JACK, WASAPI or `cpal` is in it.

Everything that opens sound cards is behind the `cards` feature (on with `asio` and
`jack`, so by default). With `default-features = false` there are the sound engine's ends
alone (`timed`, `timed_recv`, and `timed_pull` for a routed receiver whose blocks somebody
else asks for), for a program with an output of its own, and on Android `aaudio`: an AAudio
output kept open, each of its blocks with its time to the ear. The Android display and
in-ear libraries use it so, and `idn-plugin-kit`, the ASIO driver, `idn-aoip` and the
CLAP/VST3 plugins for routed sound.

## Clock drift

A sound card's clock runs tens of parts per million off the machine's and the
network's. IDN's sound engine evens that out once for each card, at its own end: what a
card takes is numbered on the site's sample timeline, and what a card plays is played by
those numbers, the card's clock fitted to the timeline as it runs. Nothing in between is
buffered to even out two clocks. One program's sound and a computer's own (`--app`,
`--loopback`) come from no card: they are corrected with a slow servo on a windowed-sinc
resampler (`rubato`), a few ppm at a time and never more than 1000 ppm (under two cents
of pitch), so their timecodes never creep against the video's.

## Tool

```
idn-audio devices
idn-audio send --name Mixer [--device "Dante Virtual Soundcard"] [--channels 2] [--rate 48000]
               [--labels "Kick,Snare,Vox"]
idn-audio recv "HOST (Mixer)" [--device "Speakers"] [--latency MS]
idn-audio recv --routable "Stage monitors" [--device "Speakers"] [--channels 8]
```

Audio routing (spec/extensions/idn-routing.md): `recv --routable NAME` offers the
device's outputs (or the first `--channels`) as receiver NAME on the machine's IDN Node and
plays whatever is routed to it. Routes are made in the IDN Site Manager's routing matrix
(or `idn-node route` on the machine) and kept by the Node, so they come back after a
restart. Each source plays at a delay of its own, summed on the device; only the channels routed travel on the network (`channels/1`). `send --labels`
names a source's channels in the matrix.

Low latency: `send --low-latency` sends 2 ms blocks (default 20) and `recv
--low-latency` plays at the lowest delay the path allows, for monitoring and live sound on
a wired network; the network itself adds well under a millisecond (`cargo run --release
--example audio_latency` in the main crate measures it). When a program's or the
computer's own sound is captured, a jump of over 30 ms in its timing (lost or held-back
input, not clock drift) restarts its drift correction from there rather than steering at
its limit; the send line counts these as `resyncs`.

`recv`, `recv --routable` and `mic` play a source by the numbers of its samples
(`AudioIn::account`): each sample the same time after it was taken, whatever the network
does. A source that gives no numbers is counted as its blocks arrive (`idn_sound::counted`):
a hole in its stamps of more than 20 ms is counted in, a jump of more than 1 s begins the
count anew. How long that time is, for each receiver:

| Asked for | The delay |
|---|---|
| nothing (automatic) | what the path needs and a margin |
| `--low-latency`, `--ultra-low` | what the path needs: the lowest, with a break now and then |
| `--latency MS`, or the site's latency for the receiver | exactly that, and it never moves; what comes too late is missing, covered and counted |

The delay is the whole of it, from the source's card to this one's output, so a set one must
cover both cards' blocks and buffers too; the status says when it is too short. What the path
needs is its known parts added up, the lateness its blocks have shown, and a safety: 5 % of what
this connection itself needs (`IDN_SOUND_SAFETY_PCT`, 0 to 50; what the source added before is not
counted), at least 0.3 ms, for a single block that is later than all before it. (Beside a wait or a delay set by hand it is the 0.3 ms alone.)

The lateness is learned from the arrivals, so the delay grows when the network gets worse.
Where that isn't wanted, `--net-wait` (`recv`, `recv --routable` and `mic`) says how long the
network is waited for: `auto` (the default), `ceiling` (as learned, at most `--net-wait-ms`) or
`fixed` (exactly `--net-wait-ms`, 0 to 1000, from the first block on). What comes later than
that is missing, covered and counted. The rest of the delay is added as before, the margin
too. It is no part of a delay set with `--latency` or by the site, so it is refused beside
`--latency`. The status line says both what the network is waited for and what it asks for.

The margin is measured on the machine. While a receiver plays it notes how late its card's
calls come (the lateness that two moments apart reached), and keeps that for each card's last
8 runs in `audio/cards/NAME.txt` in the state folder. The next start takes the worst of them,
at least 1 ms and at most `--margin-most` (10 ms); a card not known yet starts with 3 ms. A
margin does not change while the card is open.

The status line gives the delay played, wanted (part by part) and needed, the samples
missing, the gaps covered and how often the delay had to rise, and the network's dead moments (nothing
for more than 200 ms and then all of it at once: missing, and not waited for later). A routable receiver tells its
Node the same (`playout`, docs/MEDIA-API.md).

`--device` takes a device's name or the audio system's identifier shown in brackets
(ALSA lists many entries under one name); an exact match wins, else the first entry
containing the text. The playback device is asked for a buffer of about a quarter of
`--latency` (of 10 ms without one), at least 5 ms, or of `--device-buffer` frames; where it
insists on a larger one (some ALSA devices open with hundreds of milliseconds), that is part
of what the path needs.

Encryption and site trust flags are the same as the other tools (`--passphrase`,
`--trust-dir`, `--server`).

`recv` (also `recv --routable`) reports itself to its source as a sound card (`kind`
`sound_card` in its `stats/1` reports), so a desk's `listeners` shows it as one. The Site
Manager lists only routable receivers (through the machine's Node): `recv --routable` as
a sound card, `mic` as a program (a virtual microphone); a plain `recv` doesn't appear
there. `aes67 send` reports itself as a network device.

A sound card that goes away (a USB interface unplugged), `recv`'s or `send`'s, is opened
again once it is back: tried after 3 s away, then less and less often (up to every 60 s); the
status line says it is away meanwhile. (`send --loopback` on Windows: only when the device
also reported an error, as one that plays nothing gives no sound either.)

## Identify

A desk (or any IDN peer with `identify/1`, spec/extensions/idn-extensions.md §E.29) can
ask a `send` or `recv` to show where it is: the transmitter feeding a desk input, or a
receiver of one of the desk's outputs. Asked, it:

- writes a line in its log with who asked;
- blinks the LED named by `--identify-led NAME` (Linux, `/sys/class/leds/NAME`, at its
  `max_brightness`, put back as it was afterwards; elsewhere the option does nothing) for
  the request's seconds, `--identify-blink-ms` on and as long off (default 125, about 4
  blinks a second; held within 20–5000). Two programs naming the same LED take turns: a
  blink holds a lock file (`idn-identify-led-NAME.lock` in `$XDG_RUNTIME_DIR`, else
  `/run/user/<uid>`, else `/tmp`), and a program that finds it taken leaves the LED to
  the other;
- shows the machine on its screens through the local display service (the same identify
  card as the Site Manager's "identify"; nothing when the service doesn't run);
- beeps three times (1 kHz, −20 dBFS, 150 ms each with 150 ms between, soft edges) on
  its outputs, mixed with what plays, **only when the request asks for the tone** and
  only `recv` (it plays sound). The beeps play beside what the
  receiver plays, at a delay of their own whatever `--latency` is. `send`
  never beeps, and neither does `mic` (its sound goes into other programs' recordings;
  it still shows on the screens).

`send`, `recv`, `recv --routable` and `mic` announce `identify/1` (they handle it); a
program built on the library announces it only when it sets `identify` in its input's,
output's or router's configuration.

```
idn-audio recv --routable "Stage monitors" --identify-led ACT --identify-blink-ms 200
```

## Library

`Capture::start(&CaptureConfig, sink)` calls `sink(&mut AudioBlock, timecode)` for each
block (on the audio thread; `Output::send_audio` is safe there). The block is the
capture's own, refilled for the next: a sink that only reads it allocates nothing; to send
it, take it (`std::mem::take(block)`). `Playback::start(&PlaybackConfig)`
then `Playback::receiver(settings)`, which plays any number of sources by their numbers,
each at a delay of its own (`timed_recv::Receiver::arrived` for each `AudioIn`, with its
account and a channel map; `places::Places` counts the samples of a source that gives
none). For one source alone, `Playback::timed()` takes blocks with their accounts and
`push(sample_rate, &channels)` blocks without. `Playback::clock()` is the device's clock.
`devices()` lists the sound cards. See the crate docs.

When a sample is heard (lip-sync): `Receiver::playout(source)` gives the delay a source is
played at, from the moment its samples were taken to the moment they are heard
(`TimedIn::played_ns` for `Playback::timed()`), so a host shows a picture that long after it
was taken. `Playback::output_delay()` is the device's part of it: its buffer and output
latency, from its callback timestamps (zero until the first callback).

A device's health: `Playback::status()` / `Capture::status()` give a `DeviceStatus`
(`Running`; `Failing`: errors in the last 2 s; `Lost`: no sound taken or given for a
second, unplugged or taken by another program, or a capture ended), with the last
error's words; `on_status(f)` calls `f` at once and at each change of state until the
stream is dropped (reopen a lost one, show why). `probe_device(name, Direction::Output |
Input)` opens the device in its default format as playback or capture would and closes it
again without starting it (tens of milliseconds; probes run one at a time, safe to call
from several threads): whether it opens now, why not (`DeviceProblem::Missing`, `Busy`,
`NoPermission`, `Other`, with the audio system's words), and the most channels it
offers. A device another program holds is found and reported `Busy`, by the probe and by
`Playback::start` / `Capture::start` (an `io::Error` of kind `ResourceBusy`;
`PermissionDenied` and `NotFound` likewise); `devices()` still lists it, with `busy` set
and its formats unknown.

Features: `asio` (Windows, on by default) adds ASIO sound cards (IDN's own host, no
SDK); `default-features = false` leaves it out and keeps
everything else (WASAPI, ALSA, CoreAudio, PipeWire through ALSA); `jack` adds JACK on
Linux.

Build: `cargo build --release -p idn-audio` (Linux needs ALSA's development files,
`libasound2-dev`). Cross-building for Windows: `cargo build --release --target
x86_64-pc-windows-gnu -p idn-audio` with `gcc-mingw-w64-x86-64`, `g++-mingw-w64-x86-64`
installed (the compilers are set in `.cargo/config.toml`); ASIO needs nothing more. On Windows
the default host is WASAPI (every device, Dante Virtual Soundcard included);
`IDN_AUDIO_HOST=asio` opens the interface's ASIO driver instead, for its lower latency.

Licensing: MIT OR Apache-2.0; `cpal` is Apache-2.0, `rubato` MIT.

## This computer's sound, and IDN as a microphone (Windows)

- `idn audio send --name Desktop --loopback`: what a playback device plays (default the
  system's), as an IDN source. On Linux it is the desktop's default output (no
  `--device`): its monitor (`@DEFAULT_MONITOR@`), recorded by the sound server's `parec`
  (the PulseAudio utilities; PipeWire's PulseAudio interface serves it too) in a child
  process that ends with the capture. Without `parec` the capture says so.
- `idn audio send --app spotify`: one program's sound only, with its child processes
  (Windows 10 2004 and later; a browser plays from a child). Named after the program
  unless `--name`. When the program exits the command ends with status 3, so a supervisor
  (the session agent, `idn-session`) starts it again for the program's next run.
- `idn audio mic`: the routable receiver "IDN Microphone" (`--name`), whose sound plays
  into a virtual cable (IDN's virtual sound card on Windows 11, the bundled Virtual Audio
  Driver; also VoiceMeeter or Virtual Audio Cable if installed; the first found, or
  `--device`); programs record it from the cable's other side ("Virtual Mic Driver").
  Windows 10 has no virtual microphone of IDN's own.
- The IDN Node's sound settings (on its API, or from the Site Manager) set these to run
  whenever you are logged in: the per-user helper (`idn-session`, in every session)
  keeps them running.


## AES67

AES67 equipment (stage boxes, consoles, Dante devices in their AES67 mode) directly on the
network, without a sound card (spec/extensions/idn-aes67.md):

```
idn audio aes67 list                                  # streams announced on the network (SAP)
idn audio aes67 recv "Console Out 1-2" [--name FOH]   # a stream (by name, or an SDP file) as an IDN source
idn audio aes67 send "HOST (Mixer)" --name "IDN Mix" [--channels 8] [--address 239.69.1.10]
```

Streams sent are L24 at the machine's sample rate (48 kHz unless the site or `--rate` says 44.1 or 96; §N.40) in 48-frame packets (1 ms at 48 kHz, 1.088 ms at 44.1, 0.5 ms at 96), announced with SAP every 30 s and
withdrawn when they stop; `--sdp-file` writes the SDP for receivers that don't read SAP.
With the IDN Node's site clock (PTP, the service on the standard ports) the packets are
timed by it and the SDP names its grandmaster, and a received stream on the same
grandmaster gets timestamps from its media clock, so it lines up with every other IDN
source. Received streams may be L24 or L16, any packet time; `--jitter-ms` (4) is how
long a missing packet is waited for, then it is silence: at most a second for a gap, and never
more than the time that has gone by; past that the stream goes on at the next packet (`gaps passed
over` in the status line). `--ttl 0` keeps a stream on this machine (tests).

Each packet sent carries the samples of its own number less `--latency`
(20 ms), exactly. The latency then runs from when the sound was taken at its source, so it must
cover the way here; the status line says when it is too short, and what was missing. The
line's counts are in docs/MEDIA-API.md ("An AES67 stream sent").
