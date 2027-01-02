//! What is in use this frame: one [`Usage`], made once per tick
//! from the state, the scenes and the inputs, for tally, the compositor's chroma choice,
//! the multiview and the virtual shots' workers. The one rule for "on air" (by
//! design): everything visible is on air. That is the program with what it shows; the
//! preview with what it shows while a transition runs (a stinger's too, for as long as it
//! runs, before and after its cut point); and a stinger's clip while it plays.

use super::*;
use crate::multiview::TileKind;
use crate::scene::{Item, ItemSource, MAX_DEPTH};
use std::collections::BTreeSet;

/// Scenes' layers, by the scene input's id.
type Scenes = BTreeMap<u32, Vec<Item>>;

/// Filters run on the GPU on pictures of so many samples across, or a multiple of them.
const FILTERS_WIDE: usize = 8;

/// What the usage needs to know of one input.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct InputFacts {
    /// The input it shows: a preset input's camera, a virtual shot's or a delay's input.
    pub(super) follows: Option<u32>,
    /// A delay input (what it shows is then wanted whole, and drawn when a scene).
    pub(super) delay: bool,
    /// A virtual shot.
    pub(super) shot: bool,
    /// Recorded on its own (an ISO).
    pub(super) iso: bool,
    /// Received at full size for a reason of its own: recorded (an ISO or sound tracks),
    /// kept active, or a camera moved over its own connection.
    pub(super) kept: bool,
    /// Filters on it (a scene with filters is drawn, never passed through, §S.12).
    pub(super) filtered: bool,
    /// Those of a scene run on the GPU where the frame clock draws it.
    pub(super) filters_on_gpu: bool,
    /// Its pictures held back by its delays (§S.28).
    pub(super) delayed: bool,
}

impl InputFacts {
    /// The facts of `slot` now. `held`: received for a reason that isn't in the slot (a track
    /// of a sound-track recording, a camera moved over its own connection). `on_gpu`: the frame
    /// clock draws the scenes on the GPU.
    fn of(slot: &Slot, held: bool, on_gpu: bool) -> InputFacts {
        let (follows, delay) = match slot.source() {
            Source::Ptz { camera, .. } => (Some(*camera), false),
            Source::Virtual { input, .. } => (Some(*input), false),
            Source::Delay { input, .. } => (Some(*input), true),
            _ => (None, false),
        };
        let iso = !slot.rec.iso.lock_ok().is_empty();
        InputFacts {
            follows,
            delay,
            shot: matches!(slot.source(), Source::Virtual { .. }),
            iso,
            kept: iso || held || slot.link.keep_active.load(Ordering::Relaxed),
            filtered: slot.pics.filters.lock_ok().is_some(),
            #[cfg(feature = "gpu")]
            filters_on_gpu: on_gpu && slot.pics.gpu_filters.takes(FILTERS_WIDE),
            #[cfg(not(feature = "gpu"))]
            filters_on_gpu: on_gpu,
            delayed: !hold_of(slot).is_zero(),
        }
    }
}

/// Every input's facts now, by id.
pub(super) fn facts_of(
    sh: &Shared,
    inputs: &BTreeMap<u32, Arc<Slot>>,
) -> BTreeMap<u32, InputFacts> {
    // (These locks let go, one after the other, before any input's is taken.)
    let mut held: BTreeSet<u32> = sh
        .cams
        .cameras
        .lock_ok()
        .iter()
        .filter(|(_, c)| c.control == crate::ptz::Control::Network)
        .map(|(id, _)| *id)
        .collect();
    let tracks = sh.sound.tracks.lock_ok();
    held.extend(tracks.iter().flat_map(|r| &r.inputs));
    drop(tracks);
    let on_gpu = sh.clock.scenes_left.lock_ok().is_some();
    inputs
        .iter()
        .map(|(id, slot)| (*id, InputFacts::of(slot, held.contains(id), on_gpu)))
        .collect()
}

