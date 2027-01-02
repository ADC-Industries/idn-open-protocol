# Integrating IDN Open Protocol into a host application

For developers wiring `idn-open-protocol` into an application such as the presentation
server, behind its video sink/source trait. All the code below also lives in
[`examples/integration.rs`](../core/idn-open-protocol/examples/integration.rs), which is built and run, so it
matches the API. Run it with `cargo run --release -p idn-open-protocol --example integration`. Every type
and option is described in the API reference: run `scripts/build-docs.sh`, then open
`docs/api/index.html` — or, once you depend on the crate, `cargo doc -p idn-open-protocol
--open` from your own workspace builds the same reference. The IDN specification (the
documents referred to as `spec/…` and `spec/extensions/…`) is published separately and is
coming soon.

IDN Open Protocol is NDI-Compatible: its senders and receivers interoperate with NDI 6.3
software, verified against NDI 6.3 in a lab. NDI® is a registered trademark of Vizrt NDI
AB; this project is not affiliated with or endorsed by Vizrt.

**Versioning — what to depend on.** Pin a tagged release, not `main`: the current one is
**`v0.4.60-Beta95`** (a pre-release). 0.4 is the baseline of the one product (one IDN
Node, one IDN Site Manager; the Media and Industrial editions are retired). It breaks the
0.3 API and the link, so start an integration here: [../CHANGELOG.md](../CHANGELOG.md)
lists what changed from 0.3, and a 0.3 machine shows `too_old` at a 0.4 Site Manager.
IDN is libraries: your application links the crates from the tagged source and builds the
few programs it carries itself. A tag's release assets are the napi binding's tarball
(`adc-industries-idn-site-manager-VER.tgz`), the browser Voice library's
(`adc-industries-idn-voice-web-VER.tgz`), the two Android libraries
(`idn-android-VER-TAG.aar`, `idn-iem-VER-TAG.aar`) and `SHA256SUMS` over them (the Site
Manager sidecar's container image is built from
`installer/docker/site-manager-sidecar/Dockerfile`, not shipped); the release notes say
which have been lab-checked. IDN has no installers or packages of its own: your installer
carries the programs you built, as
[WINDOWS-COMPONENTS.md](WINDOWS-COMPONENTS.md) and
[LINUX-COMPONENTS.md](LINUX-COMPONENTS.md) say (each has the build commands). Tags don't move; `main` does, and may break at any commit between releases. [../CHANGELOG.md](../CHANGELOG.md) lists breaking changes and the rules the API
follows: types you only read (`OutputStats`, `TappedFrame`, the `SendError` enum) are
`#[non_exhaustive]` — match them with a trailing `..` — and config structs are built from
`Default`/`::new` (`PublisherConfig { .., ..Default::default() }`, `OutputConfig::new`), so
a later added field doesn't break your build.

**IDN as servers and libraries.** IDN has no UI of its own: no Node panel, no Site
Manager pages, no tray. The program that carries it provides the UI, on the APIs. To host
IDN's Node, Site Manager, switcher, desk or session agent in your program, or drive them
over HTTP or the push channel, see [MEDIA-API.md](MEDIA-API.md). This document is about
the protocol library itself.

**In-ear mixes on phones.** The musician's phone app embeds IDN's mixing
library, crate `idn-iem` (`media/idn-iem`): it takes the desk's IEM flow (Opus, unicast or
multicast) and mixes it by the musician's mix saved on the desk and followed live. Rust
API `idn_iem::receiver::Receiver` (`connect`, `render`, `set_level` …, `status`,
events). Push-to-talk goes through IDN Voice, not the desk: `idn_iem::talkback::Talkback`
(`connect` with the Site Manager's `GET /api/v1/voice` answer (in-process, with or
without the LAN API: `host::Handle::voice_info()`), an `app:voice` site token and the
talkback channel; `talk_start`, `talk_feed` at any rate, `talk_stop`, `status`,
events), which the desk hears as the channel's routed program input. A site can run Voice
with voice, text messages or both, and change it while it runs
([HOSTING.md](HOSTING.md), "Voice and messaging"). The site's program and a person's app can
exchange small texts of their own on Voice's connection (there, "App data"): at most once,
nothing stored, a push kept a minute for an app out of reach. Both have a C ABI for Kotlin (JNI) and Swift
(`include/idn_iem.h`, built as a `cdylib` for Android or a `staticlib` for iOS with
`cargo rustc --crate-type`). Its build targets, threads and latency budget:
[media/idn-iem/README.md](../media/idn-iem/README.md); the protocol: spec idn-iem.md.

## 1. The three pieces

| You need | Use | Threads |
|---|---|---|
| Named outputs (program, lower third, stage display…) | `api::Publisher` + one `api::Output` each | Each output has its own worker |
| Inputs (cameras, other software) | `input::Input` | Each input has its own worker |
| A source list for the UI | `discovery::Browser` | One background thread |

Nothing in the library blocks your render loop, panics on bad input, or prints. Errors
are returned as values. For diagnostics, install a logger once:

```rust
idn_open_protocol::log::set_logger(|m| tracing::debug!("{m}"));
```

It is called on a thread of the log's own, one line at a time, so a slow one holds up nothing:
up to 2000 lines wait (`IDN_LOG_QUEUE`), more are left out and counted. `log::line_ms()` in it is
when the line was said. The last lines are written when `main` returns; before ending the process
in another way call `log::before_exit()` (`log::exit(status)` does both).

## 2. Outputs

```rust
let publisher = Publisher::new(PublisherConfig::default())?;   // one per process
let mut cfg = OutputConfig::new("Lower third");                 // full name: "HOST (Lower third)"
cfg.alpha = true;                                               // SHQ7: key + fill
cfg.frame_rate = (30000, 1001);                                 // any N/D, per output
let out = Output::new(&publisher, cfg)?;

let mut f = VideoFrame::rgba(1920, 1080, rgba, AlphaMode::Premultiplied);
f.timestamp = Some(t_100ns);   // optional: 100 ns since the Unix epoch; None = now
out.send(f)?;                  // returns at once
```

