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
        // With the IDN Node's encryption, its Discovery Server unless one is set here, as
        // the protocol's inputs and outputs take it (idn-node.md §N.1): the desks and IDN
        // Data feeds of an enrolled site are listed there, not on mDNS.
        if cfg.discovery_server.is_none() {
            cfg.discovery_server = cfg
                .secure
                .as_ref()
                .and_then(|s| s.site.as_ref())
                .and_then(|e| e.node_machine())
                .and_then(|m| m.discovery_server);
        }
        let publisher = Publisher::new(PublisherConfig {
            mdns: cfg.mdns,
            secure: cfg.secure.clone(),
            discovery_server: cfg.discovery_server.clone(),
            ..Default::default()
        })?;
        let outputs = open_outputs(&cfg, &publisher)?;
        let shared = new_shared(cfg, rate, &publisher, outputs);
        // The routable receiver: routes come from the Node, sound into lanes while chosen.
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
        } = spawn_threads(&shared)?;
        started.0 = None;
        Ok(Switcher {
            shared,
            _publisher: publisher,
            clock: Some(clock),
            triggers: Some(triggers),
            desks,
            filters: Some(filters),
            titles: Some(titles),
            data: Some(data),
        })
    }
}

/// The program's outputs on the network, opened at the start.
struct Outputs {
    program_out: Arc<Output>,
    program_hdr: Option<hdr_sender::HdrSender>,
    preview_out: Option<Output>,
    multiview_out: Option<Arc<Output>>,
    monitor_net: Output,
}

/// The program's output (with its HDR sender), the preview's and the multiview's when
/// asked for, and the monitor's sound, on `publisher`.
fn open_outputs(cfg: &SwitcherConfig, publisher: &Publisher) -> io::Result<Outputs> {
    let mut program_cfg = fed_output_config(&cfg.name, &cfg.out_codec);
    program_cfg.listed = cfg.publish_program;
    let hdr = cfg.hdr != idn_open_protocol::color::Transfer::Sdr;
    if hdr {
        // Its colour said with every picture (§E.7), BT.2100.
        program_cfg.color_info = Some(idn_open_protocol::color::to_hdr::hdr_color_info(cfg.hdr));
    }
    let program_out = Arc::new(Output::new(publisher, program_cfg)?);
    program_out.set_frame_rate(cfg.fps);
    let program_hdr = hdr.then(|| hdr_sender::HdrSender::new(program_out.clone(), cfg.hdr));
    let preview_out = if cfg.preview_output {
        let o = Output::new(publisher, output_config(&format!("{} (Preview)", cfg.name)))?;
        o.set_frame_rate(cfg.fps);
        Some(o)
    } else {
        None
    };
    let multiview_out = if cfg.multiview_output {
        let o = Output::new(
            publisher,
            OutputConfig::new(&format!("{} (Multiview)", cfg.name)),
        )?;
        o.set_frame_rate(multiview_rate(cfg.fps));
        Some(Arc::new(o))
    } else {
        None
    };
    // The monitor's sound on the network (§S.25), for a desk's headphones.
    let monitor_net = Output::new(publisher, output_config(&format!("{} (Monitor)", cfg.name)))?;
    Ok(Outputs {
        program_out,
        program_hdr,
        preview_out,
        multiview_out,
        monitor_net,
    })
}

/// The switcher's shared state as it starts: its settings `cfg` (at `rate`), its
/// `outputs` on `publisher`, nothing on program.
fn new_shared(
    cfg: SwitcherConfig,
    rate: u32,
    publisher: &Publisher,
    outputs: Outputs,
) -> Arc<Shared> {
    let Outputs {
        program_out,
        program_hdr,
        preview_out,
        multiview_out,
        monitor_net,
    } = outputs;
    Arc::new(Shared {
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
            take_feed: false,
            triggers: Vec::new(),
            stingers: vec![None; STINGERS],
            cut_done: false,
            mixes: BTreeMap::new(),
            monitor: Monitor::default(),
            chroma: crate::chroma::ChromaPrefs::default(),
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
            publisher: publisher.clone(),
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
            gpu_filters: Arc::default(),
            views_on_gpu: AtomicBool::new(false),
            mixes_on_gpu: AtomicBool::new(false),
            hdr_path: std::sync::atomic::AtomicU8::new(0),
            compositor: Mutex::new("CPU".into()),
            chroma: Mutex::new(ChromaRun::default()),
        },
        sound: SoundParts {
            mixer: Mixer::new(rate, 2, "switcher"),
            heard: Mutex::new(Vec::new()),
            tracks: Mutex::new(Vec::new()),
            preview_mixer: Mixer::new(rate, 2, "switcher preview"),
            #[cfg(feature = "card")]
            card: Mutex::new(None),
        },
        routing: RoutingParts {
            routed: Arc::default(),
            routed_on: Arc::new(AtomicBool::new(false)),
            routed_delay: Arc::default(),
            router: Mutex::new(None),
            receiver: Mutex::new(None),
            routed_mixer: Mixer::new(rate, FEED_CHANNELS as u16, "switcher routed"),
            feeds: Mutex::new(BTreeMap::new()),
            desks: Mutex::new(BTreeMap::new()),
            node: Mutex::new(None),
        },
        sources: SourceLists {
            text_sources: Mutex::new(Vec::new()),
            other_sources: Mutex::new(Vec::new()),
            listed: Mutex::new(None),
        },
        monitor: MonitorParts {
            monitor_mixer: Mixer::new(rate, 2, "switcher monitor"),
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
            frame_us: AtomicU64::new(0),
            late: AtomicU64::new(0),
            parts: Default::default(),
            gpu_parts: Default::default(),
            scene_parts: Default::default(),
            worst: Mutex::new(Worst::default()),
        },
        cfg,
    })
}

