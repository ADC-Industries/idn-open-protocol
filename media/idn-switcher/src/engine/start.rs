//! Starting the switcher: its program output appears on the network at once, black until
//! an input is put on program.

use super::*;

impl Switcher {
    /// Starts: the program output appears on the network at once, black until an input
    /// is put on program.
    pub fn start(mut cfg: SwitcherConfig) -> io::Result<Switcher> {
        // One of the rates the switcher runs at (`idn-node.md` §N.40), else the default.
        if !idn_open_protocol::node::rate::valid(cfg.rate) {
            cfg.rate = DEFAULT_RATE;
        }
        let rate = cfg.rate;
        // (`cfg.discovery_server` stays the program's own setting: with the IDN Node's
        // encryption and none set, the library's outputs, inputs and browsers follow the
        // Node's, idn-node.md §N.1.)
        let publisher = open_publisher(&cfg, cfg.secure.clone(), cfg.discovery_server.clone())?;
        let alive = Alive::default();
        let outputs = open_outputs(&cfg, &publisher, &alive)?;
        let shared = new_shared(cfg, rate, publisher, outputs, alive.clone());
        // The routable receiver: its routes come from the Node.
        if let Some(node) = &shared.cfg.node {
            *shared.routing.node.lock_ok() = Some(node.clone());
            start_routing(&shared, node)?;
        }
        // The GPU compositor now, before any input opens: inputs keep their pictures on its
        // GPU (§E.27), and decoders decode there.
        #[cfg(feature = "gpu")]
        if shared.cfg.gpu {
            let made = make_gpu(&shared);
            *shared.comp.gpu_seed.lock_ok() = Some(match &made {
                Ok(g) => {
                    *shared.comp.gpu_hand.lock_ok() = Some(g.hand_in());
                    Ok(g.seed())
                }
                Err(e) => Err(e.clone()),
            });
            *shared.comp.gpu_made.lock_ok() = Some(made);
        }
        // A thread that can't start after the clock: the clock and the others started are
        // stopped (else the clock ran on for the life of the process, its output on the
        // network).
        let mut started = StopOnDrop(Some(shared.clone()));
        let Threads {
            clock,
            triggers,
            desks,
            filters,
            titles,
            data,
            title_files,
            sound,
        } = spawn_threads(&shared)?;
        started.0 = None;
        Ok(Switcher {
            shared,
            clock: Some(clock),
            triggers: Some(triggers),
            desks,
            filters,
            titles: Some(titles),
            data: Some(data),
            title_files: Some(title_files),
            sound,
            _alive: alive,
        })
    }
}

/// What announces the outputs, with the encryption `secure`, through `discovery_server`
/// when there is one.
fn open_publisher(
    cfg: &SwitcherConfig,
    secure: Option<idn_open_protocol::secure::SecureConfig>,
    discovery_server: Option<String>,
) -> io::Result<Publisher> {
    Publisher::new(PublisherConfig {
        mdns: cfg.mdns,
        secure,
        discovery_server,
        ..Default::default()
    })
}

/// The outputs that took no receiver, as the Node hadn't answered, go on with its
/// encryption ([`Shared::site`]), name for the machine and Discovery Server. They stay the
/// same outputs: their ports, streams and recordings go on. When one can't, it
/// and the state's `waiting_for_node` stay as they are, and this may be called again.
pub(super) fn secure_outputs(sh: &Shared) -> io::Result<()> {
    let (secure, discovery_server) = sh.site();
    let publisher = open_publisher(&sh.cfg, secure, discovery_server)?;
    // (An output being made now is in its list once the lock is had, one made later has
    // the new publisher.)
    let _old = std::mem::replace(&mut *sh.outs.publisher.lock_ok(), publisher.clone());
    let mixes: Vec<Arc<Output>> = sh.outs.mix_outs.lock_ok().values().cloned().collect();
    let multiview = sh.mv.multiview_out.lock_ok().clone();
    let outputs = std::iter::once(&*sh.outs.program_out)
        .chain(sh.outs.preview_out.as_deref())
        .chain(multiview.as_deref())
        .chain(mixes.iter().map(|m| &**m))
        .chain(std::iter::once(&sh.monitor.monitor_net));
    let mut failed = None;
    for o in outputs {
        if let Err(e) = o.take_site(&publisher) {
            failed = failed.or(Some(io::Error::new(e.kind(), format!("{}: {e}", o.name()))));
        }
    }
    if let Some(e) = failed {
        return Err(e);
    }
    sh.outs.waiting.store(false, Ordering::Relaxed);
    Ok(())
}

