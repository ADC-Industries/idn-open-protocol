//! The switcher's frame clock: each frame's program composed (on the GPU, or the CPU),
//! sent, recorded, its sound mixed, and the monitor's picture made.

use super::*;
use idn_open_protocol::api::AudioOptions;

pub(super) fn frame_clock(sh: &Arc<Shared>) {
    let mut clock = Clock::start(sh);
    while !sh.stop.load(Ordering::Relaxed) {
        clock.tick(sh);
    }
}

/// What the frame clock keeps from one frame to the next. Fields are dropped in the order
/// they are declared: listed here in the reverse of the order they were made, so they are
/// dropped as the loop's own variables were (the preview and mixes first, the GPU and the
/// sound last).
struct Clock {
    /// When each frame is due: on the site's time while this machine's site clock is
    /// usable (every switcher of the site then makes its frames at the same moments, at
    /// the site's rate, as the desk's blocks are), else on this machine's own clock
    /// (`IDN_SWITCHER_CLOCK`). A "block" of `den` at a rate of `num` is one frame. The
    /// site's PTP clock only: this machine's own clock, which the Node gives in its place
    /// with its clock off (state `machine`), is the switcher's own clock (`own`).
    pacer: idn_open_protocol::audio::pace::Pacer,
    /// A moment on both clocks (the pacer's is the monotonic one, in ns).
    base: (Instant, i64),
    /// The preview output (§S.25).
    preview: PreviewOut,
    /// The mixes (§S.15).
    mixes: Mixes,
    /// The planes made from the program's last shared picture (reused while it is shown),
    /// and their chroma.
    shared_planes: SharedPlanes,
    /// This frame's compositor chroma (§S.2a), and whether the program output takes it as
    /// it is (4:2:0 with nothing on it needing 4:2:2).
    chroma: (crate::frame::Sampling, bool),
    /// The program's planes as sent, used again once the library is done with them.
    pool: Vec<Arc<Vec<Plane>>>,
    /// When the inputs' picture rates were last worked out, and each input's picture count
    /// then.
    fps_at: Instant,
    fps_seq: BTreeMap<u32, u64>,
    /// On the GPU, the program's own picture sent as it is (no compositing): held a frame,
    /// as the compositor's frames come out a frame late.
    #[cfg(feature = "gpu")]
    held_direct: Option<Composed>,
    /// Pipelined: the last frame's sound, its stamps (timecode, timestamp) and its sound's
    /// offset from them, held for it.
    held_audio: Option<(AudioBlock, i64, i64, i64)>,
    /// Shown for an empty bus (made once: 12 MB a frame at 2160p before, on the CPU path).
    black: Arc<Frame>,
    /// The same in 4:2:0, for the CPU compositor composing so (§S.2a).
    black_420: Arc<Frame>,
    /// The multiview's thread's jobs (see [`spawn_multiview_worker`]).
    mv_jobs: std::sync::mpsc::SyncSender<MultiviewJob>,
    /// Draws the mixes' scenes (see [`Clock::start`]).
    scene_drawer: SceneDrawer,
    /// The GPU compositor, if there is one (pipelined: each frame comes out a frame later,
    /// its sound held back with it).
    #[cfg(feature = "gpu")]
    gpu: Option<crate::gpu::Gpu>,
    /// The program's sound (the monitor's too, §S.24).
    sound: ProgramSound,
    /// Samples sent so far, so each frame carries its exact share of the sound.
    samples_sent: u64,
    /// `IDN_CLOCK_CRASH_TEST` (read once: a lookup in the environment every block or frame
    /// otherwise).
    crash_test: bool,
    /// `IDN_SWITCHER_RING_READ`, read once as `crash_test` is.
    #[cfg(feature = "gpu")]
    ring_read: bool,
    /// A frame too large for the GPU has been said in the log (once a run of the clock).
    #[cfg(feature = "gpu")]
    said_too_large: bool,
    /// The frame due next.
    k: u64,
    /// The program's size.
    w: usize,
    h: usize,
    /// A frame's length in seconds.
    dt: f32,
    /// The frame rate (numerator, denominator), each at least 1, and a frame's period.
    num: u64,
    den: u64,
    period: Duration,
}

/// One frame's sound, as it goes out with the picture that came out this frame.
struct FrameSound {
    /// The samples this frame carries.
    n: usize,
    /// The program's sound (none for the first frame out of the GPU's pipeline).
    audio: Option<AudioBlock>,
    /// The stamps (timecode, timestamp) of the picture going out.
    stamps: (i64, i64),
    /// How much earlier than the picture the sound is stamped (100 ns).
    offset: i64,
    /// This frame's own stamps and offset (pipelined, `stamps` and `offset` are the held
    /// frame's): the mixes, the ISO taps and the mixes' own feeds are made now.
    now: ((i64, i64), i64),
    /// The sound of each mix with a feed of its own.
    mix_sound: BTreeMap<u32, AudioBlock>,
    /// The sound held for a frame the GPU's pipeline lost (it failed), with its stamps and
    /// offset: sent before this frame's.
    lost: Option<(AudioBlock, (i64, i64), i64)>,
}

impl Clock {
    /// Everything the clock needs made before its first frame (the GPU, the scene and
    /// multiview threads), the clock's start published last.
    fn start(sh: &Arc<Shared>) -> Self {
        let (num, den) = (sh.cfg.fps.0.max(1) as u64, sh.cfg.fps.1.max(1) as u64);
        let period = Duration::from_nanos(1_000_000_000 * den / num);
        let dt = period.as_secs_f32();
        let (w, h) = (sh.cfg.width, sh.cfg.height);
        let k: u64 = 0;
        let crash_test = idn_common::switches::on("IDN_CLOCK_CRASH_TEST");
        #[cfg(feature = "gpu")]
        let ring_read = idn_common::switches::on("IDN_SWITCHER_RING_READ");
        let samples_sent: u64 = 0;
        let sound = ProgramSound::default();
        drop_earlier_lanes(sh);
        #[cfg(feature = "gpu")]
        let mut gpu = if sh.cfg.gpu { start_gpu(sh) } else { None };
        // Scenes drawn on the compositor's GPU when there is one (§S.12 stage 1e): those in
        // use by their own thread, a mix's at its size here (each drawer's buffers grow only
        // as it draws).
        #[allow(unused_mut)]
        let (mut scene_drawer, mut worker_drawer) =
            (SceneDrawer::default(), SceneDrawer::default());
        #[cfg(feature = "gpu")]
        if let Some(g) = gpu.as_ref()
            && !idn_common::switches::on("IDN_SWITCHER_SCENES_CPU")
        {
            scene_drawer.gpu = Some(g.scene_drawer());
            worker_drawer.gpu = Some(g.scene_drawer());
            sh.comp
                .compositor
                .lock_ok()
                .push_str(" · scenes on the GPU");
        }
        spawn_scene_worker(sh, worker_drawer);
        let mv_jobs = spawn_multiview_worker(sh);
        // Inputs' table filters on the same device (§S.23; `IDN_SWITCHER_FILTERS_CPU=1`: on
        // the CPU as before).
        #[cfg(feature = "gpu")]
        if let Some(g) = gpu.as_ref() {
            sh.comp.gpu_filters.install(g.filter_gpu());
        }
        let black = Arc::new(Frame::black(w, h));
        let black_420 = Arc::new(Frame::solid_as(
            w,
            h,
            Ycc::BLACK,
            crate::frame::Sampling::S420,
        ));
        #[cfg(feature = "gpu")]
        if let Some(g) = gpu.as_mut() {
            warm_up(g, w, h);
        }
        let held_audio = None;
        #[cfg(feature = "gpu")]
        let held_direct = None;
        let (fps_at, fps_seq) = (Instant::now(), BTreeMap::<u32, u64>::new());
        let pool = Vec::new();
        let shared_planes = None;
        let chroma = (crate::frame::Sampling::S422, false);
        let mixes = Mixes::new();
        let preview = PreviewOut::default();
        // The clock starts once the GPU is ready (its making counted as frames late).
        let start = Instant::now();
        let base = (start, idn_open_protocol::ptp::mono_ns());
        let mut pacer = idn_open_protocol::audio::pace::Pacer::new(
            "the switcher's frame",
            "card",
            den.min(u32::MAX as u64) as u32,
            num.min(u32::MAX as u64) as u32,
            None,
        );
        pacer.set_site_only(true);
        if sh.clock.own_forced || sh.clock.own_clock.load(Ordering::Relaxed) {
            pacer.set_prefer(Some(idn_open_protocol::audio::pace::Source::Own));
        }
        *sh.clock.source.lock_ok() = pacer.source_name();
        *sh.clock.frame_clock.lock_ok() = Some((start, period, 0));
        Clock {
            num,
            den,
            period,
            dt,
            w,
            h,
            k,
            crash_test,
            #[cfg(feature = "gpu")]
            ring_read,
            #[cfg(feature = "gpu")]
            said_too_large: false,
            samples_sent,
            sound,
            #[cfg(feature = "gpu")]
            gpu,
            scene_drawer,
            mv_jobs,
            black,
            black_420,
            held_audio,
            #[cfg(feature = "gpu")]
            held_direct,
            fps_at,
            fps_seq,
            pool,
            shared_planes,
            chroma,
            mixes,
            preview,
            pacer,
            base,
        }
    }

