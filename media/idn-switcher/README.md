# idn-switcher

A video switcher for livestreaming (roadmap R.15), as OBS works: IDN and NDI-Compatible
inputs, files, colours and titles without a fixed limit (each received only while in use),
put into scenes — stacks of up to 16 layers, each shown or hidden with a fade; global
layers (a logo, captions) in every scene — and only scenes on program and preview, with
cut, mix, wipe (left, right, up, down, circle), fade through black, stingers, luma wipes,
a T-bar, fade to black, the stream's sound, an adjustable multiview, and the program out
as an IDN or NDI-Compatible source, to YouTube and other RTMP/SRT services, and to
recordings.

It is an engine first: the `idn_switcher` library (`Switcher::start`, commands, a state
with change events) is what other programs embed. The `idn-switcher` program runs it as
a service with an HTTP/JSON API and a push channel; it has no UI of its own (the
embedding application is the UI). That service is a library too, `service::Service`: the
engine with its saved setup, show, files, streams and recordings. A product that wants those
embeds it instead (HOSTING.md §8).

## Embedding (the library)

`Switcher::start(SwitcherConfig)` returns a running engine. It owns its worker threads (one
per input, plus the compositor) and stops when the `Switcher` is dropped, withdrawing the
source. A full, runnable example is [`examples/switcher_integration.rs`](examples/switcher_integration.rs)
(`cargo run -p idn-switcher --example switcher_integration`).