/// The program's outputs on the network, opened at the start.
struct Outputs {
    program_out: Arc<Output>,
    program_hdr: Option<hdr_sender::HdrSender>,
    preview_out: Option<Arc<Output>>,
    multiview_out: Option<Arc<Output>>,
    monitor_net: Output,
}

/// The program's output (with its HDR sender), the preview's and the multiview's when
/// asked for, and the monitor's sound, on `publisher`. (`alive`: for the HDR sender's thread.)
fn open_outputs(cfg: &SwitcherConfig, publisher: &Publisher, alive: &Alive) -> io::Result<Outputs> {
    let mut program_cfg = fed_output_config(&cfg.name, &cfg.out_codec);
    program_cfg.listed = cfg.publish_program;
    let hdr = cfg.hdr != idn_open_protocol::color::Transfer::Sdr;
    if hdr {
        // Its colour said with every picture (§E.7), BT.2100.
        program_cfg.color_info = Some(idn_open_protocol::color::to_hdr::hdr_color_info(cfg.hdr));
    }
    let program_out = Arc::new(Output::new(publisher, program_cfg)?);
    program_out.set_frame_rate(cfg.fps);
    let program_hdr =
        hdr.then(|| hdr_sender::HdrSender::new(program_out.clone(), cfg.hdr, alive.clone()));
    let preview_out = if cfg.preview_output {
        let o = Output::new(
            publisher,
            output_config(&extra_source_name(&cfg.name, PREVIEW_OUTPUT)),
        )?;
        o.set_frame_rate(cfg.fps);
        Some(Arc::new(o))
    } else {
        None
    };
    let multiview_out = if cfg.multiview_output {
        let o = Output::new(
            publisher,
            OutputConfig::new(&extra_source_name(&cfg.name, MULTIVIEW_OUTPUT)),
        )?;
        o.set_frame_rate(multiview_rate(cfg.fps));
        Some(Arc::new(o))
    } else {
        None
    };
    // The monitor's sound on the network (§S.25), for a desk's headphones.
    let monitor_net = Output::new(
        publisher,
        output_config(&extra_source_name(&cfg.name, MONITOR_OUTPUT)),
    )?;
    Ok(Outputs {
        program_out,
        program_hdr,
        preview_out,
        multiview_out,
        monitor_net,
    })
}

