//! The scenes (§S.12) and virtual shots (§S.21) the frame clock draws itself, on the GPU, as part
//! of the frame that shows them: from that frame's pictures, and the sound knows how old they
//! are. (On a thread of their own, ahead of the frame, a camera in a scene was up to two frames
//! later than the same camera on its own.) What the GPU doesn't take is left to that thread
//! ([`scene_worker`]), which draws all of them where there is no GPU or this is set off.
//!
//! A scene put on the program that isn't drawn for it yet, which then only happens where the
//! thread draws, waits for its picture ([`OnProgram`]).

use super::*;
use std::collections::BTreeSet;

/// Draws them, and knows what it drew.
#[cfg_attr(not(feature = "gpu"), allow(dead_code))]
pub(super) struct ClockScenes {
    /// Wanted so: the setting and the switch.
    set: bool,
    /// The frame clock draws the scenes now.
    on: bool,
    /// Those it drew at the last frame, and those the GPU doesn't take.
    drawn: BTreeSet<u32>,
    left: BTreeSet<u32>,
    /// The virtual shots it cut out at the last frame, and those of them nothing else needs
    /// whole.
    shots: BTreeMap<u32, Arc<Frame>>,
    shots_cut: BTreeSet<u32>,
}

impl ClockScenes {
    /// `set`: wanted at all.
    pub(super) fn new(set: bool) -> ClockScenes {
        ClockScenes {
            set,
            on: false,
            drawn: BTreeSet::new(),
            left: BTreeSet::new(),
            shots: BTreeMap::new(),
            shots_cut: BTreeSet::new(),
        }
    }

    /// A frame begins; `gpu`: there is one to draw it on. Whether the frame clock draws the
    /// scenes from here on; else their thread does, from its next turn on.
    pub(super) fn begin(&mut self, sh: &Shared, gpu: bool) -> bool {
        self.on = self.set && gpu;
        if !self.on {
            self.drawn.clear();
            self.left.clear();
            *sh.clock.scenes_left.lock_ok() = None;
        }
        if !gpu {
            self.shots.clear();
            self.shots_cut.clear();
        }
        self.on
    }

    /// What of `usage` the GPU won't take of the frame of `pics`, as far as that is known
    /// before anything is drawn: a scene whose filters don't run there, or whose pictures are
    /// too much for it; and one with such a scene inside.
    #[cfg(feature = "gpu")]
    pub(super) fn foresee(
        &mut self,
        (usage, defs): (&Usage, &BTreeMap<u32, Vec<crate::scene::Item>>),
        pics: &Pictures,
        drawer: &SceneDrawer,
        (w, h): (usize, usize),
    ) {
        self.left.clear();
        let Some(gpu) = drawer.gpu.as_ref().filter(|_| self.on) else {
            return;
        };
        let order = in_order(Some(&usage.scenes), &BTreeSet::new(), defs, &|_| None);
        for make in order {
            let Make::Scene(id) = make else { continue };
            let Some(slot) = pics.slot(id) else { continue };
            // (Filters on the CPU would have its picture read back here.)
            let filters = slot.pics.filters.lock_ok().is_some();
            let mut inside = BTreeSet::new();
            let mut bytes = 0;
            for src in shown_in(defs, id).filter(|src| inside.insert(*src)) {
                bytes += match (defs.contains_key(&src), pics.picture(src)) {
                    // (Drawn anew for this frame: as large as the program, with its alpha.)
                    (true, _) => gpu.takes_up(None, (w, h)),
                    (false, Some(p)) => gpu.takes_up(Some(&p), (w, h)),
                    (false, None) => 0,
                };
            }
            let left = |id: &u32| self.left.contains(id);
            if filters && !slot.pics.gpu_filters.takes(w)
                || bytes > gpu.most()
                || inside.iter().any(left)
            {
                self.left.insert(id);
            }
        }
    }

    /// Whether scene `id` is made of each frame's own pictures, as far as is known before it is
    /// drawn.
    pub(super) fn draws(&self, id: u32) -> bool {
        self.on && !self.left.contains(&id)
    }

    /// Whether virtual shot `id` was cut out here for the last frame.
    #[cfg(feature = "gpu")]
    pub(super) fn cuts(&self, id: u32) -> bool {
        self.shots.contains_key(&id)
    }

    /// The virtual shots whose workers need make no whole pictures of them
    /// ([`UsageViews::shots_cut`]).
    pub(super) fn shots_cut(&self) -> BTreeSet<u32> {
        self.shots_cut.clone()
    }

    /// Whether scene `id` has a picture of this time in use, as late as it is to be, for the
    /// frame of `pics`: drawn here for it, or by their thread since the scene came into use.
    pub(super) fn has(&self, sh: &Shared, id: u32, pics: &Pictures) -> bool {
        let first = sh.clock.scenes_drawn.lock_ok().get(&id).copied();
        made_since(first, pics.get(id), pics.frame())
    }

    /// The same before the frame's scenes are drawn, for what is planned by then: those drawn
    /// here will be.
    pub(super) fn will_have(&self, sh: &Shared, id: u32, pics: &Pictures) -> bool {
        if !self.draws(id) {
            return self.has(sh, id, pics);
        }
        let Some(slot) = pics.slot(id) else {
            return false;
        };
        let (due, period) = pics.frame();
        let first = sh.clock.scenes_drawn.lock_ok().get(&id).copied();
        waited(first.map_or(due, |f| f.due), hold_of(slot), (due, period))
    }

