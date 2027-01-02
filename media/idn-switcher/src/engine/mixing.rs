//! The independent mixes (§S.15) and scenes: drawn on the GPU (`SceneDrawer`) or the
//! CPU.

use super::*;

/// A mix's frame (§S.15): its program (with its transition) at its own size — a scene drawn
/// at that size (in `shows` already where it has filters or a picture delay of its own), any
/// other input fitted to it. On the GPU (one pass) for its program and
/// a mix or fade; a wipe's pictures fitted there and left there, for the mix's own thread to
/// read back and to make its transition, as it does all that the CPU makes ([`MixFrame`]):
/// the frame clock waits for no GPU and scales no picture here. (A mix that follows the
/// program: [`compose_following`].)
pub(super) fn compose_mix(
    m: &MixState,
    mut shows: MixShows<'_>,
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
    drawer: &mut SceneDrawer,
    views: &BTreeMap<u32, ViewRun>,
    (at, prog): (Instant, (usize, usize)),
) -> MixFrame {
    let mut drawn = std::mem::take(&mut shows.drawn);
    let (shows, pics) = (&shows, shows.pics);
    // A picture kept elsewhere too (an input's newest, a fitted one cached) is shared, not
    // copied: a still mix copied its whole program picture every frame.
    let own = |f: Arc<Frame>| match Arc::try_unwrap(f) {
        Ok(f) => Composed::Owned(f),
        Err(f) => Composed::Shared(f),
    };
    let (w, h) = (m.width, m.height);
    // Kept on the GPU, or read back on this thread (`IDN_SWITCHER_GPU_MIXES`).
    let keep = drawer.keep_mix;
    // What `id` shows: a scene drawn at the mix's size, or the input's picture.
    let mut source = |id: Option<u32>, drawer: &mut SceneDrawer| -> Option<Arc<Frame>> {
        let id = id?;
        if let Some(own) = shows.own(id) {
            return own;
        }
        if scenes.contains_key(&id) {
            // (One that covers its canvas is left on the GPU, to be drawn from there.)
            drawer.keep_scenes = keep;
            draw_scene(id, scenes, shows, w, h, 0, &mut drawn, drawer);
            drawer.keep_scenes = false;
            return drawn.get(&id).map(|d| d.pic.clone());
        }
        pics.picture(id)
    };
    let moving = m.position > 0.0 && m.kind != Kind::Cut;
    let program = source(m.program, drawer);
    let preview = if moving {
        source(m.preview, drawer)
    } else {
        None
    };
    // The filters still to be run on what a bus shows: on the mix's thread, and so all after them.
    let filters = |bus: Option<u32>| shows.filters(bus);
    let (pfilters, vfilters) = (filters(m.program), filters(m.preview.filter(|_| moving)));
    let ready = pfilters.is_none() && vfilters.is_none();
    let exact = |p: &Option<Arc<Frame>>| {
        p.as_ref()
            .is_some_and(|p| (p.width, p.height) == (w, h) && !p.deferred())
    };
    // A virtual shot, with the mix on the GPU: shaped as on the program, fitted to the mix.
    let gpu = drawer.on_gpu();
    let shot = |id: Option<u32>| shot_layer(id.filter(|_| gpu)?, pics, views, (at, prog));
    let (pshot, vshot) = (shot(m.program), if moving { shot(m.preview) } else { None });
    if !moving && ready && pshot.is_none() && exact(&program) {
        return MixFrame::Made(Composed::Shared(program.expect("checked")));
    }
    let lay = |s: &Option<MixLayer>, p: &Option<Arc<Frame>>, opacity: f32| MixLayer {
        opacity,
        ..s.clone().unwrap_or(MixLayer {
            pic: p.clone(),
            opacity,
            crop: None,
        })
    };
    let t = m.position.clamp(0.0, 1.0);
    let layers = match m.kind {
        _ if !ready => None,
        _ if !moving => Some(vec![lay(&pshot, &program, 1.0)]),
        Kind::Mix => Some(vec![lay(&pshot, &program, 1.0), lay(&vshot, &preview, t)]),
        Kind::Fade if t < 0.5 => Some(vec![lay(&pshot, &program, 1.0 - 2.0 * t)]),
        Kind::Fade => Some(vec![lay(&vshot, &preview, 2.0 * t - 1.0)]),
        _ => None,
    };
    if let Some(f) = layers.and_then(|l| drawer.layers(w, h, &l)) {
        return MixFrame::Made(own(f));
    }
    // The rest on the mix's thread: each bus's picture fitted on the GPU and left there for
    // it, else as it came (one at the mix's size and in this memory always).
    let bus = |s: Option<MixLayer>, p: Option<Arc<Frame>>, f, drawer: &mut SceneDrawer| {
        if let (Some(p), Some(f)) = (&p, f) {
            return BusPicture::ToFilter(p.clone(), f);
        }
        if s.is_some() || !exact(&p) {
            drawer.keep_mix = keep;
            if let Some(f) = drawer.layers(w, h, &[lay(&s, &p, 1.0)]) {
                return BusPicture::Cut(f);
            }
        }
        BusPicture::Whole(p)
    };
    let program = bus(pshot, program, pfilters, drawer);
    let preview = moving.then(|| bus(vshot, preview, vfilters, drawer));
    drawer.keep_mix = false;
    // A luma wipe by its pattern's picture (a mix while it has none).
    let pattern = match m.kind {
        Kind::Luma { pattern, .. } if moving => {
            source(Some(pattern), drawer).map(|p| match filters(Some(pattern)) {
                Some(f) => BusPicture::ToFilter(p, f),
                None => BusPicture::Whole(Some(p)),
            })
        }
        _ => None,
    };
    MixFrame::ToMake(FrameToMake {
        size: (w, h),
        // (Its own whole frame, not a part of the program's.)
        prog: (w, h),
        program,
        preview,
        pattern,
        kind: m.kind,
        position: m.position,
    })
}