/// The switcher's threads, started after its state is made.
struct Threads {
    clock: std::thread::JoinHandle<()>,
    triggers: std::thread::JoinHandle<()>,
    desks: Option<std::thread::JoinHandle<()>>,
    filters: std::thread::JoinHandle<()>,
    titles: std::thread::JoinHandle<()>,
    data: std::thread::JoinHandle<()>,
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
    let triggers = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("idn-switcher-triggers".into())
            .spawn(move || triggers_watch(&shared))?
    };
    // Desks and IDN Data feeds are found with or without a Node (without one they
    // were never listed, and a Node that couldn't be reached went unnoticed); only the
    // desks' sound feeds need it.
    let desks = {
        let shared = shared.clone();
        Some(
            std::thread::Builder::new()
                .name("idn-switcher-desks".into())
                .spawn(move || watch_desks(&shared))?,
        )
    };
    let filters = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("idn-switcher-filters".into())
            .spawn(move || filters_tick(&shared))?
    };
    let titles = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("idn-switcher-titles".into())
            .spawn(move || titles_tick(&shared))?
    };
    let data = {
        let shared = shared.clone();
        std::thread::Builder::new()
            .name("idn-switcher-data".into())
            .spawn(move || data_tick(&shared))?
    };
    Ok(Threads {
        clock,
        triggers,
        desks,
        filters,
        titles,
        data,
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
    /// start. What the start made without it stays so until the next start: the outputs'
    /// and inputs' site encryption, the site's tokens on the network port, the machine's
    /// sound rate. False when it has a Node already (nothing done).
    pub fn attach_node(&self, node: Arc<idn_open_protocol::node::Node>) -> bool {
        {
            let mut n = self.shared.routing.node.lock_ok();
            if n.is_some() {
                return false;
            }
            *n = Some(node.clone());
        }
        if let Err(e) = start_routing(&self.shared, &node) {
            idn_open_protocol::log::log(&format!("switcher: no routable receiver: {e}"));
        }
        idn_open_protocol::log::log(
            "switcher: the IDN Node is here now: the site clock and the desks' sound feeds through it (the site's encryption from the next start)",
        );
        true
    }
}

/// The switcher as the Node's routable receiver, named like the program (§S.26): routes
/// come from the Node, their sound into a lane per sender while the program or a mix takes
/// it. `Err` when its router can't start; a receiver the Node refuses is said in the log.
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
    let (lanes, on, mixer, delay) = (
        shared.routing.routed.clone(),
        shared.routing.routed_on.clone(),
        shared.routing.routed_mixer.clone(),
        shared.routing.routed_delay.clone(),
    );
    // In line with the site's other receivers of its sources (§A.14).
    rx.attach_mixer(&mixer);
    // Each route's lane lock to the Node, for its status and the Site Manager's.
    {
        let lanes = lanes.clone();
        rx.lanes_from(move |tx| lanes.lock_ok().get(tx).map(Lane::stats));
    }
    let r = Router::start(
        node.clone(),
        rx,
        RouterConfig::default(),
        move |ev| match ev {
            RouterEvent::Block(b) => {
                let mut l = lanes.lock_ok();
                if !on.load(Ordering::Relaxed) {
                    l.clear();
                    return;
                }
                // Its own, unless the site sets the receiver's (§A.12). Adapting to the
                // path (R.30), from its start (at most the switcher's own), in line with
                // its other sources; a stream delay is held on top of that (the site's
                // latency, too, plus the delay). (Held at the switcher's buffer plus the
                // delay, 80 ms of delay added 51–60: the lane had adapted to more than
                // the buffer.)
                let d = delay.load(Ordering::Relaxed);
                let lane = l.entry(b.tx.to_owned()).or_insert_with(|| {
                    mixer.lane(&LaneConfig {
                        latency_ms: b
                            .latency_ms
                            .unwrap_or(b.path.start_ms().min(SOUND_BUFFER_MS)),
                        max_correction_ppm: 1000.0,
                        adaptive: true,
                        extra_ms: d,
                        ..Default::default()
                    })
                });
                lane.follow_site(b.latency_ms.map(|m| m + d));
                // Paced by the site clock, as a desk may be, while the frame clock is too
                // (`set_site_paced`): passed through after two steady seconds (§C.4).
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
            RouterEvent::Gone(tx) => {
                lanes.lock_ok().remove(tx);
            }
            // Identify (not announced: this router leaves `identify` off) and later events.
            _ => {}
        },
    )?;
    *shared.routing.router.lock_ok() = Some(r);
    Ok(())
}