    /// One turn of the clock: waits for the frame due, then composes, sounds and sends it,
    /// and notes how long that took.
    fn tick(&mut self, sh: &Arc<Shared>) {
        let Some(due) = self.wait_for_frame(sh) else {
            return;
        };
        let (w, h) = (self.w, self.h);
        let t0 = Instant::now();
        let stamps = frame_stamps(sh, due, t0);
        // The frame's sound is taken from its lanes as at the frame's due moment, not at
        // the moment this thread got to it (a late start read as the
        // lanes' sound arriving early, and they never stayed locked).
        idn_open_protocol::audio::block_due(Some(
            idn_open_protocol::ptp::mono_ns() - t0.saturating_duration_since(due).as_nanos() as i64,
        ));
        let s = advance_state(sh, self.dt);
        let inputs = sh.inputs.lock_ok().clone();
        release_held(&inputs);
        // (Scenes in use are drawn by their own thread: `scene_worker`; a mix's here.)
        let scene_defs = effective_scenes(sh);
        let rs = resolve_buses(&s, &scene_defs, &inputs);
        // What is in use and on air this frame, by the one rule: for the chroma
        // choice, the multiview and tally here, and kept for the virtual shots' workers.
        let usage = Arc::new(Usage::of(
            &s,
            &scene_defs,
            &facts_of(sh, &inputs),
            &UsageViews::now(sh, &inputs),
        ));
        *sh.clock.usage.lock_ok() = usage.clone();
        // The compositor's chroma this frame (§S.2a), chosen before it is composed.
        let mode = choose_chroma(sh, &rs, &inputs, &usage);
        self.chroma = (mode, feed_420(sh, mode));
        let cpu_chroma = self.cpu_chroma(sh, mode);
        // On the GPU: this frame starts, the one before comes out.
        #[cfg(feature = "gpu")]
        let composed = self.compose_on_gpu(sh, &rs, &inputs, due);
        #[cfg(not(feature = "gpu"))]
        let composed: Option<Option<Composed>> = None;
        let pipelined = composed.is_some();
        let t_compose = Instant::now();
        let out = match composed {
            Some(f) => f,
            None => Some(cpu_compose(
                &rs,
                &inputs,
                w,
                h,
                &picker(&inputs, self.black_of(cpu_chroma), w, h, cpu_chroma),
            )),
        };
        let FrameSound {
            n,
            audio,
            stamps,
            offset,
            now,
            mix_sound,
            lost,
        } = self.frame_sound(sh, &s, &inputs, &scene_defs, stamps, pipelined);
        self.send_preview(sh, &s, &rs, &inputs, &scene_defs, n);
        let t_mv = Instant::now();
        self.send_multiview(sh, out.as_ref(), &s, &inputs, &scene_defs, &usage);
        let t_send = Instant::now();
        // The program, its planes moved (not copied) into a set the pool keeps for again.
        // The sound on its own, stamped with its own time (above): a lost frame's first,
        // to the program and the mixes that carry its sound.
        if let Some((a, at, off)) = lost {
            send_audio(sh, Some(a), &mix_sound, at, off, None);
        }
        send_audio(sh, audio, &mix_sound, stamps, offset, Some(now));
        if let Some(out) = out {
            self.send_program(sh, out, stamps);
        }
        // A program read back straight into shared memory was read just now, after the
        // GPU's parts were noted: its read counted in them too (it showed 0).
        #[cfg(feature = "gpu")]
        if let Some(g) = self.gpu.as_ref() {
            let late = g.take_late_read();
            if late > 0.0 {
                sh.clock.gpu_parts[2]
                    .store(((g.timing.2 + late) * 1000.0) as u64, Ordering::Relaxed);
            }
        }
        // The mixes and the ISO taps are made from this frame's pictures: this frame's
        // stamps, not the held program's (a frame early on the GPU).
        self.mixes.frame(
            sh,
            &rs,
            &inputs,
            &scene_defs,
            &mut self.scene_drawer,
            (due, now.0),
        );
        iso_frame(&inputs, now.0, sh.rate());
        tally(&inputs, &usage);
        let took = note_frame_parts(sh, t0, t_compose, t_mv, t_send);
        self.note_input_rates(&inputs);
        sh.clock
            .worst
            .lock_ok()
            .note(took, t0.saturating_duration_since(due).as_micros() as u64);
        sh.clock.frame_beat.beat();
        // For trying the restart (lab): one panic about 5 s in, with `IDN_CLOCK_CRASH_TEST`.
        if self.crash_test
            && self.k >= 5 * self.num / self.den
            && sh.clock.frame_beat.restarts() == 0
        {
            panic!("IDN_CLOCK_CRASH_TEST: the frame clock stops, as asked");
        }
        self.k += 1;
    }

    /// The CPU compositor's chroma this frame (§S.2a): the mode's while there is no GPU
    /// compositor (its 4:2:0 composed so, as the GPU's is), 4:2:2 beside one (its frames
    /// too large for the GPU, the preview), and 4:2:2 for an HDR program (made HDR from the
    /// 4:2:2 composite, then taken down to 4:2:0 in 16 bits when it goes out so). Pictures
    /// are kept 4:2:0 where they come so (decoded SpeedHQ, decoded H.264 and HEVC) only
    /// then: composed in 4:2:0 on the CPU, none is made 4:2:2 first.
    fn cpu_chroma(&self, sh: &Shared, mode: crate::frame::Sampling) -> crate::frame::Sampling {
        #[cfg(feature = "gpu")]
        let on_cpu = self.gpu.is_none();
        #[cfg(not(feature = "gpu"))]
        let on_cpu = true;
        let s = if on_cpu && sh.outs.program_hdr.is_none() {
            mode
        } else {
            crate::frame::Sampling::S422
        };
        set_keep_420(sh, s == crate::frame::Sampling::S420);
        s
    }

    /// Black for an empty bus in chroma `s`.
    fn black_of(&self, s: crate::frame::Sampling) -> &Arc<Frame> {
        match s {
            crate::frame::Sampling::S420 => &self.black_420,
            crate::frame::Sampling::S422 => &self.black,
        }
    }

    /// Sleeps until frame `k` is due and returns when that is; `None` (frames skipped)
    /// when the clock is far behind.
    fn wait_for_frame(&mut self, sh: &Shared) -> Option<Instant> {
        use idn_open_protocol::audio::pace::Source;
        let (num, den, period) = (self.num, self.den, self.period);
        // The setting, every frame (it may change while running; the switch
        // `IDN_SWITCHER_CLOCK=own` holds it there whatever the setting): taken up by this
        // frame's time. (Looked at once a second, and what was followed said only at the
        // next look, a change took up to 2 s to show; a lab check.)
        let own = sh.clock.own_forced || sh.clock.own_clock.load(Ordering::Relaxed);
        self.pacer.set_prefer(own.then_some(Source::Own));
        // In 64 bits (`period * k as u32` wraps after 2³² frames).
        let due_mono = self.pacer.due(self.k);
        // What is followed, for the state, as soon as it changes; and the routed sound's
        // lanes told whether the frames that take it are on the site clock (a desk's mix
        // paced by it then passes through after two steady seconds, idn-clock.md §C.3).
        *sh.clock.source.lock_ok() = self.pacer.source_name();
        sh.routing
            .routed_mixer
            .set_site_paced(self.pacer.source() == Source::Site);
        // Its time stepped (site time set forward or back): it goes on from now, and no
        // frame is behind for it.
        let stepped = self.pacer.stepped();
        let due =
            self.base.0 + Duration::from_nanos(due_mono.saturating_sub(self.base.1).max(0) as u64);
        // For the workers that make pictures ahead of each frame (`next_frame`): the grid
        // from this frame on (it moves when the clock followed changes).
        *sh.clock.frame_clock.lock_ok() = Some((due, period, self.k));
        let now = Instant::now();
        if let Some(d) = due.checked_duration_since(now) {
            std::thread::sleep(d);
        } else if !stepped && now - due > period * 3 {
            // Far behind (a stall): skip ahead rather than rush.
            let skip = ((now - due).as_nanos() / period.as_nanos()) as u64;
            sh.clock.late.fetch_add(skip, Ordering::Relaxed);
            self.k += skip;
            // The sound isn't skipped: the next frame carries what these frames would
            // have (up to a second). It was, and every stall left a gap in the program's
            // sound (85 gaps of 40–146 ms in 30 s were seen).
            self.samples_sent = self
                .samples_sent
                .max((sh.rate() as u64 * self.k * den / num).saturating_sub(sh.rate() as u64));
            return None;
        }
        Some(due)
    }

