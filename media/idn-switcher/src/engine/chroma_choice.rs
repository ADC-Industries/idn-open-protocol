//! The compositor's chroma chosen each frame (spec/extensions/idn-switcher.md §S.2a): what
//! is live, what forces 4:2:2, the mode with its hold, and whether the program output takes
//! the 4:2:0 picture as it is.

use super::*;
use crate::chroma::{Forced, Live, Native};
use crate::frame::Sampling;

/// An input as the choice sees it, by its id: a video input with its pictures' chroma, a
/// graphic, or neither (a colour, a scene, a shot or delay: what they show is looked at
/// itself).
fn live_of(id: u32, slot: &Slot) -> Option<Live> {
    match &slot.source {
        Source::Network(_) => Some(Live::Video(
            id,
            Native::from_code(slot.status.chroma_in.load(Ordering::Relaxed)),
        )),
        Source::Still { .. } | Source::Title | Source::Slideshow(_) | Source::Feed => {
            Some(Live::Graphic(id))
        }
        _ => None,
    }
}

/// What this frame has live and what forces 4:2:2: a chroma or colour key on an input in
/// use. (An HDR program doesn't: it goes out 4:2:0 too, §S.2a.) The inputs looked at are
/// this frame's [`Usage::live`]; graphics count only on air ([`Usage::on_air`]: a
/// stinger's clip and the source it brings in too, while it runs). Inputs by id: no label
/// is copied here, each frame.
fn what_is_live(inputs: &BTreeMap<u32, Arc<Slot>>, usage: &Usage) -> (Vec<Live>, Vec<Forced>) {
    let mut live = Vec::new();
    let mut forced = Vec::new();
    for &id in &usage.live {
        let Some(slot) = inputs.get(&id) else {
            continue;
        };
        match live_of(id, slot) {
            Some(Live::Graphic(_)) if !usage.on_air.contains(&id) => {}
            Some(l) => live.push(l),
            None => {}
        }
        // (Read under its lock: no clone of the chain's `Arc` each frame.)
        let chain = slot.pics.filters.lock_ok();
        for it in chain
            .iter()
            .flat_map(|c| c.items().iter())
            .filter(|it| it.on)
        {
            match it.filter {
                crate::filter::Filter::ChromaKey { .. } => forced.push(Forced::ChromaKey(id)),
                crate::filter::Filter::ColourKey { .. } => forced.push(Forced::ColourKey(id)),
                _ => {}
            }
        }
    }
    (live, forced)
}

/// An input's label for a reason said (`#id` for one no longer there).
fn label_in(inputs: &BTreeMap<u32, Arc<Slot>>, id: u32) -> String {
    inputs
        .get(&id)
        .map_or_else(|| format!("#{id}"), |slot| slot.label.lock_ok().clone())
}

/// The chooser's reason as the state says it (§S.2a), with the inputs' labels of now.
pub(super) fn chroma_why(sh: &Shared) -> String {
    let chooser = sh.comp.chroma.lock_ok().chooser.clone();
    let inputs = sh.inputs.lock_ok();
    chooser.why(&|id: u32| label_in(&inputs, id))
}

/// The compositor's chroma for this frame (§S.2a), from what is live (`usage`) and the
/// setting in `rs`, through the hold: a change is said in the log and the state. The
/// reason's text is made only then.
pub(super) fn choose_chroma(
    sh: &Shared,
    rs: &State,
    inputs: &BTreeMap<u32, Arc<Slot>>,
    usage: &Usage,
) -> Sampling {
    let (live, forced) = what_is_live(inputs, usage);
    let wanted = crate::chroma::want(&rs.chroma, &live, &forced);
    let hold = crate::chroma::hold_frames(&rs.chroma, sh.cfg.fps);
    let (mode, changed) = {
        let mut run = sh.comp.chroma.lock_ok();
        let before = run.chooser.mode();
        let mode = run.chooser.next(wanted, hold);
        (mode, (mode != before).then(|| run.chooser.clone()))
    };
    if let Some(chooser) = changed {
        // (Labels looked up with the chroma lock let go.)
        let why = chooser.why(&|id: u32| label_in(inputs, id));
        idn_open_protocol::log::log(&format!("switcher: compositing in {why}"));
        bump(&mut sh.state.lock_ok(), &sh.changed);
    }
    mode
}

