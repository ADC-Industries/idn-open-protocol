//! Starting a desk ([`Console::start`]) in its steps: the desk as it was saved (its block
//! and rate), its output on the network, what its threads share, the sound cards, the
//! inputs (the routable receiver and its router), then its threads, always in the same
//! order: the clock, the plugins' watch, audio follows video, switchers' outputs, the X32
//! (the IEM flow's last, by `iem_link::start`).

use super::*;
use idn_open_protocol::node::routing::RoutedBlock;

/// The desk as it was when it last ran (a restart lost everything but the snapshots),
/// and its block size from it unless asked for one; the desk made at its rate, chosen
/// first. The desk and its block.
pub(super) fn desk_as_saved(
    cfg: &ConsoleConfig,
    n: usize,
    inputs: usize,
    outputs: usize,
) -> (Desk, usize) {
    // (Unreadable or not this build's: set aside and said, not saved over by the
    // fresh desk a second later.)
    let saved = cfg.state_dir.as_ref().and_then(|d| {
        idn_common::fsutil::load_saved(&d.join(DESK_FILE), |b| {
            serde_json::from_slice::<Settings>(b).ok()
        })
        .unwrap_or_else(|why| {
            idn_open_protocol::log::log(&format!("mixer: the desk: {why}"));
            None
        })
    });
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

/// The saved snapshots, made what the desk's settings are made on loading (one that
/// wasn't showed "changed" right after its recall).
pub(super) fn snapshots(
    cfg: &ConsoleConfig,
    n: usize,
    outputs: usize,
) -> BTreeMap<String, Settings> {
    cfg.state_dir
        .as_ref()
        .map(|d| load_snapshots(&d.join(SNAPSHOTS_FILE)))
        .unwrap_or_default()
        .into_iter()
        .map(|(k, s)| (k, s.normalised(n, outputs)))
        .collect()
}

/// The site's tokens the desk takes: the embedder's, else checked with the Node's site
/// membership; none without a Node.
pub(super) fn token_check(cfg: &ConsoleConfig) -> Option<Arc<idn_web::TokenCheck>> {
    cfg.token_check.clone().or_else(|| {
        cfg.node.as_ref().map(|n| {
            let e = n.enrollment().clone();
            idn_web::TokenCheck::builder("desk")
                .membership(move || Some(e.clone()))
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
    input: &Arc<Mixer>,
    iem: iem_link::Hub,
    audit: &Arc<idn_web::audit::Audit>,
    events: Arc<idn_web::problems::Events>,
    publisher: &Publisher,
) -> Arc<Shared> {
    let iem_meter_hz = desk.settings().iem_meter_hz;
    let behind_ms = desk.settings().behind_ms;
    let rate = desk.rate_hz();
    Arc::new(Shared {
        rate,
        desk: Mutex::new(desk),
        editing: Mutex::new(()),
        version: idn_common::sync::Version::at(1),
        snapshots: Mutex::new(snapshots),
        snapshot_order: Mutex::new(load_state(
            cfg.state_dir.as_deref(),
            SNAPSHOT_ORDER_FILE,
            |b| serde_json::from_slice(b).ok(),
        )),
        out,
        stop: AtomicBool::new(false),
        unsaved: Mutex::default(),
        late: AtomicU64::new(0),
        start_late: WorstLate::default(),
        behind: Behind::new(behind_ms),
        realtime: AtomicBool::new(false),
        clock_beat: idn_common::heartbeat::Heartbeat::new(),
        block_us: AtomicU64::new(0),
        lanes: Arc::default(),
        input: input.clone(),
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
        card_out: Arc::default(),
        card_time: Mutex::new(None),
        clock_source: Mutex::new(("own", 0.0)),
        paced_by_site: AtomicBool::new(false),
        arrivals: Arc::default(),
        net_audio: Mutex::new(None),
        out_dropped: AtomicU64::new(0),
        receiver: Mutex::new(None),
        switchers: Mutex::new(load_state(cfg.state_dir.as_deref(), SWITCHERS_FILE, |b| {
            serde_json::from_slice(b).ok()
        })),
        switchers_here: Mutex::new(Default::default()),
        switchers_turn: Mutex::new(()),
        // The snapshot loaded when it last ran.
        snapshot: Mutex::new(
            cfg.state_dir
                .as_ref()
                .and_then(|d| std::fs::read_to_string(d.join(SNAPSHOT_FILE)).ok())
                .map(|n| n.trim().to_owned())
                .filter(|n| !n.is_empty()),
        ),
        locked: AtomicBool::new(false),
        presets: Mutex::new(load_state(cfg.state_dir.as_deref(), PRESETS_FILE, |b| {
            serde_json::from_slice(b).ok()
        })),
        input_names: Mutex::new(Vec::new()),
        input_sources: Mutex::new(Vec::new()),
        #[cfg(test)]
        test_routes: Mutex::new(None),
        site_origins: Mutex::new((None, std::collections::HashMap::new())),
        ring_subs: Mutex::new((None, Vec::new())),
        afv: Mutex::default(),
        recorder: Mutex::new(None),
        recording_busy: std::sync::atomic::AtomicUsize::new(0),
        channels_saved: std::sync::atomic::AtomicUsize::new(
            cfg.state_dir
                .as_deref()
                .and_then(saved_channel_count)
                .unwrap_or(0),
        ),
        places: recording::Places::new(cfg.library.clone()),
        restart_wanted: AtomicBool::new(false),
        round_trip_last: Mutex::new(None),
        soundcheck: Mutex::new(None),
        live: Mutex::new(Vec::new()),
        player: Mutex::new(None),
        x32: Mutex::default(),
        iem,
        iem_meter_hz: std::sync::atomic::AtomicU32::new(iem_meter_hz),
        audit: audit.clone(),
        events,
        watcher: Mutex::default(),
        listed: Mutex::new(None),
        unlisted_heard: Mutex::default(),
        slow_blocks: AtomicU64::new(0),
        cards_status: Mutex::new(None),
        origin: Mutex::new(Vec::new()),
        endpoints: endpoints::Endpoints::new(publisher.clone()),
        render: Default::default(),
        moves: Default::default(),
        edits: Default::default(),
        feedback: Mutex::new(crate::feedback::Watch::new(rate)),
        osc: Default::default(),
        cfg,
    })
}

/// The sound cards (`--card-in`, `--card-out`), when the desk has one: the clock to
/// follow and their state noted for the status.
pub(super) fn cards(shared: &Arc<Shared>, input: &Arc<Mixer>) -> Option<Cards> {
    let cards = (shared.cfg.card_in.is_some() || shared.cfg.card_out.is_some()).then(|| {
        let block = shared.desk.lock_ok().block();
        Cards::start(
            shared.cfg.card_in.clone(),
            shared.cfg.card_out.clone(),
            input.clone(),
            shared.card_out.clone(),
            shared.cfg.latency_ms,
            block,
            shared.rate,
        )
    });
    *shared.card_time.lock_ok() = cards.as_ref().and_then(|c| c.time.clone());
    *shared.cards_status.lock_ok() = cards.as_ref().map(Cards::status_cell);
    cards
}

/// Inputs: the routable receiver on the Node, and its router making a lane per
/// transmitter (none without a Node).
pub(super) fn router(
    shared: &Arc<Shared>,
    input: &Arc<Mixer>,
    inputs: usize,
) -> io::Result<Option<Router>> {
    let Some(node) = &shared.cfg.node else {
        return Ok(None);
    };
    let labels = input_labels(shared.desk.lock_ok().settings(), inputs);
    let rx = Arc::new(AudioReceiver::register_as(
        node,
        &shared.cfg.name,
        inputs as u16,
        &labels,
        ReceiverKind::Desk,
    )?);
    *shared.receiver.lock_ok() = Some(rx.clone());
    // Its need to the site and the site's floor for it (§A.14): the desk in line
    // with the other receivers of its sources.
    if shared.cfg.adaptive {
        rx.attach_mixer(input);
    }
    // Each route's lane lock to the Node, for its status and the Site Manager's.
    {
        let lanes = shared.lanes.clone();
        rx.lanes_from(move |tx| lanes.lock_ok().get(tx).map(Lane::stats));
    }
    let routed = RoutedInputs {
        lanes: shared.lanes.clone(),
        heard: shared.heard.clone(),
        talkers: shared.talkers.clone(),
        arrivals: shared.arrivals.clone(),
        input: input.clone(),
        latency: shared.cfg.latency_ms,
        adaptive: shared.cfg.adaptive,
        targets: Mutex::default(),
    };
    Ok(Some(Router::start(
        node.clone(),
        rx,
        RouterConfig {
            lossless: true,
            // The desk asks its inputs' transmitters to identify (§M.30).
            identify: true,
        },
        move |ev| routed.on_event(ev),
    )?))
}

/// What the router's callback keeps: each transmitter's lane and what is known of it.
/// Called on the transmitters' lane threads; never waits on the desk.
struct RoutedInputs {
    lanes: Arc<Mutex<BTreeMap<String, Lane>>>,
    heard: Arc<Mutex<BTreeMap<String, Instant>>>,
    talkers: Arc<Mutex<Talkers>>,
    arrivals: Arc<idn_open_protocol::audio::pace::Arrivals>,
    input: Arc<Mixer>,
    /// The desk's input latency (ms), unless the site sets the receiver's.
    latency: u32,
    /// Lanes adapt to their path (R.30).
    adaptive: bool,
    /// Each same-machine transmitter's target: (ms, last needed).
    targets: Mutex<BTreeMap<String, (u32, Instant)>>,
}

impl RoutedInputs {
    fn on_event(&self, ev: RouterEvent<'_>) {
        match ev {
            RouterEvent::Block(b) => self.on_block(b),
            RouterEvent::Gone(tx) => {
                self.lanes.lock_ok().remove(tx);
                self.targets.lock_ok().remove(tx);
                self.heard.lock_ok().remove(tx);
                self.talkers.lock_ok().remove(tx);
                self.arrivals.forget(tx);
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

    /// A block from a transmitter, into its lane (made for it the first time).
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
        // Counted by its timecode (a lost block still counts) and timed
        // when it arrived, not when handled here.
        self.arrivals.note(
            b.tx,
            b.audio.header.timecode,
            b.audio.channels.first().map_or(0, Vec::len) as u64,
            b.audio.header.sample_rate,
            b.audio.received,
        );
        let mut l = self.lanes.lock_ok();
        // The desk's own, unless the site sets the receiver's (§A.12).
        let want = b.latency_ms.unwrap_or(self.latency);
        // A program on this machine (shared memory, the ASIO driver)
        // runs on the desk's clock (R.26): its sound needs only its own
        // block and a little room (the lane grows on an underrun).
        // From its largest block of the last 10 s: up at once, down
        // only after 10 s and by 2 ms or more. Each block's own made a
        // source whose blocks vary (128 or 256 frames) refill its lane
        // over and over: continuous crackle.
        let want = if b.audio.via == "machine" && b.latency_ms.is_none() {
            let rate = b.audio.header.sample_rate.max(1) as u64;
            let frames = b.audio.channels.first().map_or(0, Vec::len) as u64;
            let need = (frames * 1000).div_ceil(rate) as u32 + 3;
            let now = Instant::now();
            let mut t = self.targets.lock_ok();
            let e = match t.get_mut(b.tx) {
                Some(e) => e,
                None => t.entry(b.tx.to_owned()).or_insert((need, now)),
            };
            if need > e.0 {
                *e = (need, now);
            } else if need + 2 > e.0 {
                e.1 = now;
            } else if now.duration_since(e.1) > Duration::from_secs(10) {
                *e = (need, now);
            }
            want.min(e.0)
        } else {
            want
        };
        // Adapting (R.30): a network source from its path's start, a
        // program here from its own need (never under it); in line with
        // the others either way. The site's latency still wins.
        let here = b.audio.via == "machine";
        let adaptive = self.adaptive;
        let lane = match l.get_mut(b.tx) {
            Some(lane) => lane,
            None => l.entry(b.tx.to_owned()).or_insert_with(|| {
                self.input.lane(&LaneConfig {
                    latency_ms: if adaptive && !here && b.latency_ms.is_none() {
                        b.path.start_ms()
                    } else {
                        want
                    },
                    max_correction_ppm: 1000.0,
                    adaptive,
                    min_ms: if here { want } else { 2 },
                    keep_start_level: false,
                    extra_ms: 0,
                    ..Default::default()
                })
            }),
        };
        if adaptive {
            lane.follow_site(b.latency_ms);
        } else {
            lane.follow_latency(want);
        }
        // (Paced by the site clock, as the desk may be: passed through at once, §C.4.)
        let (at, paced) = idn_open_protocol::audio::site_stamp(
            b.audio.header.timestamp,
            b.audio.header.metadata.as_deref(),
        );
        lane.push_timed_paced(
            b.audio.header.sample_rate,
            &b.audio.channels,
            Some(b.map),
            at,
            paced,
        );
    }
}

/// The desk's threads (but the IEM flow's), as [`threads`] starts them.
pub(super) struct Threads {
    pub(super) clock: std::thread::JoinHandle<()>,
    pub(super) watch: std::thread::JoinHandle<()>,
    pub(super) follow: Option<std::thread::JoinHandle<()>>,
    pub(super) switcher_outputs: Option<std::thread::JoinHandle<()>>,
    pub(super) x32_watch: Option<std::thread::JoinHandle<()>>,
    pub(super) feedback: Option<std::thread::JoinHandle<()>>,
    /// An offline desk's watch on a recording being made that it follows (§M.36).
    pub(super) following: Option<std::thread::JoinHandle<()>>,
}

/// Starts the desk's threads, in this order: the clock, the plugins' watch, audio follows
/// video, switchers' outputs (with a Node), the X32, feedback detection. An offline desk
/// has the first two only (it follows no switcher, reaches no X32, and has no room to
/// feed back in), and its watch on a recording being made that it follows.
pub(super) fn threads(shared: &Arc<Shared>, input: &Arc<Mixer>) -> io::Result<Threads> {
    let clock = {
        let shared = shared.clone();
        let input = input.clone();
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
                // Started again after a panic (a bug in a block's processing): the desk
                // goes on, and the status says how often.
                idn_common::heartbeat::keep_running(
                    "the desk's clock",
                    &shared.stop,
                    &shared.clock_beat,
                    || run(&shared, &input),
                )
            })?
    };
    let watch = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("idn-mixer-plugins".into())
            .spawn(move || watch_plugins(&shared))?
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
    let switcher_outputs = match &shared.cfg.node {
        Some(_) => {
            let shared = shared.clone();
            Some(
                std::thread::Builder::new()
                    .name("idn-mixer-switchers".into())
                    .spawn(move || watch_switcher_outputs(&shared))?,
            )
        }
        None => None,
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
        follow: Some(follow),
        switcher_outputs,
        x32_watch: Some(x32_watch),
        feedback: Some(feedback),
        following: None,
    })
}
