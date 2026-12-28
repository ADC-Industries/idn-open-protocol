//! The switcher engine (spec/extensions/idn-switcher.md): inputs, scenes of layers (global
//! layers in them), buses that take scenes, transitions, fade to black, the stream's sound,
//! and the program out, on its own frame clock.

use crate::compose::{self, Kind};
use crate::frame::{Frame, Ycc};
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{
    AudioBlock, Output, OutputConfig, PlanarFrame, Publisher, PublisherConfig,
};
use idn_open_protocol::audio::{Follow, Lane, LaneConfig, Mixer, RoutedLanes};
use idn_open_protocol::discovery::extra_source_name;
use idn_open_protocol::input::{ConnectionState, Input, InputConfig, InputEvent};
use idn_open_protocol::shq::{Fourcc, Plane};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod chroma_choice;
mod clean_sound;
mod desk_sound;
mod ending;
mod frame_clock;
#[cfg(feature = "gpu")]
mod gpu_again;
mod hdr_sender;
mod inputs;
mod iso_sound;
mod mixes;
mod mixing;
mod owed_sound;
mod preview;
mod program_sound;
mod slides;
mod sound_span;
mod sound_switch;
mod sync_sound;
mod tallies;
mod tap_level;
mod titling;
mod track_sound;
mod triggering;
mod usage;
mod views;
use chroma_choice::*;
use clean_sound::*;
use desk_sound::*;
pub(crate) use ending::Alive;
pub use ending::EngineEnd;
use frame_clock::*;
#[cfg(feature = "gpu")]
use gpu_again::{Again, NewGpu, gpu_label};
use inputs::*;
use iso_sound::*;
use mixes::*;
use mixing::*;
use owed_sound::*;
use preview::*;
use program_sound::*;
use slides::*;
use sound_span::*;
use sound_switch::*;
use sync_sound::*;
use tallies::*;
pub use tap_level::TapLevel;
use tap_level::TapState;
use titling::*;
use track_sound::*;
use triggering::*;
use usage::*;
use views::*;

mod api_state;
mod start;

mod api_inputs;
mod api_mixes;
mod api_monitor;
mod api_program;
mod api_titles;
use api_program::layer_visible;

mod impls;
mod support;
mod types;
pub(crate) use api_inputs::UID_OF_LABEL;
// (For `prepare` and the GPU tests; the engine calls it inside support.)
#[cfg(feature = "gpu")]
pub(crate) use support::gpu_from;
#[cfg(feature = "gpu")]
use support::make_gpu;
use support::{
    EXTRA_OUTPUTS, MONITOR_OUTPUT, MULTIVIEW_OUTPUT, PREVIEW_OUTPUT, bump, complete, complete_mix,
    data_row, effective_scenes, fed_output_config, filter_time, filtered, gpu_pictures,
    heard_lately, multiview_every, multiview_rate, output_config, put_on_preview, put_on_program,
    redraw_title, resolve_bus, resolve_with, row_value, run_event, set_ftb, shown,
    slide_action_name, stinger_of, to_planes,
};
pub use types::{
    AudioSource, FileStamp, InputName, PictureLoader, SlideAction, Slideshow, Source, Stinger,
    TimerAction, TimerMode, TitlePictureLoader, TitlePictureStamp, Trigger, TriggerAction,
    TriggerEvent, View,
};

/// Pictures in a slideshow, at most.
pub const MAX_SLIDES: usize = 1000;
/// Global layers (§S.5), at most.
pub const MAX_GLOBAL_LAYERS: usize = 16;
/// The sound's rate when nothing says otherwise ([`SwitcherConfig::rate`]).
pub const DEFAULT_RATE: u32 = 48_000;

/// The program sound's buffer against network timing, ms (plus the user's delay): the
/// low-latency mode's, so that sound leaves with the picture, which comes straight from
/// its input (at 60 ms the sound was a frame late, at 30 still
/// 20 ms). Its lanes widen it by themselves where the network needs more (2 ms per
/// underrun).
const SOUND_BUFFER_MS: u32 = 10;

/// How to start.
#[derive(Clone)]
pub struct SwitcherConfig {
    /// The program's source name (`HOST (name)` on the network). Default "Switcher".
    pub name: String,
    /// The program format (§S.2): 1920 × 1080 at 30/1 by default.
    pub width: usize,
    pub height: usize,
    pub fps: (u32, u32),
    /// Also send the preview bus, as `name Preview`.
    pub preview_output: bool,
    /// Announce the program on the network (`name` as a source) from the start. Off: it
    /// still records, streams and feeds the monitor, but no receiver finds it until
    /// [`Switcher::publish_program`] (a cameras-only setup). Default on.
    pub publish_program: bool,
    /// Send the multiview from the start (§S.7), as `name Multiview`, 1920 × 1080 at
    /// about 15 fps; [`Switcher::multiview_output`] turns it on and off later.
    pub multiview_output: bool,
    /// How long an input no longer in use keeps receiving before it disconnects (§S.3):
    /// a scene taken off preview and put back soon doesn't reconnect its cameras. A connected
    /// one goes on while the machine's Node or the site's list of sources is away, and for
    /// 5 s after.
    pub idle_after: Duration,
    /// Encryption with IDN sources and receivers (the machine's Node's, usually). The
    /// switcher service sets it from its Node ([`crate::service::ServiceConfig::node`]).
    /// [`SecureConfig::refusing`](idn_open_protocol::secure::SecureConfig::refusing) while
    /// that Node hasn't answered: the outputs take no receiver until
    /// [`Switcher::attach_node`] (the state's `waiting_for_node`), and the inputs go on as
    /// with none.
    pub secure: Option<idn_open_protocol::secure::SecureConfig>,
    /// Announce on mDNS (default on; off in tests).
    pub mdns: Option<bool>,
    /// Find sources (and announce) through this Discovery Server. `None`: the IDN Node's when
    /// `secure` has its membership (followed as it changes), else mDNS.
    pub discovery_server: Option<String>,
    /// A decoder for compressed video (NDI|HX, `codec/1`), from `idn-ffmpeg`. The switcher
    /// service sets it, over what is given here, and `out_codec` too.
    pub codec: Option<idn_open_protocol::codec::CodecInput>,
    /// The program's and mixes' compressed video for IDN receivers, when one format is
    /// forced (the machine's video settings, §N.13); `None`: SpeedHQ, as always.
    pub out_codec: Option<idn_open_protocol::codec::CodecOutput>,
    /// The machine's IDN Node: the switcher then offers itself as a 2-channel routable
    /// receiver named like the program (R.14), for [`AudioSource::Routed`]. With the switcher
    /// service: its own ([`crate::service::ServiceConfig::node`]), else this one.
    pub node: Option<Arc<idn_open_protocol::node::Node>>,
    /// Composite on the GPU when there is one (§S.9, stage 3: 2160p60); off, or without
    /// one, on the CPU. Default on.
    pub gpu: bool,
    /// A wgpu device and queue to composite on instead of opening one (feature `gpu`). Set
    /// it to keep a single wgpu device in the process when the host already has one; the
    /// device must meet the compositor's limits (see [`crate::gpu::Gpu::with_device`]).
    /// `None` opens the best GPU, as `gpu` alone does. [`crate::prepare_gpu_on`] compiles the
    /// switcher's shaders on such a device ahead of the first start.
    #[cfg(feature = "gpu")]
    pub gpu_device: Option<(wgpu::Device, wgpu::Queue)>,
    /// How long after the compositor's GPU failed it is tried again, and the longest such
    /// wait: each try that fails doubles it. The switcher composes on the CPU meanwhile, and
    /// goes back to the GPU between two frames once it has composed a picture there; the
    /// program is then a frame later, as it always is on the GPU. The outputs, the preview
    /// output and the inputs go on from memory until the switcher starts again. A first
    /// wait of zero: never tried again. Default 60 s and 30 minutes.
    pub gpu_retry: (Duration, Duration),
    /// The program in HDR (roadmap R.24 stage 1): `Pq` or `Hlg`, BT.2100, 16-bit with its
    /// colour described; SDR inputs and graphics mapped in as BT.2408 does (white at 203
    /// nits). `Sdr` (the default): BT.709 as always. The preview, the multiview, the
    /// monitor and the mixes stay SDR.
    pub hdr: idn_open_protocol::color::Transfer,
    /// Where titles' own data sources may read from (§S.20): files only in its folders,
    /// addresses never on this machine unless allowed. Default: no files, no local
    /// addresses (the switcher service adds its media folder and its own folder).
    pub data_access: crate::data::Access,
    /// The rate the switcher's sound runs at: 44.1, 48 or 96 kHz (`idn-node.md` §N.40;
    /// another is taken as [`DEFAULT_RATE`]). Its streams still go out at 48 kHz
    /// (converted by their encoders). Default [`DEFAULT_RATE`]. The switcher service doesn't
    /// use this one: [`crate::service::ServiceConfig::rate`].
    pub rate: u32,
    /// The memory each input's held pictures (its picture delay) may take at most, MiB, 64 to
    /// 65536. `None`: `IDN_SWITCHER_HELD_MB`, else 2048 (2 s of 2160p60 in 4:2:0 is
    /// 1.5 GiB).
    pub held_mb: Option<u32>,
    /// How often the program output's encrypted multicast members without a session of
    /// their own are counted, while it goes out 4:2:0 (§S.2a: one such member makes it go
    /// out 4:2:2). Each count walks the output's receivers. Default 1 s.
    pub multicast_check: Duration,
    /// How long one read of a title's own data source (§S.20) may take before the title
    /// says it had no answer (its last rows stay); other titles' data and the captions go
    /// on meanwhile. Default 10 s.
    pub data_timeout: Duration,
    /// How often the files of titles' pictures are looked at for a change (a new logo saved
    /// over the old one): one changed, and the same at two looks, is read again and its
    /// titles drawn with it. Default 2 s. Needs
    /// [`Switcher::set_title_picture_stamp`] (the switcher service sets it).
    pub title_pictures_check: Duration,
    /// For the switcher service: after a restart it makes itself (a new format), what was
    /// on program and preview comes back if the next start comes within this; after any
    /// other start the program is black. Default 60 s.
    pub restart_within: Duration,
    /// For the switcher service: how long its [`stop`](crate::service::Service::stop) waits
    /// for the engine to have ended, on top of the time its recordings and streams get to
    /// finish. Default 10 s.
    pub stop_wait: Duration,
    /// For the switcher service: a file of its saved setup that is there but couldn't be
    /// read at the start (a share not mounted yet) is tried again after the first of these,
    /// then at growing waits up to the second, and taken without a restart. Default 2 s and
    /// 30 s.
    pub state_retry: (Duration, Duration),
    /// For the switcher service: a cue's web request or OSC message may go to this machine
    /// itself (`idn-switcher --local-cue-web`: a presentation program on the same PC). Off
    /// by default: any API client that may change the show could otherwise send requests to
    /// this machine's own services.
    pub local_cue_web: bool,
}

