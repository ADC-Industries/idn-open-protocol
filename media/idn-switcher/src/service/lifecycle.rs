//! The service's start and run: its folder, problems watched, audit, and close.

use super::*;

/// Said when this process's switcher service already has another folder.
const ANOTHER_FOLDER: &str = "a switcher service with another folder runs in this process";

/// What the service's streams and media are made with ([`Service::start`]'s steps).
struct Makings {
    /// The machine's Node, once there.
    node: NodeCell,
    /// The folders local files may be in (§S.17a).
    roots: Vec<std::path::PathBuf>,
    /// The folder recordings go in.
    recordings: Option<std::path::PathBuf>,
    #[cfg(feature = "ffmpeg")]
    ff: Arc<idn_ffmpeg::Ffmpeg>,
    /// The media's outputs (made before the engine starts: the one part that can fail).
    #[cfg(feature = "ffmpeg")]
    publisher: idn_open_protocol::api::Publisher,
}

impl Service {
    /// Starts the switcher and what runs it: its saved setup restored, its show, its
    /// streams' watch. One a process (its folder is the process's). What can fail is done
    /// before the engine starts, so a start that fails leaves no engine, thread or output
    /// running.
    pub fn start(sc: ServiceConfig) -> Result<Arc<Service>, String> {
        let ServiceConfig {
            switcher: mut cfg,
            dir,
            inputs,
            node,
            rate: own_rate,
            machine_rate,
            recordings,
        } = sc;
        // The folder (none given: the default) is set once the start can no longer fail
        // (a failed first start kept its folder for good, and a later one
        // with none given took it silently).
        let dir = dir.unwrap_or_else(|| idn_common::paths::program_dir("switcher"));
        if STATE_DIR.get().is_some_and(|had| *had != dir) {
            return Err(ANOTHER_FOLDER.into());
        }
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
        let mk = Makings {
            node: cell.clone(),
            roots,
            recordings: recordings.clone(),
            #[cfg(feature = "ffmpeg")]
            publisher: media_publisher(cfg.secure.clone())?,
            #[cfg(feature = "ffmpeg")]
            ff,
        };
        let sw = Arc::new(Switcher::start(cfg.clone()).map_err(|e| e.to_string())?);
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
        // (Should it fail after all, everything made so far stops as it is dropped: the
        // engine, its outputs, the streams' gateway.)
        if STATE_DIR.set(dir.clone()).is_err() && STATE_DIR.get() != Some(&dir) {
            return Err(ANOTHER_FOLDER.into());
        }
        let displays = start_displays(&sw);
        let (retry_now, retry_asked) = std::sync::mpsc::channel();
        let api = Arc::new(Service {
            show: Mutex::new(crate::show::Runner::new(load_show())),
            show_errors: Arc::default(),
            show_version: Arc::default(),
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
            saving: Mutex::new(()),
            unplaced_items: Mutex::new(std::collections::BTreeMap::new()),
            unplaced_globals: Mutex::new(std::collections::BTreeMap::new()),
            unapplied: Mutex::default(),
            applying: Mutex::new(()),
            kept_program: Default::default(),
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
            watcher: Mutex::default(),
        });
        api.start_problem_watch();
        #[cfg(feature = "ffmpeg")]
        api.set_picture_loaders();
        api.restore_saved(cfg.restart_within);
        api.start_show_follow();
        api.keep_saved();
        api.keep_retrying(retry_asked);
        #[cfg(feature = "ffmpeg")]
        api.start_stream_watch();
        Ok(api)
    }

    /// The failure watch (§S.37), each second, while the service is there.
    fn start_problem_watch(self: &Arc<Self>) {
        let api_w = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("idn-switcher-problems".into())
            .spawn(move || {
                while let Some(api) = api_w.upgrade() {
                    api.watch_problems();
                    drop(api);
                    std::thread::sleep(Duration::from_secs(1));
                }
            })
            .expect("a thread");
    }

    /// Slideshows read their pictures with FFmpeg's decoders, their names as a file
    /// input's (in the media folder, or the site's library); titles' pictures likewise, and
    /// again when their file changes.
    #[cfg(feature = "ffmpeg")]
    fn set_picture_loaders(self: &Arc<Self>) {
        let api = Arc::downgrade(self);
        // (Each read checked: inside the allowed folders, §S.17a.)
        let resolve = move |path: &str| match api.upgrade() {
            Some(a) => a.media.files.resolve(path),
            None => Err("the switcher service has stopped".into()),
        };
        let r = resolve.clone();
        self.sw
            .set_picture_loader(Arc::new(move |path: &str| load_picture(&r(path)?)));
        // Titles' pictures as RGBA, drawn as they are (no trip through 4:2:2).
        self.sw
            .set_title_picture_loader(Arc::new(move |path: &str| {
                load_title_picture(&resolve(path)?)
            }));
        let api = Arc::downgrade(self);
        self.sw
            .set_title_picture_stamp(Arc::new(move |path: &str| api.upgrade()?.media.stamp(path)));
    }