/// What the usage looks at besides the state, the scenes and the inputs: the views drawn
/// this frame and where the mixes and the preview are composed.
#[derive(Debug, Clone, Default)]
pub(super) struct UsageViews {
    /// The multiview's tiles while it is drawn, each with its picture's size (even width).
    pub(super) tiles: Vec<(TileKind, (u32, u32))>,
    /// Scenes whose thumbnail was asked for lately.
    pub(super) thumbs: Vec<u32>,
    /// The mixes composed on the GPU (a mix's bus is then not taken whole on the CPU).
    pub(super) mixes_on_gpu: bool,
    /// A preview output is sent (its bus is taken whole on the CPU).
    pub(super) preview_out: bool,
    /// The virtual shots the frame clock cut out itself for the last frame (`ClockScenes`).
    pub(super) shots_cut: BTreeSet<u32>,
}

impl UsageViews {
    /// The views as they are now (`shots_cut` as there). Thumbnails asked for longer ago than
    /// they are kept are forgotten here.
    pub(super) fn now(
        sh: &Shared,
        inputs: &BTreeMap<u32, Arc<Slot>>,
        shots_cut: BTreeSet<u32>,
    ) -> UsageViews {
        let mut tiles = Vec::new();
        if multiview_wanted(sh) {
            for t in layout_of(sh, inputs) {
                let (tw, th) = crate::multiview::picture_size(t.pixels());
                tiles.push((t.kind, ((tw as u32 + 1) & !1, th as u32)));
            }
        }
        let thumbs = {
            let mut wanted = sh.mv.thumbs_wanted.lock_ok();
            let now = Instant::now();
            wanted.retain(|_, until| *until > now);
            wanted.keys().copied().collect()
        };
        UsageViews {
            tiles,
            thumbs,
            mixes_on_gpu: sh.comp.mixes_on_gpu.load(Ordering::Relaxed),
            preview_out: sh.outs.preview_out.is_some(),
            shots_cut,
        }
    }
}

/// Which inputs (scenes too) are in use this frame, and how.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Usage {
    /// On air: in the program picture this frame ([`on_air_and_preview`]). Tally red.
    pub(super) on_air: BTreeSet<u32>,
    /// On preview: the preview's scene with what it shows. Tally green.
    pub(super) on_preview: BTreeSet<u32>,
    /// Looked at by this frame's compositor and the multiview: on air, on preview, and
    /// the multiview's input and scene tiles with what they show (a mix's tile is not this
    /// compositor's). The compositor's chroma is chosen from these (§S.2a).
    pub(super) live: BTreeSet<u32>,
    /// Received at full size (§S.3): everything a bus's scene holds, shown or hidden (a
    /// hidden layer shown is ready at once), the mixes' buses too, stinger clips and luma
    /// wipes' patterns, the input heard or soloed, and inputs kept for their own reasons.
    pub(super) held: BTreeSet<u32>,
    /// Inputs the multiview or a scene's thumbnail shows, each at the largest size it is
    /// shown at.
    pub(super) tiles: BTreeMap<u32, (u32, u32)>,
    /// Inputs the CPU takes whole each frame: shown in a drawn (not passed through) scene
    /// on a bus, shown by a delay, a stinger clip, the luma wipe's pattern, a mix's bus
    /// while the mixes are composed on the CPU, the preview's while a preview output is
    /// sent. (A virtual shot not in here is made small: the GPU crops it itself.)
    pub(super) whole: BTreeSet<u32>,
    /// The scenes to draw at the program's size ([`drawn_scenes_of`]).
    pub(super) scenes: BTreeSet<u32>,
    /// The virtual shots shown in a scene that is drawn, on a mix's bus too.
    pub(super) shots_in_scenes: BTreeSet<u32>,
    /// Those with filters of their own on a bus as they are: the filters run on the whole
    /// shot, not on what the GPU crops out of the camera's picture as it composes.
    pub(super) shots_filtered: BTreeSet<u32>,
}