    /// The program composed on the GPU: this frame goes in, the one before comes out
    /// (`Some`: the GPU's answer, a frame or none yet). `None` without a GPU, or when it
    /// failed this frame: then it is given up for the CPU.
    #[cfg(feature = "gpu")]
    fn compose_on_gpu(
        &mut self,
        sh: &Shared,
        rs: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        due: Instant,
    ) -> Option<Option<Composed>> {
        let (w, h) = (self.w, self.h);
        let g = self.gpu.as_mut()?;
        sh.comp.views_on_gpu.store(true, Ordering::Relaxed);
        // On a GPU of its own memory, the program is kept for receivers on this machine
        // only while they take it there (§E.27).
        g.share_program = sh.outs.program_out.wants_gpu_pictures();
        // Not read back while nothing here or elsewhere wants its samples in memory
        // (no receiver over the network or reading memory, no recording or stream, no
        // multiview): §E.27.
        let multiview_idle = sh.mv.multiview_out.lock_ok().is_none()
            && Instant::now() >= *sh.mv.multiview_wanted.lock_ok();
        // (An HDR program always: it is made HDR from its samples.)
        let wanted = sh.outs.program_out.samples_wanted() || sh.outs.program_hdr.is_some();
        // (Not only while it is shared there: with nothing taking it at all, a 2160p
        // program was read back each frame for nobody, 6-12 ms of the frame.)
        // The multiview takes its program tile shrunk on the GPU (`program_small_on_gpu`):
        // it needs none of it here either.
        g.gpu_only = !wanted;
        // An HDR program composed in HDR there goes out from its 16-bit picture: its
        // 8-bit one is read back only for the multiview (scaled here when the GPU can't
        // shrink it), else not at all. A frame too large for the 16-bit pass is
        // still read, to be made HDR here.
        g.hdr_skips_8bit = sh.outs.program_hdr.is_some() && multiview_idle;
        // Wanted only by receivers reading this machine's shared memory: read back
        // straight into it, not into this memory first (§E.26).
        // `IDN_SWITCHER_RING_READ=0`: into this memory as before (to compare).
        // Not while a recorder takes the program on the GPU: read into the ring on one
        // memory, the program is neither there nor in this memory for it.
        let ring_only = wanted
            && sh.outs.program_hdr.is_none()
            && multiview_idle
            && !sh.outs.program_out.samples_wanted_off_ring()
            && !sh.outs.program_out.gpu_taps_wanting()
            && self.ring_read;
        if ring_only != g.ring_only {
            idn_open_protocol::log::log(if ring_only {
                "switcher: the program read back straight into shared memory (only receivers on this machine want it in memory)"
            } else {
                "switcher: the program read back into this memory again"
            });
        }
        g.ring_only = ring_only;
        g.out_chroma = out_chroma_of(self.chroma);
        // An HDR program's 16-bit pass writes 4:2:0 (P016) when the output takes it
        // (§S.2a); its 8-bit pass stays 4:2:2, for the lifts and the CPU's HDR fallback.
        g.hdr_420 = self.chroma.1;
        // The program's own picture, whole at its size and without alpha (a file, an
        // opaque scene), with nothing on it: sent as it is, a frame late as the
        // compositor's are, the compositor's last frame read out first. Composed, a
        // 2160p scene went up and the program came back: 15 ms of the frame and
        // 50 MB of copies.
        // (Not for an HDR program: it is composed, to be composed in HDR too.)
        let direct = (bare(rs) && sh.outs.program_hdr.is_none())
            .then(|| rs.program.and_then(|i| inputs.get(&i)))
            .flatten()
            .and_then(|sl| sl.pics.latest.lock_ok().clone())
            .filter(|p| (p.width, p.height) == (w, h) && p.a.is_none() && !p.deferred());
        let mut f = recycled(&mut self.pool);
        let held_direct = &mut self.held_direct;
        let made = match direct {
            Some(p) => g.take_last(&mut f).map(|got| {
                let last = if got {
                    Some(Composed::Owned(f))
                } else {
                    held_direct.take()
                };
                *held_direct = Some(Composed::Shared(p));
                sh.clock
                    .gpu_parts
                    .iter()
                    .for_each(|t| t.store(0, Ordering::Relaxed));
                last
            }),
            None => {
                let views = sh.cams.views.lock_ok().clone();
                let scene = gpu_scene(rs, inputs, w, h, &self.black, &views, due);
                g.compose_next(&scene, &mut f).map(|ready| {
                    for (slot, ms) in sh
                        .clock
                        .gpu_parts
                        .iter()
                        .zip([g.timing.0, g.timing.1, g.timing.2])
                    {
                        slot.store((ms * 1000.0) as u64, Ordering::Relaxed);
                    }
                    // The first composed after direct ones: the last of those.
                    let last = held_direct.take();
                    if ready {
                        Some(Composed::Owned(f))
                    } else {
                        last
                    }
                })
            }
        };
        match made {
            Ok(out) => Some(out),
            // One frame's pictures too large for the GPU's buffers together: that frame
            // on the CPU, the GPU kept (off it for good), said once.
            Err(e) if e.starts_with(crate::TOO_LARGE) => {
                if !std::mem::replace(&mut self.said_too_large, true) {
                    idn_open_protocol::log::log(&format!(
                        "switcher: {e}; such frames composed on the CPU"
                    ));
                }
                // In the pipeline's order, as a direct picture is (the
                // GPU's last frame came out after this one): its last frame read out
                // now, this one composed on the CPU and held for the next.
                let mut last = recycled(&mut self.pool);
                let got = g.take_last(&mut last).unwrap_or(false);
                let prev = if got {
                    Some(Composed::Owned(last))
                } else {
                    held_direct.take()
                };
                *held_direct = Some(cpu_compose(
                    rs,
                    inputs,
                    w,
                    h,
                    &picker(inputs, &self.black, w, h, crate::frame::Sampling::S422),
                ));
                Some(prev)
            }
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "switcher: the GPU failed ({e}); compositing on the CPU"
                ));
                *sh.comp.compositor.lock_ok() = format!("CPU (the GPU failed: {e})");
                sh.outs.program_out.use_gpu(None);
                for o in sh.outs.mix_outs.lock_ok().values() {
                    o.use_gpu(None);
                }
                self.mixes.gpu.clear();
                sh.comp.gpu_filters.remove();
                // Inputs on that GPU too, as at a failed start: inputs opened from now
                // take none, and those open go on in memory (else after a lost device
                // every network input is black).
                *sh.comp.gpu_hand.lock_ok() = None;
                *sh.comp.gpu_seed.lock_ok() = Some(Err(format!("the GPU failed earlier: {e}")));
                for slot in sh.inputs.lock_ok().values() {
                    if let Some(i) = slot.link.input.lock_ok().as_ref() {
                        i.stop_using_gpu();
                    }
                }
                self.gpu = None;
                // (Its frame in the pipeline is lost; the sound held for it goes out with
                // the next frame's, `frame_sound`.)
                self.held_direct = None;
                // Virtual shots' workers make whole pictures again (they stayed small,
                // a frame in four, on the CPU's program).
                sh.comp.views_on_gpu.store(false, Ordering::Relaxed);
                None
            }
        }
    }

    /// This frame's share of the program's sound (and the mixes' and the monitor's),
    /// stamped `stamps`. Pipelined, the frame that came out is the last one: so is its
    /// sound, held a frame.
    fn frame_sound(
        &mut self,
        sh: &Shared,
        s: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        stamps: (i64, i64),
        pipelined: bool,
    ) -> FrameSound {
        let n =
            (sh.rate() as u64 * (self.k + 1) * self.den / self.num - self.samples_sent) as usize;
        self.samples_sent += n as u64;
        let Sound {
            channels,
            offset,
            mix_sound,
        } = self.sound.frame(sh, s, inputs, scene_defs, n, stamps);
        let audio = AudioBlock::new(sh.rate(), channels);
        let now = (stamps, offset);
        // Pipelined, the frame that came out is the last one: so is its sound.
        let (audio, stamps, offset, lost) = if pipelined {
            match self.held_audio.replace((audio, stamps.0, stamps.1, offset)) {
                Some((a, tc, ts, off)) => (Some(a), (tc, ts), off, None),
                None => (None, stamps, 0, None),
            }
        } else {
            // The pipeline given up (the GPU failed): the sound held for its lost frame
            // goes first, with its own stamps (a frame's sound was never sent).
            let lost = self
                .held_audio
                .take()
                .map(|(a, tc, ts, off)| (a, (tc, ts), off));
            (Some(audio), stamps, offset, lost)
        };
        FrameSound {
            n,
            audio,
            stamps,
            offset,
            now,
            mix_sound,
            lost,
        }
    }

    /// The preview output's frame (§S.25), when there is one: `n` samples of sound.
    fn send_preview(
        &mut self,
        sh: &Shared,
        s: &State,
        rs: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        n: usize,
    ) {
        if let Some(po) = &sh.outs.preview_out {
            // Its sound: the preview scene's loudest input's (§S.25).
            let sound = s
                .preview
                .and_then(|p| sound_of(p, scene_defs, inputs).first().map(|h| h.0));
            let pic = picker(
                inputs,
                &self.black,
                self.w,
                self.h,
                crate::frame::Sampling::S422,
            );
            self.preview.frame(po, sh, rs, inputs, &pic, n, sound);
        }
    }

    /// The multiview, about 15 times a second, while it's sent or looked at: a job for
    /// its thread with the program `out` at its tile's size and this frame's `usage`
    /// (its tally).
    fn send_multiview(
        &mut self,
        sh: &Shared,
        out: Option<&Composed>,
        s: &State,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        scene_defs: &Arc<BTreeMap<u32, Vec<crate::scene::Item>>>,
        usage: &Arc<Usage>,
    ) {
        let (w, h) = (self.w, self.h);
        // (As the multiview output's rate says.)
        let every = u64::from(multiview_every(sh.cfg.fps));
        let wanted = multiview_wanted(sh);
        if let Some(out) = out
            && wanted
            && self.k.is_multiple_of(every)
        {
            // The program at its tile's size: on the GPU, shrunk there and read back (the
            // whole 2160p program was read back every frame for it); else scaled
            // here (the multiview's thread gets no 4K picture to copy). (Its largest
            // program tile's; none: a small one, for the API's look at it.)
            let layout = layout_of(sh, inputs);
            let (tw, th) = layout
                .iter()
                .filter(|t| t.kind == crate::multiview::TileKind::Program)
                .map(|t| crate::multiview::picture_size(t.pixels()))
                .max_by_key(|(a, b)| a * b)
                .unwrap_or((w / 4, h / 4));
            let (tw, th) = (tw.max(2) & !1, th.max(1));
            #[allow(unused_mut)]
            let mut small = None;
            // (Read back on the multiview's thread: waited for here, it lengthened the
            // frame.)
            #[cfg(feature = "gpu")]
            if out.y().is_empty()
                && let Some(g) = self.gpu.as_mut()
                && let Some((pic, hand)) = g.program_small_on_gpu(tw, th)
            {
                small = Some(MultiviewProgram::OnGpu(pic, hand, (tw, th)));
            }
            if small.is_none() && !out.y().is_empty() {
                small = Some(MultiviewProgram::Here(out.fitted(tw, th)));
            }
            if let Some(program) = small {
                let _ = self.mv_jobs.try_send(MultiviewJob {
                    state: s.clone(),
                    inputs: inputs.clone(),
                    scenes: scene_defs.clone(),
                    usage: usage.clone(),
                    layout,
                    program: Some(program),
                    size: (w, h),
                });
            }
        }
    }

    /// The program's picture `out` sent (or recorded, or made HDR), stamped `stamps`, with
    /// its closed captions.
    fn send_program(&mut self, sh: &Shared, out: Composed, stamps: (i64, i64)) {
        let (w, h) = (self.w, self.h);
        // An HDR program composed on the GPU (P216, or P016 when written 4:2:0), taken
        // before the program's 8-bit planes borrow the GPU below.
        #[cfg(feature = "gpu")]
        let hdr_from_gpu = if sh.outs.program_hdr.is_some() {
            self.gpu.as_mut().and_then(|g| g.take_hdr())
        } else {
            None
        };
        #[cfg(not(feature = "gpu"))]
        let hdr_from_gpu: Option<(Vec<u16>, bool)> = None;
        // Composed on the GPU and still there: shared from there too (§E.27). Passed
        // through as it came: uploaded once, while a receiver here takes it on the GPU.
        // Left for the shared memory to read straight from the GPU's mapped memory.
        #[cfg(feature = "gpu")]
        let (on_gpu, ring) = match (&out, self.gpu.as_mut()) {
            (Composed::Owned(_), Some(g)) => {
                let g: &crate::gpu::Gpu = g;
                (g.program_on_gpu(), g.read_pending().then_some(g))
            }
            (Composed::Shared(p), Some(g)) if sh.outs.program_out.wants_gpu_pictures() => {
                (g.upload_program(p), None)
            }
            _ => (None, None),
        };
        // An HDR program's 8-bit planes stay 4:2:2 (made HDR from them on the CPU, when
        // they are): its own chroma is the HDR picture's, taken down in 16 bits.
        let hdr_420 = sh.outs.program_hdr.is_some().then_some(self.chroma.1);
        let want = if self.chroma.1 && hdr_420.is_none() {
            crate::frame::Sampling::S420
        } else {
            crate::frame::Sampling::S422
        };
        let (planes, sent) = program_planes(out, want, &mut self.pool, &mut self.shared_planes);
        // 4:2:0 where 4:2:2 is wanted: composed on the GPU without its samples read back
        // (none wanted them then), a receiver come since. That one frame isn't sent,
        // rather than sent as written. (4:2:2 where 4:2:0 is
        // wanted goes as it is: every receiver takes 4:2:2.)
        if sent == crate::frame::Sampling::S420 && want == crate::frame::Sampling::S422 {
            caption_next(sh, self.num, self.den);
            return;
        }
        note_sent(
            sh,
            match hdr_420 {
                Some(true) => crate::frame::Sampling::S420,
                Some(false) => crate::frame::Sampling::S422,
                None => sent,
            },
        );
        // The GPU's copy only where it is laid out as sent: a frame written in the other
        // chroma the frame before (pipelined), or a direct picture uploaded 4:2:2 and sent
        // 4:2:0, goes from memory.
        #[cfg(feature = "gpu")]
        let on_gpu = on_gpu.filter(|(_, at)| at[1].height as usize == sent.chroma_height(h));
        let mut f = planar(planes, w, h);
        f.layout = sent.fourcc();
        (f.timecode, f.timestamp) = (Some(stamps.0), Some(stamps.1));
        caption_next(sh, self.num, self.den);
        let hdr = (hdr_from_gpu, hdr_420 == Some(true));
        #[cfg(feature = "gpu")]
        send_program_picture(sh, f, (w, h), hdr, on_gpu, ring);
        #[cfg(not(feature = "gpu"))]
        send_program_picture(sh, f, (w, h), hdr);
    }

    /// The inputs' picture rates, once a second.
    fn note_input_rates(&mut self, inputs: &BTreeMap<u32, Arc<Slot>>) {
        if self.fps_at.elapsed() >= Duration::from_secs(1) {
            let secs = self.fps_at.elapsed().as_secs_f64();
            for (id, slot) in inputs {
                // (The pictures that came: not `pics.seq`, which redraws count too.)
                let seq = slot.status.arrived.load(Ordering::Relaxed);
                let before = self.fps_seq.insert(*id, seq).unwrap_or(seq);
                slot.status.fps.store(
                    ((seq - before) as f64 / secs * 100.0).round() as u32,
                    Ordering::Relaxed,
                );
            }
            self.fps_at = Instant::now();
        }
    }
}

