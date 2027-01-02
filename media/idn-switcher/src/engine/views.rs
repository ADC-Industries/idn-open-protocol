//! The multiview sent beside the program (§S.11).

use super::*;

impl MixState {
    /// The scene a mix's multiview tile shows (§S.11): its program bus's, or for a mix
    /// that follows the program (its own buses are not set) the program's.
    pub(super) fn tile_bus(&self, program: Option<u32>) -> Option<u32> {
        self.buses(program, None)[0]
    }

    /// What its buses show: its own, or for a mix that follows the program the program's
    /// (`program` and `preview`), as they are now.
    pub(super) fn buses(&self, program: Option<u32>, preview: Option<u32>) -> [Option<u32>; 2] {
        if self.follow {
            [program, preview]
        } else {
            [self.program, self.preview]
        }
    }
}

/// Whether the multiview is drawn: sent, or looked at through the API lately.
pub(super) fn multiview_wanted(sh: &Shared) -> bool {
    sh.mv.multiview_out.lock_ok().is_some() || Instant::now() < *sh.mv.multiview_wanted.lock_ok()
}

/// The multiview's layout now (§S.7): the one set, else the default for these inputs
/// (every input and scene, in id order).
pub(super) fn layout_of(
    sh: &Shared,
    inputs: &BTreeMap<u32, Arc<Slot>>,
) -> Vec<crate::multiview::TileSpec> {
    if let Some(l) = sh.mv.multiview_layout.lock_ok().as_ref() {
        return l.clone();
    }
    let ids: Vec<(u32, bool)> = inputs
        .iter()
        .map(|(id, sl)| (*id, matches!(sl.source(), Source::Scene)))
        .collect();
    crate::multiview::default_layout(&ids)
}

/// An input's picture shrunk to `size` (stretched: a scene's layer places it), for
/// the multiview's scene tiles; made once per new picture and size.
fn small_of(p: &Picked, size: (usize, usize)) -> Option<Arc<Frame>> {
    let raw = p.pic.clone()?;
    let mut t = p.slot.pics.tile_small.lock_ok();
    if let Some((s, z, f)) = t.as_ref()
        && *s == p.seq
        && *z == size
    {
        return Some(f.clone());
    }
    let f = if (raw.width, raw.height) == size && !raw.deferred() {
        raw
    } else {
        Arc::new(raw.scaled((0.0, 0.0, 1.0, 1.0), size.0, size.1))
    };
    *t = Some((p.seq, size, f.clone()));
    Some(f)
}

/// An input's picture fitted to a multiview tile of `size` (over black where it is
/// transparent), once per new picture and size.
fn input_tile(p: &Picked, size: (usize, usize)) -> Option<Arc<Frame>> {
    let mut c = p.slot.pics.tile.lock_ok();
    match c.as_ref() {
        Some((q, z, f)) if *q == p.seq && *z == size => Some(f.clone()),
        _ => p.pic.as_ref().map(|raw| {
            let f = Arc::new(over_black(raw.fitted(size.0, size.1)));
            *c = Some((p.seq, size, f.clone()));
            f
        }),
    }
}

/// Scene `id` as a multiview tile of `size` (§S.7): one that passes an input through, that
/// input's tile; else drawn at the tile's size on the CPU from its inputs' pictures shrunk
/// to it (nested scenes drawn so too), over black: a tile's worth of work, not a whole
/// canvas (all scenes were drawn at the program's size a frame in four while the multiview
/// showed).
fn scene_tile(
    id: u32,
    size: (usize, usize),
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
    pics: &Pictures,
) -> Option<Arc<Frame>> {
    let items = scenes.get(&id)?;
    if let Some(src) = crate::scene::pass_through(items)
        && !scenes.contains_key(&src)
        && pics
            .slot(id)
            .is_some_and(|sl| sl.pics.filters.lock_ok().is_none())
    {
        return pics.get(src).and_then(|p| input_tile(p, size));
    }
    scene_small(id, size, scenes, pics, 0).map(|f| Arc::new(over_black(Arc::unwrap_or_clone(f))))
}

/// Scene `id` drawn at `size` on the CPU (see [`scene_tile`]), with its alpha and through its own
/// filters, as its input shows it.
pub(super) fn scene_small(
    id: u32,
    size: (usize, usize),
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
    pics: &Pictures,
    depth: usize,
) -> Option<Arc<Frame>> {
    let items = scenes.get(&id)?;
    if depth > crate::scene::MAX_DEPTH {
        return None;
    }
    let f = crate::scene::render(size.0, size.1, items, &|src| {
        if scenes.contains_key(&src) {
            scene_small(src, size, scenes, pics, depth + 1)
        } else {
            pics.get(src).and_then(|p| small_of(p, size))
        }
    });
    let slot = pics.slot(id);
    let chain = slot.and_then(|slot| Some((slot, slot.pics.filters.lock_ok().clone()?)));
    let f = match chain.filter(|(_, c)| !c.is_empty()) {
        Some((slot, c)) => {
            let f = filtered(slot, &c, &f, pics.at());
            if f.deferred() { f.pixels() } else { f }
        }
        None => f,
    };
    Some(Arc::new(f))
}