/// A virtual shot's move under way.
#[derive(Clone, Copy)]
struct ViewRun {
    from: View,
    to: View,
    start: Instant,
    secs: f32,
}

/// A camera's control (§S.21) and the preset it was last sent to (`None`: it was moved
/// since, or may not have got there).
struct Camera {
    control: crate::ptz::Control,
    visca: Option<Arc<crate::ptz::ViscaLink>>,
    last_preset: Option<u8>,
    error: Option<String>,
}

/// A slideshow's place, shared with its worker.
#[derive(Default)]
struct SlideCtl {
    run: Mutex<SlideRun>,
    wake: Condvar,
}

#[derive(Default)]
struct SlideRun {
    /// The place in `order` shown (or being moved to).
    index: usize,
    /// The pictures' order: the list's, or shuffled.
    order: Vec<usize>,
    playing: bool,
    /// The last picture of a slideshow that doesn't loop was reached while playing.
    ended: bool,
    error: Option<String>,
}

/// A title's data as read (§S.20): its rows and the one showing.
struct DataRun {
    source: crate::data::Source,
    rows: Vec<crate::data::Row>,
    row: usize,
    /// Moving on by itself (its `advance`), unless paused.
    advancing: bool,
    error: Option<String>,
    /// When it was last read (none yet: read soon), and when the row last changed.
    read_at: Option<Instant>,
    /// Asked to be read again now, and not begun yet (a read under way began before).
    asked: bool,
    moved_at: Instant,
}

/// A timer's count.
struct Timer {
    mode: TimerMode,
    since: Option<Instant>,
    banked: Duration,
    ended: bool,
}

/// Stinger slots.
pub const STINGERS: usize = 8;

/// Mixes besides the program, at most (§S.15).
pub const MIXES: usize = 4;
/// The routable receiver's channels (§S.26): the program's pair, then a pair for each mix
/// slot.
pub const FEED_CHANNELS: usize = 2 + 2 * MIXES;

/// An independent mix's buses and transition (§S.15); its output is in `Shared`.
#[derive(Debug, Clone)]
struct MixState {
    name: String,
    /// Its place on the routable receiver (§S.26): channels `2 + 2 × slot` and the next.
    slot: usize,
    width: usize,
    height: usize,
    program: Option<u32>,
    preview: Option<u32>,
    kind: Kind,
    duration: f32,
    position: f32,
    running: bool,
    /// It follows the program (its scenes and transitions), its pictures the program's
    /// centre-cropped to its shape: a vertical version of the program ("also make a
    /// vertical version"). Its own buses are not set.
    follow: bool,
    /// Its frames dropped since it was made: the one before was still being sent.
    dropped: Arc<AtomicU64>,
}

/// One program frame's hand-off to an ISO tap: the input's picture, its sound since the
/// last (and the rate), the program frame's timecode and timestamp, and those of the sound's
/// first sample.
type IsoItem = (Arc<Frame>, Vec<Vec<f32>>, u32, (i64, i64), (i64, i64));

/// Keeps a [`Switcher::tap_input`] running; drop it to stop (its worker finishes the
/// pictures it holds, then ends).
pub struct InputTap {
    shared: std::sync::Weak<Shared>,
    input: u32,
    id: u64,
    state: Arc<TapState>,
    since: Instant,
    worker: Option<std::thread::JoinHandle<()>>,
}

/// Sound held back for a writer: its tracks, and the stamps of its start (timecode, timestamp).
type Carried = (Vec<Vec<f32>>, (i64, i64));

/// One sound-track recording's registration: a track per chosen input (its own sound
/// through a lane at the program sound's latency), what brings the tracks to one age, and the
/// channel to its worker.
struct TracksReg {
    id: u64,
    stems: Vec<Stem>,
    lines: TrackLines,
    tx: std::sync::mpsc::SyncSender<idn_open_protocol::api::TappedFrame>,
    owed: Owed,
}

/// Keeps a [`Switcher::tap_sound_tracks`] running; drop it to stop.
pub struct TracksTap {
    shared: std::sync::Weak<Shared>,
    id: u64,
    worker: Option<std::thread::JoinHandle<()>>,
}

