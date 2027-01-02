//! Starting a desk ([`Console::start`]) in its steps: the desk as it was saved (its block
//! and rate), its output on the network, what its threads share, the sound cards, the
//! inputs (the routable receiver and its router), then its threads, always in the same
//! order: the clock, the plugins' watch, audio follows video, switchers' outputs, the X32
//! (the IEM flow's last, by `iem_link::start`).

use super::*;
use idn_audio::channels::Channels;
use idn_audio::timed_desk::Unnumbered;
use idn_open_protocol::node::routing::RoutedBlock;
use idn_sound::counted::stamp_of;

/// The desk as it was when it last ran (a restart lost everything but the snapshots),
/// and its block size from it unless asked for one; the desk made at its rate, chosen
/// first. The desk and its block.
pub(super) fn desk_as_saved(
    cfg: &ConsoleConfig,
    n: usize,
    inputs: usize,
    outputs: usize,
    unread: &mut UnreadFiles,
) -> (Desk, usize) {
    // (Damaged or not this build's: set aside and said; one that can't be read: not saved
    // over by the fresh desk a second later. Nor when how many channels it has can't be:
    // it would be cut to those of this start.)
    let dir = cfg.state_dir.as_deref();
    let saved: Option<Settings> = held(
        unread,
        DESK_FILE,
        load_state(dir, DESK_FILE, |b| serde_json::from_slice(b).ok().map(Some)),
    );
    if let Some(Err(why)) = dir.map(kept_channels) {
        unread.entry(DESK_FILE).or_insert_with(|| again(&why));
    }
    // (Each checked on its own: an embedder's bad one doesn't throw the saved one away.)
    let valid = |b: &usize| crate::desk::BLOCKS.contains(b);
    let block = cfg
        .block
        .filter(valid)
        .or(saved.as_ref().map(|s| s.block).filter(valid))
        .unwrap_or_else(crate::desk::default_block);
    // The rate, before the desk is made at it: asked for, else the desk's own, else
    // the machine's (from the command, else the Node), else 48 kHz (§N.40).
    let valid_rate = |r: &u32| idn_open_protocol::node::rate::valid(*r);
    let rate = cfg
        .rate
        .filter(valid_rate)
        .or(saved.as_ref().and_then(|s| s.rate).filter(valid_rate))
        .or(cfg.machine_rate.filter(valid_rate))
        .or(cfg
            .node
            .as_ref()
            .map(|n| idn_open_protocol::node::rate::ask(n)))
        .unwrap_or(idn_open_protocol::node::rate::DEFAULT);
    // The suppression's delay at this rate measured now, not on the clock thread the
    // first time a channel turns it on.
    let _ = idn_dsp::denoise::latency(rate);
    let mut desk = Desk::with_block_rate(n, inputs, outputs, block, rate);
    // Its outputs end in the last stage.
    desk.last_stage_runs(true);
    if let Some(mut saved) = saved {
        // The block it runs, also when the start asked for another.
        saved.block = block;
        desk.set(saved, false);
    } else {
        let mut s = desk.settings().clone();
        s.block = block;
        desk.set(s, false);
    }
    // The X32 asked for at the start (`--x32`), kept as the desk's setting.
    if let Some(a) = &cfg.x32 {
        let mut s = desk.settings().clone();
        s.x32.address = a.trim().to_owned();
        desk.set(s, false);
    }
    (desk, block)
}

/// What was `read` of `file`, or nothing, and why noted in `unread`.
fn taken<T: Default>(unread: &mut UnreadFiles, file: &'static str, read: Result<T, String>) -> T {
    read.unwrap_or_else(|why| {
        unread.insert(file, why);
        T::default()
    })
}

/// [`taken`], of a file that is taken later once it can be read ([`late_settings`]).
fn held<T: Default>(unread: &mut UnreadFiles, file: &'static str, read: Result<T, String>) -> T {
    taken(unread, file, read.map_err(|why| again(&why)))
}