impl Usage {
    /// This frame's usage, from the state `s` (its buses as set, scenes not resolved),
    /// the scenes, the inputs' facts and the views.
    pub(super) fn of(
        s: &State,
        scenes: &Scenes,
        facts: &BTreeMap<u32, InputFacts>,
        views: &UsageViews,
    ) -> Usage {
        let shown = |id: Option<u32>| shown_by(id, scenes, facts);
        let (on_air, on_preview) = on_air_and_preview(s, scenes, facts);
        let mut live = on_air.clone();
        live.extend(on_preview.iter().copied());
        // The multiview's tiles, each input at its tile's size (a scene's at its tile's).
        let mut tiles: BTreeMap<u32, (u32, u32)> = BTreeMap::new();
        for &(kind, size) in &views.tiles {
            let ids = match kind {
                TileKind::Input(id) | TileKind::Scene(id) => {
                    let ids = shown(Some(id));
                    live.extend(ids.iter().copied());
                    ids
                }
                TileKind::Mix(id) => shown(s.mixes.get(&id).and_then(|m| m.tile_bus(s.program))),
                TileKind::Program | TileKind::Preview => BTreeSet::new(),
            };
            for id in ids {
                let e = tiles.entry(id).or_insert(size);
                *e = (e.0.max(size.0), e.1.max(size.1));
            }
        }
        // Scenes whose thumbnail was asked for lately: their inputs at a thumbnail's size.
        for &scene in &views.thumbs {
            for id in shown(Some(scene)) {
                tiles.entry(id).or_insert((THUMB.0 as u32, THUMB.1 as u32));
            }
        }
        Usage {
            on_air,
            on_preview,
            live,
            held: held_of(s, scenes, facts),
            tiles,
            whole: whole_of(s, scenes, facts, views),
            scenes: {
                let mut drawn = drawn_scenes_of(s, scenes, facts);
                drawn.retain(|id| scenes.contains_key(id));
                drawn
            },
            shots_in_scenes: shots_in_scenes(s, scenes, facts),
            shots_filtered: {
                let shown = buses_of(s).into_iter();
                let filtered = |id: &u32| facts.get(id).is_some_and(|f| f.shot && f.filtered);
                shown
                    .filter_map(|b| resolved(b, scenes, facts))
                    .filter(filtered)
                    .collect()
            },
        }
    }
}

/// A transition under way: running, or its position moved off the start by hand (any
/// kind, a cut's T-bar and a stinger too).
pub(super) fn under_way(s: &State) -> bool {
    s.running || s.position > 0.0
}

/// Whether the preview's picture is blended into the program's this frame: a mix, wipe,
/// dip, zoom or luma wipe under way (not a cut; not a stinger, whose clip covers the swap).
pub(super) fn blending(s: &State) -> bool {
    s.position > 0.0 && s.kind != Kind::Cut && !matches!(s.kind, Kind::Stinger(_))
}

/// The stinger's clip input while its transition runs (§S.14).
pub(super) fn clip_of(s: &State) -> Option<u32> {
    match s.kind {
        Kind::Stinger(n) if under_way(s) => stinger_of(s, n).map(|st| st.input),
        _ => None,
    }
}

/// On air and on preview (the one rule: everything visible is on air):
/// the program with what it shows; the preview with what it shows while a transition is
/// under way ([`under_way`]: any kind, a stinger's from start to end, its cut point too);
/// the stinger's clip with what it shows while it plays. On preview: the preview with
/// what it shows, whether or not it is on air too.
pub(super) fn on_air_and_preview(
    s: &State,
    scenes: &Scenes,
    facts: &BTreeMap<u32, InputFacts>,
) -> (BTreeSet<u32>, BTreeSet<u32>) {
    let on_preview = shown_by(s.preview, scenes, facts);
    let mut on_air = shown_by(s.program, scenes, facts);
    if under_way(s) {
        on_air.extend(on_preview.iter().copied());
    }
    on_air.extend(shown_by(clip_of(s), scenes, facts));
    (on_air, on_preview)
}

/// `id` with everything it shows: a scene's shown layers (a scene inside it with its
/// own, the inner scene's id too), and the input a preset input, a virtual shot or a
/// delay shows, with what that shows (§S.21). Empty for `None`.
pub(super) fn shown_by(
    id: Option<u32>,
    scenes: &Scenes,
    facts: &BTreeMap<u32, InputFacts>,
) -> BTreeSet<u32> {
    walk(id, scenes, facts, true)
}

/// As [`shown_by`], hidden layers too.
fn held_by(id: Option<u32>, scenes: &Scenes, facts: &BTreeMap<u32, InputFacts>) -> BTreeSet<u32> {
    walk(id, scenes, facts, false)
}

