//! The switcher's state (`GET /api/v1/state`), declared: typed down to the parts a UI
//! reads most (inputs and their sources, scenes' layers, buses, transitions, mixes,
//! streams, problems), the rest a JSON value as the engine and the service make it.
//! Its schema is `GET /api/v1/state_schema`; a test reads a state into [`SwitcherState`]
//! and back and checks nothing was left out.
//!
//! The types read a state as the API sends it (`serde_json::from_value`), and keep working
//! when keys are added: an unknown key is skipped.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The switcher's state.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SwitcherState {
    /// Moves with every change (the engine's, the show's and undo's).
    pub version: u64,
    pub name: String,
    /// The output format.
    pub format: Format,
    /// The format from the next start (`format`), when another; null otherwise.
    pub format_next: Option<String>,
    /// The inputs: scenes, sources, colours, pictures, titles, …
    pub inputs: Vec<Input>,
    /// The scenes on program and preview (input ids; null: nothing).
    pub program: Option<u32>,
    pub preview: Option<u32>,
    /// The next transition.
    pub transition: Transition,
    /// Fade to black.
    pub ftb: Ftb,
    /// Layers placed in scenes and changed together (the OBS model): their definitions.
    pub global_layers: Vec<Layer>,
    /// The other mixes, each with its own buses (or following the program's).
    pub mixes: Vec<Mix>,
    pub multiview: Multiview,
    pub monitor: Monitor,
    /// The sound: its source, buses, inputs heard, delay, the desk link, how the making of it
    /// does (`lane`) and `last_stage {on, ceiling, look_ahead_ms, release}`.
    pub audio: Value,
    pub captions: Captions,
    /// The stinger slots (1–8; null: empty).
    pub stingers: Vec<Option<Stinger>>,
    pub timers: Vec<Value>,
    /// Triggers (an event and the action it runs).
    pub triggers: Vec<Value>,
    /// Sources on the network an input can take.
    pub network_sources: Vec<NetworkSource>,
    /// IDN Data's feeds, for a title's data (§S.20).
    pub data_feeds: Vec<Value>,
    /// The desks' feeds taken (§S.26), by this switcher's output.
    pub feeds: Vec<Feed>,
    pub receivers: u64,
    /// The program's pictures its receivers passed over, being behind, since the start.
    #[serde(default)]
    pub receivers_passed_over: PassedOver,
    /// Blocks of the program's sound that its receivers didn't get, since the start, counted for
    /// each receiver: it was behind, or this machine can't send to all of them in time.
    #[serde(default)]
    pub receivers_sound_lost: u64,
    /// How many threads send the program's sound now: one, and more while that has too much to do.
    #[serde(default)]
    pub sound_threads: u64,
    /// Those of the program's receivers that had no time for some of its pictures, by their own
    /// reports (about once a second).
    #[serde(default)]
    pub receivers_late: Vec<ReceiverLate>,
    /// The program announced on the network (§S.2).
    pub published: bool,
    /// How frames are composed: `gpu` or `cpu`.
    pub compositor: String,
    /// The HDR path in use.
    pub hdr_path: String,
    /// An HDR program's pictures left out on the way to its outputs.
    #[serde(default)]
    pub hdr_left_out: HdrLeftOut,
    /// The compositor's chroma (§S.2a): its setting, the mode in use and why.
    pub chroma: Chroma,
    /// How the program is mixed (§S.9): its settings, the mode in use and why.
    pub mixing: Mixing,
    /// A frame's time, and its worst over 10 s, ms; its parts; the GPU's (there `read_apart`:
    /// how long a receiver's thread took to read the program, no part of the frame;
    /// null while none reads it).
    pub frame_ms: f64,
    pub frame_ms_worst_10s: f64,
    pub frame_parts_ms: Value,
    pub gpu_ms: Value,
    pub scene_gpu_ms: Value,
    /// The scenes in use are drawn on the GPU as part of the frames that show them; and those
    /// (their ids) left all the same to the thread that draws them ahead of the frames, the GPU
    /// not taking them. Off: that thread draws all of them.
    #[serde(default)]
    pub scenes_on_clock: bool,
    #[serde(default)]
    pub scenes_left: Vec<u32>,
    /// How late the program's pictures are by the switcher's own plan.
    #[serde(default)]
    pub program_delay: ProgramDelay,
    /// A frame composed on the GPU goes out in the turn it was composed in, not with the next
    /// (`SwitcherConfig::same_frame`, for the whole run).
    #[serde(default)]
    pub same_frame: bool,
    /// With that: the frames go out a turn late for now, the GPU not having been done with one in
    /// its own turn; back once it has been in time for a while
    /// (`SwitcherConfig::same_frame_after`).
    #[serde(default)]
    pub same_frame_late: bool,
    /// What the inputs keep on the GPU; null: a build without a GPU's code.
    #[serde(default)]
    pub gpu_kept: Option<GpuKept>,
    /// How much memory delayed pictures may take, and who pays where it isn't enough
    /// (`delay_memory`).
    #[serde(default)]
    pub delay_memory: DelayMemory,
    pub late_frames: u64,
    /// Of those, the frames left out because the GPU was still busy with the one before
    /// (receivers keep the last picture); with `same_frame` those too that it wasn't done with
    /// in their own turn.
    #[serde(default)]
    pub gpu_late_frames: u64,
    /// The thread that makes the program's pictures ahead of the machine's ordinary work:
    /// `raised`, `refused` (no right to it), `normal` (the CPU composes) or `off` (set so).
    #[serde(default)]
    pub picture_priority: String,
    /// The preview output's frames not sent since the start: the one before was still being
    /// made.
    #[serde(default)]
    pub preview_dropped_frames: u64,
    /// The latest a frame started after its time, the worst over 10 s, ms.
    pub start_late_ms_worst_10s: f64,
    /// What the frame clock follows: `site` (the site's time) or `own`.
    pub clock_source: String,
    /// The frame clock's setting in force: `auto` (the site's time while usable) or `own`
    /// (set, or held there by `IDN_SWITCHER_CLOCK=own`).
    pub clock: String,
    /// Which clock is known from the IDN Node: `site`, `held` (the site's as last heard, while
    /// the Node looks for it or is gone; the frame clock follows it for 30 s, the sound on),
    /// `own` (this machine's, as the Node gives it) or `none`.
    #[serde(default)]
    pub clock_in_use: String,
    /// For how long it has been held, in seconds; null while it isn't.
    #[serde(default)]
    pub clock_held_s: Option<u64>,
    /// The frame synchroniser's setting (the `clock` command's `frame_sync`).
    #[serde(default = "yes")]
    pub frame_sync: bool,
    pub clock_alive: bool,
    pub clock_restarts: u64,
    /// It started without the IDN Node whose encryption it uses: its outputs take no
    /// receiver until the Node answers.
    #[serde(default)]
    pub waiting_for_node: bool,
    /// Whether a source the site's Discovery Server doesn't have is looked for on the local
    /// network (`mdns_fallback`), as it holds now.
    #[serde(default)]
    pub mdns_fallback: bool,
    /// Streams and recordings.
    pub streams: Vec<Stream>,
    /// Where recordings go (the `recordings` command): `library` or `folder`.
    #[serde(default)]
    pub recordings_place: String,
    /// The folder the next recording goes in: the library's `Recordings`, or the switcher's
    /// own (with `folder`, or without a library on this machine).
    #[serde(default)]
    pub recordings_dir: String,
    /// How recordings are made (the `recordings` command).
    #[serde(default)]
    pub recordings: RecordingSettings,
    /// What was on air and what ran before a crash and isn't brought back by itself, each until
    /// it is started, `put_back` or `put_back_cancel`; null: nothing.
    #[serde(default)]
    pub was_running: Option<WasRunning>,
    /// The program's CPU use since the last look, % of one core.
    pub cpu_percent: f64,
    /// Its GPU use since the last look, % of the busiest engine; null where the system
    /// doesn't say.
    pub gpu_percent: Option<f64>,
    /// Saved destinations, without their keys.
    pub destinations: Vec<Value>,
    /// Encoders running for the streams and recordings (with FFmpeg).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encodes: Option<u64>,
    /// Those encoders, each with the streams and recordings that share it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoders: Option<Vec<Encoder>>,
    /// The starters built in.
    pub starters: Vec<Value>,
    /// What is wrong now (§S.37).
    pub problems: Vec<Problem>,
    /// Media players.
    pub media: Value,
    /// What a clip's player does that starts while the machine's IDN Node is away
    /// (`--clip-node-away`): `unencrypted` or `wait`.
    #[serde(default)]
    pub clip_node_away: String,
    /// Screens this machine shows outputs on (the display service's).
    pub screens: Vec<Value>,
    /// Saved setups and the current one.
    pub setups: Value,
    /// What undo and redo would do.
    pub undo: Undo,
    /// The show (cue list), its status, saved shows, desks a cue can recall on.
    pub show: Value,
}

