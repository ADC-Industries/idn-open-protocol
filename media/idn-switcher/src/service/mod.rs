//! The switcher as a service (IDN as a server and libraries; the UI in the client):
//! the engine ([`Switcher`]) with what makes it a switcher to run day to day: its
//! commands by name (`POST /api/v1/<command>`'s), its setup kept between runs, undo and
//! setups, the show and its cues, files, lists and stream inputs, streams and recordings,
//! the starters and title templates, and the state that reports them all.
//! `idn-switcher` is this behind HTTP; a program embeds it with [`Service::start`].

// Without FFmpeg there are no files, streams or recordings: their parts go unused.
#![cfg_attr(not(feature = "ffmpeg"), allow(dead_code, unused_imports))]

use crate::address::{hide_addresses, hide_in_text, hide_password, whole_addresses, whole_copies};
use crate::frame::Frame;
use crate::{
    AudioSource, Kind, SlideAction, Slideshow, Source, Switcher, SwitcherConfig, TimerAction,
    TimerMode, Ycc,
};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod after_crash;
mod checked;
mod commands;
pub(crate) use commands::{ADMIN_NAMES, barred_from_cues, is_command};
mod destinations;
mod format;
#[cfg(feature = "ffmpeg")]
mod give_way;
mod held;
mod http;
mod inside;
mod library;
mod media;
pub mod problems;
mod rules;
mod saved;
mod setups;
mod shows;
pub mod state_schema;
mod store;
pub use format::saved_format;
mod streams;
pub mod typed;

pub use typed::{Command, InputRef};

mod files;
mod kept_program;
mod late_files;
mod lifecycle;
mod parsing;
mod read_later;
mod recordings;
mod report;
mod threads;
mod under_way;
use files::*;
pub use parsing::parse_format;
use parsing::*;
use under_way::UnderWay;

/// The machine's Node, once there: at the start, or reached after it
/// ([`Service::attach_node`]). Shared by the service, its media and its streams.
type NodeCell = Arc<OnceLock<Arc<idn_open_protocol::node::Node>>>;

/// The mixes as `mixes.json` keeps them, from the state to keep: buses by their inputs'
/// uids.
fn saved_mixes(st: &Value) -> Value {
    let uid = |id: &Value| setups::uid_of(st, id);
    st["mixes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            // (A wipe's soft edge and a luma wipe, its pattern by uid: as the program's.)
            let t = setups::saved_transition(&m["transition"], &uid);
            json!({"name": m["name"], "width": m["width"], "height": m["height"],
                "follow": m["follows_program"],
                "program": uid(&m["program"]), "preview": uid(&m["preview"]),
                "kind": t["kind"], "duration": t["duration"], "soft": t["soft"], "luma": t["luma"]})
        })
        .collect()
}