/// The switcher's shared state as it starts: its settings `cfg` (at `rate`), its
/// `outputs` on `publisher`, nothing on program; `alive` tells its end.
fn new_shared(
    cfg: SwitcherConfig,
    rate: u32,
    publisher: Publisher,
    outputs: Outputs,
    alive: Alive,
) -> Arc<Shared> {
    let Outputs {
        program_out,
        program_hdr,
        preview_out,
        multiview_out,
        monitor_net,
    } = outputs;
    let limits = Arc::new(KeptLimits::of(&cfg));
    Arc::new(Shared {
        mdns_fallback: cfg.mdns_fallback.into(),
        state: Mutex::new(State {
            version: 1,
            program: None,
            preview: None,
            kind: Kind::Mix,
            duration: 1.0,
            position: 0.0,
            running: false,
            ftb: false,
            ftb_level: 0.0,
            audio: AudioSource::FollowProgram,
            gain_db: 0.0,
            delay_ms: 0,
            audio_denoise: false,
            last_stage: LastStage::default(),
            mdns_fallback: None,
            net_wait: NET_WAIT,
            net_safety_pct: NET_SAFETY_PCT,
            take_feed: false,
            triggers: Vec::new(),
            stingers: vec![None; STINGERS],
            cut_done: false,
            mixes: BTreeMap::new(),
            monitor: Monitor::default(),
            chroma: crate::chroma::ChromaPrefs::default(),
            mixing: cfg.mixing,
        }),
        changed: Condvar::new(),
        inputs: Mutex::new(BTreeMap::new()),
        next_id: AtomicU64::new(1),
        stop: AtomicBool::new(false),
        captions: Mutex::new(Captions::default()),
        outs: OutputParts {
            program_out,
            program_hdr,
            preview_out,
            preview_dropped: AtomicU64::new(0),
            publisher: Mutex::new(publisher),
            waiting: AtomicBool::new(cfg.secure.as_ref().is_some_and(|s| s.is_refusing())),
            mix_outs: Mutex::new(BTreeMap::new()),
            next_mix: AtomicU64::new(1),
        },
        mv: MultiviewParts {
            multiview_out: Mutex::new(multiview_out),
            multiview_layout: Mutex::new(None),
            multiview: Mutex::new((0, None)),
            multiview_wanted: Mutex::new(Instant::now()),
            multiview_jpeg: Mutex::new(None),
            thumbs_wanted: Mutex::new(BTreeMap::new()),
        },
        layers: LayerParts {
            scenes: Mutex::new(Arc::new(BTreeMap::new())),
            globals: Mutex::new(BTreeMap::new()),
            next_global: AtomicU64::new(1),
            layer_fades: Mutex::new(BTreeMap::new()),
        },
        titling: TitleParts {
            titles: Mutex::new(BTreeMap::new()),
            title_texts: Mutex::new(BTreeMap::new()),
            title_pictures: Mutex::new(BTreeMap::new()),
            title_set: Mutex::new(()),
            title_data: Mutex::new(BTreeMap::new()),
            fonts: Mutex::new(None),
            title_loader: Mutex::new(None),
            title_stamp: Mutex::new(None),
            data_dirs: Mutex::new(Vec::new()),
            timers: Mutex::new(BTreeMap::new()),
            timer_ticks: AtomicU64::new(0),
        },
        cams: CameraParts {
            cameras: Mutex::new(BTreeMap::new()),
            recalls: Mutex::new(BTreeMap::new()),
            views: Mutex::new(BTreeMap::new()),
        },
        media: MediaParts {
            slides: Mutex::new(BTreeMap::new()),
            loader: Mutex::new(None),
            on_stinger: Mutex::new(None),
        },
        comp: GpuParts {
            #[cfg(feature = "gpu")]
            gpu_made: Mutex::new(None),
            #[cfg(feature = "gpu")]
            gpu_hand: Mutex::new(None),
            #[cfg(feature = "gpu")]
            gpu_seed: Mutex::new(None),
            #[cfg(feature = "gpu")]
            gpu_again: Mutex::new(Again::new(cfg.gpu_retry)),
            #[cfg(feature = "gpu")]
            gpu_lost: AtomicBool::new(false),
            #[cfg(feature = "gpu")]
            gpu_filters: Arc::default(),
            #[cfg(feature = "gpu")]
            kept_on_gpu: Arc::new(AllKept::new(limits.clone(), LeftOver::of(&cfg))),
            limits,
            views_on_gpu: AtomicBool::new(false),
            too_large: AtomicBool::new(false),
            mixes_on_gpu: AtomicBool::new(false),
            hdr_path: std::sync::atomic::AtomicU8::new(0),
            compositor: Mutex::new("CPU".into()),
            chroma: Mutex::new(ChromaRun::default()),
            mixing: Mutex::default(),
            linear: AtomicBool::new(false),
        },
        sound: SoundParts {
            heard: Mutex::new(Vec::new()),
            timed: Arc::new(Timed::new(rate)),
            tracks: Mutex::new(Vec::new()),
            #[cfg(feature = "card")]
            card: Mutex::new(None),
            #[cfg(feature = "card")]
            card_change: Mutex::new(()),
            #[cfg(feature = "card")]
            card_on_air: AtomicBool::new(false),
        },
        routing: RoutingParts {
            desk_late: Arc::default(),
            router: Mutex::new(None),
            receiver: Mutex::new(None),
            feeds: Mutex::new(BTreeMap::new()),
            desks: Mutex::new(BTreeMap::new()),
            node: Mutex::new(None),
            late: Mutex::new(None),
            unencrypted: Mutex::default(),
        },
        sources: SourceLists {
            text_sources: Mutex::new(Vec::new()),
            other_sources: Mutex::new(Vec::new()),
            listed: Mutex::new(None),
            site_answered: AtomicBool::new(false),
        },
        monitor: MonitorParts {
            monitor_net,
            monitor_out: Mutex::new(MonitorOut::default()),
            monitor_ready: Condvar::new(),
            #[cfg(feature = "card")]
            monitor_card: Mutex::new(None),
        },
        clock: ClockParts {
            frame_clock: Mutex::new(None),
            source: Mutex::new("own"),
            own_clock: AtomicBool::new(false),
            frame_sync: AtomicBool::new(true),
            own_forced: own_clock_asked(),
            clock_runs: std::sync::atomic::AtomicU64::new(0),
            frame_beat: idn_common::heartbeat::Heartbeat::new(),
            usage: Mutex::new(Arc::default()),
            scenes_left: Mutex::default(),
            same_frame: same_frame_set(&cfg),
            own_turn_late: AtomicBool::new(false),
            scenes_drawn: Mutex::default(),
            planned: Mutex::default(),
            frame_us: AtomicU64::new(0),
            late: AtomicU64::new(0),
            gpu_late: AtomicU64::new(0),
            priority: std::sync::atomic::AtomicU8::new(Priority::Normal as u8),
            parts: Default::default(),
            gpu_parts: Default::default(),
            read_apart: Default::default(),
            scene_parts: Default::default(),
            worst: Mutex::new(Worst::default()),
        },
        alive,
        cfg,
    })
}