/// The output format.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Format {
    pub width: u32,
    pub height: u32,
    /// Frames a second as a fraction: [numerator, denominator].
    pub fps: (u32, u32),
}

/// A source on the network an input can take.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NetworkSource {
    /// Its full name, `HOST (name)`.
    pub name: String,
    /// Where it was found: `site` (the Discovery Server's list) or `local_network` (mDNS; in a
    /// site, as the list doesn't have the name: it gets none of the site's encryption).
    pub found_by: String,
}

/// An input.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Input {
    pub id: u32,
    pub label: String,
    /// What it is: one of the keys set.
    pub source: InputSource,
    pub connected: bool,
    /// Receiving now: in use, kept active, or still connected while the machine's Node or the
    /// site's list of sources is away.
    pub active: bool,
    /// Where its source's name was found: `site` (the Discovery Server's list) or
    /// `local_network` (mDNS; in a site, as the list doesn't have it: it gets none of the
    /// site's encryption). Null until it was found, for a source given by its address, while
    /// it isn't receiving, and for an input that is no source on the network.
    #[serde(default)]
    pub found_by: Option<String>,
    pub keep_active: bool,
    /// A scene's desk snapshot recalled as it goes live: `{desk, snapshot}`.
    pub on_air_snapshot: Option<Value>,
    /// Its newest picture's size (0 × 0: none yet) and frame rate.
    pub width: u32,
    pub height: u32,
    /// Its source is asked for smaller pictures (only the multiview shows it): `width` and
    /// `height` aren't the source's own size.
    #[serde(default)]
    pub small: bool,
    pub fps: f64,
    /// Of its pictures, those passed over so far for the site's grid (a source faster
    /// than the program, both on the site's time): every switcher of the site shows the
    /// same ones.
    #[serde(default)]
    pub grid_skipped: u64,
    /// Its frame synchroniser at work (an input on the site clock, at the program's
    /// rate): how long after its last picture came (and its delay) the frame it is shown
    /// in was due, ms; 0 while off.
    #[serde(default)]
    pub frame_sync_ms: f64,
    /// How much of its own sound's wait is for the pictures its frame synchroniser holds, ms:
    /// on top of what it waits anyway (a frame and some 10 ms, 40 to 50 ms at 30 a second; the
    /// input's delays), and less what a desk as its source has it late beyond those delays.
    /// Not the sound's whole wait: 0 to a few ms beside a `frame_sync_ms` of tens is usual,
    /// the sound being with its picture. An estimate, which moves only when more than 5 ms
    /// off. 0 while off.
    #[serde(default)]
    pub frame_sync_sound_ms: f64,
    /// Of its pictures, those its receiver left out so far as above the program's rate
    /// (a source at twice it or more: every second picture of 60 a second on a 30
    /// program), by their times, so every switcher of the site keeps the same ones. They
    /// never reach the switcher: `fps` counts the others.
    #[serde(default)]
    pub thinned: u64,
    /// Its pictures in the program's frames, when its rate is another than the program's.
    #[serde(default)]
    pub rate: InputRate,
    /// Its interlaced pictures (`input_fields`).
    #[serde(default)]
    pub fields: InputFields,
    /// The colours its pictures come in; null before the first.
    #[serde(default)]
    pub colours: Option<InputColours>,
    /// Its delays, for lip sync.
    pub delay: InputDelay,
    /// A PTZ camera's control, last preset and error; a VISCA camera's `reply` (`{state:
    /// ack | done | error | none, error: code, ms: its age}`) and `answering` (null for one
    /// moved over its own connection).
    pub camera: Option<Value>,
    pub ptz_capable: bool,
    /// How its pictures are decoded: SpeedHQ `cpu`, `gpu` (kept on the GPU) or
    /// `gpu-reconstruct`; compressed video as its decoder says: `cpu` (software), the GPU's
    /// decoder (`vaapi`, `nvdec`, `d3d11va`, `d3d12va`) keeping its pictures on the GPU, or
    /// with ` (downloaded)` (`vaapi (downloaded)`) when they are copied to memory; "" before
    /// the first picture.
    pub decode: String,
    /// The receiver's last error (30 s).
    pub error: Option<String>,
    /// While its pictures, kept on the GPU, can't be read back from there: why. Where their
    /// samples are needed the last one read stays. A problem (`gpu_read_failed`) too.
    #[serde(default)]
    pub read_back_error: Option<String>,
    /// Lost while in use: why; and the attempts to reach it since.
    pub lost: Option<String>,
    pub attempts: u64,
    /// A title's data: row, rows, columns, advancing, error, read.
    pub data: Option<Value>,
    /// Its filters, in order.
    pub filters: Vec<Value>,
    /// How long they take, ms, while that is too long to run them for every frame (those of a
    /// preset or delay input, and those that move): it is shown then with fewer pictures a
    /// second than the program has. Else null.
    #[serde(default)]
    pub filters_slow_ms: Option<f64>,
    /// Tally: shown on program (on air) or on preview, itself or in a scene.
    pub program: bool,
    pub preview: bool,
    /// Its pictures' chroma as they arrive (§S.2a): `4:2:0`, `4:2:2`, `4:4:4`, or empty
    /// before the first.
    pub chroma: String,
    /// A title's text in one line, for lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// How late the program's pictures are by the switcher's own plan, ms: not what sending them