/// The streams and recordings of the program, and the inputs recorded on their own (ISO).
struct Streams {
    #[cfg(feature = "ffmpeg")]
    gateway: Arc<idn_ffmpeg::gateway::Gateway>,
    /// The program output's tap into `gateway`, held for its `Drop`: dropping it stops the
    /// program's pictures and sound reaching its streams and recordings. (It was dropped
    /// at the end of `Service::start`.)
    #[cfg(feature = "ffmpeg")]
    _program_tap: idn_open_protocol::api::Tap,
    #[cfg(feature = "ffmpeg")]
    ff: Arc<idn_ffmpeg::Ffmpeg>,
    /// What the timecodes of all its recordings count from: one for all its gateways.
    #[cfg(feature = "ffmpeg")]
    starts: Arc<idn_ffmpeg::gateway::StartClock>,
    /// ISO recordings by id (their file destination's id): each input's own encoder.
    #[cfg(feature = "ffmpeg")]
    isos: Mutex<std::collections::BTreeMap<u64, Iso>>,
    /// Own-encoder recordings and streams stopped: kept until their files are finished, and
    /// one whose file couldn't be until it is removed again (the state shows it).
    #[cfg(feature = "ffmpeg")]
    stopped: Mutex<Vec<Stopped>>,
    /// The inputs' own recordings giving way to the program.
    #[cfg(feature = "ffmpeg")]
    give_way: Mutex<give_way::GiveWay>,
    /// Changes to the streams, for the long poll.
    version: Mutex<u64>,
    /// Backup ingests (§S.30), by id: the stream they back up.
    pairs: Mutex<std::collections::BTreeMap<u64, u64>>,
    /// Recordings of what a stream sends (§S.30), by id: the stream.
    records: Mutex<std::collections::BTreeMap<u64, u64>>,
    /// Each destination live now: since when (Unix seconds), for the ON AIR / REC timers.
    live_since: Mutex<std::collections::BTreeMap<u64, u64>>,
    /// Streams' names for people (`name`, else the server's host), by id.
    names: Mutex<std::collections::BTreeMap<u64, String>>,
    /// Streams' addresses as given, their keys in them, by id: for `address_whole` only
    /// (the gateway's status has them masked).
    urls: Mutex<std::collections::BTreeMap<u64, String>>,
    /// The streams started from a saved destination (`go_live`), by id: the destination's.
    saved: Mutex<std::collections::BTreeMap<u64, String>>,
    /// The health watch (§S.30): each stream's and recording's last health.
    watch: Mutex<std::collections::BTreeMap<u64, problems::Watched>>,
    /// Each stream's and recording's sent rate (unix seconds, kbit/s) over the last two
    /// minutes, sampled by the health watch, by id.
    history: Mutex<std::collections::BTreeMap<u64, std::collections::VecDeque<(u64, u32)>>>,
    /// The machine's Node: alerts go on to the Site Manager.
    node: NodeCell,
    /// Where recordings may be written besides the Node's media folder as it is now
    /// (§S.17a): as [`Media`]'s.
    roots: Vec<std::path::PathBuf>,
    /// The switcher's own files' folder ([`files_dir_in`]).
    own_files: std::path::PathBuf,
    /// The switcher's own folder for recordings ([`files::recordings_dir`]); `None`: no home
    /// to have one in.
    recordings: Option<std::path::PathBuf>,
    /// The library on this machine, and whether recordings go in it.
    places: Mutex<recordings::Places>,
    /// How recordings are made (the `recordings` command's settings but the place).
    settings: Mutex<state_schema::RecordingSettings>,
    /// The look at the library's disk under way.
    look: recordings::Look,
    /// Says and takes away the marks of the recordings in the library.
    marks: recordings::Marks,
    /// The recordings under way, by id: where each one's file is.
    recorded: Mutex<std::collections::BTreeMap<u64, recordings::Recorded>>,
    /// The switcher's typed events (§S.37), shared with the service.
    events: Arc<idn_web::problems::Events>,
    /// Each destination's counters and typed reason at the last look (§S.37): dropped
    /// packets, skipped pictures, the reason said, the state.
    seen: Mutex<std::collections::BTreeMap<u64, StreamSeen>>,
}

/// A destination at the last look (§S.37): dropped packets, skipped pictures, the typed
/// reason said, the state as the API says it.
type StreamSeen = (u64, u64, Option<&'static str>, &'static str);

/// A stream's video rate never goes under this while it adapts, by default (Mbit/s).
const STREAM_FLOOR_MBPS: f64 = 1.5;

/// A recording with an encoder of its own: one input on its own (ISO), or the program with
/// extra sound tracks. Its gateway, the file's destination, and the taps that feed it.
#[cfg(feature = "ffmpeg")]
struct Iso {
    /// The input recorded on its own (ISO), else `None` (the program with tracks, or a mix).
    input: Option<u32>,
    /// That input's label, as last seen (`""`: none).
    label: String,
    /// The mix streamed or recorded (§S.15), if it is one, and its name: a mix removed
    /// and made again under that name (a setup loaded) is taken up again.
    mix: Option<u32>,
    mix_name: Option<String>,
    gateway: Arc<idn_ffmpeg::gateway::Gateway>,
    dest: u64,
    tap: IsoTaps,
}

/// An own-encoder recording or stream stopped ([`Streams::stopped`]).
#[cfg(feature = "ffmpeg")]
struct Stopped {
    /// The destination's id, and as in its [`Iso`].
    dest: u64,
    input: Option<u32>,
    label: String,
    /// The pictures its tap left out.
    skipped: u64,
    mix: Option<u32>,
    gateway: Arc<idn_ffmpeg::gateway::Gateway>,
}

/// What feeds an own-encoder recording.
#[cfg(feature = "ffmpeg")]
enum IsoTaps {
    /// Held for their `Drop`: dropping stops what feeds the recording.
    Input { tap: crate::InputTap },
    Tracks {
        _pictures: idn_open_protocol::api::Tap,
        _sound: crate::TracksTap,
    },
    /// A mix's output (§S.15), streamed or recorded on its own encoder.
    Mix { _tap: idn_open_protocol::api::Tap },
}

