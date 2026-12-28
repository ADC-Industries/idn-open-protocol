//! The switcher's frame clock: each frame waited for, the state moved on, and its program
//! composed (on the GPU, or the CPU). What goes out with the frame is beside it: its
//! [`sound`], the pictures it [`send`]s, the [`multiview`]'s job and the [`monitor`]'s
//! sound.

use super::*;

mod monitor;
mod multiview;
mod send;
mod sound;
pub(super) use monitor::*;
pub(super) use multiview::*;
pub(super) use send::*;
pub(super) use sound::*;

pub(super) fn frame_clock(sh: &Arc<Shared>) {
    // (The program's sound is made here: its lanes' resampling, its noise suppression.)
    idn_common::rt::flush_denormals();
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
    /// The multiview's output that has been drawn for once (its first is always drawn).
    mv_drawn: std::sync::Weak<Output>,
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
    /// Sound lost to a stall of more than a second, said in the log now and then.
    lost_said: idn_open_protocol::log::Throttle,
    /// `IDN_CLOCK_CRASH_TEST` (read once: a lookup in the environment every block or frame
    /// otherwise).
    crash_test: bool,
    /// `IDN_LAB_STALL_FRAME_CLOCK` (tests): this thread held up on purpose.
    stall: Option<idn_common::lab_stall::Stall>,
    /// `IDN_SWITCHER_GPU_FAIL_TEST`, read once as `crash_test` is.
    #[cfg(feature = "gpu")]
    gpu_fail_test: bool,
    /// `IDN_SWITCHER_RING_READ`, read once as `crash_test` is.
    #[cfg(feature = "gpu")]
    ring_read: bool,
    /// A frame too large for the GPU has been said in the log (once a run of the clock).
    #[cfg(feature = "gpu")]
    said_too_large: bool,
    /// What the state says composites once the GPU, tried again, has given its first frame.
    #[cfg(feature = "gpu")]
    gpu_back: Option<String>,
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
        let stall = idn_common::lab_stall::Stall::from_env("IDN_LAB_STALL_FRAME_CLOCK");
        if let Some(s) = &stall {
            s.say("the switcher's frame clock");
        }
        #[cfg(feature = "gpu")]
        let ring_read = idn_common::switches::on("IDN_SWITCHER_RING_READ");
        #[cfg(feature = "gpu")]
        let gpu_fail_test = idn_common::switches::on("IDN_SWITCHER_GPU_FAIL_TEST");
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
            *sh.comp.compositor.lock_ok() = gpu_label(g, true);
        }
        // The preview output's pictures too, by a drawer of its thread's own, and encoded
        // there (`IDN_SWITCHER_GPU_PREVIEW=0`: on the CPU, to compare).
        #[allow(unused_mut)]
        let mut preview_drawer = SceneDrawer::default();
        #[cfg(feature = "gpu")]
        if let Some(po) = &sh.outs.preview_out {
            // (Not on one made after a failure: the outputs stay in memory then.)
            let on = idn_common::switches::on("IDN_SWITCHER_GPU_PREVIEW")
                && !idn_common::switches::on("IDN_SWITCHER_SCENES_CPU")
                && !sh.comp.gpu_lost.load(Ordering::Relaxed);
            let g = gpu.as_ref().filter(|_| on);
            po.use_gpu(g.map(|g| g.hand_in()));
            preview_drawer.gpu = g.map(|g| g.scene_drawer());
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
            let _ = g.warm_up(w, h);
            // What the driver took to compile the compositor's shaders is given back: freed,
            // it stayed with the process for good (the frame memory kept for reuse covers
            // it), 550 MB more than a start from the driver's shader cache on one GPU.
            idn_common::memory::trim();
        }
        let held_audio = None;
        #[cfg(feature = "gpu")]
        let held_direct = None;
        let (fps_at, fps_seq) = (Instant::now(), BTreeMap::<u32, u64>::new());
        let pool = Vec::new();
        let shared_planes = None;
        let chroma = (crate::frame::Sampling::S422, false);
        let mixes = Mixes::new();
        let preview = PreviewOut::new(sh, preview_drawer);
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
            stall,
            #[cfg(feature = "gpu")]
            gpu_fail_test,
            #[cfg(feature = "gpu")]
            ring_read,
            #[cfg(feature = "gpu")]
            said_too_large: false,
            #[cfg(feature = "gpu")]
            gpu_back: None,
            samples_sent,
            lost_said: idn_open_protocol::log::Throttle::new(Duration::from_secs(10)),
            sound,
            #[cfg(feature = "gpu")]
            gpu,
            scene_drawer,
            mv_jobs,
            mv_drawn: std::sync::Weak::new(),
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
        #[cfg(feature = "gpu")]
        if self.gpu.is_none() {
            self.gpu_again(sh);
        }
        let Some(due) = self.wait_for_frame(sh) else {
            return;
        };
        // Held up once the frame is due: before the wait, the wait would take it up.
        if let Some(s) = &mut self.stall {
            s.turn();
        }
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
        self.sound.note_pictures(&inputs);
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
            span,
            audio,
            stamps,
            offset,
            now,
            mix_sound,
            lost,
        } = self.frame_sound(sh, &s, &inputs, &scene_defs, stamps, pipelined);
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
        // The preview's picture goes to its own thread: whatever it waits for there (the GPU
        // too), no frame does. This frame's stamps, as the mixes'.
        self.send_preview(sh, &s, &rs, &inputs, &scene_defs, &span, now);
        // The mixes and the ISO taps are made from this frame's pictures: this frame's
        // stamps, not the held program's (a frame early on the GPU).
        self.mixes.frame(
            sh,
            &rs,
            &inputs,
            &scene_defs,
            &mut self.scene_drawer,
            (due, now),
        );
        iso_frame(&inputs, now, &span);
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
        let period = self.period;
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
            // (The sound isn't skipped: the next frame carries what these frames would
            // have, up to a second, [`Span::of`]. It was, and every stall left a gap in the
            // program's sound: 85 gaps of 40–146 ms in 30 s were seen.)
            return None;
        }
        Some(due)
    }

    /// The GPU failed earlier: tried again when it is time, on a thread of its own, and
    /// taken into use here, between two frames, once it has composed a picture. (The CPU
    /// composed until the switcher started again.) The frame it starts with comes out with
    /// the next, as at the start: a frame later, its sound with it, none lost.
    #[cfg(feature = "gpu")]
    fn gpu_again(&mut self, sh: &Arc<Shared>) {
        // (Never failed, only none at the start: nothing is due.)
        if !sh.comp.gpu_lost.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        let new = {
            let mut again = sh.comp.gpu_again.lock_ok();
            if again.due(now) {
                again.making(gpu_again::begin(sh));
            }
            match again.made(now) {
                Some(Ok(new)) => new,
                Some(Err(e)) => {
                    let wait = again.failed(now);
                    drop(again);
                    log_gpu_try(&format!("the GPU still fails ({e})"), wait);
                    return;
                }
                None => return,
            }
        };
        let NewGpu {
            gpu,
            scenes,
            filters,
        } = new;
        self.gpu_back = Some(gpu_label(&gpu, scenes.is_some()));
        // (A clock started again after a panic composes on this one.)
        *sh.comp.gpu_seed.lock_ok() = Some(Ok(gpu.seed()));
        sh.comp.gpu_filters.install(filters);
        if let Some((own, workers)) = scenes {
            self.scene_drawer.gpu = Some(own);
            // (The worker with the old one ends as it sees this one.)
            let drawer = SceneDrawer {
                gpu: Some(workers),
                ..SceneDrawer::default()
            };
            spawn_scene_worker(sh, drawer);
        }
        self.held_direct = None;
        self.gpu = Some(gpu);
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
        // (And always once the GPU has failed: the output has no GPU then, and what would
        // take pictures there takes them from memory.)
        let in_memory = sh.comp.gpu_lost.load(Ordering::Relaxed);
        let wanted =
            in_memory || sh.outs.program_out.samples_wanted() || sh.outs.program_hdr.is_some();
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
            && !in_memory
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
        // For trying the way back to the GPU (lab): one failure about 5 s in.
        let made = if self.gpu_fail_test && !in_memory && self.k >= 5 * self.num / self.den {
            Err("IDN_SWITCHER_GPU_FAIL_TEST: failed, as asked".into())
        } else {
            made
        };
        match made {
            Ok(out) => {
                // Tried again after a failure, and its first frame is here.
                if out.is_some()
                    && let Some(label) = self.gpu_back.take()
                {
                    idn_open_protocol::log::log(&format!(
                        "switcher: compositing on the GPU again ({label})"
                    ));
                    *sh.comp.compositor.lock_ok() = label;
                }
                Some(out)
            }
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
                sh.comp.gpu_lost.store(true, Ordering::Relaxed);
                let wait = sh.comp.gpu_again.lock_ok().failed(Instant::now());
                log_gpu_try(
                    &format!("the GPU failed ({e}); compositing on the CPU"),
                    wait,
                );
                self.gpu_back = None;
                *sh.comp.compositor.lock_ok() = format!("CPU (the GPU failed: {e})");
                sh.outs.program_out.use_gpu(None);
                for o in sh.outs.mix_outs.lock_ok().values() {
                    o.use_gpu(None);
                }
                self.mixes.gpu.clear();
                // (Not drawn on it by the frame clock either: a device that hangs held each
                // frame up for seconds.)
                self.scene_drawer.gpu = None;
                if let Some(o) = &sh.outs.preview_out {
                    o.use_gpu(None);
                }
                self.preview.gpu_gone();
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
            // (Nor on a GPU made after one failed: the outputs stay in memory then.)
            if sh.outs.program_hdr.is_none() && !sh.comp.gpu_lost.load(Ordering::Relaxed) {
                sh.outs.program_out.use_gpu(Some(g.hand_in()));
            }
            *sh.comp.compositor.lock_ok() = gpu_label(&g, false);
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

/// What became of the GPU, said in the log with the wait until it is tried again.
#[cfg(feature = "gpu")]
fn log_gpu_try(what: &str, wait: Option<Duration>) {
    let next = wait.map_or(String::new(), |w| {
        format!("; tried again in {} s", w.as_secs_f64().round())
    });
    idn_open_protocol::log::log(&format!("switcher: {what}{next}"));
}

/// The scene worker started for this run of the clock (one more after each restart, and
/// with a GPU made again after a failure): the scene worker of an earlier run stops when it
/// sees a later one (else each restart left one more drawing).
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