/// Lanes an earlier run of this clock made (it restarted after a panic) dropped: this
/// run knows only its own, and an input left with one went on being mixed into the
/// program (and the monitor) for good. The Preview output's too:
/// a new run's preview follows only its own.
pub(super) fn drop_earlier_lanes(sh: &Shared) {
    for slot in sh.inputs.lock_ok().values() {
        *slot.sound.lane.lock_ok() = None;
        *slot.sound.monitor_lane.lock_ok() = None;
        *slot.sound.preview_lane.lock_ok() = None;
    }
}

/// The GPU compositor, made now (or taken as made at start), set up for the program;
/// `None` (compositing on the CPU) when it couldn't be made.
#[cfg(feature = "gpu")]
fn start_gpu(sh: &Shared) -> Option<crate::gpu::Gpu> {
    let made = sh
        .comp
        .gpu_made
        .lock_ok()
        .take()
        .unwrap_or_else(|| make_gpu(sh));
    match made {
        Ok(mut g) => {
            // An HDR program composed in its space on the GPU too (R.24, §S.34).
            if sh.outs.program_hdr.is_some() {
                g.set_hdr(sh.cfg.hdr);
            }
            // The program's pictures shared GPU to GPU with receivers on this machine
            // on the same GPU (the monitor, display outputs: §E.27).
            // (Not an HDR program: it is made HDR from its samples, in memory.)
            if sh.outs.program_hdr.is_none() {
                sh.outs.program_out.use_gpu(Some(g.hand_in()));
            }
            *sh.comp.compositor.lock_ok() = if gpu_pictures() {
                format!("GPU: {} (SpeedHQ in {:?})", g.name, g.precision())
            } else {
                format!("GPU: {} (SpeedHQ decoded on the CPU)", g.name)
            };
            Some(g)
        }
        Err(e) => {
            idn_open_protocol::log::log(&format!("switcher: compositing on the CPU ({e})"));
            *sh.comp.compositor.lock_ok() = format!("CPU ({e})");
            *sh.comp.gpu_hand.lock_ok() = None;
            None
        }
    }
}