/// The virtual shot `id` as a mix's layer on the GPU: its camera's picture as it arrived,
/// cropped there to the view at `at` as the program's is (its worker cut and scaled a
/// whole 4K picture on the CPU each frame for the mix), a picture of the program's shape
/// (`prog`). One with filters of its own as it was cut out and filtered for this frame.
/// `None` for any other input, for a camera's picture too large for the GPU, and for a shot
/// whose filters couldn't run there (its worker's picture is taken then).
fn shot_layer(
    id: u32,
    pics: &Pictures,
    views: &BTreeMap<u32, ViewRun>,
    (at, prog): (Instant, (usize, usize)),
) -> Option<MixLayer> {
    let slot = pics.slot(id)?;
    let Source::Virtual { input: cam, .. } = *slot.source() else {
        return None;
    };
    if let Some(whole) = pics.whole_shot(id) {
        return Some(MixLayer {
            pic: Some(whole.clone()),
            opacity: 1.0,
            crop: Some(((0.0, 0.0, 1.0, 1.0), prog)),
        });
    }
    if slot.pics.filters.lock_ok().is_some() {
        return None;
    }
    let pic = pics.picture(cam)?;
    #[cfg(feature = "gpu")]
    if !crate::gpu::Gpu::fits(&pic) {
        return None;
    }
    let c = views
        .get(&id)?
        .now_on(pic.width, pic.height, prog.0, prog.1, at)
        .crop(pic.width, pic.height, prog.0, prog.1);
    Some(MixLayer {
        pic: Some(pic),
        opacity: 1.0,
        crop: Some(((c.0 as f32, c.1 as f32, c.2 as f32, c.3 as f32), prog)),
    })
}

/// A mix's frame, from [`compose_mix`] or [`compose_following`].
pub(super) enum MixFrame {
    /// Drawn on the GPU, or an input's picture as it is.
    Made(Composed),
    /// Its pictures, to be made into the frame on the mix's own thread.
    ToMake(FrameToMake),
}

/// What a mix's frame is made from: the buses' pictures as they were at the frame's
/// moment, and the transition (the program's, for a mix that follows it). Made on the mix's
/// own thread ([`make`](Self::make)). (Scaled on the frame clock, a picture kept on the GPU read back
/// there too, each following mix took its time from the program's frame.)
pub(super) struct FrameToMake {
    /// The mix's size.
    size: (usize, usize),
    /// The program's, whose centre a mix that follows it shows; an independent mix's own.
    prog: (usize, usize),
    program: BusPicture,
    /// While a transition is under way.
    preview: Option<BusPicture>,
    /// A luma wipe's pattern, while it has a picture.
    pattern: Option<BusPicture>,
    kind: Kind,
    position: f32,
}

/// A bus's picture for a mix's frame.
enum BusPicture {
    /// As it came (`None`: black), the mix's part still to be cut from it.
    Whole(Option<Arc<Frame>>),
    /// At the mix's size, made on the GPU (and there still, or read back).
    Cut(Arc<Frame>),
    /// A scene drawn at the mix's size, its own filters still to be run on it.
    ToFilter(Arc<Frame>, Arc<FiltersToRun>),
}

