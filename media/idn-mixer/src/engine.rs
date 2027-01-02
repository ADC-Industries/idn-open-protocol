//! The running desk (spec/extensions/idn-mixer.md §M.1, §M.3–M.5): inputs from the
//! routing matrix through the machine's Node, the desk on its 2 ms clock, the buses out
//! as an IDN source, commands, snapshots and meters.

use crate::card::{CardIn, CardOut, Cards};
use crate::desk::{
    BUS_STRIPS, BUTTONS, Bus, Button, Channel, ChannelPreset, DCA, Dca, Desk, Insert, MUTE_GROUPS,
    MuteGroup, Said, Settings, Talkback, bus_strip_name, named_bus,
};
use crate::dsp::to_db;
use crate::plugins::{self, Plugins};
use idn_common::sync::{BoostMutex, LockOk as _};
use idn_open_protocol::api::{AudioBlock, Output, OutputConfig, Publisher, PublisherConfig};
use idn_open_protocol::input::{FoundBy, MdnsFallback};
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
mod asks;
mod beside;
mod carried;
use asks::{Ask, DeskMail, put_in_force};

mod closing;
use closing::final_save;
mod changes;
use changes::Changes;
mod command_as;
#[cfg(test)]
pub(crate) mod pretend;
mod together;
pub use command_as::works_locked;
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
pub use idn_audio::timed_desk::FeedRoom;
pub use state::{BehindState, ClockHeldState, DeskState, InputOrigin, InputSource};

/// The site's transmitters' origins: `HOST (name)` → (machine, origin) (§M.28.3).
type SiteOrigins =
    std::collections::HashMap<String, (String, idn_open_protocol::node::routing::AudioOrigin)>;
/// A network-audio device's receive channels' subscriptions, `(device, channel)` each.
type RingSubs = Vec<Option<(String, String)>>;

mod console_plugins;
mod edit;
mod endpoints;
mod front;
pub(crate) use front::turn_of;
mod iem_api;
mod iem_link;
mod keep_up;
pub use keep_up::KeepUpConfig;
mod kept_delays;
mod late_node;
mod late_settings;
mod learn;
mod markers;
mod merge_patch;
use merge_patch::patched;
mod moves;
mod offline;
pub use offline::OfflineConfig;
mod player;
mod recall;
pub use recall::*;
mod recording;
mod render;
mod snapshots;
mod startup;
mod state_dir;
pub use state_dir::*;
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
    /// Find sources (and announce) through this Discovery Server. `None`: the IDN Node's when
    /// `secure` has its membership (followed as it changes), else mDNS.
    pub discovery_server: Option<String>,
    /// Look for a source the Discovery Server doesn't have on the local network (mDNS), on the
    /// terms of [`InputConfig::mdns_fallback`](idn_open_protocol::input::InputConfig::mdns_fallback).
    /// What holds until the desk's own setting says otherwise (`desk {"mdns_fallback": …}`, kept
    /// with the desk). Default: on (`IDN_MDNS_FALLBACK=off`: off).
    pub mdns_fallback: bool,
    /// Samples a block (32, 64, 128 or 256: `desk::BLOCKS`; `--block`); any other value
    /// is ignored. `None` (or ignored): as the desk was saved (its Setup's choice), else
    /// the machine's default (the `IDN_DESK_BLOCK` switch, else 128).
    pub block: Option<usize>,
    /// The desk's sample rate, asked for (`--rate`): wins over its saved one (§N.40).
    pub rate: Option<u32>,
    /// How the desk's clock keeps up on a machine short of processor.
    pub keep_up: KeepUpConfig,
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
    /// The saved settings (or switcher inputs) that couldn't be read at the start are tried
    /// again after the first of these, then twice as long each time up to the second, and
    /// taken once they can be read. Default 2 s and 30 s.
    pub state_retry: (Duration, Duration),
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
            mdns_fallback: MdnsFallback::usual(),
            block: None,
            rate: None,
            keep_up: KeepUpConfig::default(),
            machine_rate: None,
            state_dir: None,
            plugin_host: None,
            plugin_retry: (
                crate::plugins::faults::RETRY_FIRST,
                crate::plugins::faults::RETRY_MOST,
            ),
            state_retry: (Duration::from_secs(2), Duration::from_secs(30)),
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