/// The switcher's threads, started after its state is made.
struct Threads {
    clock: std::thread::JoinHandle<()>,
    triggers: std::thread::JoinHandle<()>,
    desks: Option<std::thread::JoinHandle<()>>,
    /// (With the one that reads kept pictures back from the GPU.)
    filters: Vec<std::thread::JoinHandle<()>>,
    titles: std::thread::JoinHandle<()>,
    data: std::thread::JoinHandle<()>,
    title_files: std::thread::JoinHandle<()>,
    sound: Vec<std::thread::JoinHandle<()>>,
}

/// One of the switcher's threads besides the frame clock: `run` until the switcher stops,
/// started again after a panic (`what` names it in the log), so an error in one doesn't
/// end it for the rest of a service.
fn kept_running(
    shared: &Arc<Shared>,
    name: &str,
    what: &'static str,
    mut run: impl FnMut(&Arc<Shared>) + Send + 'static,
) -> io::Result<std::thread::JoinHandle<()>> {
    let shared = shared.clone();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let beat = idn_common::heartbeat::Heartbeat::new();
            idn_common::heartbeat::keep_running(what, &shared.stop, &beat, || run(&shared));
        })
}

/// The frame clock and the switcher's other threads started; `Err` when one can't be
/// (those started already then see `stop`, set by the caller's guard).
fn spawn_threads(shared: &Arc<Shared>) -> io::Result<Threads> {
    let clock = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("idn-switcher-clock".into())
            // Started again after a panic: the program goes on, the status says how
            // often (the crash report has why).
            .spawn(move || {
                idn_common::heartbeat::keep_running(
                    "the switcher's frame clock",
                    &shared.stop,
                    &shared.clock.frame_beat,
                    || frame_clock(&shared),
                )
            })?
    };
    // The program's sound: made by one thread, sent by another.
    let (made, sent) = (shared.sound.timed.clone(), shared.sound.timed.clone());
    let sound = vec![
        kept_running(
            shared,
            "idn-switcher-sound",
            "the switcher's sound",
            move |sh| make_sound(sh, &made),
        )?,
        kept_running(
            shared,
            "idn-switcher-sound-out",
            "the sending of the switcher's sound",
            move |sh| send_sound(sh, &sent),
        )?,
    ];
    // (What it has seen is kept across a restart: a scene on air doesn't fire again.)
    let mut seen = Seen::default();
    let triggers = kept_running(
        shared,
        "idn-switcher-triggers",
        "the switcher's tally and triggers",
        move |sh| triggers_watch(sh, &mut seen),
    )?;
    // Desks and IDN Data feeds are found with or without a Node (without one they
    // were never listed, and a Node that couldn't be reached went unnoticed); only the
    // desks' sound feeds need it.
    let desks = Some(kept_running(
        shared,
        "idn-switcher-desks",
        "the switcher's list of sources and desks",
        watch_desks,
    )?);
    #[allow(unused_mut)]
    let mut filters = vec![
        kept_running(
            shared,
            "idn-switcher-filters",
            "the switcher's filters run ahead of the frames",
            filters_ahead,
        )?,
        kept_running(
            shared,
            "idn-switcher-slow",
            "the switcher's slow filters run ahead of the frames",
            slow_filters_ahead,
        )?,
    ];
    #[cfg(feature = "gpu")]
    filters.push(kept_running(
        shared,
        "idn-switcher-down",
        "the switcher's reading of kept pictures from the GPU",
        read_down,
    )?);
    let titles = kept_running(
        shared,
        "idn-switcher-titles",
        "the switcher's titles and timers",
        titles_tick,
    )?;
    let data = kept_running(
        shared,
        "idn-switcher-data",
        "the switcher's title data and captions",
        data_tick,
    )?;
    let title_files = kept_running(
        shared,
        "idn-switcher-title-files",
        "the switcher's look at title pictures",
        title_files_watch,
    )?;
    Ok(Threads {
        clock,
        triggers,
        desks,
        filters,
        titles,
        data,
        title_files,
        sound,
    })
}

