//! The scenes with filters or a picture delay of their own as the independent mixes (§S.15) show
//! them: drawn at the mix's own size like any other scene, then delayed and filtered there. (What
//! such a scene's input shows is drawn at the program's size: fitted to a vertical mix, a scene
//! was framed another way as soon as it had a filter.) A mix that follows the program shows the
//! program's.
//!
//! Drawn on the frame clock, which waits for nothing: filters run there on the GPU only, for a
//! picture that is on it; else on the mix's own thread ([`FiltersToRun`]). One inside another
//! whose filters the GPU doesn't take has to be filtered before the outer one is drawn: its
//! input's picture is taken in its place, drawn for that ([`drawn_scenes_of`]).

use super::*;
use std::collections::BTreeSet;

/// The pictures of a scene with a picture delay at a mix's size, those that wait too.
pub(super) struct MixStore {
    /// The mix, and the scene.
    #[cfg(feature = "gpu")]
    pub(super) of: (u32, u32),
    pub(super) store: Mutex<PictureStore>,
    /// What they take on the GPU, as an input's.
    #[cfg(feature = "gpu")]
    pub(super) on_gpu: KeptHere,
}

/// Such scenes' pictures by mix and scene, with the size they are drawn at.
type KeptByMix = BTreeMap<(u32, u32), ((usize, usize), Arc<MixStore>)>;

/// What the mixes keep of such scenes from frame to frame.
#[derive(Default)]
pub(super) struct MixScenes {
    kept: KeptByMix,
    /// Those of them shown in this frame.
    used: BTreeSet<(u32, u32)>,
    /// The scenes whose input's picture is drawn for this frame, at the program's size.
    drawn: BTreeSet<u32>,
    /// What the frame clock isn't to free itself.
    gone: Gone,
    /// What all inputs keep on the GPU, and the most of it.
    #[cfg(feature = "gpu")]
    room: Option<Arc<AllKept>>,
}

/// A picture's filters, still to be run on it.
pub(super) struct FiltersToRun {
    slot: Arc<Slot>,
    chain: Arc<crate::filter::Chain>,
    /// The moment it is shown (a filter that moves).
    at: Instant,
}

impl FiltersToRun {
    /// `f` through them; on a thread that may wait.
    pub(super) fn run(&self, f: &Frame) -> Frame {
        filtered(&self.slot, &self.chain, f, self.at)
    }
}

/// Such a scene in this frame.
struct OwnScene {
    /// As a scene shows it that it is inside of.
    inside: Option<WithTimes>,
    /// As the mix's bus shows it, but for these filters.
    bus: Option<Arc<Frame>>,
    filters: Option<Arc<FiltersToRun>>,
}

/// What a mix's frame is made of: the frame's pictures, with its scenes that have filters or a
/// picture delay of their own at the mix's size.
pub(super) struct MixShows<'a> {
    pub(super) pics: &'a Pictures,
    own: BTreeMap<u32, OwnScene>,
    /// The scenes drawn at that size so far.
    pub(super) drawn: BTreeMap<u32, SceneMade>,
}

impl MixShows<'_> {
    /// Whether `id` is such a scene; then what a bus shows of it.
    pub(super) fn own(&self, id: u32) -> Option<Option<Arc<Frame>>> {
        self.own.get(&id).map(|o| o.bus.clone())
    }

    /// The filters still to be run on that.
    pub(super) fn filters(&self, id: Option<u32>) -> Option<Arc<FiltersToRun>> {
        self.own.get(&id?)?.filters.clone()
    }
}

impl Shows for MixShows<'_> {
    fn slot(&self, id: u32) -> Option<&Arc<Slot>> {
        self.pics.slot(id)
    }

    fn made(&self, id: u32) -> Option<WithTimes> {
        match self.own.get(&id) {
            Some(own) => own.inside.clone(),
            None => self.pics.made(id),
        }
    }

    fn at(&self) -> Instant {
        self.pics.at()
    }
}

