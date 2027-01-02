//! The switcher's API for its inputs: added, removed, renamed, tapped, their filters,
//! cameras and PTZ, virtual shots, sound offsets, pictures.

use super::*;

/// The start of the uid of an input added with none given
/// ([`add_input`](Switcher::add_input)), its label after it: the program that adds it adds
/// it again itself, under the same label, at its next start.
pub(crate) const UID_OF_LABEL: &str = "label:";

/// Starts an input's worker on a thread of its own.
fn start_worker(run: Box<dyn FnOnce() + Send>) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("idn-switcher-in".into())
        .spawn(run)
}

/// The name `file` (resolved) goes by in the one of `dirs` it is in: its path below it, with
/// `/` on every system. `None` when that name would be another folder's file.
fn name_in(dirs: &[std::path::PathBuf], file: &std::path::Path) -> Option<String> {
    use idn_common::fsutil::file_inside;
    dirs.iter().find_map(|d| {
        let below = file.strip_prefix(d.canonicalize().ok()?).ok()?;
        let parts = below.components().map(|c| c.as_os_str().to_str());
        let name = parts.collect::<Option<Vec<_>>>()?.join("/");
        let path = std::path::Path::new(&name);
        let found = dirs.iter().find_map(|d| file_inside(dirs, path, Some(d)))?;
        (found == file).then_some(name)
    })
}

impl Switcher {
    /// Adds an input (no limit on how many, §S.3); its id. A network input connects only
    /// while it is in use (in a scene on a bus, on the multiview, kept active…). A scene
    /// starts with a copy of each global layer (§S.5); the first scenes fill program and
    /// preview. Labels may repeat. (What the service keeps for an input added here —
    /// filters, delays — is given to the one added under the same label next time.)
    pub fn add_input(&self, label: &str, source: Source) -> io::Result<u32> {
        self.add_input_as(label, source, &format!("{UID_OF_LABEL}{label}"))
    }

    /// As [`add_input`](Self::add_input), known by `uid` in the saved files (another one
    /// made from it when an input here has it already). Where a [`Source::Waiting`] of that
    /// uid holds its place, it comes in there: that id, that label, and the settings given
    /// to it meanwhile (its filters, delays, camera) stay. An error leaves the place as it
    /// was, still waiting.
    pub(crate) fn add_input_as(&self, label: &str, source: Source, uid: &str) -> io::Result<u32> {
        self.add_input_by(label, source, uid, start_worker)
    }

    /// The program sending the source at `address` has ended (it is started again there): the
    /// inputs taking it look for it anew at once, keeping their last picture.
    #[cfg(feature = "ffmpeg")]
    pub(crate) fn source_ended(&self, address: &str) {
        let slots: Vec<Arc<Slot>> = self.shared.inputs.lock_ok().values().cloned().collect();
        let of = |s: &&Arc<Slot>| s.link.input_cfg.get().is_some_and(|c| c.source == address);
        for slot in slots.iter().filter(of) {
            let input = slot.link.input.lock_ok().clone();
            if let Some(i) = input {
                i.source_ended();
            }
        }
    }