/// A scene layer's fade under way (§S.12): from one level to the other over `secs`.
#[derive(Debug, Clone, Copy)]
struct LayerFade {
    from: f32,
    to: f32,
    start: Instant,
    secs: f32,
}

#[derive(Debug, Clone)]
struct State {
    version: u64,
    program: Option<u32>,
    preview: Option<u32>,
    kind: Kind,
    duration: f32,
    position: f32,
    running: bool,
    ftb: bool,
    ftb_level: f32,
    audio: AudioSource,
    gain_db: f32,
    /// The sound that comes without pictures (a desk's mix, a card) held back this long
    /// (ms, 0–2000; §S.28). An input's own sound has its own delays.
    delay_ms: u32,
    /// Noise suppression on the stream's sound (`idn_dsp::denoise`).
    audio_denoise: bool,
    /// The program takes a desk's feed by itself while one is routed to its pair (an
    /// option; mixes always do), whatever its own source says.
    take_feed: bool,
    triggers: Vec<Trigger>,
    /// Stinger slots 1–8 (§S.14).
    stingers: Vec<Option<Stinger>>,
    /// A stinger under way has passed its cut point (program and preview swapped).
    cut_done: bool,
    /// The independent mixes, by id (§S.15).
    mixes: BTreeMap<u32, MixState>,
    /// What the operator hears (§S.24).
    monitor: Monitor,
    /// The compositor's chroma setting (§S.2a): auto, 4:2:2 or 4:2:0; graphics; the hold.
    chroma: crate::chroma::ChromaPrefs,
}

/// The switcher's monitor (§S.24): what the operator hears, as streamed. The stream's
/// sound, or preview's input's sound, or the soloed inputs' instead of either.
#[derive(Debug, Clone, PartialEq)]
pub struct Monitor {
    /// Preview's input's sound instead of the stream's.
    pub preview: bool,
    /// Inputs heard instead (summed), by id; empty: none soloed.
    pub solo: Vec<u32>,
    /// The monitor's volume, dB (−60…+12).
    pub volume_db: f32,
    /// The monitor silent (the stream untouched).
    pub mute: bool,
    /// On a sound card of this machine: its device (`Some("")` the default); `None`: none.
    pub card: Option<String>,
}

/// A peak meter: the loudest sample of each side over the last 150–300 ms.
#[derive(Default)]
struct Meter {
    now: [f32; 2],
    before: [f32; 2],
    since: Option<Instant>,
}

/// What a switcher output with sound announces in discovery (spec/extensions/
/// idn-switcher.md §S.25), so a mixing desk lists it by itself.
pub const ROLE: &str = "switcher/1";

/// What a switcher output that takes its own sound from a desk announces (§S.26).
pub const FEED_ROLE: &str = "switcher-feed/1";

/// How long the browser's Listen keeps the monitor's sound coming after its last ask.
const LISTEN_KEEP: Duration = Duration::from_secs(3);
/// The monitor's sound kept for Listen, frames (2 s at `rate`).
fn listen_ring(rate: u32) -> usize {
    rate as usize * 2
}

/// The monitor's sound and meters, made each frame.
#[derive(Default)]
struct MonitorOut {
    stream: Meter,
    monitor: Meter,
    /// For the browser's Listen: interleaved 16-bit stereo, the newest [`listen_ring`]
    /// frames, and the frame count at its end; when Listen last asked.
    ring: std::collections::VecDeque<i16>,
    end: u64,
    listened: Option<Instant>,
    /// When a client last read the meters: the monitor runs for its meter meanwhile.
    metered: Option<Instant>,
}

/// An input's picture fitted to its multiview tile: (picture count, tile size, picture).
type TileCache = (u64, (usize, usize), Arc<Frame>);

/// What a source was last told: on program, on preview, the size asked for (`None`: full).
type Told = (bool, bool, Option<(u32, u32)>);

/// An ISO recording's tap: its id, where its pictures go, the sound it is owed, its level.
type IsoTap = (
    u64,
    std::sync::mpsc::SyncSender<IsoItem>,
    Owed,
    Arc<TapState>,
);

/// A desk on the network: the connection its feeds come on, and when it was last heard.
type DeskLink = (Arc<idn_open_protocol::input::Input>, Option<Instant>);

/// One input: what it is at the top, the rest in parts by what they belong to.
/// Each part's locks guard what they guarded before.
///
/// Its locks are taken after the switcher's `inputs` (see [`Shared`]'s lock order). Held
/// together now, the outer first: `sound.sync` before `pics.sync` and before `sound.lane`,
/// `sound.lane` before `sound.audio_tail`; `rec.iso` before
/// `rec.sound`; `rec.iso`, `pics.fitted`, `pics.fitted_420`, `pics.tile` and
/// `pics.tile_small` each before `pics.latest`; and in the state as the API reads it,
/// `label`, `on_air_snapshot`, `status.last_error`, `status.lost`, `link.input`,
/// `pics.filters` in that order.
struct Slot {
    id: u32,
    label: Mutex<String>,
    /// What it is known by in the saved files ([`Switcher::add_input_as`]): its own, not
    /// its label, which another input may have too. Never in the state clients read.
    uid: Mutex<String>,
    /// What it shows ([`Slot::source`]), set once: empty while it holds the place of an
    /// input that isn't here yet ([`Source::Waiting`]).
    source: OnceLock<Source>,
    /// A scene: the desk snapshot recalled when it goes to program (desk source name,
    /// snapshot name; "recall a desk snapshot when live").
    on_air_snapshot: Mutex<Option<(String, String)>>,
    /// Its connection and its worker.
    link: SlotLink,
    /// What the state says of how it is going.
    status: SlotStatus,
    /// Its pictures: as they came, as shown, and fitted.
    pics: SlotPictures,
    /// Its sound into the mixers, and its stamps.
    sound: SlotSound,
    /// ISO recording.
    rec: SlotIso,
}

/// How long after whole pictures were asked for a smaller one may still come.
const WHOLE_SETTLES: Duration = Duration::from_secs(2);