/// takes, which is measured apart.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ProgramDelay {
    /// From the moment a frame is due, with which its picture and its sound are stamped, until
    /// it is handed to the output: a frame while the GPU composes, 0 with `same_frame`.
    pub planned_ms: f64,
    /// How much older a camera's picture is in the scene on the program than the camera's own of
    /// that frame: 0 but for a scene drawn ahead of the frames. The sound goes with it.
    pub scene_ms: f64,
}

/// What the inputs together keep on the GPU beside the pictures they show (for their picture
/// delays and the delay inputs that show them), MiB.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GpuKept {
    pub mb: f64,
    /// The most of it (`SwitcherConfig::kept_gpu_total_mb`, else
    /// `IDN_SWITCHER_KEPT_GPU_TOTAL_MB`, else a quarter of the GPU's memory): past it the inputs
    /// that keep most there keep less.
    pub mb_most: f64,
    /// What of it the independent mixes keep of scenes with a picture delay, each at its mix's
    /// size.
    #[serde(default)]
    pub mixes: Vec<MixKept>,
}

/// What one mix keeps on the GPU of one scene with a picture delay, as an input's `delay` has it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MixKept {
    /// The mix's id, and the scene's.
    pub mix: u32,
    pub scene: u32,
    /// MiB, and the most that may stay there.
    pub mb: f64,
    pub mb_most: f64,
    /// Those past it that can't be read and stay.
    pub stuck: u32,
    /// How long it has kept more there than it may, s; null: it doesn't. A problem
    /// (`delay_fills_gpu`, with the mix) once it has lasted a few seconds.
    pub over_s: Option<f64>,
    /// Of so many of its pictures one is kept (1: all; more is a `delay_thinned` problem), and how
    /// many weren't so far.
    pub one_in: u32,
    pub left_out: u64,
}