/// The scene worker started for this run of the clock (one more after each restart): the
/// scene worker of an earlier run stops when it sees a later one (else each restart left
/// one more drawing).
fn spawn_scene_worker(sh: &Arc<Shared>, drawer: SceneDrawer) {
    let run = sh.clock.clock_runs.fetch_add(1, Ordering::Relaxed) + 1;
    let shared = Arc::downgrade(sh);
    if let Err(e) = std::thread::Builder::new()
        .name("idn-switcher-sc".into())
        .spawn(move || scene_worker(&shared, drawer, run))
    {
        idn_open_protocol::log::log(&format!("switcher: no thread for scenes ({e})"));
    }
}

/// The multiview drawn on a thread of its own: its tiles (each input's newest picture
/// scaled to its tile) took 30-140 ms of a 2160p frame on this one, the program's frames
/// late meanwhile. One waiting at most: one that comes while it draws goes.
fn spawn_multiview_worker(sh: &Arc<Shared>) -> std::sync::mpsc::SyncSender<MultiviewJob> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<MultiviewJob>(1);
    let shared = Arc::downgrade(sh);
    let _ = std::thread::Builder::new()
        .name("idn-switcher-mv".into())
        .spawn(move || multiview_worker(&shared, rx));
    tx
}

/// The compositor's picture regions made now for the largest picture it takes (the
/// program's size, with alpha), by composing one: made when a full-size picture first
/// came (a scene, a camera going from its tile to full size), about 300 MB at 2160p
/// held that frame for 110 ms.
#[cfg(feature = "gpu")]
fn warm_up(g: &mut crate::gpu::Gpu, w: usize, h: usize) {
    let mut keyed = Frame::black(w, h);
    keyed.a = Some(vec![255; w * h]);
    let layer = crate::gpu::Layer::fitted(Arc::new(keyed), w, h);
    let _ = g.compose(&crate::gpu::Scene {
        width: w,
        height: h,
        program: layer,
        transition: None,
        ftb: 0.0,
        pattern: None,
        stinger: None,
    });
}

/// Each bus's picture: its input's newest, fitted to the program (`w` × `h`) in chroma
/// `s` (§S.2a), or black (`black`, in that chroma).
fn picker<'a>(
    inputs: &'a BTreeMap<u32, Arc<Slot>>,
    black: &'a Arc<Frame>,
    w: usize,
    h: usize,
    s: crate::frame::Sampling,
) -> impl Fn(Option<u32>) -> Arc<Frame> + 'a {
    move |id: Option<u32>| -> Arc<Frame> {
        id.and_then(|i| inputs.get(&i))
            .and_then(|slot| fitted_as(slot, w, h, s))
            .unwrap_or_else(|| black.clone())
    }
}

/// This frame's stamps (timecode, timestamp): the tick's own time (`due`), not the moment
/// it is sent (`t0`), so that a late frame clock never shifts pictures against their sound.
fn frame_stamps(sh: &Shared, due: Instant, t0: Instant) -> (i64, i64) {
    let lag = (t0.saturating_duration_since(due).as_nanos() / 100) as i64;
    (
        sh.outs.program_out.timecode_now() - lag,
        idn_open_protocol::api::timestamp_now() - lag,
    )
}

/// The state moved on a frame (`dt` seconds): the transition, a stinger's cut, the mixes'
/// transitions, fade to black; changed state announced. This frame's copy of it.
fn advance_state(sh: &Shared, dt: f32) -> State {
    let mut s = sh.state.lock_ok();
    let mut moved = false;
    // A stinger runs for its clip's length.
    let stinger = match s.kind {
        Kind::Stinger(n) => stinger_of(&s, n),
        _ => None,
    };
    let duration = stinger.map_or(s.duration, |st| st.duration);
    if s.running {
        s.position += dt / duration.max(0.01);
        moved = true;
    }
    // A stinger's cut point (run or by T-bar): program and preview swap beneath it.
    if let Some(st) = stinger
        && !s.cut_done
        && s.position > 0.0
        && s.position * st.duration >= st.cut
    {
        let st = &mut *s;
        std::mem::swap(&mut st.program, &mut st.preview);
        st.cut_done = true;
        moved = true;
    }
    if s.running && s.position >= 1.0 {
        complete(&mut s);
    }
    for m in s.mixes.values_mut() {
        if m.running {
            m.position += dt / m.duration.max(0.01);
            if m.position >= 1.0 {
                complete_mix(m);
            }
            moved = true;
        }
    }
    // Scene layers fading in or out (§S.12): the state moves with them.
    if !sh.layers.layer_fades.lock_ok().is_empty() {
        moved = true;
    }
    let ftb_target = if s.ftb { 1.0 } else { 0.0 };
    if s.ftb_level != ftb_target {
        let step = dt / 1.0;
        s.ftb_level = if ftb_target > s.ftb_level {
            (s.ftb_level + step).min(1.0)
        } else {
            (s.ftb_level - step).max(0.0)
        };
        moved = true;
    }
    if moved {
        bump(&mut s, &sh.changed);
    }
    s.clone()
}

/// The buses as composed: a scene that passes one input through is that input (§S.12);
/// the state `s` keeps the scenes (tally, sound, triggers).
fn resolve_buses(
    s: &State,
    scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
    inputs: &BTreeMap<u32, Arc<Slot>>,
) -> State {
    let mut r = s.clone();
    r.program = resolve_bus(r.program, scene_defs, inputs);
    r.preview = resolve_bus(r.preview, scene_defs, inputs);
    for m in r.mixes.values_mut() {
        if m.follow {
            // The program's buses and transition, as they are this frame.
            (m.program, m.preview) = (r.program, r.preview);
            (m.kind, m.duration, m.position, m.running) =
                (r.kind, r.duration, r.position, r.running);
            continue;
        }
        m.program = resolve_bus(m.program, scene_defs, inputs);
        m.preview = resolve_bus(m.preview, scene_defs, inputs);
    }
    r
}

