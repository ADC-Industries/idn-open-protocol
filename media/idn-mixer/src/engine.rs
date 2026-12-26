//! The running desk (spec/extensions/idn-mixer.md §M.1, §M.3–M.5): inputs from the
//! routing matrix through the machine's Node, the desk on its 2 ms clock, the buses out
//! as an IDN source, commands, snapshots and meters.

use crate::card::{CardIn, CardOut, Cards};
use crate::desk::{
    BUS_STRIPS, BUTTONS, Bus, Button, Channel, ChannelPreset, DCA, Dca, Desk, Insert, MUTE_GROUPS,
    MuteGroup, Settings, Talkback, bus_strip_name, named_bus,
};
use crate::dsp::to_db;
use crate::plugins::{self, Plugins};
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::{
    AudioBlock, AudioOptions, Output, OutputConfig, Publisher, PublisherConfig,
};
use idn_open_protocol::audio::{Lane, LaneConfig, Mixer};
use idn_open_protocol::node::Node;
use idn_open_protocol::node::routing::{
    AudioReceiver, ReceiverKind, Router, RouterConfig, RouterEvent,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod workers;
use workers::*;

mod commands;
pub mod controls;
pub mod describe;
mod feedback;
mod network_routing;
mod osc_link;
mod problems;
pub mod scoped;
mod state;
pub use controls::controls;
pub use state::{BehindState, DeskState, InputOrigin, InputSource};

/// The site's transmitters' origins: `HOST (name)` → (machine, origin) (§M.28.3).
type SiteOrigins =
    std::collections::HashMap<String, (String, idn_open_protocol::node::routing::AudioOrigin)>;
/// A network-audio device's receive channels' subscriptions, `(device, channel)` each.
type RingSubs = Vec<Option<(String, String)>>;

mod console_plugins;
mod edit;
mod endpoints;
mod front;
mod iem_api;
mod iem_link;
mod markers;
mod moves;
mod offline;
pub use offline::OfflineConfig;
mod player;
mod recording;
mod render;
mod snapshots;
mod startup;
mod state_files;
mod switcher_link;
pub mod typed;
mod x32_link;

/// How to start.
#[derive(Clone)]
pub struct ConsoleConfig {
    /// The routable receiver's and the output's name. Default "Mixer".
    pub name: String,
    /// Processing channels (1–64). Default 32. `channel_count` ([`Console::channel_count`])
    /// keeps another number for the next start; it counts only when it is given here:
    /// `saved_channel_count(&state_dir).unwrap_or(32)`.
    pub channels: usize,
    /// Desk inputs: the routable receiver's channels, which the input patch gives the
    /// channels (§M.11). Default 64.
    pub inputs: usize,
    /// Desk outputs: the output's channels, which the output patch fills. Default 64.
    pub outputs: usize,
    /// The machine's IDN Node: inputs come from the routing matrix through it.
    pub node: Option<Arc<Node>>,
    pub secure: Option<idn_open_protocol::secure::SecureConfig>,
    /// Announce on mDNS (default on; off in tests).
    pub mdns: Option<bool>,
    pub discovery_server: Option<String>,
    /// Each input lane's buffer, ms (10: the low-latency mode, §A.10). With `adaptive`,
    /// only where this machine's programs' lanes are held at most.
    pub latency_ms: u32,
    /// Each source's lane adapts to its path (roadmap R.30), all of them in line (the
    /// desk's channels stay aligned): a network source from its path's start, this
    /// machine's programs from their block and a little room. On by default;
    /// `--latency MS` holds one latency instead.
    pub adaptive: bool,
    /// Samples a block (32, 64, 128 or 256: `desk::BLOCKS`; `--block`); any other value
    /// is ignored. `None` (or ignored): as the desk was saved (its Setup's choice), else
    /// the machine's default (the `IDN_DESK_BLOCK` switch, else 128).
    pub block: Option<usize>,
    /// The desk's sample rate, asked for (`--rate`): wins over its saved one (§N.40).
    pub rate: Option<u32>,
    /// The machine's rate as its Node gave it in the command (`--machine-rate`: a Node
    /// service starts again with a new one); `None`: asked of the Node at the start.
    pub machine_rate: Option<u32>,
    /// Where snapshots are kept (`snapshots.json`); `None`: in memory only.
    pub state_dir: Option<PathBuf>,
    /// The plugin host program, run as it is; `None`: `IDN_PLUGIN_HOST`, else the helper
    /// `idn-plugin-host` (`idn_plugin_host::default_host_program`).
    pub plugin_host: Option<PathBuf>,
    /// A plugin that couldn't be loaded is tried again after the first of these, then twice
    /// as long each time up to the second. Default 5 s and 60 s.
    pub plugin_retry: (Duration, Duration),
    /// A sound card's inputs on the desk's channels, and the desk's outputs on a card,
    /// directly (§M.6).
    pub card_in: Option<CardIn>,
    pub card_out: Option<CardOut>,
    /// A network-audio device on this machine as the desk's sound card (roadmap R.33,
    /// [`crate::netaudio`]): the desk works in its rings directly, on site time.
    pub network_audio: Option<crate::netaudio::NetAudioConfig>,
    /// Where multitrack recordings go (§M.13), a folder each; `None`: `recordings` in the
    /// state directory (without one, in the desk program's folder,
    /// `idn_common::paths::program_dir("mixer")`).
    pub recordings: Option<PathBuf>,
    /// The media library's root folder on this machine (§M.34): recordings go in its
    /// `Recordings` by default ([`Console::use_library`] changes it later). `None`: none.
    pub library: Option<PathBuf>,
    /// The track player's tracks (§M.32), a folder each; `None`: `tracks` in the state
    /// directory (without one, in the desk program's folder).
    pub tracks: Option<PathBuf>,
    /// The X32 whose preamps the desk controls (`--x32`, §M.23.1): put in the desk's
    /// `x32` setting at the start (which the `desk` command changes later). `None`: as
    /// saved.
    pub x32: Option<String>,
    /// The IEM flow for phones on the network (§M.26, idn-iem.md).
    pub iem: crate::iem::IemConfig,
    /// What checks site-signed tokens (an embedder's own, or tests'); `None`: the Node's
    /// site membership, with a Node.
    pub token_check: Option<Arc<idn_web::TokenCheck>>,
    /// An offline desk (§M.33; [`Console::start_offline`]): it plays recordings through
    /// its channels and makes exports, and sends nothing to the network: no IDN output,
    /// no endpoints, no IEM flow, no Node, no X32, no network-audio device. Its outputs
    /// go to `card_out` at most.
    pub offline: bool,
    /// An offline desk's recording folder is a mirror the machine's Node keeps of one
    /// in the site's library (idn-node.md §N.49): the Node is asked about an edit list
    /// before it is made (`idn_library::recording::ask`).
    pub mirror: bool,
    /// Where an offline desk's exports stored on this machine go, a folder each (outside
    /// the media library: one in it is refused); `None`: `exports` in the state directory
    /// (without one, in the desk program's folder).
    pub exports: Option<PathBuf>,
    /// Where the mix versions kept on this machine only are (§M.36), a folder a
    /// recording; give every desk of a machine the same folder. `None`: `versions` in
    /// the state directory.
    pub versions: Option<PathBuf>,
}

impl Default for ConsoleConfig {
    fn default() -> Self {
        ConsoleConfig {
            name: "Mixer".into(),
            channels: 32,
            inputs: 64,
            outputs: 64,
            node: None,
            secure: None,
            mdns: None,
            discovery_server: None,
            latency_ms: 10,
            adaptive: true,
            block: None,
            rate: None,
            machine_rate: None,
            state_dir: None,
            plugin_host: None,
            plugin_retry: (
                crate::plugins::faults::RETRY_FIRST,
                crate::plugins::faults::RETRY_MOST,
            ),
            card_in: None,
            card_out: None,
            network_audio: None,
            recordings: None,
            library: None,
            tracks: None,
            x32: None,
            iem: Default::default(),
            token_check: None,
            offline: false,
            mirror: false,
            exports: None,
            versions: None,
        }
    }
}

/// Who talks on each routed input (its source's name): each talker's name and lasting id
/// (where the sender gives one), and when last told.
pub(crate) type Talkers = BTreeMap<String, (Vec<(String, Option<String>)>, Instant)>;

/// A host-fed input lane and its channels' map to desk inputs (channel, desk input).
type HostFeed = (Arc<Lane>, Arc<[(usize, u16)]>);

struct Shared {
    cfg: ConsoleConfig,
    /// The desk's sample rate, Hz ([`Desk::rate_hz`]): chosen at the start, the same for
    /// the Console's life.
    rate: u32,
    desk: Mutex<Desk>,
    /// Changes of the settings take turns here, the desk itself held only to swap them in.
    /// Always taken before `desk`, never while it is held.
    editing: Mutex<()>,
    version: idn_common::sync::Version,
    /// The whole state as last made for the push channels, with the version it holds every
    /// change up to and when it was made. Taken before every other lock, never while one is
    /// held.
    state_text: Mutex<Option<(u64, Instant, idn_web::engine::StateText)>>,
    snapshots: Mutex<BTreeMap<String, Settings>>,
    /// The snapshots' order as set (§M.28, `snapshot_order`); those not in it come after,
    /// by name.
    snapshot_order: Mutex<Vec<String>>,
    out: Output,
    stop: AtomicBool,
    /// The input lanes, one per transmitter routed to the desk.
    /// (Taken out to push or to read their figures, the map let go: each transmitter's
    /// block takes it.)
    lanes: Arc<Mutex<BTreeMap<String, Arc<Lane>>>>,
    /// The input mixer the lanes feed; kept so in-process feeds can add lanes of their own.
    input: Arc<Mixer>,
    /// Host-fed input lanes by name ([`Console::feed`]), apart from the routed ones, each
    /// with its channels' map to desk inputs as last fed (made again only when it changes).
    feeds: Mutex<BTreeMap<String, HostFeed>>,
    /// When each transmitter's sound last arrived: a backup input's failover goes by it
    /// (a stopped transmitter keeps its route and lane).
    heard: Arc<Mutex<BTreeMap<String, Instant>>>,
    /// Who is talking on each routed transmitter that says so (`<idn_talkers>` in its
    /// metadata, an IDN Voice channel's program output), by name, and when it last said
    /// so; forgotten when its route goes, or when not said again within
    /// `TALKERS_FORGET` (§M.28.3).
    talkers: Arc<Mutex<Talkers>>,
    /// Blocks skipped because the clock fell behind; the last block's processing time.
    late: AtomicU64,
    block_us: AtomicU64,
    /// How late blocks started, the worst over the last 10 s (µs): the one just ended and
    /// the one running, in atomics (the clock thread takes no lock for it).
    start_late: WorstLate,
    /// The desk's clock as frames run since it started, and how often and how far it fell
    /// behind real time (the state's `samples_run` and `behind`), in atomics.
    behind: Behind,
    /// The clock's thread runs real-time (the system allowing it, and the desk keeping up).
    realtime: AtomicBool,
    /// The clock's blocks (marked each one) and its restarts after a panic: the status's
    /// `clock_alive` and `clock_restarts`.
    clock_beat: idn_common::heartbeat::Heartbeat,
    plugins: Plugins,
    /// The sound card the outputs play on, directly (set by the cards' thread as the
    /// card opens).
    card_out: crate::card::CardOutLane,
    /// The card the desk's clock follows (roadmap R.26), when it has one.
    card_time: Mutex<Option<crate::card::CardTime>>,
    /// What the desk's clock follows now, and the followed reference's (card's or
    /// device's) rate against its label (ppm).
    clock_source: Mutex<(&'static str, f64)>,
    /// The desk's clock follows site time: its blocks are cut by the site clock, and the
    /// outputs' clock marks say so (`paced="site"`, idn-clock.md §C.3).
    paced_by_site: AtomicBool,
    /// Each routed transmitter's frames as they arrive: the clock of a device the desk
    /// follows (its `clock_device`).
    arrivals: Arc<idn_open_protocol::audio::pace::Arrivals>,
    /// The network-audio device's state, as the clock thread last saw it (R.33).
    net_audio: Mutex<Option<crate::netaudio::NetSnapshot>>,
    /// Blocks the output thread was too far behind to take (eight queued).
    out_dropped: AtomicU64,
    /// Held while the plugins are brought in line with the settings.
    syncing: Mutex<()>,
    /// The routable receiver: its routes say which desk inputs are in use.
    receiver: Mutex<Option<Arc<AudioReceiver>>>,
    /// Switchers' outputs brought in as desk inputs (§M.17), and those on the network now.
    switchers: Mutex<crate::switchers::Saved>,
    switchers_here: Mutex<std::collections::BTreeSet<String>>,
    /// Changes of `switchers` take turns here, each held from its copy to its write (the
    /// Node asked meanwhile): the watcher's and a panel's wrote whole copies over each
    /// other, one's change lost. Taken before `editing` and `desk`.
    switchers_turn: Mutex<()>,
    /// The snapshot last saved or recalled.
    snapshot: Mutex<Option<String>>,
    /// The files of the desk's that couldn't be saved, and why ([`note_saved`]).
    unsaved: Mutex<BTreeMap<&'static str, String>>,
    /// The files that couldn't be read ([`file_known`]). Taken before what they hold.
    unread: Mutex<UnreadFiles>,
    /// The desk's own files as it last read or wrote them.
    files: state_files::StateFiles,
    /// Its files' writers take turns here.
    saving: Saving,
    /// Recording starts take turns here; a rate restart holds it from its check to its end,
    /// so no recording starts in between (one started then was cut by the exit). Each desk's
    /// own: one waiting for a disk that hangs holds up no other desk.
    starting: Mutex<()>,
    /// The panel and API refuse changes (§M.11); the control surface still works.
    locked: AtomicBool,
    /// Channel presets by name (§M.11), kept beside the snapshots.
    presets: Mutex<BTreeMap<String, ChannelPreset>>,
    /// Each desk input's source in words ("Stage box 13"), from the routes.
    input_names: Mutex<Vec<String>>,
    /// Each desk input's source, typed (§M.28.3).
    input_sources: Mutex<Vec<state::InputSource>>,
    /// The tests' routes, in place of a receiver's on a Node.
    #[cfg(test)]
    test_routes: Mutex<Option<Vec<idn_open_protocol::node::routing::Route>>>,
    /// The site's transmitters' origins (`HOST (name)` → machine, origin), and when last
    /// asked of the Node (every 5 s).
    site_origins: Mutex<(Option<std::time::Instant>, SiteOrigins)>,
    /// The network-audio device's receive channels' subscriptions (device, channel) from its
    /// `device.json`, and that file's time (read again when it changes).
    ring_subs: Mutex<(Option<std::time::SystemTime>, RingSubs)>,
    /// Audio follows video (§M.12): what the switcher last said, and whether it is heard.
    afv: Mutex<AfvStatus>,
    /// A multitrack recording under way, and a recording played in place of the inputs
    /// (§M.13), with the desk inputs kept live while it plays.
    recorder: Mutex<Option<crate::record::Recorder>>,
    /// Recordings starting or finishing now (a rate restart waits for them).
    recording_busy: std::sync::atomic::AtomicUsize,
    /// The channel count kept for the next start (0: none), as its file has it: read
    /// at the start and kept here (the state read the file every time it was made).
    channels_saved: std::sync::atomic::AtomicUsize,
    /// The recordings' places and their background jobs (§M.34).
    places: recording::Places,
    /// `restart` asked for (§M.28): the saver starts the desk again.
    restart_wanted: AtomicBool,
    /// The last round-trip test's result (§M.28.2), for the state.
    round_trip_last: Mutex<Option<Value>>,
    soundcheck: Mutex<Option<crate::record::Soundcheck>>,
    live: Mutex<Vec<bool>>,
    /// The track player (§M.32), while a set list is loaded. Never taken while `desk` is
    /// held; a command runs on a copy taken out (it waits for the player's thread, and the
    /// clock takes this lock every block).
    player: Mutex<Option<Arc<crate::player::Player>>>,
    /// The X32 the desk controls over Ethernet (§M.23.1), while its setting names one.
    x32: Mutex<x32_link::Slot>,
    /// The IEM flow on the network and its phones (§M.26).
    iem: iem_link::Hub,
    /// The desk's `iem_meter_hz`, as each edit swaps the settings in: the push channel
    /// looks at it every tick for each phone without taking the desk.
    iem_meter_hz: std::sync::atomic::AtomicU32,
    /// Every change, who made it and from where (§M.25).
    audit: Arc<idn_web::audit::Audit>,
    /// Typed failure events (§M.27): the push channels', the Site Manager's log through
    /// the Node; and the watch that finds them.
    events: Arc<idn_web::problems::Events>,
    watcher: Mutex<problems::Watcher>,
    /// The sources on the network as last listed (with a Node): a lost source's cause.
    /// Set only once the watcher has browsed for `LISTING_SETTLE`.
    listed: Mutex<Option<std::collections::BTreeSet<String>>>,
    /// Routed transmitters heard but not listed, and since when: their channels are
    /// held back from the desk meanwhile (a switcher's output is heard before it is
    /// listed), for `UNLISTED_HOLD` at most.
    unlisted_heard: Mutex<BTreeMap<String, Instant>>,
    /// Blocks whose processing took longer than their time (the DSP over its budget).
    slow_blocks: AtomicU64,
    /// The sound cards' state, while the desk has one (§M.6).
    cards_status: Mutex<Option<Arc<Mutex<Value>>>>,
    /// The outputs' channel names last told as their origin (idn-routing.md §A.16).
    origin: Mutex<Vec<String>>,
    /// The named output endpoints' IDN outputs.
    endpoints: endpoints::Endpoints,
    /// An offline desk's exports (§M.33): the one under way, those waiting.
    render: render::Renders,
    /// Mix moves (§M.35): written while the desk records, played back on an offline desk.
    moves: moves::Moves,
    /// An offline desk's edit list open on the loaded recording (§M.37).
    edits: edit::Edits,
    /// Feedback detection's analysis of the buses (§M.31), run by its own thread. Taken
    /// before `desk`, never while it is held.
    feedback: Mutex<crate::feedback::Watch>,
    /// The OSC port serving the desk, while one does (§M.38: who is on it).
    osc: crate::osc::Port,
}

/// The turns of the writers of a desk's own files, each with what it writes read inside it
/// (each desk's own: another desk's disk that hangs holds up none of them).
#[derive(Default)]
struct Saving {
    desk: Mutex<()>,
    /// The snapshots and the presets.
    lists: Mutex<()>,
    /// The name of the snapshot last saved or recalled.
    name: Mutex<()>,
    switchers: Mutex<()>,
}

/// The switcher as audio follows video hears it (§M.12).
#[derive(Default, Clone)]
struct AfvStatus {
    connected: bool,
    program: String,
    on_air: Vec<String>,
    inputs: Vec<String>,
}

/// A switcher's tally message (`<idn_tally program preview on_air inputs/>`, idn-switcher
/// §S.23): (program, on air, every input), labels one a line.
fn parse_tally(xml: &str) -> Option<(String, Vec<String>, Vec<String>)> {
    let e = idn_open_protocol::control::parse_element(xml)?;
    if e.name != "idn_tally" {
        return None;
    }
    let list = |k: &str| -> Vec<String> {
        e.attr(k)
            .unwrap_or("")
            .split('\n')
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect()
    };
    Some((
        e.attr("program").unwrap_or("").to_owned(),
        list("on_air"),
        list("inputs"),
    ))
}

/// A desk's hold on its `state_dir`: one running desk a folder, of this process and of any
/// other program of the machine ([`STATE_LOCK`]). (Two on one folder each saved its own
/// settings over the other's.)
struct StateKept(Option<PathBuf>, #[allow(dead_code)] Option<std::fs::File>);

/// The file in a desk's `state_dir` its running desk holds locked. (A folder that isn't
/// there yet, or a file system without locks, is held within the process alone.)
const STATE_LOCK: &str = "desk.lock";

/// The lock on the folder `at` taken: `Err` while another program's desk holds it.
fn lock_state(at: &std::path::Path) -> Result<Option<std::fs::File>, ()> {
    if !at.is_dir() {
        return Ok(None);
    }
    let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(at.join(STATE_LOCK))
    else {
        return Ok(None);
    };
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Err(()),
        Err(std::fs::TryLockError::Error(_)) => Ok(None),
    }
}

/// The folders the process's running desks keep their state in.
static STATES: Mutex<std::collections::BTreeSet<PathBuf>> =
    Mutex::new(std::collections::BTreeSet::new());

impl StateKept {
    fn take(dir: Option<&std::path::Path>) -> io::Result<StateKept> {
        let Some(dir) = dir else {
            return Ok(StateKept(None, None));
        };
        let at = std::fs::canonicalize(dir).or_else(|_| std::path::absolute(dir))?;
        if !STATES.lock_ok().insert(at.clone()) {
            return Err(idn_common::code::Code::InUse.io_as(
                io::ErrorKind::AddrInUse,
                format!(
                    "another desk of this program keeps its state in {}: drop it before this one \
                     starts, or give this one a `state_dir` of its own",
                    dir.display()
                ),
            ));
        }
        let Ok(lock) = lock_state(&at) else {
            STATES.lock_ok().remove(&at);
            return Err(idn_common::code::Code::InUse.io_as(
                io::ErrorKind::AddrInUse,
                format!(
                    "another program's desk keeps its state in {}: end it before this one \
                     starts, or give this one a `state_dir` of its own",
                    dir.display()
                ),
            ));
        };
        Ok(StateKept(Some(at), lock))
    }
}

impl Drop for StateKept {
    fn drop(&mut self) {
        if let Some(at) = &self.0 {
            STATES.lock_ok().remove(at);
        }
    }
}

/// Tells the desk's threads to end, unless its start got to its end.
struct StopOnDrop(Option<Arc<Shared>>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(sh) = self.0.take() {
            sh.stop.store(true, Ordering::Relaxed);
        }
    }
}

/// The running desk; stops when dropped, saving the desk and finishing a recording.
///
/// Installs no signal handlers: an application that embeds it keeps its own shutdown
/// handling. On SIGINT/SIGTERM the desk is also saved if the application called
/// `idn_open_protocol::shutdown::install` or calls `shutdown::run_hooks` itself;
/// otherwise drop the console before the process exits.
pub struct Console {
    shared: Arc<Shared>,
    _publisher: Publisher,
    _router: Option<Router>,
    clock: Option<std::thread::JoinHandle<()>>,
    watch: Option<std::thread::JoinHandle<()>>,
    /// Audio follows video's switcher watcher (§M.12).
    follow: Option<std::thread::JoinHandle<()>>,
    /// Brings switchers' outputs in (§M.17), with a Node.
    switcher_outputs: Option<std::thread::JoinHandle<()>>,
    /// Connects the X32 the settings name and turns its changes into new versions
    /// (§M.23.1).
    x32_watch: Option<std::thread::JoinHandle<()>>,
    /// Feedback detection's analysis (§M.31).
    feedback: Option<std::thread::JoinHandle<()>>,
    /// An offline desk's watch on a recording being made that it follows (§M.36).
    following: Option<std::thread::JoinHandle<()>>,
    cards: Option<Cards>,
    /// Saves the desk through `shutdown`'s hooks (a stop within a second of a change
    /// lost it); `shutdown::install` is the application's choice.
    _on_stop: idn_open_protocol::shutdown::Registration,
    /// Every change, who made it and from where (`audit.jsonl` in its folder; §M.25).
    audit: Arc<idn_web::audit::Audit>,
    /// Site-signed tokens for the desk on this machine, checked with its Node's site
    /// membership (idn-site-manager.md §SM.3.5); none without a Node.
    tokens: Option<Arc<idn_web::TokenCheck>>,
    /// The IEM flow's threads (§M.26).
    iem_threads: Vec<std::thread::JoinHandle<()>>,
    /// HTTP's per-control sequence numbers (the API front's, `engine/front.rs`).
    http_seq: Mutex<idn_web::events::Sequencer>,
    /// Its `state_dir`, let go once all the rest is.
    _state_kept: StateKept,
}

/// A merge patch (RFC 7386: `patch`'s members replace `target`'s, objects recursively,
/// `null` removes), except that arrays merge element by element, `null` keeping an
/// element: `"eq": [null, {"gain": 3}]` changes band 2 alone.
fn merge(target: &mut Value, patch: &Value) {
    if let (Value::Array(t), Value::Array(p)) = (&mut *target, patch) {
        for (i, v) in p.iter().enumerate() {
            match t.get_mut(i) {
                Some(_) if v.is_null() => {}
                Some(x) => merge(x, v),
                None => t.push(v.clone()),
            }
        }
        return;
    }
    if let Value::Object(p) = patch {
        if !target.is_object() {
            *target = json!({});
        }
        let t = target.as_object_mut().expect("made an object");
        for (k, v) in p {
            if v.is_null() {
                t.remove(k);
            } else {
                merge(t.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
    } else {
        *target = patch.clone();
    }
}

/// The desk inputs' labels on the routing matrix: the names of the channels that take
/// each, else `In N`.
fn input_labels(s: &Settings, inputs: usize) -> Vec<String> {
    (1..=inputs)
        .map(|k| {
            let names: Vec<&str> = s
                .channels
                .iter()
                .enumerate()
                .filter(|(i, c)| c.source.unwrap_or(i + 1) == k)
                .map(|(_, c)| c.name.as_str())
                .collect();
            if names.is_empty() {
                format!("In {k}")
            } else {
                names.join(" / ")
            }
        })
        .collect()
}

/// Parking, manual or automatic, stays as the desk has it when a snapshot is recalled
/// (with automatic parking a recalled snapshot showed as changed at once).
fn keep_parking(s: &mut Settings, desk: &Settings) {
    s.auto_park = desk.auto_park;
    s.block = desk.block;
    s.rate = desk.rate;
    s.x32 = desk.x32.clone();
    // The clock too (R.26): the desk's, not taken from snapshots.
    s.clock = desk.clock.clone();
    s.clock_device = desk.clock_device.clone();
    s.iem_control = desk.iem_control;
    s.iem_meter_hz = desk.iem_meter_hz;
    // The track player's patch too (§M.32).
    s.player_patch = desk.player_patch.clone();
    // The recorder's format and place too (§M.34).
    (s.record_format, s.recordings_place) =
        (desk.record_format.clone(), desk.recordings_place.clone());
    // The edit lists' history kept (§M.37).
    s.edit_history_max = desk.edit_history_max;
    s.edit_cut_fade_ms = desk.edit_cut_fade_ms;
    // How long the OSC port remembers a sender (§M.38).
    s.osc_client_keep_s = desk.osc_client_keep_s;
    // How late a block may start before the desk counts itself behind.
    s.behind_ms = desk.behind_ms;
    // The most silence a recording has for one gap.
    s.record_gap_max_s = desk.record_gap_max_s;
    // The output endpoints too: the desk's (an endpoint edited showed the snapshot changed).
    s.endpoints = desk.endpoints.clone();
    // The IEM mixes and marks: the desk's, unless the snapshot holds them (§M.26).
    if !s.includes_iem {
        s.iem_mixes = desk.iem_mixes.clone();
        for (c, d) in s.channels.iter_mut().zip(&desk.channels) {
            c.iem = d.iem;
        }
    }
    s.includes_iem = desk.includes_iem;
    // The recall safes too: the desk's, not the snapshot's (a safe set after the snapshot was
    // saved showed it changed after a recall).
    for (c, d) in s.channels.iter_mut().zip(&desk.channels) {
        c.shown = d.shown;
        c.safe = d.safe;
        // (A snapshot never puts a click on the PA, §M.32.)
        c.iem_only = d.iem_only;
    }
    // Feedback detection too (§M.31): which buses are watched and how, the desk's.
    s.feedback = desk.feedback;
    for k in 0..BUS_STRIPS {
        if let (Some(b), Some(d)) = (s.bus_mut(k), desk.bus(k)) {
            b.safe = d.safe;
            b.feedback = d.feedback;
        }
    }
}

/// What a snapshot's recall takes (§M.15); outside it, the desk stays as it is.
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotRecallScope {
    /// The channels (from 1); `None`: all.
    pub channels: Option<Vec<usize>>,
    /// The buses (main, aux, groups, matrix, FX, headphones), DCAs, mute groups, talkback,
    /// the user keys, the automix, duckers and audio follows video.
    pub buses: bool,
    /// The output patch and its delays.
    pub outputs: bool,
    /// What of each channel it takes (§M.28); `None`: all of it.
    pub parts: Option<Vec<RecallPart>>,
    /// Faders, sends and pans moved to the snapshot's over this many seconds (0–10);
    /// `None`: 0.2 s.
    pub fade_s: Option<f32>,
}

/// A part of a channel a snapshot recall takes (§M.28).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RecallPart {
    /// Fader, mute, pan, solo.
    Levels,
    /// Aux, FX and stream sends; main, groups, DCA and mute-group membership.
    Sends,
    /// Trim, polarity, delay, filters, gate, EQ, compressor, de-esser, limiter, noise
    /// suppression, inserts.
    Processing,
    /// Its inputs (source, backup input, failover).
    Inputs,
    /// Its name and colour.
    Names,
}

impl Default for SnapshotRecallScope {
    fn default() -> Self {
        SnapshotRecallScope {
            channels: None,
            buses: true,
            outputs: true,
            parts: None,
            fade_s: None,
        }
    }
}

/// `sc`'s `parts` put on `o` (§M.28).
fn take_parts(o: &mut Channel, sc: &Channel, parts: &[RecallPart]) {
    for p in parts {
        match p {
            RecallPart::Levels => {
                (o.fader, o.mute, o.pan, o.solo) = (sc.fader, sc.mute, sc.pan, sc.solo);
            }
            RecallPart::Sends => {
                o.sends = sc.sends.clone();
                o.fx_sends = sc.fx_sends.clone();
                o.stream = sc.stream.clone();
                (o.main, o.groups) = (sc.main, sc.groups.clone());
                (o.dca, o.mute_groups) = (sc.dca.clone(), sc.mute_groups.clone());
            }
            RecallPart::Processing => {
                (o.trim, o.polarity, o.delay) = (sc.trim, sc.polarity, sc.delay);
                (o.hpf, o.lpf, o.hpf_last, o.lpf_last) = (sc.hpf, sc.lpf, sc.hpf_last, sc.lpf_last);
                (o.hpf_slope, o.lpf_slope) = (sc.hpf_slope, sc.lpf_slope);
                o.gate = sc.gate.clone();
                (o.eq_on, o.eq) = (sc.eq_on, sc.eq.clone());
                o.comp = sc.comp.clone();
                o.deesser = sc.deesser.clone();
                o.limiter = sc.limiter.clone();
                (o.denoise, o.denoise_amount) = (sc.denoise, sc.denoise_amount);
                (o.inserts, o.insert_point) = (sc.inserts.clone(), sc.insert_point);
            }
            RecallPart::Inputs => {
                (o.source, o.input_b) = (sc.source, sc.input_b);
                (o.use_b, o.failover) = (sc.use_b, sc.failover);
            }
            RecallPart::Names => {
                o.name = sc.name.clone();
                o.color = sc.color.clone();
            }
        }
    }
}

/// `snapshot` recalled onto `desk` within `scope`, safes kept (§M.15): a safe channel or bus,
/// and anything outside the scope, as the desk has it; parking and the safes themselves
/// are the desk's.
fn recalled(snapshot: &Settings, desk: &Settings, scope: &SnapshotRecallScope) -> Settings {
    let mut out = desk.clone();
    let named = |i: usize| scope.channels.as_ref().is_none_or(|c| c.contains(&(i + 1)));
    // A stereo pair (on the desk or in the snapshot) recalls, or stays safe, as one: either
    // side named or safe stands for both (one side alone would be put back to the other).
    let pair = |s: &Settings, i: usize| {
        let first = i & !1;
        first + 1 < s.channels.len() && s.channels[first].link
    };
    let other = |i: usize| (pair(desk, i) || pair(snapshot, i)).then_some(i ^ 1);
    for (i, (o, sc)) in out.channels.iter_mut().zip(&snapshot.channels).enumerate() {
        let wanted = named(i) || other(i).is_some_and(named);
        let safe = o.safe || other(i).is_some_and(|j| desk.channels[j].safe);
        if wanted && !safe {
            match &scope.parts {
                None => {
                    *o = Channel {
                        shown: o.shown,
                        safe: o.safe,
                        iem_only: o.iem_only,
                        ..sc.clone()
                    }
                }
                Some(parts) => take_parts(o, sc, parts),
            }
        }
    }
    if scope.buses {
        // (A bus's feedback detection is the desk's, §M.31.)
        let take = |o: &mut Bus, sc: &Bus| {
            if !o.safe {
                *o = Bus {
                    safe: o.safe,
                    feedback: o.feedback,
                    ..sc.clone()
                };
            }
        };
        take(&mut out.main, &snapshot.main);
        take(&mut out.monitor, &snapshot.monitor);
        take(&mut out.stream, &snapshot.stream);
        for (list, from) in [
            (&mut out.aux, &snapshot.aux),
            (&mut out.groups, &snapshot.groups),
            (&mut out.matrix, &snapshot.matrix),
            (&mut out.fx, &snapshot.fx),
        ] {
            for (o, sc) in list.iter_mut().zip(from) {
                take(o, sc);
            }
        }
        out.dca = snapshot.dca.clone();
        out.mute_groups = snapshot.mute_groups.clone();
        out.talkback = snapshot.talkback.clone();
        out.buttons = snapshot.buttons.clone();
        out.solo_afl = snapshot.solo_afl;
        out.automix = snapshot.automix;
        out.duckers = snapshot.duckers.clone();
        out.afv = snapshot.afv.clone();
    }
    if scope.outputs {
        out.outputs = snapshot.outputs.clone();
        out.output_delay = snapshot.output_delay.clone();
    }
    // The IEM mixes and every channel's mark, as one, from a snapshot that holds them
    // (§M.26, whatever the scope and the safes: the phones' setup); else the desk's.
    for (o, (sc, d)) in out
        .channels
        .iter_mut()
        .zip(snapshot.channels.iter().zip(&desk.channels))
    {
        o.iem = if snapshot.includes_iem { sc.iem } else { d.iem };
    }
    if snapshot.includes_iem {
        out.iem_mixes = snapshot.iem_mixes.clone();
    }
    out.includes_iem = false;
    out.auto_park = desk.auto_park;
    out
}

/// Whether command `cmd` runs while the desk is locked (§M.11): the lock itself, and a
/// musician's own IEM mix and which mix a phone plays (§M.26: the phones keep working
/// through a locked service),
/// asking a device to identify itself and measuring the round trip (§M.28; neither
/// changes the desk), a recording's markers (§M.13: they change no sound), and who is
/// on the OSC port (§M.38: a read).
pub fn works_locked(cmd: &str) -> bool {
    matches!(
        cmd,
        "lock"
            | "iem_mix"
            | "iem_playing"
            | "identify_input"
            | "identify_receiver"
            | "latency_test"
            | "osc_clients"
    ) || markers::is_marker_command(cmd)
        || player::works_locked(cmd)
        || recording::works_locked(cmd)
        || moves::works_locked(cmd)
        || edit::works_locked(cmd)
}

/// Settings without the plugins' saved states (they change by themselves), to compare.
fn without_states(s: &Settings) -> Settings {
    let mut s = s.clone();
    for c in &mut s.channels {
        c.inserts.iter_mut().for_each(|i| i.state.clear());
    }
    for k in 0..BUS_STRIPS {
        if let Some(b) = s.bus_mut(k) {
            b.inserts.iter_mut().for_each(|i| i.state.clear());
        }
    }
    s
}

fn patched<T: serde::Serialize + serde::de::DeserializeOwned>(
    v: &T,
    patch: &Value,
) -> Result<T, String> {
    /// Settings left out of what is written while they are as from the start.
    const LEFT_OUT: [&str; 2] = ["tap", "source_names"];
    let mut j = serde_json::to_value(v).map_err(|e| e.to_string())?;
    merge(&mut j, patch);
    let new: T = serde_json::from_value(j).map_err(|e| format!("bad settings: {e}"))?;
    // (A misspelled setting was passed over.)
    let mut asked = patch.clone();
    without_keys(&mut asked, &LEFT_OUT);
    let now = serde_json::to_value(&new).map_err(|e| e.to_string())?;
    match typed::not_taken(&asked, &now) {
        Some(field) => Err(format!("no such setting {field:?}")),
        None => Ok(new),
    }
}

/// The encryption of a desk whose encryption is the IDN Node's while no Node has answered:
/// every connection is refused, none is left unencrypted (for [`ConsoleConfig::secure`];
/// the state says it as `waiting_for_node`).
pub fn waiting_config() -> idn_open_protocol::secure::SecureConfig {
    idn_open_protocol::secure::SecureConfig::refusing()
}

/// Whether `cfg` is a desk's that waits for the IDN Node ([`waiting_config`]).
fn waits_for_node(cfg: &ConsoleConfig) -> bool {
    cfg.secure.as_ref().is_some_and(|s| s.is_refusing())
}

/// `v` without these keys, at any depth.
fn without_keys(v: &mut Value, keys: &[&str]) {
    match v {
        Value::Object(o) => {
            o.retain(|k, _| !keys.contains(&k.as_str()));
            o.values_mut().for_each(|x| without_keys(x, keys));
        }
        Value::Array(a) => a.iter_mut().for_each(|x| without_keys(x, keys)),
        _ => {}
    }
}

impl Console {
    /// Starts: the output is on the network at once; inputs arrive as routes are made.
    /// In steps (`engine/startup.rs`); the threads start in a fixed order (the clock, the
    /// plugins' watch, audio follows video, switchers' outputs, the X32, the IEM flow's).
    pub fn start(cfg: ConsoleConfig) -> io::Result<Console> {
        let cfg = offline::quiet(cfg);
        // (Let go last: a start that fails drops it after all it made.)
        let state_kept = StateKept::take(cfg.state_dir.as_deref())?;
        let n = cfg.channels.clamp(1, 64);
        let inputs = cfg.inputs.clamp(1, 256);
        let outputs = cfg.outputs.clamp(1, 256);
        let mut unread = UnreadFiles::new();
        // (Looked at before they are read: one that comes after is another's.)
        let files = state_files::StateFiles::as_found(cfg.state_dir.as_deref());
        let aside_before = state_files::StateFiles::aside_in(cfg.state_dir.as_deref());
        let (desk, block) = startup::desk_as_saved(&cfg, n, inputs, outputs, &mut unread);
        let publisher = Publisher::new(PublisherConfig {
            mdns: cfg.mdns,
            secure: cfg.secure.clone(),
            discovery_server: cfg.discovery_server.clone(),
            ..offline::publisher(&cfg)
        })?;
        let out = startup::desk_output(&publisher, &cfg, &desk, outputs)?;
        let snapshots = startup::snapshots(&cfg, n, outputs, &mut unread);
        let input = Mixer::new(desk.rate_hz(), inputs as u16, &cfg.name);
        let audit = idn_web::audit::Audit::for_engine(cfg.state_dir.as_deref());
        let tokens = startup::token_check(&cfg);
        let (iem, iem_ends) = iem_link::Hub::new(
            cfg.iem.clone(),
            startup::iem_interface(&cfg),
            tokens.clone(),
            publisher.clone(),
            desk.rate_hz(),
            desk.block(),
        );
        // Typed failure events (§M.27): to the Site Manager's log through the Node.
        let events = idn_web::problems::Events::new();
        if let Some(n) = &cfg.node {
            events.log.to_node(n.clone());
        }
        // (An offline desk's endpoints: on a publisher of their own, announced as usual.)
        let endpoint_publisher = offline::endpoint_publisher(&cfg)?;
        let shared = startup::shared(
            cfg,
            desk,
            block,
            out,
            snapshots,
            unread,
            (files, &aside_before),
            &input,
            iem,
            &audit,
            events,
            endpoint_publisher.as_ref().unwrap_or(&publisher),
        );
        let cards = startup::cards(&shared, &input);
        // Where its outputs' sound comes from: this desk's buses (§A.16).
        problems::tell_origin(&shared);
        // Inputs: the routable receiver, a lane per transmitter.
        let router = startup::router(&shared, &input, inputs)?;
        // Its plugins, as saved.
        sync_plugins(&shared, false);
        // (A thread that can't be started ends the ones started before it: left running,
        // they kept the desk on the network with no `Console` to stop it.)
        let mut started = StopOnDrop(Some(shared.clone()));
        let threads = startup::threads(&shared, &input)?;
        // An offline desk's mix moves played back (§M.35).
        moves::start(&shared);
        // (Weak: the desk's output must go before the publisher when the console drops.)
        let on_stop = {
            let shared = Arc::downgrade(&shared);
            idn_open_protocol::shutdown::register(move || {
                if let Some(shared) = shared.upgrade() {
                    final_save(&shared);
                }
            })
        };
        // The exports a crash cut short, told.
        if shared.cfg.offline {
            render::tell_left(&shared);
        }
        // (An offline desk has no flow to phones: its hub has no port.)
        let iem_threads = if shared.cfg.offline {
            Vec::new()
        } else {
            iem_link::start(&shared, iem_ends)?
        };
        started.0 = None;
        let console = Console {
            iem_threads,
            http_seq: Mutex::default(),
            audit,
            tokens,
            shared,
            _publisher: publisher,
            _router: router,
            clock: Some(threads.clock),
            watch: Some(threads.watch),
            follow: threads.follow,
            switcher_outputs: threads.switcher_outputs,
            x32_watch: threads.x32_watch,
            feedback: threads.feedback,
            following: threads.following,
            cards,
            _on_stop: on_stop,
            _state_kept: state_kept,
        };
        console.clear_left();
        console.tell_folders();
        Ok(console)
    }

    /// Its audit: every change, who made it and from where (§M.25).
    pub fn audit(&self) -> &Arc<idn_web::audit::Audit> {
        &self.audit
    }

    /// What checks site-signed tokens for this desk (with a Node), for a network front
    /// ([`idn_web::PasswordGate::with_tokens`]).
    pub fn token_check(&self) -> Option<Arc<idn_web::TokenCheck>> {
        self.tokens.clone()
    }

    /// A command run for `who`, written in the audit as theirs (HTTP, the push channel,
    /// OSC, a snapshot cue; §M.25). Locked (§M.11), only `lock`. Refused outside their
    /// scope ([`Console::permits`]: read-only, one bus); their front checks that first
    /// for its own answer (HTTP's 403).
    pub fn command_as(&self, who: &idn_web::Who, cmd: &str, v: &Value) -> Result<(), String> {
        let done = if let Err(e) = self.permits(who, cmd, v) {
            Err(e)
        } else if cmd == "iem_playing" {
            // (Whose phone it is matters: not a command of the desk's own.)
            self.iem_playing(who, v)
        } else if markers::is_marker_command(cmd) {
            // (Placed by them: a marker says who.)
            self.marker_command(cmd, v, markers::by_of(who)).map(|_| ())
        } else if self.locked() && !works_locked(cmd) {
            Err("the desk is locked".to_owned())
        } else if edit::is_edit_command(cmd) {
            // (Done by them: an edit's event says who.)
            self.edit_command(cmd, v, markers::by_of(who)).map(|_| ())
        } else {
            self.command(cmd, v)
        };
        self.audit
            .record(who, cmd, v, done.as_ref().err().map(String::as_str));
        done
    }

    /// [`Console::command_as`] with the command's answer: `{"id"}` for `iem_mix_add` (the
    /// new mix's), `{"marker"}` for a marker command (§M.13: the marker as it is now, or
    /// as it was for `marker_delete`), `{"desk"}` for `recording_desk` (§M.34), a moves
    /// command's (§M.35), an edit command's (§M.37), `{"id"}` for `render` (the export's,
    /// §M.33), `{"recording"}` for `record_start` (its folder's name), how it went for
    /// `record_stop`, who is on the OSC port for
    /// `osc_clients` (§M.38), `{"states_old"}` for `snapshot_save` and `preset_save` when a
    /// plugin's state couldn't be read ([`Console::snapshot_save`]), else `{}`.
    pub fn command_answer_as(
        &self,
        who: &idn_web::Who,
        cmd: &str,
        v: &Value,
    ) -> Result<Value, String> {
        if markers::is_marker_command(cmd) {
            let done = self
                .permits(who, cmd, v)
                .and_then(|()| self.marker_command(cmd, v, markers::by_of(who)));
            self.audit
                .record(who, cmd, v, done.as_ref().err().map(String::as_str));
            return done.map(|m| json!({ "marker": m }));
        }
        if let Some(done) = self.recording_answer_as(who, cmd, v) {
            return done;
        }
        if let Some(done) = self.moves_answer_as(who, cmd, v) {
            return done;
        }
        if let Some(done) = self.edit_answer_as(who, cmd, v) {
            return done;
        }
        if cmd == "osc_clients" {
            // (A read: answered while locked too.)
            let done = self.permits(who, cmd, v).map(|()| self.osc_clients());
            self.audit
                .record(who, cmd, v, done.as_ref().err().map(String::as_str));
            return done;
        }
        if matches!(cmd, "render" | "record_start" | "record_stop") {
            let done = self.permits(who, cmd, v).and_then(|()| {
                if self.locked() && !works_locked(cmd) {
                    return Err("the desk is locked".to_owned());
                }
                typed::parse(cmd, v)?;
                match cmd {
                    "render" => self.render(v),
                    "record_start" => self
                        .record_start_command(v)
                        .map(|name| json!({ "recording": name })),
                    _ => self.record_stop(),
                }
            });
            self.audit
                .record(who, cmd, v, done.as_ref().err().map(String::as_str));
            return done;
        }
        if matches!(cmd, "snapshot_save" | "preset_save") {
            let done = self.permits(who, cmd, v).and_then(|()| {
                if self.locked() {
                    return Err("the desk is locked".to_owned());
                }
                self.save_command(cmd, v)
            });
            self.audit
                .record(who, cmd, v, done.as_ref().err().map(String::as_str));
            return done.map(|old| {
                if old.is_empty() {
                    json!({})
                } else {
                    json!({ "states_old": old })
                }
            });
        }
        if cmd != "iem_mix_add" && cmd != "endpoint_add" && cmd != "latency_test" {
            return self.command_as(who, cmd, v).map(|()| json!({}));
        }
        if cmd == "latency_test" {
            // (Its answer is the measurement; a locked desk may still be measured.)
            let done = self
                .permits(who, cmd, v)
                .and_then(|()| self.latency_test(v));
            self.audit
                .record(who, cmd, v, done.as_ref().err().map(String::as_str));
            return done;
        }
        let done = if let Err(e) = self.permits(who, cmd, v) {
            Err(e)
        } else if self.locked() {
            Err("the desk is locked".to_owned())
        } else if let Err(e) = typed::parse(cmd, v) {
            Err(e)
        } else if cmd == "endpoint_add" {
            self.endpoint_add(v)
        } else {
            self.iem_mix_add(v["name"].as_str().unwrap_or(""), v["id"].as_str())
        };
        self.audit
            .record(who, cmd, v, done.as_ref().err().map(String::as_str));
        done.map(|id| json!({ "id": id }))
    }

    /// The output (its port, its receivers).
    pub fn output(&self) -> &Output {
        &self.shared.out
    }

    fn changed(&self) {
        self.shared.version.bump();
    }

    fn edit(
        &self,
        slow: bool,
        f: impl FnOnce(&mut Settings) -> Result<(), String>,
    ) -> Result<(), String> {
        change_settings(&self.shared, slow, f)?;
        sync_plugins(&self.shared, slow);
        self.changed();
        Ok(())
    }

    /// As [`Self::edit`] (not ramped), for a load of a channel's processing (a preset, a
    /// copy): its plugin states loaded over ones just read from a plugin's window.
    fn edit_loading(
        &self,
        f: impl FnOnce(&mut Settings) -> Result<(), String>,
    ) -> Result<(), String> {
        change_settings(&self.shared, false, f)?;
        sync_plugins(&self.shared, true);
        self.changed();
        Ok(())
    }

    /// The settings now.
    pub fn settings(&self) -> Settings {
        // Cloned with the desk let go (the clock thread takes it every block).
        let s = self.shared.desk.lock_ok().settings_arc();
        (*s).clone()
    }

    fn bump(&self) {
        self.shared.version.bump();
    }

    /// Starts the main mix's integrated loudness again (§M.15): a new service.
    pub fn reset_loudness(&self) {
        self.shared.desk.lock_ok().reset_loudness();
    }

    /// `channel_count {n}` (§M.28): the desk's channels from its next start (1–64; a
    /// desk started with `--channels` keeps that, and a program that embeds the desk gives
    /// it with [`ConsoleConfig::channels`]). The state's `channels_next` says it
    /// until then; `restart` starts it again now.
    pub fn channel_count(&self, n: usize) -> Result<(), String> {
        if !(1..=64).contains(&n) {
            return Err("n: 1 to 64 channels".into());
        }
        let dir = self
            .shared
            .cfg
            .state_dir
            .as_ref()
            .ok_or("this desk keeps nothing (no state folder): start it with --channels")?;
        let b = serde_json::to_vec(&json!({ "channels": n })).map_err(|e| e.to_string())?;
        idn_common::fsutil::write_atomic(&dir.join(SHAPE_FILE), &b).map_err(|e| e.to_string())?;
        self.shared.channels_saved.store(n, Ordering::Relaxed);
        self.changed();
        Ok(())
    }

    /// The channel count kept for the next start, when it isn't the one running.
    pub(super) fn channels_next(&self) -> Option<usize> {
        let now = self.shared.desk.lock_ok().settings_arc().channels.len();
        Some(self.shared.channels_saved.load(Ordering::Relaxed)).filter(|&n| n != 0 && n != now)
    }

    /// `restart` (§M.28): the desk saved and started again at once by the IDN Node (about
    /// a second of silence; its settings, snapshots and plugins kept). Refused when it
    /// wasn't started by the Node (run by hand: start it again yourself) or while it
    /// records.
    pub fn restart(&self) -> Result<(), String> {
        if !idn_common::switches::on("IDN_SUPERVISED") {
            return Err("this desk wasn't started by the IDN Node: start it again yourself".into());
        }
        if self.shared.recorder.lock_ok().is_some()
            || self.shared.recording_busy.load(Ordering::SeqCst) > 0
        {
            return Err("not while it records: stop the recording first".into());
        }
        self.shared.restart_wanted.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// `latency_test {output, input}` (§M.28.2): a click out of desk output `output`
    /// (silent otherwise while it runs) heard back on desk input `input` (both from 1),
    /// looped back by a cable, a card or a route; answers `{ms, samples}` (kept in the
    /// state's `latency.measured`), or why not within about 2 s.
    pub fn latency_test(&self, v: &Value) -> Result<Value, String> {
        let n = |k: &str| v[k].as_u64().map(|x| x as usize);
        let (output, input) = (
            n("output").ok_or("output: a desk output, from 1")?,
            n("input").ok_or("input: a desk input, from 1")?,
        );
        self.shared.desk.lock_ok().start_round_trip(output, input)?;
        let end = std::time::Instant::now()
            + Duration::from_secs_f32(2.0 * crate::desk::roundtrip_give_up_s() + 0.5);
        loop {
            std::thread::sleep(Duration::from_millis(10));
            let rt = self.shared.desk.lock_ok().round_trip();
            match rt {
                crate::desk::RoundTrip::Done {
                    samples,
                    output: o,
                    input: i,
                } if (o + 1, i + 1) == (output, input) => {
                    let ms = samples as f64 * 1000.0 / f64::from(self.shared.rate);
                    let r = json!({"ms": (ms * 100.0).round() / 100.0, "samples": samples,
                        "output": output, "input": input, "at": idn_common::epoch::now().as_secs()});
                    *self.shared.round_trip_last.lock_ok() = Some(r.clone());
                    self.changed();
                    return Ok(r);
                }
                // Another's test, started once this one ended: not this one's result (bug
                // run 2026-12).
                crate::desk::RoundTrip::Done { .. } => {
                    return Err("another latency test ran meanwhile: try again".into());
                }
                crate::desk::RoundTrip::Failed(why) => return Err(why),
                _ if std::time::Instant::now() >= end => {
                    return Err("the desk's clock isn't running".into());
                }
                _ => {}
            }
        }
    }

    /// Locks or unlocks the desk against changes from its API and controls (§M.11).
    /// [`Console::run`], [`Console::command`] and the methods for one change each don't
    /// look at it: [`Console::command_as`] and [`Console::command_answer_as`] do.
    pub fn lock(&self, on: bool) {
        self.shared.locked.store(on, Ordering::Relaxed);
        self.changed();
    }

    pub fn locked(&self) -> bool {
        self.shared.locked.load(Ordering::Relaxed)
    }

    /// Something a client shows changed outside the desk's settings: wakes the long polls
    /// and push channels.
    pub fn touch(&self) {
        self.changed();
    }

    /// The state's version: it grows with every change.
    pub fn version(&self) -> u64 {
        self.shared.version.current()
    }

    /// Waits until the state changes past `after` (or `timeout`); the version then.
    pub fn wait_change(&self, after: u64, timeout: Duration) -> u64 {
        self.shared.version.wait_past(after, timeout)
    }
}

/// The longest a desk that stops while it records asks its plugins for their states, for the
/// settings kept with the recording: its files are finished after that, in the time a
/// program's stop has.
const STATES_AT_CLOSE: Duration = Duration::from_secs(1);

/// The longest a desk that stops waits for the markers finished recordings are still owed.
const MARKERS_AT_CLOSE: Duration = Duration::from_secs(10);

/// On a stop (a signal through `shutdown`, or the console dropped): the desk saved, a
/// recording finished, its headers written, then the plugins' states and the desk saved
/// with them.
fn final_save(shared: &Shared) {
    // (First: a recording's disk that hangs is waited for below, and the time a stop has
    // may end there.)
    let mut saved = workers::SavedDesk::default();
    save_desk(shared, &mut saved);
    // A recording finished, its headers written (the
    // Node's restart of its network desk, on a rate change, cut its last
    // seconds).
    let _ = recording::end_recording(shared, Some(STATES_AT_CLOSE), || {});
    // (On a thread of its own: a disk that hangs holds the stop up no longer than that.)
    let markers = std::thread::Builder::new()
        .name("idn-mixer-markers-end".into())
        .spawn(crate::record::markers::settle_all);
    if let Ok(t) = markers {
        idn_common::worker::join_within(t, MARKERS_AT_CLOSE);
    }
    store_states(shared, false, None);
    save_desk(shared, &mut saved);
}

impl Drop for Console {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.clock.take() {
            let _ = t.join();
        }
        if let Some(t) = self.watch.take() {
            let _ = t.join();
        }
        if let Some(t) = self.follow.take() {
            let _ = t.join();
        }
        if let Some(t) = self.switcher_outputs.take() {
            let _ = t.join();
        }
        if let Some(t) = self.x32_watch.take() {
            let _ = t.join();
        }
        if let Some(t) = self.feedback.take() {
            let _ = t.join();
        }
        if let Some(t) = self.following.take() {
            let _ = t.join();
        }
        for t in self.iem_threads.drain(..) {
            let _ = t.join();
        }
        // An export under way stops with the desk.
        self.shared.render.stop();
        render::keep(&self.shared);
        // The mix moves being written finished (§M.35).
        self.moves_stop();
        // The edit list open let go: another desk may open it (§M.37).
        edit::let_go(&self.shared);
        // (Its client stops with it: the X32 forgets the subscription 10 s later.)
        self.shared.x32.lock_ok().client.take();
        // An embedder that drops the console without `shutdown::run_hooks` loses nothing.
        final_save(&self.shared);
    }
}

/// Where the desk's current settings are kept, beside the snapshots.
const DESK_FILE: &str = "desk.json";
/// Switchers' outputs the desk knows (§M.17).
const SWITCHERS_FILE: &str = "switcher-inputs.json";

/// When each of `routes`' transmitters was last heard, copied out in one go: every block
/// that comes in takes the map, and never waits for a report's work on it.
fn heard_at(
    sh: &Shared,
    routes: &[idn_open_protocol::node::routing::Route],
) -> Vec<Option<Instant>> {
    let heard = sh.heard.lock_ok();
    routes.iter().map(|r| heard.get(&r.tx).copied()).collect()
}

fn unix_now() -> u64 {
    idn_common::epoch::now().as_secs()
}

/// The saved snapshots.
const SNAPSHOTS_FILE: &str = "snapshots.json";
/// The name of the snapshot last saved or recalled.
const SNAPSHOT_FILE: &str = "snapshot.txt";
/// The channel count for the next start (§M.28, `channel_count`).
const SHAPE_FILE: &str = "desk-shape.json";

/// The channel count `channel_count` kept in `dir` for the next start, if any (1–64).
/// A damaged file is set aside and said (the start then takes the channels asked for).
pub fn saved_channel_count(dir: &std::path::Path) -> Option<usize> {
    kept_channels(dir).ok().flatten()
}

/// [`saved_channel_count`]; the error: the file can't be read now.
fn kept_channels(dir: &std::path::Path) -> Result<Option<usize>, String> {
    let v: Value = load_state(Some(dir), SHAPE_FILE, |b| serde_json::from_slice(b).ok())?;
    Ok(v["channels"]
        .as_u64()
        .map(|n| n as usize)
        .filter(|n| (1..=64).contains(n)))
}

/// The snapshots' order (§M.28).
const SNAPSHOT_ORDER_FILE: &str = "snapshot-order.json";

/// Channel presets.
const PRESETS_FILE: &str = "presets.json";

#[cfg(test)]
mod iem_tests;
#[cfg(test)]
mod tests;

/// The desk's files that are there but couldn't be read, and why. None is saved over; the
/// snapshots, their order and the presets are read again ([`file_known`]), the desk and its
/// switchers when it starts again.
type UnreadFiles = BTreeMap<&'static str, String>;

/// A saved file of the desk's (`file` in `dir`): empty when there is none, or a damaged one,
/// which is set aside and said. The error (said once): it can't be read now, and isn't to be
/// saved over (every preset would be lost for the one new).
fn load_state<T: Default>(
    dir: Option<&std::path::Path>,
    file: &str,
    parse: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<T, String> {
    let Some(dir) = dir else {
        return Ok(T::default());
    };
    let say = |why: &str| idn_open_protocol::log::log(&format!("mixer: {why}"));
    let read = idn_common::fsutil::read_or_busy(&dir.join(file), say, parse)?;
    Ok(read.unwrap_or_default())
}

/// The saved snapshots, each on its own: one this build can't read is left out (said, and
/// the file copied aside first so it isn't lost at the next save); a damaged file is set
/// aside whole (one bad snapshot, or a cut-off file, lost every snapshot before, then the
/// next save wrote the empty list). Each made what the settings of a desk of `n` channels
/// and `outputs` are made on loading (one that wasn't showed "changed" right after its
/// recall). The error: as [`load_state`]'s.
fn load_snapshots(
    dir: Option<&std::path::Path>,
    n: usize,
    outputs: usize,
) -> Result<BTreeMap<String, Settings>, String> {
    let all: BTreeMap<String, Value> =
        load_state(dir, SNAPSHOTS_FILE, |b| serde_json::from_slice(b).ok())?;
    let mut out = BTreeMap::new();
    let mut bad = Vec::new();
    for (name, v) in all {
        match serde_json::from_value::<Settings>(v) {
            Ok(s) => {
                out.insert(name, s.normalised(n, outputs));
            }
            Err(e) => bad.push(format!("{name} ({e})")),
        }
    }
    if !bad.is_empty()
        && let Some(dir) = dir
    {
        // A copy of its own (one per second before: a second load in the same second
        // replaced the first copy).
        let kept = match idn_common::fsutil::copy_aside(&dir.join(SNAPSHOTS_FILE)) {
            Ok(copy) => format!("the file kept as {}", copy.display()),
            Err(e) => format!("couldn't copy the file aside: {e}"),
        };
        idn_open_protocol::log::log(&format!(
            "mixer: snapshots this build can't read, left out ({kept}): {}",
            bad.join(", ")
        ));
    }
    Ok(out)
}