/// An input's connection and its worker (`Slot::link`).
struct SlotLink {
    input: Mutex<Option<Arc<Input>>>,
    /// A network input's connection settings (opened again when it comes into use, §S.3),
    /// set before its source is; its connection, while open, is `input`.
    input_cfg: OnceLock<InputConfig>,
    /// (on program, on preview, the size asked for: `None` full) as last told to the
    /// source.
    told: Mutex<Option<Told>>,
    /// When its source was asked for whole pictures; `None` while a smaller size is asked
    /// for ([`SlotLink::small`]).
    whole_since: Mutex<Option<Instant>>,
    /// Kept receiving while not in use (§S.3).
    keep_active: AtomicBool,
    /// When it was last in use (the frame clock marks it each frame it is): it receives
    /// until [`SwitcherConfig::idle_after`] past that.
    used_at: Mutex<Option<Instant>>,
    /// Notified (with `used_at`'s lock) when it comes into use, is kept active, or stops:
    /// an unused network input's worker sleeps on it.
    use_changed: Condvar,
    /// It receives now (a network input: its connection is open).
    active: AtomicBool,
    /// Its connection, not made yet, is to be opened again: the site's encryption is known
    /// now.
    reopen: AtomicBool,
    stop: AtomicBool,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// What the state says of how an input is going (`Slot::status`).
struct SlotStatus {
    connected: AtomicBool,
    /// Pictures arrive in this session (cleared at each connection change).
    running: AtomicBool,
    /// Pictures a second arriving (×100), measured by the frame clock: an input decoding
    /// slower than it is sent shows here.
    fps: std::sync::atomic::AtomicU32,
    /// The count of pictures that came, for `fps` (`pics.seq` also counts a moving
    /// filter's redraws and a disconnect: such an input showed the program's rate; bug
    /// run 2026-12).
    arrived: AtomicU64,
    /// Of those, the pictures passed over for the site's grid (§S.2, picked by the grid).
    off_grid: AtomicU64,
    /// The source says it takes PTZ commands (its `ndi_capabilities`).
    ptz_capable: AtomicBool,
    /// How its pictures are decoded (nothing showed it): 0 not yet, 1 on the
    /// CPU, 2 kept on the GPU (decoded there), 3 coefficients reconstructed on the GPU.
    decode_path: std::sync::atomic::AtomicU8,
    /// What decoded its last picture from compressed video, as the decoder says
    /// (`VideoIn::decoder`: `cpu`, `vaapi`, `vaapi (downloaded)`, …); `""` for SpeedHQ.
    decoder: Mutex<&'static str>,
    /// Its pictures' chroma as they arrive (`chroma::Native::code`: 0 none yet, 1 4:2:0,
    /// 2 4:2:2, 3 4:4:4), for the compositor's choice (§S.2a).
    chroma_in: std::sync::atomic::AtomicU8,
    /// The receiver's last error and when (an 8K picture was refused with
    /// nothing said), in the state for 30 s.
    last_error: Mutex<Option<(Instant, String)>>,
    /// Why the source was lost, while it is (cleared when it connects again): the state's
    /// `lost`, the service's typed events (§S.37).
    lost: Mutex<Option<String>>,
}

/// An input's pictures: as they came, as shown, and fitted (`Slot::pics`).
struct SlotPictures {
    /// The count of pictures (`latest`'s).
    seq: AtomicU64,
    /// The newest picture as shown (through its filters), with a count of pictures.
    latest: Mutex<Option<Arc<Frame>>>,
    /// The newest picture as it came, and when (filtered again when the filters change,
    /// and each frame for a scroll on a still).
    raw: Mutex<Option<(Arc<Frame>, Instant)>>,
    /// Its picture delay as asked (§S.28; ms, 0–2000).
    delay_ms: std::sync::atomic::AtomicU32,
    /// Its pictures held back: each shown this long after it came, ms. Its picture delay,
    /// and its sound delay below zero (the picture waits instead), added.
    hold_ms: std::sync::atomic::AtomicU32,
    /// The pictures waiting for that, oldest first: when each came, the picture as
    /// shown (through its filters), as it came, and its timestamp. `holding` while there are any (the
    /// frame clock looks at it every frame).
    held: Mutex<std::collections::VecDeque<inputs::Held>>,
    holding: AtomicBool,
    /// The memory they may take at most, bytes ([`SwitcherConfig::held_mb`]).
    held_most: usize,
    /// How long the picture shown last was held, ms: its hold, or less when the most
    /// held sent it on early (the state's `delay.reached_ms`).
    reached_ms: std::sync::atomic::AtomicU32,
    /// Its hold cut short by the most held (pictures or memory), while it is
    /// (`cut_short` for a look without the lock).
    cut: Mutex<Option<inputs::HoldCut>>,
    cut_short: AtomicBool,
    /// Its frame synchroniser (§S.2, frame synchroniser), and the hold it asks for now,
    /// µs (0: none; for a look without the lock).
    sync: Mutex<inputs::FrameSync>,
    sync_us: std::sync::atomic::AtomicU32,
    /// Its filters (§S.17), when it has any on.
    filters: Mutex<Option<Arc<crate::filter::Chain>>>,
    /// The switcher's runner of filters on its GPU (`Shared`'s), for its pictures as
    /// they come.
    #[cfg(feature = "gpu")]
    gpu_filters: Arc<crate::gpu_filter::GpuFilters>,
    /// Its pictures kept on the GPU, as read back from there (its own lock, taken last).
    #[cfg(feature = "gpu")]
    reads: Arc<crate::frame::ReadBack>,
    /// The newest picture fitted to the program size, the count it was made from and its
    /// timestamp.
    fitted: Mutex<Option<(u64, Arc<Frame>, i64)>>,
    /// The same at 4:2:0, for the CPU compositor working in 4:2:0 (§S.2a), kept apart so
    /// that it and the 4:2:2 takers (the preview output, the multiview) don't make each
    /// other's again every frame.
    fitted_420: Mutex<Option<(u64, Arc<Frame>, i64)>>,
    /// The newest picture fitted to its multiview tile, for the count and size it was
    /// made for.
    tile: Mutex<Option<TileCache>>,
    /// Its newest picture shrunk for the multiview's scene tiles, for the count and size
    /// it was made for.
    tile_small: Mutex<Option<TileCache>>,
}

/// One sound-track tap of an input (`SlotSound::track_lanes`): the tap, its lane, the latency
/// that was last set to, and the time just past the last sound pushed into it.
type TrackLane = (u64, Lane, u32, Option<i64>);

/// An input's sound into the mixers, and the stamps the program's sound takes from it
/// (`Slot::sound`).
struct SlotSound {
    /// Its sound into the program, while the stream hears it, and at what level (an
    /// `f32`'s bits: 1 alone, its items' level in a scene, §S.12).
    lane: Mutex<Option<Lane>>,
    gain: std::sync::atomic::AtomicU32,
    /// The newest picture's timestamp, and the time just past the last sound block
    /// pushed into the lane (the source's, 100 ns), less what that sound was held back for
    /// the frame synchroniser: the program's sound is stamped from them (locked after
    /// `lane`).
    picture_ts: std::sync::atomic::AtomicI64,
    audio_tail: Mutex<Option<i64>>,
    /// The timestamp of the picture the frame being made took from this input (0: none
    /// taken this frame): the sound is stamped against the picture shown, not one that
    /// arrived while the frame was made (after a media restart moved the
    /// pictures' arrival onto the frame clock's tick, the sound was stamped a frame early
    /// for the rest of the run, 17-38 ms).
    shown_ts: std::sync::atomic::AtomicI64,
    /// Its sound delay as asked (§S.28; ms, −500 to 2000): above zero its sound waits
    /// that long after its picture, below zero its picture waits instead.
    sound_delay_ms: std::sync::atomic::AtomicI32,
    /// Its sound held back, ms: its picture delay (its sound goes with its picture) and
    /// its sound delay above zero, added. Every lane of its sound has this latency over
    /// the sound buffer's.
    audio_offset_ms: std::sync::atomic::AtomicU32,
    /// How late its source, a desk, says it has the sound (µs): held back that much less
    /// ([`input_lined_up`]).
    desk_late_us: std::sync::atomic::AtomicU32,
    /// The time just past the last sound block that came (the source's, 100 ns; 0: none
    /// yet), written with `lane` held.
    came_to: std::sync::atomic::AtomicI64,
    /// When that was (`ptp::mono_ns`; 0: none yet).
    came_mono: std::sync::atomic::AtomicI64,
    /// How long its sound is held back on the way to its lanes, µs, to stay with the pictures
    /// its frame synchroniser holds; and what that is taken from (the frame clock's).
    sync_held_us: std::sync::atomic::AtomicU32,
    sync: Mutex<SyncSound>,
    /// Its sound into sound-track recordings ([`Switcher::tap_sound_tracks`]): per tap, a
    /// lane on that track's mixer, the latency it was last set to, and the time just past the
    /// last sound pushed into it (as `audio_tail`).
    track_lanes: Mutex<Vec<TrackLane>>,
    /// Its sound into the monitor while soloed or on preview (§S.24), with its latency.
    monitor_lane: InputLane,
    /// Its sound into the Preview output while it is on preview (§S.25).
    preview_lane: InputLane,
    /// Its own sound's level.
    meter: Mutex<Meter>,
    /// A stream's: how its three or more channels are played as two.
    downmix: Mutex<Option<Arc<crate::downmix::Downmix>>>,
}

/// An input's ISO recording (`Slot::rec`): the taps its pictures go to each program frame
/// ([`Switcher::tap_input`]), and its own sound on its way to them.
struct SlotIso {
    /// Each tap with the sound it couldn't take yet (its queue was full), sent with its
    /// next picture.
    iso: Mutex<Vec<IsoTap>>,
    sound: Mutex<IsoSound>,
    /// How long that sound is held back for the frame synchroniser, µs, beside its delays.
    sync_held_us: std::sync::atomic::AtomicU32,
}

/// Told when a stinger starts (its slot, 1–8).
type StingerHook = Arc<dyn Fn(u32) + Send + Sync>;

/// What the switcher's threads share: the state and the inputs at the top, the rest in
/// parts by what they belong to. Each part's locks guard what they guarded before.
///
/// Lock order. Most paths hold one lock at a time. Where two or more are held, they are
/// taken as listed below, the outer one first, never the other way round. In short:
/// `inputs` comes first of all, then `state` (`changed` waits on it), then the parts'
/// locks; an input's own locks ([`Slot`]'s) come after `inputs`, one input's at a time,
/// and stand to the parts' locks only as the pairs below say.
///
/// The pairs held together now, the outer lock first:
/// - `inputs` before `state` (a delay input's worker), before `layers.globals`,
///   `layers.scenes` and `titling.titles` (adding an input), and before any input's lock;
/// - `state` before `outs.mix_outs` (adding a mix, the desks' watcher) and before
///   `layers.layer_fades` (the frame clock moving the state on);
/// - `layers.scenes` before `layers.layer_fades` (a scene edited, a layer shown or hidden);
/// - `routing.desks` before `routing.feeds` (the state's feeds);
/// - `mv.multiview_out` before `mv.multiview_wanted` (whether the multiview is wanted);
/// - `comp.gpu_made` before `comp.gpu_seed` (the frame clock making its GPU);
/// - `monitor.monitor_out` before `monitor.monitor_card` (the frame clock), before an
///   input's `sound.meter` (the meters) and before an input's `sound.monitor_lane` (the
///   monitor following a change of what it hears);
/// - `sound.card_change` before `sound.card` and before `state` (the sound's source
///   changed);
/// - `sound.tracks` before an input's `sound.track_lanes` (the frame's sound);
/// - `routing.node` before `routing.late` (the Node reached after the start);
/// - `titling.fonts` before `titling.timers` (a title drawn with a timer in it);
/// - `titling.title_texts` before `titling.titles` and before an input's `pics` locks (a
///   title shown as drawn, `show_title`);
/// - `titling.title_set` before every lock a title's drawing and showing take, and
///   before `titling.titles` and `titling.title_pictures` (a title changed, `set_title`);
/// - an input's `rec.iso` before `clock.usage` (`wanted_whole`);
/// - the state as the API reads it ([`Switcher::state`]) holds for each input in turn:
///   `inputs`, the input's `label`, then one of `layers.scenes`, `cams.views`,
///   `titling.titles` or `media.slides` (and the slideshow's `run`) let go again, then the
///   input's `on_air_snapshot`, `cams.cameras`, the input's `status.last_error`,
///   `status.lost` and `link.input`, `titling.title_data`, and the input's `pics.filters`;
///   `pics.reads` is let go again at once.
///
/// Any other lock is taken alone: take it after letting the others go, or add it here.
struct Shared {
    cfg: SwitcherConfig,
    state: Mutex<State>,
    changed: Condvar,
    inputs: Mutex<BTreeMap<u32, Arc<Slot>>>,
    next_id: AtomicU64,
    stop: AtomicBool,
    /// Closed captions on the program (§S.29).
    captions: Mutex<Captions>,
    /// The program, the preview and the mixes' outputs.
    outs: OutputParts,
    /// The multiview and the pictures API clients look at.
    mv: MultiviewParts,
    /// Scenes' layers and the global layers.
    layers: LayerParts,
    /// Titles, their data and pictures, and the timers.
    titling: TitleParts,
    /// Cameras' control and virtual shots.
    cams: CameraParts,
    /// Slideshows and what the host program hands in for them.
    media: MediaParts,
    /// The GPU, and what the compositor chose and how.
    comp: GpuParts,
    /// The program's sound and the sounds made beside it.
    sound: SoundParts,
    /// Sound routed in from desks and the Node.
    routing: RoutingParts,
    /// The other sources on the network.
    sources: SourceLists,
    /// The monitor (§S.24).
    monitor: MonitorParts,
    /// The frame clock's own: its runs, what the last frame used, and the timings.
    clock: ClockParts,
    /// (Last: the outputs and the GPU go before it.)
    alive: Alive,
}

/// The program, the preview and the mixes' outputs (`Shared::outs`).
struct OutputParts {
    program_out: Arc<Output>,
    /// An HDR program's sender (its pictures made HDR off the frame clock); `None`: SDR.
    program_hdr: Option<hdr_sender::HdrSender>,
    /// (Behind an Arc: its pictures are sent on a thread of their own.)
    preview_out: Option<Arc<Output>>,
    /// The preview's pictures dropped since the start: the one before was still being made.
    preview_dropped: AtomicU64,
    /// The announcement every output is made on (the mixes' too, added later). Held from
    /// making an output until it is in its list: [`start::secure_outputs`] misses none.
    publisher: Mutex<Publisher>,
    /// The outputs take no receiver: the Node hasn't answered yet
    /// ([`SwitcherConfig::secure`]).
    waiting: AtomicBool,
    /// Each mix's output, by the mix's id (§S.15).
    /// (Behind Arcs: the frame clock takes a list and sends without the lock, which
    /// displays and the API wait on.)
    mix_outs: Mutex<BTreeMap<u32, Arc<Output>>>,
    next_mix: AtomicU64,
}

/// The multiview and the pictures API clients look at (`Shared::mv`).
struct MultiviewParts {
    /// The multiview's output while it is on (§S.7).
    multiview_out: Mutex<Option<Arc<Output>>>,
    /// The multiview's layout; `None`: the default (§S.7).
    multiview_layout: Mutex<Option<Vec<crate::multiview::TileSpec>>>,
    /// The newest multiview, its count, and until when someone looks at it (an API client).
    multiview: Mutex<(u64, Option<Arc<Frame>>)>,
    multiview_wanted: Mutex<Instant>,
    /// The JPEG of it for API clients, for the count it was made from.
    multiview_jpeg: Mutex<Option<(u64, Arc<Vec<u8>>)>>,
    /// Scenes whose thumbnail an API client asked for, and until when: their inputs are in
    /// use (at a thumbnail's size) meanwhile.
    thumbs_wanted: Mutex<BTreeMap<u32, Instant>>,
}

/// Scenes' layers and the global layers (`Shared::layers`).
struct LayerParts {
    /// Scenes' layers, by the scene input's id (§S.12). Shared: an edit makes a new map
    /// (`Arc::make_mut`), each frame takes the one there is (every scene was copied
    /// three or more times a frame).
    scenes: Mutex<Arc<BTreeMap<u32, Vec<crate::scene::Item>>>>,
    /// The global layers' definitions, by id (§S.5), and the next id.
    globals: Mutex<BTreeMap<u32, crate::scene::Item>>,
    next_global: AtomicU64,
    /// Scene layers fading in or out, by (scene, layer id).
    layer_fades: Mutex<BTreeMap<(u32, u32), LayerFade>>,
}

/// Titles, their data and pictures, and the timers (`Shared::titling`).
struct TitleParts {
    /// Titles' layers, by the title input's id (§S.16).
    titles: Mutex<BTreeMap<u32, crate::title::Title>>,
    /// Each title's texts as last drawn (drawn again when a clock or timer changes them).
    title_texts: Mutex<BTreeMap<u32, Vec<String>>>,
    /// Pictures titles show, read once (§S.19) and again when their file changes.
    title_pictures: Mutex<BTreeMap<String, TitlePicture>>,
    /// Held by a title's change from its drawing to letting go of unused pictures: another
    /// change's letting go doesn't drop a picture this one has read but not yet put in
    /// `titles`.
    title_set: Mutex<()>,
    /// Titles' data, by the title's id (§S.20).
    title_data: Mutex<BTreeMap<u32, DataRun>>,
    /// The fonts, loaded with the first title.
    fonts: Mutex<Option<crate::title::Fonts>>,
    /// How titles read their pictures, as RGBA (else through the media's `loader`).
    title_loader: Mutex<Option<TitlePictureLoader>>,
    /// What tells that a title picture's file changed.
    title_stamp: Mutex<Option<TitlePictureStamp>>,
    /// The folders titles' data and LUT files may be in besides
    /// [`SwitcherConfig::data_access`]'s: the media folder of a Node reached after the
    /// start.
    data_dirs: Mutex<Vec<std::path::PathBuf>>,
    /// Timers, by name (§S.19).
    timers: Mutex<BTreeMap<String, Timer>>,
    /// Counts the timers' seconds moving on (a running timer's or an until timer's), raised
    /// with the state's lock held and `changed` notified. Part of the public version, not
    /// of the state's own (`state_version`): a countdown's tick doesn't make the watchers
    /// that act on real changes build the state again.
    timer_ticks: AtomicU64,
}

/// A title's picture as read, and its file's stamp then (`None`: not known).
#[derive(Clone)]
pub(crate) struct TitlePicture {
    pub(crate) picture: Arc<crate::title::Picture>,
    pub(crate) stamp: Option<FileStamp>,
}

/// Titles' pictures as read, by their names.
pub(crate) type TitlePictures = BTreeMap<String, TitlePicture>;

/// Cameras' control and virtual shots (`Shared::cams`).
struct CameraParts {
    /// Cameras' control, by the camera input's id (§S.21).
    cameras: Mutex<BTreeMap<u32, Camera>>,
    /// Presets being recalled, by camera id: whether its recall thread runs, and the
    /// preset it takes next (`recall_for`).
    recalls: Mutex<BTreeMap<u32, (bool, Option<u8>)>>,
    /// Virtual shots' moves, by input id.
    views: Mutex<BTreeMap<u32, ViewRun>>,
}

/// Slideshows and what the host program hands in for them (`Shared::media`).
struct MediaParts {
    /// Slideshows' places, by input id.
    slides: Mutex<BTreeMap<u32, Arc<SlideCtl>>>,
    /// How slideshows (and titles without a `title_loader`) read their pictures.
    loader: Mutex<Option<PictureLoader>>,
    /// Called with a stinger's clip input as the stinger starts (to play a file from its
    /// start), see [`Switcher::on_stinger`].
    on_stinger: Mutex<Option<StingerHook>>,
}

/// The GPU, and what the compositor chose and how (`Shared::comp`).
struct GpuParts {
    /// The GPU compositor, made at the start (so inputs opened from then on can keep
    /// their pictures on its GPU: §E.27) and taken by the frame clock; and its GPU.
    #[cfg(feature = "gpu")]
    gpu_made: Mutex<Option<Result<crate::gpu::Gpu, String>>>,
    #[cfg(feature = "gpu")]
    gpu_hand: Mutex<Option<idn_open_protocol::gpu::GpuHandIn>>,
    /// The first compositor's device, for one made again (the frame clock restarted after
    /// a panic, a lab check): the inputs' GPU pictures are on it. `Err`: no GPU (none at
    /// the start, or it failed): a restarted clock stays on the CPU rather than open a
    /// device the inputs' pictures aren't on (`gpu_again` makes the next one).
    #[cfg(feature = "gpu")]
    gpu_seed: Mutex<Option<Result<crate::gpu::GpuSeed, String>>>,
    /// The tries to make it again after it failed (the frame clock's; here so that they go
    /// on when it is restarted).
    #[cfg(feature = "gpu")]
    gpu_again: Mutex<Again<NewGpu>>,
    /// The GPU has failed since the start. One made again composes; the outputs and the
    /// inputs stay in memory.
    #[cfg(feature = "gpu")]
    gpu_lost: AtomicBool,
    /// Inputs' filters on the compositor's GPU (§S.23), once it has one; each input holds
    /// it too (its `Slot`'s `pics`).
    #[cfg(feature = "gpu")]
    gpu_filters: Arc<crate::gpu_filter::GpuFilters>,
    /// Virtual shots are drawn by the compositor's scene drawer on the GPU, each frame
    /// (their workers make no pictures then).
    views_on_gpu: AtomicBool,
    /// The mixes (§S.15) are drawn by the scene drawer on the GPU, virtual shots cropped
    /// there from their cameras too.
    mixes_on_gpu: AtomicBool,
    /// An HDR program's last picture: 1 composed in HDR on the GPU, 2 made HDR on the CPU
    /// (§S.34); 0 none yet.
    hdr_path: std::sync::atomic::AtomicU8,
    /// What composites: "GPU: name" or "CPU" (with why not the GPU).
    compositor: Mutex<String>,
    /// The compositor's chroma as chosen frame to frame (§S.2a), and the program output's
    /// layout as last sent.
    chroma: Mutex<ChromaRun>,
}

/// The program's sound and the sounds made beside it (`Shared::sound`).
struct SoundParts {
    /// The sound card's, into the program's (the stream's) sound; each input heard there has
    /// a mixer of its own ([`ProgramSound`]).
    mixer: Arc<Mixer>,
    /// The inputs the stream hears now and at what level, loudest first (§S.6, §S.12).
    heard: Mutex<Vec<(u32, f32)>>,
    /// Sound-track recordings: per tap, a track per chosen input and where its frames go.
    tracks: Mutex<Vec<TracksReg>>,
    /// Preview's input's sound, for the Preview output (§S.25).
    preview_mixer: Arc<Mixer>,
    /// The sound card, while it is the sound.
    #[cfg(feature = "card")]
    card: Mutex<Option<crate::card::CardIn>>,
    /// Held while the sound's source changes (one at a time), a card opening included;
    /// `card` is free meanwhile.
    #[cfg(feature = "card")]
    card_change: Mutex<()>,
    /// The card is heard in the stream (the frame clock's): one that goes is closed after.
    #[cfg(feature = "card")]
    card_on_air: AtomicBool,
}

/// Sound routed in from desks and the Node (`Shared::routing`).
struct RoutingParts {
    /// Routed sound: a lane per transmitter while it is the audio source.
    routed: Arc<Mutex<RoutedLanes>>,
    routed_on: Arc<AtomicBool>,
    /// How late each routed desk says it has its channels ([`parse_late`]).
    desk_late: Arc<Mutex<DeskLate>>,
    router: Mutex<Option<idn_open_protocol::node::routing::Router>>,
    /// The routable receiver (its routes say which mixes have a feed of their own), and
    /// its sound: the program's pair, then each mix slot's (§S.26).
    receiver: Mutex<Option<Arc<idn_open_protocol::node::routing::AudioReceiver>>>,
    routed_mixer: Arc<Mixer>,
    /// The desks' feeds as last applied, by this switcher's output (§S.26).
    feeds: Mutex<BTreeMap<String, Feed>>,
    /// The desks on the network (`desk/1`), by name: the connection the feeds come on,
    /// which also carries a cue's scene to the desk (§S.27), and when it was last heard.
    desks: Mutex<BTreeMap<String, DeskLink>>,
    /// The machine's Node once reached: at the start ([`SwitcherConfig::node`]), or later
    /// ([`Switcher::attach_node`]). The desks' feeds are routed through it.
    node: Mutex<Option<Arc<idn_open_protocol::node::Node>>>,
    /// The site's encryption from a Node reached after the start, for the connections
    /// opened from then on (its Discovery Server is followed with it).
    late: Mutex<Option<idn_open_protocol::secure::SecureConfig>>,
}

/// The other sources on the network (`Shared::sources`).
struct SourceLists {
    /// The text-only sources on the network (IDN Data's feeds, `text/1`), by name.
    text_sources: Mutex<Vec<String>>,
    /// The other sources on the network (cameras, computers, desks), by name: the
    /// choices for a network input.
    other_sources: Mutex<Vec<String>>,
    /// Every source listed on the network with its address (`IP:port`, "" unknown), and
    /// whether the list has been read yet: a network input's source gone or renamed
    /// (§S.37).
    listed: Mutex<Option<Vec<(String, String)>>>,
}

/// The monitor (§S.24): the soloed or preview inputs' lanes, its sound and meters, told
/// to Listen as it comes, and its sound card (`Shared::monitor`).
struct MonitorParts {
    monitor_mixer: Arc<Mixer>,
    /// The monitor as a source with sound only (§S.25).
    monitor_net: Output,
    monitor_out: Mutex<MonitorOut>,
    monitor_ready: Condvar,
    #[cfg(feature = "card")]
    monitor_card: Mutex<Option<crate::card::CardOut>>,
}

/// The frame clock's own: its runs, what the last frame used, and the timings
/// (`Shared::clock`).
struct ClockParts {
    /// The compositor's frame clock: when a frame of its was due (the latest), the
    /// period and that frame's number. Its frames are due whole periods from there.
    frame_clock: Mutex<Option<(Instant, Duration, u64)>>,
    /// What the frame clock follows: "site" or "own".
    source: Mutex<&'static str>,
    /// The frame clock kept on this machine's own clock (the `clock` setting `own`);
    /// else it follows the site's time while that is usable.
    own_clock: AtomicBool,
    /// The frame synchroniser for inputs on the site clock at the program's rate (the
    /// `clock` setting's `frame_sync`; on unless set off).
    frame_sync: AtomicBool,
    /// `IDN_SWITCHER_CLOCK=own`, read at the start: on its own clock whatever the setting
    /// (the state's `clock` says `own` then).
    own_forced: bool,
    /// The frame clock's runs so far (one more after each restart): its scene worker
    /// stops when a later run starts its own.
    clock_runs: std::sync::atomic::AtomicU64,
    /// The frame clock's frames (marked each one) and its restarts after a panic: the
    /// status's `clock_alive` and `clock_restarts`.
    frame_beat: idn_common::heartbeat::Heartbeat,
    /// What the last frame had in use, made once per frame by the frame clock: for
    /// the virtual shots' workers.
    usage: Mutex<Arc<Usage>>,
    /// The last frame's compositing time, µs, and frames late.
    frame_us: AtomicU64,
    late: AtomicU64,
    /// Samples of the program's sound not sent: older than a second after a stall.
    late_sound: AtomicU64,
    /// Its parts, µs: composing, the multiview, sending.
    parts: [AtomicU64; 3],
    /// On the GPU, composing's parts, µs: writing the pictures up, waiting for the GPU,
    /// reading the program back.
    gpu_parts: [AtomicU64; 3],
    /// Scenes drawn on the GPU this frame, µs, summed: making their operations and writing
    /// their pictures up, waiting for the GPU, reading them back.
    scene_parts: [AtomicU64; 3],
    /// The worst frame time and the worst lateness of a frame's start in the last full
    /// 10 s, µs (for finding stalls), and the window being measured.
    worst: Mutex<Worst>,
}

/// The compositor's chroma from frame to frame (§S.2a).
#[derive(Default)]
struct ChromaRun {
    /// The mode and why.
    chooser: crate::chroma::Chooser,
    /// The program output's planes as last sent: 4:2:0 only while nothing on it needs
    /// 4:2:2.
    sent: crate::frame::Sampling,
    /// Pictures are kept 4:2:0 where they come so (inputs' decoded SpeedHQ pictures,
    /// scenes drawn on the CPU): set by the frame clock while the program is composed on
    /// the CPU in 4:2:0 (no GPU compositor: nothing takes these pictures to a GPU).
    keep_420: bool,
    /// The program output's encrypted multicast members without a session, and when they
    /// were counted (`chroma_choice::orphans`).
    orphans: Option<(Instant, usize)>,
}

/// Worst frame times, by 10 s windows.
#[derive(Default)]
struct Worst {
    since: Option<Instant>,
    frame: u64,
    stall: u64,
    /// The last full window's.
    last: (u64, u64),
}

/// The switcher; stops when dropped.
pub struct Switcher {
    shared: Arc<Shared>,
    clock: Option<std::thread::JoinHandle<()>>,
    triggers: Option<std::thread::JoinHandle<()>>,
    /// Takes desks' feeds (§S.26), with a Node.
    desks: Option<std::thread::JoinHandle<()>>,
    filters: Option<std::thread::JoinHandle<()>>,
    titles: Option<std::thread::JoinHandle<()>>,
    data: Option<std::thread::JoinHandle<()>>,
    title_files: Option<std::thread::JoinHandle<()>>,
    /// (Last: everything above goes before it.)
    _alive: Alive,
}

impl Switcher {
    /// Tells when this engine has ended: its threads returned, its outputs off the network,
    /// its GPU let go. Taken before the last `Arc` of the switcher is dropped, for a program
    /// that starts another or frees what this one uses: another thread may hold an `Arc` for
    /// a moment more, and the end then comes there.
    pub fn end(&self) -> EngineEnd {
        self.shared.alive.end()
    }