    /// The switcher's own player at `address` sends without the site's encryption (`on`), as the
    /// machine's IDN Node was away when it was started, or with it again: the inputs taking it
    /// connect likewise. (With the encryption they refuse one without.) Without it at once;
    /// with it again, one that is connected and on the program only once it is off the program.
    /// Only for an address on this machine, at which nothing comes from the network.
    #[cfg(feature = "ffmpeg")]
    pub(crate) fn source_unencrypted(&self, address: &str, on: bool) {
        if !address.starts_with("127.0.0.1:") {
            return;
        }
        let changed = {
            let mut all = self.shared.routing.unencrypted.lock_ok();
            match on {
                true => all.insert(address.to_owned()),
                false => all.remove(address),
            }
        };
        if !changed {
            return;
        }
        if on {
            idn_open_protocol::log::log(&format!(
                "switcher: the player at {address} runs without the IDN Node, which doesn't \
                 answer: its input takes it unencrypted, on this machine only"
            ));
        }
        for slot in self.shared.inputs.lock_ok().values() {
            if (slot.link.input_cfg.get()).is_some_and(|c| c.source == address) {
                let when = match on {
                    true => &slot.link.reopen,
                    false => &slot.link.reopen_unseen,
                };
                when.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Whether input `id` takes one of the switcher's own players that sends without the site's
    /// encryption, or still has the connection it made to it then.
    #[cfg(feature = "ffmpeg")]
    pub(crate) fn taken_unencrypted(&self, id: u32) -> bool {
        let slot = self.shared.inputs.lock_ok().get(&id).cloned();
        slot.is_some_and(|s| {
            let connects = s.link.active.load(Ordering::Relaxed);
            connects && s.link.reopen_unseen.load(Ordering::Relaxed)
                || s.link.input_cfg.get().is_some_and(|c| {
                    let all = self.shared.routing.unencrypted.lock_ok();
                    all.contains(&c.source)
                })
        })
    }

    /// The sound of input `id`, a stream's, of three or more channels is played as `how` mixes
    /// it down.
    pub(crate) fn set_downmix(&self, id: u32, how: Arc<crate::downmix::Downmix>) {
        if let Some(slot) = self.shared.inputs.lock_ok().get(&id) {
            *slot.sound.downmix.lock_ok() = Some(how);
        }
    }

    /// [`add_input_as`](Self::add_input_as), its worker started by `start`.
    pub(super) fn add_input_by(
        &self,
        label: &str,
        source: Source,
        uid: &str,
        start: impl FnOnce(Box<dyn FnOnce() + Send>) -> io::Result<std::thread::JoinHandle<()>>,
    ) -> io::Result<u32> {
        let sh = &self.shared;
        if let Source::Delay { input, by_ms } = &source {
            if !sh.inputs.lock_ok().contains_key(input) {
                return Err(idn_common::err::invalid_input(format!(
                    "delay: input {input} does not exist"
                )));
            }
            if *by_ms == 0 || *by_ms > 30_000 {
                return Err(idn_common::err::invalid_input("delay: 1 to 30000 ms"));
            }
        }
        if let Source::Ptz { camera: src, .. } | Source::Virtual { input: src, .. } = &source
            && !sh.inputs.lock_ok().contains_key(src)
        {
            return Err(idn_common::err::invalid_input(format!(
                "input {src} does not exist"
            )));
        }
        if let Source::Ptz { preset, .. } = &source
            && !(1..=crate::ptz::PRESETS).contains(preset)
        {
            return Err(idn_common::err::invalid_input(format!(
                "preset: 1 to {}",
                crate::ptz::PRESETS
            )));
        }
        if let Source::Slideshow(show) = &source {
            let bad = |e: &str| Err(idn_common::err::invalid_input(format!("slideshow: {e}")));
            if show.pictures.is_empty() || show.pictures.len() > MAX_SLIDES {
                return bad(&format!("1 to {MAX_SLIDES} pictures"));
            }
            if !(0.0..=3600.0).contains(&show.every) || !(0.0..=10.0).contains(&show.fade) {
                return bad("every 0–3600 s, fade 0–10 s");
            }
        }
        let place = match source {
            Source::Waiting => None,
            _ => {
                let inputs = sh.inputs.lock_ok();
                let mut all = inputs.values();
                all.find(|s| s.waits() && *s.uid.lock_ok() == uid).cloned()
            }
        };
        let in_place = place.is_some();
        let id = place.as_ref().map_or_else(
            || sh.next_id.fetch_add(1, Ordering::Relaxed) as u32,
            |s| s.id,
        );
        let view = match &source {
            Source::Virtual { view, .. } => Some(view.clamped()),
            _ => None,
        };
        let input_cfg = match &source {
            Source::Network(name) => {
                let (secure, discovery_server) = sh.site();
                Some(InputConfig {
                    receiver_name: sh.cfg.name.clone(),
                    secure,
                    discovery_server,
                    mdns_fallback: sh.mdns_fallback.clone(),
                    codec: sh.cfg.codec.clone(),
                    // Small until it's used (§S.3).
                    max_size: Some((640, 360)),
                    // SpeedHQ as coefficients, reconstructed on the GPU (perf queue 2b);
                    // `IDN_SWITCHER_COEFS=0` decodes on the CPU as before.
                    coefficients: cfg!(feature = "gpu") && sh.cfg.gpu && gpu_pictures(),
                    // Its own file players and lists: their pictures as they are, not
                    // through a video encode and decode (a 4K60 file).
                    // `IDN_SWITCHER_LOCAL=0` receives them over the network as before.
                    local: idn_common::switches::on("IDN_SWITCHER_LOCAL"),
                    // No more pictures than the program uses: a 4K60 SpeedHQ camera on a
                    // 2160p30 program had every picture decoded.
                    picture_rate: Some(sh.cfg.fps),
                    // An HDR program (R.24 stage 2): HDR and 10-bit sources decoded with
                    // their extra precision (the others still as coefficients). (Mixed in
                    // linear light, whatever the program: `connection` asks for all bits.)
                    precise_hdr: (sh.cfg.hdr != idn_open_protocol::color::Transfer::Sdr)
                        .then_some(sh.cfg.hdr),
                    // What it is, in its health reports: the source lists the switcher among
                    // who listens (idn-routing.md §A.16).
                    kind: Some(idn_open_protocol::node::routing::ReceiverKind::Switcher),
                    // The compositor's GPU (set as it connects: `connection`): a source on this
                    // machine's pictures there, and a compressed one's decoded there (§E.27).
                    ..InputConfig::new(name)
                })
            }
            Source::Colour(_)
            | Source::Still { .. }
            | Source::Feed
            | Source::Delay { .. }
            | Source::Scene
            | Source::Title
            | Source::Slideshow(_)
            | Source::Ptz { .. }
            | Source::Virtual { .. }
            | Source::Waiting => None,
        };
        let new = || {
            Arc::new(Slot {
                id,
                label: Mutex::new(label.to_owned()),
                uid: Mutex::new(uid.to_owned()),
                source: OnceLock::new(),
                on_air_snapshot: Mutex::new(None),
                link: SlotLink {
                    input: Mutex::new(None),
                    input_cfg: OnceLock::new(),
                    told: Mutex::new(None),
                    whole_since: Mutex::new(None),
                    keep_active: AtomicBool::new(false),
                    used_at: Mutex::new(None),
                    use_changed: Condvar::new(),
                    active: AtomicBool::new(false),
                    reopen: AtomicBool::new(false),
                    reopen_unseen: AtomicBool::new(false),
                    asked_deep: AtomicBool::new(false),
                    comes_deep: AtomicBool::new(false),
                    stop: AtomicBool::new(false),
                    thread: Mutex::new(None),
                },
                status: SlotStatus {
                    connected: AtomicBool::new(false),
                    running: AtomicBool::new(false),
                    fps: std::sync::atomic::AtomicU32::new(0),
                    arrived: AtomicU64::new(0),
                    off_grid: AtomicU64::new(0),
                    ptz_capable: AtomicBool::new(false),
                    decode_path: std::sync::atomic::AtomicU8::new(0),
                    decoder: Mutex::new(""),
                    chroma_in: std::sync::atomic::AtomicU8::new(0),
                    colours: Mutex::new(None),
                    woven: AtomicBool::new(false),
                    deinterlaced: AtomicU64::new(0),
                    last_error: Mutex::new(None),
                    lost: Mutex::new(None),
                },
                pics: SlotPictures {
                    store: Mutex::default(),
                    taken: AtomicU64::new(u64::MAX),
                    behind_ms: std::sync::atomic::AtomicU32::new(0),
                    delay_ms: std::sync::atomic::AtomicU32::new(0),
                    hold_ms: std::sync::atomic::AtomicU32::new(0),
                    limits: sh.comp.limits.clone(),
                    #[cfg(feature = "gpu")]
                    on_gpu: KeptHere::new(sh.comp.kept_on_gpu.clone()),
                    cut: Mutex::new(None),
                    cut_short: AtomicBool::new(false),
                    sync: Mutex::default(),
                    sync_us: std::sync::atomic::AtomicU32::new(0),
                    rate: Mutex::default(),
                    fields: Mutex::default(),
                    filters: Mutex::new(None),
                    ahead_us: std::sync::atomic::AtomicU32::new(0),
                    ahead_slow: AtomicBool::new(false),
                    #[cfg(feature = "gpu")]
                    gpu_filters: sh.comp.gpu_filters.clone(),
                    #[cfg(feature = "gpu")]
                    reads: Arc::default(),
                    fitted: Mutex::new(None),
                    fitted_420: Mutex::new(None),
                    tile: Mutex::new(None),
                    tile_small: Mutex::new(None),
                },
                sound: SlotSound {
                    sound_delay_ms: std::sync::atomic::AtomicI32::new(0),
                    audio_offset_ms: std::sync::atomic::AtomicU32::new(0),
                    desk_late_us: std::sync::atomic::AtomicU32::new(0),
                    desk_last_us: std::sync::atomic::AtomicU32::new(0),
                    came_to: std::sync::atomic::AtomicI64::new(0),
                    came_mono: std::sync::atomic::AtomicI64::new(0),
                    tap: Mutex::new(None),
                    sync_held_us: std::sync::atomic::AtomicU32::new(0),
                    sync: Mutex::default(),
                    meter: Mutex::new(Meter::default()),
                    downmix: Mutex::new(None),
                },
                rec: SlotIso {
                    iso: Mutex::new(Vec::new()),
                },
            })
        };
        let slot = place.unwrap_or_else(new);
        let slides = match &source {
            Source::Slideshow(show) => {
                let ctl = Arc::new(SlideCtl::default());
                {
                    let mut run = ctl.run.lock_ok();
                    run.order = slide_order(show.pictures.len(), show.shuffle, id as u64);
                    run.playing = show.every > 0.0;
                }
                Some(ctl)
            }
            _ => None,
        };
        // Its worker first, held until the input is what it is to be: without a thread for
        // it nothing has changed. (The place was filled then, and stayed without a worker.) A
        // delay input and a preset input have none: each frame picks theirs ([`Pictures`]).
        let works = matches!(
            source,
            Source::Network(_) | Source::Feed | Source::Slideshow(_) | Source::Virtual { .. }
        );
        let worker = if works {
            let (s2, sh2, ctl) = (slot.clone(), Arc::downgrade(sh), slides.clone());
            let (go, told) = std::sync::mpsc::channel::<()>();
            let started = start(Box::new(move || {
                // (Let go of untold: the input didn't come to be.)
                if told.recv().is_err() {
                    return;
                }
                match (s2.source(), ctl) {
                    (Source::Virtual { .. }, _) => follow_worker(&s2, &sh2),
                    (Source::Slideshow(show), Some(ctl)) => slideshow_worker(&s2, &sh2, &ctl, show),
                    _ => connection(&s2, &sh2),
                }
            }));
            Some((started?, go))
        } else {
            None
        };
        // What it is first: another add may have filled the place meanwhile, and nothing of
        // that input may change. (Its virtual shot was replaced and its connection marked
        // off by the one that came too late.)
        {
            // (Its shot goes in with it.)
            let mut views = sh.cams.views.lock_ok();
            if !matches!(source, Source::Waiting) && slot.source.set(source).is_err() {
                return Err(io::Error::other(format!("input {id} is here already")));
            }
            if let Some(v) = view {
                let run = ViewRun {
                    from: v,
                    to: v,
                    start: Instant::now(),
                    secs: 0.0,
                };
                views.insert(id, run);
            }
        }
        if let Some(cfg) = input_cfg {
            // (Its connection says from now on whether it receives.)
            slot.link.active.store(false, Ordering::Relaxed);
            let _ = slot.link.input_cfg.set(cfg);
        }
        let fixed = match slot.source() {
            Source::Colour(c) => Some(Arc::new(Frame::solid(sh.cfg.width, sh.cfg.height, *c))),
            Source::Still { frame, .. } => Some(frame.clone()),
            // A scene starts empty: transparent, drawn each frame it is in use.
            // A title too, until its layers are set.
            Source::Scene | Source::Title => {
                Some(Arc::new(crate::scene::canvas(sh.cfg.width, sh.cfg.height)))
            }
            Source::Network(_)
            | Source::Feed
            | Source::Delay { .. }
            | Source::Slideshow(_)
            | Source::Ptz { .. }
            | Source::Virtual { .. }
            | Source::Waiting => None,
        };
        if let Some(f) = fixed {
            store(&slot, f, None);
            slot.status.connected.store(true, Ordering::Relaxed);
        }
        if let Some(ctl) = slides {
            sh.media.slides.lock_ok().insert(id, ctl);
        }
        if let Some((thread, go)) = worker {
            *slot.link.thread.lock_ok() = Some(thread);
            let _ = go.send(());
        }
        let scene = matches!(slot.source(), Source::Scene);
        {
            let mut inputs = sh.inputs.lock_ok();
            if in_place && !inputs.contains_key(&id) {
                // Removed meanwhile, its place with it.
                drop(inputs);
                slot.link.stop.store(true, Ordering::Relaxed);
                slot.wake_unused();
                if let Some(ctl) = sh.media.slides.lock_ok().remove(&id) {
                    ctl.wake.notify_all();
                }
                sh.cams.views.lock_ok().remove(&id);
                return Err(io::Error::other(format!("input {id} was removed")));
            }
            match slot.source() {
                Source::Scene => {
                    // A copy of every global layer, in their order (§S.5).
                    let mut items: Vec<crate::scene::Item> = sh
                        .layers
                        .globals
                        .lock_ok()
                        .values()
                        .map(|def| {
                            let mut it = crate::scene::Item {
                                visible: def.visible,
                                ..Default::default()
                            };
                            crate::scene::apply_global(&mut it, def);
                            it
                        })
                        .collect();
                    crate::scene::assign_ids(&[], &mut items);
                    Arc::make_mut(&mut *sh.layers.scenes.lock_ok()).insert(id, items);
                }
                Source::Title => {
                    sh.titling.titles.lock_ok().insert(id, Default::default());
                }
                _ => {}
            }
            // (Its uid settled as it goes in: nobody sees it with one it doesn't keep.)
            let taken = |uid: &str| inputs.values().any(|s| *s.uid.lock_ok() == uid);
            if !in_place
                && taken(uid)
                && let Some(free) = (2u32..).map(|n| format!("{uid}#{n}")).find(|u| !taken(u))
            {
                *slot.uid.lock_ok() = free;
            }
            inputs.insert(id, slot);
        }
        let mut st = sh.state.lock_ok();
        // The first scenes fill the buses (only scenes go there, §S.3).
        if scene {
            if st.program.is_none() {
                st.program = Some(id);
            } else if st.preview.is_none() {
                st.preview = Some(id);
            }
        }
        bump(&mut st, &sh.changed);
        Ok(id)
    }

    /// Keeps an input receiving while it isn't in use (§S.3: it connects at once and
    /// stays connected), or lets it disconnect when unused (the default).
    pub fn keep_active(&self, id: u32, on: bool) -> Result<(), String> {
        let slot = self.slot(id)?;
        slot.link.keep_active.store(on, Ordering::Relaxed);
        if on {
            *slot.link.used_at.lock_ok() = Some(Instant::now());
            slot.link.use_changed.notify_all();
        }
        self.edit(|_| Ok(()))
    }

    /// Whether a source the site's Discovery Server doesn't have is looked for on the local
    /// network ([`InputConfig::mdns_fallback`]), by every input from its next look-up; one
    /// that receives is left alone. `None`: as [`SwitcherConfig::mdns_fallback`] says.
    pub fn mdns_fallback(&self, on: Option<bool>) -> Result<(), String> {
        let sh = &self.shared;
        self.edit(|s| {
            s.mdns_fallback = on;
            sh.mdns_fallback.set(on.unwrap_or(sh.cfg.mdns_fallback));
            Ok(())
        })
    }

    /// [`mdns_fallback`](Self::mdns_fallback) where it was set.
    pub(crate) fn mdns_fallback_set(&self) -> Option<bool> {
        self.shared.state.lock_ok().mdns_fallback
    }

    /// Scene `id`'s desk snapshot recalled when it goes to program (`None`: none): desk
    /// `desk` (its source name) recalls `snapshot` (§S.27).
    pub fn scene_snapshot(&self, id: u32, to: Option<(String, String)>) -> Result<(), String> {
        let slot = self.slot(id)?;
        if !matches!(slot.source(), Source::Scene) {
            return Err(format!("input {id} is not a scene"));
        }
        *slot.on_air_snapshot.lock_ok() = to;
        self.edit(|_| Ok(()))
    }

    /// Removes an input (off every bus; a scene's or global layer showing it shows
    /// nothing there).
    pub fn remove_input(&self, id: u32) -> Result<(), String> {
        let slot = self
            .shared
            .inputs
            .lock_ok()
            .remove(&id)
            .ok_or("no such input")?;
        // A scene's items go with it; scenes showing this input show nothing there.
        Arc::make_mut(&mut *self.shared.layers.scenes.lock_ok()).remove(&id);
        self.shared
            .layers
            .layer_fades
            .lock_ok()
            .retain(|(s, _), _| *s != id);
        self.shared.titling.titles.lock_ok().remove(&id);
        self.shared.titling.title_texts.lock_ok().remove(&id);
        self.shared.titling.title_data.lock_ok().remove(&id);
        self.shared.mv.thumbs_wanted.lock_ok().remove(&id);
        self.shared.cams.cameras.lock_ok().remove(&id);
        self.shared.cams.views.lock_ok().remove(&id);
        slot.link.stop.store(true, Ordering::Relaxed);
        slot.wake_unused();
        if let Some(ctl) = self.shared.media.slides.lock_ok().remove(&id) {
            ctl.wake.notify_all();
        }
        idn_common::worker::join_taken(&slot.link.thread);
        self.edit(|s| {
            if s.program == Some(id) {
                s.program = None;
            }
            if s.preview == Some(id) {
                s.preview = None;
            }
            for m in s.mixes.values_mut() {
                if m.program == Some(id) {
                    m.program = None;
                }
                if m.preview == Some(id) {
                    m.preview = None;
                }
            }
            if s.audio == AudioSource::Input(id) {
                s.audio = AudioSource::FollowProgram;
            }
            s.monitor.solo.retain(|&i| i != id);
            Ok(())
        })
    }

    /// Points what still names input `old`, removed, at input `new`: scenes' layers (a
    /// global layer's copies with them), global layers' definitions, stingers and luma
    /// wipes' patterns, the program's and the mixes'. An input made again by an undo
    /// (§S.28) takes back the places it had, as `remove_input` left them naming its old
    /// id. Nothing changes while `old` is still an input (ids aren't used twice).
    pub fn remap_input(&self, old: u32, new: u32) -> Result<(), String> {
        let sh = &self.shared;
        self.slot(new)?;
        if old == new || sh.inputs.lock_ok().contains_key(&old) {
            return Ok(());
        }
        let was = crate::scene::ItemSource::Input(old);
        let now = crate::scene::ItemSource::Input(new);
        for def in sh.layers.globals.lock_ok().values_mut() {
            if def.source == was {
                def.source = now.clone();
            }
        }
        {
            let mut scenes = sh.layers.scenes.lock_ok();
            let mut trial = (**scenes).clone();
            for it in trial.values_mut().flatten() {
                if it.source == was {
                    it.source = now.clone();
                }
            }
            // (A scene made again is shown where it was: that held no loop then, and
            // can't now unless its own layers changed meanwhile.)
            if crate::scene::check_nesting(&trial).is_ok() {
                *scenes = Arc::new(trial);
            }
        }
        self.edit(|s| {
            for st in s.stingers.iter_mut().flatten() {
                if st.input == old {
                    st.input = new;
                }
            }
            let mixes = s.mixes.values_mut().map(|m| &mut m.kind);
            for k in std::iter::once(&mut s.kind).chain(mixes) {
                if let Kind::Luma { pattern, .. } = k
                    && *pattern == old
                {
                    *pattern = new;
                }
            }
            Ok(())
        })
    }

    /// Renames an input (its label in the state).
    pub fn rename_input(&self, id: u32, label: &str) -> Result<(), String> {
        let slot = self.slot(id)?;
        *slot.label.lock_ok() = label.to_owned();
        self.edit(|_| Ok(()))
    }

    /// Taps an input for ISO recording: every program frame, `f` gets that input's newest
    /// picture at full size (kept full while tapped), stamped with the program frame's
    /// timecode and timestamp — so a recording of it lines up with the program's. Its own
    /// sound comes on its own, at the switcher's rate and in stereo, placed with its pictures
    /// and held back with them by the input's delays ([`input_delays`](Self::input_delays)):
    /// each piece says the number of its first sample
    /// ([`account`](idn_open_protocol::api::TappedFrame::account)), which is the moment the
    /// picture due then is stamped with. `f` runs on a worker thread of its own (whoever has
    /// a picture or sound for it only hands it over); if it falls behind, pictures are skipped
    /// and no sound is, and
    /// [`InputTap::set_level`] makes it take fewer. (A scene or virtual shot is drawn ahead
    /// of the frame that shows it: where the program shows this input through one, the
    /// program's file can be 1–2 pictures behind the input's own.) Hand the
    /// frames to `idn-ffmpeg`'s gateway (`Gateway::send`) to record them. Drop the
    /// [`InputTap`] to stop.
    pub fn tap_input(
        &self,
        id: u32,
        f: impl Fn(&idn_open_protocol::api::TappedFrame) + Send + 'static,
    ) -> Result<InputTap, String> {
        let slot = self.slot(id)?;
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let tap = NEXT.fetch_add(1, Ordering::Relaxed);
        // (Its sound comes on its own, in more and smaller items.)
        let room = ISO_PICTURES + ISO_SOUNDS;
        let (tx, rx) = std::sync::mpsc::sync_channel::<IsoItem>(room);
        let (fps, rate) = (self.shared.cfg.fps, self.shared.rate());
        // An input unused until now comes at its multiview tile's size until its sender
        // has the request for full size: those pictures are not recorded (the recording
        // starts at full size, not with a file of a few small pictures),
        // for 2 s at most (a source no bigger than its tile).
        let small = slot.link.told.lock_ok().and_then(|t| t.2);
        let since = Instant::now();
        let state = Arc::new(TapState::default());
        let level = state.clone();
        let label = slot.label.lock_ok().clone();
        let source = match slot.source() {
            Source::Network(n) => n.clone(),
            _ => String::new(),
        };
        let worker = std::thread::Builder::new()
            .name("idn-switcher-iso".into())
            .spawn(move || {
                use idn_open_protocol::shq::Fourcc;
                let mut stall = idn_common::lab_stall::Stall::from_env("IDN_LAB_STALL_TAP_WORKER")
                    .filter(|s| s.is_for(&source) || s.is_for(&label));
                if let Some(s) = &stall {
                    s.say(&format!("the tap worker of input {id} ({label})"));
                }
                let mut waiting = small;
                let mut n = 0u64;
                // The sound that comes before the first picture is taken: what goes on past
                // that picture's moment goes after it.
                let mut early = Some(std::collections::VecDeque::new());
                let begin = |early: &mut Option<std::collections::VecDeque<_>>, ts: i64| {
                    for s in early.take().into_iter().flatten() {
                        if sound_ends(&s) > ts {
                            f(&s);
                        }
                    }
                };
                for item in rx {
                    if let Some(s) = &mut stall {
                        s.turn();
                    }
                    let (pic, (tc, ts)) = match item {
                        IsoItem::Picture(pic, stamps) => (pic, stamps),
                        IsoItem::Sound((sound, at, account)) => {
                            let sound = idn_open_protocol::api::TappedFrame::sound(
                                sound,
                                account.rate,
                                fps,
                                at.0,
                                at.1,
                            )
                            .with_account(Some(account));
                            match &mut early {
                                Some(kept) => {
                                    kept.push_back(sound);
                                    if kept.len() > ISO_EARLY {
                                        kept.pop_front();
                                    }
                                }
                                None => f(&sound),
                            }
                            continue;
                        }
                    };
                    level.taken();
                    if let Some((w, h)) = waiting {
                        if pic.width as u32 <= w
                            && pic.height as u32 <= h
                            && since.elapsed() < Duration::from_secs(2)
                        {
                            continue;
                        }
                        waiting = None;
                    }
                    // Its picture left out (its sound isn't) while it takes fewer.
                    n += 1;
                    if !level.takes(n, since) {
                        begin(&mut early, ts);
                        continue;
                    }
                    // Coefficients (for the GPU) as samples; else the planes as they are.
                    // (4:2:2, as the layouts below say: a picture kept 4:2:0, §S.2a, made so.)
                    let frame = if pic.deferred() {
                        pic.pixels()
                    } else {
                        (*pic).clone().into_422()
                    };
                    let alpha = frame.a.as_ref().is_some_and(|a| !a.is_empty());
                    let (w, h) = (frame.width, frame.height);
                    let tf = idn_open_protocol::api::TappedFrame::picture(
                        if alpha { Fourcc::Shq7 } else { Fourcc::Shq2 },
                        w,
                        h,
                        frame.into_shared_planes(),
                        fps,
                        tc,
                        ts,
                    )
                    .with_audio(Vec::<Vec<f32>>::new(), rate);
                    f(&tf);
                    begin(&mut early, ts);
                }
            })
            .map_err(|e| e.to_string())?;
        let owed = Owed::new("an input's own recording");
        slot.rec.iso.lock_ok().push((tap, tx, owed, state.clone()));
        Ok(InputTap {
            shared: Arc::downgrade(&self.shared),
            input: id,
            id: tap,
            state,
            since,
            worker: Some(worker),
        })
    }

    /// Taps the stream's sound with extra tracks, for a multi-track recording: as it is made,
    /// `f` gets sound alone (a [`TappedFrame`](idn_open_protocol::api::TappedFrame) without a
    /// picture), stamped for the program's pictures: channels 1–2 the program sound as streamed,
    /// then two per input in `inputs` — that input's own sound, each placed with that input's
    /// own pictures. All tracks of a piece are of the same samples, and it says the number of
    /// the first ([`account`](idn_open_protocol::api::TappedFrame::account)). Stems are raw: no
    /// gain, fade or noise suppression. Up to 7 inputs, received while they are recorded. Feed
    /// `f`'s frames with the program's pictures (its sound left out) to a gateway set for
    /// `1 + inputs.len()` tracks. Drop the [`TracksTap`] to stop.
    pub fn tap_sound_tracks(
        &self,
        inputs: &[u32],
        f: impl Fn(&idn_open_protocol::api::TappedFrame) + Send + 'static,
    ) -> Result<TracksTap, String> {
        if inputs.len() > 7 {
            return Err("at most 7 input tracks".into());
        }
        for &input in inputs {
            self.slot(input)?;
        }
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::sync_channel(16);
        let worker = std::thread::Builder::new()
            .name("idn-switcher-tracks".into())
            .spawn(move || {
                for tf in rx {
                    f(&tf);
                }
            })
            .map_err(|e| e.to_string())?;
        self.shared.sound.tracks.lock_ok().push(TracksReg {
            id,
            inputs: inputs.to_vec(),
            tx,
            owed: Owed::new("a sound-track recording"),
        });
        Ok(TracksTap {
            shared: Arc::downgrade(&self.shared),
            id,
            worker: Some(worker),
        })
    }

    /// A scene's picture as a JPEG `width` wide (the program's shape), drawn now whether
    /// it is on a bus or not: a client UI's scene cards. Its inputs come into use (at a
    /// thumbnail's size) for 5 s, so asking again shows them live.
    pub fn scene_jpeg(&self, id: u32, width: usize) -> Result<Vec<u8>, String> {
        let sh = &self.shared;
        let slot = self.slot(id)?;
        if !matches!(slot.source(), Source::Scene) {
            return Err(format!("input {id} is not a scene"));
        }
        sh.mv
            .thumbs_wanted
            .lock_ok()
            .insert(id, Instant::now() + Duration::from_secs(5));
        let w = width.clamp(64, 1280) & !1;
        let h = ((w * sh.cfg.height.max(1)) / sh.cfg.width.max(1)).max(2) & !1;
        let defs = effective_scenes(sh, Instant::now());
        let inputs = sh.inputs.lock_ok().clone();
        let mut drawn = BTreeMap::new();
        let mut drawer = SceneDrawer::default();
        super::mixing::draw_scene(id, &defs, &inputs, w, h, 0, &mut drawn, &mut drawer);
        // (Through its own filters, as it shows on a bus.)
        let f = (drawn.get_mut(&id))
            .and_then(|d| d.shown(id, &inputs, false))
            .map_or_else(|| Arc::new(Frame::black(w, h)), |(f, _)| f);
        // (Coded from the drawn scene itself at its size: no copy of it first.)
        if (f.width, f.height) == (w, h) && !f.deferred() {
            return Ok(f.jpeg(75));
        }
        Ok(f.fitted(w, h).jpeg(75))
    }

    /// An input's newest picture as a JPEG `width` wide (its shape kept; at most 1920), over
    /// a grey chequerboard where it is transparent: a title designer's preview.
    pub fn input_jpeg(&self, id: u32, width: usize) -> Result<Vec<u8>, String> {
        let slot = self.slot(id)?;
        let f = newest_now(&slot).ok_or("no picture yet")?.pic;
        // At most 1920 × 2160: a tall, narrow picture is fitted by its height (64 × 8192
        // at 1920 wide was 245 760 tall, 1.4 GB, and wrapped the JPEG's 16-bit height).
        let mut w = width.clamp(64, 1920) & !1;
        let mut h = ((w * f.height.max(1)) / f.width.max(1)).max(2);
        if h > 2160 {
            w = ((2160 * f.width.max(1) / f.height.max(1)).max(2)) & !1;
            h = 2160;
        }
        let mut p = f.fitted(w, h);
        if let Some(a) = p.a.take() {
            let cw = Frame::chroma_width(w);
            let [luma, pcb, pcr] = p.planes_mut();
            for y in 0..h {
                for x in 0..w {
                    let k = a[y * w + x] as u32;
                    let check = if (x / 16 + y / 16) % 2 == 0 { 90 } else { 130 };
                    let v = &mut luma[y * w + x];
                    *v = ((*v as u32 * k + check * (255 - k) + 127) / 255) as u8;
                }
                for c in 0..cw {
                    let k = a[y * w + (2 * c).min(w - 1)] as i32;
                    for v in [&mut pcb[y * cw + c], &mut pcr[y * cw + c]] {
                        *v = (128 + (*v as i32 - 128) * k / 255) as u8;
                    }
                }
            }
        }
        Ok(p.jpeg(80))
    }

    /// An input's delays, for lip sync (§S.28). `picture_ms` (0 to 2000): its pictures
    /// are shown that much later wherever the input shows, and its own sound goes with
    /// them, so a source faster than the others is evened out and stays in sync with
    /// itself. `sound_ms` (−500 to 2000): above zero its own sound waits that much longer
    /// than its picture (a feed whose sound runs ahead of its picture); below zero its
    /// picture waits that much longer instead. Held pictures cost about a picture's
    /// memory each ([`held`](InputState) in the state).
    pub fn input_delays(&self, id: u32, picture_ms: u32, sound_ms: i32) -> Result<(), String> {
        let slot = self.slot(id)?;
        let picture = picture_ms.min(PICTURE_DELAY_MOST);
        let sound = sound_ms.clamp(SOUND_DELAY_LEAST, SOUND_DELAY_MOST);
        slot.pics.delay_ms.store(picture, Ordering::Relaxed);
        slot.sound.sound_delay_ms.store(sound, Ordering::Relaxed);
        slot.pics
            .hold_ms
            .store(picture + (-sound).max(0) as u32, Ordering::Relaxed);
        slot.sound
            .audio_offset_ms
            .store(picture + sound.max(0) as u32, Ordering::Relaxed);
        self.edit(|_| Ok(()))
    }

    /// An input's picture delay and sound delay now ([`input_delays`](Self::input_delays)).
    pub fn input_delays_now(&self, id: u32) -> Result<(u32, i32), String> {
        Ok(delays_of(&*self.slot(id)?))
    }

    /// Whether an input's pictures are deinterlaced, and which of their fields was first,
    /// from its next picture on. One picture a frame comes out: the first field, the
    /// other's lines rebuilt where the picture moved. Only pictures from a source are;
    /// a still or a title has no fields.
    pub fn input_fields(&self, id: u32, fields: Fields) -> Result<(), String> {
        *self.slot(id)?.pics.fields.lock_ok() = fields;
        self.edit(|_| Ok(()))
    }

    /// An input's setting for interlaced pictures now ([`input_fields`](Self::input_fields)).
    pub fn input_fields_now(&self, id: u32) -> Result<Fields, String> {
        Ok(*self.slot(id)?.pics.fields.lock_ok())
    }

    /// Sets an input's filters (§S.17), as a whole, in order (an empty list: none). They
    /// run on each new picture as it arrives, so the input is filtered wherever it shows; the
    /// picture it shows is filtered again at once, and those it holds back before they are
    /// shown, each in its place. A LUT file or a mask picture that can't be read is
    /// an error, and the filters stay as they were. A LUT is kept by its place in the folder
    /// it is in (`looks/warm.cube`), given that way or by its full path: a setup finds it on
    /// another machine.
    pub fn set_filters(&self, id: u32, mut items: Vec<crate::filter::Item>) -> Result<(), String> {
        let slot = self.slot(id)?;
        // A LUT file only from the folders titles' data files may be in (
        // any path was read, a device or a network share among them); a name
        // without a folder of its own is looked for in each.
        let dirs = &self.shared.data_access().dirs;
        let mut kept = items.clone();
        for (it, kept) in items.iter_mut().zip(&mut kept) {
            if let crate::filter::Filter::Lut { file, .. } = &mut it.filter {
                let p = std::path::Path::new(file.as_str());
                let found = if p.is_absolute() {
                    idn_common::fsutil::file_inside(dirs, p, None)
                } else {
                    dirs.iter()
                        .find_map(|d| idn_common::fsutil::file_inside(dirs, p, Some(d)))
                };
                let found = found.ok_or_else(|| {
                    format!("{file}: not a file in the switcher's files or media folder")
                })?;
                *file = found.to_string_lossy().into_owned();
                if let crate::filter::Filter::Lut { file: name, .. } = &mut kept.filter {
                    *name = name_in(dirs, &found).unwrap_or_else(|| file.clone());
                }
            }
        }
        let loader = self.shared.media.loader.lock_ok().clone();
        let load = loader.as_ref().map(|l| l.as_ref() as crate::filter::Load);
        let chain = crate::filter::Chain::new(items, load)?.kept_as(kept);
        let keep = !chain.items().is_empty();
        *slot.pics.filters.lock_ok() = keep.then(|| Arc::new(chain));
        // (How long the new ones take isn't known yet.)
        slot.pics.ahead_us.store(0, Ordering::Relaxed);
        // What is there already, through the new filters; a scene is drawn again each frame
        // anyway.
        if !matches!(slot.source(), Source::Scene) {
            refilter(&slot);
        }
        self.edit(|_| Ok(()))
    }

    /// Input `id`'s filters as they are kept, their files' addresses whole. Never for a
    /// client.
    pub(crate) fn filters_to_keep(&self, id: u32) -> Vec<serde_json::Value> {
        let Ok(slot) = self.slot(id) else {
            return Vec::new();
        };
        let chain = slot.pics.filters.lock_ok().clone();
        chain.map_or(Vec::new(), |c| {
            c.items().iter().map(crate::filter::Item::to_json).collect()
        })
    }

    /// Sets how a camera input is moved (§S.21): over its own connection (an NDI/IDN PTZ
    /// camera) or VISCA; `None` forgets it.
    pub fn set_camera(&self, id: u32, control: Option<crate::ptz::Control>) -> Result<(), String> {
        let slot = self.slot(id)?;
        let mut cams = self.shared.cams.cameras.lock_ok();
        match control {
            None => {
                cams.remove(&id);
            }
            Some(c) => {
                if c == crate::ptz::Control::Network
                    && slot.link.input_cfg.get().is_none()
                    && !slot.waits()
                {
                    return Err(format!(
                        "input {id} has no network connection to move it by"
                    ));
                }
                let visca = match &c {
                    crate::ptz::Control::Visca {
                        how,
                        address,
                        reply_timeout_ms,
                    } => {
                        let link = Arc::new(crate::ptz::ViscaLink::new(
                            *how,
                            address,
                            Duration::from_millis(u64::from(*reply_timeout_ms)),
                        ));
                        // A reply, or none in time, shows in the state as it happens: an
                        // app waiting on a recall's completion watches for it.
                        let weak = Arc::downgrade(&self.shared);
                        link.on_change(move || {
                            if let Some(sh) = weak.upgrade() {
                                let mut s = sh.state.lock_ok();
                                bump(&mut s, &sh.changed);
                            }
                        });
                        // A recall refused, not answered or sent to a camera gone since: it
                        // may not be at that preset, and the next cut to it sends it again.
                        let weak = Arc::downgrade(&self.shared);
                        let this = Arc::downgrade(&link);
                        link.on_lost(move || {
                            if let (Some(sh), Some(link)) = (weak.upgrade(), this.upgrade()) {
                                super::inputs::forget_preset(&sh, id, Some(&link));
                            }
                        });
                        Some(link)
                    }
                    crate::ptz::Control::Network => None,
                };
                cams.insert(
                    id,
                    Camera {
                        control: c,
                        visca,
                        last_preset: None,
                        error: None,
                    },
                );
            }
        }
        drop(cams);
        self.edit(|_| Ok(()))
    }

    /// Moves a camera (§S.21): the camera input, or one of its preset inputs. Done once
    /// sent: a VISCA camera's replies (taken, done, refused, none) show in its state's
    /// `camera` as they come.
    pub fn ptz(&self, id: u32, m: crate::ptz::Move) -> Result<(), String> {
        let camera = match self.slot(id)?.source() {
            Source::Ptz { camera, .. } => *camera,
            _ => id,
        };
        camera_move(&self.shared, camera, m)?;
        self.edit(|_| Ok(()))
    }

    /// Moves a virtual shot to `view` over `secs` seconds (0: at once), eased in and out.
    pub fn virtual_view(&self, id: u32, view: View, secs: f32) -> Result<(), String> {
        let mut views = self.shared.cams.views.lock_ok();
        let run = views
            .get_mut(&id)
            .ok_or_else(|| format!("input {id} is not a virtual shot"))?;
        let (now, _) = run.now();
        *run = ViewRun {
            from: now,
            to: view.clamped(),
            start: Instant::now(),
            secs: if secs.is_finite() {
                secs.clamp(0.0, 60.0)
            } else {
                0.0
            },
        };
        drop(views);
        self.edit(|_| Ok(()))
    }

    pub(super) fn slot(&self, id: u32) -> Result<Arc<Slot>, String> {
        self.shared
            .inputs
            .lock_ok()
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("no input {id}"))
    }

    /// Shows a picture this process renders on a live-feed input (one added with
    /// [`Source::Feed`]) — a key, a lower third, a source your app composes — with no
    /// network hop. Call it for each new picture; the switcher shows the newest, at the
    /// program's size (fitted like any input). `Err` if the id is not a live feed.
    pub fn feed(&self, id: u32, picture: Arc<Frame>) -> Result<(), String> {
        let slot = self.slot(id)?;
        if !matches!(slot.source(), Source::Feed) {
            return Err(format!("input {id} is not a live feed"));
        }
        slot.status.running.store(true, Ordering::Relaxed);
        store(&slot, picture, None);
        // The first picture connects the input; the state shows that.
        if !slot.status.connected.swap(true, Ordering::Relaxed) {
            let mut s = self.shared.state.lock_ok();
            bump(&mut s, &self.shared.changed);
        }
        Ok(())
    }

    /// The sources on the network that aren't data feeds, by name ("HOST (name)"), to
    /// pick a network input from, each with where it was found: the site's, then, while
    /// [`mdns_fallback`](Self::mdns_fallback) is on, those the site's list doesn't have and
    /// only the local network does.
    pub fn network_sources(&self) -> Vec<(String, idn_open_protocol::input::FoundBy)> {
        self.shared.sources.other_sources.lock_ok().clone()
    }

    /// Whether sources are looked for in a site's list (a Discovery Server set for the
    /// switcher, or the IDN Node's) and it has answered.
    pub(crate) fn has_site_list(&self) -> bool {
        let (secure, server) = self.shared.site();
        let nodes = || secure.as_ref()?.site.as_ref()?.list_address().0;
        self.shared.sources.site_answered.load(Ordering::Relaxed) && server.or_else(nodes).is_some()
    }

    /// Every source listed on the network with its address (`IP:port`, "" unknown);
    /// `None` until the list was first read (§S.37: a source gone or renamed).
    pub fn listed_sources(&self) -> Option<Vec<(String, String)>> {
        self.shared.sources.listed.lock_ok().clone()
    }

    /// Every input's id, label and whether it is a scene, in id order (as the state lists
    /// them): read without building the whole state.
    pub fn input_names(&self) -> Vec<InputName> {
        self.shared
            .inputs
            .lock_ok()
            .values()
            .map(|sl| InputName {
                id: sl.id,
                label: sl.label.lock_ok().clone(),
                scene: matches!(sl.source(), Source::Scene),
                uid: sl.uid.lock_ok().clone(),
            })
            .collect()
    }

    /// The first input, in id order, labelled `label` exactly.
    pub fn input_by_label(&self, label: &str) -> Option<u32> {
        self.shared
            .inputs
            .lock_ok()
            .values()
            .find(|sl| *sl.label.lock_ok() == label)
            .map(|sl| sl.id)
    }

    /// The input the saved files know by `uid`, if it is here.
    pub(crate) fn input_by_uid(&self, uid: &str) -> Option<u32> {
        self.shared
            .inputs
            .lock_ok()
            .values()
            .find(|sl| *sl.uid.lock_ok() == uid)
            .map(|sl| sl.id)
    }

    /// What the saved files know input `id` by, if it is here.
    pub(crate) fn uid_of(&self, id: u32) -> Option<String> {
        self.shared
            .inputs
            .lock_ok()
            .get(&id)
            .map(|sl| sl.uid.lock_ok().clone())
    }

    /// Input `id` is the one saved as `uid` (with its `label`, if given): `false`, and
    /// nothing changed, when another input here has that uid.
    pub(crate) fn take_uid(&self, id: u32, uid: &str, label: Option<&str>) -> bool {
        {
            let inputs = self.shared.inputs.lock_ok();
            let Some(slot) = inputs.get(&id) else {
                return false;
            };
            if inputs
                .values()
                .any(|s| s.id != id && *s.uid.lock_ok() == uid)
            {
                return false;
            }
            *slot.uid.lock_ok() = uid.to_owned();
            if let Some(l) = label {
                *slot.label.lock_ok() = l.to_owned();
            }
        }
        self.edit(|_| Ok(())).is_ok()
    }

    /// Input `id`'s label, if it is here.
    pub fn label_of(&self, id: u32) -> Option<String> {
        self.shared
            .inputs
            .lock_ok()
            .get(&id)
            .map(|sl| sl.label.lock_ok().clone())
    }

    /// The mixes' ids and names, in id order (§S.15).
    pub fn mix_names(&self) -> Vec<(u32, String)> {
        self.shared
            .state
            .lock_ok()
            .mixes
            .iter()
            .map(|(id, m)| (*id, m.name.clone()))
            .collect()
    }

    /// The timers' names, in the state's order.
    pub fn timer_names(&self) -> Vec<String> {
        self.shared
            .titling
            .timers
            .lock_ok()
            .keys()
            .cloned()
            .collect()
    }

    /// The program's format as it runs: width, height and frame rate (numerator,
    /// denominator), as the state's `format`.
    pub fn program_format(&self) -> (usize, usize, (u32, u32)) {
        let c = &self.shared.cfg;
        (c.width, c.height, c.fps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A LUT goes by its place in its folder, unless another folder's file has that name.
    #[test]
    fn a_lut_goes_by_its_place_in_its_folder() {
        let base = idn_common::testing::TempDir::new("switcher-lut-name");
        let base = base.canonicalize().unwrap();
        let dirs = [base.join("files"), base.join("media")];
        for d in &dirs {
            std::fs::create_dir_all(d.join("looks")).unwrap();
        }
        let file = |at: &str| {
            let p = base.join(at);
            std::fs::write(&p, b"").unwrap();
            p
        };
        let warm = file("media/looks/warm.cube");
        assert_eq!(name_in(&dirs, &warm).as_deref(), Some("looks/warm.cube"));
        let first = file("files/looks/warm.cube");
        assert_eq!(name_in(&dirs, &first).as_deref(), Some("looks/warm.cube"));
        assert_eq!(name_in(&dirs, &warm), None, "that is the first folder's");
        assert_eq!(name_in(&dirs, &file("out.cube")), None);
    }
}