/// `id` with what it shows through scenes (only their shown layers with `shown_only`)
/// and what preset inputs, shots and delays follow; scenes nest at most
/// [`MAX_DEPTH`] deep.
fn walk(
    id: Option<u32>,
    scenes: &Scenes,
    facts: &BTreeMap<u32, InputFacts>,
    shown_only: bool,
) -> BTreeSet<u32> {
    let mut out = BTreeSet::new();
    let mut todo: Vec<(u32, usize)> = id.map(|i| (i, 0)).into_iter().collect();
    while let Some((i, depth)) = todo.pop() {
        if !out.insert(i) {
            continue;
        }
        if depth <= MAX_DEPTH
            && let Some(items) = scenes.get(&i)
        {
            for it in items.iter().filter(|it| it.visible || !shown_only) {
                if let ItemSource::Input(src) = it.source {
                    todo.push((src, depth + 1));
                }
            }
        }
        if let Some(src) = facts.get(&i).and_then(|f| f.follows) {
            todo.push((src, depth));
        }
    }
    out
}

/// What is received at full size ([`Usage::held`]).
fn held_of(s: &State, scenes: &Scenes, facts: &BTreeMap<u32, InputFacts>) -> BTreeSet<u32> {
    let mut roots: Vec<Option<u32>> = vec![s.program, s.preview];
    // (A following mix's are the program's: the two it was made on stayed received at full
    // size for as long as it was there.)
    roots.extend(s.mixes.values().flat_map(|m| m.buses(s.program, s.preview)));
    // Stinger clips and luma wipes' patterns: kept ready at full size (§S.14).
    roots.extend(s.stingers.iter().flatten().map(|st| Some(st.input)));
    for k in std::iter::once(s.kind).chain(s.mixes.values().map(|m| m.kind)) {
        if let Kind::Luma { pattern, .. } = k {
            roots.push(Some(pattern));
        }
    }
    // Heard, soloed; recorded, kept active, a camera moved over its own connection.
    if let AudioSource::Input(i) = s.audio {
        roots.push(Some(i));
    }
    roots.extend(s.monitor.solo.iter().map(|&i| Some(i)));
    roots.extend(
        facts
            .iter()
            .filter(|(_, f)| f.kept)
            .map(|(id, _)| Some(*id)),
    );
    let mut held = BTreeSet::new();
    for id in roots {
        held.extend(held_by(id, scenes, facts));
    }
    held
}

/// What is drawn at the program's size (with the scenes inside each): the buses' scenes,
/// stinger clips, the luma wipe's pattern, ISOs, what other inputs show (a delay input, a
/// virtual shot cut out of it), and of those inside a mix's scenes the ones whose own filters
/// can't be run as the mix is drawn (ids that are not scenes are passed over there). For a frame,
/// by its own state ([`Usage::scenes`]). Called by the
/// scene worker itself too, with the state as it is when it draws: it draws ahead of the
/// frame, and a usage the frame clock made would be up to a frame behind a cut to a scene not
/// drawn yet.
pub(super) fn drawn_scenes_of(
    s: &State,
    scenes: &Scenes,
    facts: &BTreeMap<u32, InputFacts>,
) -> BTreeSet<u32> {
    let mut drawn: BTreeSet<u32> = [s.program, s.preview].into_iter().flatten().collect();
    drawn.extend(s.stingers.iter().flatten().map(|st| st.input));
    if let Kind::Luma { pattern, .. } = s.kind {
        drawn.insert(pattern);
    }
    for (id, f) in facts {
        if f.iso {
            drawn.insert(*id);
        }
        // (Whether it is on a bus or not: its own pictures are made of it for its tile.)
        drawn.extend(f.follows);
    }
    // (A mix draws its scenes at its own size, with their filters and picture delays
    // ([`MixScenes`]); one that follows the program shows what the program does.)
    for m in s.mixes.values().filter(|m| !m.follow) {
        let there = m.width.is_multiple_of(FILTERS_WIDE);
        let from_here = |id: &u32| {
            let f = facts.get(id);
            f.is_some_and(|f| f.filtered && !(f.filters_on_gpu && there))
        };
        let pattern = match m.kind {
            Kind::Luma { pattern, .. } => Some(pattern),
            _ => None,
        };
        let buses = m.buses(s.program, s.preview);
        for b in buses.into_iter().chain([pattern]) {
            let mut inside = shown_by(b, scenes, facts);
            if let Some(b) = b {
                inside.remove(&b);
            }
            drawn.extend(inside.into_iter().filter(from_here));
        }
    }
    drawn
}

