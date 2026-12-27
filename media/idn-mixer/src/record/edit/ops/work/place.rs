//! Regions moved, deleted, duplicated and inserted.

use super::{Work, end_to, start_to};
use crate::record::edit::ops::{Lanes, R, Refused, RippleMode, To, no};
use crate::record::edit::{Lane, MARKERS_MAX, Region};
use std::collections::HashSet;

impl Work<'_> {
    fn target(a: u64, to: To) -> R<u64> {
        match to {
            To::At(t) => Ok(t),
            To::By(d) => match a.checked_add_signed(d) {
                Some(t) => Ok(t),
                None => no("that would move a region before the timeline's start"),
            },
        }
    }

    pub(super) fn move_op(&mut self, id: &str, to: To, ripple: RippleMode) -> R<()> {
        let lane = self.l.regions[self.idx(id)?].lane;
        let (a, b) = self.span(id)?;
        let t = Work::target(a, to)?;
        let (group, own) = if lane == Lane::All {
            (self.cut_out(a, b)?, self.every())
        } else {
            (HashSet::from([id.to_owned()]), vec![lane])
        };
        match self.rippled(ripple, &own) {
            Some(l) => {
                if lane != Lane::All {
                    self.clear(lane, a, b, &group, None)?;
                }
                self.close_gap(&l, a, b, &group)?;
                self.open_gap(&l, t, b - a, &group)?;
            }
            None if lane == Lane::All => {
                for x in &own {
                    self.clear(*x, t, t + (b - a), &group, None)?;
                }
            }
            None => {}
        }
        for r in &mut self.l.regions {
            if group.contains(&r.id) {
                r.at = r.at - a + t;
            }
        }
        if lane != Lane::All && ripple == RippleMode::Off {
            self.settle(id)?;
        }
        Ok(())
    }

    pub(super) fn delete(&mut self, id: &str, ripple: RippleMode) -> R<()> {
        let lane = self.l.regions[self.idx(id)?].lane;
        let (a, b) = self.span(id)?;
        let none = HashSet::new();
        if lane == Lane::All {
            let every = self.every();
            return if ripple == RippleMode::Off {
                every
                    .iter()
                    .try_for_each(|l| self.clear(*l, a, b, &none, None))
            } else {
                self.close_gap(&every, a, b, &none)
            };
        }
        self.remove(id);
        match self.rippled(ripple, &[lane]) {
            Some(l) => self.close_gap(&l, a, b, &none),
            None => Ok(()),
        }
    }

    pub(super) fn delete_range(
        &mut self,
        from: u64,
        to: u64,
        lanes: &Lanes,
        ripple: RippleMode,
    ) -> R<()> {
        if from >= to {
            return no("delete: from must be before to");
        }
        let lanes = self.lanes(lanes)?;
        let none = HashSet::new();
        match self.rippled(ripple, &lanes) {
            Some(l) => self.close_gap(&l, from, to, &none),
            None => lanes
                .iter()
                .try_for_each(|l| self.clear(*l, from, to, &none, None)),
        }
    }

    /// A copy of a region with ids of its own, closed at what is recorded now.
    fn copy_of(&mut self, r: &Region) -> Region {
        let mut c = r.clone();
        c.out = Some(r.out_now(self.n(r.lane)));
        c.id = self.l.id('r');
        for m in &mut c.markers {
            m.id = self.l.id('k');
        }
        c
    }

    pub(super) fn duplicate(&mut self, id: &str, at: u64, ripple: RippleMode) -> R<()> {
        let r = self.l.regions[self.idx(id)?].clone();
        let (a, b) = self.span(id)?;
        let none = HashSet::new();
        // (The copies: the region, or for the cut lane's what its span holds on every
        // lane, cut at the span's edges.)
        let mut copies = Vec::new();
        if r.lane == Lane::All {
            let within: Vec<Region> = self
                .l
                .regions
                .iter()
                .filter(|x| x.at < b && a < x.end(self.n(x.lane)))
                .cloned()
                .collect();
            for x in within {
                let n = self.n(x.lane);
                let mut c = self.copy_of(&x);
                if c.at < a {
                    start_to(&mut c, a, n)?;
                }
                if c.end(n) > b {
                    end_to(&mut c, b, n)?;
                }
                c.at = c.at - a + at;
                copies.push(c);
            }
        } else {
            let mut c = self.copy_of(&r);
            c.at = at;
            copies.push(c);
        }
        let own = if r.lane == Lane::All {
            self.every()
        } else {
            vec![r.lane]
        };
        match self.rippled(ripple, &own) {
            Some(l) => self.open_gap(&l, at, b - a, &none)?,
            None => {
                for lane in &own {
                    self.clear(*lane, at, at + (b - a), &none, None)?;
                }
            }
        }
        let marks: usize = copies.iter().map(|c| c.markers.len()).sum();
        if self.marker_count() + marks > MARKERS_MAX {
            return Err(Refused::Limit("markers"));
        }
        copies.into_iter().try_for_each(|c| self.add(c))
    }

    pub(super) fn insert(
        &mut self,
        lane: Lane,
        start: u64,
        out: u64,
        at: u64,
        ripple: RippleMode,
    ) -> R<()> {
        if start >= out {
            return no("insert: in must be before out");
        }
        let own = if lane == Lane::All {
            self.every()
        } else {
            vec![lane]
        };
        for l in &own {
            match self.g.len(*l) {
                Some(n) if out <= n => {}
                Some(_) => return no(format!("no more of the recording there on {}", l.words())),
                None => return no(format!("no {} in the recording", l.words())),
            }
        }
        let none = HashSet::new();
        match self.rippled(ripple, &own) {
            Some(l) => self.open_gap(&l, at, out - start, &none)?,
            None => {
                for l in &own {
                    self.clear(*l, at, at + (out - start), &none, None)?;
                }
            }
        }
        for l in own {
            let id = self.l.id('r');
            self.add(Region::plain(id, l, start, Some(out), at))?;
        }
        Ok(())
    }
}