/// A mix following the program (`follow`): each bus's picture at the program's size (a
/// scene in use is drawn there already; a pass-through input as it came), the centre of
/// the program's frame its shape takes cropped out and scaled to it, then the program's
/// transition between them. On the GPU a virtual shot is cropped there from its camera's
/// own picture, as on the program: its worker's picture is then only a small one, made now
/// and then. A frame without such a shot is made on the CPU, on the mix's own thread.
pub(super) fn compose_following(
    m: &MixState,
    pics: &Pictures,
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
    drawer: &mut SceneDrawer,
    views: &BTreeMap<u32, ViewRun>,
    (at, prog): (Instant, (usize, usize)),
) -> MixFrame {
    let (w, h) = (m.width, m.height);
    let keep = drawer.keep_mix;
    let mut drawn = BTreeMap::new();
    // What `id` shows: the input's picture (a scene's, drawn at the program's size; one not
    // drawn yet is drawn here).
    let mut source = |id: Option<u32>, drawer: &mut SceneDrawer| -> Option<Arc<Frame>> {
        let id = id?;
        let pic = pics.picture(id);
        let other = |p: &Arc<Frame>| (p.width, p.height) != prog && !own_picture(pics, id);
        if scenes.contains_key(&id) && pic.as_ref().is_none_or(other) {
            drawer.keep_scenes = keep;
            draw_scene(id, scenes, pics, prog.0, prog.1, 0, &mut drawn, drawer);
            drawer.keep_scenes = false;
            return drawn.get(&id).map(|d| d.pic.clone());
        }
        pic
    };
    // The centre of the program's frame in the mix's shape.
    let crop = as_f32(centre_crop(prog, (w, h)));
    let moving = m.position > 0.0 && m.kind != Kind::Cut;
    // The virtual shots on the buses, on the GPU: the same part of each cut out of what the
    // shot shows of its camera, filling the mix.
    let gpu = drawer.on_gpu();
    let shot = |id: Option<u32>| -> Option<MixLayer> {
        let mut l = shot_layer(id.filter(|_| gpu)?, pics, views, (at, prog))?;
        l.crop = l.crop.map(|((x0, y0, x1, y1), _)| {
            let (cw, ch) = (x1 - x0, y1 - y0);
            let (kx0, ky0, kx1, ky1) = crop;
            let part = (x0 + cw * kx0, y0 + ch * ky0, x0 + cw * kx1, y0 + ch * ky1);
            (part, (w, h))
        });
        Some(l)
    };
    let (pshot, vshot) = (shot(m.program), if moving { shot(m.preview) } else { None });
    // The other buses' pictures.
    let program = match pshot {
        None => source(m.program, drawer),
        Some(_) => None,
    };
    let preview = match vshot {
        None if moving => source(m.preview, drawer),
        _ => None,
    };
    if pshot.is_some() || vshot.is_some() {
        // In one pass there: at rest, a mix (a stinger too) or a fade; the other bus's
        // picture cut there as well (one of another size than the program's is scaled to
        // it first: on the mix's thread, below).
        let lay = |s: &Option<MixLayer>, p: &Option<Arc<Frame>>, opacity| match s {
            Some(l) => MixLayer {
                opacity,
                ..l.clone()
            },
            None => MixLayer {
                pic: p.clone(),
                opacity,
                crop: Some((crop, (w, h))),
            },
        };
        let fits = |p: &Option<Arc<Frame>>| p.as_ref().is_none_or(|p| (p.width, p.height) == prog);
        let t = m.position.clamp(0.0, 1.0);
        let layers = match m.kind {
            _ if !moving => Some(vec![lay(&pshot, &program, 1.0)]),
            Kind::Mix | Kind::Stinger(_) if fits(&program) && fits(&preview) => {
                Some(vec![lay(&pshot, &program, 1.0), lay(&vshot, &preview, t)])
            }
            Kind::Fade if t < 0.5 && fits(&program) => {
                Some(vec![lay(&pshot, &program, 1.0 - 2.0 * t)])
            }
            Kind::Fade if t >= 0.5 && fits(&preview) => {
                Some(vec![lay(&vshot, &preview, 2.0 * t - 1.0)])
            }
            _ => None,
        };
        if let Some(f) = layers.and_then(|l| drawer.layers(w, h, &l)) {
            return MixFrame::Made(match Arc::try_unwrap(f) {
                Ok(f) => Composed::Owned(f),
                Err(f) => Composed::Shared(f),
            });
        }
    }
    // Anything else is made on the mix's thread: a shot's picture cut on the GPU, and left
    // there for that thread to read back where mixes are kept there.
    let mut bus = |s: Option<MixLayer>, p: Option<Arc<Frame>>, id, drawer: &mut SceneDrawer| {
        drawer.keep_mix = keep;
        match s.and_then(|l| drawer.layers(w, h, &[l])) {
            Some(f) => BusPicture::Cut(f),
            // (The GPU given up meanwhile: a shot as its worker made it.)
            None => BusPicture::Whole(p.or_else(|| source(id, drawer))),
        }
    };
    let program = bus(pshot, program, m.program, drawer);
    let preview = moving.then(|| bus(vshot, preview, m.preview, drawer));
    drawer.keep_mix = false;
    let pattern = match m.kind {
        Kind::Luma { pattern, .. } if moving => {
            source(Some(pattern), drawer).map(|p| BusPicture::Whole(Some(p)))
        }
        _ => None,
    };
    MixFrame::ToMake(FrameToMake {
        size: (w, h),
        prog,
        program,
        preview,
        pattern,
        kind: m.kind,
        position: m.position,
    })
}

impl FrameToMake {
    /// The mix's size.
    pub(super) fn size(&self) -> (usize, usize) {
        self.size
    }

    /// The frame, on the CPU: each picture fitted to the program's size, the mix's part cut
    /// out and scaled to the mix, then the transition between them. A shot's picture still
    /// on the GPU is read back through `reads` (the mix's).
    pub(super) fn make(self, reads: &MixReads) -> Frame {
        let FrameToMake {
            size: (w, h),
            prog,
            program,
            preview,
            pattern,
            kind,
            position,
        } = self;
        #[cfg(not(feature = "gpu"))]
        let _ = reads;
        let crop = centre_crop(prog, (w, h));
        let cut = |p: &Frame| -> Frame {
            if (w, h) == prog {
                // All of it.
                p.fitted(w, h)
            } else if (p.width, p.height) == prog {
                p.scaled(crop, w, h)
            } else {
                p.fitted(prog.0, prog.1).scaled(crop, w, h)
            }
        };
        let bus = |b: BusPicture| -> Frame {
            match b {
                BusPicture::Whole(Some(p)) => cut(&p),
                BusPicture::Whole(None) => Frame::black(w, h),
                BusPicture::ToFilter(p, filters) => cut(&filters.run(&p)),
                #[cfg(feature = "gpu")]
                BusPicture::Cut(f) if f.gpu.is_some() => read_kept(&f, reads),
                BusPicture::Cut(f) => Arc::unwrap_or_clone(f),
            }
        };
        let program = bus(program);
        let Some(preview) = preview.map(bus) else {
            return program;
        };
        match kind {
            // (A mix while its pattern has no picture.)
            Kind::Luma { soft, invert, .. } => match pattern.map(bus) {
                Some(p) => compose::luma(&program, &preview, &p, soft, invert, position),
                None => compose::transition(&program, &preview, Kind::Mix, position),
            },
            // (A stinger's clip plays on the program; the follower mixes as a dissolve.)
            Kind::Stinger(_) => compose::transition(&program, &preview, Kind::Mix, position),
            kind => compose::transition(&program, &preview, kind, position),
        }
    }
}

/// A crop as the GPU's layers take it.
fn as_f32((x0, y0, x1, y1): (f64, f64, f64, f64)) -> (f32, f32, f32, f32) {
    (x0 as f32, y0 as f32, x1 as f32, y1 as f32)
}