    /// The titles, slideshows and scenes kept from the last run, once the inputs named on
    /// the command line exist (titles and slideshows first: scenes show them), and the
    /// program's settings; what was on air only after a restart of the switcher's own
    /// `restart_within` ago at most. A saved input that isn't here yet holds its place, so
    /// all that names it is put back as it was; none is waited for on the network.
    fn restore_saved(&self, restart_within: Duration) {
        self.restore_timers();
        self.restore_monitor();
        self.restore_chroma();
        self.restore_clock();
        let inputs = self.restore_sources();
        self.restore_globals(saved::load_saved_list(GLOBALS_FILE).unwrap_or_default());
        let scenes = saved::load_saved_list(SCENES_FILE);
        let scenes_read = scenes.is_some();
        self.restore_scenes(scenes.unwrap_or_default());
        // (Only when both files were read: with one set aside as damaged, its inputs
        // aren't gone.)
        if inputs && scenes_read {
            self.forget_gone_inputs();
        }
        self.restore_mixes(saved::load_saved_list(MIXES_FILE).unwrap_or_default());
        self.restore_program();
        // Black, unless the switcher restarted itself a moment ago.
        self.sw.empty_buses();
        self.restore_on_air(restart_within);
        self.restore_multiview(true);
        // Screens last, once the mixes they may show exist.
        self.restore_screens();
    }