    /// The scenes and shots `usage` says are shown in the frame due at `due` (the next one
    /// `period` after it), made at the program's size, `w` × `h`, and put among its `pics`:
    /// each once what it shows is there. Nothing here waits for the GPU.
    #[cfg(feature = "gpu")]
    pub(super) fn draw(
        &mut self,
        sh: &Shared,
        (usage, defs): (&Usage, &BTreeMap<u32, Vec<crate::scene::Item>>),
        pics: &mut Pictures,
        drawer: &mut SceneDrawer,
        (w, h): (usize, usize),
        frame: (Instant, Duration),
    ) {
        let mut shots = usage.shots_filtered.clone();
        if self.on {
            shots.extend(&usage.shots_in_scenes);
        }
        let camera = |id: u32| match pics.slot(id)?.source() {
            Source::Virtual { input, .. } => Some(*input),
            _ => None,
        };
        let order = in_order(self.on.then_some(&usage.scenes), &shots, defs, &camera);
        pics.no_more(std::mem::take(&mut self.shots).into_values());
        self.drawn.clear();
        if self.on {
            no_longer_drawn(sh, &order);
        }
        drawer.timing = [0.0; 3];
        drawer.sampling = crate::frame::Sampling::S422;
        let views = sh.cams.views.lock_ok().clone();
        let mut drawn: BTreeMap<u32, SceneMade> = BTreeMap::new();
        for make in order {
            match make {
                Make::Shot(id) => {
                    let run = views.get(&id);
                    if let Some(whole) = cut_whole(id, run, pics, drawer, (w, h), frame.0) {
                        pics.cut_shot(id, whole.clone());
                        self.shots.insert(id, whole);
                    }
                }
                Make::Scene(id) if self.left.contains(&id) => {}
                Make::Scene(id) => {
                    if let Some(made) = self.draw_one(id, defs, pics, drawer, (w, h), &mut drawn) {
                        self.made(sh, id, made, pics, frame);
                        drawn.insert(id, SceneMade::of_input(pics.made(id)));
                    }
                }
            }
        }
        if self.on {
            for (slot, ms) in sh.clock.scene_parts.iter().zip(drawer.timing) {
                slot.store((ms * 1000.0) as u64, Ordering::Relaxed);
            }
            *sh.clock.scenes_left.lock_ok() = Some(self.left.clone());
        }
        // (A scene drawn on the thread takes the shots' own pictures.)
        self.shots_cut = self.shots.keys().copied().collect();
        if !self.on || !self.left.is_empty() {
            (self.shots_cut).retain(|id| !usage.shots_in_scenes.contains(id));
        }
        if let Some(e) = drawer.failed.take() {
            scenes_failed(sh, &e);
        }
    }

    /// The frame of `pics` is left out, the GPU being busy, but what is made beside the program
    /// is made: with the shots cut out for the frame before. (With their workers' pictures,
    /// which are small ones made now and then while the shots are cut out here.)
    #[cfg(feature = "gpu")]
    pub(super) fn left_out(&self, pics: &mut Pictures) {
        for (&id, whole) in &self.shots {
            pics.cut_shot(id, whole.clone());
        }
    }

    /// Scene `id` as the GPU draws it, those it shows being among `pics` and in `drawn`; `None`
    /// where it shows nothing yet, or isn't taken there (it is `left` then).
    #[cfg(feature = "gpu")]
    fn draw_one(
        &mut self,
        id: u32,
        defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
        pics: &Pictures,
        drawer: &mut SceneDrawer,
        (w, h): (usize, usize),
        drawn: &mut BTreeMap<u32, SceneMade>,
    ) -> Option<SceneMade> {
        let slot = pics.slot(id)?;
        // (Asked again: what the GPU takes may have changed since the frame began.)
        let filters = slot.pics.filters.lock_ok().is_some();
        let left = shown_in(defs, id).any(|src| self.left.contains(&src));
        if left || (filters && !slot.pics.gpu_filters.takes(w)) {
            self.left.insert(id);
            return None;
        }
        (drawer.keep_scenes, drawer.gpu_only, drawer.refused) = (true, true, false);
        draw_scene(id, defs, pics, w, h, 0, drawn, drawer);
        (drawer.keep_scenes, drawer.gpu_only) = (false, false);
        if std::mem::take(&mut drawer.refused) {
            self.left.insert(id);
            return None;
        }
        drawn.remove(&id)
    }

    /// Scene `id` as drawn for `frame` is its input's picture, through its filters.
    #[cfg(feature = "gpu")]
    fn made(
        &mut self,
        sh: &Shared,
        id: u32,
        made: SceneMade,
        pics: &mut Pictures,
        frame: (Instant, Duration),
    ) {
        let Some(slot) = pics.slot(id).cloned() else {
            return;
        };
        let raw = made.pic;
        let chain = slot.pics.filters.lock_ok().clone();
        let shown = match chain.filter(|c| !c.is_empty()) {
            Some(c) => Arc::new(filtered(&slot, &c, &raw, frame.0 + hold_of(&slot))),
            None => raw.clone(),
        };
        let first = !sh.clock.scenes_drawn.lock_ok().contains_key(&id);
        if first {
            let mut gone = Gone::new();
            slot.pics.store.lock_ok().anew(&mut gone);
            pics.no_more(gone);
        }
        pics.drawn(id, (shown, raw), made.inside, frame);
        if first {
            note_first(sh, &slot, frame.0);
        }
        self.drawn.insert(id);
    }
}