#[cfg(feature = "ffmpeg")]
impl IsoTaps {
    /// The pictures left out before the encoder (an input's own recording).
    fn skipped(&self) -> u64 {
        match self {
            IsoTaps::Input { tap } => tap.skipped_pictures(),
            _ => 0,
        }
    }
}

/// Settings by input, by the name of the file they are kept in.
type SettingsByFile = std::collections::BTreeMap<&'static str, serde_json::Map<String, Value>>;

/// The switcher as a service ([`Service::start`]): the engine with its commands by name,
/// its saved setup, show, files, streams and recordings, and the HTTP API's answers.
pub struct Service {
    sw: Arc<Switcher>,
    /// Saved preset inputs and virtual shots whose camera isn't here yet (§S.21): made
    /// when that input appears, kept in `sources.json` meanwhile.
    pending_shots: Mutex<Vec<Value>>,
    /// Saved inputs still to be made: those that couldn't be (a video on a drive not there
    /// yet), and those whose making waits on the network, which nothing else waits for.
    /// Each holds its place among the inputs ([`Source::Waiting`]: its id, uid and label),
    /// stays saved as it was, and is tried again every [`RETRY_EVERY`] and once a Node is
    /// there. Each a problem meanwhile. (Taken before the engine's locks, never while one
    /// is held.)
    unrestored: Mutex<Vec<Unmade>>,
    /// Held while a setup is loaded, while one of `unrestored` is added, and while an undo
    /// puts one back: no input of one setup is made in another, none twice, and none is
    /// taken for the one an undo just put back. Not while an input's files are fetched or
    /// its server is waited for: it is added with what was opened then
    /// ([`media::Ready`]), so a setup never waits for that.
    restoring: Mutex<()>,
    /// Asks for `unrestored` to be tried now; gone with the service, or once it is closed
    /// (`None`), which ends their thread.
    retry_now: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    /// Changes of titles and lists that wait for their files.
    changes: read_later::Changes,
    /// Its folder, and every file of what it keeps there.
    store: Arc<store::Store>,
    /// The settings kept for each input, each saved by a thread of its own
    /// ([`Service::keep_by_input`]).
    kept_settings: OnceLock<Vec<Arc<setups::KeptSetting>>>,
    /// Held while a stream or recording is started, by a command or again after a crash: two
    /// asks at once would both find one not running. Taken before every other lock, for that
    /// moment only: its file is made before ([`Streams::file_for`]), as a disk may be slow.
    starting: Mutex<()>,
    /// A cue's web request or OSC message may go to this machine
    /// ([`SwitcherConfig::local_cue_web`]).
    local_cue_web: bool,
    /// Saved scene items whose input isn't here, by the scene's uid: kept the same way.
    unplaced_items: Mutex<std::collections::BTreeMap<String, Vec<saved::Unplaced>>>,
    /// Saved global layers whose input isn't here, by id, as saved (§S.5).
    unplaced_globals: Mutex<std::collections::BTreeMap<u64, Value>>,
    /// Inputs' saved settings that couldn't be given back (a LUT file not there), by the
    /// setting's field and the input's id: kept in their file as saved, tried again, and
    /// shown as a problem, until the input has that setting or it is set by a command.
    unapplied: Mutex<std::collections::BTreeMap<(&'static str, u32), Unapplied>>,
    /// The settings by input of the setup loaded last, by their file, and the count of
    /// setups ([`setup_gen`](Self::setup_gen)) they are of: taken from here, not from the
    /// files, which a full disk may have kept as the last setup's.
    loaded_settings: Mutex<(u64, SettingsByFile)>,
    /// The setup that was being loaded when the switcher ended: its files and the last one's
    /// are mixed, a problem until a setup is loaded or saved.
    half_loaded: Mutex<Option<String>>,
    /// Saved mixes that couldn't be made for a reason that isn't theirs, as saved: kept in
    /// `mixes.json` for the next start.
    unmade_mixes: Mutex<Vec<Value>>,
    /// The saved shots that couldn't be made though their camera is here: said once.
    shot_troubles: idn_common::log::Troubles,
    /// The monitor's saved sound card that couldn't be opened: kept as saved and tried again
    /// until a command sets another.
    monitor_card: Mutex<Option<saved::CardWanted>>,
    /// Held while the monitor's card is set or tried again. (Opening one can take seconds:
    /// never waited for by the state.)
    monitor_opening: Mutex<()>,
    /// Held while a command sets one of these settings or a saved one is tried again: one
    /// just cleared doesn't come back.
    applying: Mutex<()>,
    /// The program's settings as kept (`program.json`).
    kept_program: kept_program::KeptProgram,
    /// What comes back by itself after a crash: what is on air, what streams and records.
    back: Arc<after_crash::Back>,
    streams: Arc<Streams>,
    media: Media,
    /// The streams' and media players' state as last looked at, shared by every long-poll
    /// client.
    outside: http::OutsideLook,
    /// Outputs full screen on this machine's displays (idn-display §D.3).
    displays: crate::displays::Displays,
    /// The show: the cue list and where it is (§S.27), and its last error.
    show: Mutex<crate::show::Runner>,
    /// Errors from cues' actions, by cue (kept until that cue fires again).
    show_errors: Arc<Mutex<ShowErrors>>,
    /// A count of the show's changes (the clients' long poll wakes on it).
    show_version: Arc<std::sync::atomic::AtomicU64>,
    /// The CPU time last looked at: when, how much, and the % worked out then.
    cpu_seen: Mutex<Option<(Instant, Duration, f64)>>,
    /// Its GPU use, looked at most every 500 ms: when, the share, the counters.
    gpu_seen: Mutex<(
        Option<Instant>,
        Option<f64>,
        idn_common::gpu_load::ProcessGpu,
    )>,
    /// Undo and redo of the setup's edits (§S.28).
    undo: Mutex<UndoLog>,
    /// Counts setups loaded (§S.28): what is kept for each input is read again.
    setup_gen: std::sync::atomic::AtomicU64,
    /// The last change applied per client and control over HTTP (per-control sequence
    /// numbers, `X-IDN-Seq`).
    seq: Mutex<idn_web::events::Sequencer>,
    /// Every change, who made it and from where (`audit.jsonl` in its folder; §S.35).
    audit: Arc<idn_web::audit::Audit>,
    /// Site-signed tokens for the switcher on this machine, checked with its Node's site
    /// membership (idn-site-manager.md §SM.3.5); all refused while there is no Node.
    tokens: Arc<idn_web::TokenCheck>,
    /// The machine's Node, once there.
    node: NodeCell,
    /// Typed failure events (§S.37): the push channel's, the Site Manager's log through
    /// the Node (rate-limited).
    events: Arc<idn_web::problems::Events>,
    /// Its threads: stopped with it, and those that failed.
    threads: threads::Threads,
    /// The failure watch's memory between rounds (§S.37).
    watcher: Mutex<problems::Watcher>,
    /// How long [`Service::stop`] waits for the engine's end
    /// ([`SwitcherConfig::stop_wait`]).
    stop_wait: Duration,
    /// A recording's file wasn't finished when it was closed ([`Streams::close`]).
    left_unfinished: std::sync::atomic::AtomicBool,
    /// It is being closed ([`Service::close`]): the push channels and the long polls end.
    closing: std::sync::atomic::AtomicBool,
    /// This process is the switcher's own program, which ends to start again with a new
    /// format. A program that hosts the service is never ended by it.
    own_program: std::sync::atomic::AtomicBool,
    /// The engine hasn't ended while the service is there. (Last: its players, streams and
    /// screens go before it.)
    _alive: crate::engine::Alive,
}

/// A saved input still to be made: the input that holds its place, how it is kept, and why
/// it isn't here (none of its secrets).
#[derive(Clone)]
struct Unmade {
    id: u32,
    saved: Value,
    error: String,
}

/// A saved setting not given back: why, and when it was last tried.
struct Unapplied {
    error: String,
    tried: Instant,
}

/// The errors of cues' actions (§S.27), each with its cue's place, the last few only; and
/// a count moved each time the cues move or the show is replaced, so an error found after
/// that (a web or OSC action's, on its own thread) isn't put under the cue now at the
/// place its cue had.
#[derive(Debug, Default)]
struct ShowErrors {
    list: Vec<(usize, String)>,
    moved: u64,
}

impl ShowErrors {
    /// Errors kept.
    const KEPT: usize = 5;