    /// Cues that follow on by themselves (§S.27), looked at every 100 ms.
    fn start_show_follow(self: &Arc<Self>) {
        let api = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("idn-switcher-show".into())
            .spawn(move || {
                while let Some(api) = api.upgrade() {
                    // The cue it follows on to, fired only if it is still the next one:
                    // a Go pressed meanwhile fired it already, and this fired the one
                    // after at once.
                    let due = {
                        let r = api.show.lock_ok();
                        r.follow_due().then_some(r.next).flatten()
                    };
                    if let Some(k) = due {
                        let _ = api.command("cue_go", &json!({ "if_next": k }));
                    }
                    drop(api);
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
            .expect("a thread");
    }

    /// What is kept saved as it changes: the mixes, the program's settings, the shots waiting for their camera,
    /// and each input's own settings.
    fn keep_saved(self: &Arc<Self>) {
        self.keep_mixes_saved();
        self.keep_program_saved();
        self.keep_pending_shots();
        // Inputs' filters (§S.17) and cameras' control (§S.21).
        self.keep_by_input(FILTERS_FILE, "filters", Value::clone, |sw, id, v| {
            crate::filter::items_from_json(v).and_then(|f| sw.set_filters(id, f))
        });
        self.keep_by_input(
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
        );
        // Inputs kept receiving while not in use (§S.3).
        self.keep_by_input(
            KEEP_ACTIVE_FILE,
            "keep_active",
            Value::clone,
            |sw, id, v| sw.keep_active(id, v.as_bool().unwrap_or(false)),
        );
        // Scenes' desk snapshots recalled as they go live.
        self.keep_by_input(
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
        );
        // Inputs' delays (§S.28).
        self.keep_by_input(
            AUDIO_OFFSETS_FILE,
            "delay",
            super::setups::saved_delay,
            |sw, id, v| {
                let (picture, sound) = super::setups::delays_from(v);
                sw.input_delays(id, picture, sound)
            },
        );
    }

    /// A stinger whose clip is a file input plays it from its start (§S.14); and the
    /// streams' and recordings' health (§S.30), every 2 s.
    #[cfg(feature = "ffmpeg")]
    fn start_stream_watch(self: &Arc<Self>) {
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
        let api_w = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("idn-switcher-watch".into())
            .spawn(move || {
                while let Some(api) = api_w.upgrade() {
                    api.streams.reattach_mixes(&api.sw);
                    api.streams.watch();
                    drop(api);
                    std::thread::sleep(Duration::from_secs(2));
                }
            })
            .expect("a thread");
    }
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
/// with the machine's site identity.
#[cfg(feature = "ffmpeg")]
fn media_publisher(
    secure: Option<idn_open_protocol::secure::SecureConfig>,
) -> Result<idn_open_protocol::api::Publisher, String> {
    idn_open_protocol::api::Publisher::new(idn_open_protocol::api::PublisherConfig {
        unlisted: true,
        secure,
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

/// The show saved last (§S.27). Unreadable: set aside and said; an action this build
/// can't read: left out and said, the file copied aside, not the whole show lost (bug
/// round 2026-11-09).
fn load_show() -> crate::show::Show {
    let show_path = state_dir().join(SHOW_FILE);
    match idn_common::fsutil::load_saved(&show_path, |b| serde_json::from_slice::<Value>(b).ok()) {
        Ok(Some(v)) => {
            let (show, notes) = crate::show::Show::from_saved(&v);
            if !notes.is_empty() {
                let copy = show_path.with_extension("json.bad");
                let _ = std::fs::copy(&show_path, &copy);
                idn_open_protocol::log::log(&format!(
                    "switcher: the show: loaded with {} cue(s); what this build can't read was left out of it (the file as it was kept as {}): {}",
                    show.cues.len(),
                    copy.display(),
                    notes.join("; ")
                ));
            }
            show
        }
        Ok(None) => Default::default(),
        Err(why) => {
            idn_open_protocol::log::log(&format!("switcher: the show: {why}"));
            Default::default()
        }
    }
}

impl Streams {
    /// The program's streams and recordings, none yet: its gateway, fed the program's
    /// pictures and sound for as long as the service runs.
    fn make(sw: &Switcher, mk: &Makings, events: Arc<idn_web::problems::Events>) -> Streams {
        #[cfg(feature = "ffmpeg")]
        let gateway = Arc::new(idn_ffmpeg::gateway::Gateway::new(mk.ff.clone()));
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
            isos: Mutex::new(std::collections::BTreeMap::new()),
            #[cfg(feature = "ffmpeg")]
            stopped: Mutex::default(),
            version: Mutex::new(0),
            pairs: Mutex::default(),
            records: Mutex::default(),
            live_since: Mutex::default(),
            names: Mutex::default(),
            urls: Mutex::default(),
            saved: Mutex::default(),
            watch: Mutex::default(),
            alerts: Mutex::default(),
            history: Mutex::default(),
            node: mk.node.clone(),
            roots: mk.roots.clone(),
            recordings: mk.recordings.clone(),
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
                library: Mutex::new(None),
                fetching: Arc::default(),
                trying: Arc::default(),
                asking: Arc::default(),
            }),
            #[cfg(feature = "ffmpeg")]
            lists: Mutex::default(),
            streams_in: Mutex::default(),
            #[cfg(feature = "ffmpeg")]
            looping: Mutex::default(),
        }
    }
}

impl Service {
    /// Its folder.
    pub fn dir(&self) -> std::path::PathBuf {
        state_dir()
    }

    /// The switcher's typed events (§S.37): for a host's own push channel or log.
    pub fn failure_events(&self) -> &Arc<idn_web::problems::Events> {
        &self.events
    }

    /// One round of the failure watch (§S.37): the engine's state against the last
    /// round's, the sources on the network, the load; each change an event.
    pub(super) fn watch_problems(&self) {
        let st = self.sw.state();
        let now = Instant::now();
        let listed = self.sw.listed_sources();
        let evs = {
            let mut w = self.watcher.lock_ok();
            let mut evs = problems::transitions(&w.before, &st);
            evs.extend(w.sources(&st, listed.as_deref(), now));
            evs.extend(w.load(&st, self.streams.skipping(), now));
            w.before = st;
            evs
        };
        for (name, level, text, f) in evs {
            self.events.emit(name, level, &text, f);
        }
    }

    /// What is wrong now (§S.37): in the state `s` (the inputs, cameras, feeds, streams),
    /// the sources gone, the load.
    pub(super) fn problems_of(&self, s: &Value) -> Vec<Value> {
        use idn_web::problems::problem;
        let mut out = problems::problems(s);
        out.extend(self.unapplied_problems(s));
        out.extend(self.unrestored_problems());
        let w = self.watcher.lock_ok();
        out.extend(w.sources.values().cloned());
        if let Some((since, part)) = w.overloaded {
            out.push(problem(
                "overloaded",
                "warning",
                &format!("the {part} can't keep up"),
                json!({"part": part, "for_s": since.elapsed().as_secs()}),
            ));
        }
        drop(w);
        for d in s["streams"].as_array().into_iter().flatten() {
            let name = d["name"].as_str().unwrap_or("");
            match (d["reason"].as_str(), d["state"].as_str()) {
                (Some("auth_expired"), _) => out.push(problem(
                    "stream_auth_expired",
                    "error",
                    &format!("{name}: the platform refused the stream's key or login"),
                    json!({"destination": d["id"], "error": d["error"]}),
                )),
                (_, Some("failed")) => out.push(problem(
                    "stream_failed",
                    "error",
                    &format!("{name}: {}", d["error"].as_str().unwrap_or("failed")),
                    json!({"destination": d["id"], "error": d["error"]}),
                )),
                _ => {}
            }
        }
        out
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
    /// it are tried again. What runs already is left alone; the outputs' encryption and the
    /// machine's rate stay as they are until the next start. Once: false when the engine has
    /// a Node already.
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
        tell_folders(&node, &self.folder(), self.streams.recordings.as_deref());
        self.events.log.to_node(node);
        // (The program's sound kept as the routed one: possible from now on.)
        self.place_waiting();
        // (On their own thread: a file may be fetched from the site's library first.)
        self.ask_retry();
        true
    }

    /// Every recording finishes its file and every stream closes, the inputs' own (ISO),
    /// the mixes' and those with extra tracks too, all within `within`: before the program
    /// ends. The program's settings are saved as they are. Saved inputs that couldn't be
    /// made are no longer tried again (they stay in the saved inputs).
    pub fn close(&self, within: Duration) {
        *self.retry_now.lock_ok() = None;
        self.save_program();
        #[cfg(feature = "ffmpeg")]
        self.streams.close(within);
        #[cfg(not(feature = "ffmpeg"))]
        let _ = within;
    }
}