    /// Kept by what runs with the engine and is part of its end.
    pub(crate) fn alive(&self) -> Alive {
        self.shared.alive.clone()
    }

    /// The GPU compositor's GPU (its wgpu device), when there is one: for what plays into
    /// the switcher to keep its pictures there (file players, §E.27).
    #[cfg(feature = "gpu")]
    pub fn gpu(&self) -> Option<idn_open_protocol::gpu::GpuHandIn> {
        self.shared.comp.gpu_hand.lock_ok().clone()
    }

    /// How slideshows read their pictures (set it before adding one; without it a
    /// slideshow shows its error).
    pub fn set_picture_loader(&self, loader: PictureLoader) {
        *self.shared.media.loader.lock_ok() = Some(loader);
    }

    /// How titles read their pictures, as RGBA: drawn with the title's other graphics as
    /// they are (without it, from the [picture loader](Switcher::set_picture_loader),
    /// turned into RGBA once).
    pub fn set_title_picture_loader(&self, loader: TitlePictureLoader) {
        *self.shared.titling.title_loader.lock_ok() = Some(loader);
    }

    /// What tells that a title picture's file changed, by its name: a picture whose
    /// [`FileStamp`] is another than when it was read is read again
    /// ([`SwitcherConfig::title_pictures_check`]). Without it each is read once. It is
    /// asked on a thread of its own, and as a title is set.
    pub fn set_title_picture_stamp(&self, stamp: TitlePictureStamp) {
        *self.shared.titling.title_stamp.lock_ok() = Some(stamp);
    }

