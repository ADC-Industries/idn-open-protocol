//! The compositor's chroma chosen each frame (spec/extensions/idn-switcher.md §S.2a): what
//! is live, what forces 4:2:2, the mode with its hold, and whether the program output takes
//! the 4:2:0 picture as it is.

use super::*;
use crate::chroma::{Forced, Live, Native};
use crate::frame::Sampling;
use std::collections::BTreeSet;

/// The inputs this frame's choice looks at: those in use (`live`: program and preview
/// with what they show, a stinger's clip while it runs, the multiview's tiles while it is
/// drawn) and those on air (`on_air`: the program, the preview while a transition takes
/// it there, the stinger's clip). Graphics count only on air.
fn live_ids(
    sh: &Shared,
    rs: &State,
    inputs: &BTreeMap<u32, Arc<Slot>>,
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
) -> (BTreeSet<u32>, BTreeSet<u32>) {
    let with = |id: Option<u32>, set: &mut BTreeSet<u32>| {
        if let Some(i) = id {
            set.insert(i);
            set.extend(shown_through(Some(i), inputs, scenes));
        }
    };
    let mut on_air = BTreeSet::new();
    with(rs.program, &mut on_air);
    let moving = rs.position > 0.0 && rs.kind != Kind::Cut;
    if moving && !matches!(rs.kind, Kind::Stinger(_)) {
        with(rs.preview, &mut on_air);
    }
    if let Kind::Stinger(n) = rs.kind
        && (rs.running || rs.position > 0.0)
    {
        with(stinger_of(rs, n).map(|st| st.input), &mut on_air);
    }
    let mut live = on_air.clone();
    with(rs.preview, &mut live);
    if multiview_wanted(sh) {
        for t in layout_of(sh, inputs) {
            match t.kind {
                crate::multiview::TileKind::Input(id) | crate::multiview::TileKind::Scene(id) => {
                    with(Some(id), &mut live)
                }
                // (The program and preview are in already; a mix isn't this compositor's.)
                _ => {}
            }
        }
    }
    (live, on_air)
}

/// An input as the choice sees it: a video input with its pictures' chroma, a graphic, or
/// neither (a colour, a scene, a shot or delay: what they show is looked at itself).
fn live_of(slot: &Slot) -> Option<Live> {
    let label = slot.label.lock_ok().clone();
    match &slot.source {
        Source::Network(_) => Some(Live::Video(
            label,
            Native::from_code(slot.chroma_in.load(Ordering::Relaxed)),
        )),
        Source::Still { .. } | Source::Title | Source::Slideshow(_) | Source::Feed => {
            Some(Live::Graphic(label))
        }
        _ => None,
    }
}

/// What this frame has live and what forces 4:2:2: an HDR program; a chroma or colour key
/// on an input in use.
fn what_is_live(
    sh: &Shared,
    rs: &State,
    inputs: &BTreeMap<u32, Arc<Slot>>,
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
) -> (Vec<Live>, Vec<Forced>) {
    let (live_set, on_air) = live_ids(sh, rs, inputs, scenes);
    let mut live = Vec::new();
    let mut forced = Vec::new();
    if sh.program_hdr.is_some() {
        forced.push(Forced::Hdr);
    }
    for id in &live_set {
        let Some(slot) = inputs.get(id) else { continue };
        match live_of(slot) {
            Some(Live::Graphic(_)) if !on_air.contains(id) => {}
            Some(l) => live.push(l),
            None => {}
        }
        if let Some(chain) = slot.filters.lock_ok().clone() {
            for it in chain.items().iter().filter(|it| it.on) {
                let label = || slot.label.lock_ok().clone();
                match it.filter {
                    crate::filter::Filter::ChromaKey { .. } => {
                        forced.push(Forced::ChromaKey(label()))
                    }
                    crate::filter::Filter::ColourKey { .. } => {
                        forced.push(Forced::ColourKey(label()))
                    }
                    _ => {}
                }
            }
        }
    }
    (live, forced)
}