/// The part of a `from`-shaped picture, as fractions (x0, y0, x1, y1), that is the
/// centre in `to`'s shape (all of it across one way, cut on the other).
pub(super) fn centre_crop(from: (usize, usize), to: (usize, usize)) -> (f64, f64, f64, f64) {
    let (fw, fh) = (from.0.max(1) as f64, from.1.max(1) as f64);
    let (tw, th) = (to.0.max(1) as f64, to.1.max(1) as f64);
    let (fa, ta) = (fw / fh, tw / th);
    if ta < fa {
        // Narrower: the full height, the middle part across.
        let part = ta / fa;
        ((1.0 - part) / 2.0, 0.0, (1.0 + part) / 2.0, 1.0)
    } else {
        let part = fa / ta;
        (0.0, (1.0 - part) / 2.0, 1.0, (1.0 + part) / 2.0)
    }
}

/// A scene as drawn: its picture, and the times of the inputs' pictures in it (the newest,
/// for one that is in it more than once).
pub(super) struct SceneMade {
    pub(super) pic: Arc<Frame>,
    pub(super) inside: Arc<Inside>,
    /// What its input shows of it, which is what a scene it is inside of shows: through its
    /// filters, and after its picture delay (`Some(None)`: nothing yet). `None`: not looked
    /// at yet.
    shown: Option<Option<WithTimes>>,
}

impl SceneMade {
    fn new(pic: Arc<Frame>, inside: Arc<Inside>) -> SceneMade {
        SceneMade {
            pic,
            inside,
            shown: None,
        }
    }

    /// One whose input shows this.
    pub(super) fn of_input(shown: Option<WithTimes>) -> SceneMade {
        let (pic, inside) = match &shown {
            Some((pic, inside)) => (pic.clone(), inside.clone().unwrap_or_default()),
            None => (Arc::new(Frame::empty()), Arc::default()),
        };
        SceneMade {
            pic,
            inside,
            shown: Some(shown),
        }
    }

    /// What input `id` shows of it, its filters run here if they weren't yet; not where
    /// nothing may be waited for (`now`).
    pub(super) fn shown(&mut self, id: u32, from: &dyn Shows, now: bool) -> Option<WithTimes> {
        if let Some(shown) = &self.shown {
            return shown.clone();
        }
        let chain = (from.slot(id))
            .filter(|_| !now)
            .and_then(|slot| Some((slot, slot.pics.filters.lock_ok().clone()?)))
            .filter(|(_, c)| !c.is_empty());
        let pic = match chain {
            Some((slot, c)) => {
                let f = filtered(slot, &c, &self.pic, from.at());
                Arc::new(f)
            }
            None => self.pic.clone(),
        };
        let shown = Some((pic, Some(self.inside.clone())));
        self.shown = Some(shown.clone());
        shown
    }
}

/// Draws scene `id` (if it is one) at `w` × `h`, the scenes inside it first, each once
/// (kept in `drawn`), and each shown in it as its own input shows it. Its inputs' pictures are
/// those `from` shows: a frame's own, those due by a frame to come, or the newest for what is
/// drawn beside the frames. (Not drawn: `drawer` may only draw on the GPU, and that didn't take
/// it: `refused`.)
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_scene(
    id: u32,
    defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
    from: &dyn Shows,
    w: usize,
    h: usize,
    depth: usize,
    drawn: &mut BTreeMap<u32, SceneMade>,
    drawer: &mut SceneDrawer,
) {
    if drawn.contains_key(&id) || depth > crate::scene::MAX_DEPTH {
        return;
    }
    let Some(items) = defs.get(&id) else { return };
    // One input passed through as it is (§S.12): its own picture is the scene's, fitted
    // where it shows as an input's is (a bus takes the input's itself; this is for what
    // reads the scene).
    if let Some(src) = crate::scene::pass_through(items)
        && !defs.contains_key(&src)
        && from.slot(src).is_some()
        && from
            .slot(id)
            .is_some_and(|sl| sl.pics.filters.lock_ok().is_none())
    {
        if let Some((pic, inside)) = from.made(src) {
            let inside = inside.unwrap_or_default();
            drawn.insert(id, SceneMade::new(pic, inside));
        }
        return;
    }
    // (On the frame clock, which waits for no filters: one with a picture of its own as it was
    // drawn for this frame.)
    let now = drawer.keep_alpha;
    for it in items.iter().filter(|i| i.visible) {
        if let crate::scene::ItemSource::Input(src) = it.source
            && src != id
        {
            if now
                && defs.contains_key(&src)
                && !drawn.contains_key(&src)
                && own_picture(from, src)
                && let Some(its) = from.made(src)
            {
                drawn.insert(src, SceneMade::of_input(Some(its)));
                continue;
            }
            draw_scene(src, defs, from, w, h, depth + 1, drawn, drawer);
        }
    }
    // (Each asked for once, with its times: one that comes meanwhile is not in it.)
    let (mut taken, mut inside) = (BTreeMap::<u32, Arc<Frame>>::new(), Inside::new());
    for it in items.iter().filter(|i| i.visible) {
        let crate::scene::ItemSource::Input(src) = it.source else {
            continue;
        };
        if taken.contains_key(&src) {
            continue;
        }
        let made = if defs.contains_key(&src) {
            let inner = drawn.get_mut(&src);
            inner.and_then(|d| d.shown(src, from, now))
        } else {
            from.made(src)
        };
        if let Some((pic, times)) = made {
            for (&input, &time) in times.iter().flat_map(|t| t.iter()) {
                let newest = inside.entry(input).or_insert(time);
                *newest = time.max(*newest);
            }
            taken.insert(src, pic);
        }
    }
    let pic = drawer.render(w, h, items, &|src| taken.get(&src).cloned());
    if !drawer.refused {
        let inside = Arc::new(inside);
        drawn.insert(id, SceneMade::new(pic, inside));
    }
}