    /// One more folder titles' data and LUT files may be read from (the media folder of a
    /// Node reached after the start).
    pub(crate) fn allow_data_dir(&self, dir: std::path::PathBuf) {
        let mut dirs = self.shared.titling.data_dirs.lock_ok();
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }

    /// The encryption of the connections opened now.
    #[cfg(feature = "ffmpeg")]
    pub(crate) fn secure_now(&self) -> Option<idn_open_protocol::secure::SecureConfig> {
        self.shared.site().0
    }

    /// Called with a stinger's clip input as each stinger starts — a program plays a file
    /// clip from its start there (the engine doesn't own file players).
    pub fn on_stinger(&self, f: impl Fn(u32) + Send + Sync + 'static) {
        *self.shared.media.on_stinger.lock_ok() = Some(Arc::new(f));
    }

    /// The state's version: it grows with every change, the timers' seconds moving on
    /// included (a UI showing a countdown redraws on it). The real changes alone:
    /// [`state_version`](Self::state_version).
    pub fn version(&self) -> u64 {
        let s = self.shared.state.lock_ok();
        s.version + self.shared.titling.timer_ticks.load(Ordering::Relaxed)
    }

    /// The rate the switcher's sound runs at ([`SwitcherConfig::rate`]).
    pub fn rate(&self) -> u32 {
        self.shared.rate()
    }
}

impl Shared {
    /// The rate the switcher's sound runs at ([`SwitcherConfig::rate`], checked at its
    /// start).
    fn rate(&self) -> u32 {
        self.cfg.rate
    }