/// The frame's sound sent: to each mix (its own feed, or the program's) and the program,
/// stamped with its own time plus `offset`. The mixes with a feed of their own (in
/// `mix_sound`) are stamped with `fed`, this frame's stamps and offset (made now, as their
/// pictures are); without it they are left out: theirs went with this frame already.
fn send_audio(
    sh: &Shared,
    audio: Option<AudioBlock>,
    mix_sound: &BTreeMap<u32, AudioBlock>,
    stamps: (i64, i64),
    offset: i64,
    fed: Option<((i64, i64), i64)>,
) {
    if let Some(a) = audio {
        // The mixes carry the stream's sound too, or their own feed (§S.26).
        let outs: Vec<(u32, Arc<Output>)> = sh
            .outs
            .mix_outs
            .lock_ok()
            .iter()
            .map(|(id, o)| (*id, o.clone()))
            .collect();
        let opts = AudioOptions {
            timecode: Some(stamps.0 + offset),
            timestamp: Some(stamps.1 + offset),
            ..Default::default()
        };
        for (id, o) in &outs {
            let (block, opts) = match (mix_sound.get(id), fed) {
                (Some(own), Some((at, off))) => (
                    own.clone(),
                    AudioOptions {
                        timecode: Some(at.0 + off),
                        timestamp: Some(at.1 + off),
                        ..Default::default()
                    },
                ),
                (Some(_), None) => continue,
                (None, _) => (a.clone(), opts.clone()),
            };
            let _ = o.send_audio(block, opts);
        }
        let _ = sh.outs.program_out.send_audio(a, opts);
    }
}

/// The planes made from the program's last shared picture, with their chroma.
pub(super) type SharedPlanes = Option<(
    std::sync::Weak<Frame>,
    crate::frame::Sampling,
    Arc<Vec<Plane>>,
)>;

/// The GPU compositor's output chroma for this frame (§S.2a), from the mode and whether
/// the program output takes 4:2:0 as it is (`chroma`): 4:2:0 written as 4:2:0 then, else
/// written as 4:2:2 (the one up-conversion, made in the same pass and shared by all that
/// take the program). Read straight into shared memory too: its readers then all take
/// 4:2:0 (§E.16.4; else the feed is 4:2:2), and `read_into` writes the 4:2:0 layout.
#[cfg(feature = "gpu")]
pub(super) fn out_chroma_of(chroma: (crate::frame::Sampling, bool)) -> crate::gpu::OutChroma {
    use crate::gpu::OutChroma;
    match chroma {
        (crate::frame::Sampling::S422, _) => OutChroma::S422,
        (crate::frame::Sampling::S420, true) => OutChroma::S420,
        (crate::frame::Sampling::S420, false) => OutChroma::S420As422,
    }
}

/// The program's planes in chroma `want` (§S.2a), and the chroma they are in: a composed
/// frame's handed over (kept in `pool` to be used again); a shared picture's shared with it
/// (no copy) when it is laid out as `want`, else made once and kept in
/// `shared_planes` while it is shown. A frame of the other chroma is converted (on the CPU
/// path: a 4:2:2 composite averaged down to 4:2:0 once; on the GPU, a frame composed in
/// 4:2:0 the frame before an output came to need 4:2:2: written twice up; a direct
/// picture of the other chroma). A frame with no samples here (sizes only, read from the
/// GPU later) goes in its own chroma.
pub(super) fn program_planes(
    out: Composed,
    want: crate::frame::Sampling,
    pool: &mut Vec<Arc<Vec<Plane>>>,
    shared_planes: &mut SharedPlanes,
) -> (Arc<Vec<Plane>>, crate::frame::Sampling) {
    match out {
        Composed::Owned(f) => {
            let f = in_chroma(f, want);
            let sampling = f.sampling;
            (to_planes(f, pool), sampling)
        }
        Composed::Shared(f) => {
            // Passed through as it is: its own planes, shared.
            if let Some(p) = f.planes_shared(Some(want)) {
                return (p, want);
            }
            match &*shared_planes {
                // The same picture as last frame: the same planes.
                Some((last, s, p))
                    if *s == want && last.upgrade().is_some_and(|l| Arc::ptr_eq(&l, &f)) =>
                {
                    (p.clone(), *s)
                }
                _ => {
                    // Converted once, straight into the planes; a picture without
                    // its samples here made as a composed one is.
                    let (p, sampling) = match f.planes_copied(Some(want)) {
                        Some(p) => (Arc::new(p), want),
                        None => {
                            let pic = in_chroma((*f).clone(), want);
                            let sampling = pic.sampling;
                            (pic.into_shared_planes(), sampling)
                        }
                    };
                    *shared_planes = Some((Arc::downgrade(&f), sampling, p.clone()));
                    (p, sampling)
                }
            }
        }
    }
}

/// `f` in chroma `want`, where it has samples to convert; else as it is.
fn in_chroma(f: Frame, want: crate::frame::Sampling) -> Frame {
    // (A 4:2:0 picture as coefficients or on the GPU: its own rows for 4:2:0.)
    let f = if f.deferred() { f.pixels_as(want) } else { f };
    if f.sampling == want || !f.has_samples() {
        return f;
    }
    match want {
        crate::frame::Sampling::S420 => f.into_420(),
        crate::frame::Sampling::S422 => f.into_422(),
    }
}

/// Closed captions with this picture (§S.29), for the streams' encoders (a frame of
/// `num`/`den` per second).
fn caption_next(sh: &Shared, num: u64, den: u64) {
    let mut c = sh.captions.lock_ok();
    if c.on {
        let after = c.clear_after;
        let cc = c.captioner.next_frame(num as f64 / den as f64, after);
        sh.outs.program_out.caption_next(cc);
    }
}

/// The program's picture `f` (`size`) sent: an HDR program made HDR on its own thread
/// (from the GPU's 16-bit picture in `hdr`, P216 or P016 (`true`), when there is one) and
/// sent 4:2:0 when `hdr.1` says so; else sent from the GPU (`on_gpu`) or read back from it
/// (`ring`) where it is still there, or from memory.
fn send_program_picture(
    sh: &Shared,
    f: PlanarFrame,
    size: (usize, usize),
    (hdr_from_gpu, hdr_420): (Option<(Vec<u16>, bool)>, bool),
    #[cfg(feature = "gpu")] on_gpu: Option<(&wgpu::Buffer, [idn_open_protocol::gpu::PlaneAt; 3])>,
    #[cfg(feature = "gpu")] ring: Option<&crate::gpu::Gpu>,
) {
    let (w, h) = size;
    // An HDR program: made HDR and sent on its own thread (the frame clock never
    // waits for the conversion).
    if let Some(hdr) = &sh.outs.program_hdr {
        // Composed in HDR on the GPU: sent as it came back (P216 or P016), in the other
        // layout only for the frame after the feed changed (pipelined).
        if let Some((data, is_420)) = hdr_from_gpu {
            sh.comp.hdr_path.store(1, Ordering::Relaxed);
            hdr.send_hdr16(data, is_420, (w, h), (f.timecode, f.timestamp), hdr_420);
        } else {
            sh.comp.hdr_path.store(2, Ordering::Relaxed);
            #[cfg(feature = "gpu")]
            let f = match ring {
                Some(g) if f.planes.first().is_some_and(|p| p.data.is_empty()) => {
                    let mut f = f;
                    let mut planes: Vec<Plane> = (*f.planes).clone();
                    for p in &mut planes {
                        p.data = vec![0; p.width * p.height];
                    }
                    let mut bufs: Vec<&mut [u8]> =
                        planes.iter_mut().map(|p| &mut p.data[..]).collect();
                    g.read_into(&mut bufs);
                    f.planes = Arc::new(planes);
                    f
                }
                _ => f,
            };
            #[cfg(feature = "gpu")]
            let _ = on_gpu;
            hdr.send(f, hdr_420);
        }
    } else {
        // (A frame left on the GPU has planes with sizes only: sent so, or not at all.)
        #[cfg(feature = "gpu")]
        let _ = match (on_gpu, ring) {
            (Some((buffer, from)), Some(g)) => {
                sh.outs
                    .program_out
                    .send_planes_gpu_filled(f, buffer, &from, &mut |p| g.read_into(p))
            }
            (None, Some(g)) => sh
                .outs
                .program_out
                .send_planes_filled(f, &mut |p| g.read_into(p)),
            (on_gpu, None) => match on_gpu {
                Some((buffer, from)) if f.planes.first().is_some_and(|p| p.data.is_empty()) => {
                    sh.outs.program_out.send_planes_gpu_sizes(f, buffer, &from)
                }
                _ if f.planes.first().is_some_and(|p| p.data.is_empty()) => Ok(()),
                Some((buffer, from)) => sh.outs.program_out.send_planes_gpu(f, buffer, &from),
                None => sh.outs.program_out.send_planes(f),
            },
        };
        #[cfg(not(feature = "gpu"))]
        let _ = sh.outs.program_out.send_planes(f);
    }
}