/// How much memory delayed pictures may take, MiB, and who pays where it isn't enough.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DelayMemory {
    /// Every delayed picture is kept and shown, and the program's frames may be late for it (but
    /// for those of an input whose pictures can't be read from the GPU: fewer, as without this);
    /// else the program keeps its frames, and a delay shows fewer pictures
    /// (`inputs[].delay.one_in`).
    pub whole: bool,
    /// In force: the most each input's pictures held for its own picture delay take; that of those
    /// kept for its delay inputs in all (null: no limit); the most of an input's delayed pictures
    /// that stays on the GPU, and that of all inputs together (null: a build without a GPU's code).
    pub held_mb: u32,
    pub delay_mb: Option<u32>,
    pub gpu_mb: Option<u32>,
    pub gpu_total_mb: Option<u32>,
    /// What of them was set with the command.
    pub set: DelayMemorySet,
    /// What may be set: the lowest of each, the highest `held_mb` and `delay_mb`, and the highest
    /// of the GPU's two.
    pub lowest_mb: u32,
    pub highest_mb: u32,
    pub gpu_highest_mb: Option<u32>,
    /// The program's frames that were late for delayed pictures being read from the GPU or going
    /// up there again, and how long ago the last one was, s (null: none). A problem
    /// (`delay_costs_program`) for a while after each where `whole` is on.
    pub late_frames: u64,
    pub late_ago_s: Option<f64>,
}

/// The figures of [`DelayMemory`] set with the command; null: as the switcher was started.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DelayMemorySet {
    pub held_mb: Option<u32>,
    pub delay_mb: Option<u32>,
    pub gpu_mb: Option<u32>,
    pub gpu_total_mb: Option<u32>,
}

/// Pictures passed over for the program's receivers, by how they take them: over a
/// connection, from this machine's shared memory, or GPU to GPU.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PassedOver {
    pub connection: u64,
    pub memory: u64,
    pub gpu: u64,
}

/// Pictures of an HDR program left out for a newer one since the start, as the thread that makes
/// them HDR and sends them couldn't keep up: no receiver got them, nor a recording or stream.
/// (Zeros for a program that isn't HDR.)
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HdrLeftOut {
    pub pictures: u64,
    /// Those while the program was recorded or streamed, and how long ago the last was, s (null:
    /// none): a problem (`hdr_pictures_missing`) for a while after each.
    pub recorded: u64,
    pub recorded_ago_s: Option<f64>,
}

/// A receiver of the program that had no time for some of its pictures, counted since it
/// connected.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReceiverLate {
    pub name: String,
    /// The pictures that came to it, those it then left out as late with them.
    pub received: u64,
    /// Those it didn't show for want of time.
    pub late: u64,
    /// Of those, the ones in this machine's memory or on its GPU that the switcher wrote over
    /// before the receiver had copied them. Where this grows and `received` doesn't, it shows
    /// nothing.
    pub gone: u64,
}

/// On when the state doesn't say (a state from before the field).
fn yes() -> bool {
    true
}

/// An input's pictures in the program's frames when its rate is another (59.94 in 60, 24 in
/// 60): repeated or passed over evenly, by their times.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InputRate {
    /// Its pictures are placed so now.
    pub placed: bool,
    /// Frames so far that showed one of its pictures again, and pictures no frame showed.
    pub repeated: u64,
    pub dropped: u64,
}

/// How an input's interlaced pictures are taken (`input_fields`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InputFields {
    /// `auto` (when its source says they are interlaced), `off` or `on`.
    pub deinterlace: String,
    /// The field taken first: `auto` (top), `top` or `bottom`.
    pub order: String,
    /// Its source says its pictures are interlaced.
    pub interlaced: bool,
    /// Its pictures deinterlaced so far.
    pub deinterlaced: u64,
}

/// The colours an input's pictures come in, as its source says them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InputColours {
    /// `bt_601`, `bt_709` or `bt_2020`.
    pub matrix: String,
    /// `limited` or `full`.
    pub range: String,
    pub primaries: String,
    /// `bt_709` (SDR), `bt_2100_pq` or `bt_2100_hlg`.
    pub transfer: String,
    /// They aren't the program's: each picture is converted as it comes.
    pub converted: bool,
}

