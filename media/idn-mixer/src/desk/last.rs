//! The last stage of the desk's outputs: after an output's tap and its delay, nothing
//! leaves above the ceiling ([`LastStage`], `idn_sound::last`).
//!
//! Each desk output has a stage of its own; two outputs side by side that carry a bus's
//! two sides share one, so both are turned down together. The stage's look-ahead makes
//! every output later by the same time, which is told with the rest of what the desk's
//! processing adds ([`Desk::outputs_late`]).

use super::*;
use idn_sound::last::Last;

/// One stage: the first desk output it is on, how many (one, or a bus's two sides), and
/// the stage.
pub(super) type OutStage = (usize, usize, Last);

/// Stages made for a settings change before the desk takes it ([`LastOut::set`]). (The
/// default: none, those needed are made there.)
#[derive(Default)]
pub(super) struct MadeStages {
    /// Empty, with room for every stage there will be.
    list: Vec<OutStage>,
    ready: Vec<OutStage>,
}

impl MadeStages {
    /// The stages `s` needs for the outputs `groups`, at `hz`, and room for `of` in all.
    pub(super) fn new(s: LastStage, groups: &[(usize, usize)], of: usize, hz: u32) -> Self {
        let made = groups
            .iter()
            .map(|&(first, n)| (first, n, Last::new(hz, n, s.settings())));
        MadeStages {
            list: Vec::with_capacity(of),
            ready: made.collect(),
        }
    }
}

/// The desk outputs' last stages.
pub(super) struct LastOut {
    /// Whether the desk's outputs end in one at all ([`Desk::last_stage_runs`]).
    runs: bool,
    /// The settings the stages were made for.
    made_for: LastStage,
    stages: Vec<OutStage>,
}

/// The outputs that share a stage, by the output patch: (the first, how many). An output
/// that carries nothing has none.
fn groups(patch: &[Tap]) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut o = 0;
    std::iter::from_fn(move || {
        while o < patch.len() {
            let at = o;
            match (patch[at], patch.get(at + 1)) {
                (Tap::None, _) => o += 1,
                // A bus's left and right (its channels: an even one and the next).
                (Tap::Bus(j), Some(&Tap::Bus(k))) if j.is_multiple_of(2) && k == j + 1 => {
                    o += 2;
                    return Some((at, 2));
                }
                _ => {
                    o += 1;
                    return Some((at, 1));
                }
            }
        }
        None
    })
}

impl LastOut {
    /// None, until the desk is told its outputs end in one.
    pub(super) fn none() -> LastOut {
        LastOut {
            runs: false,
            made_for: LastStage::default(),
            stages: Vec::new(),
        }
    }

    /// Whether the stages are those `s` and `patch` ask for. Nothing made or freed.
    fn fits(&self, s: LastStage, patch: &[Tap]) -> bool {
        if !(self.runs && s.on) {
            return self.stages.is_empty();
        }
        self.made_for == s
            && groups(patch).count() == self.stages.len()
            && groups(patch)
                .zip(&self.stages)
                .all(|(g, st)| g == (st.0, st.1))
    }

    /// The outputs that need a stage made for `s` and `patch`, into `into`; `all`: whatever
    /// there is now (it may be another by the time `s` is in force).
    pub(super) fn needed(
        &self,
        s: LastStage,
        patch: &[Tap],
        all: bool,
        into: &mut Vec<(usize, usize)>,
    ) {
        into.clear();
        if !(self.runs && s.on) {
            return;
        }
        let same = !all && self.made_for == s;
        let there = |g: (usize, usize)| self.stages.iter().any(|st| (st.0, st.1) == g);
        into.extend(groups(patch).filter(|&g| !(same && there(g))));
    }

    /// The stages for `s` and `patch` at `hz`: those there are kept where they fit (their
    /// sound goes on), the others taken from `made` (made for `s`), and only what is missing
    /// there made here. One in the place of another goes on from that. What is let go comes
    /// back, to be freed elsewhere, as what stays in `made`.
    pub(super) fn set(
        &mut self,
        s: LastStage,
        patch: &[Tap],
        hz: u32,
        made: &mut MadeStages,
    ) -> Vec<OutStage> {
        if self.fits(s, patch) {
            return Vec::new();
        }
        let mut old = std::mem::replace(&mut self.stages, std::mem::take(&mut made.list));
        if self.runs && s.on {
            let same = self.made_for == s;
            let take = |from: &mut Vec<OutStage>, g: (usize, usize)| {
                let i = from.iter().position(|st| (st.0, st.1) == g)?;
                Some(from.swap_remove(i))
            };
            for g in groups(patch) {
                let kept = if same { take(&mut old, g) } else { None };
                let stage = kept.unwrap_or_else(|| {
                    let mut new = take(&mut made.ready, g)
                        .unwrap_or_else(|| (g.0, g.1, Last::new(hz, g.1, s.settings())));
                    // (What the one before it held back is not lost.)
                    if let Some(before) = old.iter().find(|st| (st.0, st.1) == g) {
                        new.2.go_on_from(&before.2);
                    }
                    new
                });
                self.stages.push(stage);
            }
        }
        self.made_for = s;
        old
    }