/// The program's buses and the mixes'.
fn buses_of(s: &State) -> Vec<Option<u32>> {
    let mut buses = vec![s.program, s.preview];
    buses.extend(s.mixes.values().flat_map(|m| m.buses(s.program, s.preview)));
    buses
}

/// What bus `b` shows, a scene that passes one input through being that input
/// ([`resolve_with`]).
fn resolved(b: Option<u32>, scenes: &Scenes, facts: &BTreeMap<u32, InputFacts>) -> Option<u32> {
    resolve_with(
        b,
        scenes,
        |src| facts.contains_key(&src),
        |scene| facts.get(&scene).is_some_and(|f| !f.filtered),
    )
}

/// The virtual shots in the scenes that are drawn ([`Usage::shots_in_scenes`]).
fn shots_in_scenes(s: &State, scenes: &Scenes, facts: &BTreeMap<u32, InputFacts>) -> BTreeSet<u32> {
    let mut roots = buses_of(s);
    roots.extend(drawn_scenes_of(s, scenes, facts).into_iter().map(Some));
    let drawn: BTreeSet<u32> = roots
        .into_iter()
        .filter_map(|b| resolved(b, scenes, facts))
        .filter(|r| scenes.contains_key(r))
        .collect();
    let mut shots = BTreeSet::new();
    for scene in drawn {
        shots.extend(shown_by(Some(scene), scenes, facts));
    }
    shots.retain(|id| facts.get(id).is_some_and(|f| f.shot));
    shots
}

