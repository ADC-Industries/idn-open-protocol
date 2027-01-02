# idn-plugin-kit: the framework under a host application's IDN plugin

An application that offers IDN sources and outputs inside another program (OBS Studio,
a video mixer, a playout tool) builds a plugin for that program and ships it under its
own name. This crate is everything such a plugin does that is not the host program's own
API: receiving a source and handing its pictures and sound over, sending what the host
renders, tally, the settings and their defaults, the network and encryption setup, and
the mapping of the host's clock to IDN timestamps so that sound and picture leave
together. The host's own layer is then only its API calls, the registration of its
source and output types, its settings UI, and its structs turned into the kit's types.

- **Licence.** MIT OR Apache-2.0, like the rest of IDN. No host's library is linked or
  named in its types, so a plugin under any licence can use it. `media/idn-obs` is the
  example: OBS Studio's layer on the kit (GPL, as it links libobs).
- **Not in the release.** Like the example plugin, the kit is built by the application
  that ships a plugin (`cargo build --release -p idn-plugin-kit`, or as a dependency of
  its own plugin crate). It needs FFmpeg's development files (the `idn-ffmpeg` crate)
  and turns on the library's `gpu` feature.

## API

| Item | What it is |
|---|---|
| `init(Host { name, app, log, clock_ns })` | Tells the kit the host's short name ("OBS": default receiver and output names), the program name the IDN Node is told, where log lines go, and the host's monotonic clock in nanoseconds. Once, at load. |
| `SettingsRead` | A trait over the host's saved settings: `string`, `bool`, `int` by key (`opt`: non-empty, trimmed). |
| `keys::*`, `Value` | The settings' keys (NUL-ended, for C hosts) and default values. |
| `SourceSettings`, `OutputSettings`, `RoutedSettings`, `NetSettings` | Each with `read(&impl SettingsRead)` and `defaults() -> Vec<(&CStr, Value)>`. |
| `SourceSide` | One source: `needs_restart(&cfg)`, `start(cfg, Box<dyn SourceSink>) -> TallyHandle`, `stop()`, `tally()`, `size()`. Receives on two threads of its own, one for the sound and one for the pictures; stops when dropped. `start` stops the one before it first and waits for it, as `stop` does. |
| `SourceSink` | The host's side of a source: `video(&VideoFrame)` (planes or tone-mapped RGBA, IDN timestamp in ns), `sound()` (its `SoundSink`, asked once at the start); optionally `gpu()` and `video_gpu(..)` for a host that draws from GPU textures. |
| `SoundSink` | The host's side of a source's sound: `audio(&AudioFrame)`, called on another thread than `SourceSink`'s, at the same time, so a picture's work never holds up the sound. |
| `Tally`, `TallyHandle` | Program and preview; `set` from the host's scene events, sent to the sender by the source's thread. |
| `OutputSide` | One output: `start(&OutputSettings, OutputFormat, later) -> Result<Started, String>` (`Sending`, or `Waiting` for the IDN Node), `waiting()`, `video(&VideoFrame)` (I422 planes on the host's clock), `audio(ts_ns, Vec<Vec<f32>>)`, `stop()`, `abort()`, `sent()`, `dropped()`. |
| `RoutedSide` | A routable receiver on the IDN Node: `update(&RoutedSettings, AudioSink)` hands 10 ms blocks to the host; `stop()`. All of it is played by its place on the sample timeline, counted here where it says none, each transmitter at the delay its path needs (low latency: without a margin) or the site sets, at least 30 ms (`idn-audio` without its `cards` feature). |
| `VideoFrame`, `PlaneRef`, `FrameFormat`, `PixelFormat`, `ColorSpace`, `Range`, `Transfer`, `AudioFrame`, `ToneMap` | Plain types for pictures and sound, borrowed for the call. |
| `find_sources(wait, &net)` | The sources a source with the settings `net` can find, for a source picker: those at the Discovery Server when there is one (the settings' own, else the IDN Node's), else those mDNS finds. An error when the server doesn't answer in `wait`. (A name the server doesn't have can still be received: `SourceSettings::mdns_fallback`, the key `mdns_fallback`, on by default, looks for it on the local network, unencrypted.) |
| `output_page` | The model of a host's outputs settings (program and preview): defaults, a change checked, each output's settings. |
| `node()`, `net_config(..)`, `ClockMap`, `ffmpeg()`, `gpu::device()`, `shq_choice` | The parts underneath, for a host that wants them. |

## Using it from a host plugin

```rust
use idn_plugin_kit::{self as kit, AudioFrame, SoundSink, SourceSettings, SourceSide, SourceSink, VideoFrame};

struct MySink { /* the host's source handle */ }

impl SourceSink for MySink {
    fn video(&mut self, f: &VideoFrame<'_>) {
        // f.format (planes, colour space, range), f.planes(), f.timestamp_ns -> host's frame
    }
    fn sound(&self) -> Box<dyn SoundSink> {
        Box::new(MySound { /* the host's source handle */ })
    }
}

struct MySound { /* the host's source handle */ }

impl SoundSink for MySound {
    fn audio(&mut self, a: &AudioFrame<'_>) {
        // a.channels (planar f32), a.frames(), a.sample_rate, a.timestamp_ns -> host's audio
    }
}

fn on_load() {
    kit::init(kit::Host { name: "MyHost", app: "My Host", log: my_log, clock_ns: my_clock });
}

fn on_settings_changed(side: &SourceSide, settings: &impl kit::SettingsRead, own_name: &str) {
    let cfg = SourceSettings::read(settings, own_name);
    if side.needs_restart(&cfg) {
        side.stop();
        if !cfg.source.is_empty() {
            let tally = side.start(cfg, Box::new(MySink {}));
            // keep `tally`; call tally.set(kit::Tally { program, preview }) on scene changes
        }
    }
}
```

An output is the same shape: `OutputSettings::read`, then `OutputSide::start` with the
size, rate and sample rate the host was asked to render at, then each rendered frame to
`OutputSide::video` and each block of sound to `OutputSide::audio`, both stamped on the
host's clock (`Host::clock_ns`); the kit maps them to IDN timestamps.

An output is encrypted as its settings say, or it doesn't send. With `use_node` (the
default) and no IDN Node answering, `start` gives `Started::Waiting` with the reason: the
host feeds it as usual and none of it is sent, the Node is asked again with growing waits
(up to 15 s), and `later` is called once when the output is on the network or can't be.
Show `OutputSide::waiting()` to the user. Unencrypted sending is `use_node` off with the
other network fields empty (or `IDN_NODE=off` for the whole program). A passphrase or a
trust directory that can't be used is an error of `start`; a trust directory on another
machine is refused.

## What stays in the host's layer

- The host's API: registration, callbacks, its settings UI (labels and lists under the
  kit's keys), its log, its clock.
- Converting the kit's formats to the host's (and its colour matrix, if it wants one).
- Drawing from GPU textures shared with the host's renderer: tied to the host's
  graphics context (OBS: `gpu_view.rs` in `media/idn-obs`). The kit gives such a host
  the device (`gpu::device()`) and hands it pictures through `SourceSink::video_gpu`.

## Tests

`cargo test -p idn-plugin-kit`: the settings, the picture formats and tone-map choice,
the output's plane copy, tally, the outputs settings model, and routed sound on the sound
engine in pretend time.
