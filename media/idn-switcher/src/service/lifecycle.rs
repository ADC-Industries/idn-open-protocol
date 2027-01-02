//! The service's start and run: its folder, problems watched, audit, and close.

use super::*;

/// What the service's streams and media are made with ([`Service::start`]'s steps).
struct Makings {
    /// The machine's Node, once there.
    node: NodeCell,
    /// Told to do without the Node ([`ServiceConfig::no_node`]).
    no_node: bool,
    /// How long a new input's files are waited for ([`ServiceConfig::open_wait`]).
    open_wait: Duration,
    /// The folders local files may be in (§S.17a).
    roots: Vec<std::path::PathBuf>,
    /// The switcher's own files' folder ([`files_dir_in`]).
    own_files: std::path::PathBuf,
    /// The folder recordings go in, and the file that keeps where its disk is mounted.
    recordings: Option<std::path::PathBuf>,
    disks_file: std::path::PathBuf,
    #[cfg(feature = "ffmpeg")]
    ff: Arc<idn_ffmpeg::Ffmpeg>,
    /// The media's outputs (made before the engine starts: the one part that can fail).
    #[cfg(feature = "ffmpeg")]
    publisher: idn_open_protocol::api::Publisher,
    #[cfg(feature = "ffmpeg")]
    clips: Arc<crate::clips::Clips>,
}