    /// Cue `k`'s error, the oldest let go past [`KEPT`](Self::KEPT).
    fn add(&mut self, k: usize, e: String) {
        self.list.push((k, e));
        let extra = self.list.len().saturating_sub(Self::KEPT);
        self.list.drain(..extra);
    }

    /// The cues moved: `new_of(k)` is where cue `k` is now (`None`: gone or changed, its errors
    /// go).
    fn follow(&mut self, new_of: impl Fn(usize) -> Option<usize>) {
        self.list.retain_mut(|(k, _)| match new_of(*k) {
            Some(j) => {
                *k = j;
                true
            }
            None => false,
        });
        self.moved += 1;
    }

    /// The show replaced as a whole: its errors gone.
    fn clear(&mut self) {
        self.follow(|_| None);
    }
}

/// One step back or forward (§S.28): the command that does it, and what it is.
#[derive(Debug, Clone)]
struct Step {
    what: String,
    cmd: String,
    body: Value,
}

/// The setup's edits that can be undone (not the live show: cuts, a layer shown or hidden,
/// transitions).
#[derive(Debug, Default)]
struct UndoLog {
    back: Vec<Step>,
    forward: Vec<Step>,
    /// Inputs made again by an undo: their old id → the new one.
    ids: std::collections::BTreeMap<u64, u64>,
}

/// Why a saved input whose making waits on the network isn't here, until it was tried.
const NOT_ANSWERED: &str = "waiting for its address, or the site's library, to answer";
/// The same of one at an address this side listens at, until its sender has come: nothing is
/// wrong with it.
const WAITS_FOR_SENDER: &str = "waiting for its sender";
/// The same of one made from a file whose disk doesn't answer.
const DISK_NOT_ANSWERED: &str = "waiting for the disk its file is on to answer";

/// How long the start, or a setup's load, waits for the files of one saved input to open;
/// once one took longer, the next aren't waited for.
const FILE_WAIT: Duration = Duration::from_secs(2);

/// How long `add_input` waits for a new input's files to open, unless it is set
/// ([`ServiceConfig::open_wait`]).
const OPEN_WAIT: Duration = Duration::from_secs(5);

/// How often the saved inputs still to be made are tried again.
const RETRY_EVERY: Duration = Duration::from_secs(30);

/// Saved inputs that ask the site's library at once, at most.
const LIBRARY_TRIES: usize = 4;
/// Saved inputs whose files on this machine are opened at once, and how long one waits for
/// its turn: those on a disk that hangs don't hold up the others for longer.
const FILE_TRIES: usize = 4;
const FILE_TURN: Duration = Duration::from_secs(10);

/// How often a file that couldn't be saved is written again.
const SAVE_AGAIN: Duration = Duration::from_secs(10);

/// Steps kept each way.
const UNDO_STEPS: usize = 100;

/// The scenes, kept in the state directory.
const SCENES_FILE: &str = "scenes.json";
/// The global layers (§S.5), their inputs by uid (as every file here names an input).
const GLOBALS_FILE: &str = "global-layers.json";
/// The multiview's layout and whether it is sent (§S.7).
const MULTIVIEW_FILE: &str = "multiview.json";
/// The inputs kept receiving while not in use (§S.3), by uid.
const KEEP_ACTIVE_FILE: &str = "keep-active.json";
/// The mixes, kept in the state directory.
const MIXES_FILE: &str = "mixes.json";
/// The inputs but the scenes, each with its `uid` and label (§S.28).
const SOURCES_FILE: &str = "sources.json";
/// Inputs' filters, by uid (§S.17).
const FILTERS_FILE: &str = "filters.json";
/// Cameras' control, by uid (§S.21).
const CAMERAS_FILE: &str = "cameras.json";
/// Inputs' delays (`input_delay`: `{picture_ms, sound_ms}`), by uid (§S.28). (The file
/// keeps its name from when it held one number per input: a number alone is read as a
/// sound delay.)
const AUDIO_OFFSETS_FILE: &str = "audio-offsets.json";
/// Inputs' settings for interlaced pictures (`input_fields`: `{deinterlace, order}`), by uid.
const INPUT_FIELDS_FILE: &str = "input-fields.json";
/// Scenes' desk snapshots recalled as they go live, by uid.
const SCENE_SNAPSHOTS_FILE: &str = "scene-snapshots.json";
/// Title templates, by name; timers (§S.19).
const TEMPLATES_FILE: &str = "templates.json";
const TIMERS_FILE: &str = "timers.json";
/// The monitor's volume, mute, preview and sound card (§S.24).
const MONITOR_FILE: &str = "monitor.json";
/// The compositor's chroma setting, "4:2:2 for graphics" and hold (§S.2a).
const CHROMA_FILE: &str = "chroma.json";
/// How the compositor mixes the program (§S.9): its setting, and its shoulder's.
const MIXING_FILE: &str = "mixing.json";
/// What the frame clock follows (`clock`).
const CLOCK_FILE: &str = "clock.json";
/// The memory delayed pictures may take, and who pays where it isn't enough (`delay_memory`).
const DELAY_MEMORY_FILE: &str = "delay-memory.json";
/// How sources are found (`mdns_fallback`).
const NETWORK_FILE: &str = "network.json";
/// Where recordings go (`recordings`).
const RECORDINGS_FILE: &str = "recordings.json";
/// What each screen shows (idn-display §D.3).
const SCREENS_FILE: &str = "screens.json";
/// The show loaded, and the shows saved by name (§S.27).
const SHOW_FILE: &str = "show.json";
const SHOWS_FILE: &str = "shows.json";
/// Setups saved by name (§S.28): `setups/<name>.json`, the files a setup is made of.
const SETUPS_DIR: &str = "setups";
const SETUP_FILES: &[&str] = &[
    SOURCES_FILE,
    GLOBALS_FILE,
    SCENES_FILE,
    MIXES_FILE,
    MULTIVIEW_FILE,
    KEEP_ACTIVE_FILE,
    FILTERS_FILE,
    CAMERAS_FILE,
    AUDIO_OFFSETS_FILE,
    INPUT_FIELDS_FILE,
    SCENE_SNAPSHOTS_FILE,
    TIMERS_FILE,
    SHOW_FILE,
];
/// The files that keep one setting of each input, by its uid.
const SETTING_FILES: &[&str] = &[
    KEEP_ACTIVE_FILE,
    FILTERS_FILE,
    CAMERAS_FILE,
    AUDIO_OFFSETS_FILE,
    INPUT_FIELDS_FILE,
    SCENE_SNAPSHOTS_FILE,
];
/// The setup loaded last.
const SETUP_CURRENT: &str = "setup-current.txt";
/// The setup being loaded: there only while its files take the place of the last one's.
const SETUP_LOADING: &str = "setup-loading.txt";
/// The files marked bad ([`crate::clips`]).
#[cfg(feature = "ffmpeg")]
const BAD_FILES_FILE: &str = "bad-files.json";
/// The Planning Center personal access token (this machine only; never in the state).
const PCO_FILE: &str = "planning-center.json";

/// The switcher's own files' folder (`files` in its folder): the one place of its own
/// that inputs, pictures, titles' data and recordings may use. Not the folder itself,
/// which holds its credentials (stream keys, the Planning Center token;
/// a title's data source could read them).
fn files_dir_in(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join(FILES_DIR)
}

const FILES_DIR: &str = "files";

/// Media files and stills as inputs: each plays into an output of its own on this machine
/// (not announced), which the switcher takes like any source.
struct Media {
    #[cfg(feature = "ffmpeg")]
    ff: Arc<idn_ffmpeg::Ffmpeg>,
    /// The program's rate: files' pictures above it aren't downloaded or converted.
    #[cfg(feature = "ffmpeg")]
    fps: (u32, u32),
    /// The program is HDR: files' 10-bit pictures go in as they are. An SDR program's
    /// inputs take 8 bits, so they aren't made for one.
    #[cfg(feature = "ffmpeg")]
    ten_bit: bool,
    /// The outputs files and lists play into: unlisted, in a group of their own. The last
    /// is for those opened now; one from before a Node was there stays for what plays.
    #[cfg(feature = "ffmpeg")]
    publishers: Mutex<Vec<Arc<idn_open_protocol::api::Publisher>>>,
    #[cfg(feature = "ffmpeg")]
    players: Mutex<std::collections::BTreeMap<u32, (String, crate::clips::FilePlays)>>,
    /// The compositor's GPU: files' pictures decoded there stay there (§E.27).
    #[cfg(all(feature = "ffmpeg", feature = "gpu"))]
    gpu: Option<idn_open_protocol::gpu::GpuHandIn>,
    /// Lists (§S.18), by input: how each was made (for `sources.json`) and its player.
    #[cfg(feature = "ffmpeg")]
    lists: Mutex<std::collections::BTreeMap<u32, (Value, crate::clips::ListPlays)>>,
    /// The switcher is told to do without the IDN Node ([`ServiceConfig::no_node`]).
    no_node: bool,
    /// How long a new input's files are waited for ([`ServiceConfig::open_wait`]).
    open_wait: Duration,
    /// Stream inputs (§S.22), by input: the address and its `idn-codec ingest`.
    streams_in: Mutex<std::collections::BTreeMap<u32, (String, crate::streams::StreamIn)>>,
    /// The file inputs that loop (kept with the setup, §S.28).
    #[cfg(feature = "ffmpeg")]
    looping: Mutex<std::collections::BTreeSet<u32>>,
    /// Where files are found. Shared with the thread that tries saved inputs again, which
    /// waits for files with this alone, not with the whole service.
    files: Arc<MediaFiles>,
}

/// Where the media's files are found: the allowed folders and the site's library. Nothing
/// that plays or sends is in it.
struct MediaFiles {
    /// The machine's Node: its media folder (relative names) and the site's library.
    node: NodeCell,
    /// The Node was reached after the start: files found in the switcher's own folder until
    /// then are still.
    late: std::sync::atomic::AtomicBool,
    /// The folders local files may be in besides the Node's media folder as it is now
    /// (§S.17a): the titles' data folders (the switcher's own, the media folder at start)
    /// and the recordings folder.
    roots: Vec<std::path::PathBuf>,
    /// The switcher's own files' folder ([`files_dir_in`]): where names are looked for
    /// without a Node.
    own: std::path::PathBuf,
    /// The site's library with its catalog, kept a while: a list of library items found the
    /// library and fetched its whole catalog for each item.
    library: library::Libraries,
    /// The library's files being fetched now, by where they go: one asked for twice is
    /// fetched once.
    fetching: Arc<UnderWay<std::path::PathBuf>>,
    /// The saved inputs being tried now, by id: none is tried twice at once.
    trying: Arc<UnderWay<u32>>,
    /// Those of them that ask the site's library, [`LIBRARY_TRIES`] at most.
    asking: Arc<UnderWay<u32>>,
    /// Those of them that open a file on this machine, [`FILE_TRIES`] at most.
    opening: Arc<UnderWay<u32>>,
    /// The titles' pictures read lately.
    titles_read: media::TitlesRead,
    /// The holds on the library's files the inputs are made from.
    held: held::HeldFiles,
    /// How files and lists are played, and the files marked bad.
    #[cfg(feature = "ffmpeg")]
    clips: Arc<crate::clips::Clips>,
}

/// The starters built in (G6, §S.32).
const STARTERS: &str = include_str!("../starters.json");

/// How a program starts the switcher service ([`Service::start`]): the fields it needs, and
/// `..Default::default()` for the rest.
#[derive(Clone, Default)]
pub struct ServiceConfig {
    /// The engine's: name, format, HDR, outputs, GPU. The service sets some of its fields
    /// itself: `rate` (see [`rate`](Self::rate)), `codec` and `out_codec`, and with a Node
    /// `secure` and `node`.
    pub switcher: SwitcherConfig,
    /// Its folder (saved setup, shows, templates, setups); default the switcher's state
    /// folder (`idn_common::paths::program_dir("switcher")`). Two services running at once
    /// each need one of their own.
    pub dir: Option<std::path::PathBuf>,
    /// Network sources taken as inputs at the start (before the saved setup is restored).
    pub inputs: Vec<String>,
    /// The machine's IDN Node: site encryption, the desks' feeds, the machine's rate.
    /// `None`: the one in `switcher.node`, if any; with neither the outputs are sent
    /// unencrypted, unless `switcher.secure` is given
    /// ([`SecureConfig::refusing`](idn_open_protocol::secure::SecureConfig::refusing): no
    /// receiver is taken until a start with the Node).
    pub node: Option<Arc<idn_open_protocol::node::Node>>,
    /// Do without the machine's IDN Node (`--no-node`): the stream inputs' program, which
    /// sends each stream as a source, sends it unencrypted. Off (the default): that
    /// program connects to the Node by itself, and waits for it until it answers.
    pub no_node: bool,
    /// Its own sound rate, else the machine's given, else asked of the Node, else 48 kHz
    /// (`switcher.rate` isn't used).
    pub rate: Option<u32>,
    pub machine_rate: Option<u32>,
    /// The folder recordings go in, made when missing; `None`: `Videos/IDN Recordings` in
    /// the user's home. A folder of this machine, and not one the switcher's own folder is
    /// in: local files are read from it too (§S.17a).
    pub recordings: Option<std::path::PathBuf>,
    /// File and list inputs decoded in this process (`--clips-in-process`), not by a
    /// program of their own each, `idn-codec`. Off (the default): a file whose decoding
    /// crashes ends its own player, and the switcher's program goes on; each picture is
    /// copied once more, and none stays on the GPU that decoded it. On: neither, and such a
    /// file ends the switcher; one that hangs its decoder or the graphics driver is seen by
    /// nobody, and its input stands still until it is removed. Picture files are read likewise, by a program or here.
    pub clips_in_process: bool,
    /// When a file that ends its player, or the program reading it (a picture), is no longer
    /// tried.
    pub bad_clip: BadClip,
    /// What a file or list input's player that starts while the machine's IDN Node is away does
    /// (`--clip-node-away`).
    pub clip_node_away: ClipNodeAway,
    /// The largest pictures read (stills, slides, titles' pictures, masks), and how long
    /// reading one may take.
    pub pictures: PictureBounds,
    /// How long `add_input` waits for the files of a new input (`file`, `list`, `slideshow`)
    /// to open (`--open-wait`); `None`: 5 s. One whose disk or server hasn't answered by
    /// then is added all the same: it says what it waits for, and comes in once it answers.
    pub open_wait: Option<Duration>,
    /// How the GPU compositor mixes the program (`--mixing`), whatever was saved; `None`: as
    /// saved, else as `switcher.mixing` says (`auto`).
    pub mixing: Option<crate::mixing::MixingSetting>,
}

/// When a file that ends the program playing it is given up: not tried again until it
/// changes, or someone plays it by hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadClip {
    /// So many players it ended (`--bad-clip`; 0: it is never given up)...
    pub deaths: u32,
    /// ...within this long (`--bad-clip-within`).
    pub within: Duration,
    /// Players of several inputs that a file ended no further apart than this count as one
    /// (`--bad-clip-together`): it was one event that ended them all, a graphics driver
    /// starting again, say. 0: at the same instant only.
    pub together: Duration,
    /// A player that says nothing for this long, not even that it is alive, hangs
    /// (`--clip-silent`): it is ended, counted and started again. It says so only while what
    /// plays in it gets on (decoding, the graphics driver, sending) or waits for its file. 0:
    /// never.
    pub silent: Duration,
}