    /// Whether its outputs take no receiver because the IDN Node hasn't answered yet
    /// ([`SwitcherConfig::secure`]).
    fn waits_for_node(&self) -> bool {
        self.outs.waiting.load(Ordering::Relaxed)
    }

    /// The encryption set at the start: none when it was to wait for the IDN Node's.
    fn given_secure(&self) -> Option<idn_open_protocol::secure::SecureConfig> {
        self.cfg.secure.clone().filter(|s| !s.is_refusing())
    }

    /// The encryption for a connection opened now, as set at the start, else from a Node
    /// reached since; and the Discovery Server set for the program, if any (none: the
    /// Node's, which goes with its encryption and is followed).
    fn site(
        &self,
    ) -> (
        Option<idn_open_protocol::secure::SecureConfig>,
        Option<String>,
    ) {
        let late = || self.routing.late.lock_ok().clone();
        (
            self.given_secure().or_else(late),
            self.cfg.discovery_server.clone(),
        )
    }

    /// Where titles' data and LUT files may be read from now.
    fn data_access(&self) -> crate::data::Access {
        let mut access = self.cfg.data_access.clone();
        access
            .dirs
            .extend(self.titling.data_dirs.lock_ok().iter().cloned());
        access
    }
}

impl Drop for Switcher {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        // Wake the triggers watcher so it sees `stop` promptly.
        self.shared.changed.notify_all();
        if let Some(t) = self.clock.take() {
            let _ = t.join();
        }
        if let Some(t) = self.triggers.take() {
            let _ = t.join();
        }
        if let Some(t) = self.desks.take() {
            let _ = t.join();
        }
        if let Some(t) = self.filters.take() {
            let _ = t.join();
        }
        if let Some(t) = self.titles.take() {
            let _ = t.join();
        }
        if let Some(t) = self.data.take() {
            let _ = t.join();
        }
        if let Some(t) = self.title_files.take() {
            let _ = t.join();
        }
        // Not under the inputs' lock: a delay input's, a preset input's or a shot's worker
        // takes it each turn, and would wait for it while this waited for the worker.
        let slots: Vec<Arc<Slot>> = self.shared.inputs.lock_ok().values().cloned().collect();
        for s in &slots {
            s.link.stop.store(true, Ordering::Relaxed);
            s.wake_unused();
        }
        for s in slots {
            idn_common::worker::join_taken(&s.link.thread);
        }
    }
}