/// The scenes in use (§S.12) drawn into their inputs' pictures, on a thread of their own:
/// on a bus, recorded on their own, delayed, a stinger's clip or a luma wipe's pattern;
/// nested scenes first, each once a frame (the multiview draws its scene tiles itself, at
/// their size). With a GPU the frame clock draws them itself ([`ClockScenes`]), and here are
/// only those too large for it, and all of them where that is set off. Drawn ahead
/// of each of the compositor's frames by as long as drawing takes (as a virtual shot's
/// worker): on the frame clock a 2160p scene's 27 ms (its sources up, the GPU, 33 MB back)
/// left too little of the period to compose the program (24 fps, frames late).
pub(super) fn scene_worker(shared: &std::sync::Weak<Shared>, mut drawer: SceneDrawer, run: u64) {
    let Some((w, h, period)) = shared.upgrade().map(|sh| {
        let (num, den) = (sh.cfg.fps.0.max(1) as u64, sh.cfg.fps.1.max(1) as u64);
        (
            sh.cfg.width,
            sh.cfg.height,
            Duration::from_nanos(1_000_000_000 * den / num),
        )
    }) else {
        return;
    };
    let mut making = Duration::ZERO;
    // (Read once: a lookup in the environment each frame otherwise.)
    let gpu_inputs = idn_common::switches::on("IDN_SWITCHER_GPU_INPUTS");
    loop {
        let Some(sh) = shared.upgrade() else {
            return;
        };
        if sh.stop.load(Ordering::Relaxed) || sh.clock.clock_runs.load(Ordering::Relaxed) != run {
            return;
        }
        // No scenes: nothing to draw, looked at again a few times a second rather than
        // each frame.
        if sh.layers.scenes.lock_ok().is_empty() {
            sh.clock.scenes_drawn.lock_ok().clear();
            drop(sh);
            std::thread::sleep(period.max(Duration::from_millis(100)));
            continue;
        }
        let clock = *sh.clock.frame_clock.lock_ok();
        let (due, wake, _) = next_frame(clock, period, lead_for(making, period), Instant::now());
        drop(sh);
        std::thread::sleep(wake.saturating_duration_since(Instant::now()));
        let Some(sh) = shared.upgrade() else {
            return;
        };
        // (Looked at again after the sleep: a later run of the clock may have started
        // meanwhile, its own worker drawing.)
        if sh.clock.clock_runs.load(Ordering::Relaxed) != run {
            return;
        }
        let left = sh.clock.scenes_left.lock_ok().clone();
        let none_left = left.as_ref().is_some_and(|l| l.is_empty());
        let defs = effective_scenes(&sh, due);
        if none_left || defs.is_empty() {
            continue;
        }
        let t0 = Instant::now();
        let inputs = sh.inputs.lock_ok().clone();
        // What to draw by the usage's rule, with the state as it is now: this
        // draws ahead of the frame, and the last frame's usage could miss a cut made since.
        let mut roots = {
            let s = sh.state.lock_ok().clone();
            drawn_scenes_of(&s, &defs, &facts_of(&sh, &inputs))
        };
        roots.retain(|id| defs.contains_key(id));
        no_longer_drawn(
            &sh,
            &in_order(Some(&roots), &Default::default(), &defs, &|_| None),
        );
        if let Some(left) = &left {
            roots.retain(|id| left.contains(id));
        }
        let mut drawn: BTreeMap<u32, SceneMade> = BTreeMap::new();
        drawer.timing = [0.0; 3];
        // In 4:2:0 on the CPU while the CPU compositor composes so (§S.2a): drawn in 4:2:2,
        // each scene was averaged down again by the compositor.
        drawer.sampling = if sh.comp.chroma.lock_ok().keep_420 {
            crate::frame::Sampling::S420
        } else {
            crate::frame::Sampling::S422
        };
        let on_gpu = sh.comp.views_on_gpu.load(Ordering::Relaxed) && gpu_inputs;
        let from = Ahead {
            inputs: &inputs,
            frame: (due, period),
        };
        // (Those inside others first; each is in the next as its input shows it.)
        for make in in_order(Some(&roots), &Default::default(), &defs, &|_| None) {
            let Make::Scene(id) = make else { continue };
            let Some(slot) = inputs.get(&id) else {
                continue;
            };
            // (One inside another that the frame clock draws itself is its own there; with a
            // picture delay, what it had drawn of it by then.)
            let mine = roots.contains(&id) || left.is_none();
            if !mine && !hold_of(slot).is_zero() {
                drawn.insert(id, SceneMade::of_input(from.made(id)));
                continue;
            }
            // Left on the GPU while the compositor takes them there, but not one whose
            // pictures are kept for a delay input (each would hold a buffer there).
            drawer.keep_scenes = on_gpu && !slot.pics.store.lock_ok().is_asked();
            draw_scene(id, &defs, &from, w, h, 0, &mut drawn, &mut drawer);
            if !mine {
                continue;
            }
            let Some(made) = drawn.remove(&id) else {
                continue;
            };
            let first = !sh.clock.scenes_drawn.lock_ok().contains_key(&id);
            if first {
                slot.pics.store.lock_ok().anew(&mut Gone::new());
            }
            let inside = made.inside.clone();
            let shown = store_for(slot, made.pic, (due, period), Some(made.inside));
            let shown = match hold_of(slot).is_zero() {
                true => Some((shown, Some(inside))),
                false => from.made(id),
            };
            drawn.insert(id, SceneMade::of_input(shown));
            if first {
                note_first(&sh, slot, due);
            }
        }
        if left.is_none() {
            for (slot, ms) in sh.clock.scene_parts.iter().zip(drawer.timing) {
                slot.store((ms * 1000.0) as u64, Ordering::Relaxed);
            }
        }
        // (Not of a run that is over: the GPU made since draws them.)
        if let Some(e) = drawer.failed.take()
            && sh.clock.clock_runs.load(Ordering::Relaxed) == run
        {
            scenes_failed(&sh, &e);
        }
        making = (making * 3 + t0.elapsed()) / 4;
    }
}