pub(super) fn again(why: &str) -> String {
    format!("{why}; it is tried again, and taken once it can be read")
}

pub(super) fn at_restart(why: &str) -> String {
    format!("{why}; it comes back when the desk starts again")
}

/// The desk's IDN output (its buses as a source), on `publisher`.
pub(super) fn desk_output(
    publisher: &Publisher,
    cfg: &ConsoleConfig,
    desk: &Desk,
    outputs: usize,
) -> io::Result<Output> {
    Output::new(
        publisher,
        OutputConfig {
            audio_labels: (0..outputs)
                .map(|o| desk.settings().output_label(o))
                .collect(),
            // Switchers find the desk by it, for its feeds (§M.18).
            roles: vec![crate::switchers::DESK_ROLE.into()],
            // The desk asks its receivers to identify (§M.30).
            identify: true,
            ..OutputConfig::new(&cfg.name)
        },
    )
}

/// The name of the snapshot loaded when the desk last ran, as `dir` has it.
pub(super) fn snapshot_name(dir: Option<&std::path::Path>) -> Option<String> {
    let name = std::fs::read_to_string(dir?.join(SNAPSHOT_FILE)).ok()?;
    Some(name.trim().to_owned()).filter(|n| !n.is_empty())
}

/// The saved snapshots ([`load_snapshots`]).
pub(super) fn snapshots(
    cfg: &ConsoleConfig,
    n: usize,
    outputs: usize,
    unread: &mut UnreadFiles,
) -> BTreeMap<String, Settings> {
    let read = load_snapshots(cfg.state_dir.as_deref(), n, outputs);
    taken(unread, SNAPSHOTS_FILE, read)
}

/// The site's tokens the desk takes: the embedder's, else checked with the Node's site
/// membership (of a desk that waits for its Node, that one's once it answers); none without a
/// Node.
pub(super) fn token_check(
    cfg: &ConsoleConfig,
    late: &late_node::LateNode,
) -> Option<Arc<idn_web::TokenCheck>> {
    cfg.token_check.clone().or_else(|| {
        let (now, late_one) = (cfg.node.clone(), late.node.clone());
        (now.is_some() || late.waits()).then(|| {
            idn_web::TokenCheck::builder("desk")
                .membership(move || {
                    let node = now.as_ref().or_else(|| late_one.get())?;
                    Some(node.enrollment().clone())
                })
                .build()
        })
    })
}

/// The IEM multicast copy's interface (idn-iem.md §I.5): asked for, else the Node's, else
/// towards the site, else the default route's.
pub(super) fn iem_interface(cfg: &ConsoleConfig) -> Option<std::net::Ipv4Addr> {
    let st = cfg
        .iem
        .interface
        .is_none()
        .then(|| cfg.node.as_ref()?.status().ok())
        .flatten();
    let attr = |k: &str| st.as_ref().and_then(|e| e.attr(k)).map(str::to_owned);
    crate::iem::multicast_interface(
        cfg.iem.interface,
        attr("interface").as_deref(),
        attr("server").as_deref(),
    )
}