/// The inputs whose pictures a tile is made from: an input tile's own, the preview's, and what
/// a scene's or a mix's tile shows through its layers (those inside it are drawn there).
pub(super) fn tile_shows(
    kind: crate::multiview::TileKind,
    s: &State,
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
) -> std::collections::BTreeSet<u32> {
    use crate::multiview::TileKind;
    let bus = match kind {
        TileKind::Program => return Default::default(),
        TileKind::Preview => return s.preview.into_iter().collect(),
        TileKind::Input(id) => return [id].into(),
        TileKind::Scene(id) => Some(id),
        TileKind::Mix(id) => s.mixes.get(&id).and_then(|m| m.tile_bus(s.program)),
    };
    // (No facts of the inputs: what a preset input or a shot follows isn't looked at.)
    let mut ids = shown_by(bus, scenes, &BTreeMap::new());
    ids.retain(|id| !scenes.contains_key(id));
    ids
}

/// The multiview drawn from its frame's program `out`, that frame's pictures of the inputs and
/// the scenes drawn at their tiles' size, by the job's layout; sent and kept for the API's
/// JPEG. Each input's picture is let go once no tile needs it any more. `black`: shown for an
/// empty preview. `mv_preview` the preview tile made from its scene's picture, kept until the
/// next.
pub(super) fn multiview_frame(
    sh: &Shared,
    job: &mut MultiviewJob,
    out: Arc<Frame>,
    black: &Arc<Frame>,
    mv_preview: &mut Option<PreviewTile>,
) {
    use crate::multiview::{Drawn, Tally, TileKind, picture_size};
    let (s, pics, scenes) = (&job.state, &mut job.pictures, &*job.scenes);
    let mut needed: Vec<_> = (job.layout.iter())
        .map(|t| tile_shows(t.kind, s, scenes))
        .collect();
    // (The first tile's last: taken from the end as each is drawn.)
    needed.reverse();
    let label = |pics: &Pictures, id: Option<u32>| {
        id.and_then(|i| pics.slot(i))
            .map(|x| x.label.lock_ok().clone())
            .unwrap_or_default()
    };
    // Tally: what is on air (through scenes too) and what preview shows, as the frame
    // clock's tally has them.
    let tally_of = |id: u32| {
        if job.usage.on_air.contains(&id) {
            Tally::Program
        } else if job.usage.on_preview.contains(&id) {
            Tally::Preview
        } else {
            Tally::Off
        }
    };
    let program = out;
    let mut n = 0;
    let mut drawn = Vec::with_capacity(job.layout.len());
    for t in &job.layout {
        let now: &Pictures = pics;
        let rect = t.pixels();
        let size = picture_size(rect);
        let (picture, text, tally) = match t.kind {
            TileKind::Program => (
                Some(program.clone()),
                format!("PROGRAM  {}", label(now, s.program)),
                Tally::Program,
            ),
            TileKind::Preview => {
                // From its scene's picture (the preview bus's), once per new picture (not
                // fitted to the program's size first: a 4K picture rebuilt on the CPU 15
                // times a second, then scaled again).
                let p = match s.preview.and_then(|i| now.get(i).map(|p| (i, p))) {
                    Some((id, p)) => match &*mv_preview {
                        Some((i, q, z, f)) if (*i, *q, *z) == (id, p.seq, size) => Some(f.clone()),
                        _ => p.pic.as_ref().map(|raw| {
                            let f = Arc::new(over_black(raw.fitted(size.0, size.1)));
                            *mv_preview = Some((id, p.seq, size, f.clone()));
                            f
                        }),
                    },
                    None => None,
                };
                (
                    Some(p.unwrap_or_else(|| black.clone())),
                    format!("PREVIEW  {}", label(now, s.preview)),
                    Tally::Preview,
                )
            }
            TileKind::Input(id) => {
                n += 1;
                // Scaled to its tile once per new picture, not once per multiview.
                let p = now.get(id).and_then(|p| input_tile(p, size));
                (p, format!("{n} {}", label(now, Some(id))), tally_of(id))
            }
            TileKind::Scene(id) => {
                n += 1;
                let p = scene_tile(id, size, scenes, now);
                (p, format!("{n} {}", label(now, Some(id))), tally_of(id))
            }
            TileKind::Mix(id) => {
                let m = s.mixes.get(&id);
                let p = m
                    .and_then(|m| m.tile_bus(s.program))
                    .and_then(|bus| scene_tile(bus, size, scenes, now));
                (
                    p,
                    format!("MIX  {}", m.map_or(String::new(), |m| m.name.clone())),
                    Tally::Off,
                )
            }
        };
        drawn.push(Drawn {
            rect,
            picture,
            label: t.label.then_some(text),
            tally: if t.tally { tally } else { Tally::Off },
        });
        for id in needed.pop().unwrap_or_default() {
            if !needed.iter().any(|ids| ids.contains(&id)) {
                pics.let_go(id);
            }
        }
    }
    let mv = crate::multiview::render(&drawn);
    let output = sh.mv.multiview_out.lock_ok().clone();
    if let Some(o) = output {
        // (Its planes shared with the picture kept for the API's JPEG, not copied.)
        let _ = o.send_planes(planar(
            mv.clone().into_shared_planes(),
            crate::multiview::WIDTH,
            crate::multiview::HEIGHT,
        ));
    }
    let mut m = sh.mv.multiview.lock_ok();
    *m = (m.0 + 1, Some(Arc::new(mv)));
}

/// Whether a virtual shot's own picture is needed whole, every frame: where the CPU takes
/// it (a drawn scene, a stinger or pattern, a mix, an ISO, a delay, the preview output),
/// rather than only the GPU's bus (which crops the camera itself, through a scene that
/// passes it through) and the multiview. From the last frame's usage ([`Usage::whole`]),
/// its own ISO as it is now.
pub(super) fn wanted_whole(sh: &Shared, slot: &Slot) -> bool {
    !slot.rec.iso.lock_ok().is_empty() || sh.clock.usage.lock_ok().whole.contains(&slot.id)
}