impl Service {
    /// Starts the switcher and what runs it: its saved setup restored, its show, its
    /// streams' watch. Several may run in one process, each with a folder of its own. What
    /// can fail is done before the engine starts, so a start that fails leaves no engine,
    /// thread or output running.
    pub fn start(sc: ServiceConfig) -> Result<Arc<Service>, String> {
        let ServiceConfig {
            switcher: mut cfg,
            dir,
            inputs,
            node,
            no_node,
            rate: own_rate,
            machine_rate,
            recordings,
            clips_in_process,
            bad_clip,
            clip_node_away,
            pictures,
            open_wait,
            mixing,
        } = sc;
        #[cfg(not(feature = "ffmpeg"))]
        let _ = (clips_in_process, bad_clip, clip_node_away, pictures);
        // (One given in the engine's own settings alone reached the engine, not the media,
        // the streams nor the site's tokens.)
        let node = node.or_else(|| cfg.node.clone());
        let dir = dir.unwrap_or_else(|| idn_common::paths::program_dir("switcher"));
        let recordings = recordings.map(|p| set_recordings(&p, &dir)).transpose()?;
        let recordings = recordings_dir(recordings);
        let roots = prepare(
            &mut cfg,
            &dir,
            recordings.as_deref(),
            node.as_ref(),
            own_rate.or(machine_rate),
        );
        #[cfg(feature = "ffmpeg")]
        let ff = Arc::new(idn_ffmpeg::Ffmpeg::probe());
        #[cfg(feature = "ffmpeg")]
        set_codecs(&mut cfg, &ff);
        let cell = NodeCell::default();
        if let Some(n) = &node {
            let _ = cell.set(n.clone());
        }
        let show_version: Arc<std::sync::atomic::AtomicU64> = Arc::default();
        let store = Arc::new(store::Store::new(dir.clone(), show_version.clone()));
        // (Before the engine starts: its first look at the GPU goes by it.)
        if let Some(v) = store.value(MIXING_FILE) {
            cfg.mixing = saved::mixing_saved(&v, cfg.mixing);
        }
        cfg.mixing.setting = mixing.unwrap_or(cfg.mixing.setting);
        // (Before all that ends with a signal: its hook is the first.)
        let back = after_crash::Back::new(store.clone());
        let mk = Makings {
            node: cell.clone(),
            no_node,
            open_wait: open_wait.unwrap_or(OPEN_WAIT),
            roots,
            own_files: files_dir_in(&dir),
            recordings: recordings.clone(),
            disks_file: dir.join(idn_library::recording::DISKS_FILE),
            #[cfg(feature = "ffmpeg")]
            publisher: media_publisher(cfg.secure.clone())?,
            #[cfg(feature = "ffmpeg")]
            clips: Arc::new(
                crate::clips::Clips::new(clips_in_process, no_node, bad_clip, pictures)
                    .node_away(clip_node_away)
                    .kept_in(dir.join(BAD_FILES_FILE)),
            ),
            #[cfg(feature = "ffmpeg")]
            ff,
        };
        let sw = Arc::new(Switcher::start(cfg.clone()).map_err(|e| e.to_string())?);
        #[cfg(feature = "ffmpeg")]
        {
            let sw = Arc::downgrade(&sw);
            let ended = sw.clone();
            mk.clips.when_ended(move |address| {
                if let Some(sw) = ended.upgrade() {
                    sw.source_ended(address);
                }
            });
            mk.clips.when_unencrypted(move |address, on| {
                if let Some(sw) = sw.upgrade() {
                    sw.source_unencrypted(address, on);
                }
            });
        }
        for s in &inputs {
            if let Err(e) = sw.add_input(s, Source::Network(s.clone())) {
                idn_open_protocol::log::log(&format!("switcher: input {s:?}: {e}"));
            }
        }
        // Typed failure events (§S.37): to the Site Manager's log through the Node.
        let events = idn_web::problems::Events::new();
        if let Some(n) = &node {
            events.log.to_node(n.clone());
            tell_folders(n, &dir, recordings.as_deref());
        }
        let streams = Arc::new(Streams::make(&sw, &mk, events.clone()));
        let media = Media::make(&sw, &cfg, mk);
        let displays = start_displays(&sw);
        let (retry_now, retry_asked) = std::sync::mpsc::channel();
        let api = Arc::new(Service {
            show: Mutex::new(crate::show::Runner::new(load_show(&store))),
            show_errors: Arc::default(),
            show_version,
            cpu_seen: Mutex::new(None),
            gpu_seen: Mutex::default(),
            undo: Mutex::default(),
            setup_gen: std::sync::atomic::AtomicU64::new(0),
            displays,
            sw: sw.clone(),
            pending_shots: Mutex::new(Vec::new()),
            unrestored: Mutex::new(Vec::new()),
            restoring: Mutex::new(()),
            retry_now: Mutex::new(Some(retry_now)),
            changes: Default::default(),
            store,
            kept_settings: OnceLock::new(),
            starting: Mutex::new(()),
            local_cue_web: cfg.local_cue_web,
            unplaced_items: Mutex::new(std::collections::BTreeMap::new()),
            unplaced_globals: Mutex::new(std::collections::BTreeMap::new()),
            unapplied: Mutex::default(),
            applying: Mutex::new(()),
            loaded_settings: Mutex::default(),
            half_loaded: Mutex::default(),
            unmade_mixes: Mutex::default(),
            shot_troubles: Default::default(),
            monitor_card: Mutex::default(),
            monitor_opening: Mutex::new(()),
            kept_program: Default::default(),
            back,
            streams,
            media,
            outside: Default::default(),
            seq: Mutex::default(),
            audit: idn_web::audit::Audit::for_engine(Some(&dir)),
            tokens: {
                let node = cell.clone();
                idn_web::TokenCheck::builder("switcher")
                    .membership(move || node.get().map(|n| n.enrollment().clone()))
                    .build()
            },
            node: cell,
            events,
            threads: Default::default(),
            watcher: Mutex::default(),
            stop_wait: cfg.stop_wait,
            left_unfinished: Default::default(),
            closing: Default::default(),
            own_program: Default::default(),
            _alive: sw.alive(),
        });
        // (Its threads hold the service only while they look: when one can't be started, the
        // others end with it.)
        api.start_problem_watch().map_err(no_thread)?;
        #[cfg(feature = "ffmpeg")]
        api.set_picture_loaders();
        api.restore_saved(cfg.restart_within, cfg.crash_within);
        api.start_show_follow().map_err(no_thread)?;
        api.keep_saved().map_err(no_thread)?;
        api.keep_monitor_card().map_err(no_thread)?;
        api.keep_files_held().map_err(no_thread)?;
        api.keep_retrying(retry_asked).map_err(no_thread)?;
        api.keep_unread_tried(cfg.state_retry).map_err(no_thread)?;
        #[cfg(feature = "ffmpeg")]
        api.start_stream_watch().map_err(no_thread)?;
        api.keep_starting_again(cfg.crash_within)
            .map_err(no_thread)?;
        api.back.began();
        Ok(api)
    }

    /// The failure watch (§S.37), each second, while the service is there.
    fn start_problem_watch(self: &Arc<Self>) -> std::io::Result<()> {
        let what = "the switcher's failure watch";
        self.keep_thread(
            "idn-switcher-problems",
            "problems",
            what,
            |service, rounds| {
                while let Some(api) = service.upgrade() {
                    api.watch_problems();
                    rounds.done();
                    drop(api);
                    std::thread::sleep(Duration::from_secs(1));
                }
            },
        )
    }