**Inputs.** `add_input(label, Source) -> io::Result<id>` adds one (no fixed limit);
`remove_input` / `rename_input` take the id. An input is received only while it is in
use (§S.3): in a scene on program, preview or a mix (hidden layers too), on the multiview
while it is drawn (at its tile's size), a stinger or luma pattern, recorded, heard,
soloed, a camera moved over its own connection, or kept active (`keep_active(id, true)`);
a network input disconnects `SwitcherConfig::idle_after` (10 s) after its last use and
connects again when it is used. While the machine's IDN Node or the site's list of sources (the
Site Manager's Discovery Server) is away, and for 5 s after, unused inputs that are connected stay so:
without the Node nothing signs for a new connection, without the list no new name is found (an input
opened again meanwhile tries where its source last was). The state's `inputs[].active` says which
receive.
`Source` is:

- `Source::Network(name)` — an IDN or NDI-Compatible source, `"HOST (name)"` or `"host:port"`.
- `Source::Colour(Ycc)` — a flat colour.
- `Source::Still { path, frame }` — a picture you already hold, as an `Arc<Frame>`, shown
  as-is with no encode/decode: a **static** key (a lower third, a lyric slide), no network.
- `Source::Feed` — a **live** picture your app renders. Add the input, then push each new
  picture with `feed(id, Arc<Frame>)`; the switcher shows the newest, fitted to the program,
  with no network hop. (Publishing an IDN output and adding it as `Source::Network` on
  loopback still works if you'd rather go through the network path.)
- `Source::Delay { input, by_ms }` — another input shown `by_ms` milliseconds late; the
  switcher keeps that input's pictures and shows them delayed, to line a camera up with
  a delayed feed or sound. Each frame shows what that input showed `by_ms` before the frame is
  due, in whole frames: the nearest number of them, one at least (100 ms at 25 a second is 120;
  the state's `inputs[].delay.reached_ms`). Video only. The pictures are kept once, with that
  input, however many delay inputs show it, and cost the delay in frames × a picture, so a long
  delay on a large picture uses real memory (30 s of 1080p60: 7 GiB). There is no limit unless
  you set one, `SwitcherConfig::delay_mb` (or `IDN_SWITCHER_DELAY_MB`): a delay that needs more
  is cut short, and the state says so (`inputs[].delay.cut_short`: `delay_memory`). The input
  that is shown says in `inputs[].delay.needs_mb` what its delays need, and in `needs_short_mb`
  what of that this machine hasn't got free (the problem `delay_needs_memory`; nothing is cut for
  it). Pictures that came on the GPU stay there up to `SwitcherConfig::kept_gpu_mb` (512 MiB for
  each input, or `IDN_SWITCHER_KEPT_GPU_MB`), and up to `SwitcherConfig::kept_gpu_total_mb` for all
  inputs together (a quarter of the GPU's memory, 1024 MiB where that isn't known, or
  `IDN_SWITCHER_KEPT_GPU_TOTAL_MB`; the state's `gpu_kept`); the newest past that are read into this
  machine's memory, with all their bits, as far as the program's frames leave time for it. The
  program's frames come first: one thread reads, at most `SwitcherConfig::kept_gpu_read` percent of
  each frame's time (25, or `IDN_SWITCHER_KEPT_GPU_READ`; 0: none are read) and a third of what the
  frame left over, nothing after a late frame. What was read goes up again when it is shown, a
  whole picture in one frame: in a frame without the time for that (it is measured) the input shows
  the picture before once more (`inputs[].delay.shown_again` counts those frames); where no frame
  has it, one goes up every half second, one of all inputs together: they take turns. Once a frame
  was late for what was read in it or went up, none is read for a while (`kept_gpu_back`: 10 s, up to
  10 minutes where it comes again each time; for what went up never less than twice the longest
  delay, as that shows only a delay later). Where that isn't enough, one in so many of the delayed
  pictures is kept, evenly, each still shown its full delay after it came: `inputs[].delay.one_in`
  (1: all of them), `left_out` (how many weren't kept so far) and the problem `delay_thinned`, until
  the last of them has been shown. A camera's own short picture delay stays whole as long as that
  alone has room: a long delay input of it shows fewer pictures, the camera itself all. Once there
  is room for all of them (a shorter delay, another input gone) all are kept again at once. Give the
  delay more room on the GPU, or a shorter time, to see them all. `inputs[].delay.gpu_over_s` says
  how long an input has kept too much, a problem (`delay_fills_gpu`) after a few seconds, unless
  `delay_thinned` says it already. Where the delayed pictures matter more than the program's frames,
  set `SwitcherConfig::delays_whole` (or `IDN_SWITCHER_DELAYS_WHOLE`): all of them are kept and
  shown, read whatever the frames leave over, on the thread a camera's pictures come on too where
  one thread can't keep up. The limits still hold: where a camera's pictures can't be read from the
  GPU at all, fewer are kept and shown here too, and `delay_thinned` says why. The program's
  frames may then be late, and the camera's pictures come in slower; the late ones are counted (the
  state's `delay_memory.late_frames`) and are a problem, `delay_costs_program`. This setting, the
  three limits and that of a camera's own picture delay (`held_mb`) can be changed while the
  switcher runs, `set_delay_memory(DelayMemory)` or the command `delay_memory`.
- `Source::Title` — text and boxes (a name, a lower third, a caption), set with
  `set_title(id, title::Title)`; see **Titles** below.
- `Source::Slideshow(Slideshow { pictures, every, fade, looped, shuffle })` — pictures one
  after another, read with the loader you give `set_picture_loader`; moved on with
  `slideshow(id, SlideAction::Next | Previous | Goto(n) | Play | Pause)`.

**Control** (each returns `Result<(), String>`): `preview(scene)`, `program(scene)`,
`cut()`, `auto()`, `tbar(0.0..=1.0)`, `transition(Kind, secs)`, `ftb()`,
`scene_layer_visible(scene, layer, on)`, `audio(AudioSource, gain_db, delay_ms)`. Only
scenes go on the buses (an input is refused: put it in a scene). Input ids are one-based.

**State and change events.** The engine keeps a monotonic `version()`. `wait_change(after,
timeout)` blocks until the version passes `after` (or the timeout), so a UI thread
waits-reads-redraws without polling; a running timer's seconds count as changes.
`state_version()` and `wait_state_change()` count only real changes (for a watcher that
saves or publishes the state rather than drawing timers). `state()` is a `serde_json::Value` snapshot (the shape
the program's `GET /api/v1/state` returns); `multiview_jpeg()` is the multiview.

**Scenes** (§S.12). `add_input(label, Source::Scene)` makes a scene — what goes on the
buses (and on the multiview, ISO, triggers), whose picture is its **layers** drawn bottom
to top over a transparent canvas: `scene_items(id, Vec<scene::Item>)` sets them as a
whole, at most 16 — each an input (another scene too: groups and nesting, at most 4 deep,
no loops) or a colour, placed and sized in fractions of the frame, cropped, turned, faded,
blended (normal, add, multiply, screen) and bordered. Each layer has a stable `id` (kept
when the list is sent back with it; a new layer gets a new one), a `name`, a `volunteer`
flag (volunteers may toggle it) and a `fade`: `scene_layer_visible(scene, layer, on)`
shows or hides it, fading. A scene of one full-frame layer passes its input through (the
bus takes the input's own picture, fitted; nothing drawn). A scene keeps an alpha plane,
so a scene of graphics keys cleanly as a layer of another. Scenes are drawn on the GPU when the program is
composited there (one compute pass a scene, `gpu_scene::SceneGpu`; within a step of the
CPU's drawing), else on the CPU (upright items, any blend, quickly; turned items sample by
sample, slow at 2160p); the program keeps them in its state directory.

**Global layers** (§S.5). `set_global_layer(scene::Item, to_scenes)` defines a layer once —
a logo bug, captions — and adds it to every scene made from then on (with `to_scenes`,
to every scene there is too, on top): in each scene it is an ordinary layer (`global:
Some(id)`), moved up or down and shown or hidden there. Set again with its `id`, every
copy takes the change but keeps its place and visibility; `remove_global_layer(id)` takes
it out of every scene. At most 16.

**Multiview** (§S.7). `set_multiview_layout(Some(tiles))` lays it out: tiles
(`multiview::TileSpec`) of program, preview, an input, a scene or a mix, placed in
fractions, with or without a label strip and a tally border; `None`: the default
(preview and program across the top, every input and scene below, growing as there are
more). `multiview_output(on)` sends it as `NAME Multiview` or stops it at run time.
Scenes are drawn there at their tile's size, on the CPU.

**Titles** (§S.16). A title's layers — boxes (colour with alpha, rounded corners) and text
(any installed font, size as a fraction of the frame height, bold/italic, colour, alignment,
wrapping, outline, soft shadow) — placed in fractions of the frame and drawn over a
transparent canvas with cosmic-text (shaping, right-to-left, font fallback; DejaVu Sans
built in for machines with no fonts). Drawn when set (tens of ms), never per frame; keys
as a layer of a scene (a global layer too). `title::render` draws one on its own. `font_families()`
lists the fonts.

**Filters** (§S.17). `set_filters(id, Vec<filter::Item>)` puts a list of filters on an
input — chroma, colour and luma keys, a picture as a mask, colour correction, a `.cube`
LUT, sharpening, scrolling — run in order on each new picture on the input's own thread,
so it is filtered wherever it shows (program, scenes, mixes, ISO). Keys and
masks give it alpha. About 1 ms a filter at 1080p and 3–6 ms at 2160p on the CPU. A picture
that is on the GPU is filtered there, one of 16-bit samples in 16 bits: the same values,
with what lies between two 8-bit levels kept; it stays there, with its alpha
(`IDN_SWITCHER_FILTERS_CPU=1`: all on the CPU).
`filter::Chain` runs a list on a `Frame` of your own.

**Title fields, clocks and timers** (§S.19). A text's `{name}` shows the title's field
`name` (`set_title_fields`, `add_title_field` for a score), `{clock}`, `{clock:12}`, `{date}`,
`{date:long}` the local time and date, `{timer:NAME}` a timer (`timer(name,
TimerAction::…)`: down from a length, up, or down to a time of day; its end fires
`TriggerEvent::TimerEnd`). Picture layers show a logo. Titles with a clock or timer are
drawn again as their text changes. `input_jpeg` previews an input for a designer.

**Titles from data** (§S.20). A title's `data` (a CSV/TSV/JSON/XML file or address, an RSS
feed, a Google Sheets link) fills its `{Column}` placeholders a row at a time, read every
N seconds; `title_row(id, SlideAction)` moves the row (or `advance` moves it by itself).
A file is read only from the switcher's folder or the machine's media folder, and an
address never from this machine itself or a link-local one unless `--local-feeds`
(`SwitcherConfig::data_access` for an embedding program). The service holds every local
file and folder to the same folders plus the recordings folder (below): file inputs, lists,
slideshows, picture layers, filters' files and recordings (§S.17a); network addresses
(`rtsp://`, `srt://`, `http(s)://`, …) are taken as before, `file://` is not.

**PTZ and virtual shots** (§S.21). `set_camera(id, Some(ptz::Control::Network | Visca { … }))`
gives a camera input its control (its own NDI-Compatible or IDN connection, or VISCA over IP/TCP/UDP);
`ptz(id, ptz::Move::…)` moves it (`Move::Focus(speed)` focuses by hand, −1 near … +1 far). A
VISCA camera's replies show in the state's `inputs[].camera`: `"reply": {"state": "ack" | "done" |
"error" | "none", "error": code, "ms": age}` (`done`: a recalled preset reached) and
`"answering": false` once a command went unanswered for its `reply_timeout_ms` (default
1000). `"preset"` is the preset it was last sent to: null once it was moved by hand, or when
it can't be counted on to be there (a command refused or not answered, its connection
lost), and the next cut to a preset then sends it again. `Source::Ptz { camera, preset }` is a preset as an input:
it shows the camera and moves it to the preset from preview (not while the camera is on
air through another input). `Source::Virtual { input, view }` is a shot cut from another
input, moved and zoomed smoothly with `virtual_view(id, View, secs)`.

**Mixes** (§S.15). `add_mix(name, width, height)` adds an independent mix (up to `MIXES`,
four): its own source on the network, of its own size (a vertical 1080×1920 for Shorts),
with its own buses (`mix_program`, `mix_preview`), transition (`mix_transition`, not a
stinger) and `mix_cut` / `mix_auto`, sharing the inputs and scenes and carrying the
stream's sound. `tap_mix(id, f)` hands `f` its frames, to record or stream it. Mixes are
put together on the CPU at their own size (their scenes drawn on the GPU when the program
is), after the program; `remove_mix` ends one. A scene with filters or a picture delay of its
own is drawn at the mix's size too, and filtered and delayed there: what a delay holds back for a
mix is kept for that mix alone (and counted in the state's `gpu_kept`, where
`mixes` has each). One inside another scene
whose filters the GPU doesn't take (there is none, or the mix's width is no multiple of 8) is taken
as the program has it.

**Triggers.** `set_triggers(Vec<Trigger>)` runs actions automatically on events — an input
going on air (`TriggerEvent::OnAir(id)`), a transition finishing (`TransitionEnd`) or a
slideshow that doesn't loop reaching its end (`SlideshowEnd(id)`). Actions are internal
only, no shell: `Program`/`Preview` (a scene)/`Cut`/`Ftb { on }`/`LayerVisible { scene,
layer, on }`/`Slide { input, action }`. A
small watcher thread fires them. On-air triggers that put each other's scenes on air stop
8 deep, said in the log.

**ISO recording.** `tap_input(id, f)` hands `f` that input's picture every program frame
(full size; kept full while tapped), stamped as the program frame, with its own sound, held
back by the input's delays and its frame synchroniser as its pictures are,
on a worker thread of its own; feed the frames to `idn-ffmpeg`'s `Gateway::send` to record
it. `InputTap::set_level` makes it take every second picture or none (its sound and time go on).
Drop the returned `InputTap` to stop. (`TappedFrame::picture` builds such frames.)

**Multi-track sound.** `tap_sound_tracks(&[ids], f)` gives `f` the stream's sound with a
track per chosen input (its own sound, at the latency it would have as the stream's) —
feed it to a gateway set for `1 + n` tracks (`StreamSettings::audio_tracks`), and the
program's pictures with `Gateway::attach_pictures(program_output())`: from the GPU where they
are there, so none is brought into memory for it.

**Program out, in-process.** `program_output()` is the composited program as an
`idn_open_protocol::api::Output`. Tap it (`program_output().tap(|f| …)`) to receive every
composed frame in your process with no network hop; it is also offered on the network.

**GPU.** `SwitcherConfig::gpu` (default on) composites on the GPU when the machine has one,
else on the CPU; `state()["compositor"]` says which, and the program's `--cpu` flag is just
`gpu: false`. By default the compositor opens its own wgpu device (Vulkan/DX12/Metal). If
your app already uses wgpu, keep a single device in the process by handing yours in:
`SwitcherConfig::gpu_device = Some((device, queue))` (clones; the engine composites on it
via `gpu::Gpu::with_device`). That device must be created with storage buffers large enough
for six 2160p pictures (`max_storage_buffer_binding_size` and `max_buffer_size`), plus
`MAPPABLE_PRIMARY_BUFFERS` on an integrated GPU for the no-copy path and `SHADER_F64` for
CPU-exact reconstruction; an unsuitable device falls back to the CPU, with the reason in
`state()["compositor"]`. See [`core/idn-shq-gpu/README.md`](../../core/idn-shq-gpu/README.md) for the
one-device-per-process story and the readback API.

**The GPU late or gone.** The frame clock never waits for the GPU. When the GPU isn't done with
the frame before within `SwitcherConfig::gpu_wait` (`None`, the default: half a frame), this
frame is left out: receivers keep the last picture, the mixes and the state go on, and the
state's `gpu_late_frames` counts it (`late_frames` too). A GPU that does nothing for 2 s, or
fails, is given up: the CPU composes, `compositor` says why (the event and problem
`gpu_failed`), and the GPU is tried again on a thread of its own after
`SwitcherConfig::gpu_retry` (60 s, doubled after each failure up to 30 minutes). Once it is
back it composes, and makes the inputs' SpeedHQ and filters, again; the outputs, the Preview
output and what an input that stayed connected decodes there go on from memory until the
switcher starts again. Filters that fail alone go to the CPU and are tried again by
`IDN_GPU_RETRY_S`.

As the GPU fails the program stays at its last frame until what it shows has come again in
memory, `SwitcherConfig::scene_wait` (500 ms) at most.

**The program without the extra frame.** Composed on the GPU, a frame goes out with the next one,
so that the GPU and the CPU work side by side. With `SwitcherConfig::same_frame` (off;
`IDN_SWITCHER_SAME_FRAME=1`) it is read back in the turn it was composed in, for a GPU that is done
well inside a frame. The frame clock looks for it for `gpu_wait`; not done by then, it goes out a
frame late, with its own stamps, and counts in `gpu_late_frames`. The frames after it go out a
frame late too, until the GPU has been done in time for `SwitcherConfig::same_frame_after` turns in
a row (60): going late shows one picture twice and coming back lets one go, so a GPU at its limit
stays late. Each time it is late again soon after it came back, the turns asked for double, up to
`SwitcherConfig::same_frame_after_most` (10800, 3 minutes at 60 a second); in time for that long, it
is the first number again (the state's `same_frame_late`; those done in time aren't counted). Linear
mixing is then chosen by itself only where it is done well within `gpu_wait`. The setting is for the whole run:
it moves the program's sound with its pictures. The state's `same_frame` says it, and
`program_delay` follows it.

**Receivers that read the program in memory.** They don't hold up the program: each frame goes to
them where the GPU wrote it, and the thread of the first one that takes it reads it, straight into
shared memory where only receivers on this machine want it. One that can't keep up passes pictures
over and goes on with the newest (the state's `receivers_passed_over`; `gpu_ms.read_apart` is
how long a reading takes). An input of your own process that takes the program
(`InputConfig::local`) and has no GPU is served the same way, on its own thread. Four frames at
most wait so (`IDN_SWITCHER_READ_KEPT`, 1 to 16). While a tap of your own takes samples
(`program_output().tap`), and for an HDR program whose samples something takes in this memory,
the frame clock reads each frame itself: none may be left out. The service's recordings and
streams, those with tracks of their own too, take the program from the GPU, an HDR one with all
its bits. `IDN_SWITCHER_RING_READ=0`: the frame clock always reads.

**An HDR program's pictures** go out on a thread of their own, which also makes them HDR where the
GPU didn't (about 20 ms for a 1080p picture on four cores). While it is busy the newest picture
waits, in place of the one before. While the program is recorded or streamed up to four wait
(`IDN_SWITCHER_HDR_WAITING`, 1 to 32), so that one that takes long costs the file nothing; a thread
that can't keep up at all still leaves some out. The state's `hdr_left_out {pictures, recorded,
recorded_ago_s}` counts them, and those missing from a recording or stream are a problem,
`hdr_pictures_missing`.

**The frame clock's priority.** While the GPU composes, the frame clock runs ahead of the
machine's ordinary work and behind its sound (`SwitcherConfig::picture_priority`, on). The
state's `picture_priority` is `raised`, `refused` (the system doesn't allow it: on Linux it
takes an `rtprio` limit as the sound's; the clock then runs as any thread), `normal` (while the
CPU composes) or `off`. `IDN_SWITCHER_PICTURE_PRIORITY=0` turns it off.

**Where scenes are drawn.** With a GPU, the scenes in use are drawn as part of the frame that
shows them, from that frame's pictures, and a virtual shot in one, or with filters of its own, is
cut out there. The state's `scenes_on_clock` says so, and `scenes_left` names the scenes the GPU
doesn't take: those a thread draws ahead of the frames, from the pictures that are there by then.
That thread draws all of them on the CPU, and with `SwitcherConfig::scenes_on_clock` off
(`IDN_SWITCHER_SCENES_ON_CLOCK=0`, to compare). A scene it hasn't drawn yet when it goes on the
program waits for its picture: the program shows what it showed before, for
`SwitcherConfig::scene_wait` (500 ms) at most, and is heard with that. A scene shown only through
a virtual shot or a delay input of it is drawn for those; one inside another shows as on a bus,
with its own filters and picture delay.

**How late the program is by plan.** `planned_delay()`, in the state `program_delay`:
`planned_ms` from the moment a frame is due (its picture and its sound are stamped with that)
until it is handed to the output, a frame while the GPU composes (0 with `same_frame`); `scene_ms`,
how much older a camera is in a scene that was drawn ahead of the frame. Drawing begins half a frame
before the frame, or as much earlier as it takes long (two frames at most): a camera whose picture is
there by then (`inputs[].frame_sync_ms` says how long before) is no older in the scene, and `scene_ms`
is 0; else it is a frame older, or two. It is of the last frame, and 0 too where a source gives its
pictures no time. What sending takes comes after, and is measured by the output.

`prepare_gpu()` (or `prepare_gpu_on(device, queue)` for your own device) compiles the
switcher's shaders ahead of the first start, for an installer or an update to call:
[`docs/HOSTING.md`](../../docs/HOSTING.md) §7.

## Program

```
idn-switcher [--name NAME] [--format 1080p30|1080p60|2160p30|2160p60|WxH@FPS] [--port N]
             [--preview] [--multiview] [--input SOURCE]... [--no-node] [--cpu]
             [--lan-password - | --lan-password-env VAR] [--lan-port N] [--no-lan]
             [--recordings DIR] [--clips-in-process] [--bad-clip N] [--bad-clip-within S]
             [--bad-clip-together S] [--clip-silent S] [--clip-node-away unencrypted|wait]
             [--picture-megapixels N] [--picture-mb N] [--picture-wait S]
             [--open-wait S]
idn-switcher prepare
```

`idn-switcher prepare` (`idn switcher prepare`) starts no switcher: it compiles the
compositor's shaders on this machine's GPU into the driver's cache, prints the GPU and the
time, and ends (status 1 without a usable GPU). Run it once after an install or an update,
as the account the switcher runs as ([`docs/HOSTING.md`](../../docs/HOSTING.md) §7).

Recordings go in the media library on this machine, under its `Recordings`, when there is
one (`recordings_place`, below). Else, or with `recordings_place` set to `folder`, they go in
`Videos/IDN Recordings` in the user's home, or in `--recordings DIR`
(`ServiceConfig::recordings`): a folder on this machine, made when missing, and never the
switcher's own folder or one around it. The machine's Node is told which one it is, for the
site's cloud backup; a folder used before goes on being copied while it is there.

Each file and list input is played by `idn-codec` in a process of its own, so a file whose
decoding crashes never ends the switcher; after 3 crashes within 60 s (`--bad-clip`,
`--bad-clip-within`) it isn't played until it changes or is started by hand. Players of several
inputs that ended within 2 s (`--bad-clip-together`) count once, and the last try is decoded in
software. A player in which nothing gets on for 5 s (`--clip-silent`) hangs and is ended; one that
waits for a slow disk or server doesn't. One that crashes or hangs as it opens the graphics device is
followed by one that decodes in software. One that starts while the machine's IDN Node is away plays
after 2 s and sends to the switcher unencrypted, on 127.0.0.1 only, until the Node is back; with
`--clip-node-away wait` it waits for the Node instead, and its input stands still. The state's
`clip_node_away` says which, and `unencrypted` in the input's `media` entry when it is so.
`--clips-in-process` decodes files in the switcher instead (one copy less of each picture, and
pictures decoded on the GPU stay there). Picture files (stills, slides, titles' pictures, masks) are
read by `idn-codec` too, by the same rules, up to `--picture-megapixels` (120), `--picture-mb` (512)
and `--picture-wait` seconds (20): [`docs/MEDIA-API.md`](../../docs/MEDIA-API.md) §3.

A new input whose file doesn't open within `--open-wait` seconds (5), a share that doesn't answer
say, is added in its place and comes in once its file opens; the commands after it go on.

Each file says when its first picture was (`creation_time`, and a timecode of the time of day), all
from the program's frames, so an editor lines the recordings of a service up by timecode
([`docs/MEDIA-API.md`](../../docs/MEDIA-API.md), "When a recording starts"). The inputs' own recordings
give way first when the machine can't keep up (there too).

The API is on `http://127.0.0.1:29210/api/v1/`. With a password (`echo … |
idn-switcher --lan-password -`, or an environment variable), it is also on the network
at `https://THIS-MACHINE:29211/` behind a login (a self-signed certificate; its
fingerprint is printed at start). On a machine in a site that port also opens without a
password and takes the Site Manager's tokens (`Authorization: Bearer idn1…`, read-only
or full control; spec idn-site-manager.md §SM.3.5); `--no-lan` keeps it closed. On this machine a
request carrying such a token runs as its holder, with its scope. The
saved-destination and Planning Center settings (where the switcher connects, its stored
keys) and `address_whole` need this machine or the network password, never a site token.
Every change is written in `audit.jsonl` in its folder (`GET /api/v1/audit`). The program appears on the network as
`HOST (Switcher)`, the multiview with `--multiview` (or the `multiview` command, at any
time) as `HOST (Switcher Multiview)` (`GET /api/v1/multiview.jpg` either way). With the machine's IDN Node running, inputs and
the program use the site's encryption, and the switcher is a routable receiver named like
the program: route the desk's mix to it in the routing matrix and choose "routed" as its
sound (a route to the program's pair alone changes nothing, though the routes list it as
`ok`: the program's sound stays its own source unless it is "routed", or `take_feed` is
on; the state's `audio.lane.sources` shows each routed sender once its sound is here).

A Node that doesn't answer when the switcher starts is waited for, up to 10 s, before the API
is served. Without one after that the switcher runs, with its API, inputs, files, recordings
and streams, but its outputs (program, preview, multiview, monitor, mixes) take no receiver:
nothing is sent unencrypted, and the state says `waiting_for_node`. Once the Node answers,
the same outputs take the site's encryption and let receivers in, without a restart: ports,
recordings and streams go on, and the outputs' names get the Node's name for the machine.
(When they can't take it, the log says why; it is tried again every minute.) On a machine without a
Node, `--no-node` (or `IDN_NODE=off`) starts at once and sends unencrypted.

Meanwhile the Node is looked for every 5 s; once it is there, the site clock, the routable receiver, the
desks' feeds, the site's tokens and library and the machine's media folder come through it
as if it had been there at the start, and new connections have the site's encryption: new
inputs and files, and inputs not connected yet. What runs is left alone, and the machine's
sound rate comes with the next start. Saved inputs
that couldn't be made without it are tried again at once, and come in where they were.

The start doesn't wait for saved inputs: the API is served whether or not a server answers.
One that isn't here yet (a file not there, a network address or a file of the site's library
that hasn't answered) is among the inputs all the same, with its id, label and place, its
`source` `{"waiting": why}` and a problem `input_not_restored` (none for one that only waits
for its sender, at an address the switcher listens at). Scenes, global layers,
multiview tiles, stingers, luma wipes and the sound name it as any input; it shows nothing
until it comes in there (a luma wipe is a mix meanwhile). It is tried as the start ends and
every 30 s, a file's address given up after `IDN_MEDIA_OPEN_WAIT_S` (10 s; a program of your own:
`idn_ffmpeg::set_address_wait`) each time. Each is
tried by itself, those from the site's library four at once: a long fetch holds up neither
the others nor a setup's load, and ends when its input is removed or the switcher stops. It
can be renamed and removed, and stays saved as it was; a setup's inputs, as it is loaded,
come in the same way.

A Node gone for over 30 s (longer than a restart) puts
the frame clock on its own clock until the Node is back.

**Monitor** (what you hear, as streamed — the mixer's headphones are live, a different
mix): the stream's sound, or preview's input's sound to check the next source, or any
inputs or scenes soloed (a scene: the sound of the layers it shows); a volume and mute of its own; played on a sound card of the switcher's
machine and/or fetched with `GET /api/v1/monitor/listen` (`monitor`, `monitor_solo`).
Meters for each input, the stream and the monitor (`GET /api/v1/meters`).

**On a mixing desk**: the program, each mix, Preview (with its input's sound) and the
monitor (`NAME Monitor`, sound only) announce themselves as a switcher's outputs, so an
`idn-mixer` on the site puts each on two desk inputs by itself. The other way, the desk
can feed the program and each mix a mix of its own (the desk's `switcher_feed`); the
switcher routes it in by itself, and its state shows what it takes. A mix takes its feed
by itself; the program takes its feed when its sound is "routed", or, with `take_feed`
on (`audio`), whenever a desk feeds it (its own source again when the desk stops). A mix
without a feed carries the stream's sound.

**Captions**: send a line (`caption`) and it appears as closed captions in the stream's
and recordings' video (CEA-608 roll-up, what YouTube and players show), clearing after a
few quiet seconds.

**Setups**: save the whole setup by name (inputs, scenes, titles, filters, cameras'
control, mixes, timers, the show) and load another — Sunday, Wednesday, a wedding;
cameras both have stay connected. Every input added is kept across restarts, and so are the
program's transition, stingers, sound and captions' settings (`program.json`); what is on
program and preview is not: the program starts black, but after the restart the switcher
makes itself for a new `format` (within `SwitcherConfig::restart_within`, 60 s) and after a
crash (within `SwitcherConfig::crash_within`, 10 minutes; ending with the program that ran the
switcher, or as that is updated, counts as one; not with `recordings {"back_on_air": false}`). After a crash the streams and recordings that
ran start again too, unless `recordings {"start_again": false}`; one that can't be yet waits,
until `start_again_cancel` or another started by hand in its place. What doesn't come back by
itself is in the state's `was_running`, for the host to ask its user: `put_back` does it,
`put_back_cancel` lets it go. `undo` /
`redo` step back through edits of the setup — inputs added, removed or renamed, titles,
scenes, filters, the show — never the live cuts.

**Show** (a cue list, run of show): each cue fires its actions together on one GO —
the switcher's own (a scene to program, a transition, fade to black, a layer shown,
slideshows, timers, any command), a mixer's scene, a web request (a control app, Companion), an
OSC message — and can follow on by itself after a time. A web request or OSC message never
goes to this machine itself unless the switcher runs with `--local-cue-web`
(`SwitcherConfig::local_cue_web`; a presentation program on the same PC). Back, stand by, fire, save and
load shows by name; a Planning Center service plan becomes the show with your own
personal access token (kept on this machine).

**What is kept** is saved as it changes, each file whole or not at all. One that can't be
written (a full disk) is a problem `state_not_saved` in the state until it is. One that can't be
read at the start (a share not mounted yet) is the same problem, isn't written over, and is taken
once it can be read, beside what was made meanwhile (event `state_unread`).

**Streams that ride out a bad connection** (§S.30): a stream reconnects within seconds;
its bit rate can go down while the upload can't keep up and back up after a good minute
(`"adaptive": true`, never under `floor_mbps`, 1.5 Mbit/s unless set); `"record"` keeps
the stream's own pictures and sound in a file, no second encode, including what a slow
upload had to skip; a `"backup"` ingest (YouTube's or Facebook's backup URL) can go
beside it, each out its own internet connection (`"via"` / `"backup_via"`: the address
this machine has on it). The state gives each stream and recording a health (`ok`,
`warning`, `error`), what it sent over the last two minutes, and why. A trouble that lasts,
its end, and a recording's disk filling up are alerts, in the log and sent on to the Site
Manager, and among the state's `problems` while they last (`stream_trouble`, `disk_low`); a
stream refused by its platform or stopped for good is there as `stream_auth_expired` or
`stream_failed`, with a typed event.

**Starters**: `starter` `{"name": "Sunday service"}` adds a service's titles (a lower
third, a Starting soon countdown, Be right back), its countdown timer and a cue list —
Sunday service or Simple stream — to what you have (the state's `starters` lists them);
add your cameras and slides.

**Screens**: `screen` puts the program, preview, the multiview or a mix full screen on any
display of the switcher's machine — or on the **virtual camera**, a webcam for Zoom, Teams
and browsers — (a projector, a confidence monitor; with no desktop on Linux, a display
connector), each through its own `idn-display`, started again if it stops
(`GET /api/v1/screens` lists them; `screens.json`).

## API

`GET /api/v1/state` returns the state (with `frame_ms`, and the worst frame time and
the worst late start of a frame over the last 10 s, for finding stalls); `?after=VERSION`
waits (up to 20 s) until it changes. `GET /api/v1/multiview.jpg` is the multiview. Over the network, log in first:
`POST /api/v1/login {"password": …}` and keep the cookie. Commands are `POST /api/v1/<command>` with a JSON body and the header
`X-IDN-Switcher: 1`:

| Command | Body |
| --- | --- |
| `add_input` | `{"network": "HOST (name)" or "host:port", "label": …}`, `{"file": "/path/clip.mp4", "loop": true}` (video, sound or a picture) or `{"colour": "#rrggbb"}` or `{"scene": true, "label": …}` (an empty scene) → `{"id": n}` |
| `add_input` (made here) | `{"title": {"layers": [layer, …]}, "label": …}` (a title, §S.16) or `{"slideshow": {"pictures": [files] \| "folder": dir, "every": s, "fade": s, "loop": true, "shuffle": false}, "label": …}` → `{"id": n}` |
| `title` | `{"id": n, "layers": [{"type": "text", "rect": [x, y, w, h], "text": …, "font": "" (default) \| family, "size": 0.05 (of the frame height), "bold", "italic", "colour": "#rrggbb[aa]", "align": "left" \| "centre" \| "right", "valign": "top" \| "middle" \| "bottom", "wrap": true, "line": 1.2, "outline": 0–0.3 (of the size), "outline_colour", "shadow": {"offset": [x, y], "blur", "colour"} \| null, "visible"} \| {"type": "box", "rect", "colour", "radius": 0–0.5}, …]}`: a title's layers, bottom to top, as a whole; `GET /api/v1/fonts` lists the font families. Answers `{"waiting": why}` when its pictures aren't read within `open_wait` (5 s): it changes once they are |
| `add_input` (a list) | `{"list": {"items": [path \| {"path", "seconds"}, …] \| "folder": dir, "seconds": 5, "loop": true, "shuffle": false}, "label": …}` → `{"id": n}`: videos, sound files and pictures one after another as one input (§S.18) |
| `list` | `{"id": n, "action": "next" \| "previous" \| "play" \| "pause" \| "restart" \| "goto", "n": place from 0}` |
| `list_items` | `{"id": n, "items": [path \| {"path", "seconds", "id"}, …]}`: replaces a list's files (the one playing goes on). The state's `media` gives each item an `id`; sent back with it, an item is known again wherever it now is, also when its file is in the list twice (without: by its file, in order). `list.skipped` there (`{id, path, error}`) is the last item that couldn't be played, until it plays or leaves the list. Answers `{"waiting": why}` when its files aren't found within `open_wait` (5 s): they are replaced once they are |
| `filters` | `{"id": n, "filters": [{"type": "chroma_key", "colour": "#00ff00", "similarity": 0.4, "smoothness": 0.08, "spill": 0.1} \| {"type": "colour_key", "colour", "similarity", "smoothness"} \| {"type": "luma_key", "min", "min_smooth", "max", "max_smooth"} \| {"type": "correct", "brightness", "contrast", "gamma", "saturation", "hue", "opacity"} \| {"type": "lut", "file": "….cube", "amount"} \| {"type": "sharpen", "amount"} \| {"type": "mask", "file": picture, "invert"} \| {"type": "scroll", "x", "y"}, …]}` (each with `"on"`): an input's filters, in order, as a whole (§S.17); kept for that input between runs. Saved ones that can't be given back (a LUT file not there) stay saved and are tried again, a `setting_not_restored` problem meanwhile |
| `title_fields` | `{"id": n, "fields": {"name": "value", …}}`: some of a title's fields, live (others kept) |
| `title_field_add` | `{"id": n, "name": "home", "by": 1}` → `{"value": "3"}`: a number added to a field (a score) |
| `add_input` (a stream) | `{"stream": "srt://host:9000" \| "srt://0.0.0.0:9000?mode=listener&passphrase=…" (the encoder calls) \| "rtmp://0.0.0.0:1935/live/KEY" (a server OBS pushes to) \| "rtsp://user:pass@camera/stream" \| "https://…/index.m3u8", "label": …, "channels": 1–8}` → `{"id": n}`: a live stream as an input (§S.22); reconnects by itself. An `rtmp://` server takes a push with its app and key only (a wrong one is refused, five a minute from one address), and an address to listen at without a key is refused; the key crosses the network as it is. An SRT listener's `streamid` is checked by nothing, so one with a `streamid` needs a `passphrase` too (10 to 79 characters); one with neither takes any caller, as `udp://` does. Its sound is stereo (surround mixed down) unless `channels` is 3 or more: then the stream's own channels, unmixed, for receivers of its source; the switcher plays the first two. The state shows its address, and any other input's, list's or title data's, without its password or key (`user:***@`, `token=***`, `rtmp://host/app/***`), and so do the show's cues; an address sent back as shown keeps the password or key it had |
| `add_input` (cameras) | `{"ptz": {"camera": id, "preset": 1–16}}` (a preset as an input) or `{"virtual": {"input": id, "view": {"x": 0.5, "y": 0.5, "zoom": 2}}}` (a shot of an input) → `{"id": n}` (§S.21) |
| `camera` | `{"id": n, "control": "network" \| {"visca": "ip" \| "tcp" \| "udp", "address": "10.0.0.20", "reply_timeout_ms": 1000} \| null}`: how a camera input is moved; kept for that input |
| `ptz` | `{"id": camera or preset input, "move": "drive" \| "zoom" \| "stop" \| "home" \| "autofocus" \| "focus" \| "recall" \| "store", "pan": −1–1, "tilt": −1–1, "speed": …, "preset": 1–16}`; `focus`'s speed −1 near … 1 far, 0 stops |
| `virtual_view` | `{"id": n, "view": {"x", "y", "zoom"}, "seconds": 1.5}`: a shot moved, eased |
| `title_row` | `{"id": n, "action": "next" \| "previous" \| "goto" \| "play" \| "pause" \| "read", "n": row}`: a title's data row (§S.20); a title's data is set with `title` as `"data": {"from": file \| address \| Google Sheets link, "format": "auto", "every": 30, "advance": 0}`; a source with no answer in `SwitcherConfig::data_timeout` (10 s) shows as the title's error and holds up no other |
| `title_template` | `{"name": …, "title": {"layers": […], "fields": {…}}}` keeps a template (`"title": null` removes it); `GET /api/v1/title_templates` lists them |
| `timer` | `{"name": …, "action": "set" \| "start" \| "stop" \| "reset" \| "remove", "mode": "down" \| "up" \| "until", "seconds": 300, "until": "10:30"}`: a timer shown in titles as `{timer:NAME}` (§S.19); `GET /api/v1/input.jpg?id=N&w=960` is an input's picture (a designer's preview) |
| `slideshow` | `{"id": n, "action": "next" \| "previous" \| "play" \| "pause" \| "goto", "n": place from 0}` |
| `scene_items` | `{"id": scene, "items": [{"id": layer id (kept; none: new), "name", "volunteer": false, "fade": 0.5, "global": global layer id \| null, "source": input id \| {"colour": "#rrggbb"}, "rect": [x, y, w, h], "crop": [x0, y0, x1, y1], "rotation": deg, "opacity": 0–1, "blend": "normal" \| "add" \| "multiply" \| "screen", "border": px, "border_colour": "#rrggbb", "radius": 0–0.5 (of the shorter side), "key": "alpha" \| "none", "visible": true, "volume_db", "muted"}, …]}`: a scene's layers, bottom to top, as a whole, at most 16 (fractions of the frame); the inputs must be here, but a layer the scene has may stay, sent with its `id`, when its input was removed; `scene_item_sound` `{"id": scene, "layer": id \| "item": place, "volume_db", "muted"}` |
| `media` | `{"id": n, "action": "play" \| "pause" \| "seek" \| "restart", "position": s}` (file inputs; restart: from the start, playing) |
| `remove_input`, `rename_input` | `{"id": n}`, `{"id": n, "label": …}` (labels may repeat: what is saved for an input is its own, not its label's; a command that names an input by label takes the first) |
| `input_delay` | `{"id": n, "picture_ms": 0…2000, "sound_ms": −500…2000}` (one not given stays): that input's delays, for lip sync. `picture_ms`: its pictures are shown that much later wherever it shows, and its own sound goes with them (a source faster than the others). `sound_ms`: its own sound that much later than its picture (a feed whose sound runs ahead); below zero its picture waits that much longer instead. Held pictures take memory: about 0.5 GB for 2 s of 1080p60, four times that at 4K. The state's `inputs[].delay {picture_ms, sound_ms, held, held_mb, held_mb_most, delay_mb_most, hold_ms, reached_ms, cut_short}` (`cut_short`: `pictures` or `memory` while the most an input may hold, 300 pictures or `held_mb` (`delay_memory`; `SwitcherConfig::held_mb`, else `IDN_SWITCHER_HELD_MB`) per input, cuts its hold short; a `delay_short` problem too). A delay input's pictures are kept, and counted in `held`, with the input it shows, beside that limit; its own `hold_ms`, `reached_ms` and `cut_short` (`delay_memory`: `SwitcherConfig::delay_mb`) are its delay's. Also in `delay`: `needs_mb`, `needs_short_mb` (a `delay_needs_memory` problem while not null), `gpu_mb`, `gpu_mb_most`, `brought_down`, `gpu_stuck`, `gpu_over_s`, `one_in` (a `delay_thinned` problem while more than 1), `left_out`, `shown_again` (above, `Source::Delay`). Kept for that input (`audio-offsets.json`) and in setups |
| `input_fields` | `{"id": n, "deinterlace": "auto" \| "off" \| "on", "order": "auto" \| "top" \| "bottom"}` (one not given stays): how that input's interlaced pictures are taken. `auto`: deinterlaced when its source says they are interlaced; `on` for a source that is and doesn't say so. One picture a frame comes out: the first field, the other's lines rebuilt where the picture moved, on the input's own thread, before its colours, filters and scaling. `order`: the field taken first (`auto`: top; a source can't say otherwise). A picture kept on the GPU is read back for it. The state's `inputs[].fields {deinterlace, order, interlaced, deinterlaced}`. Kept for that input (`input-fields.json`) and in setups |
| `clock` | `{"follow": "auto" \| "own", "frame_sync": true \| false}` (one at least; one not given stays): what the frame clock follows: `auto`, the site's time while the machine's site clock is usable (frames at the same moments and rate on every machine of the site), or `own`, this machine's clock (also with the Node's clock off: its stand-in, the machine's own time, is not the site's). A change of the setting is taken up by the next frame; the site's time within about a second of the machine's site clock being usable (it is looked at once a second). `frame_sync` (on unless set off): the frame synchroniser: an input on the site clock at the program's rate has its pictures placed by their own site time, each shown in a frame of its own a fixed number of frames later, so none is shown twice or passed over when they come right at the frame clock's moments; pictures that came later than the rest move it a frame back at once, and once all have been early enough for 10 s it moves forward again (`SwitcherConfig::frame_sync_back`; twice as long after each relapse, 10 minutes at most; each change shows one picture twice or passes one over) (`inputs[].frame_sync_ms`: how long after the last picture came its frame was due, 0 while off); the input's own sound is placed with them (`inputs[].frame_sync_sound_ms`: about how much of its wait is for that, on top of what the sound waits anyway, so mostly far less than `frame_sync_ms`). An input of another rate than the program's (59.94 in 60, 24 in 60, 60 in 50), on whatever clock, has its pictures repeated or passed over evenly, by their times (one in a thousand for 59.94 in 60), each shown one to two frames after it came: `inputs[].rate {placed, repeated, dropped}`; with `frame_sync` off its pictures are taken as they come. Kept (`clock.json`). The state's `clock` (the setting in force: `own` also while `IDN_SWITCHER_CLOCK=own` holds it there), `clock_source` (`site` or `own`, what it follows now) and `frame_sync` |
| `delay_memory` | `{"whole": true \| false, "held_mb", "delay_mb", "gpu_mb", "gpu_total_mb"}` (one at least; one not given stays): the memory delayed pictures may take, MiB, and who pays where it isn't enough; in force at once. `held_mb`: what each input's pictures held for its own picture delay (`input_delay`) may take (`SwitcherConfig::held_mb`, 2048 unless set; never more than 300 pictures), 64 to this machine's memory. `delay_mb`: what each input's pictures kept for its delay inputs may take in all (`SwitcherConfig::delay_mb`), 64 to this machine's memory. `gpu_mb`, `gpu_total_mb`: what of an input's delayed pictures stays on the GPU, and of all inputs' together (`kept_gpu_mb`, `kept_gpu_total_mb`), 64 to three quarters of the GPU's memory (of this machine's whole memory where the GPU's isn't known). 0: as the switcher was started. A figure out of its range is refused, and nothing of the command taken. With more room an input that showed fewer pictures keeps all again; with less, what is too much is read from the GPU, or fewer are kept. `whole` (off unless set): off, the program keeps its frames and a delay shows fewer pictures; on, every delayed picture is shown, and the program's frames may be late for it. Kept (`delay-memory.json`). The state's `delay_memory` has what is in force, `set` (the figures set here), `lowest_mb`, `highest_mb` and `gpu_highest_mb`, `late_frames` and `late_ago_s` |
| `mdns_fallback` | `{"on": true \| false \| null}`: whether a source whose name the site's Discovery Server doesn't have is looked for on the local network (mDNS) as well, without the site's encryption (null: as the switcher was started, `SwitcherConfig::mdns_fallback`, on by default). From each input's next look-up; one that receives is left alone. Kept in `network.json`. The state's `mdns_fallback`, and `inputs[].found_by` (`site` or `local_network`) |
| `preview`, `program` | `{"id": scene}` (only scenes; an input is refused) |
| `scene_layer_visible` | `{"scene": id or label, "layer": layer id, "on": true}`: shows or hides one layer, fading over its `fade`; live, not undone |
| `global_layer` | `{"layer": {layer object; "id" to change one}, "add_to_scenes": false}` → `{"id": n}`; `global_layer_remove` `{"id": n}` (§S.5; an undo brings it back in its scenes) |
| `publish_program` | `{"on": true \| false}`: the program announced on the network, or taken out of source lists; not kept: set `SwitcherConfig::publish_program` for the start |
| `compositor_chroma` | `{"setting": "auto" \| "422" \| "420", "graphics_422": false, "hold_s": 0–60}`, each optional (§S.2a): the chroma the program is composited in; kept |
| `compositor_mixing` | `{"setting": "auto" \| "linear" \| "coded", "knee": 0–1, "peak_nits": 203–10000}`, each optional (§S.9): how the GPU mixes the program, on its coded samples or in linear light; kept. `auto` (the default): linear where a trial at the start shows that the GPU keeps up. What a transition looks like never changes on air: another way of mixing waits until nothing is on the program (no scene on it, or faded to black). `knee` and `peak_nits` (1 and 1000 unless set) bend light above the SDR white under it, an HDR source's on an SDR program and an HDR program's in its SDR copy; taken by the next frame. The state's `mixing` has the settings, `mode` and `why`, `waiting` (a mode that waits), `trial_ms` of `limit_ms`, `switches`, `changed_on_air` and `cpu_frames` |
| `keep_active` | `{"id": n, "on": true}`: received while not in use (kept for that input) |
| `multiview_layout` | `{"tiles": [{"kind": "program" \| "preview" \| "input" \| "scene" \| "mix", "id": n, "rect": [x, y, w, h], "label": true, "tally": true}, …] \| null}` (null: the default); `multiview` `{"output": true}` sends it or not |
| `cut`, `auto`, `ftb` | `{}` |
| `tbar` | `{"position": 0.0–1.0}` (1.0 completes) |
| `transition` | `{"kind": "mix" \| "fade" \| "cut" \| "wipe-left\|right\|up\|down\|circle", "duration": s, "soft": 0–0.2}`; `{"kind": "luma", "pattern": id, "soft": 0–1, "invert": bool}` wipes by a greyscale picture input; `"stinger-1"`…`"stinger-8"` runs that stinger |
| `stinger` | `{"n": 1–8, "input": id, "duration": s, "cut": s}` (`"input": null` empties it): a clip (a file with alpha) keyed over the bus for `duration`, program and preview swapping at `cut`; a file clip plays from its start each time |
| `format` | `{"format": "1080p60"}` (`1080p30`, `1080p60`, `2160p30`, `2160p60`, `WxH@FPS`): the program format, refused while anything streams or records; kept (`format.json`) for the next start without `--format`; under the IDN Node the switcher starts again in it at once (`{"restart": true}`), what was on program and preview back on them, run by hand, or in a program of your own, `{"restart_needed": true}` and the state's `format_next` (such a program reads it with `service::saved_format` before its next `start`); `{"restart": false}`: it is the format running |
| `add_mix` | `{"name": …, "format": "1080x1920"}` (or `"width"`, `"height"`) → `{"id": n}`: an independent mix, its own source on the network (at most 4). A size only: a mix runs at the program's rate |
| `remove_mix` | `{"mix": id}` |
| `mix_program`, `mix_preview` | `{"mix": id, "id": scene}` |
| `mix_cut`, `mix_auto` | `{"mix": id}` |
| `mix_transition` | `{"mix": id, "kind": …, "duration": s, …}` as `transition` (no stingers) |
| `audio` | `{"source": "program" \| "routed" \| "none" \| {"input": id} \| {"card": DEVICE or null, "first": 1…}, "gain_db": dB, "delay_ms": 0…2000, "denoise": false, "net_wait": "auto", "net_wait_ms": 20}`; `delay_ms`: sound that comes without pictures (a desk's mix, a card) is held back that long to meet the pictures, the same whichever input shows; what a desk's own processing already has its sound late is taken off it (`audio.desk_sound` in the state); an input's own sound is not held by it (`input_delay`); a change of the sound's source, by a cut too, leaves no gap: the old one plays until the new one is ready (0.1 to 0.2 s, `IDN_SWITCHER_SOUND_WAIT_MS` at most, 500, beside the new one's delay), then they crossfade over 10 ms (a card: its inputs `first` and the next as left and right, a mono card's one on both; `GET /api/v1/cards` lists them; `denoise`: noise suppression on the stream's sound, built in — adds 20 ms, kept in sync); `net_wait` and `net_wait_ms` (given without `source` too): how long a source's network is waited for: `auto` (the default) as long as it needs, `ceiling` no longer than `net_wait_ms`, `fixed` always exactly that (0 to 1000 ms); sound that comes later is missing; `net_safety_pct` (given without `source` too; 0 to 50, default 5): how much is waited on top of the delay a source's connection itself needs, in percent of that, never less than 0.3 ms, so a single block later than the rest is heard (0: the 0.3 ms alone; a `fixed` wait has those alone, and a `ceiling` holds for both together) |
| `caption`, `captions` | `{"text": "Please stand"}`; `{"on": true, "clear_after": 6}` (§S.29) |
| `setup_save`, `setup_load`, `setup_delete` | `{"name": "Sunday"}` (§S.28): a setup keeps the inputs, scenes, titles, slideshows, filters, cameras' control, the inputs' sound offsets, mixes (with their transitions), timers and the show, the global layers, the multiview, the inputs kept active, and the program's transition and the 8 stingers; a setup saved before these had them leaves them as they are. `setup_load` answers `{"missing": [{"part", "name", "error", "waiting"}]}`: what isn't here as the setup has it (`waiting`: it comes by itself once it can) |
| `undo`, `redo` | `{}` → `{"done": "renaming Cam 2"}` |
| `cue_go`, `cue_back`, `cue_standby`, `cue_fire` | `{}`; `{"n": 3}` (§S.27). `cue_go`, `cue_back` and `cue_fire` answer `errors`, what failed of the cue's actions, with `ok` true; the state's `show.error` keeps it until the cue fires again, is changed or is removed |
| `show_set`, `show_new`, `show_save`, `show_load`, `show_delete` | `{"show": {"name", "cues": [{"name", "notes", "kind", "length", "follow", "actions": [{"do": "switcher", "command": "program", "body": {"id": "Pulpit"}}, {"do": "mixer", "url": "http://127.0.0.1:29214", "snapshot": "Speech"}, {"do": "http", "method": "POST", "url": "…", "body": "…"}, {"do": "osc", "to": "host:port", "path": "/go", "args": [1]}]}]}}`; `{"name": "Sunday"}`. A `command` there isn't is refused. `show_load` answers `left_out`, what this version can't read of the show |
| `pco_login`, `pco_logout`, `pco_plans`, `pco_import` | `{"app_id", "secret"}`; `{}`; `{}` → `{"plans": […]}`; `{"service_type", "plan"}` (Planning Center) |
| `last_stage` | `{"on": true, "ceiling": -1, "look_ahead_ms": 1, "release": 120}`, each optional: nothing leaves the outputs with sound above the ceiling, dBFS (−24 to 0); look-ahead 0 to 10 ms, release 10 to 2000 ms. A value out of range is refused; kept over a restart |
| `monitor` | `{"preview": false, "solo": [ids], "volume_db": 0, "mute": false, "card": DEVICE ("" the default) or null}`, each optional (§S.24); `monitor_solo` `{"input": id, "on": true}`; `GET /api/v1/meters` the levels; `GET /api/v1/monitor/listen?from=N` the monitor's sound (16-bit stereo at the switcher's rate, its `X-IDN-Rate` header, after an 8-byte frame number) |
| `stream_add` | `{"url": "rtmp://…" \| "rtmps://…" \| "srt://…"}` or `{"file": "….mp4" \| "….mkv", "split_s": 0, "split_mb": 0}` → `{"id": n}` (both given are refused), for a recording also `"file"` and `"place"`, with `"record"` the `"recording"` and with `"backup"` the `"backup"` made beside it (a file recording with `split_s`/`split_mb` set is cut into parts `name-2.mp4`, `name-3.mp4`, … every N seconds and/or MB, each starting at a keyframe; a number whose file is there already is passed over) `"tracks": [input ids]` on a file records the program with extra sound tracks — track 1 the stream's sound, then each input's own sound, lined up (its own encoder; up to 7; not with `"mix"`); `"mix": id` streams or records that mix instead of the program; `"size": "1280x720"` (each side even, 64 to 8192), `"codec": "h264"\|"hevc"\|"av1"`, `"video_mbps"` its own picture size, codec and rate. A key it doesn't take is refused, named (`` unknown field `width`: give the picture size as "size": "1280x720" ``); `destination_save` checks its `body` the same way |
| `recordings` | `{"recordings_place": "library" \| "folder", "timecode": "time_of_day" \| "utc", "iso_gives_way": true, "iso_gives_way_after_s": 2, "iso_back_after_s": 20, "own_encoder": false, "start_again": true, "back_on_air": true}`, each optional → `{"recordings_place", "recordings_dir", "recordings"}`. `recordings_place`, where new recordings go: the media library on this machine while there is one, or always the switcher's own folder. `timecode`, what the files' timecode counts: this machine's local time, or UTC. `iso_gives_way`: the inputs' own recordings take every second picture, then none, while the program's outputs, streams and recordings can't keep up (after that many seconds a step; back a step after so many seconds without trouble). `own_encoder`: a recording has an encoder of its own with settings made for a file, not the streams' encode (not set: the site's `gateway.recording_own_encoder`, else false). `start_again`: the streams and recordings that run start again by themselves after a crash, a recording in a new file. `back_on_air`: so does what was on air. `GET /api/v1/recordings` lists those in both |
| `stream_pause` | `{"id": n, "paused": true \| false}`: pauses or resumes a recording (the program's, an ISO or a tracks one) — one file, the paused part simply not in it; a stream is refused, and an id not in `streams` |
| `stream_remove` | `{"id": n}` (refused when `streams` hasn't it): ended; a recording whose file couldn't be finished (a full disk) comes back in `streams` as `failed`, with a `stream_failed` event, until removed again |
| `start_again_cancel` | `{"waiting": n}`: one stream or recording that ran before a crash and waits to be started again isn't any more; the others still are. `n` is the `waiting` of its problem `start_again_failed` in the state |
| `put_back` | `{"on_air": true, "runs": [n]}`, each optional → `{"on_air", "waiting": [n]}`: what the state's `was_running` lists (what was on air and ran before a crash and isn't brought back by itself) is, as it would have been by itself; without fields all of it. `on_air` true: what was on air; `runs`: those, by their `run`; `on_air` false alone: all the streams and recordings. The rest stays listed. Refused when nothing is listed, or what is named isn't |
| `put_back_cancel` | `{}`: what `was_running` lists is let go; with `on_air` or `runs`, as for `put_back`, a part of it |
| `iso_add` | `{"input": id, "file": "cam1.mp4" \| "….mkv", "split_s": 0, "split_mb": 0}` → `{"id": n, "file": path, "place": "library" \| "folder"}`: records one input on its own (ISO) beside the program — its own encoder and file, a picture every program frame with the program's stamps so it lines up in an editor, with its own sound; listed with the streams (`"iso": input`), stopped with `stream_remove` |
| `address_whole` | one of `{"input": id or label}`, `{"destination": id}`, `{"stream": id}`, `{"cue": n}` (from 1) or `{"template": name}`, with `"at"` where it has several addresses → `{"address": "rtmp://0.0.0.0/app/KEY"}`: an address the state shows masked, whole, for someone to type into an encoder. `at` is its JSON pointer: in an input as the state lays it out (`/source/title/data/from`, `/source/slideshow/pictures/0`, `/filters/0/file`) with what plays into it under `/media` (`/media/stream/url`, `/media/path`, `/media/list/items/2/path`); in a destination `/url` or `/backup`; in a cue `/actions/0/body/url`; in a template `/data/from`. Without `at`, the one masked address there; with several, an error that lists where they are. An administrator's: this machine, the hosting program or the switcher's password; a site token is refused (403), and a cue can't run it. The audit says who asked and for which, never the address |

Companion (Stream Deck) can send these with its generic HTTP module.

## Performance

The program is composited on the GPU where there is one (Vulkan, DX12 or Metal through
wgpu; `compositor` in the state says which), else, or with `--cpu`, on the CPU. They make
the same picture (to the bit, but for scaled pictures and a circle wipe's soft edge,
within a step). On the GPU each frame comes out a frame (one period) later, its sound
with it: the GPU makes one frame while the next one's pictures go up and the last one
comes down.

That way of mixing works on the samples as they are coded. The GPU compositor has another
(`gpu::Gpu::mixing`, `gpu::Mixing::Linear`), which works on light: half of white and black in a
dissolve is half the light (Y 180, not 126), a soft edge or a scaled picture has no dark fringe,
and a picture above 8 bits on the same GPU is mixed with all its bits. Each new picture is made
light once, all layers are mixed once, and every picture that goes out is made from that mix: the
8-bit program (dithered), and an HDR program's 16-bit picture with its SDR copy. A picture shown at
its own size with nothing over it comes out as it went in, in either way. It takes more of the GPU
and of its memory (8 bytes for each pixel of each picture shown and of the program: 66 MB each at
2160p).

The switcher chooses between the two itself (`--mixing`, `SwitcherConfig::mixing`,
`compositor_mixing`). Unless it is told which, it makes a few dissolves of the program's size in
linear light before its first frame: linear when the middle one takes no more than 0.6 of a frame's
time (`MixingPrefs::share`), else coded. The start takes that much longer, and the time the shaders
take to compile once for each driver. Later it goes back to coded when the GPU falls behind (30
frames left out in a row, or as many more among others, `late_run`), and stays there until the
setting is given again or it starts again. Every change waits until nothing is on the program: a
dissolve doesn't change its look on air. Only when the GPU fails does it change at once, as the CPU
mixes coded samples only: the state (`mixing.changed_on_air`) and the event `mixing_changed` say so,
and linear mixing comes back, on a GPU that works again, once nothing is on the program. A `Gpu` of
its own starts with `Coded`.

While the mix is linear, the inputs ask their sources for all their bits, and a picture above 8 bits
or in HDR goes into the program with all of them (`Frame::original`); its 8-bit copy is for the
multiview, the scenes' own drawing, the mixes and the preview, which work on 8 bits and coded samples
as before.

An HDR program stays on the GPU at 16 bits, mixed either way, for recordings, streams and receivers
to take there; it is read back while something takes its samples in memory (a receiver over the network
whose SpeedHQ isn't encoded on the GPU). On coded samples it takes one pass more to be a picture there:
only while something takes it there, and it is read back while nothing does. One that the CPU makes HDR
(its pictures are more than the GPU's buffers take) goes out from memory; the log says so.

A mix plus two full-frame keys and two pictures in picture, every picture
new each frame, on the lab host (Ryzen 7 6800H with its Radeon 680M):

| | 1080p | 2160p |
| --- | --- | --- |
| CPU (8 threads) | 8.7 ms | 32 ms |
| GPU | 4.0 ms | 11.7 ms (worst 15) |

so 2160p60 (16.7 ms a frame) needs the GPU, and 1080p60 and 2160p30 run on either:
`cargo run --release -p idn-switcher --example compose_bench`.

## Next

Hardware encoding of the streams from the GPU's picture, and the program sent to IDN
inputs without bringing it back to the CPU.