/// An input's delays (`input_delay`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InputDelay {
    /// Its pictures shown this much later, ms (0 to 2000); its own sound goes with them.
    pub picture_ms: u32,
    /// Its own sound this much later than its picture, ms (−500 to 2000; below zero its
    /// picture waits instead).
    pub sound_ms: i32,
    /// How late its source, a desk, says its own processing has the sound, ms: taken off
    /// what the sound is held back.
    #[serde(default)]
    pub desk_late_ms: f64,
    /// What of that the delays were too short to take in, ms: the program's sound is
    /// stamped that much earlier.
    #[serde(default)]
    pub desk_short_ms: f64,
    /// The pictures it holds back now or keeps for the delay inputs that show it, and their
    /// memory in MiB (here and on the GPU, as allocated).
    pub held: u32,
    pub held_mb: f64,
    /// The most memory its held pictures may take, MiB (`delay_memory`'s `held_mb`, else
    /// `SwitcherConfig::held_mb`, else `IDN_SWITCHER_HELD_MB`; each input's own).
    #[serde(default)]
    pub held_mb_most: f64,
    /// The most memory its pictures kept for the delay inputs that show it may take, MiB
    /// (`SwitcherConfig::delay_mb`, else `IDN_SWITCHER_DELAY_MB`); null: no limit.
    #[serde(default)]
    pub delay_mb_most: Option<f64>,
    /// How long its pictures are held as asked, ms: `picture_ms`, and `sound_ms` below
    /// zero added; a delay input's delay too.
    #[serde(default)]
    pub hold_ms: u32,
    /// How long the picture shown last was really held, ms: `hold_ms`, or less while the
    /// hold is cut short.
    #[serde(default)]
    pub reached_ms: u32,
    /// While its hold is cut short (its oldest held pictures shown early), what cuts it:
    /// `pictures` (the most held, 300) or `memory` (`held_mb_most`), a delay input's delay
    /// `delay_memory` (`delay_mb_most`); else null. A problem
    /// (`delay_short`) while it lasts.
    #[serde(default)]
    pub cut_short: Option<String>,
    /// The memory its delays as they are set need, MiB (its own picture delay, and the longest
    /// delay input that shows it), by the size of its pictures now and how many come; 0
    /// without a delay, or while no picture comes.
    #[serde(default)]
    pub needs_mb: f64,
    /// What of that this machine hasn't got free, beside what is held already, MiB; null: it
    /// has it all, or that isn't known. Nothing is cut for it. A problem
    /// (`delay_needs_memory`) while it lasts.
    #[serde(default)]
    pub needs_short_mb: Option<f64>,
    /// What of `held_mb` is on the GPU, MiB, and the most that stays there
    /// (`SwitcherConfig::kept_gpu_mb`, else `IDN_SWITCHER_KEPT_GPU_MB`; null: a build without
    /// a GPU's code): past it the newest are read into this memory, as far as the program's
    /// frames leave time for it (`SwitcherConfig::kept_gpu_read`).
    #[serde(default)]
    pub gpu_mb: f64,
    #[serde(default)]
    pub gpu_mb_most: Option<f64>,
    /// The pictures read into this memory for that so far, and those past it that couldn't be
    /// at the last look (they stay on the GPU and are tried again; 2, the most tried at a look:
    /// none can be, until one is read).
    #[serde(default)]
    pub brought_down: u64,
    #[serde(default)]
    pub gpu_stuck: u32,
    /// How long it has kept more there than it may (`gpu_mb_most`, or its part of `gpu_kept`'s
    /// `mb_most`), s: its pictures come faster than they are read, or can't be read; null: it
    /// doesn't. A problem (`delay_fills_gpu`) once it has lasted a few seconds.
    #[serde(default)]
    pub gpu_over_s: Option<f64>,
    /// Of so many of its delayed pictures it keeps one, the others aren't shown late: 1, all of
    /// them, or more while they need more of the GPU's memory than they may take and reading them
    /// from there would hold up the program's frames, or they can't be read. All
    /// of them again only once those of that time have been shown. A problem (`delay_thinned`)
    /// while it lasts.
    #[serde(default)]
    pub one_in: u32,
    /// The pictures left out for that so far.
    #[serde(default)]
    pub left_out: u64,
    /// The frames so far in which this input showed the picture before once more: the next one
    /// had been read from the GPU, and there was no time in the frame for it to go up again.
    #[serde(default)]
    pub shown_again: u64,
}

/// What an input is: exactly one of these.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InputSource {
    /// A source on the network, by its name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    /// `#rrggbb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<String>,
    /// A picture file's path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub picture: Option<String>,
    /// A feed from another switcher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed: Option<bool>,
    /// Another input delayed: `{input, ms}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene: Option<Scene>,
    /// A PTZ camera's preset as a source: `{camera, preset}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ptz: Option<Value>,
    /// A virtual shot of another input: `{input, view, to, moving, crop, to_crop}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub r#virtual: Option<Value>,
    /// A title: its layers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<Value>,
    /// A slideshow: its pictures, timing and where it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slideshow: Option<Value>,
    /// A saved input that isn't here yet (a file not there, a server that hasn't answered),
    /// tried again until it is: why. Its id and place are its own already; what it is comes
    /// here then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
}

/// A scene: its layers, bottom to top.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Scene {
    pub items: Vec<Layer>,
}