/// What the CPU takes whole ([`Usage::whole`]).
fn whole_of(
    s: &State,
    scenes: &Scenes,
    facts: &BTreeMap<u32, InputFacts>,
    views: &UsageViews,
) -> BTreeSet<u32> {
    let resolve = |b: Option<u32>| resolved(b, scenes, facts);
    let mut whole = BTreeSet::new();
    // Shown by a delay.
    whole.extend(facts.values().filter(|f| f.delay).filter_map(|f| f.follows));
    // In a scene on a bus that is drawn (not passed through): drawn there from it. A virtual
    // shot with filters on a bus as it is: from it too. But not one the frame clock cuts out
    // itself.
    let cut = |i: &u32| views.shots_cut.contains(i);
    for b in buses_of(s) {
        let Some(r) = resolve(b) else { continue };
        if scenes.contains_key(&r) {
            whole.extend(
                shown_by(Some(r), scenes, facts)
                    .into_iter()
                    .filter(|i| *i != r && !cut(i)),
            );
        } else if facts.get(&r).is_some_and(|f| f.shot && f.filtered) && !cut(&r) {
            whole.insert(r);
        }
    }
    whole.extend(s.stingers.iter().flatten().map(|st| st.input));
    if let Kind::Luma { pattern, .. } = s.kind {
        whole.insert(pattern);
    }
    if !views.mixes_on_gpu {
        for m in s.mixes.values() {
            whole.extend(
                m.buses(s.program, s.preview)
                    .into_iter()
                    .filter_map(resolve),
            );
        }
    }
    if views.preview_out {
        whole.extend(resolve(s.preview));
    }
    whole
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Cameras 1 and 2, a title 3, a stinger clip 4, a virtual shot 5 of camera 1; scene
    /// 10 shows camera 1, 11 camera 2, 12 camera 1 with the title keyed over it, 13 scene
    /// 11 inside it with the title, 14 the shot in a corner over camera 2.
    fn setup() -> (Scenes, BTreeMap<u32, InputFacts>) {
        let on = |id: u32| Item {
            source: ItemSource::Input(id),
            ..Default::default()
        };
        let corner = |id: u32| Item {
            source: ItemSource::Input(id),
            rect: (0.5, 0.5, 0.5, 0.5),
            ..Default::default()
        };
        let scenes: Scenes = BTreeMap::from([
            (10, vec![on(1)]),
            (11, vec![on(2)]),
            (12, vec![on(1), corner(3)]),
            (13, vec![on(11), corner(3)]),
            (14, vec![on(2), corner(5)]),
        ]);
        let mut facts: BTreeMap<u32, InputFacts> = [1, 2, 3, 4, 10, 11, 12, 13, 14]
            .into_iter()
            .map(|id| (id, InputFacts::default()))
            .collect();
        facts.insert(
            5,
            InputFacts {
                follows: Some(1),
                shot: true,
                ..Default::default()
            },
        );
        (scenes, facts)
    }

    /// The state with `program` and `preview`, at rest, a mix the next transition.
    fn state(program: Option<u32>, preview: Option<u32>) -> State {
        State {
            version: 1,
            program,
            preview,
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
            last_stage: LastStage::default(),
            mdns_fallback: None,
            net_wait: NET_WAIT,
            net_safety_pct: NET_SAFETY_PCT,
            take_feed: false,
            triggers: Vec::new(),
            stingers: vec![None; STINGERS],
            cut_done: false,
            mixes: BTreeMap::new(),
            monitor: Monitor::default(),
            chroma: crate::chroma::ChromaPrefs::default(),
            mixing: crate::mixing::MixingPrefs::default(),
        }
    }

    fn usage(s: &State) -> Usage {
        let (scenes, facts) = setup();
        Usage::of(s, &scenes, &facts, &UsageViews::default())
    }

    fn set(ids: &[u32]) -> BTreeSet<u32> {
        ids.iter().copied().collect()
    }

    /// At rest, then after a cut: only the program is on air; the preview is green.
    #[test]
    fn a_cut_puts_only_the_program_on_air() {
        let u = usage(&state(Some(10), Some(11)));
        assert_eq!(u.on_air, set(&[10, 1]));
        assert_eq!(u.on_preview, set(&[11, 2]));
        assert_eq!(u.live, set(&[1, 2, 10, 11]));
        let mut s = state(Some(10), Some(11));
        complete(&mut s);
        let u = usage(&s);
        assert_eq!(u.on_air, set(&[11, 2]));
        assert_eq!(u.on_preview, set(&[10, 1]));
    }

    /// Half way through a mix both buses are on air; the preview stays green too.
    #[test]
    fn a_mix_half_way_has_both_buses_on_air() {
        let mut s = state(Some(10), Some(11));
        (s.position, s.running) = (0.5, true);
        let u = usage(&s);
        assert_eq!(u.on_air, set(&[10, 1, 11, 2]));
        assert_eq!(u.on_preview, set(&[11, 2]));
        assert!(blending(&s));
        // Moved by hand (the T-bar, not running): the same.
        s.running = false;
        assert_eq!(usage(&s).on_air, set(&[10, 1, 11, 2]));
    }

    /// A stinger under way, before and after its cut point: the program, the incoming
    /// source and the clip are all on air (the incoming camera's tally is red from the
    /// start, the clip's too), and nothing is blended.
    #[test]
    fn a_stinger_puts_the_incoming_source_and_its_clip_on_air() {
        let mut s = state(Some(10), Some(11));
        s.stingers[0] = Some(Stinger {
            input: 4,
            duration: 1.0,
            cut: 0.5,
        });
        (s.kind, s.position, s.running) = (Kind::Stinger(1), 0.3, true);
        let u = usage(&s);
        assert!(u.on_air.contains(&2), "the incoming camera is red");
        assert!(u.on_air.contains(&4), "the clip is on air");
        assert_eq!(u.on_air, set(&[10, 1, 11, 2, 4]));
        assert!(u.live.contains(&4) && u.live.contains(&2));
        assert!(!blending(&s));
        assert_eq!(clip_of(&s), Some(4));
        // Past the cut point (program and preview swapped beneath the clip): the same.
        std::mem::swap(&mut s.program, &mut s.preview);
        (s.cut_done, s.position) = (true, 0.7);
        let u = usage(&s);
        assert_eq!(u.on_air, set(&[10, 1, 11, 2, 4]));
        // Ended: the new program only; the clip is held ready, no longer on air.
        complete(&mut s);
        let u = usage(&s);
        assert_eq!(u.on_air, set(&[11, 2]));
        assert_eq!(clip_of(&s), None);
        assert!(u.held.contains(&4));
    }

    /// A scene inside the program's scene: the inner scene and what it shows are on air,
    /// and the outer scene is drawn (the inner one with it).
    #[test]
    fn a_scene_inside_a_scene_is_on_air_with_what_it_shows() {
        let u = usage(&state(Some(13), None));
        assert_eq!(u.on_air, set(&[13, 11, 2, 3]));
        let (scenes, facts) = setup();
        assert!(drawn_scenes_of(&state(Some(13), None), &scenes, &facts).contains(&13));
        // The hidden-or-shown walk holds the inner scene too (received, ready).
        assert!(u.held.contains(&11) && u.held.contains(&2));
        // A virtual shot in a scene: it and its camera are on air, and it is taken whole
        // (drawn into the scene), unlike a shot a scene passes through.
        let u = usage(&state(Some(14), None));
        assert_eq!(u.on_air, set(&[14, 2, 5, 1]));
        assert!(u.whole.contains(&5));
        let (mut scenes, mut facts) = setup();
        let whole_shot = Item {
            source: ItemSource::Input(5),
            ..Default::default()
        };
        scenes.insert(15, vec![whole_shot]);
        facts.insert(15, InputFacts::default());
        let u = Usage::of(
            &state(Some(15), None),
            &scenes,
            &facts,
            &UsageViews::default(),
        );
        assert!(u.on_air.contains(&5) && u.on_air.contains(&1));
        assert!(!u.whole.contains(&5), "passed through: the GPU crops it");
    }

    /// The scenes to draw for a frame, and the virtual shots shown in them: as the frame's own
    /// state has them, so a scene cut to is among them at once. A shot with filters of its own
    /// is cut out whole on a bus too. The workers make no whole pictures of those the frame
    /// clock cut out itself.
    #[test]
    fn a_frame_knows_the_scenes_and_shots_to_draw() {
        let u = usage(&state(Some(10), Some(14)));
        assert_eq!(
            (&u.scenes, &u.shots_in_scenes),
            (&set(&[10, 14]), &set(&[5]))
        );
        assert!(u.shots_filtered.is_empty());
        let (scenes, mut facts) = setup();
        let mut s = state(Some(5), Some(1));
        let of = |s: &State, facts: &BTreeMap<u32, InputFacts>, cut: &[u32]| {
            let views = UsageViews {
                mixes_on_gpu: true,
                shots_cut: set(cut),
                ..Default::default()
            };
            Usage::of(s, &scenes, facts, &views)
        };
        let u = of(&s, &facts, &[]);
        assert!(u.scenes.is_empty() && u.shots_filtered.is_empty());
        assert!(!u.whole.contains(&5), "the GPU crops it");
        // Filters on it.
        if let Some(f) = facts.get_mut(&5) {
            f.filtered = true;
        }
        let u = of(&s, &facts, &[]);
        assert_eq!(u.shots_filtered, set(&[5]));
        assert!(u.whole.contains(&5), "until the frame clock cuts it");
        assert!(!of(&s, &facts, &[5]).whole.contains(&5));
        // In a scene.
        s.program = Some(14);
        assert!(of(&s, &facts, &[]).whole.contains(&5));
        assert!(!of(&s, &facts, &[5]).whole.contains(&5));
        // Shown by a delay input: whole, whoever cuts it.
        facts.insert(
            6,
            InputFacts {
                follows: Some(5),
                delay: true,
                ..Default::default()
            },
        );
        assert!(of(&s, &facts, &[5]).whole.contains(&5));
    }

    /// A scene shown only through a virtual shot of it is drawn for that; and one with filters
    /// inside another on a mix's bus alone where the GPU doesn't run them as the mix is drawn:
    /// the mix takes its input's picture then, and draws all others itself.
    #[test]
    fn a_scene_is_drawn_for_whatever_takes_its_picture() {
        let (scenes, mut facts) = setup();
        let of = |s: &State, facts: &BTreeMap<u32, InputFacts>| {
            Usage::of(s, &scenes, facts, &UsageViews::default()).scenes
        };
        let mut s = state(Some(7), None);
        assert_eq!(of(&s, &facts), set(&[]));
        let shot = InputFacts {
            follows: Some(12),
            shot: true,
            ..Default::default()
        };
        facts.insert(7, shot);
        assert_eq!(of(&s, &facts), set(&[12]));
        facts.remove(&7);
        s.program = None;
        s.mixes.insert(
            1,
            MixState {
                name: "Side".into(),
                slot: 0,
                width: 1280,
                height: 720,
                program: Some(13),
                preview: None,
                kind: Kind::Mix,
                duration: 1.0,
                position: 0.0,
                running: false,
                follow: false,
                dropped: Default::default(),
            },
        );
        assert_eq!(of(&s, &facts), set(&[]));
        if let Some(f) = facts.get_mut(&11) {
            f.filtered = true;
        }
        assert_eq!(of(&s, &facts), set(&[11]));
        // On the bus itself: filtered after it is drawn, wherever that is.
        if let Some(f) = facts.get_mut(&13) {
            (f.filtered, f.delayed) = (true, true);
        }
        assert_eq!(of(&s, &facts), set(&[11]));
        if let Some(f) = facts.get_mut(&11) {
            f.filters_on_gpu = true;
        }
        assert_eq!(of(&s, &facts), set(&[]));
        // A width the GPU's filters don't take.
        if let Some(m) = s.mixes.get_mut(&1) {
            m.width = 1282;
        }
        assert_eq!(of(&s, &facts), set(&[11]));
    }

    /// A key (a title keyed over the program's camera) is on air while its layer shows;
    /// hidden, it is off air but still received at full size (ready when shown).
    #[test]
    fn a_key_is_on_air_while_it_shows() {
        let u = usage(&state(Some(12), None));
        assert_eq!(u.on_air, set(&[12, 1, 3]));
        let (mut scenes, facts) = setup();
        if let Some(items) = scenes.get_mut(&12) {
            items[1].visible = false;
        }
        let u = Usage::of(
            &state(Some(12), None),
            &scenes,
            &facts,
            &UsageViews::default(),
        );
        assert_eq!(u.on_air, set(&[12, 1]));
        assert!(u.held.contains(&3));
    }

    /// A mix that follows the program, made while scenes 10 and 11 were on the buses: its
    /// inputs are the program's as they are now, and those it was made on are let go once
    /// the program shows others. A mix with buses of its own keeps its own.
    #[test]
    fn a_following_mix_lets_go_of_the_inputs_it_was_made_on() {
        let mix = |follow: bool| MixState {
            name: "Vertical".into(),
            slot: 0,
            width: 1080,
            height: 1920,
            program: Some(10),
            preview: Some(11),
            kind: Kind::Mix,
            duration: 1.0,
            position: 0.0,
            running: false,
            follow,
            dropped: Default::default(),
        };
        let (scenes, facts) = setup();
        for on_gpu in [false, true] {
            let views = UsageViews {
                mixes_on_gpu: on_gpu,
                ..Default::default()
            };
            let used = |follow: bool, program: Option<u32>, preview: Option<u32>| {
                let mut s = state(program, preview);
                s.mixes.insert(1, mix(follow));
                Usage::of(&s, &scenes, &facts, &views)
            };
            let u = used(true, Some(10), Some(11));
            assert_eq!(u.held, set(&[10, 1, 11, 2]));
            // The program goes on to the title alone, with nothing on preview.
            let u = used(true, Some(3), None);
            assert_eq!(u.held, set(&[3]), "on the GPU: {on_gpu}");
            assert_eq!(u.whole, if on_gpu { set(&[]) } else { set(&[3]) });
            let u = used(false, Some(3), None);
            assert_eq!(u.held, set(&[3, 10, 1, 11, 2]));
        }
    }

    /// Nothing on preview: a transition under way adds nothing, nothing is green, and the
    /// multiview's tiles are live at their size.
    #[test]
    fn nothing_on_preview_is_nothing_green() {
        let mut s = state(Some(10), None);
        (s.position, s.running) = (0.5, true);
        let views = UsageViews {
            tiles: vec![
                (TileKind::Input(2), (480, 270)),
                (TileKind::Program, (960, 540)),
            ],
            ..Default::default()
        };
        let (scenes, facts) = setup();
        let u = Usage::of(&s, &scenes, &facts, &views);
        assert_eq!(u.on_air, set(&[10, 1]));
        assert!(u.on_preview.is_empty());
        assert_eq!(u.live, set(&[10, 1, 2]));
        assert_eq!(u.tiles, BTreeMap::from([(2, (480, 270))]));
    }
}