    /// Slideshows read their pictures with FFmpeg's decoders, in a program of their own
    /// ([`crate::clips::Clips::picture`]), their names as a file input's (in the media
    /// folder, or the site's library); titles' pictures likewise, and again when their file
    /// changes.
    #[cfg(feature = "ffmpeg")]
    fn set_picture_loaders(self: &Arc<Self>) {
        use idn_ffmpeg::player::{PictureForm, ReadPicture};
        let api = Arc::downgrade(self);
        let clips = self.media.files.clips.clone();
        // (Each read checked: inside the allowed folders, §S.17a.)
        // (The service isn't held while the library is waited for.)
        let read = move |path: &str, form: PictureForm| -> Result<ReadPicture, String> {
            let files = api.upgrade().map(|a| a.media.files.clone());
            let files = files.ok_or("the switcher service has stopped")?;
            let gone = || api.strong_count() == 0;
            let file = files.resolve_until(path, &gone)?;
            clips.picture(&file, form, false, &gone)
        };
        let r = read.clone();
        self.sw.set_picture_loader(Arc::new(move |path: &str| {
            r(path, PictureForm::Planes).map(frame_of)
        }));
        // Titles' pictures as RGBA, drawn as they are (no trip through 4:2:2).
        self.sw
            .set_title_picture_loader(Arc::new(move |path: &str| {
                read(path, PictureForm::Rgba).map(title_picture_of)
            }));
        let api = Arc::downgrade(self);
        self.sw
            .set_title_picture_stamp(Arc::new(move |path: &str| api.upgrade()?.media.stamp(path)));
    }

    /// The titles, slideshows and scenes kept from the last run, once the inputs named on
    /// the command line exist (titles and slideshows first: scenes show them), and the
    /// program's settings; what was on air only after a restart of the switcher's own
    /// `restart_within` ago at most, or a crash `crash_within` ago at most. A saved input that isn't here yet holds its place, so
    /// all that names it is put back as it was; none is waited for on the network.
    fn restore_saved(&self, restart_within: Duration, crash_within: Duration) {
        // (What can't be is said in the log, and what waits is a problem in the state.)
        let missing = &mut setups::Missing::default();
        let list = |file: &str| self.store.list(file).unwrap_or_default();
        let half_loaded = self.find_half_loaded();
        self.restore_timers(list(TIMERS_FILE), missing);
        self.restore_monitor();
        self.restore_chroma();
        self.restore_clock();
        self.restore_delay_memory();
        // (Before any input looks for its source.)
        self.restore_network();
        self.restore_recordings();
        self.streams.learn_library();
        // (The first look at the own folder: what it holds now tells when its disk goes.)
        let _ = self.streams.own_there();
        let inputs = self.restore_sources();
        self.restore_globals(list(GLOBALS_FILE), missing);
        let scenes = self.store.list(SCENES_FILE);
        let scenes_read = scenes.is_some();
        self.restore_scenes(scenes.unwrap_or_default(), missing);
        // (Only when both files were read: with one set aside as damaged, its inputs
        // aren't gone. Nor of two setups mixed.)
        if inputs && scenes_read && !half_loaded {
            self.forget_gone_inputs();
        }
        self.restore_mixes(list(MIXES_FILE), missing);
        self.restore_program();
        // Black, unless the switcher restarted itself a moment ago, or crashed.
        self.sw.empty_buses();
        self.restore_on_air(restart_within, crash_within);
        if let Some(saved) = self.store.value(MULTIVIEW_FILE) {
            self.restore_multiview(&saved, true, missing);
        }
        // Screens last, once the mixes they may show exist.
        self.restore_screens();
        // (Started once the service is there.)
        self.restore_running(crash_within);
        self.tell_clock();
        // (What isn't brought back by itself.)
        self.tell_was_running();
    }