impl Default for BadClip {
    fn default() -> Self {
        BadClip {
            deaths: 3,
            within: Duration::from_secs(60),
            together: Duration::from_secs(2),
            silent: Duration::from_secs(5),
        }
    }
}

/// What a player of its own ([`ServiceConfig::clips_in_process`] off) does that starts while the
/// machine's IDN Node, whose encryption it uses, doesn't answer: one started again after it
/// ended, say. (One that plays goes on without the Node either way.)
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClipNodeAway {
    /// It plays after 2 s, and sends to its switcher unencrypted, on 127.0.0.1 only, until the
    /// Node is back (`unencrypted`).
    #[default]
    Unencrypted,
    /// It waits for the Node for as long as it takes, and its input stands still (`wait`).
    Wait,
}

impl ClipNodeAway {
    /// As the command line and the state say it.
    pub fn name(self) -> &'static str {
        match self {
            ClipNodeAway::Unencrypted => "unencrypted",
            ClipNodeAway::Wait => "wait",
        }
    }
}

impl std::str::FromStr for ClipNodeAway {
    type Err = String;
    fn from_str(s: &str) -> Result<ClipNodeAway, String> {
        [ClipNodeAway::Unencrypted, ClipNodeAway::Wait]
            .into_iter()
            .find(|w| w.name() == s)
            .ok_or_else(|| "\"unencrypted\" or \"wait\"".into())
    }
}

/// The largest picture file that is read, and how long that may take: one past a size is
/// refused before it is decoded, one that takes longer though its file was read counts as one
/// that ended the program reading it ([`BadClip`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureBounds {
    /// Width times height (`--picture-megapixels`).
    pub pixels: u64,
    /// The file's bytes (`--picture-mb`).
    pub bytes: u64,
    /// So long for its file to be read, and again for it to be decoded (`--picture-wait`).
    pub within: Duration,
}

impl Default for PictureBounds {
    fn default() -> Self {
        PictureBounds {
            // (The largest cameras' and telephones' pictures, and a wall's.)
            pixels: 120_000_000,
            bytes: 512 << 20,
            within: Duration::from_secs(20),
        }
    }
}

#[cfg(test)]
mod tests;