/// A scene's layer (or a global layer's definition), as `scene_items` takes it.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Layer {
    /// Stable while it stays in its scene.
    pub id: u32,
    pub name: String,
    /// Volunteers may show and hide it (for the UI).
    pub volunteer: bool,
    /// Locked in the scene editor (for the UI).
    pub locked: bool,
    /// Seconds it fades over when shown or hidden.
    pub fade: f64,
    /// The global layer this is a copy of.
    pub global: Option<u32>,
    /// An input id, or `{"colour": "#rrggbb"}`.
    pub source: Value,
    /// x, y, width, height as fractions of the frame.
    pub rect: [f64; 4],
    /// x0, y0, x1, y1 as fractions of the source.
    pub crop: [f64; 4],
    /// Degrees clockwise.
    pub rotation: f64,
    pub opacity: f64,
    /// `normal`, `add`, `multiply` or `screen`.
    pub blend: String,
    /// Border width, px, and colour.
    pub border: u32,
    pub border_colour: String,
    /// Corner radius, a fraction of the shorter side (0 to 0.5).
    pub radius: f64,
    /// `alpha` (keyed by its source's alpha) or `none` (drawn opaque).
    pub key: String,
    pub visible: bool,
    /// Its input's sound in the scene, dB, and muted.
    pub volume_db: f64,
    pub muted: bool,
}

impl From<&crate::scene::Item> for Layer {
    fn from(it: &crate::scene::Item) -> Layer {
        use crate::scene::ItemSource;
        let four = |r: (f32, f32, f32, f32)| [r.0 as f64, r.1 as f64, r.2 as f64, r.3 as f64];
        Layer {
            id: it.id,
            name: it.name.clone(),
            volunteer: it.volunteer,
            locked: it.locked,
            fade: it.fade as f64,
            global: it.global,
            source: match &it.source {
                ItemSource::Input(id) => Value::from(*id),
                ItemSource::Colour(c) => serde_json::json!({"colour": c.to_hex()}),
            },
            rect: four(it.rect),
            crop: four(it.crop),
            rotation: it.rotation as f64,
            opacity: it.opacity as f64,
            blend: it.blend.name().to_owned(),
            border: it.border,
            border_colour: it.border_colour.to_hex(),
            radius: it.radius as f64,
            key: if it.keyed { "alpha" } else { "none" }.to_owned(),
            visible: it.visible,
            volume_db: it.volume_db as f64,
            muted: it.muted,
        }
    }
}

/// A transition (the program's or a mix's).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Transition {
    /// `cut`, `mix`, `fade`, a wipe (`wipe-left`…), `luma`, `stinger-1` to `stinger-8`.
    pub kind: String,
    /// Seconds.
    pub duration: f64,
    /// Where it is, 0–1 (the T-bar).
    pub position: f64,
    pub running: bool,
    /// A wipe's soft edge.
    pub soft: Option<f64>,
    /// A luma wipe's pattern input, soft edge and direction.
    pub luma: Option<Value>,
}

/// Fade to black.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Ftb {
    pub on: bool,
    /// 0 (none) to 1 (black).
    pub level: f64,
}

/// A mix: another program with its own buses (or the program's, in another shape).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Mix {
    pub id: u32,
    pub name: String,
    /// Its slot, from 1.
    pub slot: u32,
    pub width: u32,
    pub height: u32,
    pub program: Option<u32>,
    pub preview: Option<u32>,
    /// It takes the program's buses and transition (a vertical version of the program).
    pub follows_program: bool,
    /// Its frames not sent since it was made: the one before was still being sent (the mix
    /// is late; `late_frames` counts the program's).
    pub dropped_frames: u64,
    pub transition: Transition,
}

/// The multiview.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Multiview {
    /// Its tiles: `{kind, id, rect, label, tally}`.
    pub tiles: Vec<Value>,
    /// Sent as a source of its own.
    pub output: bool,
    /// A layout of its own (not the default one).
    pub custom: bool,
}

/// The compositor's chroma (§S.2a).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Chroma {
    /// The setting: `auto`, `422` or `420`.
    pub setting: String,
    /// Graphics on air force 4:2:2.
    pub graphics_422: bool,
    /// Seconds 4:2:0 is wanted before it is taken.
    pub hold_s: f64,
    /// The mode in use: `4:2:0` or `4:2:2`.
    pub mode: String,
    /// Why, e.g. `4:2:2: input CAM 2 is 4:2:2`.
    pub why: String,
    /// Times the mode changed since the start.
    pub switches: u64,
    /// The program output's pictures as last sent: `4:2:0` (nothing on it needs 4:2:2)
    /// or `4:2:2`.
    pub program_out: String,
}

/// How the program is mixed (§S.9): on its coded samples or in linear light.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Mixing {
    /// The setting: `auto`, `linear` or `coded`.
    pub setting: String,
    /// The SDR white's part up to which light stays as it is (0–1), where brighter light is
    /// brought under it.
    pub knee: f64,
    /// The nits that become the SDR white there.
    pub peak_nits: f64,
    /// The mode in use: `coded` or `linear`.
    pub mode: String,
    /// Why, e.g. `the GPU keeps up: 3.1 ms a frame of 10.0 ms allowed`.
    pub why: String,
    /// The mode that is taken once nothing is on the program; null: none waits.
    pub waiting: Option<String>,
    /// What a dissolve took in linear light when this GPU was tried, and the most it may take
    /// for `auto` to use it, ms; null: not measured.
    pub trial_ms: Option<f64>,
    pub limit_ms: Option<f64>,
    /// Times the mode changed since the start; of those, with something on the program (the
    /// GPU failed).
    pub switches: u64,
    pub changed_on_air: u64,
    /// Frames too large for the GPU, mixed by the CPU on their coded samples while the mode
    /// was linear.
    pub cpu_frames: u64,
}