/// How long the frame took (from `t0`, returned) and its parts noted: composing until
/// the sound (`t_compose`); the multiview (`t_mv` to `t_send`); the sends (the
/// preview's, the program's) and the rest.
fn note_frame_parts(
    sh: &Shared,
    t0: Instant,
    t_compose: Instant,
    t_mv: Instant,
    t_send: Instant,
) -> u64 {
    let took = t0.elapsed().as_micros() as u64;
    sh.clock.frame_us.store(took, Ordering::Relaxed);
    let us = |a: Instant, b: Instant| b.saturating_duration_since(a).as_micros() as u64;
    sh.clock.parts[0].store(us(t0, t_compose), Ordering::Relaxed);
    sh.clock.parts[1].store(us(t_mv, t_send), Ordering::Relaxed);
    sh.clock.parts[2].store(
        took.saturating_sub(us(t0, t_compose) + us(t_mv, t_send)),
        Ordering::Relaxed,
    );
    took
}

/// ISO recording: each tapped input's newest picture, stamped as this program frame
/// (`stamps`: its files line up with the program's), with its own sound since the last
/// frame (at its own rate, else the program's, `program_rate`).
pub(super) fn iso_frame(inputs: &BTreeMap<u32, Arc<Slot>>, stamps: (i64, i64), program_rate: u32) {
    for slot in inputs.values() {
        let mut iso = slot.rec.iso.lock_ok();
        if iso.is_empty() {
            continue;
        }
        let audio = std::mem::take(&mut *slot.rec.iso_audio.lock_ok());
        // No picture yet: the recording starts with the first one, and so does its sound
        // (kept until then, up to a second of older sound went with the first picture).
        let Some(pic) = slot.pics.latest.lock_ok().clone() else {
            continue;
        };
        let rate = match slot.rec.iso_rate.load(Ordering::Relaxed) {
            0 => program_rate,
            r => r,
        };
        // A tap that is behind skips the picture but not the sound: kept, it goes with
        // the next one (it went with the picture: gaps in the ISO's sound and drift),
        // up to 2 s.
        iso.retain_mut(|(_, tx, carry)| {
            let mut sound = std::mem::take(carry);
            if sound.len() < audio.len() {
                sound.resize(audio.len(), Vec::new());
            }
            for (c, a) in sound.iter_mut().zip(&audio) {
                c.extend_from_slice(a);
            }
            match tx.try_send((pic.clone(), sound, rate, stamps.0, stamps.1)) {
                Ok(()) => true,
                Err(std::sync::mpsc::TrySendError::Full((_, mut sound, ..))) => {
                    let most = rate as usize * 2;
                    for c in &mut sound {
                        let over = c.len().saturating_sub(most);
                        c.drain(..over);
                    }
                    *carry = sound;
                    true
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => false,
            }
        });
    }
}

/// The monitor's share of a frame (§S.24): `stream` is the stream's sound as it goes out
/// (`n` frames); `from` the inputs whose lanes feed the monitor now.
#[allow(clippy::too_many_arguments)]
pub(super) fn monitor_frame(
    sh: &Shared,
    s: &State,
    inputs: &BTreeMap<u32, Arc<Slot>>,
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
    stream: &[Vec<f32>],
    n: usize,
    from: &mut Vec<(u32, u32)>,
) {
    let m = &s.monitor;
    let mut out = sh.monitor.monitor_out.lock_ok();
    out.stream.add(stream);
    #[cfg(feature = "card")]
    let card = sh.monitor.monitor_card.lock_ok().as_ref().map(|c| c.lane());
    #[cfg(not(feature = "card"))]
    let card: Option<Arc<Lane>> = None;
    let listening = out.listened.is_some_and(|t| t.elapsed() < LISTEN_KEEP);
    let received = sh.monitor.monitor_net.receivers() > 0;
    let active = card.is_some()
        || listening
        || received
        || out.metered.is_some_and(|t| t.elapsed() < LISTEN_KEEP);
    // The inputs heard instead of the stream (nobody listening or looking: none, no lanes).
    let want: Vec<(u32, u32)> = if !active {
        Vec::new()
    } else if !m.solo.is_empty() {
        soloed(&m.solo, scenes, inputs)
    } else if m.preview {
        // The inputs the preview's scene carries the sound of (§S.12).
        s.preview
            .map(|p| {
                sound_of(p, scenes, inputs)
                    .into_iter()
                    .map(|h| h.0)
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    }
    .into_iter()
    .filter_map(|id| {
        let slot = inputs.get(&id)?;
        Some((id, sound_latency_ms(slot)))
    })
    .collect();
    follow(
        &sh.monitor.monitor_mixer,
        inputs,
        |sl| &sl.sound.monitor_lane,
        want,
        from,
    );
    if !active {
        out.monitor.add::<Vec<f32>>(&[]);
        return;
    }
    let solo_or_preview = !m.solo.is_empty() || m.preview;
    let mut ch: Vec<Vec<f32>> = if solo_or_preview {
        let mut buf = vec![0f32; n * 2];
        sh.monitor.monitor_mixer.fill(&mut buf);
        (0..2)
            .map(|c| buf.iter().skip(c).step_by(2).copied().collect())
            .collect()
    } else {
        stream.to_vec()
    };
    let g = if m.mute {
        0.0
    } else {
        10f32.powf(m.volume_db / 20.0)
    };
    for c in &mut ch {
        for v in c.iter_mut() {
            *v *= g;
        }
    }
    // (Shared from here: the monitor's network send copies nothing.)
    let ch = idn_open_protocol::api::Samples::share(ch);
    out.monitor.add(&ch);
    if let Some(lane) = card {
        lane.push(sh.rate(), &ch, &[(0, 0), (1, 1)]);
    }
    if received {
        // Stamped with the frame's due moment, as the program's sound is (at the send's
        // own moment its stamps stepped unevenly: 0.1 to 3.7 ms).
        let _ = sh.monitor.monitor_net.send_audio(
            AudioBlock::shared(sh.rate(), ch.clone()),
            AudioOptions {
                timestamp: idn_open_protocol::audio::block_due_said()
                    .map(idn_open_protocol::api::timestamp_at),
                ..AudioOptions::default()
            },
        );
    }
    if listening {
        for i in 0..n {
            for c in &ch {
                out.ring.push_back((c[i].clamp(-1.0, 1.0) * 32767.0) as i16);
            }
        }
        let extra = out.ring.len().saturating_sub(listen_ring(sh.rate()) * 2);
        out.ring.drain(..extra);
        out.end += n as u64;
        sh.monitor.monitor_ready.notify_all();
    }
}

/// A frame whose planes' memory is a set the library has finished with (none: new).
// (Used by the GPU path only.)
#[cfg_attr(not(feature = "gpu"), allow(dead_code))]
pub(super) fn recycled(pool: &mut Vec<Arc<Vec<Plane>>>) -> Frame {
    let mut f = Frame::empty();
    if let Some(i) = pool.iter().position(|p| Arc::strong_count(p) == 1)
        && let Ok(planes) = Arc::try_unwrap(pool.swap_remove(i))
    {
        let mut it = planes.into_iter().map(|p| p.data);
        let (y, cb, cr) = (
            it.next().unwrap_or_default(),
            it.next().unwrap_or_default(),
            it.next().unwrap_or_default(),
        );
        f.set_planes(y, cb, cr);
    }
    f
}

pub(super) fn planar(planes: Arc<Vec<Plane>>, w: usize, h: usize) -> PlanarFrame {
    PlanarFrame {
        layout: Fourcc::Shq2,
        width: w,
        height: h,
        planes,
        timestamp: None,
        timecode: None,
        audio: None,
        coded: None,
    }
}

pub(super) fn cpu_compose(
    s: &State,
    inputs: &BTreeMap<u32, Arc<Slot>>,
    w: usize,
    h: usize,
    pic: &dyn Fn(Option<u32>) -> Arc<Frame>,
) -> Composed {
    let program = pic(s.program);
    // A stinger's clip over the bus while it runs (§S.14).
    let stinger = clip_of(s)
        .and_then(|clip| inputs.get(&clip))
        .and_then(|sl| fitted(sl, w, h));
    let mixing = blending(s);
    // Nothing on it: the program's picture as it is (a cut copied the whole picture every
    // frame: 8 ms at 2160p).
    if !mixing && stinger.is_none() && s.ftb_level <= 0.0 {
        return Composed::Shared(program);
    }
    let mut out = if mixing {
        // A luma wipe by its pattern's picture (a mix while it has none).
        let pattern = match s.kind {
            Kind::Luma {
                pattern,
                soft,
                invert,
            } => inputs
                .get(&pattern)
                .and_then(|sl| fitted(sl, w, h))
                .map(|p| (p, soft, invert)),
            _ => None,
        };
        match pattern {
            Some((p, soft, invert)) => {
                compose::luma(&program, &pic(s.preview), &p, soft, invert, s.position)
            }
            None => compose::transition(&program, &pic(s.preview), s.kind, s.position),
        }
    } else {
        (*program).clone()
    };
    if let Some(clip) = &stinger {
        compose::key(&mut out, clip, 1.0);
    }
    compose::to_black(&mut out, s.ftb_level);
    Composed::Owned(out)
}

/// The frame for the GPU (§S.9 stage 3): the inputs' pictures as they arrived, placed.
#[cfg(feature = "gpu")]
pub(super) fn gpu_scene(
    s: &State,
    inputs: &BTreeMap<u32, Arc<Slot>>,
    w: usize,
    h: usize,
    black: &Arc<Frame>,
    views: &BTreeMap<u32, ViewRun>,
    at: Instant,
) -> crate::gpu::Scene {
    use crate::gpu::{Layer, Scene};
    // As it arrived, unless it is too large for the GPU: then fitted to the program here.
    let raw = |id: Option<u32>| {
        let slot = inputs.get(&id?)?;
        let pic = shown(slot)?;
        if crate::gpu::Gpu::fits(&pic) {
            Some(pic)
        } else {
            fitted(slot, w, h)
        }
    };
    // A virtual shot on a bus: its camera's picture as it arrived, cropped to the view at
    // this frame's time by the GPU (its worker cut and scaled a whole picture on the CPU
    // each frame: about three cores at 2160p).
    let shot = |id: Option<u32>| -> Option<Layer> {
        let slot = inputs.get(&id?)?;
        let Source::Virtual { input: cam, .. } = *slot.source() else {
            return None;
        };
        let pic = shown(inputs.get(&cam)?)?;
        if !crate::gpu::Gpu::fits(&pic) {
            return None;
        }
        let c = views
            .get(&slot.id)?
            .now_on(pic.width, pic.height, w, h, at)
            .crop(pic.width, pic.height, w, h);
        Some(Layer {
            pic,
            rect: (0, 0, w, h),
            crop: (c.0 as f32, c.1 as f32, c.2 as f32, c.3 as f32),
        })
    };
    let bus = |id: Option<u32>| {
        shot(id).unwrap_or_else(|| Layer::fitted(raw(id).unwrap_or_else(|| black.clone()), w, h))
    };
    let transition = blending(s).then(|| (bus(s.preview), s.kind, s.position));
    // A luma wipe's pattern; a stinger's clip while it runs (§S.14).
    let pattern = match s.kind {
        Kind::Luma { pattern, .. } => raw(Some(pattern)).map(|p| Layer::fitted(p, w, h)),
        _ => None,
    };
    let stinger = raw(clip_of(s)).map(|p| Layer::fitted(p, w, h));
    Scene {
        width: w,
        height: h,
        program: bus(s.program),
        transition,
        ftb: s.ftb_level,
        pattern,
        stinger,
    }
}

/// Nothing on the program but its picture: no preview blended in, no stinger's clip over
/// it, no fade to black.
#[cfg(feature = "gpu")]
pub(super) fn bare(s: &State) -> bool {
    !blending(s) && clip_of(s).is_none() && s.ftb_level <= 0.0
}

/// Whether the frame clock was asked to stay on this machine's own clock
/// (`IDN_SWITCHER_CLOCK=own`); otherwise it follows the site's time while that is usable.
/// Read once, at the start (`ClockParts::own_forced`).
pub(super) fn own_clock_asked() -> bool {
    idn_common::switches::value("IDN_SWITCHER_CLOCK").is_some_and(|v| v.trim() == "own")
}

/// The compositor's next frame whose making (`lead` before it) is still ahead of `now`:
/// (when the frame is due, when to make its picture, its number). `clock`: a frame of the
/// compositor's (the one it waits for now, or one before), the period and that frame's
/// number. Without the clock yet, a period on.
pub(super) fn next_frame(
    clock: Option<(Instant, Duration, u64)>,
    period: Duration,
    lead: Duration,
    now: Instant,
) -> (Instant, Instant, u64) {
    let Some((start, p, k)) = clock.filter(|(_, p, _)| !p.is_zero()) else {
        return (now + period, now + period, 0);
    };
    // The clock's own frame, while its making is still ahead (it was passed over: the
    // frame after it was the first made for).
    if now + lead < start {
        return (start, start - lead, k);
    }
    let since = (now + lead).saturating_duration_since(start).as_nanos() as u64;
    let n = since / p.as_nanos() as u64 + 1;
    let due = start + Duration::from_nanos(p.as_nanos() as u64 * n);
    (due, due - lead, k + n)
}

/// What the multiview's thread draws from: the state, the inputs, the scenes, what is in
/// use (its tally), the layout and the program at its tile's size, as the frame clock had
/// them.
pub(super) struct MultiviewJob {
    pub(super) state: State,
    pub(super) inputs: BTreeMap<u32, Arc<Slot>>,
    pub(super) scenes: Arc<BTreeMap<u32, Vec<crate::scene::Item>>>,
    /// The frame's usage: what is on air and on preview.
    pub(super) usage: Arc<Usage>,
    pub(super) layout: Vec<crate::multiview::TileSpec>,
    /// Taken by the multiview's thread (moved into its tile, not copied).
    program: Option<MultiviewProgram>,
    size: (usize, usize),
}

/// The multiview's program picture: here, or shrunk on the GPU and still to be read back
/// (its size).
enum MultiviewProgram {
    Here(Frame),
    #[cfg(feature = "gpu")]
    OnGpu(
        idn_open_protocol::gpu::GpuPicture,
        idn_open_protocol::gpu::GpuHandIn,
        (usize, usize),
    ),
}

/// Draws the multiview from each job (see `frame_clock`), until the switcher goes.
fn multiview_worker(
    shared: &std::sync::Weak<Shared>,
    jobs: std::sync::mpsc::Receiver<MultiviewJob>,
) {
    let mut mv_preview: Option<PreviewTile> = None;
    #[cfg(feature = "gpu")]
    let down = idn_open_protocol::gpu::ReadBuffers::default();
    // Shown for an empty bus: made again only for another size (a program-size picture
    // was made for every job, 15 a second).
    let mut black_kept: Option<Arc<Frame>> = None;
    while let Ok(mut job) = jobs.recv() {
        let Some(sh) = shared.upgrade() else { return };
        let (w, h) = job.size;
        let black = match black_kept.take() {
            Some(b) if (b.width, b.height) == (w, h) => b,
            _ => Arc::new(Frame::black(w, h)),
        };
        black_kept = Some(black.clone());
        let program = match job.program.take() {
            Some(MultiviewProgram::Here(f)) => f,
            #[cfg(feature = "gpu")]
            Some(MultiviewProgram::OnGpu(small, hand, (tw, th))) => {
                match crate::gpu::read_small(&small, &hand, tw, th, &down) {
                    Some(f) => f,
                    None => continue,
                }
            }
            None => continue,
        };
        let pic = |id: Option<u32>| -> Arc<Frame> {
            id.and_then(|i| job.inputs.get(&i))
                .and_then(|slot| fitted(slot, w, h))
                .unwrap_or_else(|| black.clone())
        };
        multiview_frame(&sh, &job, Arc::new(program), &pic, &mut mv_preview);
    }
}