/// The newest picture received and not yet made the input's (with an HDR source's
/// full-precision planes, R.24), and whether receiving ended.
#[allow(clippy::type_complexity)]
type Mailbox = (
    Mutex<(
        Option<(
            idn_open_protocol::shq::Picture,
            i64,
            Option<Arc<crate::frame::Hdr16>>,
        )>,
        bool,
    )>,
    Condvar,
);

/// Closed captions on the program (§S.29).
#[derive(Debug)]
struct Captions {
    on: bool,
    /// A captions source whose final lines become these captions (G2: "HOST (Captions)").
    from: Option<String>,
    /// Seconds with no new line before the captions clear (0: never).
    clear_after: f64,
    captioner: idn_open_protocol::cea608::Captioner,
    /// The last lines said, newest last.
    recent: std::collections::VecDeque<String>,
}

/// A desk's feed for one of this switcher's outputs (§S.26): the desk's source and its
/// two channels (from 0) that carry the mix for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feed {
    pub desk: String,
    pub ch: [u16; 2],
}

/// An input's lane into a mixer, with the latency it was made for and the time just past the
/// last sound pushed into it (the source's, 100 ns; `None`: nothing yet).
type InputLane = Mutex<Option<(Lane, u32, Option<i64>)>>;

/// The multiview's preview tile: (input, its picture's number, tile size, the tile).
type PreviewTile = (u32, u64, (usize, usize), Arc<Frame>);

/// A frame composed: the program bus's own picture untouched (shared: its planes are made
/// once per picture, not copied every frame), or a new one.
enum Composed {
    Shared(Arc<Frame>),
    Owned(Frame),
}

/// A picture of a mix drawn on the GPU: with a crop (x0, y0, x1, y1 of it) a virtual
/// shot, fitted to the mix as a picture of the given shape.
#[derive(Clone)]
// (Used by the GPU path only.)
#[cfg_attr(not(feature = "gpu"), allow(dead_code))]
struct MixLayer {
    pic: Option<Arc<Frame>>,
    opacity: f32,
    crop: Option<Crop>,
}

/// A virtual shot's crop: its rectangle (x0, y0, x1, y1 of the picture) and the shape
/// it is fitted as.
type Crop = ((f32, f32, f32, f32), (usize, usize));

/// Draws scenes: on the GPU when the compositor has one (§S.12 stage 1e), else — or once
/// that fails — on the CPU.
#[derive(Default)]
struct SceneDrawer {
    #[cfg(feature = "gpu")]
    gpu: Option<crate::gpu_scene::SceneGpu>,
    /// Why the GPU stopped drawing them, until the state is told.
    failed: Option<String>,
    /// The GPU's parts of the scenes drawn since this was zeroed, ms.
    timing: [f64; 3],
    /// The next mix's picture kept on the GPU ([`layers`](Self::layers)): for an output
    /// that sends it from there (§E.27). Taken by the drawing it is for.
    keep_mix: bool,
    /// The scene being drawn kept so (set from `keep_mix` for one drawing).
    // (Used by the GPU path only.)
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    keep: bool,
    /// Opaque scenes left on the GPU (the compositor takes them there; what needs their
    /// samples reads them back): set by the scene worker while the compositor is on the
    /// GPU. A 2160p scene read back each frame and uploaded again was two copies of 12 MB
    /// for nothing.
    // (Used by the GPU path only.)
    #[cfg_attr(not(feature = "gpu"), allow(dead_code))]
    keep_scenes: bool,
    /// The chroma scenes drawn on the CPU are laid out in (§S.2a: 4:2:0 for the scene
    /// worker while the CPU compositor works in 4:2:0).
    sampling: crate::frame::Sampling,
}

#[cfg(test)]
mod tests;