/// Whether scene `id` has filters or a picture delay of its own: what it shows is then not just
/// itself as it is drawn.
pub(super) fn own_picture(from: &dyn Shows, id: u32) -> bool {
    from.slot(id)
        .is_some_and(|slot| !hold_of(slot).is_zero() || slot.pics.filters.lock_ok().is_some())
}

impl MixScenes {
    /// A frame begins.
    pub(super) fn begin(&mut self, sh: &Shared) {
        self.drawn = sh.clock.scenes_drawn.lock_ok().keys().copied().collect();
        self.used.clear();
        #[cfg(feature = "gpu")]
        if self.room.is_none() {
            self.room = Some(sh.comp.kept_on_gpu.clone());
        }
    }

    /// A frame without mixes.
    pub(super) fn none(&mut self) {
        self.used.clear();
    }

    /// Its mixes are made: what none of them showed is kept no longer. Given back: the pictures
    /// it was done with, to be dropped on another thread.
    pub(super) fn over(&mut self) -> Gone {
        let used = &self.used;
        self.kept.retain(|k, _| used.contains(k));
        std::mem::take(&mut self.gone)
    }

    /// What mix `m`, its number being `mix`, is made of in the frame of `pics`, the program's
    /// size being `prog`.
    pub(super) fn of<'a>(
        &mut self,
        (mix, m): (u32, &MixState),
        pics: &'a Pictures,
        defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        drawer: &mut SceneDrawer,
        prog: (usize, usize),
    ) -> MixShows<'a> {
        let mut shows = MixShows {
            pics,
            own: BTreeMap::new(),
            drawn: BTreeMap::new(),
        };
        let size = (m.width, m.height);
        let pattern = match m.kind {
            Kind::Luma { pattern, .. } => Some(pattern),
            _ => None,
        };
        // Those it shows now, and those it will in a transition: one with a picture delay is
        // drawn ahead of that for as long.
        let moving = m.position > 0.0 && m.kind != Kind::Cut;
        let scenes = |buses: [Option<u32>; 3]| {
            let roots: BTreeSet<u32> = buses.into_iter().flatten().collect();
            in_order(Some(&roots), &BTreeSet::new(), defs, &|_| None)
        };
        let soon = scenes([m.program, m.preview, pattern]);
        let late = |make: &Make| match make {
            Make::Scene(id) => (pics.slot(*id)).is_some_and(|slot| !hold_of(slot).is_zero()),
            Make::Shot(_) => false,
        };
        let those = if moving || soon.iter().any(late) {
            soon
        } else {
            scenes([m.program, None, None])
        };
        for make in those {
            let Make::Scene(id) = make else { continue };
            if !own_picture(pics, id) {
                continue;
            }
            let Some(slot) = pics.slot(id) else { continue };
            // (The same picture: once is enough.)
            let its = pics.made(id).filter(|_| self.drawn.contains(&id));
            if size == prog
                && let Some(its) = its.clone()
            {
                let own = OwnScene {
                    bus: Some(its.0.clone()),
                    inside: Some(its),
                    filters: None,
                };
                shows.own.insert(id, own);
                continue;
            }
            // (Left on the GPU, to be filtered and drawn from there.)
            drawer.keep_scenes = true;
            let mut drawn = std::mem::take(&mut shows.drawn);
            draw_scene(id, defs, &shows, size.0, size.1, 0, &mut drawn, drawer);
            drawer.keep_scenes = false;
            let made = drawn.remove(&id).map(|d| (d.pic, d.inside));
            shows.drawn = drawn;
            let hold = hold_of(slot);
            let raw = match hold.is_zero() {
                true => made,
                false => self.delayed((mix, id), size, (slot, hold), made, pics.frame()),
            };
            let own = own_scene(slot, raw, its, pics.at());
            shows.own.insert(id, own);
        }
        shows
    }

    /// Scene `key.1` of mix `key.0`, `size` large, as `made` for `frame` now: what it shows in
    /// that frame, its picture delay being `hold`.
    fn delayed(
        &mut self,
        key: (u32, u32),
        size: (usize, usize),
        (slot, hold): (&Arc<Slot>, Duration),
        made: Option<(Arc<Frame>, Arc<Inside>)>,
        frame: (Instant, Duration),
    ) -> Option<(Arc<Frame>, Arc<Inside>)> {
        self.used.insert(key);
        if self.kept.get(&key).is_none_or(|(of, _)| *of != size) {
            let mut store = PictureStore::default();
            // (Its first picture is shown until it is as late as it is to be.)
            store.anew(&mut self.gone);
            let store = Arc::new(MixStore {
                #[cfg(feature = "gpu")]
                of: key,
                store: Mutex::new(store),
                #[cfg(feature = "gpu")]
                on_gpu: {
                    let room = self.room.get_or_insert_with(|| {
                        let cfg = SwitcherConfig::default();
                        let limits = Arc::new(KeptLimits::of(&cfg));
                        Arc::new(AllKept::new(limits, LeftOver::of(&cfg)))
                    });
                    KeptHere::new(room.clone())
                },
            });
            #[cfg(feature = "gpu")]
            if let Some(all) = &self.room {
                all.with(&store);
            }
            self.kept.insert(key, (size, store));
        }
        let (_, of) = self.kept.get(&key)?;
        let mut kept = of.store.lock_ok();
        if let Some((pic, inside)) = made {
            let new = New {
                inside: Some(inside),
                ..New::for_frame(Some(pic.clone()), Some(pic), frame)
            };
            let _ = kept.put(new, frame.0, hold, slot.pics.limits.held(), &mut self.gone);
        }
        kept.pick(frame, Vec::new(), hold, &mut self.gone);
        let inside = kept.inside().unwrap_or_default();
        kept.shown().1.map(|pic| (pic, inside))
    }
}

