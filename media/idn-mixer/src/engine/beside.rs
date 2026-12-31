//! What runs beside the desk on its clock's thread: the recording's intake, the
//! soundcheck and the track player.
//!
//! As the desk itself, it belongs to the thread that runs the blocks. Another thread that
//! starts, stops or loads one of them makes its end ready and asks for it to be swapped in
//! ([`Ask::Recorder`], [`Ask::Soundcheck`], [`Ask::Player`], [`Ask::Live`]); the one before
//! comes back in the answer, freed there. What the others need of the recorder, the
//! soundcheck and the player themselves is in [`Shared`]'s places for them, which the
//! clock's thread never takes. A place, a pause or a fade asked of one that is loaded goes
//! to that one's own reader, at once: its end here only ever tries its lock.

use super::*;
use crate::player::PlayerFeed;
use crate::record::{Intake, SoundcheckFeed};

/// See the module's text.
#[derive(Default)]
pub(super) struct Beside {
    /// The recording under way takes each block here.
    pub recorder: Option<Arc<Intake>>,
    pub soundcheck: Option<Box<SoundcheckFeed>>,
    pub player: Option<Box<PlayerFeed>>,
    /// The desk inputs kept live while a soundcheck plays.
    pub live: Vec<bool>,
}

impl Beside {
    /// Virtual soundcheck: the recording in place of its inputs in `planar` (silent while
    /// paused), but for the ones kept live.
    pub fn soundcheck_block(&mut self, planar: &mut [Vec<f32>]) {
        let Some(sc) = &mut self.soundcheck else {
            return;
        };
        let live = &self.live;
        let kept = |i: usize| live.get(i).copied().unwrap_or(false);
        let played = sc.tick(|block| {
            for (i, v) in block.unwrap_or_default() {
                if let Some(p) = planar.get_mut(*i).filter(|_| !kept(*i)) {
                    let k = p.len().min(v.len());
                    p[..k].copy_from_slice(&v[..k]);
                }
            }
            block.is_some()
        });
        if !played {
            for &i in &sc.inputs {
                if let Some(p) = planar.get_mut(i).filter(|_| !kept(i)) {
                    p.fill(0.0);
                }
            }
        }
    }
}

/// The recording under way takes the desk's blocks from here on (`None`: none does any
/// more, when this returns).
pub(super) fn recorder(sh: &Shared, intake: Option<Arc<Intake>>) {
    asks::put(sh, || Ask::Recorder(intake.clone()));
}

/// The soundcheck played from here on. The caller has [`Shared::soundcheck`], so that two
/// loads stay in order.
pub(super) fn soundcheck(sh: &Shared, sc: Option<&crate::record::Soundcheck>) {
    asks::put(sh, || Ask::Soundcheck(sc.map(|s| Box::new(s.feed()))));
}

/// The set list played from here on. The caller has [`Shared::player`], as above.
pub(super) fn player(sh: &Shared, p: Option<&crate::player::Player>) {
    asks::put(sh, || Ask::Player(p.map(|p| Box::new(p.feed()))));
}