/// What the desk's threads share, as it starts.
#[allow(clippy::too_many_arguments)]
pub(super) fn shared(
    cfg: ConsoleConfig,
    desk: Desk,
    block: usize,
    out: Output,
    snapshots: BTreeMap<String, Settings>,
    mut unread: UnreadFiles,
    (mut files, aside_before): (state_files::StateFiles, &[(&'static str, String)]),
    iem: iem_link::Hub,
    audit: &Arc<idn_web::audit::Audit>,
    events: Arc<idn_web::problems::Events>,
    late_node: late_node::LateNode,
    publisher: &Publisher,
) -> Arc<Shared> {
    let iem_meter_hz = desk.settings().iem_meter_hz;
    iem.set_frame_ms(desk.settings().iem_frame_ms);
    let behind_ms = desk.settings().behind_ms;
    let mdns_fallback = desk.settings().mdns_fallback.unwrap_or(cfg.mdns_fallback);
    let rate = desk.rate_hz();
    let dir = cfg.state_dir.as_deref();
    let snapshot_order = taken(
        &mut unread,
        SNAPSHOT_ORDER_FILE,
        load_state(dir, SNAPSHOT_ORDER_FILE, |b| serde_json::from_slice(b).ok()),
    );
    let presets = taken(&mut unread, PRESETS_FILE, load_presets(dir));
    let switchers = held(
        &mut unread,
        SWITCHERS_FILE,
        load_state(dir, SWITCHERS_FILE, |b| serde_json::from_slice(b).ok()),
    );
    let (inputs, outputs) = desk.said().io();
    let card_engine =
        idn_audio::timed_desk::DeskCards::new(rate, block, inputs).with_outputs(outputs);
    // What it had learned of its network sources. (Before the look at what was set aside: a
    // damaged one is told with the others.)
    let delays = held(&mut unread, DELAYS_FILE, kept_delays::load(dir));
    let kept_delays = kept_delays::KeptDelays::new(delays, desk.settings());
    card_engine.set_kept(kept_delays.all());
    files.set_aside(aside_before, state_files::StateFiles::aside_in(dir));
    let late_settings = late_settings::Late::new(desk.said().settings(), |file| {
        unread.contains_key(file) || !files.found(file)
    });
    Arc::new(Shared {
        rate,
        seen: {
            let (channels, outputs) = desk.said().shape();
            let mut seen = crate::desk::Seen::with_room(channels, outputs);
            desk.seen_into(&mut seen);
            Mutex::new(seen)
        },
        seen_asks: AtomicU64::new(0),
        said: desk.said(),
        desk: BoostMutex::new(desk),
        beside: Default::default(),
        editing: Changes::default(),
        mail: DeskMail::new(),
        version: idn_common::sync::Version::at(1),
        state_text: Mutex::new(None),
        snapshots: Mutex::new(snapshots),
        snapshot_order: Mutex::new(snapshot_order),
        out,
        stop: AtomicBool::new(false),
        unsaved: Mutex::default(),
        unread: Mutex::new(unread),
        late_settings,
        files,
        saving: Saving::default(),
        starting: Mutex::new(()),
        late: AtomicU64::new(0),
        start_late: WorstLate::default(),
        behind: Behind::new(behind_ms),
        held: Held::default(),
        realtime: AtomicBool::new(false),
        realtime_refused: AtomicBool::new(false),
        recorded_to: std::sync::atomic::AtomicI64::new(0),
        clock_beat: idn_common::heartbeat::Heartbeat::new(),
        block_us: AtomicU64::new(0),
        feeds: Mutex::new(BTreeMap::new()),
        heard: Arc::default(),
        talkers: Arc::default(),
        plugins: Plugins::new(
            cfg.plugin_host
                .clone()
                .map(idn_plugin_host::host_program_at)
                .unwrap_or_else(idn_plugin_host::default_host_program),
        )
        .with_block(block)
        .with_rate(rate)
        .with_retry(cfg.plugin_retry.0, cfg.plugin_retry.1),
        syncing: Mutex::new(()),
        card_engine,
        kept_delays,
        clock_source: BoostMutex::new("own"),
        paced_by_site: AtomicBool::new(false),
        net_audio: Mutex::new(None),
        out_dropped: AtomicU64::new(0),
        receiver: Mutex::new(None),
        switchers: Mutex::new(switchers),
        switchers_here: Mutex::new(Default::default()),
        switchers_turn: Mutex::new(()),
        // The snapshot loaded when it last ran.
        snapshot: Mutex::new(snapshot_name(dir)),
        locked: AtomicBool::new(false),
        presets: Mutex::new(presets),
        input_names: Mutex::new(Vec::new()),
        input_sources: Mutex::new(Vec::new()),
        #[cfg(test)]
        test_routes: Mutex::new(None),
        #[cfg(test)]
        test_crash: Mutex::default(),
        site_origins: Mutex::new((None, std::collections::HashMap::new())),
        ring_subs: Mutex::new((None, Vec::new())),
        afv: Mutex::default(),
        recorder: BoostMutex::new(None),
        recording_busy: std::sync::atomic::AtomicUsize::new(0),
        channels_saved: std::sync::atomic::AtomicUsize::new(
            cfg.state_dir
                .as_deref()
                .and_then(saved_channel_count)
                .unwrap_or(0),
        ),
        places: recording::Places::new(cfg.library.clone(), cfg.state_dir.as_deref()),
        restart_wanted: AtomicBool::new(false),
        round_trip_last: Mutex::new(None),
        soundcheck: BoostMutex::new(None),
        live: BoostMutex::new(Vec::new()),
        player: BoostMutex::new(None),
        x32: Mutex::default(),
        iem,
        iem_meter_hz: std::sync::atomic::AtomicU32::new(iem_meter_hz),
        audit: audit.clone(),
        events,
        watcher: Mutex::default(),
        ended: Mutex::default(),
        unread_seen: Mutex::default(),
        listed: Mutex::new(None),
        unlisted_heard: Mutex::default(),
        slow_blocks: AtomicU64::new(0),
        slow_by: Default::default(),
        cards_status: Mutex::new(None),
        origin: Mutex::new(Vec::new()),
        endpoints: endpoints::Endpoints::new(publisher.clone()),
        render: Default::default(),
        moves: Default::default(),
        edits: Default::default(),
        feedback: Mutex::new(Some(Box::new(crate::feedback::Watch::new(rate)))),
        osc: Default::default(),
        late_node,
        mdns_fallback: mdns_fallback.into(),
        cfg,
    })
}

/// The sound cards (`--card-in`, `--card-out`), when the desk has one: their state noted for
/// the status.
pub(super) fn cards(shared: &Arc<Shared>) -> Option<Cards> {
    let cards = (shared.cfg.card_in.is_some() || shared.cfg.card_out.is_some()).then(|| {
        let block = shared.said.block();
        Cards::start(
            shared.cfg.card_in.clone(),
            shared.cfg.card_out.clone(),
            crate::card::Sizes {
                block,
                rate: shared.rate,
            },
            shared.card_engine.clone(),
        )
    });
    *shared.cards_status.lock_ok() = cards.as_ref().map(Cards::status_cell);
    cards
}

/// Inputs: the routable receiver on the Node, and its router, which hands each transmitter's
/// sound to the desk's timeline (none without a Node). When it fails nothing of it is left.
pub(super) fn router(shared: &Arc<Shared>, inputs: usize) -> io::Result<Option<Router>> {
    let Some(node) = late_node::node(shared) else {
        return Ok(None);
    };
    let labels = input_labels(&shared.said.settings(), inputs);
    let rx = Arc::new(AudioReceiver::register_as(
        node,
        &shared.cfg.name,
        inputs as u16,
        &labels,
        ReceiverKind::Desk,
    )?);
    *shared.receiver.lock_ok() = Some(rx.clone());
    // Each route's delay and what went wrong, to the Node, for its status and the Site
    // Manager's.
    let of = shared.card_engine.clone();
    rx.playouts_from(move |tx| of.playout(tx));
    // Its need to the site and the site's floor for it (§A.14): the desk in line
    // with the other receivers of its sources.
    let of = shared.card_engine.clone();
    rx.need_from(move |floor| {
        of.follow_floor(floor);
        of.need_ms().map(|ms| ms.ceil() as u32)
    });
    let routed = RoutedInputs {
        heard: shared.heard.clone(),
        talkers: shared.talkers.clone(),
        engine: shared.card_engine.clone(),
    };
    let router = Router::start(
        node.clone(),
        rx,
        RouterConfig {
            lossless: true,
            // The desk asks its inputs' transmitters to identify (§M.30).
            identify: true,
            mdns_fallback: shared.mdns_fallback.clone(),
        },
        move |ev| routed.on_event(ev),
    );
    if router.is_err() {
        *shared.receiver.lock_ok() = None;
    }
    router.map(Some)
}

/// What the router's callback keeps: what is known of each transmitter. Called on the
/// transmitters' receiving threads; never waits on the desk.
struct RoutedInputs {
    heard: Arc<Mutex<BTreeMap<String, Instant>>>,
    talkers: Arc<Mutex<Talkers>>,
    /// Where every source is played by its numbers, its own or counted here.
    engine: idn_audio::timed_desk::DeskCards,
}

impl RoutedInputs {
    fn on_event(&self, ev: RouterEvent<'_>) {
        match ev {
            RouterEvent::Block(b) => self.on_block(b),
            RouterEvent::Connected(tx) => self.engine.net_connected(tx),
            RouterEvent::Gone(tx) => {
                self.engine.net_gone(tx);
                self.heard.lock_ok().remove(tx);
                self.talkers.lock_ok().remove(tx);
            }
            // Who is talking on a Voice channel (§M.28.3): kept for the
            // input's name, which the saver's next pass shows. Parsed here
            // (the router bounds it: 4 KiB, a few a second), never waiting on
            // the desk.
            // Each one, changed or not, keeps them from being forgotten.
            RouterEvent::Metadata { tx, xml } => note_talkers(&self.talkers, tx, xml),
            // (The router logs it; the desk has no lamp or screen of its own.)
            RouterEvent::Identify { .. } => {}
            // (Kinds the router may add later: nothing for the desk to do.)
            _ => {}
        }
    }

    /// A block from a transmitter.
    fn on_block(&self, b: RoutedBlock<'_>) {
        // (The transmitter's name copied only the first time, here and below: nothing
        // allocated per block once it is known.)
        {
            let mut heard = self.heard.lock_ok();
            match heard.get_mut(b.tx) {
                Some(t) => *t = Instant::now(),
                None => {
                    heard.insert(b.tx.to_owned(), Instant::now());
                }
            }
        }
        // Its blocks go into its rings by their numbers, and one that gives none has its
        // samples counted. The site's latency for this receiver (§A.12), where set, is the
        // least it is played at.
        let (e, map) = (&self.engine, b.map);
        let channels = Channels {
            rows: &b.audio.channels,
            numbers: b.numbers,
        };
        match &b.audio.account {
            Some(account) => {
                let block = (account, b.audio.trip);
                e.net_arrived(b.tx, block, channels, map, b.latency_ms)
            }
            None => {
                let block = Unnumbered {
                    rate: b.audio.header.sample_rate,
                    stamp: stamp_of(b.audio.header.timestamp),
                    // (As the desk's network sources are waited for.)
                    room: FeedRoom::Desk,
                };
                e.unnumbered_arrived(b.tx, block, channels, map, b.latency_ms)
            }
        };
    }
}

/// The desk's threads (but the IEM flow's), as [`threads`] starts them.
pub(super) struct Threads {
    pub(super) clock: std::thread::JoinHandle<()>,
    pub(super) watch: std::thread::JoinHandle<()>,
    pub(super) problems: std::thread::JoinHandle<()>,
    pub(super) follow: Option<std::thread::JoinHandle<()>>,
    pub(super) switcher_outputs: Option<std::thread::JoinHandle<()>>,
    pub(super) x32_watch: Option<std::thread::JoinHandle<()>>,
    pub(super) feedback: Option<std::thread::JoinHandle<()>>,
    /// An offline desk's watch on a recording being made that it follows (§M.36).
    pub(super) following: Option<std::thread::JoinHandle<()>>,
}

/// Starts the desk's threads, in this order: the clock, the plugins' watch, the failure
/// watch, audio follows video, switchers' outputs (with a Node, or one to come), the X32,
/// feedback detection. An offline desk has the first three only (it follows no switcher, reaches no X32, and has no
/// room to feed back in), and its watch on a recording being made that it follows.
pub(super) fn threads(shared: &Arc<Shared>) -> io::Result<Threads> {
    crate::said::ready();
    #[cfg(test)]
    if super::pretend::no_threads() {
        return Ok(Threads {
            clock: std::thread::spawn(|| ()),
            watch: std::thread::spawn(|| ()),
            problems: std::thread::spawn(|| ()),
            follow: None,
            switcher_outputs: None,
            x32_watch: None,
            feedback: None,
            following: None,
        });
    }
    let clock = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("idn-mixer-clock".into())
            // Real-time where the system allows (as the plugin host's threads): at
            // normal priority blocks started up to 19 ms late with 12 of 16 cores busy,
            // 27 ms with 20 busy threads (2.4 ms idle), past the
            // inputs' 10 ms. A desk that falls behind goes back to normal priority
            // (`run`): real-time, it starved the threads feeding it.
            .spawn(move || {
                let rt = idn_common::rt::audio_this_thread();
                shared.realtime.store(rt, Ordering::Relaxed);
                shared.realtime_refused.store(!rt, Ordering::Relaxed);
                // Started again after a panic (a bug in a block's processing): the desk
                // goes on, and the status says how often.
                idn_common::heartbeat::keep_running(
                    "the desk's clock",
                    &shared.stop,
                    &shared.clock_beat,
                    || run(&shared),
                )
            })?
    };
    let watch = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("idn-mixer-plugins".into())
            // Started again after a panic, with what it remembered. (The desk played on, and
            // from then on saved nothing until it stopped, told of no failure and started no
            // plugin host again.)
            .spawn(move || {
                let mut seen = super::workers::Watched::new(&shared);
                let beat = idn_common::heartbeat::Heartbeat::new();
                idn_common::heartbeat::keep_running(
                    "the desk's saving and watching thread",
                    &shared.stop,
                    &beat,
                    || watch_plugins(&shared, &mut seen),
                )
            })?
    };
    let problems = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("idn-mixer-problems".into())
            .spawn(move || {
                idn_common::heartbeat::keep_running(
                    "the desk's failure watch",
                    &shared.stop,
                    &idn_common::heartbeat::Heartbeat::new(),
                    || problems::keep_watching(&shared),
                )
            })?
    };
    if shared.cfg.offline {
        // A recording another desk is still making, followed (§M.36): its markers read
        // again as they change, its end told.
        let following = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("idn-mixer-following".into())
                .spawn(move || super::offline::watch_following(&shared))?
        };
        return Ok(Threads {
            clock,
            watch,
            problems,
            follow: None,
            switcher_outputs: None,
            x32_watch: None,
            feedback: None,
            following: Some(following),
        });
    }
    let follow = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("idn-mixer-afv".into())
            .spawn(move || watch_switcher(&shared))?
    };
    let switcher_outputs = if shared.cfg.node.is_some() || shared.late_node.waits() {
        let shared = shared.clone();
        Some(
            std::thread::Builder::new()
                .name("idn-mixer-switchers".into())
                .spawn(move || {
                    // (A Node that comes later: from then on, as with one at the start.)
                    if late_node::wait_for_receiver(&shared) {
                        watch_switcher_outputs(&shared);
                    }
                })?,
        )
    } else {
        None
    };
    let x32_watch = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("idn-mixer-x32".into())
            .spawn(move || x32_link::watch(&shared))?
    };
    // Feedback detection (§M.31): the buses' sound analysed off the clock thread.
    let feedback = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("idn-mixer-feedback".into())
            .spawn(move || super::feedback::run(&shared))?
    };
    Ok(Threads {
        clock,
        watch,
        problems,
        follow: Some(follow),
        switcher_outputs,
        x32_watch: Some(x32_watch),
        feedback: Some(feedback),
        following: None,
    })
}