    /// Cues that follow on by themselves (§S.27), looked at every 100 ms.
    fn start_show_follow(self: &Arc<Self>) -> std::io::Result<()> {
        let what = "the switcher's following of cues";
        self.keep_thread("idn-switcher-show", "show", what, |service, rounds| {
            while let Some(api) = service.upgrade() {
                // (Looked at and fired with the show held: a Go or a standby pressed
                // meanwhile is before it or after it, never between.)
                let _ = api.fire_chosen(|r| Ok(r.follow_due().then_some(r.next).flatten()));
                rounds.done();
                drop(api);
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    }

    /// What is kept saved as it changes: the mixes, the program's settings, what is on air, the
    /// shots waiting for their camera, and each input's own settings.
    fn keep_saved(self: &Arc<Self>) -> std::io::Result<()> {
        self.keep_mixes_saved()?;
        self.keep_program_saved()?;
        self.keep_on_air_saved()?;
        self.keep_pending_shots()?;
        // Inputs' filters (§S.17) and cameras' control (§S.21).
        let filters = self.keep_by_input(FILTERS_FILE, "filters", Value::clone, |sw, id, v| {
            crate::filter::items_from_json(v).and_then(|f| sw.set_filters(id, f))
        })?;
        let cameras = self.keep_by_input(
            CAMERAS_FILE,
            "camera",
            |v| v["control"].clone(),
            |sw, id, v| {
                let control = match v {
                    Value::Null => None,
                    v => Some(crate::ptz::Control::from_json(v)?),
                };
                sw.set_camera(id, control)
            },
        )?;
        // Inputs kept receiving while not in use (§S.3).
        let active = self.keep_by_input(
            KEEP_ACTIVE_FILE,
            "keep_active",
            Value::clone,
            |sw, id, v| sw.keep_active(id, v.as_bool().unwrap_or(false)),
        )?;
        // Scenes' desk snapshots recalled as they go live.
        let snapshots = self.keep_by_input(
            SCENE_SNAPSHOTS_FILE,
            "on_air_snapshot",
            Value::clone,
            |sw, id, v| {
                sw.scene_snapshot(
                    id,
                    v["desk"]
                        .as_str()
                        .zip(v["snapshot"].as_str())
                        .map(|(d, s)| (d.to_owned(), s.to_owned())),
                )
            },
        )?;
        // Inputs' delays (§S.28).
        let delays = self.keep_by_input(
            AUDIO_OFFSETS_FILE,
            "delay",
            super::setups::saved_delay,
            |sw, id, v| {
                let (picture, sound) = super::setups::delays_from(v);
                sw.input_delays(id, picture, sound)
            },
        )?;
        // Inputs' settings for interlaced pictures.
        let fields = self.keep_by_input(
            INPUT_FIELDS_FILE,
            "fields",
            super::setups::saved_fields,
            |sw, id, v| sw.input_fields(id, super::setups::fields_from(v)),
        )?;
        let _ = self
            .kept_settings
            .set(vec![filters, cameras, active, snapshots, delays, fields]);
        Ok(())
    }

    /// A stinger whose clip is a file input plays it from its start (§S.14); and the
    /// streams' and recordings' health (§S.30), every 2 s.
    #[cfg(feature = "ffmpeg")]
    fn start_stream_watch(self: &Arc<Self>) -> std::io::Result<()> {
        {
            let api_w = Arc::downgrade(self);
            self.sw.on_stinger(move |input| {
                if let Some(api) = api_w.upgrade()
                    && let Some((_, p)) = api.media.players.lock_ok().get(&input)
                {
                    p.seek(Duration::ZERO);
                    p.resume();
                }
            });
        }
        let what = "the switcher's watch of its streams and recordings";
        self.keep_thread("idn-switcher-watch", "streams", what, |service, rounds| {
            while let Some(api) = service.upgrade() {
                api.streams.reattach_mixes(&api.sw);
                api.streams.watch();
                rounds.done();
                drop(api);
                std::thread::sleep(Duration::from_secs(2));
            }
        })
    }
}

/// Why a start failed when one of its threads couldn't be started.
fn no_thread(e: std::io::Error) -> String {
    format!("the switcher's threads: {e}")
}

/// The engine's configuration completed from the service's: the Node's encryption, the
/// folders titles' data and local files may be in, the sound rate (its own `rate`, else
/// the machine's, else asked of the Node, else the default). Gives the folders local
/// files may be in (§S.17a).
fn prepare(
    cfg: &mut SwitcherConfig,
    dir: &std::path::Path,
    recordings: Option<&std::path::Path>,
    node: Option<&Arc<idn_open_protocol::node::Node>>,
    rate: Option<u32>,
) -> Vec<std::path::PathBuf> {
    let _ = std::fs::create_dir_all(dir);
    if let Some(n) = node {
        cfg.secure = Some(n.secure_config());
        cfg.node = Some(n.clone());
    }
    // Titles' own data files (§S.20): in its files folder or the machine's media folder
    // only, as IDN Data's feeds.
    let files = super::files_dir_in(dir);
    let _ = std::fs::create_dir_all(&files);
    cfg.data_access.dirs.push(files);
    if let Some(m) = node.and_then(|n| n.media_dir().ok()) {
        cfg.data_access.dirs.push(m);
    }
    // Local files and folders (inputs, lists, slideshows, pictures, recordings): those
    // folders and the recordings folder (`recordings`, §S.17a).
    let roots = {
        let mut r = cfg.data_access.dirs.clone();
        r.extend(recordings.map(std::path::Path::to_path_buf));
        r
    };
    cfg.rate = rate
        .or(node.map(|n| idn_open_protocol::node::rate::ask(n)))
        .unwrap_or(idn_open_protocol::node::rate::DEFAULT);
    // The stream sound's suppression delay at this rate, measured now.
    let _ = idn_dsp::denoise::latency(cfg.rate);
    roots
}

/// The engine's codecs: NDI|HX and compressed IDN sources decode to pictures (SpeedHQ is
/// still asked for); one format forced on this machine (§N.13) sent by the program and
/// mixes.
#[cfg(feature = "ffmpeg")]
fn set_codecs(cfg: &mut SwitcherConfig, ff: &Arc<idn_ffmpeg::Ffmpeg>) {
    // Nothing takes an input's pictures faster than the program's rate (program,
    // monitors and ISOs all run at it): a 4K60 input on a 30 program hands over 30.
    cfg.codec = Some(idn_open_protocol::codec::CodecInput::new(
        Arc::new(ff.with_picture_rate(cfg.fps)),
        idn_open_protocol::codec::CodecUse::Allow,
    ));
    // The program and mixes send the forced format to every IDN receiver that decodes it
    // (encoded from the GPU's pictures); otherwise SpeedHQ, as always.
    cfg.out_codec = idn_ffmpeg::output_codec(ff, None, None).filter(|c| c.fixed);
}

/// The media's outputs: unlisted, in a group of their own. The switcher takes these
/// outputs by address, and nobody else should see them in their source lists (with the
/// Node's identity they were registered with the site's server); on a site-mode Node,
/// with the machine's site identity. While the switcher waits for its Node (`secure`
/// refuses) they are on this machine's own address only, unencrypted: the switcher plays
/// its files, and nothing on the network can take them.
#[cfg(feature = "ffmpeg")]
fn media_publisher(
    secure: Option<idn_open_protocol::secure::SecureConfig>,
) -> Result<idn_open_protocol::api::Publisher, String> {
    idn_open_protocol::api::Publisher::new(idn_open_protocol::api::PublisherConfig {
        unlisted: true,
        local_only: secure.as_ref().is_some_and(|s| s.is_refusing()),
        secure: secure.filter(|s| !s.is_refusing()),
        groups: vec!["idn-switcher-media".into()],
        monitoring: false,
        ..Default::default()
    })
    .map_err(|e| format!("the media's outputs: {e}"))
}

/// The outputs shown full screen on this machine's displays (idn-display §D.3), found by
/// name among the switcher's.
fn start_displays(sw: &Arc<Switcher>) -> crate::displays::Displays {
    let sw = sw.clone();
    crate::displays::Displays::start(
        crate::displays::display_exe(),
        Box::new(move |name: &str| {
            sw.outputs()
                .into_iter()
                .find(|o| o.1 == name)
                .map(|o| format!("127.0.0.1:{}", o.2))
        }),
    )
}

/// The show saved last (§S.27). Damaged: set aside and said; not readable: said, and not
/// saved over ([`store::Store::read`]); an action this build can't read: left out and said,
/// the file copied aside, not the whole show lost. Without that copy the file is left alone
/// in this run. (The log named a copy that wasn't there, and the next change to the show
/// went over the only whole one.)
fn load_show(store: &store::Store) -> crate::show::Show {
    show_from(store, store.value(SHOW_FILE))
}

/// The show of what [`SHOW_FILE`] holds, `saved` ([`load_show`]).
pub(super) fn show_from(store: &store::Store, saved: Option<Value>) -> crate::show::Show {
    let show_path = store.path(SHOW_FILE);
    match saved {
        Some(v) => {
            let (show, notes) = crate::show::Show::from_saved(&v);
            if !notes.is_empty() {
                let kept = match keep_copy(&show_path) {
                    Ok(copy) => format!("kept as {}", copy.display()),
                    Err(e) => {
                        let why = format!(
                            "what this build can't read of it was left out, and no copy of the file could be made: {e}"
                        );
                        store.leave_alone(SHOW_FILE, why);
                        format!("not copied, {e}: it isn't written until the next start")
                    }
                };
                idn_open_protocol::log::log(&format!(
                    "switcher: the show: loaded with {} cue(s); what this build can't read was left out of it (the file as it was {kept}): {}",
                    show.cues.len(),
                    notes.join("; ")
                ));
            }
            show
        }
        None => Default::default(),
    }
}

/// A copy of the file at `path` set aside beside it, over no other (the second show left short
/// went over the copy of the first): where it is. One just like the newest there is that one, so
/// that starts with one file don't push the others' copies out.
pub(super) fn keep_copy(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let now = std::fs::read(path)?;
    match idn_common::fsutil::set_aside_copies(path).pop() {
        Some(last) if std::fs::read(&last).is_ok_and(|b| b == now) => Ok(last),
        _ => idn_common::fsutil::copy_aside(path),
    }
}

impl Streams {
    /// The program's streams and recordings, none yet: its gateway, fed the program's
    /// pictures and sound for as long as the service runs.
    fn make(sw: &Switcher, mk: &Makings, events: Arc<idn_web::problems::Events>) -> Streams {
        #[cfg(feature = "ffmpeg")]
        let starts: Arc<idn_ffmpeg::gateway::StartClock> = Arc::default();
        #[cfg(feature = "ffmpeg")]
        let gateway = Arc::new(idn_ffmpeg::gateway::Gateway::with_start_clock(
            mk.ff.clone(),
            starts.clone(),
        ));
        // The program's sound rate, known before its first sound.
        #[cfg(feature = "ffmpeg")]
        gateway.set_rate(sw.rate());
        #[cfg(feature = "ffmpeg")]
        let program_tap = gateway.attach(sw.program_output());
        #[cfg(not(feature = "ffmpeg"))]
        let _ = sw;
        Streams {
            events,
            seen: Mutex::default(),
            #[cfg(feature = "ffmpeg")]
            gateway,
            #[cfg(feature = "ffmpeg")]
            _program_tap: program_tap,
            #[cfg(feature = "ffmpeg")]
            ff: mk.ff.clone(),
            #[cfg(feature = "ffmpeg")]
            starts,
            #[cfg(feature = "ffmpeg")]
            isos: Mutex::new(std::collections::BTreeMap::new()),
            #[cfg(feature = "ffmpeg")]
            stopped: Mutex::default(),
            #[cfg(feature = "ffmpeg")]
            give_way: Mutex::default(),
            version: Mutex::new(0),
            pairs: Mutex::default(),
            records: Mutex::default(),
            live_since: Mutex::default(),
            names: Mutex::default(),
            urls: Mutex::default(),
            saved: Mutex::default(),
            watch: Mutex::default(),
            history: Mutex::default(),
            node: mk.node.clone(),
            roots: mk.roots.clone(),
            own_files: mk.own_files.clone(),
            recordings: mk.recordings.clone(),
            places: Mutex::new(recordings::Places::kept_in(mk.disks_file.clone())),
            settings: Mutex::default(),
            recorded: Mutex::default(),
            look: Default::default(),
            marks: Default::default(),
        }
    }
}

impl Media {
    /// Files, lists and stream inputs, none yet: they play into the media's outputs
    /// ([`media_publisher`]), on the compositor's GPU where they can.
    fn make(sw: &Switcher, cfg: &SwitcherConfig, mk: Makings) -> Media {
        #[cfg(not(all(feature = "ffmpeg", feature = "gpu")))]
        let _ = sw;
        #[cfg(not(feature = "ffmpeg"))]
        let _ = cfg;
        Media {
            #[cfg(all(feature = "ffmpeg", feature = "gpu"))]
            gpu: sw
                .gpu()
                .filter(|_| idn_common::switches::on("IDN_SWITCHER_GPU_INPUTS")),
            #[cfg(feature = "ffmpeg")]
            ff: mk.ff,
            #[cfg(feature = "ffmpeg")]
            fps: cfg.fps,
            #[cfg(feature = "ffmpeg")]
            ten_bit: cfg.hdr != idn_open_protocol::color::Transfer::Sdr,
            #[cfg(feature = "ffmpeg")]
            publishers: Mutex::new(vec![Arc::new(mk.publisher)]),
            #[cfg(feature = "ffmpeg")]
            players: Mutex::default(),
            files: Arc::new(MediaFiles {
                node: mk.node,
                late: std::sync::atomic::AtomicBool::new(false),
                roots: mk.roots,
                own: mk.own_files,
                library: Default::default(),
                fetching: Arc::default(),
                trying: Arc::default(),
                asking: Arc::default(),
                opening: Arc::default(),
                titles_read: Default::default(),
                held: Default::default(),
                #[cfg(feature = "ffmpeg")]
                clips: mk.clips,
            }),
            #[cfg(feature = "ffmpeg")]
            lists: Mutex::default(),
            no_node: mk.no_node,
            open_wait: mk.open_wait,
            streams_in: Mutex::default(),
            #[cfg(feature = "ffmpeg")]
            looping: Mutex::default(),
        }
    }
}

impl Service {
    /// Its folder.
    pub fn dir(&self) -> std::path::PathBuf {
        self.store.dir().to_path_buf()
    }

    /// The switcher's typed events (§S.37): for a host's own push channel or log.
    pub fn failure_events(&self) -> &Arc<idn_web::problems::Events> {
        &self.events
    }

    /// One round of the failure watch (§S.37): the engine's state against the last
    /// round's, the sources on the network, the load; each change an event.
    pub(super) fn watch_problems(&self) {
        let mut st = self.sw.state();
        let now = Instant::now();
        #[cfg(feature = "ffmpeg")]
        self.share_load(&st, now);
        let listed = self.sw.listed_sources();
        let media = self.media.state();
        let evs = {
            let mut w = self.watcher.lock_ok();
            let mut evs = problems::transitions(&w.before, &st);
            evs.extend(w.clocks(&st));
            w.site_list = self.sw.has_site_list();
            evs.extend(w.sources(&st, listed.as_deref(), now));
            evs.extend(w.stream_inputs(&st, &media, now));
            evs.extend(w.clips(&st, &media));
            #[cfg(feature = "ffmpeg")]
            evs.extend(w.pictures(&self.media.files.clips.picture_failures(now)));
            evs.extend(w.load(&st, self.streams.skipping(), now));
            // (What the problems below are read from; the state itself has its other parts.)
            w.before = st.clone();
            evs
        };
        for (name, level, text, f) in evs {
            self.events.emit(name, level, &text, f);
        }
        // What is wrong now, for the machine's one list at its Node.
        if self.node.get().is_some() {
            st["streams"] = self.streams.state();
            st["media"] = media;
            let problems = self.problems_of(&st);
            self.events.log.problems_now("switcher", &problems);
        }
    }

    /// Its audit: every change, who made it and from where (§S.35).
    pub fn audit(&self) -> &Arc<idn_web::audit::Audit> {
        &self.audit
    }

    /// What checks site-signed tokens for this switcher (with a Node), for a network
    /// front ([`idn_web::PasswordGate::with_tokens`]).
    pub fn token_check(&self) -> Option<Arc<idn_web::TokenCheck>> {
        self.node.get().map(|_| self.tokens.clone())
    }

    /// As [`token_check`](Self::token_check), for a front made before the Node is there: it
    /// refuses every token ([`idn_web::TokenCheck::available`] is false) until
    /// [`attach_node`](Self::attach_node).
    pub fn token_check_to_come(&self) -> Arc<idn_web::TokenCheck> {
        self.tokens.clone()
    }

    /// The engine.
    pub fn switcher(&self) -> &Arc<Switcher> {
        &self.sw
    }

    /// The machine's IDN Node, reached after the start (it wasn't running then): the
    /// engine takes it ([`Switcher::attach_node`]: the site clock, the routable receiver,
    /// the desks' feeds), and the typed events and alerts go on to the Site Manager through
    /// it. From now on inputs, files and streams use it: the site's encryption, its tokens
    /// and library, the machine's media folder; saved inputs that couldn't be made without
    /// it are tried again. What runs already is left alone, and the machine's rate comes with
    /// the next start; outputs that took no receiver without the Node take its encryption
    /// and let them in. Once: false when the engine has a Node already, and only such outputs
    /// that still wait ([`Switcher::waits_for_node`]) try again.
    pub fn attach_node(self: &Arc<Self>, node: Arc<idn_open_protocol::node::Node>) -> bool {
        if !self.sw.attach_node(node.clone()) {
            return false;
        }
        // The files opened from now on play into outputs with the site's encryption, as the
        // inputs that take them are opened with it. (Those playing keep theirs.)
        #[cfg(feature = "ffmpeg")]
        match media_publisher(self.sw.secure_now()) {
            Ok(p) => self.media.publishers.lock_ok().push(Arc::new(p)),
            Err(e) => idn_open_protocol::log::log(&format!("switcher: {e}")),
        }
        if let Ok(m) = node.media_dir() {
            self.sw.allow_data_dir(m);
        }
        self.media
            .files
            .late
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = self.node.set(node.clone());
        self.streams.learn_library();
        tell_folders(&node, self.store.dir(), self.streams.recordings.as_deref());
        self.events.log.to_node(node);
        // (The program's sound kept as the routed one: possible from now on.)
        self.place_waiting();
        // (On their own thread: a file may be fetched from the site's library first.)
        self.ask_retry();
        true
    }

    /// Every recording finishes its file and every stream closes, the inputs' own (ISO),
    /// the mixes' and those with extra tracks too, all within `within`: before the program
    /// ends. The mixes, the inputs' settings and the program's are saved as they are. Saved
    /// inputs that couldn't be made are no longer tried again (they stay in the saved
    /// inputs). Nothing comes back by itself at the next start, unless a stop that nobody
    /// asked for was said before (a signal, as the program that runs this one ended). Its push
    /// channels end, and a long poll is answered. The engine runs on, until the service is
    /// dropped: a program that goes on after that, to start another or free what this one
    /// uses, calls [`stop`](Self::stop).
    pub fn close(&self, within: Duration) {
        self.closing
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // (First: whoever stops the program may not wait for the rest.)
        self.back.end();
        *self.retry_now.lock_ok() = None;
        self.save_program();
        // (Their threads save them a moment after a change, and not once the service is
        // dropped: a change made just before was lost.)
        self.save_mixes();
        self.flush_settings();
        self.save_unsaved();
        #[cfg(feature = "ffmpeg")]
        {
            let whole = self.streams.close(within);
            self.left_unfinished
                .store(!whole, std::sync::atomic::Ordering::Relaxed);
        }
        #[cfg(not(feature = "ffmpeg"))]
        let _ = within;
    }

    /// Whether it is being closed.
    pub(super) fn is_closing(&self) -> bool {
        self.closing.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// This process is the switcher's own program: under a supervisor it ends to start again
    /// with a new format ([`Service::set_format`]).
    pub(crate) fn ends_for_a_format(&self) {
        self.own_program
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Stops the switcher and waits until it has ended: closed as by
    /// [`close`](Self::close) (`within`), let go of, and then its threads returned, its
    /// outputs off the network, its players, ports and GPU free, so another may be started
    /// in its folder at once. Whether it had ended within `within` and
    /// [`SwitcherConfig::stop_wait`], every recording's file finished; if not, it goes on
    /// ending by itself, which the log says. It ends only once the program has let go of its
    /// own `Arc`s of the service and of the [engine](Self::switcher): they are let go before
    /// this.
    ///
    /// Dropping the service instead doesn't wait: the engine ends a moment later (about
    /// 250 ms) on another thread. That is for a thread that must not be held up, and for a
    /// program that is ending anyway ([`close`](Self::close) is all it needs).
    pub fn stop(self: Arc<Self>, within: Duration) -> bool {
        let end = self.sw.end();
        let limit = within.saturating_add(self.stop_wait);
        // (On a thread of its own: a player or a look at a file that hangs holds up the end,
        // not the caller past the limit.)
        let (give, take) = std::sync::mpsc::channel::<Arc<Service>>();
        let (tell, told) = std::sync::mpsc::channel();
        let left = |s: &Service| s.left_unfinished.load(std::sync::atomic::Ordering::Relaxed);
        let mut unfinished = false;
        let started = std::thread::Builder::new()
            .name("idn-switcher-stop".into())
            .spawn(move || {
                if let Ok(service) = take.recv() {
                    service.close(within);
                    let _ = tell.send(left(&service));
                }
            });
        match started {
            Ok(_) => {
                let _ = give.send(self);
            }
            Err(_) => {
                self.close(within);
                unfinished = left(&self);
                drop(self);
            }
        }
        let ended = end.wait(limit);
        if !ended {
            idn_open_protocol::log::log(&format!(
                "switcher: stopped, but it hasn't ended after {} s: its outputs and ports may still be in use",
                limit.as_secs()
            ));
        }
        // (Said as it was closed; when it still is being, it hasn't ended either.)
        ended && !unfinished && !told.try_recv().unwrap_or(false)
    }
}