/// Something made for a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Make {
    Scene(u32),
    /// A virtual shot, cut out whole.
    Shot(u32),
}

/// The inputs shown in scene `id` (once for each layer that shows).
fn shown_in(defs: &BTreeMap<u32, Vec<crate::scene::Item>>, id: u32) -> impl Iterator<Item = u32> {
    let items = defs.get(&id).into_iter().flatten().filter(|i| i.visible);
    items.filter_map(|i| match i.source {
        crate::scene::ItemSource::Input(src) => Some(src),
        _ => None,
    })
}

/// The `scenes` of `defs` with those inside them (`None`: no scene is made here), and the
/// `shots`, each after what it shows: a scene after the scenes and shots in it, a shot after its
/// `camera` where that is a scene. (Of a ring of them one has to be the first.)
pub(super) fn in_order(
    scenes: Option<&BTreeSet<u32>>,
    shots: &BTreeSet<u32>,
    defs: &BTreeMap<u32, Vec<crate::scene::Item>>,
    camera: &dyn Fn(u32) -> Option<u32>,
) -> Vec<Make> {
    struct Order<'a> {
        scenes: bool,
        shots: &'a BTreeSet<u32>,
        defs: &'a BTreeMap<u32, Vec<crate::scene::Item>>,
        camera: &'a dyn Fn(u32) -> Option<u32>,
        seen: BTreeSet<u32>,
        out: Vec<Make>,
    }
    impl Order<'_> {
        fn add(&mut self, id: u32) {
            if !self.seen.insert(id) {
                return;
            }
            let defs = self.defs;
            if defs.contains_key(&id) {
                for src in shown_in(defs, id) {
                    self.add(src);
                }
                if self.scenes {
                    self.out.push(Make::Scene(id));
                }
            } else if let Some(camera) = (self.camera)(id) {
                self.add(camera);
                if self.shots.contains(&id) {
                    self.out.push(Make::Shot(id));
                }
            }
        }
    }
    let mut order = Order {
        scenes: scenes.is_some(),
        shots,
        defs,
        camera,
        seen: BTreeSet::new(),
        out: Vec::new(),
    };
    for &id in scenes.into_iter().flatten().chain(shots) {
        order.add(id);
    }
    order.out
}

/// The first picture made of a scene since it came into use: its number, and when the frame it
/// was made for was due.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct First {
    pub(super) seq: u64,
    pub(super) due: Instant,
}

/// The last picture of scene `slot` is its first since it came into use, made for the frame due
/// at `due`.
pub(super) fn note_first(sh: &Shared, slot: &Slot, due: Instant) {
    let seq = slot.pics.store.lock_ok().last();
    let mut drawn = sh.clock.scenes_drawn.lock_ok();
    drawn.insert(slot.id, First { seq, due });
}

/// The scenes in use are those of `order`: any other is out of use from here on.
pub(super) fn no_longer_drawn(sh: &Shared, order: &[Make]) {
    let mut drawn = sh.clock.scenes_drawn.lock_ok();
    drawn.retain(|id, _| order.contains(&Make::Scene(*id)));
}

/// Whether the frame due at `due` (the next one `period` after it) is as much later than the one
/// due at `first` as the delay `hold` is, in whole frames.
fn waited(first: Instant, hold: Duration, (due, period): (Instant, Duration)) -> bool {
    // (The frames' moments move a little.)
    due + period / 2 >= first + whole_frames(hold, period)
}

/// Virtual shot `id` for the frame due at `due`, its move being `run`: the part of its camera's
/// picture of that frame it shows then, at `w` × `h`, through its own filters. `None`: the camera
/// has none, or the GPU doesn't take it or its filters.
#[cfg(feature = "gpu")]
fn cut_whole(
    id: u32,
    run: Option<&ViewRun>,
    pics: &Pictures,
    drawer: &mut SceneDrawer,
    (w, h): (usize, usize),
    due: Instant,
) -> Option<Arc<Frame>> {
    let slot = pics.slot(id)?;
    let Source::Virtual { input: cam, .. } = *slot.source() else {
        return None;
    };
    let pic = pics.picture(cam)?;
    if !crate::gpu::Gpu::fits(&pic) {
        return None;
    }
    let chain = slot.pics.filters.lock_ok().clone();
    let chain = chain.filter(|c| !c.is_empty());
    if chain.is_some() && !slot.pics.gpu_filters.takes(w) {
        return None;
    }
    let (pw, ph) = (pic.width, pic.height);
    let c = run?.now_on(pw, ph, w, h, due).crop(pw, ph, w, h);
    // All of it, at this size, with nothing to be done to it: as it is.
    if chain.is_none() && (pw, ph) == (w, h) && c == (0.0, 0.0, 1.0, 1.0) {
        return Some(pic);
    }
    let part = (c.0 as f32, c.1 as f32, c.2 as f32, c.3 as f32);
    let cut = drawer.cut(&pic, part, (w, h))?;
    Some(match chain {
        Some(c) => Arc::new(filtered(slot, &c, &cut, due)),
        None => cut,
    })
}