/// Sets `stop` (and wakes the threads waiting) when dropped still holding the switcher's
/// state: [`Switcher::start`] failing after its frame clock started.
struct StopOnDrop(Option<Arc<Shared>>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if let Some(sh) = self.0.take() {
            sh.stop.store(true, Ordering::Relaxed);
            sh.changed.notify_all();
        }
    }
}

impl Switcher {
    /// What the site sets for this machine now (`options/1`, §E.20): through its own
    /// membership, else the IDN Node's. `None` outside a site.
    pub fn site_options(&self) -> Option<idn_open_protocol::trust::Resolved> {
        let own = self.shared.cfg.secure.as_ref().and_then(|s| s.site.clone());
        let e = own.or_else(|| {
            let node = self.shared.routing.node.lock_ok();
            node.as_ref().map(|n| n.enrollment().clone())
        })?;
        Some(e.options().for_device(&e.fingerprint()))
    }

    /// The machine's IDN Node, reached after the start (it wasn't running then; the
    /// program looks for it again, `idn-switcher`): from now on the switcher is its
    /// routable receiver (routes from the matrix and `idn route` come in), the desks'
    /// feeds are routed through it (§S.26), and the frame clock follows the site's time
    /// once the Node's clock is usable (the connection hears it), as with a Node at the
    /// start. Unless [`SwitcherConfig::secure`] was given, the connections opened from now
    /// on have the site's encryption and Discovery Server: new inputs, inputs coming into
    /// use, and those that aren't connected. One connected now is left as it is until it is
    /// opened again. Outputs that take no receiver because the Node hadn't answered
    /// ([`waits_for_node`](Self::waits_for_node)) take its encryption now and let receivers
    /// in, with nothing that runs interrupted; those started otherwise keep theirs until the
    /// next start, as the machine's sound rate does. When they can't take it (the log says
    /// why) they go on refusing: give it a Node again to try once more. False when it has a
    /// Node already (nothing else is done).
    pub fn attach_node(&self, node: Arc<idn_open_protocol::node::Node>) -> bool {
        let sh = &self.shared;
        let secure = node.secure_config();
        let waits = sh.waits_for_node();
        let first = {
            let mut n = sh.routing.node.lock_ok();
            let first = n.is_none();
            if !first && !waits {
                return false;
            }
            // (The first Node's stays: that one is kept.)
            sh.routing.late.lock_ok().get_or_insert(secure);
            if first {
                *n = Some(node.clone());
            }
            first
        };
        if first {
            if let Err(e) = start_routing(sh, &node) {
                idn_open_protocol::log::log(&format!("switcher: no routable receiver: {e}"));
            }
            if sh.given_secure().is_none() {
                reopen_waiting(sh);
            }
            idn_open_protocol::log::log(
                "switcher: the IDN Node is here now: the site clock, the desks' sound feeds and the site's encryption for new connections through it",
            );
        }
        if waits {
            idn_open_protocol::log::log(&match secure_outputs(sh) {
                Ok(()) => {
                    "switcher: its outputs have the IDN Node's encryption now and take receivers"
                        .to_owned()
                }
                Err(e) => format!("switcher: its outputs still take no receiver: {e}"),
            });
        }
        bump(&mut sh.state.lock_ok(), &sh.changed);
        first
    }