/// The state says that scenes are drawn on the CPU from now on: the GPU failed them (`e`).
pub(super) fn scenes_failed(sh: &Shared, e: &str) {
    let mut c = sh.comp.compositor.lock_ok();
    if let Some(at) = c.find(" · scenes on the") {
        c.truncate(at);
    }
    c.push_str(&format!(" · scenes on the CPU (the GPU failed: {e})"));
}

/// Two pictures of one size mixed, `w` of `b` (0–256), their alpha too (a slideshow's
/// fade: unlike a bus's mix, which drops it), in `a`'s chroma layout.
pub(super) fn mix_frames(a: &Frame, b: &Frame, w: u32) -> Frame {
    // (`b` taken to `a`'s chroma when it differs: zipped as they were, the shorter plane
    // cut the other short; and the result was said 4:2:2 whatever it was.)
    let converted;
    let b = if b.sampling == a.sampling {
        b
    } else {
        converted = b.clone().into_sampling(a.sampling);
        &converted
    };
    let lerp = |x: &[u8], y: &[u8]| -> Vec<u8> {
        x.iter()
            .zip(y)
            .map(|(&p, &q)| ((p as u32 * (256 - w) + q as u32 * w + 128) >> 8) as u8)
            .collect()
    };
    let a_plane = match (&a.a, &b.a) {
        (None, None) => None,
        (x, y) => {
            let full = vec![255u8; a.width * a.height];
            Some(lerp(
                x.as_deref().unwrap_or(&full),
                y.as_deref().unwrap_or(&full),
            ))
        }
    };
    let (y, cb, cr) = (
        lerp(a.y(), b.y()),
        lerp(a.cb(), b.cb()),
        lerp(a.cr(), b.cr()),
    );
    let mut f = Frame::from_planes(a.width, a.height, a.sampling, y, cb, cr);
    f.a = a_plane;
    f
}

impl SceneDrawer {
    /// Whether it draws on the GPU.
    pub(super) fn on_gpu(&self) -> bool {
        #[cfg(feature = "gpu")]
        return self.gpu.is_some();
        #[cfg(not(feature = "gpu"))]
        false
    }

    pub(super) fn render(
        &mut self,
        w: usize,
        h: usize,
        items: &[crate::scene::Item],
        pic: &dyn Fn(u32) -> Option<Arc<Frame>>,
    ) -> Arc<Frame> {
        // Covered all over: no alpha (a quarter less to read back, and the program can be
        // the scene's picture as it is).
        let opaque = crate::scene::opaque(items, pic);
        #[cfg(feature = "gpu")]
        if let Some(g) = self.gpu.as_mut() {
            let keep =
                std::mem::take(&mut self.keep) || (self.keep_scenes && (opaque || self.keep_alpha));
            // The GPU's scenes read 4:2:2: a 4:2:0 picture (kept so on the CPU after the
            // compositor's GPU failed, §S.2a) goes up first, else its chroma rows were
            // read twice as far apart.
            let pic422 = |k: u32| {
                pic(k).map(|p| {
                    if p.sampling == crate::frame::Sampling::S420 {
                        Arc::new((*p).clone().into_422())
                    } else {
                        p
                    }
                })
            };
            match g.render(w, h, items, &pic422, opaque, keep) {
                Ok(f) => {
                    for (t, ms) in self
                        .timing
                        .iter_mut()
                        .zip([g.timing.0, g.timing.1, g.timing.2])
                    {
                        *t += ms;
                    }
                    // In the chroma the compositor takes (a picture kept on the GPU is
                    // only kept there while the GPU composes, in 4:2:2).
                    if self.sampling == crate::frame::Sampling::S420 && f.has_samples() {
                        return Arc::new(Arc::unwrap_or_clone(f).into_420());
                    }
                    return f;
                }
                // Too large for the GPU's buffers: this scene on the CPU, the GPU kept (a bug
                // run).
                Err(e) if e.starts_with(crate::TOO_LARGE) => {}
                Err(e) => {
                    idn_open_protocol::log::log(&format!(
                        "switcher: scenes drawn on the CPU from now ({e})"
                    ));
                    self.gpu = None;
                    self.failed = Some(e);
                }
            }
        }
        // (Whoever asks goes on without it.)
        if self.gpu_only {
            self.refused = true;
            return Arc::new(Frame::black(2, 2));
        }
        let mut f = crate::scene::render_as(w, h, items, pic, self.sampling);
        if opaque {
            f.a = None;
        }
        Arc::new(f)
    }

    /// Pictures over black at `w` × `h`, each fitted (aspect kept) at its opacity, in one
    /// pass on the GPU, without alpha; `None` without the GPU. A mix's dissolve and fade
    /// as `compose::transition` makes them (to within a step of rounding).
    pub(super) fn layers(&mut self, w: usize, h: usize, layers: &[MixLayer]) -> Option<Arc<Frame>> {
        #[cfg(feature = "gpu")]
        if self.gpu.is_some() {
            use crate::scene::{Item, ItemSource};
            use idn_open_protocol::scale::Letterbox;
            let mut items = vec![Item::default()];
            let mut pics: Vec<Arc<Frame>> = Vec::new();
            for l in layers {
                let Some(p) = &l.pic else { continue };
                let (crop, (pw, ph)) = l
                    .crop
                    .unwrap_or(((0.0, 0.0, 1.0, 1.0), (p.width, p.height)));
                let (ox, oy, sw, sh) = Letterbox::fit(pw, ph, w, h, 1).rect();
                items.push(Item {
                    source: ItemSource::Input(pics.len() as u32),
                    rect: (
                        ox as f32 / w as f32,
                        oy as f32 / h as f32,
                        sw as f32 / w as f32,
                        sh as f32 / h as f32,
                    ),
                    crop,
                    opacity: l.opacity.clamp(0.0, 1.0),
                    ..Default::default()
                });
                pics.push(p.clone());
            }
            self.keep = std::mem::take(&mut self.keep_mix);
            let f = self.render(w, h, &items, &move |k| pics.get(k as usize).cloned());
            self.keep = false;
            if f.a.is_none() {
                return Some(f);
            }
            let mut f = Arc::unwrap_or_clone(f);
            f.a = None;
            return Some(Arc::new(f));
        }
        let _ = (w, h, layers);
        None
    }