- **Stamp captured pictures when they were captured.** `None` stamps a frame at the
  `send` call; a picture that waited for capture, decoding or conversion is then late by
  that wait, a fixed lip-sync error. Give its capture moment instead:
  `api::timestamp_ago(age)` (it waited `age`) or `api::timestamp_at(mono_ns)` (a moment
  on `ptp::mono_ns`, the machine's monotonic clock, as V4L2 and PipeWire stamp). Both
  are on the clock `timestamp_now` uses (site time while the site clock is usable) and
  never in the future. The library's own captures (webcams, screens, the OMT bridge) do.

- **`send` never blocks.** Frames go into a one-slot mailbox and the newest wins. If you
  submit faster than the output processes, older frames are replaced and counted in
  `out.stats().replaced`. Your one-slot channel in front of the sink can therefore go:
  calling `send` directly from the render loop is fine.
- **Static frames are almost free.** If a frame is byte-identical to the previous one,
  its encoding is reused, which is ideal for lyrics re-sent at the output rate. A static
  1080p30 output costs about 15× less CPU than a changing one. Passing the same
  `Arc<[u8]>` again is the cheapest; equal contents in a new buffer are detected too
  (a memcmp, about 1 ms at 1080p).
- **One pixel layout per frame.** `f.pixels` is a `Pixels`: `Rgba { data, stride, alpha,
  bgr }` (8-bit RGBA, or BGRA with `bgr`), `P216` or `P016` (16-bit Y'CbCr, below).
  `VideoFrame::rgba`, `bgra`, `p216` and `p016` build the usual ones; for padded rows
  (a screen's BGRx) build the `Pixels::Rgba` with its `stride` and pass it to
  `VideoFrame::new(w, h, pixels)`.
- **Alpha.** The wire carries *straight* alpha with full range 0–255, verified against NDI
  6.3 (spec §3.10.2). Pass your premultiplied RGBA with `AlphaMode::Premultiplied`; the
  library un-premultiplies. Opaque outputs (`alpha: false`) send SHQ2 and ignore alpha.
- **Colour.** Limited-range BT.709, the matrix NDI 6.3 uses at every resolution (§3.10.3).
  Input is treated as sRGB-encoded R′G′B′. For ready planes (`send_planes`) whose colours
  change, `out.set_color(&color)` changes matrix, transfer and primaries from the next
  picture; nothing is converted and the range stays. `out.set_bits(10)` does the same for
  the source's bits a sample. `out.color_info()` returns what is described now.
- **Audio.** Attach planar float samples for that frame's duration with
  `f.audio = Some(AudioBlock::new(sample_rate, channels))`. It goes out at once and on its
  own, with that frame's times: it doesn't wait for the picture to be converted or encoded,
  and is sent also when the picture is replaced or dropped. Or send audio on its own from
  your audio callback, in blocks of any length:
  `out.send_audio(block, AudioOptions::default())`. By default the timecode continues
  sample-accurately from the previous block and the timestamp is the time of the call;
  set `AudioOptions { timecode: Some(t), timestamp: Some(ts), .. }` to give your own. The
  block is taken, not copied. A tap (`out.tap`) gets sound and pictures in calls of their
  own too, never both in one `TappedFrame`.
- **Sound made by a timer, and handed to the desk (`Console::feed`).** The desk counts a
  feed's samples on from block to block and plays them as late as its blocks were found to
  come. A block handed over later than that is not there when its time comes: the part of it
  whose time has passed is covered and counted as missing (`missing_samples`; so a count
  that is no whole number of blocks), and the feed's delay then rises by what was learned.
  Late and missing are the same thing there. So keep every thread on the way steady: make
  each a sound thread (`idn_common::rt::sound_thread(Ask::MayWait)`, once, on the thread,
  before its work), and time a thread that makes a block every 10 ms from its start
  (`start + n × 10 ms`), not by sleeping 10 ms after each block, which falls behind by all
  it ever overslept. What was learned falls again while your blocks come evenly, so after a quiet
  hour a feed has only a few ms of room. If you know how long your threads may be held up, say it
  with `Console::feed_room(name, room)`: `FeedRoom::AtLeast(20)` never leaves less than 20 ms (more
  is still learned, as far as the desk's `net_wait` lets it), `FeedRoom::Fixed(20)` is exactly that
  with nothing learned, and `FeedRoom::Desk` (the default) waits as `net_wait` says. 0 to 1000 ms;
  it is that much delay. Say it before the first block or while the feed plays (it counts from the
  next block on, with one short cross-fade), and again after a `feed_stop`, which forgets it.
  On top the desk waits 5 % of the delay the feed's way to it needs (not of what your program says it
  added), at least 0.3 ms (`net_safety_pct`; with `FeedRoom::Fixed` the 0.3 ms alone), for a single
  block that is later than all before it.
- **Shared sound buffers.** A block's channels are `Samples`: one channel of samples that
  several owners share and nobody changes (it reads as `&[f32]`; cloning it copies a
  pointer, not the sound). `AudioBlock::new(rate, Vec<Vec<f32>>)` wraps your buffers;
  `AudioBlock::shared(rate, Vec<Samples>)` takes channels that are shared already, so one
  block can go to several outputs with no copy (`block.clone()`). What a tap gets
  (`TappedFrame::audio`) is those same buffers, read-only; `Samples::into_vec` gives an
  own `Vec` (a copy only if somebody else still holds the buffer). To allocate nothing
  per block, take your buffers from a `SamplePool`: `pool.take(len)` or
  `pool.take_silent(len)`, fill, `pool.share(buf)`; the buffer goes back to the pool by
  itself when its last holder lets go. The pool never waits: when it is empty it makes a
  new buffer. The pool is optional.
- **Received sound** comes in buffers of the input's own pool: a block (`AudioIn`) gives
  them back when you drop it, so none is made per block. Read and change `a.channels` in
  place as before. To keep the channels, take them out with `a.take_channels()` (they
  can't be moved out by name); to send them on without a copy,
  `AudioBlock::shared(rate, a.share_channels())`.
- **Lip sync.** Attached audio's first sample gets its frame's timecode, so attach the
  samples that start with that picture. Audio queued for one frame but attached to the
  next comes out about a frame late (33 ms at 30 fps). By default, video and
  `send_audio` both use the output's clock (`out.timecode_now()`): 100 ns since 1970,
  starting at site time when the machine's site clock is usable as the output starts, and
  running on without jumps, so outputs on any machine of the site stamp a moment alike
  (one started without the site clock is as far off as the system's clock was then). To
  use your own media timeline, set `frame.timecode = Some(t)` on video and
  `AudioOptions::timecode` to `Some(t)` for `send_audio`, both on the same timeline.
  Timestamps that aren't this site's time (a stream from elsewhere) need `own_clock: true`,
  on the picture (`VideoFrame`, `PlanarFrame`) and on its sound (`AudioOptions`): they then
  go out without the site clock's mark, and receivers don't take them for their own time.
- **Format changes.** The frame size can change from one frame to the next.
  `out.set_alpha(true)` and `out.set_frame_rate((60, 1))` take effect from the next
  frame. Connected receivers stay connected and just get the new format.
  `out.set_interlaced(true)` (off at first) says that the pictures of `send_planes` are
  whole frames of two woven fields, the first on the even lines, at the output's frame
  rate. Receivers on the network get the two fields one after the other. 4:2:0 pictures and
  those of `send` go as progressive.
- **Metadata.** `out.send_metadata(xml)` sends one XML element to the connected
  receivers. `out.recv_metadata()` returns what receivers sent you (tally is handled for
  you).
- **Bandwidth.** `cfg.quality` (default 92) sets picture quality. `cfg.target_mbps =
  Some(x)` caps each receiver's stream by lowering quality (never below 50) while over
  budget.
- **Adaptive quality (`adapt/1`, off by default).** With `cfg.adapt = true`, quality
  follows each IDN receiver: down 4 steps when it has trouble (skipped, lost or late
  frames), up 1 step after 3 clean seconds, never below `cfg.quality_floor` (default 50).
  Pictures are encoded at a few qualities only, 4 apart from `cfg.quality` down
  (`IDN_QUALITY_STEP`), each receiver at the next one below what it may have: receivers at
  about the same quality share one encode.
  Pictures lost on the way count above `cfg.loss_pct` of a second's (default 0.5 %, the
  site option `adapt.loss_pct`), and never one alone; file transfers with that device slow
  down by the same rule, for sound too. Below the floor frames are skipped instead. NDI
  receivers keep the fixed quality. `loss_pct` is about pictures lost for good, which
  only UDP and multicast have: the IDN link, QUIC and TCP send lost packets again, so on a
  bad network the sender falls behind and skips pictures there, and every skipped picture
  lowers the quality whatever `loss_pct` is. Between members of a site pictures ride such
  a reliable connection, so the step for lost pictures acts only on plain UDP paths there
  are besides. The figure is the share of the *pictures* of a second that were lost, not of
  the packets: one lost packet in a group of 16 is made up, two lose the whole picture, and
  a large picture has many groups, so a few percent of lost packets can be more than half
  of large pictures.
  `idn send --adapt --floor 60`.
- **Changed regions (`regions/1`, off by default).** With `cfg.regions = true`, IDN
  receivers that also have it on get only the parts of each picture that changed: a
  lyrics slide or lower third costs about 1–2 KB per frame instead of tens, with a
  whole picture every 2 s. Receivers still get every picture whole; NDI receivers are
  unaffected. `idn send --regions`.
- **Names.** The full name `HOST (name)` must fit in 63 bytes (one DNS label;
  `api::MAX_FULL_NAME`). `Output::new` refuses a longer one, an empty one, or one with
  control characters, with an error saying how long the name may be on this host.
  `discovery::full_name(host, name)` makes a full name (the host in capitals) and
  `discovery::split_full_name` takes it apart: the host ends at the first `" ("`, so a name
  may have brackets (`PC (Camera 1 (wide))` is `PC` and `Camera 1 (wide)`). Don't split
  names by hand. A program's extra sources are `HOST (<program> <what>)`
  (`discovery::extra_source_name`): `HOST (Switcher Preview)`, `HOST (Mixer IEM)`.
- **Discovery.** Outputs are announced on mDNS, on every network the machine is on, each
  with its own address (a server on the church LAN and a video network is found on
  both). With `PublisherConfig { discovery_server:
  Some("host:5959".into()), .. }` they register with a Discovery Server instead, and mDNS
  is then off by default: finders configured with a server also browse mDNS and would
  list everything twice (§8.3.7). With `secure: Some(node.secure_config())` and no server of
  your own, the IDN Node's Discovery Server is used and followed while the program runs: when
  the Site Manager's address changes, or the machine joins, leaves or switches site, running
  outputs sign up at the new one, or are announced on mDNS while there is none. Inputs and
  browsers look there too. Nothing that plays is interrupted, and the program needn't start
  again. A server you set yourself is never replaced, so don't copy the Node's into your
  settings. `node.enrollment().list_address()` says it, `wait_list_address` waits for a change.
- **A source the site doesn't know.** An input with a Discovery Server (its own or the
  Node's) asks that first. Only when it answers that it has no such name does the input look
  for it on the local network (mDNS), for up to 2 s: a camera that announces itself there
  only is found. On by default, in every program:
  - The site's answer counts. A name its list has, or had since the program started, is never
    taken from the network, whoever answers there and however fast. While the server doesn't
    answer, nobody knows whether the name is the site's, so the network isn't asked either,
    but for a source this input had found there before.
  - Such a source is a stranger to the site. It is offered no site certificate, passphrase or
    linked computer's key, and no IDN link: with `secure` set it comes unencrypted. What `secure`
    refuses, it still refuses: everything unencrypted with "require encryption", a name that
    was encrypted before, and, on a machine in a site, an IDN source that isn't the site's. So
    in a site it is for cameras and other NDI devices.
  - `InputStats::found_by` (or `input.found_by()`) says `FoundBy::Site` or
    `FoundBy::LocalNetwork`, and an `InputEvent::Log` line says it once.
  - When the site gets the name later, the next look-up takes the site's source. A connection
    that runs is left alone until then.
  - Off: `InputConfig { mdns_fallback: false.into(), .. }` (also `SwitcherConfig`,
    `ConsoleConfig`, `RouterConfig`), or `IDN_MDNS_FALLBACK=off` for every program that doesn't
    say. `mdns_fallback` is an `input::MdnsFallback`: keep a clone and `set(false)` counts for
    the running inputs made with it, from their next look-up.
  - A source list shows them too with `BrowserConfig { mdns_fallback: Some(fallback), .. }`:
    `Browser::sources_found()` gives each source with its `FoundBy`, a name the site has only as
    the site's. `sources()`, `recv()` and the look-up by name stay the server's only.
- **Multicast (off by default).** `cfg.multicast = Some(McConfig::default())` sends one
  multicast stream for all receivers that ask (needs IGMP snooping on the switches; poor
  on Wi-Fi). `McConfig.mode`: `Plain` (default, as NDI), `Encrypted` (IDN displays on a
  link get the stream sealed and signed, `mcast/1`; every other receiver gets unicast,
  so nothing is clear on the network) or `PerReceiver` (IDN displays keep their own
  encrypted connections; NDI receivers get plain multicast). `signatures` (default on)
  stops one display from forging frames for the others; `key_interval` (default 30 min)
  sets how often the key changes, besides whenever a display leaves.
  `out.stats().mc_receivers` and `mc_key_changes` show it working. On the input side,
  `Transport::Multicast` with the link takes it; `stats().mc_rejected` above zero means
  someone is injecting packets. `idn send --multicast --mc-encrypted`.
  The stream goes out on one network, also from a machine on several:
  `McConfig.interface` (this machine's address there), else the machine's
  `IDN_MULTICAST_INTERFACE`, else the publisher's own interface if it was given one, else as
  the system chooses (`idn send --mc-interface ADDRESS`). An input that gets nothing within
  5 s of joining, as one on another network, reconnects without multicast, and asks for
  unicast for the next minute; when nothing comes by unicast for 5 s either, from an IDN source
  that says what it sends (`stats/1`), the input goes back to multicast.
  The quality of a receiver on the multicast stream is reported twice: `q` is its own
  (rate control and `adapt/1`, as for any receiver; the stream doesn't follow it) and
  `group_q` the quality the stream's pictures are encoded at, which is what it gets.
  On the input side both are in `stats().sender_report` (`q`, `group_q`, which is `None`
  off the stream; the `x_idn_sender_stats` attributes of the same names), with `group_a_tx`,
  the messages of sound the stream sent while this input was on it; on the output
  side the low-level `sender::Sender::status()` has `per_receiver` (its own) and
  `per_receiver_group_q` (the stream's, `None` for a receiver not on it).
- **Two networks at once (`roads/1`, off by default).** With `cfg.networks =
  Some(Networks::both())` (`idn_open_protocol::roads`) an IDN input that shares two networks
  with this machine (two switches, or two VLANs on two cards) gets every picture and block of
  sound over both, each an encrypted IDN link of its own, and uses whichever copy is there
  first: a cable pulled or a switch that dies is neither heard nor seen. It costs twice the
  bytes. `Networks::parse("both:eth0,eth1")` names the interfaces (by name or IPv4 address);
  without names it is every network card. `NetworksMode::Auto` does it only where both
  machines have two wired cards in the same two subnets, and says nothing where they haven't.
  `None` goes by the machine's `IDN_NETWORKS` (`one`, `both`, `auto`, with `:interface,interface`
  after it), else one network. The input connects from its card in the other subnet, or by the
  system's routes; the port is the output's own, UDP, on both addresses. Nothing is sent twice
  to an input on this machine, on multicast, over TCP, or that takes one picture in N. Such a
  receiver counts once in `out.receivers()`; the totals sent count both copies.
  `idn send --networks both`.
- **Receivers.** `out.receivers()` tells you how many are connected (useful for a "live"
  indicator).

## 3. Inputs

```rust
let mut cfg = InputConfig::new("CAMHOST (PTZ 1)");   // or "10.0.0.20:5961"
cfg.receiver_name = "Presentation server".into();
cfg.rgba = Some(AlphaMode::Premultiplied);            // optional RGBA for the renderer
let input = Input::open(cfg)?;
loop {
    match input.recv(Duration::from_millis(100)) {
        Some(InputEvent::Video(v)) => upload(&v),          // decoded SpeedHQ
        Some(InputEvent::Compressed(c)) => decode(&c),     // H.264 / HEVC for your decoder
        Some(InputEvent::State(s)) => ui_state(s),         // Connecting / Connected / Lost / Routed
        Some(InputEvent::Audio(a)) => audio(&a),
        _ => {}
    }
}
```

- **Two kinds of video.**
  - `Video`: SpeedHQ, decoded by the library. `v.picture.planes` holds Y, Cb, Cr (and A
    for alpha sources) in the source's sampling: 4:2:2 for SHQ2/SHQ7, 4:2:0 for SHQ0.
    `v.rgba` holds RGBA8 if you set `cfg.rgba`; hand the buffer back with
    `input.recycle_rgba(buf)` when you are done with it (a new 4K buffer costs about
    4 ms of page faults). Using the planes and converting on the GPU is cheaper.
  - `Compressed`: NDI|HX cameras (H.264 or HEVC). The library contains **no H.264/HEVC
    codec**. Feed `c.extra` (parameter sets, present on keyframes) and then `c.data` (one
    access unit, Annex B) to your decoder (FFmpeg with VA-API). Delivery starts at a
    keyframe. After a loss, non-keyframes are dropped until the next keyframe, and the
    camera is asked for one (§7.1.4).
- **Sound on a thread of its own.** `recv` gives everything in one queue, so a program that works
  long on a picture holds up the sound behind it. Take the sound with `input.recv_sound(timeout)` on
  one thread and the rest with `input.recv_but_sound(timeout)` on another (the `Input` in an `Arc`).
  The input itself takes sound that has come before pictures that wait, so a block of sound can be
  given before a picture that arrived earlier: go by the timestamps. `input.wake()` makes both
  threads return.
- **Timing.** Frames are delivered on arrival, as NDI 6.3 receivers do. Each carries
  `header.timestamp` (the sender's wall clock; it can jump, so don't schedule by it) and
  `received` (a local `Instant`). A renderer that composites the *latest* frame of each
  input at its own output rate needs no further synchronisation: camera clock drift
  becomes an occasional repeated or skipped camera frame.
- **Reconnects** are automatic. Every 2 s (every second for the first 30 s) the library
  resolves the name again and reconnects, and `State` events let the UI show "reconnecting".
  This covers camera reboots, which were verified against real senders. A source given by name
  is also listened for meanwhile, and connected to at once when it is announced again.
- **A source that dies without a goodbye** (killed, crashed, its machine off). Over TCP the
  system says so at once. On an IDN link, one that has heard nothing for 0.5 s
  (`IDN_SOURCE_ASK_MS`, 100 to 2,000) sends the source something to acknowledge; a source that
  lives does so within a round trip, however seldom it sends pictures. If nothing is heard
  0.3 s later (three of the link's round trips where that is more), its port is asked over TCP
  and its announcements are looked at. The session ends, and the reconnect starts, as soon as the
  port refuses, another run of the program answers there, or another run is newly announced. The
  port counts only if it has answered TCP for this source before: an input asks it once, a second
  into a link session (a short connection, not counted as a receiver), so a firewall that passes
  the link's UDP and refuses TCP cuts nothing. An announcement counts only if it came during the
  silence, while the port does not answer for the source: another sender of the same name, or
  an old announcement, does not take the input over in a short stall. With none of these (a cable
  out) it ends after 3 s without a single datagram (`IDN_SOURCE_GONE_MS`, 1,000 to 6,000;
  6,000 leaves it to the link's own idle timeout). Raise that one on a network that is often
  away for longer and where you would rather wait than reconnect.
- **A Discovery Server that doesn't answer** (the Site Manager stopped or updated) ends no
  connection. An input opened or reconnecting by name meanwhile tries the address where this
  process last reached that source (512 sources remembered, in memory only). The source there
  must announce the same name within 5 s, or the input leaves it; with encryption it must
  also prove its site or passphrase, as on every connection; without, the name is all that is
  checked, as with an address from the server. Once the server answers, each new look goes by
  what it says; a session already running stays. `input.list_answers()` says whether it does.
- **Back-pressure.** If you stop reading, pictures and compressed frames beyond
  `cfg.queue` (default 8) and sound beyond `cfg.sound_queue` (by the time it plays,
  default 500 ms) are dropped (oldest first) and counted in `stats().dropped`
  (`video_dropped` of them pictures). Decoded pictures are limited by time too: when another
  comes, those that have waited `cfg.queue_wait` (default 250 ms; zero: no such limit) are
  dropped, oldest first, so a program that was held up goes on with current ones; the newest
  always stays (compressed frames, which later ones need, and everything with `keep_media` go by
  `cfg.queue` alone). State events are never dropped. If the machine is too busy to decode every picture, a picture is skipped
  whenever a newer one has already arrived (`stats().late`), so inputs stay current
  instead of falling behind. Set `skip_late: false` to decode every frame, for example
  when recording. A source on this machine keeps its last few pictures in shared memory: one
  written over before the input had copied it is counted in `stats().ring.gone` (and in
  `dropped`), and the input then goes on with the newest, whatever `skip_late` says; how long a
  copy takes is in `stats().ring` too. Unread metadata, error and log events are kept up to 256 (4 MB),
  counted in `stats().events_dropped` beyond that.
- **How old a picture is.** `VideoIn::age()` is the time since its source stamped it, every
  delay on the way included; known while the source and this machine go by the same site clock.
  `VideoIn::received` is when it arrived (the wait for the decoder counts from there),
  `VideoIn::ready` when it was handed over to you. `stats().pictures` has the same as figures over
  about the last second, the mean and the worst: `arrived` (the source's part and the network's),
  `ready` (from there until handed over), `taken` (as you took them), and `waiting` and `oldest`,
  the pictures waiting for you now. An output's `stats().waited` says how many pictures wait for
  its receivers, how old the oldest is and how many were skipped. In an output's queue for
  each receiver, and between an output and an input of the same process, an uncompressed picture
  that has waited `IDN_PICTURE_WAIT_MS` (default 100) goes when a newer one comes. Sound waits
  in no queue of pictures: a receiver that takes nothing loses pictures first, and sound only
  once it has waited `IDN_SOUND_WAIT_MS` (default 500). Blocks a receiver didn't get are counted
  for each (the last figure of `per_receiver` in the low-level `sender::Sender::status()`).
  One thread sends an output's sound, and further ones take some of the receivers while that has
  too much to do (`IDN_SOUND_THREADS` at most). Whether they keep up is in the output's `stats()`
  (and in that status): `sound_threads`, how many send it now; `sound_dropped`, the blocks that
  receivers didn't get, counted for each receiver, those that have left included;
  `sound_late_turns`, how often handing one block to every receiver took longer than the block
  plays, and `sound_worst_turn`, the longest it took. All but the first count since the output was
  made. The log says when blocks begin to be left out because the machine can't send them in time,
  and when that is over.
- **4K.** Inputs decode two SpeedHQ pictures at once by default (`parallel_decode`:
  `None` follows the machine's setting, else on; also `input.set_parallel_decode`),
  handed over in order, so 4K at 50/60 fps keeps up.
  If the picture is shown smaller, say so with `cfg.max_size` / `input.set_max_size`:
  IDN sources then send it smaller, and sources that can't scale (NDI cameras) are
  decoded at half size when that still fills it (a 4K camera on a 1080p screen: about
  two thirds of the decoding time, the RGBA conversion a quarter). With a decoder (`cfg.codec`, `CodecUse::Allow`), 4K from an
  IDN output with a GPU encoder arrives as H.264/HEVC instead (section 3a).
- **Picture size limit.** Pictures larger than `cfg.max_picture` (default 4096 × 4096,
  at most DCI 4K in pixels) are rejected unread and counted in `stats().video_errors`:
  the size is the sender's claim, and a few bytes can claim a huge one. An output sends
  pictures up to 8192 × 8192 all the same, and logs once when its pictures are larger than
  inputs take by default: raise `max_picture` in each receiver of them.
- **An input that can't open** (its local ports or threads can't be had) is worth another try:
  `input::open_kept` tries until it opens, `input::Reopen` paces a loop of your own (1 s,
  doubling to `IDN_INPUT_OPEN_RETRY_S`, 30 s by default).
- **Interlaced** sources deliver whole frames: the input weaves the two fields (even
  lines the first, odd lines the second) and hands the frame over with the first field's
  times, colours and metadata, `header.interlaced()` true (`header.field_id` 3) for a
  program that de-interlaces. A field whose other one was lost is left out
  (`stats().fields_unpaired`). `InputConfig { raw_fields: true, .. }` gives the fields one
  by one instead (`header.field_id` 1 and 2, each half the frame's height; only the first
  carries the colours), for a program that passes them on; `input::weave_fields` combines two (it returns `None` for two that
  don't belong together).
- **Control.** `input.set_tally(program, preview)`, `input.set_low_bandwidth(true)` (the
  640-wide proxy stream), `input.send_metadata(xml)`.
- **Smaller pictures (`adapt/1`).** `InputConfig { max_size: Some((960, 540)), .. }`
  asks an IDN sender for a picture fitting inside that size (aspect kept, never scaled
  up); `input.set_max_size(Some((w, h)))` changes it live, `None` returns to full size.
  A confidence monitor or a phone saves the bandwidth and the decode. Receivers asking
  for the same size share one encode; on the output's own machine they share one scaled
  picture in shared memory and nothing is encoded ("On one machine" below).
  `idn recv --max-size 960x540`.
- **Changed regions (`regions/1`).** `InputConfig { regions: true, .. }` takes only the
  changed parts from an IDN output that has the option on; the input pastes them into the
  previous picture and hands over whole pictures as usual. `stats().region_refreshes`
  counts the times it had to ask for a whole picture (after a lost one).
  `idn recv --regions`.
- **Two networks at once (`roads/1`).** An output that sends over two networks (section 2) is
  taken over both without a setting here (`InputConfig { two_networks: false, .. }` stays on
  one). `InputEvent::Networks { up, text }` says when it runs on two, and when only on one
  ("running on one network: …"): show that, since the next fault would be heard. The session
  goes on meanwhile: no `State` event comes, and the network that went is tried again every
  2 s and joins without a step. `stats().roads` has each network's figures, for pictures and
  sound: `first` (came first there), `duplicates` (second copies, dropped), `lost` (never came
  there), `too_late`, and `behind_ms`, how far it is behind the other. Second copies count
  nowhere else: not as late, not in the order, not in the delay learned. If the network that
  is left is slower than the other by more than the sound's margin, the sound has one short
  late moment as it takes over.

## 3a. Compressed video (`codec/1`, H.264/HEVC/AV1)

For remote rooms and Wi-Fi: an output encodes with the GPU and sends a few Mbit/s
instead of SpeedHQ's tens, to IDN inputs that want it, and by default 4K pictures to
IDN inputs that can decode them (`CodecPolicy::Auto`); SpeedHQ on the CPU is the
fallback, and NDI receivers always get it. The codecs come from the separate
`idn-ffmpeg` crate (the system's FFmpeg; VA-API on AMD/Intel under Linux, NVENC on
NVIDIA, AMF and Quick Sync under Windows; hardware encoding only):

```rust
let ff = Arc::new(idn_ffmpeg::Ffmpeg::probe());          // once per process
let mut out = OutputConfig::new("Remote room");
out.codec = Some(CodecOutput::new(ff.clone()));          // offers what the GPU encodes
let mut input = InputConfig::new("HOST (Remote room)");
input.codec = Some(CodecInput::new(ff, CodecUse::Prefer));
```

- **Who gets it.** An input with `CodecUse::Prefer` gets compressed video. One with
  `CodecUse::Allow` gets it for pictures larger than 1080p (the default
  `CodecPolicy::Auto`: 4K goes through the GPU, SpeedHQ on the CPU is the fallback), or
  always when the output sets `CodecPolicy::Force`, or never with `CodecPolicy::Offer`.
  The choice follows the size each input gets: one that asks for 1080p of a 4K output
  gets SpeedHQ. Inputs without a `codec` (or `CodecUse::Never`) always get SpeedHQ.
  `CodecInput::prefer` orders the codecs. Empty (the default), the input asks in its
  decoder's order (`DecoderFactory::codecs`), so the best codec both ends can do is
  sent: AV1, then HEVC, then H.264 (AV1 last where only a GPU could decode it). For a
  "CPU only" setting, leave `codec` at `None`. The site option `codec.policy` takes
  `offer`, `auto` or `force`.
- **Which encoder.** Where several GPU encoders do a codec, the next one is opened when
  the first doesn't open, and they are measured against each other: 30 s after an encoder
  was opened, in the background, each gets 60 test pictures at the output's size, once for
  a machine, its driver and that size, remembered in `gpu-encoders.txt` in the state
  folder. From the next encoder opened on, the first in the usual order that makes one and
  a half times the frame rate is taken. The pictures' quality isn't compared.
  `Ffmpeg::set_encoder_trial(EncoderTrial { .. })` changes the numbers, `None` or
  `IDN_ENCODER_TRIAL=0` turns it off; `IDN_GPU_ENCODER` names the encoder, and then
  nothing is measured. A program built without the `gpu` feature doesn't measure.
- **Bit rate.** `CodecOutput::mbps_1080p` (default 8), scaled by picture area.
- **Pictures** arrive as usual (`InputEvent::Video`), as 4:2:0 planes; `header.fourcc`
  says `H264`, `HEVC` or `AV01`. With a decoder, NDI|HX sources are decoded too.
- **Costs.** About 7–8 ms of GPU time per 1080p frame per distinct size (receivers at
  the same size share one encoder); about 5 ms more latency than SpeedHQ.
- **Decoding** goes to the GPU's decoder first by default, then measures software on
  every core against it on the stream's own pictures and keeps the GPU unless it falls
  behind or costs clearly more CPU (a tenth); chosen again when the picture size changes,
  when the GPU falls behind and every 10 minutes (a move waits for a keyframe). Video the
  GPU can't decode (H.264 in 10 bits, 4:4:4) is decoded in software from its first
  picture, or, where the GPU's decoder gives errors, after three keyframes in a row
  failed, until the source connects again; the log says `the GPU can't decode this video`
  once. Pictures in 4:2:2, 4:4:4 or more than 8 bits come out as 8-bit 4:2:0 (from the GPU, 4:2:2
  stays). A decoder you use yourself keeps the depth after `VideoDecoder::keep_depth(true)`, which
  returns whether it can: a picture above 8 bits is then in `Decoded::precise`, 4:2:0 or 4:2:2
  in 16 bits a sample, with `planes` giving sizes only, or, opened with `open_gpu`, a `GpuPicture`
  whose `desc.depth` is `Sixteen`; 8-bit video is the same either way. An input asks for it with
  `InputConfig.precise` or `precise_hdr` (section 5). Video
  software can't decode either is one `InputEvent::Error` (`this video can't be decoded
  here`), then only counted in `video_errors`. Your own `DecoderFactory` gives the
  software decoder in `open_software` (by default `open`); a decoder that leaves the GPU
  by itself says so in `VideoDecoder::gpu_refused`. Build a `codec::Decoded`, and a
  `codec::EncoderConfig`, with `..Default::default()`: `EncoderConfig::{color, depth}` say what the
  encoder will be given, and one that can't take 16 bits fails to open for them.
  `DecoderFactory::decodes_ten_bits(codec)` says that yours decodes 10-bit video: when it does for
  each of HEVC and AV1 the input asks for, IDN sources are told (`x_idn_codec_bits="10"`).
  `EncoderFactory::encodes_ten_bits(codec)` is the same for your encoder, and
  `cpu_encodes_ten_bits` for its `open_cpu`. All are `false` unless you write them. A source above
  8 bits then goes to such receivers as 10-bit HEVC or AV1 in its own colours, from an encoder of
  its own beside the 8-bit one for the others; NDI receivers, and H.264, stay at 8 bits. The
  colours are written into the video as you say them (nothing is converted), the depth
  apart from them: 10 bits may be BT.709. `Ffmpeg::ten_bit_encoders` lists the encoders
  that take 10 bits here (HEVC and AV1; on the CPU SVT-AV1). A decoder whose
  pictures become ready without new data calls the `wake` it is given in
  `VideoDecoder::wake_by` for each and returns `true`: the
  picture is taken at once; else the input looks every 5 ms. A site link and the file player follow the
  same rule (each end of a link tells the other which codecs it decodes and whether in 10 bits, and
  gets the best of those the other encodes: `LinkSettings::{codec, bits}`,
  `idn link --codec auto|h264|hevc|av1 --bits auto|8|10`): what the link can't decode is in `LinkStatus::refused`, its errors in
  `LinkStatus::video_errors` (`messages_dropped` beside it: tally and metadata for a source that
  were let go, more than 256 or 1 MB waiting for it); a file's are in `PlayerStatus::video_errors`. On an AMD APU reading 4K pictures
  back from the GPU can cost more than decoding them on the CPU (184 pictures/s and 5 ms
  in software, 90 and ~40 ms through the GPU): the measuring finds that. Outputs above
  1080p encode four slices so that software decoders split each picture.
  `IDN_DECODER=gpu|software` overrides. The GPU decoder is VA-API (AMD, Intel on Linux),
  NVDEC (NVIDIA, Linux and Windows) or D3D11VA (any GPU on Windows), whichever the
  machine has.
- **Machine setup.** The service user must be in the `render` group to reach the GPU.
  `idn-codec probe` lists what the machine encodes and decodes; `idn-codec send` and
  `idn-codec recv ADDR` test a link end to end. For distribution, use an FFmpeg built
  without GPL parts (Ubuntu's includes x264/x265; the adapter never uses them).
- Outputs with alpha send SpeedHQ to everyone (compressed video has no key channel).

## 3b. Streaming, recording and files (gateways)

Also in `idn-ffmpeg` (the GPU encodes; hardware only):

```rust
use idn_ffmpeg::gateway::{Container, Destination, Gateway, StreamSettings};
let gw = Arc::new(Gateway::new(ff.clone()));
gw.add(Destination::Rtmp("rtmp://a.rtmp.youtube.com/live2/KEY".into()))?;
gw.add(Destination::Rtmp("rtmps://live-api-s.facebook.com:443/rtmp/KEY".into()))?; // same encode
gw.add(Destination::File("/srv/recordings/2026-10-25.mp4".into(), Container::Mp4))?; // or "… (2).mp4"
let tap = gw.attach(&program_output);    // everything the output sends; drop to stop
for s in gw.status() { /* target (key hidden), Live / Retrying(why) / …, bytes */ }
```

- **More than 8 bits.** `StreamSettings::bits` (`Bits::Auto`; site option `gateway.bits`): pictures
  above 8 bits, HDR or not, are recorded and streamed as 10-bit video in their own colours: in the
  codec set where that is HEVC or AV1 and an encoder here makes it, else in HEVC, else in 8 bits
  (HDR brought to SDR), said once in the log. H.264 over RTMP stays at 8 bits: most platforms take
  nothing else there. `Bits::Eight` keeps everything at 8; `Bits::Ten` makes 10-bit video of 8-bit
  pictures too. The encoder is opened again when the pictures' colours change. Pictures of 16 bits on
  your GPU (`Output::send_planes_gpu_precise`) are drawn into a 10-bit encoder there on Linux, where
  the encoder and the driver can; the log says once why an encoder's pictures come from memory
  instead.
- **Sharing.** Destinations with the same `StreamSettings` share one encode (one GPU
  cost however many platforms), a recording the stream's unless it has its own ("A
  recording's own encoder" below); `add_with(dest, settings, true)` gives one its own. What only says how a file is written (`file_buffer_mb`,
  `file_finish`) doesn't matter, nor does `audio_tracks` to a stream, which sends the first
  track. Apart all the same: a stream and a recording while the sound isn't at 48 kHz, and
  H.264 over RTMP beside anything else of an HDR output (or before `attach`). One that joins
  an encode starts on a keyframe asked for at once; one that leaves changes nothing for the
  others. `gw.encoders()` lists the encodes with who shares each, `status()`'s `encode` is
  its id. (In the switcher's state: `encoders` and `streams[].encode`.)
  Defaults: H.264 at 6 Mbit/s, the output's size, keyframes every 2 s, AAC 160 kbit/s.
- **A recording's own encoder:** with `StreamSettings::own_recording` (off by default; site option
  `gateway.recording_own_encoder`) a file destination has an encoder of its own, with settings made
  for a file, not for live viewers: a rate that follows the picture (up to twice `video_mbps`), better
  modes, a look ahead on NVENC and x264, key frames `recording_keyframe` apart (4 s; site option
  `gateway.recording_keyframe_s`). An encoder that doesn't take such settings gets the live ones (the log
  says so). `remove` still finishes the file with every picture: the encoder gives out those it holds.
- **A stream that follows its upload:** `add_opts(dest, settings, AddOptions {
  adaptive_floor_mbps: Some(1.5), via: Some(local_ip), .. })` gives it its own encoder
  whose rate goes down while the connection can't keep up and back up after a good
  minute, sent from `local_ip` (RTMP). `status()` has `video_kbps`, `sent_kbps`,
  `lag_ms`. A stream more than 3 s behind skips ahead to the next keyframe.
  `sound_move_us` is what the sound is still to be moved by to meet its time stamps after
  they stepped, at 1 ms a second. `sound_left_out` counts blocks of sound left out because their
  sample number was far from the sound before them, `sound_moved` the times such numbers stayed
  (`StreamSettings::sound_step`, 250 ms) and were followed. Numbers count while their clock is
  the one this machine stamps pictures by; when a site's clock gets another leader the two have
  different names for a moment, and the numbers are used on for up to
  `StreamSettings::sound_carry` (30 s; 0: not at all) while they go on.
  `gw.record(id, path, Container::Mp4)` records a stream exactly as its encoder makes it
  (every packet, also what the stream skipped; no second encode).
- **Reconnects** are automatic per destination (after 1, 2, 3, then every 5 s);
  `gw.remove(id)` finishes a recording
  properly (complete file). MP4 recordings are fragmented: a crash loses only the last
  couple of seconds.
- **A recording never writes over a file.** With the name taken (the same program started a second
  time that day) it goes to the next free one, `2026-10-25 (2).mp4`, `(3)`…: the name is taken with
  the first picture, and `DestinationStatus::target` says the path really written from then on; its
  later parts are named after it. To know the name before: `gateway::take_file(path)` makes the file
  and gives its path, for `Destination::MadeFile(path, container)` (and
  `gw.record_to(id, Destination::MadeFile(…))`), which writes into that very file.
- **When a file starts.** A recording's `creation_time` and timecode, and
  `DestinationStatus::start`, are its first picture's `TappedFrame::timestamp`. Give the gateways
  whose recordings belong together one `StartClock` (`Gateway::with_start_clock(ff, clock)`):
  their timecodes then differ by exactly the frames between them. `StartClock::set_base` takes
  local time (`TimecodeBase::TimeOfDay`, the default) or UTC. The file is opened with its first
  picture, so one that can't be is `State::Failed` then, not an error of `add`.
- **When something fails.** A destination whose video encoder is lost is
  `State::Retrying("no encoder")`, live ones too, until pictures come again (the log has
  the reason). A recording waits for a slow disk with up to
  `StreamSettings::file_buffer_mb` in memory (default 256 MB; site option
  `gateway.file_buffer_mb`). Past it the file ends, counted at once in
  `DestinationStatus::disk_cuts`, and the recording goes on in a new one (`name-2.mp4`) once
  the disk caught up. A file whose end can't be written is
  `State::Failed`, not `Done`: it comes back in `status()` after `remove` or `close`, until
  removed again. Finishing may take `StreamSettings::file_finish` (default 60 s; site option
  `gateway.file_finish_s`), and `gw.finishing()` counts the files not finished yet. Keep the
  gateway until it is 0, then read `status()`.
- **Record an input:** call `gw.send(&frame)` with its pictures (as `TappedFrame`).

Files as sources:

```rust
use idn_ffmpeg::player::{FilePlayer, PlayerConfig};
let player = FilePlayer::open(&publisher, OutputConfig::new("Welcome video"),
                              "/srv/media/welcome.mp4", ff.clone(), PlayerConfig::default())?;
player.pause(); player.seek(Duration::from_secs(30)); player.resume();
```

- Any file FFmpeg reads plays to every receiver (decoded, SpeedHQ). H.264/HEVC files
  without B-frames and with keyframes ≤ 2.5 s apart also go straight to `codec/1` inputs
  without re-encoding (`player.status().pass_through` says why not otherwise). To make
  files that pass through: H.264, no B-frames, 2 s keyframes (e.g. what the gateway
  records).
- A file of 10 bits or more (HEVC Main 10, ProRes) goes out in 10 bits, 12-bit ones as 10:
  a receiver with `InputConfig.precise` gets them (section 5), the others their 8-bit
  rounding. `PlayerConfig::ten_bit = false` (a list: `ListConfig::ten_bit`), or
  `IDN_PLAYER_10BIT=0` for the whole program, sends 8 bits as an 8-bit file does: less CPU,
  memory and network. Files with alpha and RGB files go out in 8 bits.
- With your wgpu device given (`gpu` feature, Linux), `FilePlayer::use_gpu` keeps the pictures the
  GPU decodes there while only this process's inputs and taps on that GPU take them: those that go
  out in 10 bits in 16 bits a sample, so look at `GpuPicture::desc.depth`; an input without
  `precise` gets them rounded there. The player then gives its output that device too
  (`Output::use_gpu`). Such pictures aren't counted in `PlayerConfig::read_ahead_mb`: about 300 ms
  of them wait on the GPU, 25 MB each at 2160p in 10 bits. A picture to be turned (a phone's), or in
  full range, goes through memory, as all do on Windows above 8 bits.
- A stream taken in (`ingest`) and a camera or capture card (`capture`) that gives 10 bits or more go
  out in 10 bits as a file does. `IngestConfig::ten_bit = false`, `CaptureConfig::ten_bit = false`,
  or `--8-bit` for `idn-codec ingest` and `idn-codec capture` keeps 8; `IDN_PLAYER_10BIT=0` covers
  them too. Screens go out in 8 bits.
- `output().stats().codec_passed` / `codec_encoded` show what the GPU did.
- Sound: AAC files (MP4, MKV) pass their AAC through too, to the inputs that get
  compressed video and have the `idn-ffmpeg` decoder; they still hand your app float
  audio. Everyone else gets the file's sound decoded. A player of your own can do the same
  with `Output::send_audio` and the AAC frame in `AudioOptions::coded`.
- The player's sound has sample numbers (`AudioOptions::account`) wherever its machine hears a named
  clock, so receivers on that clock play it without a converter. They never go back: at a quick seek, and
  from one item of a `ListPlayer` to the next, the block that still plays ends first and that much of the
  new sound is left out. In a player of your own, see to the same: numbers that go back are taken for a
  clock that was set.

Lab tool (a `FILE.mp4` that is there already is left, the recording goes to `FILE (2).mp4`):
`idn-codec send --stream URL --record FILE.mp4`, `idn-codec play FILE [--loop]`.

## 4. Source list

```rust
// or { discovery_server: Some(..) }, or { secure: Some(node.secure_config()) }: the IDN Node's
// Discovery Server, followed as it changes (the list doesn't go empty over a change)
let browser = Browser::start(BrowserConfig::default())?;
for s in browser.sources() { /* initial list */ }
loop {
    match browser.recv(timeout) {
        Some(SourceEvent::Added(s) | SourceEvent::Changed(s)) => …,
        Some(SourceEvent::Removed(s)) => …,
        None => {}                                        // no change in that time: go on
    }
}
```

Sources that vanish without a goodbye (power loss) drop off after about 20 s. Networks
that come up after the browser started (DHCP at boot, a cable plugged in) are searched
within 5 s. Unread changes to the same source are merged into one event. For manual
entry, pass `ip:port` to `InputConfig::new` directly; no discovery is needed.

## 5. Encryption, 10-bit and HDR (IDN extensions)

These work between IDN devices. NDI devices are not affected: they keep working as
before and simply don't get the extra features.

**The IDN link (on by default).** Between two IDN devices, everything (control, video,
audio, tally, metadata) goes over one QUIC connection, **always encrypted**, on UDP at the
output's port number. Nothing needs configuring:

- Without a passphrase, the link is encrypted but not authenticated: it stops anyone on
  the network from watching, not from impersonating. With a passphrase or site trust (below)
  the same link is also authenticated. `input.stats().link_mode` is `open`, `s1` or `s2`.
- Each device keeps its own key in `LinkConfig::default_dir()` (`$IDN_STATE_DIR`, or
  `~/.local/state/idn-open-protocol`). If a source shows up later with another key (a
  reinstalled machine, or another device using its name), the input reports it
  (`stats().key_changed`, an `InputEvent::Error`) and keeps receiving.
- If UDP is blocked, the devices fall back to the normal NDI way of connecting within
  about a quarter of a second, and remember it for that source for 10 minutes.
- Switch it off with `PublisherConfig { link: None, .. }` on outputs, or by leaving
  `Transport::Link` out of `InputConfig::transports` on inputs. A receiver that wants
  multicast adds `Transport::Multicast`, as before.

**Encryption (optional).** Give every IDN device on the site the same passphrase:

```rust
let sc = idn_open_protocol::secure::SecureConfig::new("St Mark's AV team")?;
let publisher = Publisher::new(PublisherConfig { secure: Some(sc.clone()), ..Default::default() })?;
let input = Input::open(InputConfig { secure: Some(sc), ..InputConfig::new(name) })?;
```

- At least 8 characters (`secure::MIN_PASSPHRASE`; a shorter one is an error). Make it long
  and not a phrase in use elsewhere: someone listening on the network can try words against
  it at their leisure.
- IDN devices that share the passphrase encrypt and authenticate everything: control,
  video, audio and tally. `input.stats().encrypted` tells the UI.
- Devices without the passphrase, and all NDI devices, still connect unencrypted. This
  is the default ("encrypt when possible").
- `sc.require = true` makes it "require encryption": on a publisher it applies to every
  output and refuses NDI receivers too; on an input it refuses sources that can't
  encrypt.
- Once a pair of devices has encrypted, they refuse an unencrypted connection to each
  other later, because an attacker could strip the encryption offer. `Node::secure_config()`
  keeps that memory across restarts, for each program (the name it gives
  `Node::connect`) in the user's state folder (`trusted/NAME.txt`). Without the Node, keep it
  with `sc.sticky = StickyStore::with_file(path)`. A file that can't be
  read is not written over; its devices count again once it can be read. One that isn't
  text is set aside beside it (`NAME.bad-…`) and a new one begun. Offer a "reset
  trusted devices" button that calls `sc.sticky.forget_all()` for when a device is
  replaced: one of the same name that doesn't encrypt is refused until then. `idn
  trusted-devices forget [NAME]` does the same for the programs of its account (`--dir`:
  another state folder, as the IDN Node's for its routers); running programs take it at
  once.
- Encrypted media travels over QUIC with standard TLS 1.3, like unencrypted media but
  with real keys. If UDP is blocked, it falls back after 2 s to the encrypted control
  connection (TCP). `input.stats().secure_fallback` tells the UI, and `idn doctor
  --passphrase …` explains it. Media is never sent unencrypted once both sides share
  the passphrase.

**Site trust: approve, deny, revoke (recommended for your own software).** Instead of
(or as well as) a shared passphrase, each device gets its own certificate from a site
authority that runs inside an IDN Discovery Server. The app that hosts the server shows
the approve/deny/revoke UI:

```rust
// On the machine that runs the Discovery Server (e.g. the presentation server).
// The authority is the crate `idn-authority`: use idn_authority::{Authority, AuthorityConfig};
let authority = Authority::open(AuthorityConfig { state_dir: dir.into(), passphrase: Some(p.into()) })?;
let _ds = authority.discovery_server(5959)?;
authority.open_pairing(Duration::from_secs(120));      // "Add device" button
// authority.recv() → JoinRequested(r): show r.name and r.code, then approve(r.id) or deny(r.id)
// authority.devices() / revoke(fingerprint): the device list with a Revoke button

// On every device (including that same app, for its own outputs and inputs):
let me = Enrollment::start(EnrollmentConfig { discovery_server: "192.168.1.10".into(),
    state_dir: dir.into(), name: "BOOTH-PC (Presentation)".into(), role: DeviceRole::App,
    passphrase: Some(p.into()) })?;
let sc = SecureConfig::with_site(me.clone());          // use it like any SecureConfig
// me.recv() → TrustState::Pending { code }: show the code so the operator can compare it
```

- With the site passphrase set on both sides, devices join with zero clicks: any device that
  knows it is let in, nobody asked. (It does not encrypt the authority's keys.) Without it, the operator opens the pairing window and
  approves after checking that both screens show the same six-digit code (`482 913`:
  show it with `trust::show_code`).
- Revoke cuts a device off at once, everywhere, and it can't join again (even with the
  passphrase) until cleared. It could come back with a new key, so from then on the
  passphrase alone lets no device in until you open the authority with another one: devices
  need a code or approval (`authority.passphrase_joins()`, the event `PassphraseStopped`).
  A device let in by the passphrase is told as `PassphraseUsed`, then `Approved`. Enrolled devices talk to each other only with their
  certificates; they don't fall back to the passphrase with each other, so revocation is
  real. A device that is enrolled after a session started switches to site trust by
  itself within about a second.
- The authority's state directory holds the site CA key: back it up
  (`authority.export_ca_key()`). Certificates never expire. If the server is off,
  enrolled devices keep working; only joins and revocations wait.
- NDI devices can't take part; NDI's own Discovery Server can't host the authority (an
  IDN device pointed at one notices within 2 s and uses the passphrase instead).

**10-bit and HDR sources.** Send `VideoFrame::p216(w, h, data)` (16-bit 4:2:2 Y'CbCr,
NDI's P216 layout; `Pixels::P216`) instead of RGBA, or `VideoFrame::p016` for 4:2:0.
A program that has the planes ready sends them with `Output::send_planes_precise`: the
16-bit planes, and `picture::sizes_only(..)` as the 8-bit ones. Their 8-bit rounding is then
made only if a receiver or a tap takes no more (or give it yourself, if you have it). Then
describe the source:

```rust
cfg.color_info = Some(ColorInfo { bits: 10, primaries: "bt_2020".into(),
    transfer: "bt_2100_pq".into(), matrix: "bt_2020".into(), ..Default::default() });
```

The colour space is sent the way NDI 6 does it (`ndi_color_info`), so NDI HDR receivers
understand it. On the receiving side, set `InputConfig.precise = true` to get
`picture.precise`, the planes with 3 extra fraction bits (P216 convention). The input tells
an IDN source that it wants them. A source on the same machine then puts its 16-bit planes
in shared memory beside the 8-bit ones, and `picture.precise` has them as they were sent; an
input that doesn't ask takes the 8-bit planes from there. Neither costs an encode.
`picture.high_precision` and `v.color.bits` tell of the source, asked or not. Then use
`v.color` (primaries, transfer, matrix, range, bits) for the display conversion.
Smooth areas keep about 11 bits, enough to avoid banding in gradients and lighting
washes. Fine detail is still limited by the quality setting.

Compressed video (HEVC or AV1 in 10 bits) comes in `picture.precise` the same way, with all its
bits, 4:2:0 or 4:2:2, where your decoder keeps the depth (`idn-ffmpeg`'s do), and `v.color.bits` is
then 10 at least. If your program also gives the input its GPU (`InputConfig.gpu`), the picture may
be there instead, in 16 bits a sample. `picture.planes` has its rounding to 8 bits beside it; a
program that never reads that sets `InputConfig.precise_only = true` and saves the work: the planes
then have their sizes and no samples. `InputConfig.precise_hdr = Some(Transfer::Pq)` asks only for
sources in that transfer. Where a source has no words of its own about colour (an NDI|HX camera),
transfer and primaries are the ones its video declares, in `v.color` and in the RGBA conversion:
the first picture of such a source tells, and comes in 8 bits; the next ones have their depth.
Without `precise` or `precise_hdr` the planes are the 8-bit ones they always were.

**What a picture is: `picture::PictureDesc`.** Layout, size, samples of 8 or 16 bits
(`Depth`; `bits` says how many of them mean something) and colours (`color::ColorConfig`), the
same wherever a picture lies:

- **On the GPU** every `GpuPicture` carries one, `desc`. `GpuPicture::eight(buffer, planes)`
  makes an 8-bit picture in BT.709, its layout read off the planes; `with_color` says others;
  `GpuPicture::new(buffer, planes, desc)` takes a description. `slot_layout(&sizes, depth)` lays
  planes out for a depth: `PlaneAt`'s width is in samples, `row_bytes` in bytes. **Look at
  `desc.depth` before you read a buffer or call `copy_plane`:** 16-bit samples go into an `R16`
  texture, not an `R8` one. An input with `gpu` and `precise` (or `precise_hdr`) hands over
  compressed video above 8 bits so, where its decoder keeps it on the GPU (VA-API); SpeedHQ that
  your program has made on its GPU by `idn-shq-gpu` can have 16: set
  `InputConfig.precise_coefficients` beside `coefficients` and `precise` (or `precise_hdr`), and
  sources above 8 bits come as coefficients too, their `depth` 16 bits, which `Decode::make`
  follows (core/idn-shq-gpu/README.md, "More than 8 bits"). Without it they come as samples in
  `picture.precise`, as before. An input hands over 16-bit ones only when you asked for more than 8
  bits (`InputConfig.precise`, or `precise_hdr` for a source in that transfer), and 8-bit ones too:
  while another program that takes 8 reads the source's pictures on the GPU, all get 8 there.
  `gpu::PlaneNarrow` rounds a 16-bit picture to 8 bits on the GPU.
  `read_planes` gives 8 bits whatever the picture has, `read_planes16_kept` 16.
  **To show one on a screen** you need no `R16` texture (wgpu has filtered ones only as an optional
  feature): `gpu::GpuToneMap::rgb10` makes 10-bit RGB of it on the GPU, HDR tone-mapped, SDR as it
  is, for you to copy into an `Rgb10a2Unorm` texture; `rgb10_planes` takes `picture.precise`. Dither
  as you draw to 8 bits, with `threshold` of `color::linear::wgsl()`. `GpuToneMap::tone_map` gives
  dithered 8-bit RGBA instead, `GpuRecolor::to_bt709` 8-bit planes in BT.709; both take 8 or 16 bits.
  `GpuToneMap::set_shoulder` bends light above the SDR white under it, where the default cuts it off.
  `shq::gpu_encode::GpuShqEncoder` encodes either (4:2:2 and 4:2:0): 16-bit samples at high
  precision, as `EncodeInput::precise` is on the CPU, never with short DC. It gives `None` for a
  picture whose buffers are larger than your device's limits allow (4320p in 4:2:2 with wgpu's
  default ones): encode that on the CPU.
- **From an input:** `VideoIn::desc()`.
- **To an output:** `PlanarFrame::color` gives one picture colours of its own (matrix, transfer,
  primaries); receivers are told them with it. `None`, the default, is the output's
  (`OutputConfig::color`, `Output::set_color`). The range and alpha are always the output's.
  Nothing is converted. One of 16 bits a sample on your GPU goes with
  `Output::send_planes_gpu_precise`: with its 16-bit planes in memory too while
  `Output::samples_wanted()` is true, else alone. Who takes 8 bits gets it rounded, on the GPU; SpeedHQ
  for receivers over the network is encoded there from the 16, at every size.
- **To an output, read back late:** reading a picture out of GPU memory can take longer than a
  frame. `Output::send_planes_later` (`send_planes_gpu_later` with the picture on your GPU too) takes
  its sizes and a `picture::SamplesLater`, which a receiver's thread calls to read it, straight into
  shared memory where nothing else wants it. Take a picture back when you need its buffer: its
  receivers pass it over (`OutputStats::skipped_by` counts by kind). Taps that read samples get none
  of these: while `Output::taps_want_samples()` is true send the picture with its samples.
- **From a tap:** `TappedFrame::color` and `TappedFrame::desc()`. `TappedFrame::planes` is a
  `picture::Planes8`: used like the planes (`f.planes[0]`, `f.planes.iter()`), it makes a deeper
  picture's 8 bits the first time, on your thread; `f.planes.made()` is the `Arc` itself. A tap
  that takes `precise` and asks only `is_empty()`, `len()`, `sizes()` or `has_samples()` costs no
  rounding. An 8-bit picture's planes are the ones that were sent, not a copy. On the GPU,
  `Output::tap_gpu_while` gives 8 bits a sample, `Output::tap_gpu_precise_while` what was sent.

**Site monitoring.** With a Discovery Server configured, every output and input
reports its live status there automatically: receivers, frames per second, drops,
round-trip time, encryption, what each input is watching. Turn it off with
`PublisherConfig.monitoring` / `InputConfig.monitoring`. A status panel reads it all with
`discovery::Monitor`:

```rust
let monitor = Monitor::start("192.168.1.10")?;          // the Discovery Server
for d in monitor.devices() {                            // or monitor.recv() for changes
    // d.kind, d.name, d.connected(), d.receiving_from(), d.fps(), d.frames_dropped(),
    // d.encrypted(), d.is_idn(), d.get("video-resolution")…
}
```

NDI devices appear too if their application advertises them, with NDI's standard values
(no frame counters for NDI receivers). Pictures that didn't get through are in three
counts: `x-idn-frames-lost` (a receiver's: lost on the way for good, UDP and multicast
only), `x-idn-frames-skipped` (a source's: not sent, or given up, for receivers that were
behind, which is what a bad network does to the IDN link; of those, for receivers on the source's
machine, `x-idn-frames-skipped-memory` and `x-idn-frames-skipped-gpu`) and `x-idn-frames-dropped` (a
receiver's: its program was too slow). While the server is unreachable the last known
list stays and `monitor.server_reachable()` is false. On the command line:
`idn dsctl --server HOST status`. Outputs and inputs re-register by themselves when the
Discovery Server restarts, and at the new one when the IDN Node names another; an output
starts fine even if the server is down.

**Source list hints.** `Source::is_idn()` and `Source::offers("secure")` come from the
announcement, before connecting, so the picker can show which sources are IDN and which
can encrypt. They are hints; what a session actually uses is decided on connect.

**Clean shutdown.** Call `idn_open_protocol::shutdown::install()` once at start-up, or
drop your outputs before exiting. Otherwise a Ctrl+C or a service stop leaves the
sources listed in every NDI app for up to two minutes. `install` leaves alone any
signal your app already handles (Windows: a console handler your app sets after it comes
first); in that case call `shutdown::run_hooks()` from your own handler.
After a signal the hooks get 2 s. A program whose hook finishes files asks for more with
`shutdown::allow(Duration::from_secs(6))`; the longest time asked for counts. A second
Ctrl+C or SIGTERM ends the process at once.

**Control and file channel (site trust only).** Enrolled devices can send each other
commands, requests and files, with no video connection between them:

```rust
use idn_open_protocol::channel::{Channel, ChannelConfig, Handler, Peer, PathSink, Reply};
let channel = Channel::start(ChannelConfig::new(enrollment.clone()), Arc::new(MyApp))?;
for d in channel.devices() { /* name, kind, fingerprint: every enrolled device online */ }
channel.send(&d.fingerprint, "presenter.next-slide", b"")?;                  // one way
let r = channel.request(&d.fingerprint, "stage.clock", b"", Duration::from_secs(2))?;
channel.fetch(&d.fingerprint, "welcome-video", &mut PathSink::new(path), &mut |done, total| {})?;
channel.push(&d.fingerprint, "slides-1021", &file, Duration::from_secs(5))?; // they fetch it
channel.set_status("Presenter", "Playing (Welcome10-21-26.mp4)", &[("slide", "3")]);
```

- Message types are your own names (`presenter.next-slide`); payloads are yours too, up
  to 16 MiB. New features need no library change.
- Your `Handler` sees who sent each message (`Peer`: name, kind, admin role) and decides
  what to accept. Any enrolled device may send to any other.
- Files resume where they stopped and are checked with SHA-256. You decide where they
  go (`FileSink`; `PathSink` writes a plain file). Transfers back off as soon as the
  network gets busy.
- **User settings, changeable while running:** `channel.set_max_rate(Some(50_000_000))`
  caps what the device sends at 50 MB/s (`None`: no cap), and
  `channel.set_trouble_response(..)` chooses what happens when live video reports
  trouble: `PerDevice` (default: slow only transfers with that device), `AllTransfers`,
  or `Off`. A slowed transfer runs at half its speed until 5 s after the trouble.
- Without site trust there is no channel (`Channel::start` fails with
  `PermissionDenied`). A revoked device is cut off within about a second.
- The status appears in the Discovery Server monitoring panel as
  `Presenter->Playing (Welcome10-21-26.mp4)`.

**Stage displays in step (sync).** Displays in the same sync group show each frame at the
same moment, within a frame:

```rust
use idn_open_protocol::sync::{SyncConfig, SyncDelay};
let left = Input::open(InputConfig {
    sync: Some(SyncConfig::new("stage", SyncDelay::Auto)),       // or Frames(3), Millis(100)
    ..InputConfig::new("SERVER (Stage left)")
})?;
```

- Turn it on only for inputs that need lockstep: it adds the group's delay. Other inputs
  are unaffected.
- Groups are independent: `stage` (the stage screens) and `screens` (the presentation
  screens) each have their own delay. Give every display of a group the same setting.
- `Auto` finds the smallest delay all displays of the group need, through their sender;
  `Frames(n)` and `Millis(ms)` fix it.
- With `Auto`, a display that joins doesn't raise the group's delay with its first pictures, late
  by the connection's start: those of its first second don't count in what it needs
  (`IDN_SYNC_SETTLE_MS` on the display's machine, 0 to 10,000). It plays at the group's delay
  meanwhile, or three frames before it knows one, and what comes too late for that is dropped.
- With `Auto`, pictures that come late raise the group's delay once that was seen in two
  separate seconds of the last ten (`IDN_SYNC_RISE_AFTER` on the display's machine, 1 to 10): one
  stall costs its own pictures, not everyone's delay. The delay comes down 30 s after a display
  last needed all of it (`IDN_SYNC_FALL_AFTER_S` on the sending machine, 5 to 600), every 3 s by a
  quarter of what it is too much, at least a frame: from 2 s back to 50 ms in about 40 s. At once
  where the display that needed it is gone, or says that it was no lateness: its source's clock
  was found wrong.
- A source that says its time stamps are the site clock's needs no measuring. (How late its
  pictures are counts in the need only once a ping was answered, or after 5 s.) It is
  believed only while the answers to the pings agree: off by
  more than `IDN_SYNC_CLOCK_EARLY_MOST_MS` (20) and what the measurement can err by, for
  `IDN_SYNC_CLOCK_LATE_FOR_MS` (1000; ahead: `IDN_SYNC_CLOCK_EARLY_FOR_MS`, 250), it is presented by
  its clock as measured, on every display alike, and `stats().sync.source_clock_off_us` says how far
  off it is. It is believed again after `IDN_SYNC_CLOCK_RIGHT_FOR_S` (10) of being right; meanwhile
  `stats().sync.source_clock_looks_right` is true. When a source timed by its measured clock has that
  clock set (by up to 2 s and twice the delay), its pictures and sound follow from the first one
  stamped by the new clock, and the pings go out every 200 ms until it is measured. Set by more, they
  go by their arrival until the first answer, a fraction of a second. A source that sends nothing until
  its clock is again where it was before it was set back shows no jump: once an answer to a ping says
  otherwise than those before, what is late counts in the group's delay only when the next two have
  told that it is late, or after 2 s without them. In code:
  `SyncConfig::with_trust(SyncTrust { .. })`, `early_most: Duration::MAX` to believe it always.
  Pictures a program passes on with another machine's time stamps are told by their age and left as
  they are.
- With `Auto`, only pictures count in the delay. A display that plays the sound on a card, by site
  time, often needs about 20 ms more for it. Tell the input what the card needs
  (`Input::set_sync_sound` with `SyncSound { card, hold_pictures, hold_max }`, `card` from
  `idn_audio::timed::TimedIn::need` without its source's, network's and group's parts, which the
  input knows by itself; about once a second): `stats().sync.sound_adds_ms` says what it adds, and with
  `hold_pictures` the whole group's pictures wait that much longer, at most `hold_max`. The sound
  follows the group's delay with `TimedIn::follow_group`. `None` once no sound plays.
- With `Auto`, displays of a group fed by several programs or machines agree on one delay,
  the largest any of them needs, through the IDN Node, and between machines through the
  Site Manager (a program connected with `Node::connect` takes part by itself). Without a
  Node only the displays of one program agree; without a Site Manager only the programs
  of one machine. Group names are therefore site-wide: use
  one name only for displays that belong together. Several machines in step also need
  comparable time stamps (the site clock on each sender). On the wire:
  - a sending program tells its Node `<sync_needs><group name="stage" need_ms="42.5"/>…`
    (forgotten after 15 s without a new one, or as it disconnects), and is told
    `<sync_floors><group name="stage" ms="50"/>…` when a floor changes, or asks with
    `<sync_floors/>`: the delay each group has at least on this machine;
  - the Node's status and its report to the site carry, for each group (at most 64),
    `<sync_group name="stage" need_ms="42.5" floor_ms="50"/>`: the largest need among its
    programs, and the floor the site set (each left out when there is none);
  - the Site Manager sets a floor with `<sync_floor group="stage" ms="50"/>` inside
    `idn_node_set` (`ms` empty clears it; not kept over a restart of the Node, the site
    sends it again).
- The input hands each frame over at its presentation time: show what you get at your
  next refresh. Frames that are late anyway are dropped (`stats().sync.late`) so the
  display stays in step.
- **A display that renders to vsync itself** (a video wall): waiting for the hand-over
  and then for the next refresh adds up to a refresh of jitter. Instead, have frames
  handed over a little early with `.with_lead(..)` and queue each for the refresh
  nearest its `present_at` (this machine's monotonic clock). `present_site_us` is the
  same moment on the clock frames are stamped with (site time while the site clock is
  usable), for lining up with other machines. Late frames are still judged by the real
  presentation instant. The lead is for pictures only: audio blocks are still handed
  over at their instant (so sound played on arrival stays with the picture) and carry
  `present_at`/`present_site_us` too. Unsynced inputs leave both `None`.

```rust
let wall = Input::open(InputConfig {
    sync: Some(SyncConfig::new("wall", SyncDelay::Auto).with_lead(Duration::from_millis(40))),
    ..InputConfig::new("SERVER (Wall)")
})?;
loop {
    // (`None`: nothing came in that time, as while it connects. Go on.)
    if let Some(InputEvent::Video(v)) = wall.recv(Duration::from_millis(100)) {
        let at = v.present_at.unwrap_or_else(Instant::now);
        queue(v, at); // shown at the first vsync at or after `at` (or the nearest)
    }
}
```
- If the site's clocks are synchronised (PTP), set `clock: SyncClock::System`.
- **One stream per frame:** `OutputConfig { frame_streams: true, .. }` and
  `InputConfig { frame_streams: true, .. }` (off by default) let a link abandon frames
  that can't arrive in time instead of delaying the next ones; worth trying on Wi-Fi.

## 5a. Site-wide options (`options/1`)

With site trust set up (§5), the operator can set the IDN options once at the Discovery
Server, for the whole site, for one device, or for one output or input, instead of on
each machine: the link on or off, encryption required, the multicast mode, per-frame
streams, changed regions, compressed video policy, sync groups and delays, adaptation
and its floor, transfer caps, gateway defaults, the listing port. The keys are in the
table at the end of this section.

**Local wins.** The library never applies site options by itself. Your enrolled device
receives the site's document; you ask for the view that applies to an output or input
and let it fill your configuration, *then* set whatever your own user chose, so that a
local setting always stands:

```rust
use idn_open_protocol::api::{Output, OutputConfig, Publisher, PublisherConfig};
use idn_open_protocol::secure::SecureConfig;

let site = enrollment.options();                     // the latest document (version 0 = none)
let fp = enrollment.fingerprint();

let mut pcfg = PublisherConfig::default();
pcfg.apply_site(&site.for_device(&fp));              // link.enabled, listing.enabled
pcfg.secure = Some(SecureConfig::with_site(enrollment.clone()));   // follows secure.require
// ... then your user's own publisher settings

let mut ocfg = OutputConfig::new("Program");
ocfg.apply_site(&site.for_output(&fp, "Program"));   // quality, frames, regions, adapt, mcast, codec policy
if let Some(q) = settings.quality_chosen_by_user { ocfg.quality = q; }   // local wins
let program = Output::new(&publisher, ocfg)?;
```

**Encryption required (`secure.require`) isn't applied by `apply_site`.** A
`SecureConfig` with the site's enrollment follows it by itself, read at each connection, so
a change at the site holds from the next one without a restart. Give one to the publisher
(as above) and to each input (`InputConfig { secure: Some(SecureConfig::with_site(..)), .. }`):
one without it lets unencrypted peers in, whatever the site requires. Here the site wins: its
`true` holds over a `SecureConfig::require` of `false`, and your own `true` holds over the
site's `false`. `SecureConfig::requires()` says what holds now.

Inputs (`InputConfig::apply_site` with `site.for_input(&fp, receiver_name)`) and the
control channel (`ChannelConfig::apply_site`, and `Channel::apply_site` for changes while
running) work the same way; `StreamSettings::apply_site` in `idn-ffmpeg` covers the
gateway defaults. To follow changes, wait on `enrollment.wait_options(version, timeout)`
and apply the new view where your user has no local setting; most options take effect
at the next session, the channel caps at once.

**Setting options.** At the server's console: `options`, `set adapt.floor 60`,
`set channel.max_rate_mbps 50 device <fingerprint>`, `set mcast.mode encrypted output
Program`, `unset …`. From an application embedding the server: `Authority::set_option`.
From elsewhere: the Site Manager's API.

**The keys.** The value of a key below marked "checked" is refused when it hasn't that form
(the error names the form). **A key nobody knows is not refused**: it may be one of a newer
device's, so it is kept and sent to every device, and does nothing there. The authority and
each device say one in their logs, once ("the key … isn't known here"). Take the keys from
this table (in code: `trust::options::known_keys()`), letter for letter, and read `options` after a `set`. "Where" is what reads the
key; it can be set there or anywhere above it (an output or input, over its device, over the
site). An unset key leaves each program its own setting.

| Key | Where | Value (checked) | What it does |
|---|---|---|---|
| `link.enabled` | device, input | `true`, `false` | The IDN link offered by a publisher, and used by an input |
| `listing.enabled` | device | `true`, `false` | The publisher's listing port |
| `secure.require` | device | `true`, `false` | Unencrypted peers refused (followed live, see above) |
| `quality` | output | 1 to 100 | The picture quality |
| `frames.enabled` | output, input | `true`, `false` | One stream per frame |
| `regions.enabled` | output, input | `true`, `false` | Only the changed regions of a picture sent |
| `adapt.enabled` | output | `true`, `false` | Quality lowered while a receiver has trouble |
| `adapt.floor` | output | 1 to 100 | The lowest quality that goes to |
| `adapt.loss_pct` | output | number, % (over 100: 100) | Loss above which it is lowered |
| `networks.mode` | output | `one`, `both`, `auto` | Sent over two networks at once (a machine's own `IDN_NETWORKS` wins) |
| `mcast.mode` | output | `off`, `plain`, `encrypted`, `per-receiver` | Multicast, and how it is protected |
| `mcast.signed` | output | `true`, `false` | Multicast packets signed (with multicast on) |
| `mcast.key_interval_s` | output | 60 to 86400, seconds | How often the multicast key changes |
| `codec.policy` | output | `offer`, `auto`, `force` | When compressed video is sent, for an output that has an encoder |
| `codec.codecs` | output | list: `h264,hevc` | For your program to read: `apply_site` leaves the encoder to it |
| `codec.use` | input | `never`, `allow`, `prefer` | Compressed video taken, for an input that has a decoder |
| `codec.prefer` | input | list: `hevc,h264` | Which codec first |
| `sync.group` | input | up to 64 characters; empty: none | The sync group it plays in |
| `sync.delay` | input | `auto`, `frames:N`, `ms:N` | That group's delay (with a group) |
| `channel.max_rate_mbps` | device | number, or `off` | The cap of file transfers, Mbit/s |
| `channel.trouble` | device | `per-device`, `all`, `off` | Which transfers slow down while live video has trouble |
| `gateway.codec` | device | `auto`, `h264`, `hevc`, `av1` | Streams and recordings: the codec (`auto`: H.264, which everything takes, and HEVC for 10 bits) |
| `gateway.bits` | device | `auto`, `8`, `10` | The same: bits a sample (`auto`: 10 where the pictures have more than 8) |
| `gateway.video_mbps` | device | number | The same: the picture's rate, Mbit/s |
| `gateway.audio_kbps` | device | number | The same: the sound's rate, kbit/s |
| `gateway.keyframe_s` | device | number, seconds | The same: the time between key frames |
| `gateway.cut_stops` | device | `true`, `false` | The same: a stop of the output taken out of the time line |
| `gateway.recording_own_encoder` | device | `true`, `false` | Recordings: an encoder of their own with settings made for a file, not the streams' encode (`false`) |
| `gateway.recording_keyframe_s` | device | number, seconds | The time between key frames of such recordings (4) |
| `gateway.file_buffer_mb` | device | number, from 1 | The most a recording holds in memory while its disk is slow |
| `gateway.file_finish_s` | device | number, seconds | How long writing a recording's end may take |
| `gateway.sound_step_ms` | device | number, ms | Streams and recordings: how long sound numbered far from the sound before it must stay there before it is followed (250) |
| `gateway.sound_carry_s` | device | number, seconds, from 0 | Streams and recordings: how long the sound's numbers are used on when the site's clock got another name for the sender or this machine alone (30) |
| `audio.rate` | device | `44100`, `48000`, `96000` | The sample rate of the Node's sound programs; a machine's own setting wins |
| `update.track` | device | `stable`, `beta` | Which releases the machine is offered |
| `join.mode` | site only | `approval`, `code_or_approval`, `code_and_approval` | How machines join the site |
| `remote.unattended` | device | `true`, `false` | Remote control of the machine with nobody there to allow it |
| `sitelink.mode` | device | `remote`, `off` | `remote`: the device is a remote site's link end: it relays its campus's joins |

These are read too, but their values are **not checked** when they are set:

| Key | Where | Value | What it does |
|---|---|---|---|
| `tokens.not_before.<id>` | site only | Unix seconds | A user's access tokens from before then refused; set by the Site Manager |
| `tokens.revoked.<jti>` | site only | Unix seconds | One access token refused; set by the Site Manager |

**Access tokens.** The same site key signs access tokens for the media engines
(idn-site-manager.md §SM.3.5): `Authority::issue_token(user, name, engine, machine, scope, ttl)`
gives `idn1.…` (12 hours at most), and `idn_web::TokenCheck::builder(audience)` (crate
`idn-web`; `.membership(…)`, `.build()`) checks one with the enrolled device's CA certificate and the site options (the users'
`tokens.not_before.<id>`, and the tokens revoked one by one, `tokens.revoked.<jti>`, which
`Authority::set_option` sets; `token::verify` takes the options whole and checks both, and
`token::withdrawn` checks claims taken earlier). The check takes the
audience as its first argument (`builder("app:mywall")`); `.pinned()`
takes only tokens for this machine alone, refusing those for any machine of the site
(`aud.machine` `*`, `TokenError::NotPinned`), so one box's token never works on another.
A host serving its own API
on the network can put `idn_web::PasswordGate::tokens_only(check, …)` and
`idn_web::lan::front` in front of it, and keep an audit with `idn_web::audit::Audit`. The engines' HTTP side is in
[MEDIA-API.md](MEDIA-API.md) ("Who may do what").

**Certificates for the network ports.** An enrolled device also asks the authority for a
certificate for its HTTPS ports (extensions §E.10.11: its device key, its host name, LAN
addresses and `localhost` as SubjectAltNames, 7 days, renewed at half):
`Enrollment::lan_cert()`. `idn_web::lan::server_config(dir, name, membership)` (and
`idn_web::lan::start`, which takes the membership of the program's IDN Node connection)
presents it with the site CA after it while the machine is in a site, else the program's
self-signed certificate; it looks again on every connection. A client pins the site CA
**and the machine** it means to reach: `Anchor::lan_client_config(fingerprint)` makes that
TLS client (`fingerprint`: the machine's in the site's list), and
`idn_pin::Pin::new(..).certificate(ca).machine(KeyFingerprint::parse(fingerprint)…)` is the
check alone, for a client without the rest of IDN. (A machine's fingerprint is the SHA-256 of
its **key**, `KeyFingerprint`; what one pins of a server alone, `Pin::sha256`, is the SHA-256
of its whole **certificate**, `CertFingerprint`: neither is taken for the other.) The CA: `Authority::ca_der()` / `ca_pem()`, the Site
Manager's `GET /api/v1/site_ca`. The site CA alone, with an ordinary verifier, is not
enough where a token or a password is sent: the names in a certificate are the machine's own
word, so another machine of the site can have a valid one with the same names.

## 6. Performance

Measured on one core of an AMD Ryzen 7 6800H (8 cores / 16 threads, Linux, release
build), with the SSE2 encoder and converter (every x86-64 CPU has SSE2). The **minimum recommended machine is an AMD Ryzen 7 H 255 class mini PC** (8 Zen 4
cores / 16 threads, Radeon 780M), the same class or slightly faster, so these figures are
representative or a little pessimistic. Multi-core figures scale roughly with cores.

| 1080p frame | Cost |
|---|---|
| RGBA → 4:2:2 conversion (opaque) | 3–4 ms |
| RGBA → 4:2:2 + alpha (premultiplied input) | 6 ms |
| Encode, graphics | 4–5 ms |
| Encode, camera-like content, Q92 | 9 ms |
| Re-send of an identical frame | ≈ 0 (encoding reused) |
| Decode, camera-like content, Q92 | 12 ms |

On the minimum machine (8 cores):

| Load | CPU |
|---|---|
| Typical: program changes every frame, 3 mostly static outputs, 4 camera inputs | well under 1 of 8 cores |
| Worst case: 4 outputs at 1080p30 all changing (camera-like), plus 4 SpeedHQ inputs | about 3 of 8 cores |

Plan for about half a core per 1080p30 output whose content changes every frame,
transport included. Measured end to end with one receiver: camera-like content took 39–49%
of a core over TCP, UDP or QUIC, and dense synthetic detail at about 240 Mbit/s (a worst
case) took 52–54% over TCP and about 75% over QUIC. Allow about 0.1 cores per SpeedHQ
input.

Per-frame work runs on one shared pool of threads, by default one per physical core and
at most six. Change it at any time with `idn_open_protocol::set_worker_threads(n)`
(`worker_threads()` and `default_worker_threads()` report it), for example from a
settings page; `IDN_WORKER_THREADS` sets it at start. 0 hands the choice back: the
environment variable, else the machine's setting in the IDN Node, else automatic. More
threads make each large picture faster and cost a little more CPU time in total.

**Audio routing.** To let the IDN Site Manager's routing matrix send sound to your
program, offer a receiver through the IDN Node,
`node::routing::AudioReceiver::register(&node, "Stage monitors", 8, &labels)`, and start
a `node::routing::Router` on it: it opens one input per transmitter in the routes (sound
only, only the channels needed) and hands you each block with a map of block channel →
your channel; play each transmitter at a delay of its own, by its blocks' sample numbers
(`idn_audio::Playback::receiver()` does that for a sound card, `idn_audio::timed_pull`
for a host that takes blocks itself). Routes are kept by the Node.
Name your outputs' channels with `OutputConfig::audio_labels` for the matrix.

**Build the sound code optimised, in test builds too.** Sound is made in small blocks
against a deadline of a few milliseconds, and unoptimised code takes many times longer:
in a debug build one 5 ms block can use most of its 5 ms, and what you then hear or
count (late blocks, missing samples, a longer delay) is the build, not the engine. Keep
your own code at debug settings if you like and optimise the dependencies in your
`Cargo.toml`:

```toml
[profile.dev.package."*"]
opt-level = 3
```

(or name the crates: `idn-sound`, `idn-audio`, `idn-mixer`, `idn-iem`,
`idn-open-protocol`). Judge sound figures on a release build.

**The machine's video settings.** A program connected to the IDN Node also gets the
machine's video settings (`idn_open_protocol::node::video::machine()`; set on the Node's
API or from the Site Manager): threads, two pictures at once, encoding and decoding. Leave your own setting unset to follow them: don't call
`set_worker_threads` (or call it with 0), leave `InputConfig::parallel_decode` at `None`,
don't call `Ffmpeg::set_decoder`, and build an output's encoder from
`machine().encoding` (`Encoding::policy()`: `None` means SpeedHQ only, no encoder).
Offer "the machine's setting" as the default choice in your settings page, with your own
values as overrides.

**4K on the CPU (SpeedHQ).** Dense 4K content at Q92 (about 3.9 MB a picture, a worst
case), measured with `cargo run --release --example bench_4k`; the inverse DCT and the
colour conversions use AVX2 where the CPU has it, with results identical to the scalar
code:

| 3840 × 2160 picture | 1 thread | 6 threads (default) |
|---|---|---|
| Send: RGBA → planes + encode | 47 ms | 11.7 ms |
| Send with alpha | 71 ms | 15.2 ms |
| Receive: decode + RGBA | 55 ms | 18.5 ms (54 fps; 65 fps two at once) |
| Receive with alpha | 68 ms | 19.0 ms (53 fps; 61 fps two at once) |
| Receive at half size (shown at 1080p) | 34 ms | 7.8 ms (lab, NDI camera-like 4K: 65–70% of full) |

So the default pool sends 4K60 and, decoding two pictures at once, receives 4K60 on this
class of machine. Between IDN devices, a GPU encoder takes 4K off the CPU altogether:
section 3a, compressed video.

Under overload (every CPU busy), outputs drop frames rather than queue them. In a test
with three 1080p30 outputs and all 16 CPUs saturated, receivers got 13–21 fps, with a
longest gap of 0.2 s and latency under 0.6 s. Before this, the same test stalled for
seconds, with latency up to 17 s. HX (H.264/HEVC) inputs are decoded by the host; the 780M
decodes both in hardware through VA-API.

Typical bandwidth at Q92, 1080p29.97: a mostly flat slide or graphics output needs about
9 Mbit/s, and a busy camera picture about 45 Mbit/s. Lower quality saves a lot on busy
pictures: the same camera picture needs about 19 Mbit/s at Q70. Flat content saves less:
graphics at Q80 needed about two-thirds of their Q92 bit rate.

**On one machine, nothing of this is spent.** A receiver on the same machine as its
source takes the pictures and sound straight from the output's shared-memory rings
(`machine/2`, extensions §E.26; `InputConfig::machine`, on by default): no encoding,
encryption or network stack, the log says "through shared memory on this machine" and
`InputStats::via` "video via machine". Smaller pictures too (`max_size`, `picture_every`,
the low-bandwidth proxy): the output scales the picture once for each size its receivers
on this machine take, on the GPU where source and receiver are on one, and puts it in
shared memory; `OutputStats::small_readers` counts them.
Going from one size to another, a receiver keeps getting pictures the old way until the new
ones are there. (Over the connection as before: interlaced pictures, and a smaller size
asked for with more than 8 bits.) Within one program `InputConfig::local` takes an
output without any connection. Between programs of different accounts (a product running
as a service, OBS or IDN's tools on the desktop) both ways work when both accounts are in
the `idn` group, reading and writing as the owning account does:
- **Linux:** installing the IDN Node service makes the group (`idn-node service install`,
  which your package runs, LINUX-COMPONENTS.md; it is the Node's socket group too); add a
  service user with `usermod -aG idn USER`.
- **Windows:** your installer makes the local group with `idn-node group-setup`
  (WINDOWS-COMPONENTS.md section 6), which adds the user signed in at the console; others join with `net localgroup idn NAME /add` (directly,
  not through a nested group) and sign in again. A service's rings are in the global
  namespace, a desktop program's in its session; the offer says which. A program shares
  only when its account is in the group (or it is the service, SYSTEM), and opens another
  account's rings only when their owner is SYSTEM, the Administrators or a member.
- `IDN_SHM_GROUP=NAME` picks another group, `off` keeps rings to the same account (and
  on Windows the same session). Without the group, other accounts get the media over the
  connection as from another machine.

## 7. Network checklist (for whoever installs it)

- **Wired gigabit** for cameras and the presentation server. Avoid Wi-Fi for video.
- **A separate AV network or VLAN**, not shared with guest or office Wi-Fi: anyone on the
  same network can see and watch the feeds, and phones add load.
- **Firewall:** allow inbound TCP for the control ports and inbound UDP for QUIC media on
  the receiving machines, and inbound UDP on the same port numbers as the control ports
  on sending machines (the IDN link; without it IDN devices fall back to TCP).
- **Two networks for what must not stop** (section 2, "Two networks at once"): two cards in
  each machine, each pair on a switch of its own and in a subnet of its own, with nothing in
  common, power included. Two addresses on one card, or two cards on one switch, protect
  against less. Allow the IDN link's UDP on both.
- **HX PTZ cameras:** set the keyframe interval to about 1 second. A receiver that joins
  can only start at a keyframe, and these cameras don't produce one on request.
- **Run `idn doctor`** on the presentation server. It checks interfaces, a shared network,
  sources and reachability, and with `--test "HOST (name)"` it measures a stream's frame
  rate, bitrate and errors. It explains each problem in plain language. `--json` prints
  the report as JSON (alone on stdout; log and status lines go to stderr);
  `--only network,clock,…` runs some groups. `--site-manager https://HOST:PORT` (its
  API key in `IDN_API_KEY`; `--insecure` takes its certificate unchecked, as on
  loopback) runs the off-site checks: the public address (STUN), the port on the router
  (mapped or forwarded), the tunnel, DDNS, the door answering a QUIC probe through the
  public address (many routers don't loop back: a warning, not a failure), and each
  service's way in from outside, each with what went wrong last and a fix.
- **The same checks in your program:** `idn_doctor::run(&Options)` (crate `idn-doctor`) (or
  `run_with(&opts, |progress| …)` to show each check as it ends) returns a `Report` that
  serde serialises as is. Each check has a stable `id` (`idn_doctor::ids`, e.g.
  `network.interface`, `clock.site`, `discovery.source`), an optional `subject` (the
  interface or source), a title, a status (`ok`, `skipped`, `warning`, `failed`), an
  explanation and a `fix`. `facts` holds the machine's interfaces, multicast route, the
  IDN Node, the site clock, the firewall (ufw/firewalld; Windows Firewall's profiles),
  the sources found and each media test. `Options` picks groups (`Group::Network`,
  `Node`, `Clock`, `Firewall`, `SharedNetwork`, `Discovery`, `OffSite`, `Media`), the
  time each listens or waits, the sources to receive and encryption. The off-site group
  (`off_site.*` ids, `facts.off_site`) reads the Site Manager's status from
  `Options::site`: `SiteSource::Status(json)`, `GET /api/reach`'s answer as you have it
  (a program embedding the Site Manager), or `SiteSource::Api { url, key, insecure }`
  (`idn-doctor`'s feature `http-client`) to ask it; none given, it is skipped and says how. The door
  probe waits `Options::door_timeout` (3 s) at each address. Nothing needs a desktop.
  The run asks the IDN Node through `Node::probe` (or the connection you pass in
  `Options::node`), which leaves your program's own Node state (its LAN certificate
  membership, its log hand-over) alone.
  `idn_ffmpeg::doctor::add(&mut report, &Ffmpeg::probe())` adds the GPU's encoders and
  decoder (`Group::Gpu`, `facts.gpu`). The report's `schema` (1) rises only when a field
  changes meaning or goes; ignore fields you don't know (the report's own types do, and
  read missing facts as their defaults).

**What is open on the LAN by design.** These speak protocols other makers' equipment uses,
which have no sign-in: whoever is on the network can do what the table says, not only watch.
The separate network above is what keeps them out; the settings narrow a door where they can.
An address, a clock's identity and an SAP announcement can all be forged by a determined
machine on the same network: the lists keep out mistakes and simple attempts.

| Door | Who may do what | What closes or narrows it |
|---|---|---|
| AES67 (RTP) and its announcements (SAP, UDP 9875) | anyone may announce a stream and send to a stream's group. An input that runs takes changes from the address that announced it only, and packets from one sender at a time, the one its `source-filter` names if it has one. The list of announced streams takes at most 1,024 (64 from one address) and 4 MB (256 KB from one), a description at most 8 KB | take the stream from its SDP file instead of by name (`idn audio aes67 recv FILE`), with a `source-filter` in it |
| Site clock (PTP, UDP 319 and 320) | anyone may be the leader the standard's choice finds best, and shift or stop the network's time (network audio goes silent without it) | the Node's setting `clock.leader` (`idn-node set clock-leader=ID,ID`; empty, the default: any), or for a clock your program runs `ClockConfig::leaders` (`IDN_CLOCK_LEADERS`): the identities that may be followed, as they send on this segment (a boundary clock's own, not the grandmaster's behind it); with none of them heard this clock leads. Always, the event `clock_leader_changed` names the old and the new leader |
| The network-audio device's control (UDP 4440) | any controller may change its names, subscriptions, latency and multicast flows, as with other such devices | the Node's settings `netaudio.locked`: none may; `netaudio.controllers`: those at the addresses listed only, and this machine's own programs; or, for a device you run yourself, `idn-aoip --locked` (`IDN_AOIP_LOCKED=1`) and `--controllers ADDRESSES` (`IDN_AOIP_CONTROLLERS`; `device::Writers`). It is still read, and sends its sound to receivers that ask. (`netaudio.read_only` is something else: it stops the Site Manager's own changes to such devices, and locks nothing) |
| The list of network-audio devices (mDNS, UDP 5353) | anyone may announce devices, up to the 1,024 listed. What waits to be read is at most 4 MB, 1 MB from one address, and the addresses are read in turn; what is let go of is in the device's log | the separate network |
| OSC (the desk) | anyone on this network may move the desk | leave OSC off, or `--osc-allow` with the surfaces' addresses |
| Sources without encryption | anyone may watch; a receiver may ask for its own size and codec, within the output's limits | encryption required (section 5) |
| OMT | anyone may watch, set a tally and suggest a quality; 128 connections, 32 from one address | don't bridge to OMT what mustn't be seen; OMT has no encryption |
| Stream inputs that listen (`udp://`, `tcp://…?listen`, `srt://…?mode=listener` without a passphrase) | whoever sends first is taken in | an SRT `passphrase`; for RTMP a key that is hard to guess (it is checked, but not encrypted) |

The switches `IDN_…` are read by the program that runs the clock or the device, where the Node's
settings (or that program's own options) say nothing: they are for a program your host runs itself.

## 8. Platform and dependencies

- Linux x86-64 (Debian 12, Ubuntu 24.04 and 26.04) and Windows x64 are built and tested
  in the lab; macOS is untested. `shutdown::install` handles SIGINT/SIGTERM on Unix and,
  on Windows, the console's control events (Ctrl+C, Ctrl+Break, the window closed,
  log-off, shutdown) and the session's end through a hidden window (programs without a
  console too). It also ends the program cleanly when the program that runs it asks
  (`idn_common::ask_stop::ask(pid)`: a named event, as Windows has no SIGTERM; IDN's
  supervisors ask so before they end a program). A Windows service's stop is the service's to handle: call
  `shutdown::run_hooks()` on it (the IDN Node service does).
- The library's dependencies (`core/idn-open-protocol/Cargo.toml`), all pure Rust or
  bundled, MIT/Apache-compatible:
  - networking: `socket2`, `libc`, `bytes`;
  - QUIC (NDI-Compatible and encrypted media): `quinn`, `quinn-proto`, `tokio`, with
    `rustls` and `ring` for TLS 1.3 and `rcgen`, `x509-parser`, `time` for certificates;
  - the passphrase-derived site key: `argon2`, `hkdf`, `sha2`, `rand`;
  - joining a site with a typed code (§E.10.10): `spake2` (RustCrypto, MIT OR Apache-2.0);
  - the site clock (PTP): `statime`, IDN's own fork in `third-party/statime`;
  - sample-rate conversion: `rubato`;
  - `serde_json`; `tokio-rustls`, `yamux` and `tokio-util` (`channel/1` over TCP where UDP is
    blocked);
  - on Windows: `windows-sys`;
  - optional: `wgpu`, `ash`, `bytemuck`, `windows` (feature `gpu`: GPU pictures between
    programs on one machine);
  - in `idn-web`, `tungstenite` (WebSocket) and, optional, `webpki-roots` (its feature
    `http-client`).

  The library has no FFmpeg and no codec library. FFmpeg is used only by the `idn-ffmpeg`
  crate and what is built on it: the switcher (recording, streaming, media inputs), an
  OBS plugin built on `idn-obs`, the Node's per-user helper (remote support's screen capture), and the
  `idn-codec` program, which is the media worker too (the desk's MP3, Opus and FLAC exports, and
  a library's file details, thumbnails and preview copies, in a process of their own).
- `quinn-proto` is vendored in `vendor/quinn-proto` with one small patch: NDI-Compatible
  QUIC never changes keys, so quinn's routine first key update is skipped for it (see
  `vendor/README.md`). Re-apply the patch when updating quinn.
- **Repeat IDN's `[patch.crates-io]` in your own workspace.** Four outside crates are
  swapped for changed copies by that section of IDN's root `Cargo.toml`: `quinn-proto`
  (above), `cpal` (an ALSA patch), `rubato` (one patch) and `whisper-rs-sys` (four
  patches); `vendor/README.md` says what each is. What a build without them is like:
  QUIC with an NDI-Compatible device can change keys soon after its start, which such
  devices aren't known to accept (IDN's own encrypted connections are the same either
  way); on Linux, sound taken from a card at a very small fixed buffer (1 to 3 ms) loses
  pieces whenever its reading thread is a block late; the resampler takes more processor
  on a desk with many channels, with the same sound; whisper on Windows needs a C++
  runtime file beside the program, a GPU build doesn't start on a machine without a
  graphics driver, and live captions take several times the processor. Cargo reads `[patch]` only from the
  root of the workspace being built: an application whose own workspace depends on IDN's
  crates takes the unchanged crates from crates.io, without a message, unless its root
  `Cargo.toml` has the section too. Where IDN's crates are git dependencies, name the
  same repository and the same tag (another tag makes Cargo fetch IDN twice):

  ```toml
  [patch.crates-io]
  quinn-proto = { git = "https://github.com/ADC-Industries/idn-open-protocol", tag = "THE-TAG-YOU-PIN" }
  cpal = { git = "https://github.com/ADC-Industries/idn-open-protocol", tag = "THE-TAG-YOU-PIN" }
  whisper-rs-sys = { git = "https://github.com/ADC-Industries/idn-open-protocol", tag = "THE-TAG-YOU-PIN" }
  rubato = { git = "https://github.com/ADC-Industries/idn-open-protocol", tag = "THE-TAG-YOU-PIN" }
  ```

  Where they are path dependencies, `{ path = "path/to/idn/vendor/quinn-proto" }` and so
  on. The tag moves with your other IDN pins, and every workspace of yours that builds
  IDN's crates needs the section. `cargo tree -i quinn-proto` (and the same for the other
  three) shows which one a build has: the changed copy is named with the repository or
  its folder, the unchanged one with its version alone. Cargo warns "patch … was not used
  in the crate graph" when a lock file keeps the registry's: `cargo update -p quinn-proto
  -p cpal -p rubato -p whisper-rs-sys` moves it. A build inside IDN's own workspace, and
  the release's Node.js package, have the changed copies. A build script of yours that
  renames ggml's libraries on Windows (to `libggml.a`, for the `whisper-rs-sys` from
  crates.io) must go when the changed copy is used: the copy asks for `ggml.a` itself, and
  the link stops with "could not find native static library `ggml.a`". The site clock's library
  (`third-party/statime`) is a path dependency and needs nothing.
- Licence: MIT OR Apache-2.0, at your option (the same as the host), copyright ADC Industries.

## 9. A box nobody sits at: components, Node services, and mixing live on a Dante-compatible network

For a host that ships a machine of its own (a rack box, an image): IDN's programs go into
the host's own package or image and are run by the IDN Node, a system service. IDN makes no
package, image or appliance of its own; the box around the components is the host's.

**Components** (amd64; built on Debian 12, they run on Debian 12, Ubuntu 24.04 and 26.04):
the programs you build from the tagged source (the commands are in
[LINUX-COMPONENTS.md](LINUX-COMPONENTS.md)) are: the Node (the service `idn-node` and its helper `idn-session`), the
`idn` command and its tools, the switcher, the mixing desk, the network-audio device
`idn-aoip` (below), the Site Manager (`idn-site-manager`, for a site's server),
`idn-release` (signs the host's own releases, for its build machine), the CLAP/VST3 plug-ins and the ASIO driver for cwASIO hosts; FFmpeg 8.1 (LGPL) goes beside
them, and the guide lists the Debian packages your package should depend on. All MIT OR
Apache-2.0 (FFmpeg: LGPL). [LINUX-COMPONENTS.md](LINUX-COMPONENTS.md) says where each goes and what
`idn-node service install` writes; the Site Manager also runs as a container
(`installer/docker/site-manager`).

**Settings without a screen.** Every Node setting, `idn-node set KEY=VALUE`
sets too (as root, or a member of the group `idn`), and `idn-node status` reads back; a
Site Manager can set the same on every machine of a site. A bad value is refused with its
reason and nothing is changed.

**The site clock on a busy machine.** One clock message timed badly, because a machine was busy for
a moment, can look like a clock that is off by a millisecond or more. A clock that follows turns an
error of less than 5 ms away slowly (about 0.2 ms a second) and steps only for a larger one.
`IDN_CLOCK_STEP_MS` (1 to 1000) in the Node's environment, or `ClockConfig::step_ns` for a clock your
program runs, sets where that is. Lower, a small real step of the leader's time is followed at once,
and a bad measurement is too; higher, it takes longer until a clock that starts a little off is
locked.

**The network-audio device.** `idn-aoip` makes the machine one more device on a network of
Dante-compatible equipment: that network's channels come into IDN as a source, IDN's sound
goes out to it, and the building sets its subscriptions in the controller it already uses.
It is unofficial: not made, authorised or supported by Audinate; Dante is a trademark of
Audinate. Say so wherever you name it, and don't put "Dante" in a product or program name.

```sh
# The Node's site clock goes onto that network's time by itself (clock-protocol is
# automatic: with network audio on, the Node bridges to equipment that keeps time in
# PTP v1, AES67 off). To set it by hand instead:
#   idn-node set clock-protocol=both   # or v1; auto gives the choice back
# The device, from boot:
idn-node set netaudio-on=true netaudio-channels=16
# With more than one network card, the audio network's by its address:
idn-node set netaudio-interface=10.0.0.7
# Changed by the controller at one address only:
idn-node set netaudio-controllers=10.0.0.20
```

| `netaudio.` | Values | Default |
|---|---|---|
| `on` | true, false | false |
| `channels` | 1–128 each way | 64 |
| `device` | its name on that network: 1–31 letters, digits and `-` | `HOST-IDN` |
| `interface` | the network card's IPv4 address | the system's choice |
| `latency` | its receive latency, 1–40 ms | 2 |
| `receivers_latency` | what the devices receiving from it are set to, 1–40 ms | as `latency` |
| `desk`, `desk_name`, `desk_block`, `desk_outputs` | the desk in the device's channels (below); `desk_outputs` N: its outputs on the device's first N channels, IDN's routes on the rest | false, `Network Mixer`, 64, all |
| `read_only` | the Site Manager only reads the network's devices (no subscriptions or renames from it). It is no lock: any other controller on the network still changes them, and this device; for this device, that is `locked` and `controllers` | false |
| `locked` | no controller may change this device (its names, subscriptions, latency, multicast flows): it refuses. It is read, and gives receivers its sound, as before. The Site Manager's routes into IDN that need a new subscription on this device are refused too | false |
| `controllers` | the IPv4 addresses whose controllers may change this device, separated by commas; `locked` goes before it. This machine's own programs always may (from loopback or an address of its own), so the Site Manager's routes work with any list | empty: any |

A `netaudio.locked`, `netaudio.controllers` or `clock.leader` written into `node.toml` by hand
that can't be read (the last two are one text each, its entries separated by commas) allows nobody rather than anyone: the device
is locked, no clock is followed. The Node says so in its log and in its problems
(`settings_not_taken`) until it is set again.

Its sample rate is the machine's (44.1, 48 or 96 kHz: `idn-node set audio-rate=…`, or the
site option `audio.rate`; idn-node.md §N.40), set from IDN only: Dante Controller shows it,
fixed. The device follows the network's PTP leader; it leads only where it is told to.

**Mixing live.** Routed through IDN like any source, sound from that network through the
desk and back takes about 20 ms on one machine: each program re-times what it gets in a
buffer of its own. For monitors and front of house, run the desk in the device's channels
directly:

```sh
idn-node set netaudio-desk=true         # needs netaudio-on
```

The Node then starts `idn mixer --network-audio DEVICE` after the device. The network's
channels arrive on the desk's channels 1, 2, … (named "Net 1", …), and the desk's outputs
go out on the device's channels in order (output 1 and 2, the main mix, on its channels 1
and 2), a block of the desk and a few milliseconds in all: about 9 ms from the network in
to the network out with both devices at 2 ms and 64-sample blocks (measured on one
machine; a real network adds its own). While the desk runs, it has the device's transmit
channels its outputs go on (all of them as the Node runs it; `idn mixer
--network-audio-outputs N` takes the first N only). IDN's routes to the device keep
playing on the others; a route to one of the desk's channels waits (the device's log
names it) and plays again when the desk stops.

What the box needs for this:

- **Linux or Windows.** (On Windows not beside Dante Virtual Soundcard or Dante Via: they
  are devices too and hold the same ports.)
- **One machine.** The desk finds the device through the state folder they share (the
  Node gives both the same one).
- **Real-time scheduling for the service** (the Node's unit sets `LimitRTPRIO=60`; a log-on
  gets the same from the package's `idn` group), and nothing heavy beside it: the path keeps about 2 ms of
  room. A block that lands late is counted and the desk then writes a millisecond further
  ahead (to 8 ms more), so it settles on what the machine can keep.
- **Not with a sound card on the same desk**: the desk follows one clock.

**Reading its state.** The desk's API (`GET /api/v1/state` on its port) has
`network_audio`: `state` ("running", "waiting for the device", "no site clock"), `in` and
`out` (channels), `out_first` and `out_count` (the transmit channels the desk has; the
device's routes keep the others), `write_ahead_ms`, and the counters `resyncs`,
`late_ticks` and `late_writes` (all three should stand still on a healthy box). `idn-node status` lists the
two services `netaudio` and `netaudio-desk` with how long each has run.

**Embedding instead.** A host that embeds the desk (`idn_mixer::Console`) rather than
running `idn mixer` sets the same thing in its config: `ConsoleConfig::network_audio =
Some(idn_mixer::netaudio::NetAudioConfig { device, first, outputs: None })` (`outputs`:
how many of its outputs go to the device; `None`, all it has room for). The device runs as its own
program (`idn-aoip`); the desk only maps the memory it shares and reads the Node's clock.
Its engine (`core/idn-aoip-device`) is MIT OR Apache-2.0 like the rest, so a host may also
run it in its own process.