    /// The desk's outputs end in a last stage from here on (or no longer).
    pub(super) fn runs(&mut self, on: bool) {
        self.runs = on;
    }

    /// How much later the stages make every output, in samples.
    pub(super) fn delay(&self) -> usize {
        self.stages.first().map_or(0, |st| st.2.delay())
    }

    /// The outputs of a block through their stages, and what each stage has done into
    /// `said` (one entry for each desk output, where it has that many).
    pub(super) fn run(&mut self, out: &mut [Vec<f32>], said: &mut [(u64, f32, u64)]) {
        for (first, n, last) in &mut self.stages {
            let Some(chans) = out.get_mut(*first..*first + *n) else {
                continue;
            };
            last.process(chans);
            let did = last.stats();
            if let Some(to) = said.get_mut(*first..*first + *n) {
                to.fill((did.limited, did.most_db, did.cut));
            }
        }
    }
}

impl Desk {
    /// Whether the desk's outputs end in the last stage ([`Settings::last_stage`]): those of
    /// a running desk ([`crate::Console`]) do. Off until told, for blocks run by hand. Not
    /// for the clock thread: the stages are made here.
    pub fn last_stage_runs(&mut self, on: bool) {
        self.patching.last.runs(on);
        self.metering.meters.last = if on {
            vec![(0, 0.0, 0); self.outputs]
        } else {
            Vec::new()
        };
        let patch = patch_of(&self.settings, self.outputs);
        drop(self.patching.last.set(
            self.settings.last_stage,
            &patch,
            self.hz,
            &mut MadeStages::default(),
        ));
    }

    /// How much later the last stage makes every desk output, in samples (0: none runs).
    pub fn last_delay(&self) -> usize {
        self.patching.last.delay()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_buss_two_sides_share_a_stage_and_other_outputs_have_their_own() {
        let patch = [
            Tap::Bus(0),
            Tap::Bus(1),
            Tap::Bus(3),
            Tap::Bus(4),
            Tap::None,
            Tap::Post(1),
            Tap::Bus(6),
        ];
        let got: Vec<_> = groups(&patch).collect();
        assert_eq!(got, [(0, 2), (2, 1), (3, 1), (5, 1), (6, 1)]);
    }

    #[test]
    fn stages_that_fit_are_kept_and_the_rest_come_back() {
        let mut last = LastOut::none();
        let none = MadeStages::default;
        let s = LastStage::default();
        let patch = [Tap::Bus(0), Tap::Bus(1), Tap::Post(1)];
        // Not told to run: none.
        assert!(last.set(s, &patch, 48_000, &mut none()).is_empty());
        assert_eq!(last.delay(), 0);
        last.runs(true);
        assert!(last.set(s, &patch, 48_000, &mut none()).is_empty());
        assert_eq!(last.delay(), 48, "1 ms at 48 kHz");
        // The same again: nothing changes.
        assert!(last.fits(s, &patch));
        // The third output moves to the fourth: the pair's stage stays.
        let moved = [Tap::Bus(0), Tap::Bus(1), Tap::None, Tap::Post(1)];
        // (The one it needs made before, and taken from there.)
        let mut needed = Vec::new();
        last.needed(s, &moved, false, &mut needed);
        assert_eq!(needed, [(3, 1)]);
        let mut made = MadeStages::new(s, &needed, 2, 48_000);
        let old = last.set(s, &moved, 48_000, &mut made);
        assert!(made.ready.is_empty());
        assert!(last.fits(s, &moved));
        assert_eq!(old.len(), 1);
        assert_eq!((old[0].0, old[0].1), (2, 1));
        // Another ceiling: all made anew.
        let lower = LastStage { ceiling: -3.0, ..s };
        assert_eq!(last.set(lower, &moved, 48_000, &mut none()).len(), 2);
        // Off: none, and no delay.
        let off = LastStage { on: false, ..s };
        assert_eq!(last.set(off, &moved, 48_000, &mut none()).len(), 2);
        assert_eq!(last.delay(), 0);
    }
}