    /// The part `crop` (x0, y0, x1, y1 as fractions) of `p`, all of it at `w` × `h`, made on the
    /// GPU and left there, its alpha too; `None` where that didn't take it.
    pub(super) fn cut(
        &mut self,
        p: &Arc<Frame>,
        crop: (f32, f32, f32, f32),
        (w, h): (usize, usize),
    ) -> Option<Arc<Frame>> {
        #[cfg(feature = "gpu")]
        if self.gpu.is_some() {
            use crate::scene::{Item, ItemSource};
            let whole = [Item {
                source: ItemSource::Input(0),
                crop,
                ..Default::default()
            }];
            let src = p.clone();
            let before = std::mem::replace(&mut self.gpu_only, true);
            (self.keep, self.refused) = (true, false);
            let f = self.render(w, h, &whole, &move |_| Some(src.clone()));
            (self.keep, self.gpu_only) = (false, before);
            return (!std::mem::take(&mut self.refused)).then_some(f);
        }
        let _ = (p, crop, w, h);
        None
    }

    /// `p` fitted to `w` × `h` (aspect kept, black bars) on the GPU, as `Frame::fitted`
    /// does on the CPU; `None` without the GPU. A mix's inputs were scaled — and a SpeedHQ
    /// camera's reconstructed — on the CPU every frame: three mixes at 1080p took over two
    /// cores.
    pub(super) fn fitted(&mut self, p: &Arc<Frame>, w: usize, h: usize) -> Option<Arc<Frame>> {
        #[cfg(feature = "gpu")]
        if self.gpu.is_some() {
            use crate::scene::{Item, ItemSource};
            use idn_open_protocol::scale::Letterbox;
            let (ox, oy, sw, sh) = Letterbox::fit(p.width, p.height, w, h, 1).rect();
            let items = [
                Item::default(),
                Item {
                    source: ItemSource::Input(0),
                    rect: (
                        ox as f32 / w as f32,
                        oy as f32 / h as f32,
                        sw as f32 / w as f32,
                        sh as f32 / h as f32,
                    ),
                    ..Default::default()
                },
            ];
            let src = p.clone();
            let f = self.render(w, h, &items, &move |_| Some(src.clone()));
            // As the CPU's: alpha only where the input has it.
            if p.a.is_none() && f.a.is_some() {
                let mut f = Arc::unwrap_or_clone(f);
                f.a = None;
                return Some(Arc::new(f));
            }
            return Some(f);
        }
        let _ = (p, w, h);
        None
    }
}

#[cfg(test)]
mod following_tests {
    use super::*;

    /// A following mix's frame made on the CPU: the buses' pictures handed over as they came
    /// (nothing is scaled where the frame clock composes), then each fitted to the program,
    /// the mix's part cut and scaled, and the program's transition between them, at rest and
    /// in every kind of transition; a bus with nothing on it is black.
    #[test]
    fn a_following_frame_is_made_after_the_clock_let_it_go() {
        use crate::Direction;
        let prog = (320, 180);
        let (w, h) = (90, 160);
        let sw = Switcher::start(SwitcherConfig {
            name: "FrameToMake".into(),
            width: prog.0,
            height: prog.1,
            fps: (30, 1),
            mdns: Some(false),
            gpu: false,
            ..Default::default()
        })
        .unwrap();
        // One picture of the program's size, one of another size and shape, and a pattern.
        let pictures = [(320, 180), (200, 180), (320, 180)];
        let made: Vec<(u32, Arc<Frame>)> = pictures
            .into_iter()
            .enumerate()
            .map(|(k, (pw, ph))| {
                let id = sw.add_input(&format!("P{k}"), Source::Feed).unwrap();
                let f = Arc::new(crate::frame::varied(pw, ph, k + 1, false));
                store(&sw.slot(id).unwrap(), f.clone(), None);
                (id, f)
            })
            .collect();
        let [(a, pa), (b, pb), (pattern, pp)] = &made[..] else {
            unreachable!("three pictures")
        };
        let pics = Pictures::now(&sw.shared.inputs.lock_ok());
        let crop = centre_crop(prog, (w, h));
        let cut = |p: &Frame| p.fitted(prog.0, prog.1).scaled(crop, w, h);
        let luma = Kind::Luma {
            pattern: *pattern,
            soft: 0.1,
            invert: true,
        };
        let kinds = [
            (Kind::Mix, 0.0),
            (Kind::Cut, 0.5),
            (Kind::Mix, 0.25),
            (Kind::Fade, 0.25),
            (Kind::Fade, 0.75),
            (Kind::Zoom, 0.5),
            (Kind::Wipe(Direction::Right, 0.05), 0.5),
            (Kind::Stinger(1), 0.5),
            (luma, 0.5),
        ];
        let buses = [
            (Some((*a, pa)), Some((*b, pb))),
            (Some((*b, pb)), Some((*a, pa))),
            (Some((*a, pa)), None),
            (None, Some((*b, pb))),
        ];
        for (program, preview) in buses {
            for (kind, position) in kinds {
                let what = format!(
                    "{:?} to {:?}, {kind:?} at {position}",
                    program.map(|p| p.0),
                    preview.map(|p| p.0)
                );
                let m = MixState {
                    name: "Vertical".into(),
                    slot: 0,
                    width: w,
                    height: h,
                    program: program.map(|p| p.0),
                    preview: preview.map(|p| p.0),
                    kind,
                    duration: 1.0,
                    position,
                    running: true,
                    follow: true,
                    dropped: Default::default(),
                };
                let mut drawer = SceneDrawer::default();
                let at = (Instant::now(), prog);
                let (scenes, views) = (BTreeMap::new(), BTreeMap::new());
                let f = match compose_following(&m, &pics, &scenes, &mut drawer, &views, at) {
                    MixFrame::ToMake(f) => f,
                    MixFrame::Made(_) => panic!("{what}: made on the frame clock"),
                };
                assert_eq!(f.size(), (w, h));
                // The very pictures that came.
                let came = |b: &BusPicture, p: Option<(u32, &Arc<Frame>)>| match (b, p) {
                    (BusPicture::Whole(Some(f)), Some((_, p))) => Arc::ptr_eq(f, p),
                    (BusPicture::Whole(None), None) => true,
                    _ => false,
                };
                assert!(came(&f.program, program), "{what}: the program's picture");
                let moving = position > 0.0 && kind != Kind::Cut;
                assert_eq!(f.preview.is_some(), moving, "{what}");
                assert!(
                    f.preview.as_ref().is_none_or(|b| came(b, preview)),
                    "{what}: the preview's picture"
                );
                let shown = |p: Option<(u32, &Arc<Frame>)>| {
                    p.map_or_else(|| Frame::black(w, h), |(_, p)| cut(p))
                };
                let (from, to) = (shown(program), shown(preview));
                let want = match kind {
                    _ if !moving => from,
                    Kind::Luma { soft, invert, .. } => {
                        compose::luma(&from, &to, &cut(pp), soft, invert, position)
                    }
                    Kind::Stinger(_) => compose::transition(&from, &to, Kind::Mix, position),
                    kind => compose::transition(&from, &to, kind, position),
                };
                let made = f.make(&MixReads::default());
                assert!(made == want, "{what}: another picture");
            }
        }
    }

