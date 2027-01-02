# idn-mixer

A mixing desk on the IDN routing matrix (roadmap R.16):
input channels with trim, polarity, input delay, high- and low-pass, gate, eight-band parametric EQ,
compressor, de-esser, limiter, noise suppression, mute, fader, pan and sends; a main bus, 16 aux buses
(mono or stereo, pre- or post-fader), eight group buses, eight matrix mixes (mixes of
buses, for lobby/overflow/stream feeds), eight FX buses and a monitor pair with solo (PFL);
16 DCA groups, eight mute groups and talkback; meters with a spectrum analyser (RTA) and
EBU-R128 loudness (LUFS); channel copy/paste and presets; and snapshots (saved desk states).

It is an engine first: the `idn_mixer` library (`Console::start`, merge-patch commands,
a state with change events, meters; `Desk` for the processing alone) is what other
programs embed. The `idn-mixer` program runs it as a service with an HTTP/JSON API and a
push channel (a WebSocket); it has no UI of its own: the client draws the desk from the
state (`strips`, `desk_sizes`, `GET /api/v1/controls`).

## Embedding (the library)

`Console::start(ConsoleConfig)` returns a running desk. It owns its clock thread (and the
plugin-host and card threads when used) and stops when the `Console` is dropped,
withdrawing the output. A runnable example is
[`examples/desk_integration.rs`](examples/desk_integration.rs) (`cargo run -p idn-mixer --example
desk_integration`).

**Commands** are JSON merge patches — the same shapes as the program's API — as methods:
`channel(n, &patch)`, `bus(which, &patch)`, `bus_strip`, `dca`, `mute_group`, `talkback`,
`insert`, `preset_save` / `preset_load`, `snapshot_save` / `snapshot_recall` / `snapshot_delete`,
`patch_output`, and more. Each patch merges into the addressed desk type (`desk::Channel`,
`desk::Bus`, …) and bumps the version; channels and buses are one-based. All return
`Result<(), String>`.

**State, meters and change events.** `version()` + `wait_change(after, timeout)` as the
switcher's; `state()` and `meters()` are `serde_json::Value` snapshots (the shapes
`GET /api/v1/state` and `/meters` return). `spectrum(n)` is a channel's analyser
(up to 4 channels at once). Panels read values the desk publishes (settings, sizes, plugin
latency, meters) and don't hold it for them: the clock thread takes the desk every block. On
Linux the desk's lock lends whoever holds it the clock's priority while the clock waits.

**Persistence.** `ConsoleConfig::state_dir` is where snapshots are kept
(`snapshots.json`); `None` keeps them in memory for the life of the desk. Snapshots and channel
presets are saved and recalled by name.

**In and out.** Inputs come from the IDN routing matrix through a `Node`
(`ConsoleConfig::node`) — route transmitters to the desk's receiver — or straight from a
sound card (`card_in`). The buses go back into the matrix and out as the IDN source, and
`output()` is the main mix as an `idn_open_protocol::api::Output`: tap it
(`output().tap(|f| …)`) for the mixed audio in your process, no network hop. To push audio
your app holds *into* the desk in-process (program sound as a channel, say), call
`feed(name, first, sample_rate, &channels)`: the samples land on desk inputs from `first`
(1-based), and a channel whose `source` points there plays them. `feed_stop(name)` frees
it. `feed_room(name, room)` says how much room the feed has for blocks that come late (at least
or exactly so many ms; by default as the desk's `net_wait` says). (You can still bring audio in
by publishing an IDN output and routing it, or a sound card, instead.)

**Plugins** run in the `idn-plugin-host` helper (`ConsoleConfig::plugin_host`, else the one
`IDN_PLUGIN_HOST` names, else the helper beside your program); `plugin_list`, `insert`, `plugin_params`,
`plugin_set`, `plugin_editor` and `plugin_window` drive them.

**MP3, Opus and FLAC exports** are encoded by the media worker, a program of its own
(`idn-codec`, or the one `idn_common::media_worker::set_program` or `IDN_MEDIA_WORKER` names:
docs/HOSTING.md, section 6), so this crate links no FFmpeg. Without one they are refused
(`no_media_worker`); WAV exports need none.

## In and out