/// The compositor's chroma for this frame (§S.2a), from what is live and the setting in
/// `rs`, through the hold: a change is said in the log and the state.
pub(super) fn choose_chroma(
    sh: &Shared,
    rs: &State,
    inputs: &BTreeMap<u32, Arc<Slot>>,
    scenes: &BTreeMap<u32, Vec<crate::scene::Item>>,
) -> Sampling {
    let (live, forced) = what_is_live(sh, rs, inputs, scenes);
    let wanted = crate::chroma::want(&rs.chroma, &live, &forced);
    let hold = crate::chroma::hold_frames(&rs.chroma, sh.cfg.fps);
    let (mode, changed) = {
        let mut run = sh.chroma.lock_ok();
        let before = run.chooser.mode();
        let mode = run.chooser.next(wanted, hold);
        (mode, (mode != before).then(|| run.chooser.why()))
    };
    if let Some(why) = changed {
        idn_open_protocol::log::log(&format!("switcher: compositing in {why}"));
        bump(&mut sh.state.lock_ok(), &sh.changed);
    }
    mode
}

/// Whether the program output takes this frame's 4:2:0 picture as it is (§S.2a):
/// composed in 4:2:0 and nothing on the output needs 4:2:2 ([`takes_420`]).
pub(super) fn feed_420(sh: &Shared, mode: Sampling) -> bool {
    let out = &sh.program_out;
    // (Not asked for the multicast count unless it decides: `stats` walks the receivers.)
    takes_420(mode, sh.program_hdr.is_some(), out.receivers(), || {
        out.stats().mc_receivers
    })
}

/// Whether a program composed in `mode` goes out as 4:2:0 (§S.2a): composed in 4:2:0, not
/// HDR, and no receiver on the output. Receivers take SpeedHQ 4:2:2, over the network,
/// this machine's shared memory or its GPU; each keeps its session with the output, so
/// `receivers` counts them all, multicast ones too (`mc_receivers`, those on encrypted
/// multicast, is asked as well in case one is ever left without its session). Streams and
/// recordings take 4:2:0, encoded with no step down, on the CPU or on the GPU: the GPU
/// encoders' writers (VA-API, NVENC, Vulkan Video, Direct3D 12) sample each chroma plane by
/// its own rows, so a 4:2:0 program goes into them as it is; so does this process's input
/// taking the program on the GPU (a 4:2:0 picture there, as a decoder's).
pub(super) fn takes_420(
    mode: Sampling,
    hdr: bool,
    receivers: usize,
    mc_receivers: impl FnOnce() -> usize,
) -> bool {
    mode == Sampling::S420 && !hdr && receivers == 0 && mc_receivers() == 0
}

/// Whether pictures are kept 4:2:0 where they come so (§S.2a; `ChromaRun::keep_420`).
pub(super) fn keep_420(shared: &std::sync::Weak<Shared>) -> bool {
    shared
        .upgrade()
        .is_some_and(|sh| sh.chroma.lock_ok().keep_420)
}

/// Sets [`keep_420`], saying a change in the log.
pub(super) fn set_keep_420(sh: &Shared, on: bool) {
    let mut run = sh.chroma.lock_ok();
    if run.keep_420 != on {
        run.keep_420 = on;
        drop(run);
        idn_open_protocol::log::log(if on {
            "switcher: pictures kept 4:2:0 for the CPU compositor"
        } else {
            "switcher: pictures made 4:2:2 again"
        });
    }
}

/// Notes the program output's layout as sent (for the state), and says a change in the
/// log.
pub(super) fn note_sent(sh: &Shared, sent: Sampling) {
    let mut run = sh.chroma.lock_ok();
    if run.sent != sent {
        run.sent = sent;
        drop(run);
        idn_open_protocol::log::log(&format!(
            "switcher: the program output's pictures sent as {}",
            sent.name()
        ));
    }
}