    /// Whether its outputs take no receiver because the IDN Node hasn't answered yet
    /// ([`SwitcherConfig::secure`]); the state's `waiting_for_node`.
    pub fn waits_for_node(&self) -> bool {
        self.shared.waits_for_node()
    }

    /// The outputs given `secure` as [`attach_node`](Self::attach_node) gives them the Node's.
    #[cfg(test)]
    pub(crate) fn secure_outputs_with(
        &self,
        secure: idn_open_protocol::secure::SecureConfig,
    ) -> io::Result<()> {
        *self.shared.routing.late.lock_ok() = Some(secure);
        secure_outputs(&self.shared)
    }
}

/// The switcher as the Node's routable receiver, named like the program (§S.26): routes
/// come from the Node, their sound goes to [`Timed`]. `Err` when its router can't start; a
/// receiver the Node refuses is said in the log.
fn start_routing(
    shared: &Arc<Shared>,
    node: &Arc<idn_open_protocol::node::Node>,
) -> io::Result<()> {
    use idn_open_protocol::node::routing::{
        AudioReceiver, ReceiverKind, Router, RouterConfig, RouterEvent,
    };
    let labels: Vec<String> = ["Program L", "Program R"]
        .map(str::to_owned)
        .into_iter()
        .chain((1..=MIXES).flat_map(|k| [format!("Mix {k} L"), format!("Mix {k} R")]))
        .collect();
    let rx = match AudioReceiver::register_as(
        node,
        &shared.cfg.name,
        FEED_CHANNELS as u16,
        &labels,
        ReceiverKind::Switcher,
    ) {
        Ok(rx) => Arc::new(rx),
        Err(e) => {
            idn_open_protocol::log::log(&format!("switcher: no routable receiver: {e}"));
            return Ok(());
        }
    };
    *shared.routing.receiver.lock_ok() = Some(rx.clone());
    let late = shared.routing.desk_late.clone();
    let timed = shared.sound.timed.clone();
    // How each route is played to the Node, for its status and the Site Manager's. (The
    // program goes out stamped with when its sound was taken: it needs no floor of the
    // site's, and asks nobody to wait for it.)
    let t = timed.clone();
    rx.playouts_from(move |tx| t.playout(tx));
    let r = Router::start(
        node.clone(),
        rx,
        RouterConfig {
            mdns_fallback: shared.mdns_fallback.clone(),
            ..Default::default()
        },
        move |ev| match ev {
            RouterEvent::Block(b) => timed.routed(&b),
            RouterEvent::Connected(tx) => timed.routed_connected(tx),
            RouterEvent::Gone(tx) => {
                timed.routed_gone(tx);
                late.lock_ok().remove(tx);
            }
            // A desk says how late its own processing has each of its channels.
            RouterEvent::Metadata { tx, xml } => {
                if let Some(said) = parse_late(xml) {
                    late.lock_ok().insert(tx.to_owned(), said);
                }
            }
            // Identify (not announced: this router leaves `identify` off) and later events.
            _ => {}
        },
    )?;
    *shared.routing.router.lock_ok() = Some(r);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thread of the switcher's that panics is started again, as the frame clock is.
    #[test]
    fn a_thread_that_panics_is_started_again() {
        let sw = Switcher::start(SwitcherConfig {
            name: "KeptRunning".into(),
            width: 320,
            height: 180,
            fps: (30, 1),
            mdns: Some(false),
            gpu: false,
            ..Default::default()
        })
        .unwrap();
        let mut runs = 0;
        let (tx, rx) = std::sync::mpsc::channel();
        let t = kept_running(&sw.shared, "test-kept", "the test's thread", move |_| {
            runs += 1;
            let _ = tx.send(runs);
            assert!(runs > 1, "a bug in it");
        })
        .unwrap();
        t.join().unwrap();
        assert_eq!(rx.iter().collect::<Vec<i32>>(), [1, 2]);
    }

    /// A switcher whose Node hadn't answered says so and lets no receiver in unencrypted,
    /// while its own connections are made as without one; one told to do without the Node
    /// sends at once.
    #[test]
    fn a_switcher_without_its_node_takes_no_receiver() {
        let shows = |secure| {
            let sw = Switcher::start(SwitcherConfig {
                name: "Waiting test".into(),
                width: 320,
                height: 180,
                fps: (30, 1),
                mdns: Some(false),
                gpu: false,
                secure,
                ..Default::default()
            })
            .unwrap();
            let st = sw.state();
            assert!(sw.shared.site().0.is_none());
            let port = sw.shared.outs.program_out.port();
            let i = Input::open(InputConfig::new(&format!("127.0.0.1:{port}"))).unwrap();
            let until = Instant::now() + Duration::from_secs(3);
            let mut seen = false;
            while !seen && Instant::now() < until {
                seen = matches!(
                    i.recv(Duration::from_millis(100)),
                    Some(InputEvent::Video(_) | InputEvent::Audio(_))
                );
            }
            (st["waiting_for_node"].as_bool().unwrap(), seen)
        };
        let refusing = idn_open_protocol::secure::SecureConfig::refusing();
        assert_eq!(shows(Some(refusing)), (true, false));
        assert_eq!(shows(None), (false, true));
    }

    /// Once the Node answers, every output takes its encryption where it is: a receiver with
    /// it is let in at the same port, one without is refused, an output made later has it too.
    #[test]
    fn a_waiting_switchers_outputs_take_the_nodes_encryption() {
        use idn_open_protocol::secure::SecureConfig;
        let sw = Switcher::start(SwitcherConfig {
            name: "Late Node test".into(),
            width: 320,
            height: 180,
            fps: (30, 1),
            mdns: Some(false),
            gpu: false,
            preview_output: true,
            multiview_output: true,
            secure: Some(SecureConfig::refusing()),
            ..Default::default()
        })
        .unwrap();
        sw.add_mix("Late mix", 320, 180).unwrap();
        let before = sw.outputs();
        assert_eq!(before.len(), 5);
        // Nothing to encrypt with yet: they go on waiting.
        assert!(sw.secure_outputs_with(SecureConfig::refusing()).is_err());
        assert!(sw.waits_for_node());
        let site = || {
            let mut s = SecureConfig::new("St Mark's AV").unwrap();
            s.require = true;
            s
        };
        sw.secure_outputs_with(site()).unwrap();
        assert!(!sw.waits_for_node());
        assert_eq!(sw.state()["waiting_for_node"], false);
        assert_eq!(sw.outputs(), before);
        sw.add_mix("Later mix", 320, 180).unwrap();
        let after = sw.outputs();
        assert_eq!(after.len(), 6);
        for (_, name, port) in &after {
            let i = Input::open(InputConfig {
                secure: Some(site()),
                ..InputConfig::new(&format!("127.0.0.1:{port}"))
            })
            .unwrap();
            idn_common::testing::wait_for(name, Duration::from_secs(20), || {
                let _ = i.recv(Duration::from_millis(50));
                i.stats().encrypted
            });
        }
        let port = sw.program_output().port();
        let plain = Input::open(InputConfig::new(&format!("127.0.0.1:{port}"))).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while Instant::now() < until {
            let e = plain.recv(Duration::from_millis(100));
            assert!(!matches!(
                e,
                Some(InputEvent::Video(_) | InputEvent::Audio(_))
            ));
        }
    }
}