/// Whether the program output takes this frame's 4:2:0 picture as it is (§S.2a):
/// composed in 4:2:0 and nothing on the output needs 4:2:2 ([`takes_420`]). An HDR
/// program too: its 16-bit picture goes out 4:2:0 (P016, SHQ0) by the same rule.
pub(super) fn feed_420(sh: &Shared, mode: Sampling) -> bool {
    // (Not asked for the multicast count unless it decides; in the usual 4:2:0 state it
    // does, each frame: so `orphans` counts at most once per check.)
    takes_420(mode, sh.outs.program_out.receivers_needing_422(), || {
        orphans(sh)
    })
}

/// Encrypted multicast members on the program output without a session of their own
/// ([`takes_420`]'s `orphans`), counted at most once per
/// [`SwitcherConfig::multicast_check`]: a count walks the output's receivers and its
/// multicast group. A count above 0 is taken again at once and the smaller kept: a
/// receiver joining or leaving between its two numbers' reads made one for that moment.
fn orphans(sh: &Shared) -> usize {
    let now = Instant::now();
    let kept = sh.comp.chroma.lock_ok().orphans;
    if let Some((at, n)) = kept {
        if now.duration_since(at) < sh.cfg.multicast_check {
            return n;
        }
    }
    let out = &sh.outs.program_out;
    let count = || out.stats().mc_receivers.saturating_sub(out.receivers());
    let mut n = count();
    if n > 0 {
        n = n.min(count());
    }
    sh.comp.chroma.lock_ok().orphans = Some((now, n));
    n
}

/// Whether a program composed in `mode` goes out as 4:2:0 (§S.2a): composed in 4:2:0,
/// and no receiver on the output that needs 4:2:2 (`needing_422`). A receiver says it
/// takes 4:2:0 (`x_idn_420`, idn-extensions.md §E.16.4; IDN's own receivers do, over the
/// network, this machine's shared memory or its GPU); one that doesn't (an NDI receiver)
/// is sent SpeedHQ 4:2:2. Each keeps its session with the output, multicast ones too, so
/// `needing_422` counts them all; encrypted multicast members without a session of their
/// own (`orphans`: members beyond the sessions, never seen, asked in case) count as
/// needing 4:2:2. Streams and recordings take 4:2:0, encoded with no step down, on the CPU
/// or on the GPU: the GPU encoders' writers (VA-API, NVENC, Vulkan Video, Direct3D 12)
/// sample each chroma plane by its own rows, so a 4:2:0 program goes into them as it is;
/// so does this process's input taking the program on the GPU (a 4:2:0 picture there, as
/// a decoder's).
pub(super) fn takes_420(
    mode: Sampling,
    needing_422: usize,
    orphans: impl FnOnce() -> usize,
) -> bool {
    mode == Sampling::S420 && needing_422 == 0 && orphans() == 0
}

/// Whether pictures are kept 4:2:0 where they come so (§S.2a; `ChromaRun::keep_420`).
pub(super) fn keep_420(shared: &std::sync::Weak<Shared>) -> bool {
    shared
        .upgrade()
        .is_some_and(|sh| sh.comp.chroma.lock_ok().keep_420)
}

/// Sets [`keep_420`], saying a change in the log.
pub(super) fn set_keep_420(sh: &Shared, on: bool) {
    let mut run = sh.comp.chroma.lock_ok();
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
    let mut run = sh.comp.chroma.lock_ok();
    if run.sent != sent {
        run.sent = sent;
        drop(run);
        idn_open_protocol::log::log(&format!(
            "switcher: the program output's pictures sent as {}",
            sent.name()
        ));
    }
}