    /// An independent mix's wipe, and any frame whose picture is to be fitted on the CPU, is
    /// left to the mix's own thread with the pictures as they came; one at the mix's own
    /// size, at rest, goes out as it is.
    #[test]
    fn an_independent_mix_is_made_off_the_clock_too() {
        let sw = Switcher::start(SwitcherConfig {
            name: "OwnMix".into(),
            width: 320,
            height: 180,
            fps: (30, 1),
            mdns: Some(false),
            gpu: false,
            ..Default::default()
        })
        .unwrap();
        let (w, h) = (160, 90);
        let add = |name: &str, (pw, ph), seed| {
            let id = sw.add_input(name, Source::Feed).unwrap();
            let f = Arc::new(crate::frame::varied(pw, ph, seed, false));
            store(&sw.slot(id).unwrap(), f.clone(), None);
            (id, f)
        };
        let ((a, pa), (b, pb)) = (add("A", (w, h), 1), add("B", (200, 180), 2));
        let pics = Pictures::now(&sw.shared.inputs.lock_ok());
        let frame = |program, preview, kind, position| {
            let m = MixState {
                name: "Own".into(),
                slot: 0,
                width: w,
                height: h,
                program: Some(program),
                preview: Some(preview),
                kind,
                duration: 1.0,
                position,
                running: true,
                follow: false,
                dropped: Default::default(),
            };
            let (scenes, views) = (BTreeMap::new(), BTreeMap::new());
            let at = (Instant::now(), (320, 180));
            let mut drawer = SceneDrawer::default();
            let shows = MixScenes::default().of((1, &m), &pics, &scenes, &mut drawer, at.1);
            compose_mix(&m, shows, &scenes, &mut drawer, &views, at)
        };
        let MixFrame::Made(Composed::Shared(f)) = frame(a, b, Kind::Mix, 0.0) else {
            panic!("not as it is");
        };
        assert!(Arc::ptr_eq(&f, &pa));
        let fitted = pb.fitted(w, h);
        let wipe = Kind::Wipe(crate::Direction::Right, 0.05);
        for (program, preview, kind, position, want) in [
            (b, a, Kind::Mix, 0.0, fitted.clone()),
            (
                a,
                b,
                wipe,
                0.5,
                compose::transition(&pa, &fitted, wipe, 0.5),
            ),
            (
                a,
                b,
                Kind::Mix,
                0.5,
                compose::transition(&pa, &fitted, Kind::Mix, 0.5),
            ),
        ] {
            let MixFrame::ToMake(f) = frame(program, preview, kind, position) else {
                panic!("{kind:?} at {position}: made on the frame clock");
            };
            assert_eq!(f.size(), (w, h));
            let made = f.make(&MixReads::default());
            assert!(made == want, "{kind:?} at {position}: another picture");
        }
    }

    #[test]
    fn the_centre_in_another_shape() {
        let c = super::centre_crop((1920, 1080), (1080, 1920));
        let part = (1080.0 / 1920.0) / (1920.0 / 1080.0);
        assert!((c.0 - (1.0 - part) / 2.0).abs() < 1e-9 && c.1 == 0.0 && c.3 == 1.0);
        assert!(((c.2 - c.0) - part).abs() < 1e-9);
        let sq = super::centre_crop((1920, 1080), (1080, 1080));
        assert!(((sq.2 - sq.0) - 1080.0 / 1920.0).abs() < 1e-9);
        assert_eq!(
            super::centre_crop((1920, 1080), (1280, 720)),
            (0.0, 0.0, 1.0, 1.0)
        );
    }
}