/// The operator's monitor.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Monitor {
    /// Preview's sound instead of program's.
    pub preview: bool,
    /// Inputs soloed.
    pub solo: Vec<u32>,
    pub volume_db: f64,
    pub mute: bool,
    /// The sound card it plays on, and its status.
    pub card: Option<String>,
    pub card_status: Option<Value>,
}

/// Closed captions.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Captions {
    pub on: bool,
    /// Seconds a caption stays.
    pub clear_after: f64,
    /// Recent lines.
    pub recent: Vec<Value>,
    /// Lines waiting.
    pub waiting: u64,
    /// Where they come from.
    pub from: Option<Value>,
}

/// A stinger slot's transition.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Stinger {
    /// The input played (a media file with alpha).
    pub input: u32,
    /// Seconds, and where in it the cut happens.
    pub duration: f64,
    pub cut: f64,
}

/// A desk's feed taken.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Feed {
    /// This switcher's output it feeds.
    pub output: Value,
    pub desk: String,
    /// The desk's channels (from 1).
    pub channels: [u32; 2],
    /// The desk heard from in the last 5 s.
    pub linked: bool,
}

/// How recordings are made, and what comes back by itself after a crash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct RecordingSettings {
    /// What their timecode says: `time_of_day` (this machine's local time) or `utc`.
    pub timecode: String,
    /// The inputs' own recordings take fewer pictures while the program's outputs, streams
    /// and recordings can't keep up.
    pub iso_gives_way: bool,
    /// How long that has to last for a step (every second picture, then none), seconds.
    pub iso_gives_way_after_s: f64,
    /// How long all has to be well for a step back, seconds.
    pub iso_back_after_s: f64,
    /// A recording has an encoder of its own with settings made for a file, not the streams'
    /// encode made for live viewers. `null`: as the site says (`gateway.recording_own_encoder`,
    /// false without it).
    pub own_encoder: Option<bool>,
    /// The streams and recordings that ran start again by themselves after a crash, a
    /// recording in a new file.
    pub start_again: bool,
    /// What was on air is put back by itself after a crash.
    pub back_on_air: bool,
}

/// A recording's timecode in local time, and in UTC.
pub const TIME_OF_DAY: &str = "time_of_day";
pub const UTC: &str = "utc";

impl Default for RecordingSettings {
    fn default() -> Self {
        RecordingSettings {
            timecode: TIME_OF_DAY.to_owned(),
            iso_gives_way: true,
            iso_gives_way_after_s: 2.0,
            iso_back_after_s: 20.0,
            own_encoder: None,
            start_again: true,
            back_on_air: true,
        }
    }
}

/// What was on air and what ran before a crash, where it isn't brought back by itself. No
/// address of a stream is in it.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WasRunning {
    /// What was on air; null: nothing, or it is back.
    pub on_air: Option<WasOnAir>,
    /// The streams and recordings that ran.
    pub runs: Vec<WasRun>,
}

/// What was on air.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WasOnAir {
    /// The input on program; null: none, or it isn't here any more (`missing` says so).
    pub program: Option<u32>,
    /// Its label.
    pub label: Option<String>,
    pub preview: Option<u32>,
    /// It was faded to black.
    pub ftb: bool,
    /// The mixes' own buses.
    pub mixes: Vec<WasMix>,
    /// What can't be put back.
    pub missing: Vec<NotBack>,
    /// Why it isn't put back by itself: `off`, `too_long_ago` or `too_often` (several starts in
    /// a row ended soon).
    pub why: String,
    /// When the switcher last said that it ran, in UTC, to about 30 s; null: not known (this
    /// computer's clock isn't set).
    pub last_running: Option<String>,
}

/// A mix's buses as they were.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WasMix {
    pub name: String,
    pub program: Option<u32>,
    pub preview: Option<u32>,
}

/// A bus that can't be, or couldn't be, put back.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NotBack {
    /// `program` or `preview`.
    pub bus: String,
    /// Of this mix; null: the program's own.
    pub mix: Option<String>,
    pub error: String,
}

/// A stream or recording that ran.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WasRun {
    /// Its number, for `put_back`.
    pub run: u64,
    /// `stream` or `recording`.
    pub kind: String,
    pub name: String,
    /// The saved destination it was started from.
    pub saved: Option<String>,
    /// It was paused.
    pub paused: bool,
    /// The command that starts it; null for a stream not of a saved destination, whose address
    /// isn't shown (`put_back` starts it), and with `error`.
    pub start: Option<StartCommand>,
    /// Why it can't be started now.
    pub error: Option<String>,
    /// Why it isn't started by itself, as [`WasOnAir::why`].
    pub why: String,
    /// As [`WasOnAir::last_running`].
    pub last_running: Option<String>,
}

/// A command to give.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct StartCommand {
    pub command: String,
    pub body: Value,
}