/// A host-fed input: its name among the desk's sources ([`switcher_link::feed_key`]), its
/// channels' map to desk inputs (channel, desk input), and the room the host gives it.
type HostFeed = (Arc<str>, Arc<[(usize, u16)]>, FeedRoom);

struct Shared {
    /// As it started ([`late_node::secure`]: the encryption in use now).
    cfg: ConsoleConfig,
    /// Whether sources the site's list doesn't have are looked for on the local network, as it
    /// is now: every input of the desk has a clone.
    mdns_fallback: MdnsFallback,
    /// What a desk that started without its Node takes from it once it answers.
    late_node: late_node::LateNode,
    /// The desk's sample rate, Hz ([`Desk::rate_hz`]): chosen at the start, the same for
    /// the Console's life.
    rate: u32,
    /// The desk itself. The clock thread takes it every block: a lock that lends its holder
    /// the clock's priority while the clock waits (as every one here that the clock waits
    /// for). Held by the rest to change it, or for what only it knows, for as short as can
    /// be: its settings, sizes, plugin latency and meters are read from `said`.
    desk: BoostMutex<Desk>,
    /// What runs beside the desk on the clock's thread ([`beside`]), its as the desk is: the
    /// others change it with an ask. Taken after `desk` where both are.
    beside: BoostMutex<beside::Beside>,
    /// What the desk says of itself ([`Desk::said`]), read without taking it.
    said: Arc<Said>,
    /// Changes of the settings go together or take turns here, the desk itself held only to
    /// swap them in. Always taken before `desk`, never while it is held.
    editing: Changes,
    /// What the other threads ask of the desk, on its way to the clock's thread, which
    /// does it between two blocks and hands it back ([`asks`]). No thread but the
    /// clock's has the desk while the clock runs its blocks.
    mail: DeskMail,
    /// The desk as the thread that runs it last showed it ([`asks::show`]), read by the
    /// others without taking the desk ([`asks::seen`]); and how many asks it holds
    /// already.
    seen: Mutex<crate::desk::Seen>,
    seen_asks: AtomicU64,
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
    /// Host-fed inputs by name ([`Console::feed`]), each with its channels' map to desk
    /// inputs as last fed (made again only when it changes).
    feeds: Mutex<BTreeMap<String, HostFeed>>,
    /// When each transmitter's sound last arrived: a backup input's failover goes by it
    /// (a stopped transmitter keeps its route).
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
    /// How often its clock's thread was woken late (the state's `clock_held`), in atomics.
    held: Held,
    /// The clock's thread runs real-time (the system allowing it, and the desk keeping up).
    realtime: AtomicBool,
    /// The system refused its thread real-time priority as the desk started, and has not
    /// given it since (not one given up: the desk behind its blocks): the problem
    /// `realtime_refused`.
    realtime_refused: AtomicBool,
    /// When the block after the last one handed to a recording is due, on this machine's
    /// monotonic clock, ns (0: none yet). Kept past a panic of the clock, whose next run
    /// tells the recording what went by meanwhile.
    recorded_to: std::sync::atomic::AtomicI64,
    /// The clock's blocks (marked each one) and its restarts after a panic: the status's
    /// `clock_alive` and `clock_restarts`.
    clock_beat: idn_common::heartbeat::Heartbeat,
    plugins: Plugins,
    /// Its sources and its sound cards, on one timeline of samples: the desk runs its
    /// blocks as the input card's sound arrives (without one, as their time comes), and
    /// what comes in and goes out plays by its numbers.
    card_engine: idn_audio::timed_desk::DeskCards,
    /// What is remembered of its network sources' delays.
    kept_delays: kept_delays::KeptDelays,
    /// What the desk's clock follows now.
    clock_source: BoostMutex<&'static str>,
    /// The desk's clock follows site time: its blocks are cut by the site clock, and the
    /// outputs' clock marks say so (`paced="site"`, idn-clock.md §C.3).
    paced_by_site: AtomicBool,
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
    /// Its settings and switcher inputs it started without, taken once they can be read.
    late_settings: late_settings::Late,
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
    /// The tests' end of the clock's thread with an ask in hand.
    #[cfg(test)]
    test_crash: Mutex<asks::TestCrash>,
    /// The site's transmitters' origins (`HOST (name)` → machine, origin), and when last
    /// asked of the Node (every 5 s).
    site_origins: Mutex<(Option<std::time::Instant>, SiteOrigins)>,
    /// The network-audio device's receive channels' subscriptions (device, channel) from its
    /// `device.json`, and that file's time (read again when it changes).
    ring_subs: Mutex<(Option<std::time::SystemTime>, RingSubs)>,
    /// Audio follows video (§M.12): what the switcher last said, and whether it is heard.
    afv: Mutex<AfvStatus>,
    /// A multitrack recording under way, and a recording played in place of the inputs
    /// (§M.13), with the desk inputs kept live while it plays. The clock's thread takes none
    /// of the four from here on ([`beside`] has its end of each).
    recorder: BoostMutex<Option<crate::record::Recorder>>,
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
    soundcheck: BoostMutex<Option<crate::record::Soundcheck>>,
    live: BoostMutex<Vec<bool>>,
    /// The track player (§M.32), while a set list is loaded. Never taken while `desk` is
    /// held; a command runs on a copy taken out (it waits for the player's thread).
    player: BoostMutex<Option<Arc<crate::player::Player>>>,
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
    /// The recordings that ended last, for the watch: their final numbers.
    ended: Mutex<std::collections::VecDeque<problems::EndedRecording>>,
    /// The files that couldn't be read (`unread`) as last seen, for whoever may not wait for
    /// one being read.
    unread_seen: Mutex<UnreadFiles>,
    /// The sources on the network as last listed (with a Node): a lost source's cause.
    /// Set only once the watcher has browsed for `LISTING_SETTLE`.
    listed: Mutex<Option<std::collections::BTreeSet<String>>>,
    /// Routed transmitters heard but not listed, and since when: their channels are
    /// held back from the desk meanwhile (a switcher's output is heard before it is
    /// listed), for `UNLISTED_HOLD` at most.
    unlisted_heard: Mutex<BTreeMap<String, Instant>>,
    /// Blocks whose processing took longer than their time (the DSP over its budget).
    slow_blocks: AtomicU64,
    /// Those blocks, and why each was over (`slow_blocks_by`).
    slow_by: SlowBlocks,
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
    feedback: Mutex<Option<Box<crate::feedback::Watch>>>,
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
    /// Where the switcher was found.
    found_by: Option<&'static str>,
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
    /// Its inputs' router, with a Node: from the start, or once the Node answers.
    router: std::sync::OnceLock<Router>,
    clock: Option<std::thread::JoinHandle<()>>,
    watch: Option<std::thread::JoinHandle<()>>,
    /// The failure watch (§M.27).
    problems_watch: Option<std::thread::JoinHandle<()>>,
    /// Audio follows video's switcher watcher (§M.12).
    follow: Option<std::thread::JoinHandle<()>>,
    /// Brings switchers' outputs in (§M.17), with a Node (or once it answers).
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
    /// membership (idn-site-manager.md §SM.3.5); none without a Node, or one to come.
    tokens: Option<Arc<idn_web::TokenCheck>>,
    /// The IEM flow's threads (§M.26).
    iem_threads: Vec<std::thread::JoinHandle<()>>,
    /// HTTP's per-control sequence numbers (the API front's, `engine/front.rs`).
    http_seq: Mutex<idn_web::events::Sequencer>,
    /// Its `state_dir`, let go once all the rest is.
    _state_kept: StateKept,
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

/// The encryption of a desk whose encryption is the IDN Node's while no Node has answered:
/// every connection is refused, none is left unencrypted (for [`ConsoleConfig::secure`];
/// the state says it as `waiting_for_node`), until [`Console::take_node`].
pub fn waiting_config() -> idn_open_protocol::secure::SecureConfig {
    idn_open_protocol::secure::SecureConfig::refusing()
}

/// Whether `cfg` is a desk's that starts without the IDN Node ([`waiting_config`]).
fn waits_for_node(cfg: &ConsoleConfig) -> bool {
    cfg.secure.as_ref().is_some_and(|s| s.is_refusing())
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
        let publisher = late_node::publisher(&cfg)?;
        let out = startup::desk_output(&publisher, &cfg, &desk, outputs)?;
        let snapshots = startup::snapshots(&cfg, n, outputs, &mut unread);
        let audit = idn_web::audit::Audit::for_engine(cfg.state_dir.as_deref());
        let late_node = late_node::LateNode::new(&cfg);
        let tokens = startup::token_check(&cfg, &late_node);
        let (iem, iem_ends) = iem_link::Hub::new(
            cfg.iem.clone(),
            startup::iem_interface(&cfg),
            tokens.clone(),
            publisher.clone(),
            cfg.keep_up.blocks_held(desk.rate_hz(), desk.block()),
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
            iem,
            &audit,
            events,
            late_node,
            endpoint_publisher.as_ref().unwrap_or(&publisher),
        );
        let cards = startup::cards(&shared);
        // Where its outputs' sound comes from: this desk's buses (§A.16).
        problems::tell_origin(&shared);
        // Inputs: the routable receiver.
        let router = startup::router(&shared, inputs)?;
        // Its plugins, as saved.
        sync_plugins(&shared, false);
        // (A thread that can't be started ends the ones started before it: left running,
        // they kept the desk on the network with no `Console` to stop it.)
        let mut started = StopOnDrop(Some(shared.clone()));
        let threads = startup::threads(&shared)?;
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
            router: router.map(Into::into).unwrap_or_default(),
            clock: Some(threads.clock),
            watch: Some(threads.watch),
            problems_watch: Some(threads.problems),
            follow: threads.follow,
            switcher_outputs: threads.switcher_outputs,
            x32_watch: threads.x32_watch,
            feedback: threads.feedback,
            following: threads.following,
            cards,
            _on_stop: on_stop,
            _state_kept: state_kept,
        };
        console.clear_left(true);
        console.tell_folders();
        Ok(console)
    }

    /// Its audit: every change, who made it and from where (§M.25).
    pub fn audit(&self) -> &Arc<idn_web::audit::Audit> {
        &self.audit
    }

    /// What checks site-signed tokens for this desk (with a Node), for a network front
    /// ([`idn_web::PasswordGate::with_tokens`]). While the desk waits for its Node
    /// ([`waits_for_node`](Self::waits_for_node)) it refuses every token
    /// ([`idn_web::TokenCheck::available`] is false); the same one takes the site's once the
    /// Node is there.
    pub fn token_check(&self) -> Option<Arc<idn_web::TokenCheck>> {
        self.tokens.clone()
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
        f: impl FnMut(&mut Settings) -> Result<(), String>,
    ) -> Result<(), String> {
        change_settings(&self.shared, slow, f)?;
        // (One of several made together: once they are in force.)
        if !together::stepping(&self.shared) {
            sync_plugins(&self.shared, slow);
            self.changed();
        }
        Ok(())
    }

    /// As [`Self::edit`] (not ramped), for a load of a channel's processing (a preset, a
    /// copy): its plugin states loaded over ones just read from a plugin's window.
    fn edit_loading(
        &self,
        f: impl FnMut(&mut Settings) -> Result<(), String>,
    ) -> Result<(), String> {
        change_settings(&self.shared, false, f)?;
        sync_plugins(&self.shared, true);
        self.changed();
        Ok(())
    }

    /// The settings now.
    pub fn settings(&self) -> Settings {
        (*self.newest_settings()).clone()
    }

    /// The settings in force, shared.
    pub(crate) fn settings_said(&self) -> Arc<Settings> {
        self.shared.said.settings()
    }

    fn bump(&self) {
        self.shared.version.bump();
    }

    /// Starts the main mix's integrated loudness again (§M.15): a new service.
    pub fn reset_loudness(&self) {
        asks::put(&self.shared, || Ask::ResetLoudness);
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
        let now = self.shared.said.shape().0;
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
        let started = Ask::RoundTrip {
            output,
            input,
            told: Ok(()),
        };
        if let Ask::RoundTrip { told, .. } = asks::ask(&self.shared, started)? {
            told.map_err(|e| e.to_string())?;
        }
        let end = std::time::Instant::now()
            + Duration::from_secs_f32(2.0 * crate::desk::roundtrip_give_up_s() + 0.5);
        loop {
            std::thread::sleep(Duration::from_millis(10));
            let rt = asks::seen(&self.shared).round_trip;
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
                crate::desk::RoundTrip::Failed(why) => return Err(why.to_string()),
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

#[cfg(test)]
mod iem_tests;
#[cfg(test)]
mod tests;