The desk offers itself on the machine's IDN Node as a routable receiver (default
"Mixer", 64 inputs): route the stage box's, the presentation server's and the
microphones' channels to it in the IDN Site Manager's routing matrix. Its buses go out as
the IDN source "Mixer" with 64 channels (`--outputs`), filled by the output patch; a new
desk's carries Main L/R, Aux 1–8 L/R (a mono aux on both of its channels), Monitor L/R,
Groups 1–8, Matrix 1–4 and FX 1–4 returns (52 channels; aux 9–16, matrix 5–8 and FX 5–8
are patched by choice); route those onward the same way (stage monitors, the livestream
switcher's "routed" sound, OBS). Inputs play by site time where the site clock runs, so
channels from different machines line up to the sample.

**The desk's clock** (spec §M.22, §M.28): the site clock leads, without one the input card,
without either this machine's clock. The state's `clock.source` says which (`site`, `card`,
`own`). Desks on site time share exact block edges.

**The desk's clock in samples, and falling behind (spec §M.39).** The state's
`samples_run` is the sample frames the clock has run since the desk started, at its rate:
desk time for an application to place things by. `behind {count, worst_ms, last_ms,
total_ms, threshold_ms}` says how often and how far the desk fell behind real time: a
block is behind when its processing starts more than the desk's `behind_ms` (`desk
{"behind_ms": 5}`, 0.5 to 50 ms, kept with the desk) after the moment the followed clock
reached its first frame; blocks behind one after another count once. The event `behind`
says when the desk starts being behind (`now: true`) and when it has kept up for a second
again (`now: false`), with the episode's late `blocks`, the latest of them
(`episode_worst_ms`) and how far the desk fell behind (`lasted_ms`: the latest block of each
time behind, added up; one block 8 ms late is 8 ms, a row of them each 10 ms late 10 ms).
`clock_held {count, worst_ms, worst_cpu, last_ms, last_cpu}` counts
the times the clock's thread was run more than a block late because something else had its
CPU (another program's real-time thread, or a virtual machine's host) or the system's timer is
coarse, with that CPU's number (Linux, Windows). `clock_timer` says how fine the timer is:
`system` (not Windows: fine as it is), and on Windows `high_resolution` (Windows 10 1803 and
later), or without that `1ms` or `coarse` (steps of up to 15.6 ms, by which blocks start
late); null before the clock runs. The desk's log says so too, and more than `clock_held_max` a minute (`desk
{"clock_held_max": 3}`) are the problem `clock_held`. While nothing goes through the desk
these, and `overloaded`, are only counted, with no event and no problem: every input and all
the desk puts out (outputs, buses, the IEM flow) exactly silent for 10 s, no recording and no
export, whoever listens.

**Who listens.** The state's `listeners` lists, for the desk's own output (`desk`) and each
output endpoint (by id), every receiver connected as `{name, kind, transport}`; `kind` is
what the receiver reports (`program`, `sound_card`, `asio_driver`, `network_device`,
`desk`, `switcher`, else `other`). Library: `Console::listeners()`.

**Identifying a device** (spec §M.30, IDN's `identify/1`): `identify_input {input,
seconds?, tone?}` asks the transmitter routed onto a desk input, `identify_receiver
{output?, receiver?, seconds?, tone?}` the receivers of the desk's output (`output`
absent, `"desk"` or `""`) or an endpoint (one by name, or every one), to show where they are for `seconds` (1–60, default 10): a
line in its log, its lamp (e.g. idn-audio's `--identify-led`), its machine's screens.
With `tone: true` it also beeps three times on its outputs (only a device that plays
sound); `identify_receiver` with a tone must name one receiver. Both are taken while the
desk is locked, but not with a tone. Identify is opt-in per program: idn-audio (`send`,
`recv`, `recv --routable`, `mic` without a tone) and idn-display take part; any other
program answers that it doesn't support identify. A router passes on at most one request
per transmitter a second. Library: `Console::identify_input`,
`Console::identify_receiver`; typed `Command::IdentifyInput`, `Command::IdentifyReceiver`.

## Program

```
idn-mixer [--name NAME] [--channels N] [--inputs N] [--outputs N] [--port N]
          [--block 32|64|128|256] [--rate 44100|48000|96000] [--no-node]
          [--lan-password - | --lan-password-env VAR] [--lan-port N] [--no-lan]
          [--card-in DEVICE [--card-in-channels N] [--card-in-first CH]]
          [--card-out DEVICE] [--list-cards] [--surface MIDI-PORT] [--list-midi]
          [--x32 ADDRESS|auto]
          [--network-audio DEVICE [--network-audio-first CH] [--network-audio-outputs N]]
          [--osc PORT] [--osc-allow IP,IP…] [--recordings DIR]
```

The desk's encryption is the machine's IDN Node's. The program waits up to 10 s for a Node
that doesn't answer yet; without one after that it runs, with its sound cards and its API,
but its IDN outputs take no receiver (nothing is sent unencrypted) and the state says
`waiting_for_node`. Once the Node answers the outputs take its encryption and let receivers
in, with nothing interrupted, and the desk takes its inputs from the routing matrix, the site's
clock and the site's tokens, without a restart. The machine's sound rate, the site's library as
the place of recordings and the interface of the IEM flow's multicast copy come with the next
start. A host does the same with `Console::take_node` while `Console::waits_for_node()` is true.
On a machine without a Node, `--no-node` (or `IDN_NODE=off`) sends unencrypted.

A source whose name the site's list doesn't have is looked for on the local network (mDNS) too,
and received without the site's encryption; the state's `found_by` says so. For only what the
site's list has: `desk {"mdns_fallback": false}` (kept with the desk), or start it with
`IDN_MDNS_FALLBACK=off`.

The API is on `http://127.0.0.1:29214/api/v1/` (the push channel `GET /api/v1/events`:
the desk pings it every 15 s, so a client that only listens need send nothing but the
pongs; one that answers nothing for 45 s is let go);
with a password (`echo … | idn mixer --lan-password -`) also at
`https://THIS-MACHINE:29215/` behind a login; on a machine in a site that port also takes
the Site Manager's tokens without a password (spec idn-site-manager.md §SM.3.5; `--no-lan` keeps
it closed). A `read` token reads; a `control` token does everything; a `bus:` token
(`bus:aux:5`, `bus:matrix:2`, `bus:main`, or by name, `bus:name:stream`) changes only the
channels' sends into that bus and the bus's own fader, mute, EQ and dynamics, and sees
that bus alone in the state, meters, controls and push channel (spec §M.25; another
program, such as a video switcher's UI, running the stream's mix). OSC and the Mackie surface stay
full control on the LAN. Every change (API, OSC, surface, cues) is written in
`audit.jsonl` in the state directory (`GET /api/v1/audit`). Snapshots are kept in the state directory
(`snapshots.json`). Each source is played by as short a delay as its path allows (the state's
`lanes`), at least the latency the site sets for the desk's receiver; the desk works in
blocks of 128 samples by default (2.67 ms at 48 kHz; `--block`).

Each channel has input and output meters, gain reduction, fader, pan, mute and solo;
trim, input delay, high- and low-pass, noise suppression (NR), gate, EQ, compressor,
de-esser and limiter; its settings can be copied to another channel or saved as a
preset. NR (an RNNoise-class network, built in — no plugin) takes steady noise such as
fans, hum and air conditioning out of speech; it adds 20 ms, and while any channel has it
on the others are delayed alike, so everything stays in line (the state's `latency_ms`
counts it). Its other kind, `"denoise_kind": "low_delay"`, adds 5.3 ms and turns down steady
noise by up to 24 dB: for the room. **Teach it the room before using it on music**:
`denoise_learn` with `"step": "start"`, some seconds with nobody speaking or playing, then
`"stop"`. With the room learned the noise is what it learned (a hum or whistle that was on
too), followed up and down by 6 dB, and every other sound stays however long it is held.
Without it, it finds the noise by itself and follows one that changes within about a second,
and a held note or chord (a sung vowel, a violin, an organ, a pad) stays, its quiet high
harmonics too where they are about 6 dB and more over the noise; a held sound as even as noise
itself (a cymbal, applause, very many notes close together) is
then taken for noise after 2 to 3 s and turned down by the full amount. Hum goes without it only
when it is there from the start, on multiples of 50 or 60 Hz: any other low tone may be a note.
What it learned is kept with the strip's settings (`denoise_print`). Every bus can
have NR too: on the stream bus it cleans the stream and leaves the room as it is, that bus
alone being later (`latency.bus_denoise_ms`). The desk tells its receivers how late each output
is by its processing (`latency.outputs_late_ms`), and a switcher holds the desk's sound back so
much less: it stays with the picture. A spectrum
analyser (RTA) is available on every channel (on up to 4 at once), and the main mix has its
loudness (LUFS). Two channels (an odd-numbered one and the next) link into a stereo pair
(`"link": true` on the first): the pair plays with the first's settings, the second
keeping its own name and inputs and given the rest.

## A Behringer X32's preamps

With an X32's X-USB card as the desk's card (`--card-in x32 --card-out x32`), the desk
also controls the X32's preamps over Ethernet (spec §M.23.1). It uses the X32's OSC remote
protocol on UDP 10023, from public documentation only.

- **Setting**: `--x32 ADDRESS|auto`, or `desk {"x32": {"address": …}}`. It is kept with
  the desk, not in snapshots.