/// A stream or a recording.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Stream {
    pub id: u64,
    /// The address sent to, or a recording's file (its full path).
    pub target: String,
    /// Which place a recording's file is in: `library` (the media library's `Recordings`)
    /// or `folder` (the switcher's own); not there for one written elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// Its name for people.
    pub name: String,
    /// `stream` or `recording`.
    pub kind: String,
    /// `connecting`, `live`, `retrying`, `failed` or `done`.
    pub state: String,
    pub error: String,
    /// The platform's answer typed (`auth_expired`, …).
    pub reason: Option<String>,
    /// The encoder it is fed from (`encoders[].id`): the same for those that share one; 0:
    /// none any more.
    #[serde(default)]
    pub encode: u64,
    /// The encoder not keeping up.
    pub overloaded: bool,
    pub bytes: u64,
    pub reconnects: u64,
    pub dropped: u64,
    /// Pictures it went without: its encoder couldn't keep up, or (an input's own recording)
    /// it gave way to the program.
    pub skipped_pictures: u64,
    /// How far its sound is still to be moved to meet its pictures, ms (above zero later,
    /// below earlier), by 1 ms a second; 0: in its place.
    #[serde(default)]
    pub sound_move_ms: f64,
    /// Blocks of its sound left out because their number was far from the sound before them,
    /// and times such numbers stayed and were followed.
    #[serde(default)]
    pub sound_left_out: u64,
    #[serde(default)]
    pub sound_moved: u64,
    /// An input's own recording while it gives way to the program: `half` (every second
    /// picture) or `paused` (its sound alone).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reduced: Option<String>,
    /// A recording: times it was cut because the disk couldn't keep up. The file ends there,
    /// and a new one begins once the disk caught up; what came between the two is missing.
    pub disk_cuts: u64,
    pub paused: bool,
    pub adaptive: bool,
    pub target_kbps: f64,
    pub video_kbps: f64,
    pub sent_kbps: f64,
    pub lag_ms: f64,
    /// `ok`, `warning` or `error`, and why.
    pub health: String,
    pub why: String,
    /// Since when it is live (Unix seconds).
    pub live_since: Option<u64>,
    /// The address it is sent from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// A recording's disk: bytes free and in all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_free: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_total: Option<u64>,
    /// The stream this one backs up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_of: Option<Value>,
    /// The id of the stream this recording is what was sent of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_of: Option<Value>,
    /// The saved destination it was started from (`destinations[].id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<String>,
    /// The input it records on its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso: Option<u32>,
    /// The mix it streams or records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mix: Option<u32>,
    /// A recording, once its first picture came: when that was, UTC (RFC 3339, to the ms), and
    /// as the file's timecode (non-drop, `hh:mm:ss:ff`). The first file's, where it is split.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_utc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_timecode: Option<String>,
    /// The sent rate, recent: `{at, kbps}`.
    #[serde(default)]
    pub sent_history: Vec<Value>,
}

/// An encoder running for streams and recordings.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Encoder {
    pub id: u64,
    /// `h264`, `hevc` or `av1`.
    pub codec: String,
    /// The size it fits the picture into (`1280x720`); null: the program's own.
    pub size: Option<String>,
    /// The video bit rate it encodes at now.
    pub video_kbps: f64,
    /// For one alone (an adaptive stream, a recording with an encoder of its own), and
    /// recordings of what that is sent.
    pub own: bool,
    /// The streams and recordings it feeds (`streams[].id`).
    pub streams: Vec<u64>,
}

/// Something wrong now.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Problem {
    /// Its name (`lost`, `format_mismatch`, `stream_failed`, `stream_trouble`, `disk_low`, …).
    pub problem: String,
    /// `info`, `warning` or `error`.
    pub level: String,
    /// For people.
    pub text: String,
    /// Its subject: `input`, `label`, `destination`, … as the problem has them.
    #[serde(flatten)]
    pub about: Map<String, Value>,
}

/// What undo and redo would do (null: nothing).
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Undo {
    pub back: Option<String>,
    pub forward: Option<String>,
}

/// [`SwitcherState`]'s JSON schema.
pub fn state_schema() -> Value {
    schemars::schema_for!(SwitcherState).to_value()
}

/// The keys of `state` a [`SwitcherState`] read from it doesn't keep, as JSON pointers
/// (`/inputs/0/source/colour`); or why it couldn't be read.
pub fn undeclared(state: &Value) -> Result<Vec<String>, String> {
    let typed: SwitcherState = serde_json::from_value(state.clone()).map_err(|e| e.to_string())?;
    let back = serde_json::to_value(&typed).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    missing(state, &back, String::new(), &mut out);
    Ok(out)
}

fn missing(a: &Value, b: &Value, at: String, out: &mut Vec<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for (k, v) in x {
                let here = format!("{at}/{k}");
                match y.get(k) {
                    Some(w) => missing(v, w, here, out),
                    // (A null left out is the same.)
                    None if !v.is_null() => out.push(here),
                    None => {}
                }
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            for (i, (v, w)) in x.iter().zip(y).enumerate() {
                missing(v, w, format!("{at}/{i}"), out);
            }
        }
        _ => {}
    }
}