/// Whether what is `picked` of a scene for `frame` was made since it came into use, by its
/// `first` picture since then (`None`: none yet), and as late as its own picture delay says. (The
/// first is shown before that, in place of an old one.)
fn made_since(first: Option<First>, picked: Option<&Picked>, frame: (Instant, Duration)) -> bool {
    let (Some(first), Some(p)) = (first, picked) else {
        return false;
    };
    p.seq >= first.seq && waited(first.due, hold_of(&p.slot), frame)
}

/// How long something that isn't drawn yet is waited for: it, and since when.
#[derive(Clone, Default)]
struct Waits(Option<(u32, Instant)>);

impl Waits {
    /// Whether `id` is waited for `now`, `most` at most; `None`: there is nothing to wait for.
    fn on(&mut self, id: Option<u32>, (now, most): (Instant, Duration)) -> bool {
        let Some(id) = id else {
            self.0 = None;
            return false;
        };
        let since = match self.0 {
            Some((is, since)) if is == id => since,
            _ => now,
        };
        self.0 = Some((id, since));
        now.saturating_duration_since(since) < most
    }
}

/// What the program shows while a scene put on it isn't drawn yet: what it showed before, and a
/// transition to such a scene hasn't begun. (The scene's last picture was shown, of the last time
/// it was in use, for a frame or two.)
#[derive(Clone, Default)]
pub(super) struct OnProgram {
    /// What the program's bus shows, and what was put on it for that (a scene that passes that
    /// input through).
    shown: Option<u32>,
    set: Option<u32>,
    bus: Waits,
    blend: Waits,
    /// The transition that has begun to be seen: to this scene, with this pattern.
    begun: Option<[Option<u32>; 2]>,
}

impl OnProgram {
    /// The input the program shows at `now` where it is to show `wanted`: that, once it `has` its
    /// picture, at the latest after `most`; until then the one before, if that is `there` still.
    fn step(
        &mut self,
        wanted: Option<u32>,
        there: impl Fn(u32) -> bool,
        has: impl Fn(u32) -> bool,
        (now, most): (Instant, Duration),
    ) -> Option<u32> {
        let late = wanted.filter(|&id| !has(id));
        let waits = self.bus.on(late, (now, most));
        let before = self.shown.filter(|&was| there(was));
        if !waits || before.is_none() {
            self.shown = wanted;
        }
        self.shown
    }

    /// The program's buses of `s` (what they show, [`resolve_buses`]) as they can be shown at
    /// `now`, by the same rule; a transition that has begun goes on, and its end is no new
    /// scene, whatever becomes of who draws it. `set`: what was put on the program. What was put
    /// on it for what it shows.
    pub(super) fn hold(
        &mut self,
        s: &mut State,
        set: Option<u32>,
        there: impl Fn(u32) -> bool,
        has: impl Fn(u32) -> bool,
        (now, most): (Instant, Duration),
    ) -> Option<u32> {
        if self.begun.is_some_and(|[to, _]| to == s.program) {
            self.shown = s.program;
        }
        let wanted = s.program;
        s.program = self.step(wanted, &there, &has, (now, most));
        if s.program == wanted {
            self.set = set;
        }
        let pattern = match s.kind {
            Kind::Luma { pattern, .. } => Some(pattern),
            _ => None,
        };
        let ids = [s.preview, pattern];
        if !blending(s) {
            self.begun = None;
            self.blend.on(None, (now, most));
        } else if self.begun != Some(ids) {
            let late = ids.into_iter().flatten().find(|&id| !has(id));
            if self.blend.on(late, (now, most)) {
                s.position = 0.0;
            } else {
                self.begun = Some(ids);
            }
        }
        self.set.filter(|&id| there(id)).or(s.program)
    }