- **State**: each channel's `preamp` is `{usb, input, headamp, gain_db, phantom, invert,
  x32_channel}`, or null where its input carries none. The X32 itself is `x32`
  (connected, model, firmware, the 32 USB channels' routing).
- **Command**: `preamp {n, gain_db?, phantom?, invert?}`. It is not a channel setting, so
  it is never saved or snapshotted. A locked desk refuses it.
- **OSC**: `/ch/N/preamp/gain|phantom|invert`.
- **Live**: changes made on the X32 show live.
- **Polarity**: `invert` is the **X32 polarity**. It flips the X32's own channel strip,
  not what the desk receives over USB; the channel's own `polarity` changes the desk's
  sound.
- **Library**: `idn_mixer::x32` is the client on its own: finding the X32, the routing,
  and preamp reads and sets.

## In-ear monitors for phones (§M.26)

- A channel's `iem: true` puts it in the IEM flow, after its processing and before its
  fader and mute (a linked pair as one). The desk mixes nothing for the musicians.
- The flow: an IDN audio output `<name> IEM` for wired listeners, and an Opus copy for
  phones (crate `idn-iem`: the wire format and coding, spec idn-iem.md) as UDP multicast
  (29253) and unicast (29224; `ConsoleConfig::iem`, `--iem-port`, `--no-iem-net`), coded
  only while a phone listens. `GET /api/v1/iem` / `Console::iem_description()` describes
  it; with `?client=<id>` / `Console::iem_join()` it gives a phone the keys its packets and
  the flow's are tagged with (a desk served by a program of your own must pass `client`
  on).
- Mixes kept with the desk (`settings.iem_mixes`): `iem_mix_add` (answers the id),
  `iem_mix` (partial), `iem_mix_delete`; an `iem:<mix>` token changes that mix alone and
  sees the IEM channels and its mix. Snapshots hold them with `include_iem`.
- Phones talk back through IDN Voice (a talkback channel, idn-iem.md), not the flow:
  route the channel's program output to a desk input. While someone talks, that
  input's name says who (the usual name plus the talkers, e.g. "Voice 1 1: Alice, Bob")
  and `input_sources[n].talkers` lists them, with `talkers_ids` giving each one's
  lasting id (null where the sender gives none).
- Talkback reaches the phones too: `talkback {to_iem, iem_mixes, iem_db, iem_dim_db}`
  sends it to the IEM mixes chosen (all by default), played over each mix whatever it
  says, with the mix's other channels dimmed while talkback is on.
- `send {n, bus, level?, on?, pan?, pre?}`: one channel's send into one aux bus.
- Meters for the phones (idn-iem.md §I.7.1): a push channel that subscribes to
  `iem_meters` gets `{"type": "iem_meters", "seq", "ch": {"<id>": [peak_db, rms_db]}}`,
  each flow channel as the flow carries it (after its processing, before its fader),
  measured only while a phone reads them. The rate is `desk {"iem_meter_hz": n}`: 0, 1,
  2, 4, 5, 10 or 20 a second (default 10; 0 sends none to any phone). The phone's side is
  idn-iem's `Receiver::set_meters` / `meters`.
- The frames to phones are 5 ms long by default. `desk {"iem_frame_ms": ms}` makes them 2.5,
  5, 10 or 20 ms; a host program sets the desk's
  starting length with `IemConfig::frame_ms`.
- Code: `iem.rs` (mixes, the channel list), `engine/iem_link.rs` and its folder (the flow, sessions),
  `engine/iem_api.rs` (commands, description, state).

## Plugins

CLAP and VST3 plugins go on channels and buses as inserts, after the compressor and
before the fader (`insert`): add from the list of plugins on
this machine (each format's standard folders, and `CLAP_PATH` / `VST3_PATH`), bypass,
reorder, remove, and set their parameters as plain controls. There is no limit to how many:
what limits a chain is time, all plugins finishing within one block (128 samples by default, 2.67 ms at 48 kHz). A block that
doesn't finish is passed on dry and counted on the strip: the meters' `late` (one count
per channel, on a linked pair's first) and `bus_late` (one per bus strip: main, aux 1–16,
groups 1–8, matrix 1–8, FX 1–8, stream, headphones — 43 places). Both count up from the
desk's start; a count that grows is the warning.

Plugins run in `idn-plugin-host`, a helper program next to `idn-mixer`, so one that
crashes takes only itself down: the strips pass on dry, and the host starts again with
the plugins as they were (states are kept about once a second, and in snapshots). One
that can't be loaded (its file away) is tried again by itself, after 5 s and then up to a
minute apart (`ConsoleConfig::plugin_retry`), and whenever the host starts. Until then the
whole strip plays without its plugins, or, with `desk {"plugins_run_without_failed": true}`,
without that one alone; it joins the others while they play. Plugins
add one block (2.67 ms by default) on channels and another on buses, only while there are any, plus the
longest chain's own latency; every strip is delayed alike, so everything stays in line.

Plugins on a silent strip sleep: after 10 s without sound (below −120 dBFS), or after the
plugins' own tails when those are longer, and once the chain has given nothing for a second
either, the chain isn't run. It runs again from the first block with sound, which comes out
in its place in time; the strip's delay is the same asleep and awake. A chain sleeps only
when every plugin in it may (one bypassed doesn't count):

- one that reports a tail (VST3's tail samples) may, once the tail is over; one whose tail
  never ends always runs;
- one that reports none always runs, as it may make sound out of silence or go on sounding
  (a synth, a delay). A VST3 plugin that says 0 counts as reporting none: mark the ones
  that may sleep. A CLAP plugin's tail is read at its start, and one that says 0 has none;
- `insert {"op": "sleep", "index": 0, "when_silent": true}` marks one as safe to sleep,
  `false` keeps it always running, `null` goes back to the tail it reports. It is the
  insert's `sleep_when_silent`, kept with it.

A change of its plugins or their values wakes a chain, and one with a plugin's own window open
stays awake. An export runs every plugin throughout. `desk {"plugins_sleep": false}` turns it
off (on by default), `{"plugins_sleep_after_s": 10}` is the time, 1 to 3600 s. The state's
`plugins.asleep` lists the strips asleep.

What each plugin costs is in the state's `plugins.strips`: its mean and worst time a block,
and how many blocks it alone took more than half of (`desk {"plugins_over_share": 0.5}`),
with each strip's sum and late blocks. These are elapsed times, not processor time: a plugin
whose thread was interrupted shows a high worst time and may count as over. A strip whose
plugins aren't done in time is the problem `plugins_late`, with its costliest plugin. When the
desk itself can't keep up, the problem `overloaded` says why (`why`) and names the three
plugins that take the most time beside it; nothing is switched off by itself.

A plugin's own window opens on the mixer's computer with `plugin_window` (`channel` or
`bus`, `index`, `open` true or false, absent: the other way round, and `parent`): without
`parent` the window is its own; with `parent`, as `x11:ID` or `hwnd:ID`, it is shown
inside that window of the embedding application. Its knobs move the plugin as the
panel's do, and the strip's saved state follows. Applications built on the engine call
`Console::plugin_editor` with the same fields.

## Groups, matrix mixes, talkback, sound cards, control surfaces

- **DCA groups** (16): a fader and mute over their member channels (a channel's `dca`),
  carrying no sound of their own.
- **Mute groups** (8): one mute over their member channels (e.g. "all band", "all
  vocals"), the membership a channel's `mute_groups`.
- **Matrix mixes** (8): mixes of the other buses (main, auxes, groups, FX) for extra
  outputs — a lobby or cry-room feed, the stream mix — each with its own processing.
- **Talkback**: an engineer's mic (a chosen channel) to the main and chosen aux buses,
  push-to-talk or latched.
- **A sound card directly**, without the routing matrix: `--card-in DEVICE` puts its
  inputs on the desk from channel `--card-in-first` (default 1); `--card-out DEVICE`
  plays the desk's outputs on a card in order (a stereo card: the main mix).
  `--list-cards` names the devices; `default` is the system's.
- **Mackie Control surfaces** (`--surface NAME`, `--list-midi` for the ports): eight
  channel faders, the master fader, mute, solo, select, V-pots for pan, bank and channel
  buttons, the scribble strips (names and levels) and meters. Motor faders follow the
  desk, except one being touched.
- **OSC** (`--osc PORT`, UDP; `--osc-allow IP,IP…` to listen to those senders only).
  **OSC has no password and no encryption**: without the list every machine on the network
  can move the desk (the state's `osc.open` is then true, and the program says it at its
  start), and with it a sender's address can still be forged. What keeps others out is a
  separate network for control. For tablet apps such as TouchOSC or Open Stage Control, show
  controllers and scripts. The addresses follow the desk's settings, numbered from 1:
  `/ch/3/fader -6.0` (dB), `/ch/3/fader/travel 0.75` (0…1, the desk's fader law),
  `/ch/3/mute 1`, `/ch/5/eq/2/gain 3.0`, `/ch/5/sends/2/level -10`, `/aux/1/mute`,
  `/main/fader`, `/group/N`, `/matrix/N`, `/fx/N`, `/dca/N`, `/mutegroup/N/on`,
  `/headphones`, `/talkback`, `/desk/automix`; `/snapshot/recall "Sunday"`, `/snapshot/save "Sunday"`,
  `/button/N/press`, `/clear_solo`, `/record/start`, `/record/stop`, and
  `/cmd "command" "{json}"` for an operator's commands (the crate's `OSC_COMMANDS`; every
  other one is refused). An address with no arguments is a
  query (the reply holds every value under it); `/subscribe` (renewed within 10 s)
  sends back every change made anywhere, `/subscribe "meters"` the meters too (16
  subscribers, at most 4 of them from one address; one more is answered `/error`). What
  one packet changes is one change of the desk, from one sample; packets that come while the
  desk is busy with one go together after it, of a setting that came again the newest value.
  One packet has at most 256 messages done, and its commands that do more than change
  settings (a recall, a preset) half a second at most (`/error` says what was left out; a recording's start and its
  end are always done).
  Answers come once the changes are in force. A recording's start and its end hold up no
  message after them, `/cmd "record_stop"` neither: they are done behind the others, in
  their order; refused, they are answered `/error` then, and how a recording went are the
  events `recorder_failed` and `record_finished`. A locked
  desk refuses changes and sends the control back where the desk is.
  Who is on the port (spec §M.38): `osc_clients {}` lists each sender the desk listens
  to (`{"port", "clients": [{address, port, first_heard, last_heard, ago_s, messages,
  last, subscriber, meters, subscribed_for_s, held}], "refused": [{address, last_heard,
  ago_s, messages}]}`, times in Unix ms; `last` is its last message's address, never its
  arguments; `refused` the 16 senders heard last whose messages were not taken), from
  its first message until `osc_client_keep_s` after its last (`desk
  {"osc_client_keep_s": 300}`, 10 to 86400 s) or while it subscribes, 64 at most. The
  state's `osc {port, open, clients, subscribers}` counts them (changed only as one comes or
  goes or a subscription starts or ends); event `osc_client {what: joined | left |
  subscribed | unsubscribed, …the client}`. With OSC off: `{"port": null, "clients": [],
  "refused": []}`. Hosted: `Console::osc_clients()`.

## Automix, ducking, audio follows video

- **Automix** (gain sharing): the channels set to it share their level by how loud each
  is — one talking at full level, quiet ones down, two alike −3 dB each, a weight per
  channel for who wins. On with `desk {"automix": true}`; a channel joins with its
  `automix`.
- **Ducking** (4 duckers): while speech on the key channels is over a threshold, the
  target channels (music, a video's sound) go down by a depth, with attack, hold and
  release.
- **Audio follows video**: a channel follows a switcher input and comes up while it is on
  air (down or off when not, with a fade). The switcher is the desk's `afv.switcher`;
  the desk reads its tally messages over a metadata-only connection.

All three act after the fader, so monitor (pre-fader) sends are untouched.

## Built-in effects and graphic EQ

The FX buses have built-in effects — a reverb, a stereo delay (ping-pong too) and a chorus —
so a desk needs no plugins for them; a new desk's FX 1–3 come set to them. An FX bus
takes plugins too (`insert` with `{"fx": N}`), after its built-in effect, EQ and dynamics
and before its fader; with its effect `none`, the plugins are its effect (set them fully
wet: a late block passes the sends on as they came). An FX return goes into the main bus
after its fader unless its `to_main` is off, and the matrix mixes take it as a source
either way. An FX return also has a send into each aux bus (`aux_sends`, 16 places of
`{on, level}`, taken after its fader; `fx {fx: 1, aux_sends: [null, {on: true, level: -6}]}`
puts FX 1 into aux 2 at −6 dB): a reverb in a wedge or an in-ear mix. The main, aux,
matrix and headphone buses have a 31-band graphic EQ (third-octave, ±15 dB) for tuning a
room or the stage monitors.

## Switchers' outputs as inputs

With the machine's IDN Node, every switcher output with sound on the network (the
program, its mixes, Preview, and the switcher's monitor) comes onto two free desk inputs
by itself, named after it (`Switcher Monitor L`/`R`), on no channel: patch it where you
want it (the monitor to the headphones, say). The state's `switcher_inputs` lists them;
`switcher_input` brings one in or takes it off, and one taken off stays off. Route another source
onto one of its inputs and that source is heard there as on any other input; the switcher's output is
then off the desk (not moved to other inputs) until `switcher_input` brings it in again. A channel you patch an input to stays
on the desk until you park it, even while that input is silent or unrouted.

Each switcher output that takes sound (the program, each mix) can take its sound from
the desk (`switcher_feed`): choose a desk bus (Main, a matrix, a group, an aux) and the switcher takes that
mix for it — the stream's mix for the program, another for the lobby.

## Output delays, loudness, recall safes

Each output channel can be delayed up to 500 ms (delay speakers, sound for a late
picture). The main mix's loudness is momentary, short-term and integrated LUFS
(`meters.lufs`, `[M, S, I]`), and the stream bus has a loudness meter of its own
(`meters.stream_lufs`, the same three); `loudness_reset` starts both integrated readings
again. Any other bus strip is metered the same way once its `loudness` is on (`bus {bus: 3,
loudness: true}`, and likewise `group`, `matrix`, `fx`): `meters.bus_lufs` has one place per
bus strip in the order of `bus_late`, `[M, S, I]` where the strip is metered (main and
stream always) and `null` elsewhere; it costs a little CPU per metered bus, so it is off
until asked for. The remaining outputs have peak and RMS meters only (`meters.out`). A channel or bus marked `safe`
keeps its settings through a snapshot recall (a stereo pair as one), and a recall can be
limited to the channels, the buses or the output patch (its `scope`).

## Feedback detection

Each bus strip watches for feedback by its `feedback` setting: `off`, `detect` (a ring
reported: a `feedback` event, "feedback at 2.5 kHz on Monitor 2", and the state's
`feedback`) or `notch` (reported, and a narrow notch placed at it, in a bank of up to six
apart from the bus's EQ). The aux buses detect by default, the rest are off. A ring is a
narrow peak standing well above its neighbours and the spectrum's average, with no
harmonic family (a note's partials, a voice's harmonics), at one frequency for a quarter
of a second, and growing; held notes, chords, speech and noise are not. The analysis runs
on a thread of its own every 43 ms (the clock thread only copies each watched bus's sound
and plays the notches); about 0.35 % of a core per watched bus that is sounding. The
thresholds, the notch depth (9 dB, deepened up to 18 dB while the ring keeps growing),
width (Q 30) and hold (0: until cleared) are the desk's `feedback` settings, kept with the
desk, not snapshots. Notches are never saved; `feedback_clear` lifts them (one bus or
all). `GET /api/v1/feedback` gives the rings and notches alone (spec §M.31).

## Network routes from the desk

`GET /api/v1/routing` (`Console::routing()`; an error without an IDN Node on the machine)
gives the routing matrix as the desk sees it:

```json
{
  "audio": {
    "transmitters": [{"name": "Mixer", "channels": 2, "labels": [], "machine": "HOST",
                      "known": true, "origin": null}],
    "receivers": [{"name": "Mixer", "channels": 64, "labels": [], "app": "idn-mixer",
                   "rx_kind": "desk", "machine": "HOST", "latency_ms": null,
                   "routes": [{"ch": 0, "tx": "STAGE (Box)", "tx_ch": 0,
                               "state": "connecting", "signal": false, "via": null,
                               "cast": null, "transport": null,
                               "playout": null}]}]
  },
  "desk": {"receiver": "Mixer", "transmitter": "Mixer"},
  "network": [{"name": "STAGE (Box)", "channels": 8, "found_by": "site"}]
}
```

`audio` holds this machine's transmitters and receivers (names without the machine's
name; `machine` beside them). `desk` names the desk's own receiver and transmitter among
them. `network` lists the network's sources by their full names, `HOST (name)`;
`channels` is null outside a site, or for a source that isn't on a site machine, and
`found_by` says where each was found: `site` (the site's list has it) or `local_network`
(mDNS; in a site these are the sources its list doesn't have, listed while `mdns_fallback`
is on and received without the site's encryption). A desk
input is free when the desk's receiver has no route on that channel. Once sound comes, a
route says how (`via` `machine` or `network`, `cast`, `transport`), and how
it is played while it plays (`playout`, docs/MEDIA-API.md).

The `route` command changes routes: `{receiver, changes: [{ch, tx, tx_ch}]}`.

- `receiver`: a receiver's name as `audio.receivers` gives it, without the machine's
  name. For the desk's own inputs, `desk.receiver`, exactly as given.
- `tx`: the source's full name, `HOST (name)`: `network[].name` as it is, or
  `machine (name)` for a transmitter on this machine. Empty or left out: the route is
  cleared.
- `ch`, `tx_ch`: channels **from 0** (0 to 255). The `idn-node route` command line counts
  the same channels from 1.
- All changes of one call are made, or none.
- The desk changes only its own routes: any source onto its receiver, and its own
  transmitter onto another receiver of this machine (onto a free channel, or one it
  already feeds). The other routes are the IDN Node's and the Site Manager's.

## Multitrack recording and virtual soundcheck

`record_start` / `record_stop` record each chosen channel's input as
it comes — before any processing — to its own 32-bit float WAV, one folder a recording
(`--recordings DIR`, default `recordings` in the state directory; embedded without one, in the desk program's folder), crash-safe to the
last two seconds. A disk that can't keep up is told by the event and problem `recorder_late`
(the state's `record.lag_s` and `record.dropped_blocks` have the numbers); `record_buffer_s` of
sound (4 s), in at most `record_buffer_mb` of memory (512), can wait for it before any is lost. Sound lost on the way (the desk's clock stalled, the disk too slow) is
written as silence, up to `record_gap_max_s` for one gap (`desk {"record_gap_max_s": 60}`,
1 to 3600 s, from the next recording); a longer one, as after the machine slept, ends the
recording there. So does a write that fails (a full disk, one pulled out). Either way the
state's `record.error` and `record.code` and the event `recorder_failed` (level `error`) say
why, `record.ended` is true, the files hold what came before with their headers true, and
**`record_stop` must be called to close it**: until then the desk keeps it with its last
numbers, and refuses a new `record_start`. A desk doesn't record while it exports, nor export while it
records. Soundcheck plays a recording (or a console's own folder of WAVs) in
place of the live inputs, with play, pause, locate and loop, so a band's mix can be made
from Sunday's recording on Tuesday; any channel can stay live.

## Starters

`starter` sets the desk up for a Spoken service or a Worship band: channel names and
colours, stereo pairs, high-pass filters, compressors, DCAs and mute groups (your patch
and levels stay). Save it as a snapshot once it sounds right.

## API

`GET /api/v1/state[?after=VERSION]` (long poll), `GET /api/v1/meters` (per channel
`[in peak, in RMS, out peak, out RMS, gate GR, comp GR, limiter GR, de-esser GR]`, per output
`[peak, RMS]`, dB, and the loudness in LUFS, EBU R128, of the main mix and of each metered bus), and `GET /api/v1/spectrum?channel=N` (a
channel's spectrum analyser, RTA; up to 4 channels at once). Commands are `POST /api/v1/<command>` with
`X-IDN-Mixer: 1`; settings change by merge patch (arrays element by element, `null` keeps
one):

| Command | Body |
| --- | --- |
| `channel` | `{"n": 3, "fader": -4.5, "pan": -0.3, "delay": 8, "denoise": true, "denoise_kind": "low_delay", "denoise_amount": 80, "mute": false, "eq": [null, {"gain": 3}], "comp": {"on": true}, "sends": [{"on": true, "level": -6}], "mute_groups": [true, null, …]}` |
| `bus` | `{"bus": "main" \| 1–16, "name": "Drummer", "fader": 0, "pre": true, "stereo": false, "mute": false}`; noise suppression on any bus: `{"bus": "stream", "denoise": true, "denoise_kind": "speech" \| "low_delay", "denoise_amount": 100}` |
| `group`, `matrix`, `fx` | the bus fields, addressed by family: `{"group" \| "matrix" \| "fx": N, "name": …, "fader": 0, "mute": false}` (groups 1–8, matrix 1–8, FX 1–8) |
| `mute_group` | `{"group": 1–8, "name": "All band", "on": true}`; membership: `channel` with `"mute_groups": [true, null, …]` |
| `talkback` | `{"channel": 2, "on": true, "level": -10, "main": true, "aux": [true, null, …]}` (push-to-talk via repeated `on`) |
| `dca` | `{"dca": 1–16, "name": "Band", "fader": -6, "mute": false}`; membership: `channel` with `"dca": [true, null, …]` |
| `desk` | `{"automix": true, "duckers": [{"on": true, "keys": [true, null, …], "targets": [null, null, true], "threshold": -40, "depth": -15, "attack": 20, "hold": 300, "release": 800}], "afv": {"on": true, "switcher": "HOST (Switcher)", "off": -144, "fade": 500}}` (§M.12); a channel joins with `channel {"automix": true, "automix_weight": 3, "follows": "Cam 1"}` |
| `fx`, `bus`, `matrix` (effects, GEQ) | `{"fx": 1, "effect": {"kind": "reverb", "size": 0.8, "predelay": 30}}`; `{"bus": "main", "geq": {"on": true, "gains": [0, …, 3, …]}}` (§M.14) |
| `record_start`, `record_stop` | `{"channels": [1, 2, 5] \| null, "name": "Sunday"}` (null: the channels on the desk); both take `"wait": false` (answered without waiting for the disk; `record_finished` tells the stop's end); `GET /api/v1/recordings` lists them (§M.13) |
| `soundcheck` | `{"name": "Sunday" \| null}`; `soundcheck_transport {"action": "play" \| "pause" \| "locate" \| "loop", "seconds": 90, "on": true}`; `soundcheck_live {"n": 3, "live": true}` (a track the recording's `session.json` names whose file isn't there plays silence: the state's `soundcheck.missing`) |
| `soundcheck_loop` | `{"from": 30.0 \| {"marker": 2}, "to": 45.5 \| {"marker": 3}, "speed": 0.75, "on": true}` (a section of the soundcheck's recording looped at 0.5–1.5× with the pitch kept, every track on one timeline; sample-exact turns with a 5 ms crossfade; the same section again changes the speed; `{"on": false}` lets it go, on at 1×; the state's `soundcheck.section`, and `position` in recording time; §M.13) |
| `recording_desk`, `snapshot_from_recording` | `{"recording": "Sunday", "end": false}` (answers `{"desk": …}`, the settings as it started; `end`: as it stopped); `{"recording": "Sunday", "name": "As Sunday", "end": true, "include_iem": false}` saves them as a snapshot (§M.34) |
| `peaks_make` | `{"recording": "Sunday"}` (its tracks' waveform data, in the background; `GET /api/v1/peaks?recording=Sunday&track=1&level=4096` reads it, 16384 pairs at most an answer, `truncated` when there was more) |
| `recording_move` | `{"recording": "Sunday", "to": "library" \| "folder"}` (a finished recording, in the background; it is in the new place whole or not at all, and one cut short by a crash can be moved again) |
| `recording_rename`, `recording_delete` | `{"recording": "Sunday", "name": "Sunday early"}`; `{"recording": "Sunday"}` (a finished recording of the desk's own folder; deleted for good). These and `recording_move` are refused while an export of the recording runs or waits |
| `moves`, `moves_set` | `{"recording": "Sunday", "from": 60.0, "to": 90.0, "channel": 3, "control": "fader"}` (answers `{"rate", "base", "moves": [{"at", "at_s", "set"}], "truncated"}`: the desk's changes while it recorded, from its `moves.jsonl`; works while locked); `{"recording": "Sunday", "changes": [{"at_s": 61.5, "set": {"channels": {"2": {"fader": -6.0}}}}], "replace": {"from": 60.0, "to": 90.0, "channel": 3, "control": "fader"}}` (answers `{"count"}`; refused while it records; §M.35) |
| `moves_play`, `moves_record`, `moves_ignore` | an offline desk's: `{"on": true}` plays the loaded recording's moves as the soundcheck plays and in exports (on when one is loaded); `{"on": true}` writes changes made by hand while it plays into them ("touch"; `false` ends it, answered at once, written after); `{"channel": 3, "control": "fader", "on": true}` leaves a channel or a control to the hand (`{"on": false}`: all played again); the state's `moves` (§M.35) |
| `mix_open`, `mix_store`, `mix_delete` | an offline desk's: `{"name": "podcast"}` opens a mix version of the loaded recording (a file `mix.podcast.jsonl` played over its recorded moves, and where the touch is written; `{}`: the recorded moves again). A version is kept **local** (on this machine only, in the desk's state folder `versions/<recording's id>/`: where a new one starts, never sent to the library) or **library** (with the recording, in its folder: the library's copy for a recording of the media library); one that exists opens where it is, a new one takes `"store": "library"` to start there. `{"recording": "Sunday", "name": "podcast", "to": "library"}` moves one (`mix_store`; refused over another of that name there unless `"replace": true`; the version open goes on in its new place; event `mix_stored`); `{"recording": "Sunday", "name": "podcast"}` deletes one wherever it is. `moves` and `moves_set` take `"version": "podcast"`; a version's change may be `{"at_s": 90.0, "release": ["channels.2.fader"]}`; the state's `moves.store` and the recordings' `mixes` (`{"name", "store"}`) say where each is (§M.36) |
| `edit`, `edit_open`, `edit_get`, `edit_undo`, `edit_redo`, `edit_history`, `edit_copy`, `edit_rename`, `edit_delete`, `edit_store` | an offline desk's edit list of the loaded recording (cuts, moves and fades, its files never changed): `{"name": "podcast"}` opens one the recording has; `{"name": "podcast", "store": "local"}` makes `edit.podcast.json` on this machine when the recording has none (`"library"`: with the recording; answered `{"made": true}`); `{}`: none, as recorded; `{"ops": [{"op": "split", "at_s": 754.0, "lanes": "all"}], "rev": 41}` is one step (answers `{"rev", "changed", "removed", "added", "markers", "places", "description"}`); `{"steps": 1}` undoes or redoes; `{"name"?, "lanes"?, "from_s"?, "to_s"?}` reads a list or a span of it; `{"from": "podcast", "to": "clip"}` copies or renames; `{"name": "clip"}` deletes one (not the one open); `{"name": "podcast", "to": "library"}` moves one with its history between this machine and the recording (`edit_store`; event `edit_stored`). See "Clip editing" below (§M.37) |
| `render`, `render_cancel` | `{"recording": "Sunday", "from": {"marker": 1}, "to": 1800.0, "what": ["main", {"bus": 3}, "stems", "tracks"], "format": "wav" \| "mp3" \| "opus" \| "flac", "loudness": {"lufs": -16, "true_peak": -1}, "fades": {"in_s": 0.5, "out_s": 2}, "name": "Sunday sermon", "tags": {"title": "…"}, "chapters": true, "store": "local" \| "library"}` (a mixdown, faster than real time, into a new folder; `GET /api/v1/render` tells its progress, its `running.cancelling` true once it is given up, until it has ended; events `render_done` / `render_failed`; `store`: `"local"` (default), the desk's exports folder on this machine (refused when that folder is in the media library), or `"library"`, a new folder of the media library's `Exports/`, written there once (hidden until done) with its `export.json`, where the files stay on this campus, the end's `library` saying where (`folder`, `items`), refused without a library and nothing made; a track whose file isn't there is left out, the end's `missing` naming it; a `"library"` field is refused: `store` says where; every file is the range to the sample, whatever the desk's plugins and noise suppression delay; while it runs, changes of the desk and of the recording's edit lists are refused, 409; one a crash cut short is told at the desk's next start, `render_failed` with `interrupted: true` and the `folder` of what was written); `render_cancel {"id": 3}` (§M.33) |
| `endpoint_add` on a mix | `{"name": "Remix", "bus": "main" \| 3}` (an IDN source of the main mix or a mix bus; how an offline desk is given an output on the network) |
| `desk` (recordings) | `{"record_format": "float32" \| "pcm24", "recordings_place": "library" \| "folder", "record_gap_max_s": 60, "record_buffer_s": 4, "record_buffer_mb": 512, "record_late_s": 2, "record_late_clear_s": 30}` (`record_gap_max_s`: the most silence written for one gap, 1 to 3600 s; a longer gap ends the recording; `record_buffer_s`: how much sound can wait for a slow disk, 1 to 30 s, from the next recording, 192 kB of memory a second and channel at 48 kHz; `record_buffer_mb`: the most memory that takes, 16 to 16384 MB, the seconds cut to fit; `record_late_s`: how far the writing may be behind before the problem `recorder_late`, 0.5 to 30 s; `record_late_clear_s`: how long the disk must keep up before that is over, 5 to 3600 s) (§M.34) |
| `player_load` | `{"tracks": ["Song A", "Song B"]}` (track folders in the tracks folder, `--tracks DIR`; `[]` unloads); `GET /api/v1/tracks` lists them; refused while a soundcheck is loaded (§M.32) |
| `player_play`, `player_pause`, `player_stop`, `player_next` | `{"track": "Song B", "section": "Chorus"}` (both optional); `player_stop {"fade_s": 0.05}`; `player_next {}` starts the next track with no gap |
| `player_jump`, `player_loop` | `{"section": "Bridge", "now": false}` (at the next bar line, or at once); `{"section": "Chorus", "on": true}` (the section playing when none is named) |
| `player_count_in` | `{"bars": 2}` (the desk's click on the click role's channel, then play) |
| `player_patch` | `{"role": "click", "channel": 2 \| null}` (kept with the desk); a channel for the ears only: `channel {"n": 2, "iem_only": true}` |
| `copy_channel` | `{"from": 3, "n": 5}` (copies channel 3's processing to 5) |
| `preset_save`, `preset_load` | `{"name": "Lead vocal", "n": 3}`; `preset_delete`: `{"name": …}` |
| `insert` | `{"channel": 3 \| "bus": "main" \| 1–16 \| "stream" \| "headphones" \| "group": 1–8 \| "matrix": 1–8 \| "fx": 1–8, "op": "add", "key": "…"}`; `"op": "remove" \| "move" \| "bypass" \| "sleep"` with `"index"` (and `"to"`, `"on"`, `"when_silent"`: true, false or null) |
| `plugin_set` | `{"channel": 3, "index": 0, "param": 7, "value": 0.5}` (or a bus, as `insert`) |
| `plugin_window` | `{"channel": 3, "index": 0, "open": true, "parent": "x11:ID"}` (or a bus, as `insert`; `open` absent: the other way round; `parent`: `x11:ID` or `hwnd:ID`) |
| `snapshot_save`, `snapshot_recall`, `snapshot_delete` | `{"name": "Sunday"}`; a recall can take `"scope": {"channels": [1, 2], "buses": false, "outputs": false}` (§M.15) |
| `loudness_reset` | `{}` (the integrated loudness starts again) |
| `osc_clients` | `{}`: who is on the OSC port (answers `{"port", "clients", "refused"}`, see OSC above; works while locked) (§M.38) |
| `desk` (OSC) | `{"osc_client_keep_s": 300}` (how long a sender is remembered after its last message, 10 to 86400 s; kept with the desk) (§M.38) |
| `desk` (clock) | `{"behind_ms": 5}` (how late a block may start before the desk counts itself behind, 0.5 to 50 ms; kept with the desk) (§M.39); `{"level_ramp_ms": 2}` (how long a fader, mute, pan, send, trim or bus level takes to a new value changed by hand, 0.5 to 100 ms; kept with the desk); `{"clock_held_max": 3}` (how many times a minute the clock's thread may be run more than a block late before that is a problem, 0 to 600; kept with the desk); `{"clock_restarted_keep_s": 600}` and `{"sound_missing_clear_s": 60}` (how long the problems `clock_restarted`, the clock's thread started again after an error, and `sound_missing`, a source's sound not there in time, stay after the last time: 10 to 86400 s, 5 to 3600 s; kept with the desk) |
| `desk` (plugins) | `{"plugins_run_without_failed": true}` (a strip plays with its other plugins while one can't be loaded; false by default: without any of them); `{"plugins_sleep": true, "plugins_sleep_after_s": 10}` (a silent strip's plugins stop being run after so long, 1–3600 s; on by default); `{"plugins_over_share": 0.5}` (the share of a block one plugin may take before that is counted, 0.05 to 1); all kept with the desk (§M.6) |
| `bus`, `group`, `matrix`, `fx` (feedback) | `{"bus": 2, "feedback": "off" \| "detect" \| "notch"}` (§M.31) |
| `desk` (feedback) | `{"feedback": {"min_level_db": -50, "above_neighbours_db": 15, "above_average_db": 10, "harmonics_db": 25, "rise_db": 3, "persist_ms": 250, "release_ms": 1000, "notch_db": 9, "notch_max_db": 18, "notch_q": 30, "notch_hold_s": 0, "notches": 6}}` |
| `feedback_clear` | `{}` (every bus) or a bus as `insert` names it (`{"bus": 2}`, `{"matrix": 1}`): its notches lifted, its rings ended |
| `denoise_learn` | a strip as `insert` names it and a step: `{"channel": 3, "step": "start" \| "stop" \| "clear"}`, `{"bus": "stream", "step": "start"}`: the room learned for its `low_delay` noise suppression (what is heard between start and stop, at least 0.5 s of sound); `clear`: forgotten |
| `switcher_feed` | `{"name": "HOST (Switcher)", "bus": "matrix:1"}` (`main`, `matrix:N`, `group:N`, `aux:N`; `null`: the switcher's own sound) (§M.18) |
| `switcher_inputs`, `switcher_input` | `{"on": true}`; `{"name": "HOST (Switcher Monitor)", "on": false}` (§M.17) |

### Clip editing (§M.37)

An offline desk cuts, moves and fades the loaded recording through an **edit list**, a
small file `edit.NAME.json` that says which part of which track plays where on the
**timeline** (samples at the recording's rate from 0); the recorded files are never
changed. With a list open the soundcheck plays the timeline (its place, length, locate
and loops on it; an edit is heard within a few blocks), `render` exports through it, and
`GET /api/v1/peaks?…&edit=NAME` answers the timeline's waveform data. A time-stretched
region plays slower or faster with its pitch kept; its peaks are the recorded ones
spread over its length. The recorded mix moves follow the sound: a channel's own controls go with its track's regions, the others (main, buses, groups) with the cut lane's; a mix version made with a list open is on that list's timeline (its first line says `edit`), and moves with the sound when a ripple moves it: every line from the ripple's place on for a ripple of every lane (lines in a span it closes go to the cut, none before 0), a channel's own controls only for a ripple of its track's lane; in both places it may be kept, after each step, undo and redo.

- **Playing:** a track's channel hears, at each timeline place, the region of its lane
  there, with the region's gain and fades; silence where there is none. A region's edge
  with no fade of its own is played with a short fade so a cut doesn't click
  (`desk {"edit_cut_fade_ms": 5}`, 0 to 50; not where the next region goes on exactly
  where this one stops, so a split by itself is not heard).
- **Exports:** `render` is made through the list open on the recording; `"edit": false`
  exports as recorded, `"edit": "NAME"` through another list of the recording (refused
  when it has none). The list is taken as it is when the export is asked for. `from`,
  `to` and the chapters are on the timeline: a recorded marker shows where its part of
  the recording is placed (not at all when it is cut away, twice when used twice) and
  the list's timeline markers are chapters too (`{"marker": "m5"}` names one in `from`
  or `to`). `tracks` exports each lane as edited. The answer, the end and `export.json`
  say `"edit"` (null: as recorded) and `"edit_rev"`.
- **Waveform data:** `GET /api/v1/peaks?recording=…&track=N&edit=NAME` (`Console::peaks`'
  `edit`): the track's peaks on that list's timeline, made from the recorded ones by
  region with the gain and fades applied (accurate to a pair; nothing written), with
  `"edit"` and `"edit_rev"`.

- **Lanes:** one a recorded track, by its number (the manifest's `channel`, as `peaks`
  has it), and the cut lane `"all"`, which carries no sound and maps the
  timeline to recording time for what belongs to no one track. A **region** is a run of a
  lane's own recording placed on the timeline (`in`, `out`: its first sample and the one
  after its last in the lane's recording, `out: null` growing with a recording still being
  made; `at`: its first sample on the timeline). A new list has one region a lane, the
  whole of it, so it plays exactly as recorded.
- **Where it is kept:** a new list is made only where `edit_open` gives `store`: on
  this machine only (`"local"`), in the desk's folder of local versions for the
  recording (`versions/ID/`, `ID` its `session.json`'s `id`, beside its local mix
  versions), or with the
  recording (`"library"`); one kept with the recording (in its folder) is opened there.
  With no `store`, a name the recording hasn't is refused and nothing is made. A name in
  both places is the local one. The recordings list says each recording's `"edits": [{"name", "store"}]`.
  `edit_store {name, to: "library" | "local", replace?}` (`Console::edit_store`) moves a
  list with its history between the two (the one in the other place is the one moved),
  as `mix_store` moves a version: written whole there, then removed where it was;
  refused over one of that name there unless `"replace": true` (the one replaced kept as
  `.bak`); already there, nothing to do. The one open goes on from its new place (the
  state's `edit.store`). Event `edit_stored {recording, name, store}`. Nothing goes to
  the library by itself.
- **One desk edits a list:** the desk that has a list open holds it (an advisory lock on
  `edit.NAME.lock` beside it, let go when the list is closed, another opened, another
  recording loaded or the desk stops; a desk killed holds nothing). Another desk of the
  machine is refused `edit_open`, `edit_rename`, `edit_delete` and `edit_store` of it
  while it is held.
- **One machine edits a library list:** a list kept with the recording that another
  machine has open (the IDN Node marks it beside the list, `edit.NAME.held`) is refused
  the same way ("the edit list NAME is open on MACHINE"), and no list of its name is
  made here meanwhile, even with `"store": "local"` (the list itself may not be in this
  machine's mirror yet). One open here when the mark
  comes (both machines opened it at once, the other first) is closed: event
  `edit_opened {name: null, closed, held_by}`.
- `edit {ops, description?, rev?, gesture?}` (`Console::edit_ops`): the ops all done or
  none, one step of the history. With `rev`, refused when the list's is another (`stale
  (the list's rev is N)`: read it again). Commands that follow each other with one
  `gesture` (a drag's id, to 40 characters) are one step, each in place of the one
  before. Places are samples, or seconds with `_s` after their name (`at_s`).
- `edit_open {name, store?}` (`OfflineConfig::edit`, `--edit NAME`, which open one and
  make none; `store`: where a new list is made, `"local"` (this machine only) or
  `"library"` (with the recording), absent: none is made, the open refused; for a list
  that exists, a `store` that isn't where it is kept is refused: `edit_store` moves it;
  answered `{"made": true}` when made, else `{}`), `edit_get {name?, lanes?,
  from? | from_s?, to? | to_s?}` (works while locked), `edit_undo {steps?}`, `edit_redo
  {steps?}`, `edit_history` (`{"steps": [{n, description, at_ms, ops}], "position"}`;
  works while locked), `edit_copy {from, to}` (the copy on this machine), `edit_rename
  {from, to}`, `edit_delete {name}` (refused for the one open). Loading another recording
  closes the list open. A list opened while the recording was being made has its
  open-ended regions closed at what was recorded when the recording finishes (saved,
  its `rev` the same).
- The state's `edit`: `{name, rev, seconds, can_undo, can_redo, undo, redo, store}`
  (`undo`, `redo`: the descriptions of the steps an undo or a redo would do now). Events
  `edit_changed {edit, rev, changed, removed, added, markers, description, by}` after
  each step, undo and redo, and `edit_opened {name, made?}`. The history keeps the desk's
  `edit_history_max` steps (`desk {"edit_history_max": 500}`, 1 to 10000).

| Op | Does |
| --- | --- |
| `{"op": "split", "at", "lanes", "snap"?, "snap_ms"?, "snap_lane"?}` | Cuts the regions under `at` (`lanes`: `"all"` or track numbers; `"snap": "zero"`: at the nearest zero crossing within `snap_ms`, 5 by default, to 50). |
| `{"op": "trim", "region", "start"?, "end"?, "ripple"?, "snap"?}` | Moves a region's start or end; its sound stays where it is. |
| `{"op": "slip", "region", "by"}` | Moves the sound inside the region, its place kept. |
| `{"op": "stretch", "region", "speed" \| "length" \| "end", "ripple"?}` | Plays a region faster or slower (0.5 to 1.5) with its pitch kept. |
| `{"op": "move", "region", "at" \| "by", "ripple"?}` | Moves a region on the timeline. |
| `{"op": "delete", "region", "ripple"?}`, `{"op": "delete", "from", "to", "lanes", "ripple"?}` | Removes a region, or a range. |
| `{"op": "duplicate", "region", "at", "ripple"?}` | A copy of a region placed at `at`. |
| `{"op": "insert", "lane", "in", "out", "at", "ripple"?}` | A new region from the lane's recording. |
| `{"op": "set", "region", "gain_db"?, "mute"?, "name"?, "colour"?, "fade_in"?, "fade_out"?}` | A region's own values (fades `{"len", "curve": "linear" \| "power" \| "s"}`). |
| `{"op": "crossfade", "left", "right", "len", "curve"?}` | Two touching regions over each other by `len` round their join, with their fades. |
| `{"op": "marker_add", "at", "name", "color"?}`, `marker_set {"marker", …}`, `marker_delete {"marker"}` | Timeline markers (`color`: `#RGB` or `#RRGGBB`; a name to 200 characters, as a recording's marker). |
| `{"op": "region_marker_add", "region", "at", "name"}`, `region_marker_set`, `region_marker_delete` | Markers inside a region (`at` in its own recording). |

A region placed or moved over another of its lane trims what is underneath (the only
overlap is a crossfade); `ripple: true` closes or opens the gap on the same lanes,
`"all"` on every lane. A region of the cut lane given to `trim`, `move`, `delete` or
`duplicate` means its span on every lane.

`GET /api/v1/plugins` lists the plugins on this machine (`key`, `name`, `vendor`,
`format`), and `POST /api/v1/plugins_scan` looks for them again and answers with the list
(not while the desk is locked); `GET /api/v1/plugin_params?channel=N&index=I` (or `bus=B`) a
plugin's parameters (`id`, `name`, `min`, `max`, `default`, `value`, `text`).

## Performance

32 channels with everything on (high-pass, gate, EQ, compressor, four sends, bus
compressors): 0.3–0.4 ms per 2 ms block in a release build on the lab host, about 17% of
one core.

[`examples/desk_bench.rs`](examples/desk_bench.rs) measures it on a machine, at the
machine's default block (`IDN_DESK_BLOCK`):

```
IDN_DESK_BLOCK=32 cargo run --release -p idn-mixer --example desk_bench -- [--flat] [--late-us N] [SECONDS]
```

Each block waits for its due time as the desk's clock thread does, at the priority that thread
asks for; `--flat` runs the blocks without a pause and asks for no priority. Lines that begin
with `#` are remarks; the rest is a table separated by spaces, times in microseconds, `n/a`
where a figure isn't known: `mean_us`, `cpu_pct`, `p99_us`, `worst_us`, `worst_own_us` (the
worst block without the time its thread was ready but not run), `wait_max_us` (the longest such
time, within a block or between two), `over_budget` (blocks longer than their budget),
`late_wakes` (more than `--late-us` late, default 50), `late_max_us`, `allocs` (per block) and,
last, `case`, which may hold spaces. `--help` says the same.

## Next

Up to 64 input channels already (`--channels 64`).
