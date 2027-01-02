//! The switcher's frame clock: each frame waited for, the state moved on, what is to be heard
//! from it on said to the sound's own thread ([`TimedPlan`]), and its program composed (on the
//! GPU, or the CPU). What goes out with the frame is beside it: the pictures it [`send`]s and
//! the [`multiview`]'s job.

use super::*;

mod multiview;
mod send;
pub(super) use multiview::*;
pub(super) use send::*;

pub(super) fn frame_clock(sh: &Arc<Shared>) {
    let mut clock = Clock::start(sh);
    while !sh.stop.load(Ordering::Relaxed) {
        clock.tick(sh);
    }
}

/// How the frame clock's thread runs, for the state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Priority {
    /// As the machine's ordinary work: the CPU composes (whole pictures, on every core).
    Normal,
    /// Ahead of it, behind the sound.
    Raised,
    /// As ordinary work: the system doesn't let it ahead.
    Refused,
    /// As ordinary work: set so.
    Off,
}

impl Priority {
    /// What the thread is to be: `Raised` is to be asked for.
    fn wanted(set: bool, on_gpu: bool) -> Priority {
        match (set, on_gpu) {
            (false, _) => Priority::Off,
            (true, false) => Priority::Normal,
            (true, true) => Priority::Raised,
        }
    }

    /// As the state says it, from the number kept.
    pub(super) fn name(kept: u8) -> &'static str {
        match kept {
            k if k == Priority::Raised as u8 => "raised",
            k if k == Priority::Refused as u8 => "refused",
            k if k == Priority::Off as u8 => "off",
            _ => "normal",
        }
    }
}

/// The stamps (timecode, timestamp) of the picture that goes out this frame, whose own are
/// `now`. `pipelined`: the one that came out of the GPU is the last frame's, and so are its
/// stamps, kept in `held` a frame (the first has nothing before it). `left_out`: nothing
/// came out and nothing was begun, so those held stay for the frame still on the GPU.
fn picture_stamps(
    held: &mut Option<(i64, i64)>,
    now: (i64, i64),
    pipelined: bool,
    left_out: bool,
) -> (i64, i64) {
    if left_out {
        held.unwrap_or(now)
    } else if pipelined {
        held.replace(now).unwrap_or(now)
    } else {
        *held = None;
        now
    }
}