    /// The state `s` as the program will show it in a frame that is still to be made, for its
    /// sound, which changes with the picture: as [`hold`](Self::hold) will have it, by what
    /// `has` a picture by then. `resolve`: what a bus shows.
    pub(super) fn said(
        &self,
        s: &State,
        resolve: impl Fn(Option<u32>) -> Option<u32>,
        there: impl Fn(u32) -> bool,
        has: impl Fn(u32) -> bool,
        at: (Instant, Duration),
    ) -> State {
        let mut said = s.clone();
        (said.program, said.preview) = (resolve(s.program), resolve(s.preview));
        let set = self.clone().hold(&mut said, s.program, there, has, at);
        (said.program, said.preview) = (set, s.preview);
        said
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// A scene cut to the program that isn't drawn yet: the program goes on with what it showed
    /// until it is; not for ever, not where there was nothing before, and not for one it shows
    /// already.
    #[test]
    fn a_scene_not_drawn_yet_is_waited_for() {
        let t0 = Instant::now();
        let at = |ms| (t0 + MS(ms), MS(500));
        let all = |_: u32| true;
        let but = |late: u32| move |id: u32| id != late;
        let mut p = OnProgram::default();
        // The first thing on the program, drawn or not: nothing to show in its place.
        assert_eq!(p.step(Some(7), all, but(7), at(0)), Some(7));
        assert_eq!(p.step(Some(1), all, all, at(33)), Some(1));
        // Scene 7 comes, and is drawn two frames later.
        assert_eq!(p.step(Some(7), all, but(7), at(66)), Some(1));
        assert_eq!(p.step(Some(7), all, but(7), at(100)), Some(1));
        assert_eq!(p.step(Some(7), all, all, at(133)), Some(7));
        // On the program already: it stays, whoever draws it next.
        assert_eq!(p.step(Some(7), all, but(7), at(166)), Some(7));
        // One that is never drawn: shown as it is after the longest wait.
        assert_eq!(p.step(Some(8), all, but(8), at(200)), Some(7));
        assert_eq!(p.step(Some(8), all, but(8), at(699)), Some(7));
        assert_eq!(p.step(Some(8), all, but(8), at(700)), Some(8));
        // What was shown is gone; nothing is wanted; no wait is set.
        assert_eq!(p.step(Some(9), but(8), but(9), at(800)), Some(9));
        assert_eq!(p.step(None, all, all, at(833)), None);
        assert_eq!(p.step(Some(1), all, all, at(866)), Some(1));
        let none = (t0 + MS(900), Duration::ZERO);
        assert_eq!(p.step(Some(7), all, but(7), none), Some(7));
    }

    /// A transition to a scene that isn't drawn yet begins once it is, a luma wipe with its
    /// pattern too; one under way to a scene that is drawn is let alone.
    #[test]
    fn a_transition_waits_for_its_scene() {
        let sw = Switcher::start(SwitcherConfig {
            name: "WaitsForAScene".into(),
            width: 320,
            height: 180,
            mdns: Some(false),
            gpu: false,
            ..Default::default()
        })
        .unwrap();
        let state = sw.shared.state.lock_ok().clone();
        let t0 = Instant::now();
        let luma = Kind::Luma {
            pattern: 9,
            soft: 0.1,
            invert: false,
        };
        let of = |p: &mut OnProgram, kind, late: u32, ms| {
            let mut s = state.clone();
            (s.program, s.preview) = (Some(1), Some(7));
            (s.kind, s.position, s.running) = (kind, 0.25, true);
            let at = (t0 + MS(ms), MS(500));
            p.hold(&mut s, Some(1), |_| true, |id| id != late, at);
            assert_eq!(s.program, Some(1));
            s.position
        };
        let mut p = OnProgram::default();
        assert_eq!(of(&mut p, Kind::Mix, 7, 0), 0.0);
        assert_eq!(of(&mut p, Kind::Mix, 0, 33), 0.25);
        assert_eq!(of(&mut p, luma, 9, 66), 0.0);
        assert_eq!(of(&mut p, luma, 9, 566), 0.25, "the longest wait is over");
        assert_eq!(of(&mut p, Kind::Mix, 9, 600), 0.25, "no pattern in a mix");
        // Under way, the scene is drawn no more (its GPU is lost): the transition keeps its
        // place, and at its end the scene is no new one.
        assert_eq!(of(&mut p, Kind::Mix, 7, 633), 0.25);
        assert_eq!(of(&mut p, Kind::Mix, 7, 666), 0.25);
        let mut over = state.clone();
        (over.program, over.preview) = (Some(7), Some(1));
        (over.kind, over.position, over.running) = (Kind::Mix, 0.0, false);
        let at = (t0 + MS(700), MS(500));
        p.hold(&mut over, Some(7), |_| true, |id| id != 7, at);
        assert_eq!(over.program, Some(7));
    }

    /// Each is made after what it shows: a scene after those inside it and the shots in it, a
    /// shot after the scene it shows, whether that is in use otherwise or not; and a ring of
    /// scenes has an end.
    #[test]
    fn what_is_shown_is_made_before_what_shows_it() {
        use crate::scene::{Item, ItemSource};
        let of = |ids: &[u32]| -> Vec<Item> {
            let layer = |&id: &u32| Item {
                source: ItemSource::Input(id),
                ..Default::default()
            };
            ids.iter().map(layer).collect()
        };
        let defs = BTreeMap::from([
            (10, of(&[11, 5])),
            (11, of(&[2])),
            (12, of(&[1])),
            (20, of(&[21])),
            (21, of(&[20])),
        ]);
        // Shot 5 is of scene 12, 6 of camera 1, 7 of scene 10.
        let camera = |id: u32| match id {
            5 => Some(12),
            6 => Some(1),
            7 => Some(10),
            _ => None,
        };
        let order = |scenes: Option<&[u32]>, shots: &[u32]| {
            let set = |ids: &[u32]| ids.iter().copied().collect::<BTreeSet<u32>>();
            in_order(scenes.map(set).as_ref(), &set(shots), &defs, &camera)
        };
        use Make::{Scene, Shot};
        assert_eq!(
            order(Some(&[10]), &[5, 6, 7]),
            [Scene(11), Scene(12), Shot(5), Scene(10), Shot(6), Shot(7)]
        );
        // (No scene is made here.)
        assert_eq!(order(None, &[5]), [Shot(5)]);
        assert_eq!(order(Some(&[20]), &[]), [Scene(21), Scene(20)]);
    }

    /// Whether a scene its thread draws has a picture of this time in use is known by that
    /// picture's number: the one it was left with the last time is not.
    #[test]
    fn a_picture_of_the_last_time_is_known() {
        let (_sw, inputs, ids) = taken_out("LastTimesPicture", (320, 180), |sw| {
            vec![sw.add_input("Scene", Source::Feed).unwrap()]
        });
        let (scene, slot) = (ids[0], &inputs[&ids[0]]);
        let grey = |y| Arc::new(Frame::solid(320, 180, Ycc(y, 128, 128)));
        let period = MS(40);
        let frames = Instant::now() + Duration::from_secs(3600);
        let has = |k: u32, first| {
            let pics = Pictures::pick(&inputs, frames + period * k, period);
            assert!(pics.picture(scene).is_some());
            made_since(first, pics.get(scene), pics.frame())
        };
        store_for(slot, grey(50), (frames, period), None);
        assert!(!has(0, None), "of the last time it was in use");
        // In use again: drawn ahead of frame 2.
        store_for(slot, grey(90), (frames + period * 2, period), None);
        let first = Some(First {
            seq: slot.pics.store.lock_ok().last(),
            due: frames + period * 2,
        });
        assert!(!has(1, first));
        assert!(has(2, first));
    }

    /// A scene with a picture delay of its own that comes into use again shows nothing of the
    /// last time: its first new picture until the second is as late as the delay says, then each
    /// that late; and it counts as drawn from when its pictures are.
    #[test]
    fn a_delayed_scene_shows_nothing_of_the_last_time() {
        let (_sw, inputs, ids) = taken_out("DelayedScene", (320, 180), |sw| {
            vec![sw.add_input("Scene", Source::Feed).unwrap()]
        });
        let (scene, slot) = (ids[0], &inputs[&ids[0]]);
        slot.pics.hold_ms.store(120, Ordering::Relaxed);
        let period = MS(40);
        let start = Instant::now() + Duration::from_secs(3600);
        let make = |k: u32, y: u8| {
            let f = Arc::new(Frame::solid(320, 180, Ycc(y, 128, 128)));
            store_for(slot, f, (start + period * k, period), None);
        };
        let pick = |k: u32| Pictures::pick(&inputs, start + period * k, period);
        for k in 0..4u32 {
            make(k, 50 + k as u8);
            pick(k);
        }
        // Nobody showed it for ten frames; from frame 14 on it is shown.
        let mut first = None;
        for k in 14..24u32 {
            if first.is_none() {
                slot.pics.store.lock_ok().anew(&mut Gone::new());
            }
            make(k, 100 + k as u8);
            let seq = slot.pics.store.lock_ok().last();
            let due = start + period * k;
            first.get_or_insert(First { seq, due });
            let pics = pick(k);
            let shown = pics.picture(scene).expect("a picture").y()[0];
            assert_eq!(u32::from(shown), 100 + (k - 3).max(14), "frame {k}");
            let drawn = made_since(first, pics.get(scene), pics.frame());
            assert_eq!(drawn, k >= 17, "frame {k}");
        }
    }

    /// A scene inside another is shown as on a bus, through its own filters: where that one is
    /// drawn on a thread, on the frame clock (which has its picture of the frame, and runs no
    /// filters for it), and in a tile of the multiview.
    #[test]
    fn a_scene_inside_another_has_its_filters() {
        use crate::scene::{Item, ItemSource};
        let (w, h) = (320, 180);
        let (_sw, inputs, ids) = taken_out("FilteredInside", (w, h), |sw| {
            let add = |n| sw.add_input(n, Source::Feed).unwrap();
            vec![add("Camera"), add("Inner"), add("Outer")]
        });
        let [camera, inner, outer] = ids[..] else {
            panic!("three inputs")
        };
        let brighter = json!([{"type": "correct", "brightness": 0.2}]);
        let brighter = crate::filter::items_from_json(&brighter).unwrap();
        let brighter = Arc::new(crate::filter::Chain::new(brighter, None).unwrap());
        *inputs[&inner].pics.filters.lock_ok() = Some(brighter.clone());
        let half = |id, x| Item {
            source: ItemSource::Input(id),
            rect: (x, 0.0, 0.5, 1.0),
            ..Default::default()
        };
        // The scene inside on the left, the camera itself on the right.
        let defs = BTreeMap::from([
            (inner, vec![half(camera, 0.0), half(camera, 0.5)]),
            (outer, vec![half(inner, 0.0), half(camera, 0.5)]),
        ]);
        let grey = Arc::new(Frame::solid(w, h, Ycc(90, 128, 128)));
        let bright = brighter.apply(&grey, 0.0);
        assert!(bright.y()[0] > 110);
        let frame = (Instant::now() + Duration::from_secs(3600), MS(40));
        let at = frame.0 - MS(10);
        comes(
            &inputs[&camera],
            (grey.clone(), grey.clone()),
            Some(7),
            at,
            at,
        );
        let mut pics = Pictures::pick(&inputs, frame.0, frame.1);
        let looks_right = |f: &Frame, what: &str| {
            let across = |x: usize| f.y()[f.width * (f.height / 2) + x];
            let (left, right) = (across(f.width / 4), across(f.width * 3 / 4));
            assert!(left.abs_diff(bright.y()[0]) <= 2, "{what}: {left}");
            assert!(right.abs_diff(90) <= 2, "{what}: {right}");
        };
        let mut drawer = SceneDrawer::default();
        let draw = |pics: &Pictures, drawer: &mut SceneDrawer| {
            let mut drawn = BTreeMap::new();
            draw_scene(outer, &defs, pics, w, h, 0, &mut drawn, drawer);
            drawn.remove(&outer).expect("drawn")
        };
        let made = draw(&pics, &mut drawer);
        looks_right(&made.pic, "on a thread");
        assert_eq!(*made.inside, Inside::from([(camera, 7)]));
        let tile = scene_small(outer, (w / 2, h / 2), &defs, &pics, 0).expect("drawn");
        looks_right(&tile, "a tile");
        // As the frame clock does it: the inner one first, its picture through its filters.
        drawer.keep_alpha = true;
        let inside = Arc::new(Inside::from([(camera, 7)]));
        pics.drawn(inner, (Arc::new(bright.clone()), grey), inside, frame);
        let made = draw(&pics, &mut drawer);
        looks_right(&made.pic, "on the frame clock");
        assert_eq!(*made.inside, Inside::from([(camera, 7)]));
    }

    /// A scene as the frame clock draws it, kept on the GPU, is the one the thread draws of the
    /// same pictures and reads back: every sample, its alpha too, where it covers only a part of
    /// the canvas; and it goes into the program as that one does.
    #[cfg(feature = "gpu")]
    #[test]
    fn a_scene_drawn_on_the_clock_is_the_threads() {
        use crate::gpu::{Layer, Scene as Whole};
        use crate::scene::{Item, ItemSource};
        let _one = crate::GPU_TESTS.lock_ok();
        let (w, h) = (640, 360);
        let mut g = match crate::gpu::Gpu::new(w, h) {
            Ok(g) => g,
            Err(e) => {
                idn_common::testing::skip("gpu", e);
                return;
            }
        };
        let (sw, inputs, ids) = taken_out("ClockAndThread", (w, h), |sw| {
            let add = |n| sw.add_input(n, Source::Feed).unwrap();
            vec![add("Camera"), add("Title"), add("Scene")]
        });
        let [camera, title, scene] = ids[..] else {
            panic!("three inputs")
        };
        let ramp = |step: usize, alpha: bool| {
            let mut f = Frame::black(w, h);
            for (i, y) in f.y_mut().iter_mut().enumerate() {
                *y = 16 + ((i % w) * step + i / w) as u8 % 200;
            }
            f.a = alpha.then(|| (0..w * h).map(|i| (i % w * 255 / w) as u8).collect());
            Arc::new(f)
        };
        let layer = |id, rect, rotation| Item {
            source: ItemSource::Input(id),
            rect,
            rotation,
            ..Default::default()
        };
        // Nothing on the right edge; the title see-through on one side; one layer turned.
        let items = vec![
            layer(camera, (0.0, 0.0, 0.7, 0.8), 0.0),
            layer(title, (0.1, 0.5, 0.6, 0.4), 0.0),
            layer(camera, (0.5, 0.1, 0.3, 0.3), 12.0),
        ];
        let defs = BTreeMap::from([(scene, items)]);
        let frame = (Instant::now() + Duration::from_secs(3600), MS(40));
        let at = frame.0 - MS(10);
        for (id, f) in [(camera, ramp(3, false)), (title, ramp(1, true))] {
            comes(&inputs[&id], (f.clone(), f), None, at, at);
        }
        let mut pics = Pictures::pick(&inputs, frame.0, frame.1);
        // The thread's, read back.
        let mut thread = SceneDrawer {
            gpu: Some(g.scene_drawer()),
            ..SceneDrawer::default()
        };
        let mut drawn = BTreeMap::new();
        draw_scene(scene, &defs, &pics, w, h, 0, &mut drawn, &mut thread);
        let threads = drawn.remove(&scene).expect("drawn").pic;
        assert!(!threads.deferred());
        // The clock's.
        let mut drawer = SceneDrawer {
            gpu: Some(g.scene_drawer()),
            keep_alpha: true,
            ..SceneDrawer::default()
        };
        let usage = Usage {
            scenes: BTreeSet::from([scene]),
            ..Usage::default()
        };
        let mut scenes = ClockScenes::new(true);
        assert!(scenes.begin(&sw.shared, true));
        let mine = (&usage, &defs);
        scenes.foresee(mine, &pics, &drawer, (w, h));
        assert!(scenes.draws(scene));
        scenes.draw(&sw.shared, mine, &mut pics, &mut drawer, (w, h), frame);
        let clocks = pics.picture(scene).expect("drawn");
        assert!(clocks.deferred(), "left on the GPU");
        let read = clocks.pixels();
        assert!(read.y() == threads.y() && read.cb() == threads.cb() && read.cr() == threads.cr());
        let (alpha, its) = (read.a.as_ref().expect("alpha"), threads.a.as_ref());
        assert!(Some(alpha) == its);
        assert!(alpha.contains(&0) && alpha.contains(&255));
        // In the program.
        let mut program = |pic: &Arc<Frame>| {
            g.compose(&Whole {
                width: w,
                height: h,
                program: Layer::fitted(pic.clone(), w, h),
                transition: None,
                ftb: 0.0,
                pattern: None,
                stinger: None,
            })
            .unwrap()
        };
        assert!(program(&clocks) == program(&threads));
    }

    /// Scenes and shots drawn on the frame clock's GPU: a scene is made of the frame's own
    /// pictures and has their times, as is what is picked of it from then on; and a virtual
    /// shot's own filters are on it, on a bus and in a scene.
    #[cfg(feature = "gpu")]
    #[test]
    fn a_frame_has_its_scenes_and_shots_of_its_own_pictures() {
        use crate::scene::{Item, ItemSource};
        let _one = crate::GPU_TESTS.lock_ok();
        let (w, h) = (640, 360);
        let g = match crate::gpu::Gpu::new(w, h) {
            Ok(g) => g,
            Err(e) => {
                idn_common::testing::skip("gpu", e);
                return;
            }
        };
        let (sw, inputs, ids) = taken_out("ClockScenes", (w, h), |sw| {
            let camera = sw.add_input("Camera", Source::Feed).unwrap();
            let whole = Source::Virtual {
                input: camera,
                view: View::WHOLE,
            };
            let shot = sw.add_input("Shot", whole).unwrap();
            // (Without its worker.)
            let worker = sw.slot(shot).unwrap();
            worker.link.stop.store(true, Ordering::Relaxed);
            vec![camera, shot, sw.add_input("Scene", Source::Feed).unwrap()]
        });
        let [camera, shot, scene] = ids[..] else {
            panic!("three inputs")
        };
        let sh = &sw.shared;
        let brighter = json!([{"type": "correct", "brightness": 0.2}]);
        let brighter = crate::filter::items_from_json(&brighter).unwrap();
        let brighter = Arc::new(crate::filter::Chain::new(brighter, None).unwrap());
        *inputs[&shot].pics.filters.lock_ok() = Some(brighter.clone());
        sh.comp.gpu_filters.install(g.filter_gpu());
        let layer = |id, rect| Item {
            source: ItemSource::Input(id),
            rect,
            ..Default::default()
        };
        // The camera on the left, its shot on the right.
        let halves = [
            layer(camera, (0.0, 0.0, 0.5, 1.0)),
            layer(shot, (0.5, 0.0, 0.5, 1.0)),
        ];
        let defs = BTreeMap::from([(scene, halves.to_vec())]);
        let usage = Usage {
            scenes: BTreeSet::from([scene]),
            shots_in_scenes: BTreeSet::from([shot]),
            shots_filtered: BTreeSet::from([shot]),
            ..Usage::default()
        };
        let mut drawer = SceneDrawer {
            gpu: Some(g.scene_drawer()),
            keep_alpha: true,
            ..SceneDrawer::default()
        };
        let mut scenes = ClockScenes::new(true);
        assert!(scenes.begin(sh, true));
        let (t0, period) = (Instant::now() + Duration::from_secs(3600), MS(40));
        for (k, y) in [(1u32, 60u8), (2, 90), (3, 120)] {
            let frame = (t0 + period * k, period);
            let came = Arc::new(Frame::solid(w, h, Ycc(y, 128, 128)));
            let (time, at) = (i64::from(y), frame.0 - MS(10));
            comes(
                &inputs[&camera],
                (came.clone(), came.clone()),
                Some(time),
                at,
                at,
            );
            let mut pics = Pictures::pick(&inputs, frame.0, period);
            let mine = (&usage, &defs);
            scenes.draw(sh, mine, &mut pics, &mut drawer, (w, h), frame);
            assert!(scenes.has(sh, scene, &pics) && scenes.cuts(shot));
            let bright = brighter.apply(&came, 0.0).y()[0];
            assert!(bright > y + 20, "{bright}");
            let near = |got: u8, want: u8| got.abs_diff(want) <= 2;
            let cut = pics.whole_shot(shot).expect("cut").pixels();
            assert!(near(cut.y()[w * h / 2], bright), "frame {k}: the shot");
            let made = pics.get(scene).expect("an input");
            let drawn = made.pic.as_ref().expect("drawn").pixels();
            let across = |x: usize| drawn.y()[w * (h / 2) + x];
            assert!(near(across(w / 4), y), "frame {k}: {}", across(w / 4));
            assert!(near(across(w * 3 / 4), bright), "frame {k}: its shot");
            assert_eq!(
                made.inside.as_deref(),
                Some(&Inside::from([(camera, time)]))
            );
            // On a bus, in the program and in a mix, the shot is the one cut out.
            let mut state = sh.state.lock_ok().clone();
            state.program = Some(shot);
            let black = Arc::new(Frame::black(w, h));
            let none = BTreeMap::new();
            let on = gpu_scene(&state, &pics, w, h, &black, &none, frame.0);
            let whole = pics.whole_shot(shot).expect("cut");
            assert!(Arc::ptr_eq(&on.program.pic, whole));
        }
        // A frame that is left out: what is made beside the program has the shots cut out for
        // the one before, not their workers' small ones.
        let mut pics = Pictures::pick(&inputs, t0 + period * 4, period);
        assert!(pics.whole_shot(shot).is_none());
        scenes.left_out(&mut pics);
        let cut = pics.whole_shot(shot).expect("the last one").pixels();
        let bright = brighter.apply(&Frame::solid(w, h, Ycc(120, 128, 128)), 0.0);
        assert!(cut.y()[w * h / 2].abs_diff(bright.y()[0]) <= 2);
        // Without its filters on the GPU, the worker's picture, which has them, is taken: never
        // the camera's without.
        sh.comp.gpu_filters.remove();
        let frame = (t0 + period * 5, period);
        let mut pics = Pictures::pick(&inputs, frame.0, period);
        scenes.draw(sh, (&usage, &defs), &mut pics, &mut drawer, (w, h), frame);
        assert!(pics.whole_shot(shot).is_none() && !scenes.cuts(shot));
        assert!(!scenes.shots_cut().contains(&shot));
    }
}