/// The scene of `slot` as it shows in a frame `at` its moment, `raw` before its filters: filtered
/// here where that waits for nothing. `its`: its input's picture of the frame, if that was drawn.
fn own_scene(
    slot: &Arc<Slot>,
    raw: Option<(Arc<Frame>, Arc<Inside>)>,
    its: Option<WithTimes>,
    at: Instant,
) -> OwnScene {
    let Some((pic, inside)) = raw else {
        return OwnScene {
            inside: None,
            bus: None,
            filters: None,
        };
    };
    let chain = slot.pics.filters.lock_ok().clone();
    let shown = |pic: Arc<Frame>| OwnScene {
        inside: Some((pic.clone(), Some(inside.clone()))),
        bus: Some(pic),
        filters: None,
    };
    let Some(chain) = chain.filter(|c| !c.is_empty()) else {
        return shown(pic);
    };
    #[cfg(feature = "gpu")]
    if pic.gpu.is_some() && slot.pics.gpu_filters.takes(pic.width) {
        return shown(Arc::new(filtered(slot, &chain, &pic, at)));
    }
    let filters = FiltersToRun {
        slot: slot.clone(),
        chain,
        at,
    };
    OwnScene {
        // (Without its filters rather than not at all.)
        inside: its.or_else(|| Some((pic.clone(), Some(inside.clone())))),
        filters: Some(Arc::new(filters)),
        ..shown(pic)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::{Item, ItemSource};

    const MS: fn(u64) -> Duration = Duration::from_millis;
    const PROGRAM: (usize, usize) = (320, 180);

    /// A switcher's camera and two scenes, taken out of it: `inner`, a grey all over with the
    /// camera on its lower half; and `outer`, that one all over.
    struct Setup {
        sw: Switcher,
        inputs: BTreeMap<u32, Arc<Slot>>,
        defs: BTreeMap<u32, Vec<Item>>,
        ids: [u32; 3],
    }

    const GREY: u8 = 120;

    fn setup(name: &str) -> Setup {
        let (sw, inputs, ids) = taken_out(name, PROGRAM, |sw| {
            let add = |n| sw.add_input(n, Source::Feed).unwrap();
            vec![add("Camera"), add("Inner"), add("Outer")]
        });
        let [camera, inner, outer] = ids[..] else {
            panic!("three inputs")
        };
        let grey = Item {
            source: ItemSource::Colour(Ycc(GREY, 128, 128)),
            ..Default::default()
        };
        let of = |id, rect| Item {
            source: ItemSource::Input(id),
            rect,
            ..Default::default()
        };
        let defs = BTreeMap::from([
            (inner, vec![grey, of(camera, (0.0, 0.5, 1.0, 0.5))]),
            (outer, vec![of(inner, (0.0, 0.0, 1.0, 1.0))]),
        ]);
        Setup {
            sw,
            inputs,
            defs,
            ids: [camera, inner, outer],
        }
    }

    fn mix(program: u32, (width, height): (usize, usize)) -> MixState {
        MixState {
            name: "Vertical".into(),
            slot: 0,
            width,
            height,
            program: Some(program),
            preview: None,
            kind: Kind::Mix,
            duration: 1.0,
            position: 0.0,
            running: false,
            follow: false,
            dropped: Default::default(),
        }
    }

    fn brighter() -> Arc<crate::filter::Chain> {
        let items = json!([{"type": "correct", "brightness": 0.2}]);
        let items = crate::filter::items_from_json(&items).unwrap();
        Arc::new(crate::filter::Chain::new(items, None).unwrap())
    }

    impl Setup {
        /// The camera's picture for the frame due at `due`, as bright as `y`, and that frame's
        /// pictures.
        fn frame(&self, due: Instant, y: u8) -> Pictures {
            let f = Arc::new(Frame::solid(PROGRAM.0, PROGRAM.1, Ycc(y, 128, 128)));
            let at = due - MS(10);
            comes(&self.inputs[&self.ids[0]], (f.clone(), f), None, at, at);
            Pictures::pick(&self.inputs, due, MS(40))
        }

        /// Mix `m`'s frame of `pics`, and whether it was made on the frame clock.
        fn made(
            &self,
            scenes: &mut MixScenes,
            m: &MixState,
            pics: &Pictures,
            drawer: &mut SceneDrawer,
        ) -> (Frame, bool) {
            scenes.begin(&self.sw.shared);
            let shows = scenes.of((1, m), pics, &self.defs, drawer, PROGRAM);
            let at = (pics.at(), PROGRAM);
            let made = compose_mix(m, shows, &self.defs, drawer, &BTreeMap::new(), at);
            drop(scenes.over());
            match made {
                MixFrame::Made(Composed::Shared(f)) => (f.pixels(), true),
                MixFrame::Made(Composed::Owned(f)) => (f.pixels(), true),
                MixFrame::ToMake(f) => (f.make(&MixReads::default()), false),
            }
        }
    }

    fn start() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    /// A scene in a vertical mix is framed the same with a filter as without: every sample is
    /// that of the scene drawn at the mix's size, through the filter, which runs on the mix's
    /// own thread where there is no GPU.
    #[test]
    fn a_filter_changes_no_framing_in_a_mix() {
        let s = setup("MixFiltered");
        let inner = s.ids[1];
        let m = mix(inner, (90, 160));
        let pics = s.frame(start(), 60);
        let mut drawer = SceneDrawer {
            keep_alpha: true,
            ..SceneDrawer::default()
        };
        let mut scenes = MixScenes::default();
        let (plain, on_clock) = s.made(&mut scenes, &m, &pics, &mut drawer);
        // (Grey to the top edge: no black above it, as a wide picture fitted here has.)
        assert!(on_clock && plain.y()[45] == GREY);
        let chain = brighter();
        *s.inputs[&inner].pics.filters.lock_ok() = Some(chain.clone());
        let (filtered, on_clock) = s.made(&mut scenes, &m, &pics, &mut drawer);
        assert!(!on_clock && filtered.y()[45] > GREY + 20);
        assert!(filtered == chain.apply(&plain, 0.0).fitted(90, 160));
    }

    /// A scene with a picture delay is in a mix that much later, drawn at the mix's size too, on
    /// a bus and inside another; a mix that stops showing it keeps nothing of it.
    #[test]
    fn a_delayed_scene_is_late_at_the_mixs_size() {
        let s = setup("MixDelayed");
        let [_, inner, outer] = s.ids;
        s.inputs[&inner].pics.hold_ms.store(120, Ordering::Relaxed);
        let mut drawer = SceneDrawer {
            keep_alpha: true,
            ..SceneDrawer::default()
        };
        for program in [inner, outer] {
            let m = mix(program, (90, 160));
            let mut scenes = MixScenes::default();
            let frames = start() + Duration::from_secs(program.into());
            for k in 0..12u8 {
                let y = |k: u8| 40 + 5 * k;
                let pics = s.frame(frames + MS(40) * u32::from(k), y(k));
                let (f, _) = s.made(&mut scenes, &m, &pics, &mut drawer);
                assert_eq!((f.width, f.height), (90, 160));
                assert_eq!(f.y()[45], GREY, "frame {k}: framed as any other");
                // (The camera, fitted into the lower half: its middle.)
                let camera = f.y()[90 * 120 + 45];
                let want = y(k.saturating_sub(3));
                assert!(
                    camera.abs_diff(want) <= 1,
                    "frame {k}: {camera}, not {want}"
                );
            }
            assert_eq!(scenes.kept.len(), 1);
            // (The state names it: the mix, and the scene. Without a GPU none is there.)
            #[cfg(feature = "gpu")]
            {
                let kept = s.sw.state()["gpu_kept"]["mixes"].clone();
                let of = |m: &Value| m["mix"] == 1 && m["scene"] == inner && m["mb"] == 0.0;
                let those = kept.as_array().expect("a list");
                assert!(!those.is_empty() && those.iter().all(of), "{kept}");
            }
            scenes.none();
            scenes.over();
            assert!(scenes.kept.is_empty());
        }
    }

    /// With a GPU the filter is run there as the mix is drawn, on a bus and inside another scene,
    /// and nothing is left for the mix's thread; at a width the filters don't take, that thread
    /// runs it.
    #[cfg(feature = "gpu")]
    #[test]
    fn a_mixs_scenes_are_filtered_on_the_gpu() {
        let _one = crate::GPU_TESTS.lock_ok();
        let g = match crate::gpu::Gpu::new(PROGRAM.0, PROGRAM.1) {
            Ok(g) => g,
            Err(e) => {
                idn_common::testing::skip("gpu", e);
                return;
            }
        };
        let s = setup("MixFilteredGpu");
        let [_, inner, outer] = s.ids;
        let chain = brighter();
        *s.inputs[&inner].pics.filters.lock_ok() = Some(chain.clone());
        s.sw.shared.comp.gpu_filters.install(g.filter_gpu());
        let mut drawer = SceneDrawer {
            gpu: Some(g.scene_drawer()),
            keep_alpha: true,
            ..SceneDrawer::default()
        };
        let grey = Frame::solid(16, 16, Ycc(GREY, 128, 128));
        let bright = chain.apply(&grey, 0.0).y()[0];
        let pics = s.frame(start(), 60);
        for (program, width, there) in [(inner, 360, true), (outer, 360, true), (inner, 362, false)]
        {
            let m = mix(program, (width, 640));
            drawer.keep_mix = true;
            let mut scenes = MixScenes::default();
            let (f, on_clock) = s.made(&mut scenes, &m, &pics, &mut drawer);
            assert_eq!(on_clock, there, "{width} wide");
            assert_eq!((f.width, f.height), (width, 640));
            let top = f.y()[width / 2];
            assert!(
                top.abs_diff(bright) <= 2,
                "{width} wide: {top}, not {bright}"
            );
        }
    }
}