/// What the frame clock keeps from one frame to the next. Fields are dropped in the order
/// they are declared: listed here in the reverse of the order they were made, so they are
/// dropped as the loop's own variables were (the preview and mixes first, the GPU last).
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
    /// Pipelined: the last frame's stamps (timecode, timestamp), held for its picture.
    held_stamps: Option<(i64, i64)>,
    /// Shown for an empty bus (made once: 12 MB a frame at 2160p before, on the CPU path).
    black: Arc<Frame>,
    /// The same in 4:2:0, for the CPU compositor composing so (§S.2a).
    black_420: Arc<Frame>,
    /// The multiview's thread's jobs (see [`spawn_multiview_worker`]).
    mv_jobs: std::sync::mpsc::SyncSender<MultiviewJob>,
    /// Where pictures go that nothing holds any more ([`spawn_letting_go`]).
    gone: std::sync::mpsc::SyncSender<Gone>,
    /// The multiview's output that has been drawn for once (its first is always drawn).
    mv_drawn: std::sync::Weak<Output>,
    /// Draws the scenes of each frame, and the mixes' at their size (see [`Clock::start`]).
    scene_drawer: SceneDrawer,
    /// The scenes and shots drawn as part of the frames, and what the program shows while a
    /// scene isn't drawn yet.
    scenes: ClockScenes,
    on_program: OnProgram,
    /// The GPU compositor, if there is one (pipelined: each frame comes out a frame later).
    #[cfg(feature = "gpu")]
    gpu: Option<crate::gpu::Gpu>,
    /// What the program's sound and those beside it are made of, said each frame to the
    /// thread that makes them.
    timed: TimedPlan,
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
    /// What the program showed from the GPU as that failed.
    #[cfg(feature = "gpu")]
    after_loss: gpu_again::AfterLoss,
    /// The frame due next.
    k: u64,
    /// This turn left its frame out: the GPU was busy with the one before.
    left_out: bool,
    /// The last frame was the GPU's.
    pipelined: bool,
    /// Its frames go out in the turn they are composed in, not with the next
    /// ([`SwitcherConfig::same_frame`]): set at the start, for good.
    same_frame: bool,
    /// This turn's picture is this turn's frame, composed or passed through beside the GPU.
    came_now: bool,
    /// With `same_frame`: whether they do, or go out a turn late for now.
    #[cfg(feature = "gpu")]
    own_turn: crate::gpu::OwnTurn,
    /// The GPU wasn't done with the last turn's frame in that turn, as it was to be.
    #[cfg(feature = "gpu")]
    out_late: bool,
    /// How long a turn looks for the GPU to be done with the one before.
    #[cfg(feature = "gpu")]
    gpu_wait: Duration,
    /// This thread may run ahead of ordinary work (the setting), and what was last asked
    /// for it.
    raise: bool,
    asked: Option<Priority>,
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
        let timed = TimedPlan::new(sh.sound.timed.clone(), period);
        #[cfg(feature = "gpu")]
        let mut gpu = if sh.cfg.gpu { start_gpu(sh) } else { None };
        // Scenes drawn on the compositor's GPU when there is one (§S.12 stage 1e): those in
        // use here ([`ClockScenes`]) or by their own thread, a mix's at its size here (each
        // drawer's buffers grow only as it draws).
        #[allow(unused_mut)]
        let (mut scene_drawer, mut worker_drawer) =
            (SceneDrawer::default(), SceneDrawer::default());
        // (Nothing is read back here.)
        scene_drawer.keep_alpha = true;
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
        // How the program is mixed (§S.9): known before the first frame, as linear mixing is
        // tried now, and so before the shaders it needs are made below.
        #[cfg(feature = "gpu")]
        let composes = match gpu.as_mut() {
            Some(g) => {
                mixing_choice::begin(sh, g);
                true
            }
            None => false,
        };
        #[cfg(not(feature = "gpu"))]
        let composes = false;
        if !composes {
            let s = sh.state.lock_ok().clone();
            mixing_choice::without_gpu(sh, &s);
        }
        #[cfg(feature = "gpu")]
        if let Some(g) = gpu.as_mut() {
            let _ = g.warm_up(w, h);
            // What the driver took to compile the compositor's shaders is given back: freed,
            // it stayed with the process for good (the frame memory kept for reuse covers
            // it), 550 MB more than a start from the driver's shader cache on one GPU.
            idn_common::memory::trim();
        }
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
            left_out: false,
            pipelined: false,
            same_frame: sh.clock.same_frame,
            came_now: false,
            #[cfg(feature = "gpu")]
            own_turn: own_turn_of(&sh.cfg),
            #[cfg(feature = "gpu")]
            out_late: false,
            #[cfg(feature = "gpu")]
            gpu_wait: gpu_wait_of(&sh.cfg, period),
            raise: sh.cfg.picture_priority
                && idn_common::switches::on("IDN_SWITCHER_PICTURE_PRIORITY"),
            asked: None,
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
            #[cfg(feature = "gpu")]
            after_loss: gpu_again::AfterLoss::default(),
            timed,
            #[cfg(feature = "gpu")]
            gpu,
            scene_drawer,
            scenes: ClockScenes::new(
                sh.cfg.scenes_on_clock && idn_common::switches::on("IDN_SWITCHER_SCENES_ON_CLOCK"),
            ),
            on_program: OnProgram::default(),
            mv_jobs,
            gone: spawn_letting_go(),
            mv_drawn: std::sync::Weak::new(),
            black,
            black_420,
            held_stamps: None,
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

    /// One turn of the clock: waits for the frame due, says what is heard from it on, then
    /// composes and sends it, and notes how long that took.
    fn tick(&mut self, sh: &Arc<Shared>) {
        #[cfg(feature = "gpu")]
        if self.gpu.is_none() {
            self.gpu_again(sh);
        }
        self.set_priority(sh);
        let Some(due) = self.wait_for_frame(sh) else {
            return;
        };
        // Held up once the frame is due: before the wait, the wait would take it up.
        if let Some(s) = &mut self.stall {
            s.turn();
        }
        let (w, h) = (self.w, self.h);
        let t0 = Instant::now();
        let now = frame_stamps(sh, due, t0);
        let s = advance_state(sh, self.dt);
        let inputs = sh.inputs.lock_ok().clone();
        // This frame's pictures, picked here and nowhere else: one that comes from now on is
        // the next frame's, for all that is made below.
        #[allow(unused_mut)]
        let mut pics = Pictures::pick(&inputs, due, self.period);
        note_followers(sh, &pics);
        let scene_defs = effective_scenes(sh, due);
        let on_gpu = self.on_gpu() && self.scene_drawer.on_gpu();
        self.scenes.begin(sh, on_gpu);
        // What is in use and on air this frame, by the one rule: for the scenes drawn here, the
        // chroma choice, the multiview and tally, and kept for the virtual shots' workers.
        let usage = Arc::new(Usage::of(
            &s,
            &scene_defs,
            &facts_of(sh, &inputs),
            &UsageViews::now(sh, &inputs, self.scenes.shots_cut()),
        ));
        *sh.clock.usage.lock_ok() = usage.clone();
        // What the GPU will leave to the scenes' thread, and so what the program shows in this
        // frame; how late each picture is, and the sound with them. (Before the pictures are
        // made: the sound waits for this and for nothing else here. A scene that is waited for
        // is heard once it is seen.)
        #[cfg(feature = "gpu")]
        if on_gpu {
            let shown = (&*usage, &*scene_defs);
            self.scenes
                .foresee(shown, &pics, &self.scene_drawer, (w, h));
        }
        let there = |id: u32| inputs.contains_key(&id);
        let wait = (due, sh.cfg.scene_wait);
        let said = {
            let scenes = &self.scenes;
            let will = |id: u32| !scene_defs.contains_key(&id) || scenes.will_have(sh, id, &pics);
            let resolve = |bus| resolve_bus(bus, &scene_defs, &inputs);
            self.on_program.said(&s, resolve, there, will, wait)
        };
        let delays = self.delays_of(sh, &said, &scene_defs, &pics);
        *sh.clock.planned.lock_ok() = delays.planned();
        self.timed
            .plan(sh, &said, &inputs, &scene_defs, &delays, due);
        // The scenes and shots shown, on the GPU, for all that is made below; not while that is
        // busy with the frame before (this one is left out).
        #[cfg(feature = "gpu")]
        let look = Instant::now();
        #[cfg(feature = "gpu")]
        let behind = self.gpu.as_ref().map(|g| g.behind(self.gpu_wait));
        // (What is left of it for this frame, where that goes out in this turn.)
        #[cfg(feature = "gpu")]
        let wait_left = self.gpu_wait.saturating_sub(look.elapsed());
        #[cfg(feature = "gpu")]
        if on_gpu && behind == Some(Ok(false)) {
            let shown = (&*usage, &*scene_defs);
            let frame = (due, self.period);
            let drawer = &mut self.scene_drawer;
            self.scenes
                .draw(sh, shown, &mut pics, drawer, (w, h), frame);
        } else if on_gpu {
            self.scenes.left_out(&mut pics);
        }
        let (scenes, on_program) = (&self.scenes, &mut self.on_program);
        let has = |id: u32| !scene_defs.contains_key(&id) || scenes.has(sh, id, &pics);
        let rs = resolve_buses(&s, &scene_defs, &inputs, |r| {
            on_program.hold(r, s.program, there, has, wait);
        });
        // The compositor's chroma this frame (§S.2a), chosen before it is composed.
        let mode = choose_chroma(sh, &rs, &inputs, &usage);
        self.chroma = (mode, feed_420(sh, mode));
        let cpu_chroma = self.cpu_chroma(sh, mode);
        // On the GPU: this frame starts, the one before comes out.
        #[cfg(feature = "gpu")]
        let had_gpu = self.gpu.is_some();
        #[cfg(feature = "gpu")]
        let composed = self.compose_on_gpu(sh, &rs, &pics, due, behind, wait_left);
        #[cfg(feature = "gpu")]
        sh.clock.own_turn_late.store(
            self.same_frame && self.gpu.is_some() && self.own_turn.late(),
            Ordering::Relaxed,
        );
        #[cfg(feature = "gpu")]
        if had_gpu && self.gpu.is_none() {
            let until = due + sh.cfg.scene_wait;
            (self.after_loss).lost(&usage.on_air, &pics, until, gpu_again::on_gpu);
        }
        #[cfg(not(feature = "gpu"))]
        let composed: Option<Option<Composed>> = None;
        let stamps = self.stamps_of_picture(now, composed.is_some());
        // (The GPU has failed: nothing is made of pictures that went with it.)
        #[cfg(feature = "gpu")]
        let composed = composed.or_else(|| self.hold_after_loss(sh, &usage, &pics, due));
        note_sound_held(&delays, &inputs, self.dt * 1000.0);
        let t_compose = Instant::now();
        let out = match composed {
            Some(f) => f,
            None => Some(cpu_compose(
                &rs,
                &pics,
                w,
                h,
                &picker(&pics, self.black_of(cpu_chroma), w, h, cpu_chroma),
            )),
        };
        let t_mv = Instant::now();
        self.send_multiview(sh, out.as_ref(), &s, (&inputs, &pics), &scene_defs, &usage);
        let t_send = Instant::now();
        // The program, its planes moved (not copied) into a set the pool keeps for again.
        if let Some(out) = out {
            self.send_program(sh, out, stamps);
        }
        // What its receivers' threads take to read it, which is no part of the frame (0: none
        // does).
        #[cfg(feature = "gpu")]
        {
            let took = self.gpu.as_ref().and_then(|g| g.read_later_took());
            let us = took.map_or(0, |t| t.as_micros() as u64);
            sh.clock.read_apart.store(us, Ordering::Relaxed);
        }
        // The preview's picture goes to its own thread: whatever it waits for there (the GPU
        // too), no frame does. This frame's stamps, as the mixes'.
        self.send_preview(sh, &rs, &pics, now);
        // The mixes and the ISO taps are made from this frame's pictures: this frame's
        // stamps, not the held program's (a frame early on the GPU).
        self.mixes.frame(
            sh,
            &rs,
            &pics,
            &scene_defs,
            &mut self.scene_drawer,
            (due, now),
        );
        pics.no_more(self.mixes.over());
        iso_frame(&pics, now);
        tally(&inputs, &usage);
        // (With all its places taken, they are dropped here after all.)
        let gone = pics.over();
        if !gone.is_empty() {
            let _ = self.gone.try_send(gone);
        }
        let took = note_frame_parts(sh, t0, t_compose, t_mv, t_send);
        self.note_input_rates(&inputs);
        sh.clock
            .worst
            .lock_ok()
            .note(took, t0.saturating_duration_since(due).as_micros() as u64);
        // What this frame left over, for the reading of kept pictures: begun now, it is behind
        // all this frame had to do on the GPU.
        #[cfg(feature = "gpu")]
        {
            let went_up = Frame::gone_up();
            sh.comp.kept_on_gpu.left.turn(
                Instant::now(),
                Duration::from_micros(took),
                sh.clock.late.load(Ordering::Relaxed),
                self.gpu.is_some().then_some(went_up),
            );
        }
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

    /// The stamps (timecode, timestamp) of the picture that goes out this frame, whose own are
    /// `now`. Pipelined, the one that came out of the GPU is the last frame's, unless it came in
    /// its own turn: so are its stamps, held a frame ([`picture_stamps`]).
    fn stamps_of_picture(&mut self, now: (i64, i64), pipelined: bool) -> (i64, i64) {
        self.pipelined = pipelined;
        let of_last = pipelined && !self.came_now;
        picture_stamps(&mut self.held_stamps, now, of_last, self.left_out)
    }

    /// Whether the GPU composes the program.
    fn on_gpu(&self) -> bool {
        #[cfg(feature = "gpu")]
        return self.gpu.is_some();
        #[cfg(not(feature = "gpu"))]
        false
    }

    /// How late the pictures of the frame of `pics` are, in the state `s` as it is shown.
    fn delays_of(
        &self,
        sh: &Shared,
        s: &State,
        scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        pics: &Pictures,
    ) -> Delays {
        let leaves = leaves_after(self.pipelined, self.same_frame, self.period);
        let plain = |scene: u32| {
            let slot = pics.slot(scene);
            slot.is_some_and(|slot| slot.pics.filters.lock_ok().is_none())
        };
        let shows = |bus| resolve_with(bus, scene_defs, |id| pics.slot(id).is_some(), plain);
        let buses = [shows(s.program), shows(s.preview)];
        Delays::of(pics, leaves, buses, |id| {
            if scene_defs.contains_key(&id) {
                return if self.scenes.draws(id) {
                    MadeOf::ThisFrame
                } else if self.scenes.has(sh, id, pics) {
                    MadeOf::Before
                } else {
                    MadeOf::NotYet
                };
            }
            // A virtual shot: cut out of its camera's picture of the frame on the GPU, else by
            // its worker.
            let Some(slot) = pics.slot(id) else {
                return MadeOf::ThisFrame;
            };
            match slot.source() {
                Source::Virtual { input, .. } if !self.cuts_shot(slot, *input, pics) => {
                    MadeOf::Before
                }
                _ => MadeOf::ThisFrame,
            }
        })
    }

    /// Whether the virtual shot `slot` of input `camera` is cut out on the GPU as the program is
    /// composed.
    fn cuts_shot(&self, slot: &Slot, camera: u32, pics: &Pictures) -> bool {
        #[cfg(feature = "gpu")]
        if self.on_gpu() {
            let plain = slot.pics.filters.lock_ok().is_none();
            let pic = pics.picture(camera);
            return pic.is_none_or(|p| crate::gpu::Gpu::fits(&p))
                && (plain || self.scenes.cuts(slot.id));
        }
        let _ = (slot, camera, pics);
        false
    }

    /// This thread ahead of ordinary work while it only hands pictures to the GPU and on,
    /// back as it was when the CPU composes (asked for once each time that changes).
    fn set_priority(&mut self, sh: &Shared) {
        let wanted = Priority::wanted(self.raise, self.on_gpu());
        if self.asked == Some(wanted) {
            return;
        }
        let is = if wanted == Priority::Raised {
            if idn_common::rt::picture_thread() {
                Priority::Raised
            } else {
                Priority::Refused
            }
        } else {
            // (Never asked for: as the thread was made.)
            if self.asked.is_some() || sh.clock.frame_beat.restarts() > 0 {
                idn_common::rt::normal_this_thread();
            }
            wanted
        };
        self.asked = Some(wanted);
        sh.clock.priority.store(is as u8, Ordering::Relaxed);
    }

    /// The CPU compositor's chroma this frame (§S.2a): the mode's while there is no GPU
    /// compositor (its 4:2:0 composed so, as the GPU's is), 4:2:2 beside one (its frames
    /// too large for the GPU, the preview), and 4:2:2 for an HDR program (made HDR from the
    /// 4:2:2 composite, then taken down to 4:2:0 in 16 bits when it goes out so). Pictures
    /// are kept 4:2:0 where they come so (decoded SpeedHQ, decoded H.264 and HEVC) only
    /// then: composed in 4:2:0 on the CPU, none is made 4:2:2 first.
    fn cpu_chroma(&self, sh: &Shared, mode: crate::frame::Sampling) -> crate::frame::Sampling {
        let s = if !self.on_gpu() && sh.outs.program_hdr.is_none() {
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
        // What is followed, for the state, as soon as it changes.
        *sh.clock.source.lock_ok() = self.pacer.source_name();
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
            // (The sound goes on meanwhile, on its own thread, as last said.)
            return None;
        }
        Some(due)
    }

    /// The GPU failed earlier: tried again when it is time, on a thread of its own, and
    /// taken into use here, between two frames, once it has composed a picture. (The CPU
    /// composed until the switcher started again.) The frame it starts with comes out with
    /// the next, as at the start: a frame later.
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
            mut gpu,
            scenes,
            filters,
            tried,
        } = new;
        mixing_choice::again(sh, &mut gpu, tried);
        self.gpu_back = Some(gpu_label(&gpu, scenes.is_some()));
        // (A clock started again after a panic composes on this one.)
        *sh.comp.gpu_seed.lock_ok() = Some(Ok(gpu.seed()));
        // (The inputs' SpeedHQ is made there again from their next pictures on, and an input
        // that connects from now on keeps its pictures there.)
        *sh.comp.gpu_hand.lock_ok() = Some(gpu.hand_in());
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
        self.own_turn = own_turn_of(&sh.cfg);
        self.gpu = Some(gpu);
    }

    /// The program composed on the GPU: this frame goes in, the one before comes out
    /// (`Some`: the GPU's answer, a frame or none yet). `None` without a GPU, or when it
    /// failed this frame: then it is given up for the CPU. With the GPU still busy with
    /// the one before (`behind`, as it was asked before the frame's scenes were drawn), this
    /// frame is left out (`left_out`): the thread never waits for it. With `same_frame` this
    /// frame comes out itself (`came_now`), looked for up to `wait`, unless the GPU was late a
    /// short while ago ([`OwnTurn`](crate::gpu::OwnTurn)).
    #[cfg(feature = "gpu")]
    fn compose_on_gpu(
        &mut self,
        sh: &Shared,
        rs: &State,
        pics: &Pictures,
        due: Instant,
        behind: Option<Result<bool, String>>,
        wait: Duration,
    ) -> Option<Option<Composed>> {
        use crate::gpu::Came;
        let (w, h) = (self.w, self.h);
        (self.left_out, self.came_now) = (false, false);
        let out_late = std::mem::take(&mut self.out_late);
        let (g, behind) = (self.gpu.as_mut()?, behind?);
        if behind == Ok(true) {
            // (Late, as a frame the clock itself was late for: what watches the load goes
            // by that count.)
            self.left_out = true;
            self.own_turn.busy();
            sh.clock.late.fetch_add(1, Ordering::Relaxed);
            sh.clock.gpu_late.fetch_add(1, Ordering::Relaxed);
            mixing_choice::choose_mixing(sh, rs, g, true);
            return Some(None);
        }
        sh.comp.views_on_gpu.store(true, Ordering::Relaxed);
        // On its coded samples or in linear light (§S.9): never another while anyone sees it.
        mixing_choice::choose_mixing(sh, rs, g, out_late);
        let linear = mixing_choice::mixes_light(sh);
        mixing_choice::hdr_output(sh, g);
        let hdr = sh.outs.program_hdr.is_some();
        // Not read back while nothing here or elsewhere wants its samples in memory
        // (no receiver over the network or reading memory, no recording or stream, no
        // multiview): §E.27.
        let multiview_idle = sh.mv.multiview_out.lock_ok().is_none()
            && Instant::now() >= *sh.mv.multiview_wanted.lock_ok();
        // (An HDR program mixed on its coded samples always: where its 16-bit pass doesn't
        // run, it is made HDR from them.)
        // (And always once the GPU has failed: the output has no GPU then, and what would
        // take pictures there takes them from memory.)
        let in_memory = sh.comp.gpu_lost.load(Ordering::Relaxed);
        let taken_here = in_memory || sh.outs.program_out.samples_wanted();
        let wanted = match hdr {
            true => !linear,
            false => taken_here,
        };
        // On a GPU of its own memory, the program is kept for receivers on this machine
        // only while they take it there (§E.27); and an HDR program's 8-bit picture, which
        // isn't read back, for the multiview to shrink.
        g.share_program = match hdr {
            true => !multiview_idle,
            false => sh.outs.program_out.wants_gpu_pictures(),
        };
        // An HDR program stays on the GPU at 16 bits too, unless something takes its samples
        // here. (A recorder or a stream takes it there, with all its bits; an encoder that
        // can't has it read back on its own thread.) Mixed on its coded samples it takes a pass
        // more to be a picture there: only while something takes it so.
        g.hdr_gpu_only = !taken_here;
        g.hdr_on_gpu = hdr && !linear && sh.outs.program_out.wants_gpu_pictures();
        // One that nothing takes at all isn't read back either.
        g.hdr_unwanted = hdr && !sh.outs.program_out.pictures_taken();
        // (Not only while it is shared there: with nothing taking it at all, a 2160p
        // program was read back each frame for nobody, 6-12 ms of the frame.)
        // The multiview takes its program tile shrunk on the GPU (`program_small_on_gpu`):
        // it needs none of it here either.
        g.gpu_only = !wanted;
        // An HDR program composed in HDR there goes out from its 16-bit picture: its
        // 8-bit one is read back only for a multiview that can't have it shrunk there. A
        // frame too large for the 16-bit pass is still read, to be made HDR here.
        g.hdr_skips_8bit = hdr && eight_bits_stay(multiview_idle, g.small_without_samples());
        // Wanted only by receivers: each frame goes to them where the GPU wrote it, and is read
        // on their own threads, straight into shared memory where only that wants it (§E.26). On
        // this one, reading a 2160p program took longer than a frame, and one such receiver
        // halved the program. Not while a recorder or a stream takes samples (none of its
        // pictures may be passed over), nor while the multiview needs them here to scale.
        // `IDN_SWITCHER_RING_READ=0`: into this memory on this thread, to compare.
        let read_later = wanted
            && !in_memory
            && !hdr
            && eight_bits_stay(multiview_idle, g.small_without_samples())
            && !sh.outs.program_out.taps_want_samples()
            && self.ring_read;
        g.read_wait = self.period * READ_WAIT_FRAMES;
        if read_later != g.read_later {
            g.read_later_anew();
            idn_open_protocol::log::log(if read_later {
                "switcher: the program read back by its receivers' threads (only receivers want it in memory)"
            } else {
                "switcher: the program read back on the frame clock again, or not at all"
            });
        }
        g.read_later = read_later;
        g.out_chroma = out_chroma_of(self.chroma);
        // An HDR program's 16-bit pass writes 4:2:0 (P016) when the output takes it
        // (§S.2a); its 8-bit pass stays 4:2:2, for the lifts and the CPU's HDR fallback.
        g.hdr_420 = self.chroma.1;
        // The program's own picture, whole at its size and without alpha (a file, an
        // opaque scene), with nothing on it: sent as it is, a frame late as the
        // compositor's are, the compositor's last frame read out first. Composed, a
        // 2160p scene went up and the program came back: 15 ms of the frame and
        // 50 MB of copies.
        // (Not for an HDR program: it is composed, to be composed in HDR too. Nor, in linear
        // light, a picture of more bits or other colours than the program's: composed from
        // those, as it is in a transition.)
        let direct = (bare(rs) && !hdr)
            .then(|| rs.program.and_then(|i| pics.picture(i)))
            .flatten()
            .filter(|p| (p.width, p.height) == (w, h) && p.a.is_none() && !p.deferred())
            .filter(|p| !linear || p.original.is_none());
        let mut f = recycled(&mut self.pool);
        let held_direct = &mut self.held_direct;
        let own_turn = &mut self.own_turn;
        // (A picture passed through is always done in time.)
        let waits = g.waits() || held_direct.is_some();
        let passed = self.same_frame && direct.is_some() && own_turn.now(true, waits);
        let mut came = Came::This;
        let made = match direct {
            _ if behind.is_err() => behind.map(|_| None),
            Some(p) if passed => g.let_go(0, &mut f).map(|()| {
                *held_direct = None;
                sh.clock
                    .gpu_parts
                    .iter()
                    .for_each(|t| t.store(0, Ordering::Relaxed));
                Some(Composed::Shared(p))
            }),
            Some(p) => g.take_last(&mut f).map(|got| {
                came = Came::Before;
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
                let scene = gpu_scene(rs, pics, w, h, &self.black, &views, due);
                let out = if self.same_frame {
                    g.compose_now(&scene, &mut f, wait, own_turn, held_direct.is_some())
                } else {
                    let ready = g.compose_next(&scene, &mut f);
                    ready.map(|r| if r { Came::Before } else { Came::Nothing })
                };
                out.map(|out| {
                    came = out;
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
                    match out {
                        Came::Nothing => last,
                        Came::This | Came::Before => Some(Composed::Owned(f)),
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
        let too_large = matches!(&made, Err(e) if e.starts_with(crate::TOO_LARGE));
        sh.comp.too_large.store(too_large, Ordering::Relaxed);
        self.came_now = self.same_frame && came == Came::This;
        if self.same_frame && made.is_ok() && !own_turn.in_time() {
            // (Late as one left out is. One that is done but still goes out a turn late says
            // nothing of the load.)
            self.out_late = true;
            sh.clock.late.fetch_add(1, Ordering::Relaxed);
            sh.clock.gpu_late.fetch_add(1, Ordering::Relaxed);
        }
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
                    let other = if linear {
                        ", which mixes their coded samples: a transition looks different in them"
                    } else {
                        ""
                    };
                    idn_open_protocol::log::log(&format!(
                        "switcher: {e}; such frames composed on the CPU{other}"
                    ));
                }
                // (Counted in the state.)
                sh.comp.mixing.lock_ok().chooser.on_cpu_once();
                // In the pipeline's order, as a direct picture is (the
                // GPU's last frame came out after this one): its last frame read out
                // now, this one composed on the CPU and held for the next.
                let mut last = recycled(&mut self.pool);
                if self.same_frame && !own_turn.late() {
                    // (Its own turn's, as all are.)
                    let _ = g.let_go(0, &mut last);
                    let pic = picker(pics, &self.black, w, h, crate::frame::Sampling::S422);
                    return Some(Some(cpu_compose(rs, pics, w, h, &pic)));
                }
                self.came_now = false;
                let got = g.take_last(&mut last).unwrap_or(false);
                let prev = if got {
                    Some(Composed::Owned(last))
                } else {
                    held_direct.take()
                };
                *held_direct = Some(cpu_compose(
                    rs,
                    pics,
                    w,
                    h,
                    &picker(pics, &self.black, w, h, crate::frame::Sampling::S422),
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
                // (Coded from this frame on, on air or not: said in the state.)
                mixing_choice::gpu_failed(sh, rs);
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
                // (Its frame in the pipeline is lost.)
                self.held_direct = None;
                // Virtual shots' workers make whole pictures again (they stayed small,
                // a frame in four, on the CPU's program).
                sh.comp.views_on_gpu.store(false, Ordering::Relaxed);
                None
            }
        }
    }

    /// The CPU composes: whether it leaves this frame out (`Some(None)`), what the program shows
    /// having gone with the GPU ([`gpu_again::AfterLoss`]). `usage`: what is on air.
    #[cfg(feature = "gpu")]
    fn hold_after_loss(
        &mut self,
        sh: &Shared,
        usage: &Usage,
        pics: &Pictures,
        due: Instant,
    ) -> Option<Option<Composed>> {
        let holds = (self.after_loss).holds(&usage.on_air, pics, due, gpu_again::on_gpu);
        if holds {
            sh.clock.late.fetch_add(1, Ordering::Relaxed);
        }
        holds.then_some(None)
    }

    /// The inputs' picture rates, once a second.
    fn note_input_rates(&mut self, inputs: &BTreeMap<u32, Arc<Slot>>) {
        if self.fps_at.elapsed() >= Duration::from_secs(1) {
            let secs = self.fps_at.elapsed().as_secs_f64();
            for (id, slot) in inputs {
                // (The pictures that came: not their numbers, which redraws have too.)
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
            // (An HDR program's output gets it as the mixing is chosen, `mixing_choice`: not
            // while the CPU makes it HDR.)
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

/// A thread that drops the pictures a frame was the last to hold: a large one's memory, or its
/// buffer on the GPU, takes a moment to free.
fn spawn_letting_go() -> std::sync::mpsc::SyncSender<Gone> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<Gone>(8);
    let _ = std::thread::Builder::new()
        .name("idn-switcher-gone".into())
        .spawn(move || {
            while let Ok(gone) = rx.recv() {
                drop(gone);
            }
        });
    tx
}

/// Each bus's picture: its input's for this frame, fitted to the program (`w` × `h`) in
/// chroma `s` (§S.2a), or black (`black`, in that chroma).
pub(super) fn picker<'a>(
    pics: &'a Pictures,
    black: &'a Arc<Frame>,
    w: usize,
    h: usize,
    s: crate::frame::Sampling,
) -> impl Fn(Option<u32>) -> Arc<Frame> + 'a {
    move |id: Option<u32>| -> Arc<Frame> {
        id.and_then(|i| pics.get(i))
            .and_then(|p| fitted_as(p, w, h, s))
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

/// How many frames long a receiver's thread waits at most for the GPU to give it a program to
/// read: it is done with the program by then, and the other receivers wait behind that thread.
#[cfg(feature = "gpu")]
const READ_WAIT_FRAMES: u32 = 4;

/// The buses as composed: a scene that passes one input through is that input (§S.12);
/// the state `s` keeps the scenes (tally, sound, triggers). `held` is told the program's as they
/// are to be shown, before the mixes that follow it take them, and may hold them back
/// ([`OnProgram`]).
fn resolve_buses(
    s: &State,
    scene_defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
    inputs: &BTreeMap<u32, Arc<Slot>>,
    held: impl FnOnce(&mut State),
) -> State {
    let mut r = s.clone();
    r.program = resolve_bus(r.program, scene_defs, inputs);
    r.preview = resolve_bus(r.preview, scene_defs, inputs);
    held(&mut r);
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
/// 4:2:0 (§E.16.4; else the feed is 4:2:2), and it is read in the 4:2:0 layout.
#[cfg(feature = "gpu")]
pub(super) fn out_chroma_of(chroma: (crate::frame::Sampling, bool)) -> crate::gpu::OutChroma {
    use crate::gpu::OutChroma;
    match chroma {
        (crate::frame::Sampling::S422, _) => OutChroma::S422,
        (crate::frame::Sampling::S420, true) => OutChroma::S420,
        (crate::frame::Sampling::S420, false) => OutChroma::S420As422,
    }
}

/// How long the frame took (from `t0`, returned) and its parts noted: composing
/// (until `t_compose`); the multiview (`t_mv` to `t_send`); the sends (the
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
    pics: &Pictures,
    w: usize,
    h: usize,
    pic: &dyn Fn(Option<u32>) -> Arc<Frame>,
) -> Composed {
    let program = pic(s.program);
    // A stinger's clip over the bus while it runs (§S.14).
    let stinger = clip_of(s)
        .and_then(|clip| pics.get(clip))
        .and_then(|p| fitted(p, w, h));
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
            } => pics
                .get(pattern)
                .and_then(|p| fitted(p, w, h))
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
    pics: &Pictures,
    w: usize,
    h: usize,
    black: &Arc<Frame>,
    views: &BTreeMap<u32, ViewRun>,
    at: Instant,
) -> crate::gpu::Scene {
    use crate::gpu::{Layer, Scene};
    // As it arrived, unless it is too large for the GPU: then fitted to the program here.
    let raw = |id: Option<u32>| {
        let picked = pics.get(id?)?;
        let pic = picked.pic.clone()?;
        if crate::gpu::Gpu::fits(&pic) {
            Some(pic)
        } else {
            fitted(picked, w, h)
        }
    };
    // A virtual shot on a bus: its camera's picture as it arrived, cropped to the view at
    // this frame's time by the GPU (its worker cut and scaled a whole picture on the CPU
    // each frame: about three cores at 2160p). One with filters of its own as it was cut out
    // whole and filtered for this frame; its worker's picture, which has them too, where that
    // couldn't be.
    let shot = |id: Option<u32>| -> Option<Layer> {
        let slot = pics.slot(id?)?;
        let Source::Virtual { input: cam, .. } = *slot.source() else {
            return None;
        };
        if let Some(whole) = pics.whole_shot(slot.id) {
            return Some(Layer::fitted(whole.clone(), w, h));
        }
        if slot.pics.filters.lock_ok().is_some() {
            return None;
        }
        let pic = pics.picture(cam)?;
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

/// Whether a program composed on the GPU goes out without the extra frame: as `cfg` says, or
/// `IDN_SWITCHER_SAME_FRAME`. Asked once, at the start.
pub(super) fn same_frame_set(cfg: &SwitcherConfig) -> bool {
    cfg.same_frame || idn_common::switches::on("IDN_SWITCHER_SAME_FRAME")
}

/// When the program's frames go out in their own turn, and when a turn late, by `cfg`.
#[cfg(feature = "gpu")]
fn own_turn_of(cfg: &SwitcherConfig) -> crate::gpu::OwnTurn {
    crate::gpu::OwnTurn::new(cfg.same_frame_after, cfg.same_frame_after_most)
}

/// How long a turn looks for the GPU, frames being `period` apart ([`SwitcherConfig::gpu_wait`]).
#[cfg(feature = "gpu")]
pub(super) fn gpu_wait_of(cfg: &SwitcherConfig, period: Duration) -> Duration {
    cfg.gpu_wait.unwrap_or(period / 2).min(period)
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

/// Whether the multiview leaves the program's 8-bit samples on the GPU: it shows nothing now, or
/// has its tile shrunk there (`small_there`).
#[cfg(feature = "gpu")]
fn eight_bits_stay(multiview_idle: bool, small_there: bool) -> bool {
    multiview_idle || small_there
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The program's 8-bit samples are read back for the multiview only where the GPU can't give
    /// it its tile.
    #[cfg(feature = "gpu")]
    #[test]
    fn an_open_multiview_needs_no_samples_with_its_tile_from_the_gpu() {
        assert!(eight_bits_stay(true, false));
        assert!(eight_bits_stay(false, true));
        assert!(eight_bits_stay(true, true));
        assert!(!eight_bits_stay(false, false));
    }

    /// A frame left out keeps the stamps held for the one still on the GPU: that one goes
    /// out with its own when it comes, not with the left out one's.
    #[test]
    fn a_frame_left_out_moves_no_stamps() {
        let at = |k: i64| (k, 100 + k);
        let mut held = None;
        assert_eq!(picture_stamps(&mut held, at(1), true, false), at(1));
        assert_eq!(picture_stamps(&mut held, at(2), true, false), at(1));
        // The GPU is still busy with frame 2 for two turns.
        assert_eq!(picture_stamps(&mut held, at(3), true, true), at(2));
        assert_eq!(picture_stamps(&mut held, at(4), true, true), at(2));
        assert_eq!(picture_stamps(&mut held, at(5), true, false), at(2));
        assert_eq!(picture_stamps(&mut held, at(6), true, false), at(5));
        // The CPU composes: this frame's own, and nothing held after.
        assert_eq!(picture_stamps(&mut held, at(7), false, false), at(7));
        assert_eq!(held, None);
    }

    /// Without the extra frame each picture has its own turn's stamps. One the GPU was late with
    /// keeps its own and goes out the turn after; one overtaken takes its stamps with it.
    #[test]
    fn a_frame_out_in_its_own_turn_has_its_own_stamps() {
        let at = |k: i64| (k, 100 + k);
        let mut held = None;
        // (Out this turn: not the last one's.)
        assert_eq!(picture_stamps(&mut held, at(1), false, false), at(1));
        // Frame 2 isn't done in its turn (nothing goes out), then comes with frame 3's.
        picture_stamps(&mut held, at(2), true, false);
        assert_eq!(picture_stamps(&mut held, at(3), true, false), at(2));
        // Still busy with 3: 4 is left out, and 3 comes with 5's turn.
        assert_eq!(picture_stamps(&mut held, at(4), true, true), at(3));
        assert_eq!(picture_stamps(&mut held, at(5), true, false), at(3));
        // Quick again: 6 overtakes 5.
        assert_eq!(picture_stamps(&mut held, at(6), false, false), at(6));
        assert_eq!(held, None);
    }

    /// Ahead of ordinary work only while the GPU composes, and never when set off; the
    /// state's words for what became of it.
    #[test]
    fn the_priority_is_for_composing_on_the_gpu() {
        assert_eq!(Priority::wanted(true, true), Priority::Raised);
        assert_eq!(Priority::wanted(true, false), Priority::Normal);
        assert_eq!(Priority::wanted(false, true), Priority::Off);
        let names = [
            Priority::Normal,
            Priority::Raised,
            Priority::Refused,
            Priority::Off,
        ]
        .map(|p| Priority::name(p as u8));
        assert_eq!(names, ["normal", "raised", "refused", "off"]);
    }
}
