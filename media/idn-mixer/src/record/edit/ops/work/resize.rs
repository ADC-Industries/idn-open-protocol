//! Regions cut, trimmed, slipped and stretched; on the cut lane, over every lane together.

use super::{Work, fades_fit};
use crate::record::edit::ops::{Lanes, R, RippleMode, Snap, StretchTo, no};
use crate::record::edit::{Lane, Region};
use crate::stretch::{SPEED_MAX, SPEED_MIN};
use serde_json::json;
use std::collections::HashSet;

/// The sample of a region's lane at timeline sample `t`, on from its start or back
/// before it (`None`: before the recording's first).
fn source_at(r: &Region, t: u64, n: u64) -> Option<u64> {
    if t >= r.at {
        Some(r.start + r.source_of(t - r.at, n))
    } else {
        r.start.checked_sub(r.source_of(r.at - t, n))
    }
}

impl Work<'_> {
    pub(super) fn split_op(&mut self, at: u64, lanes: &Lanes, snap: Option<Snap>) -> R<()> {
        let lanes = self.lanes(lanes)?;
        let all = snap.and_then(|s| s.lane.map(|l| self.snapped(l, at, s)));
        for lane in lanes {
            let t = match (snap, all, lane) {
                (None, ..) => at,
                (_, Some(t), _) => t,
                (Some(s), None, Lane::Track(n)) => self.snapped(n, at, s),
                (Some(_), None, Lane::All) => {
                    return no("snap on the cut lane needs snap_lane");
                }
            };
            self.out.places.insert(lane.key(), json!(t));
            self.split_lane(lane, t, &HashSet::new())?;
        }
        Ok(())
    }

    pub(super) fn trim(
        &mut self,
        id: &str,
        start: Option<u64>,
        end: Option<u64>,
        ripple: RippleMode,
        snap: Option<Snap>,
    ) -> R<()> {
        let r = self.l.regions[self.idx(id)?].clone();
        if r.lane == Lane::All {
            if snap.is_some_and(|s| s.lane.is_none()) {
                return no("snap on the cut lane needs snap_lane");
            }
            return self.trim_cut(id, start, end, ripple, snap);
        }
        let n = self.n(r.lane);
        let snapped = |w: &Work, t: u64| -> u64 {
            let Some(s) = snap else { return t };
            let own = source_at(&r, t, n).and_then(|src| w.snapped_in(&r, src, s, n));
            match s.lane {
                Some(l) => w.snapped(l, t, s),
                None => own.unwrap_or(t),
            }
        };
        let own = [r.lane];
        let lanes = self.rippled(ripple, &own);
        let me = HashSet::from([id.to_owned()]);
        let none = HashSet::new();
        if lanes.is_some() {
            // (A ripple takes the region's crossfades away first.)
            let (a, b) = self.span(id)?;
            self.clear(r.lane, a, b, &me, None)?;
        }
        if let Some(t) = start {
            let t = snapped(self, t);
            self.out.places.insert("start".into(), json!(t));
            let (a, _) = self.span(id)?;
            match &lanes {
                None => self.set_start(id, t)?,
                Some(l) if t >= a => {
                    self.set_start(id, t)?;
                    self.close_gap(l, a, t, &none)?;
                }
                Some(l) => {
                    self.open_gap(l, a, a - t, &none)?;
                    self.set_start(id, a)?;
                }
            }
        }
        if let Some(t) = end {
            let t = snapped(self, t);
            self.out.places.insert("end".into(), json!(t));
            let (_, b) = self.span(id)?;
            match &lanes {
                None => self.set_end(id, t)?,
                Some(l) if t <= b => {
                    self.set_end(id, t)?;
                    self.close_gap(l, t, b, &me)?;
                }
                Some(l) => {
                    self.open_gap(l, b, t - b, &me)?;
                    self.set_end(id, t)?;
                }
            }
        }
        if lanes.is_none() {
            self.settle(id)?;
        }
        Ok(())
    }

    /// A trim of a cut-lane region: its span on every lane. A start or an end moved
    /// inward cuts that part away on every lane; moved outward, the regions whose edge
    /// lies on the span's edge uncover more of their recording with it.
    fn trim_cut(
        &mut self,
        id: &str,
        start: Option<u64>,
        end: Option<u64>,
        ripple: RippleMode,
        snap: Option<Snap>,
    ) -> R<()> {
        let every = self.every();
        let rippled = ripple != RippleMode::Off;
        let none = HashSet::new();
        let place = |w: &Work, t: u64| match snap {
            Some(s) => s.lane.map_or(t, |l| w.snapped(l, t, s)),
            None => t,
        };
        if let Some(t) = start {
            let t = place(self, t);
            self.out.places.insert("start".into(), json!(t));
            let (a, b) = self.span(id)?;
            if t >= b {
                return no("that would leave a region under 1 sample");
            }
            if t >= a {
                if rippled {
                    self.close_gap(&every, a, t, &none)?;
                } else {
                    for lane in &every {
                        self.clear(*lane, a, t, &none, None)?;
                    }
                }
            } else {
                let edge: HashSet<String> = self
                    .l
                    .regions
                    .iter()
                    .filter(|r| r.at == a && r.end(self.n(r.lane)) <= b)
                    .map(|r| r.id.clone())
                    .collect();
                if rippled {
                    self.open_gap(&every, a, a - t, &none)?;
                    for e in &edge {
                        self.set_start(e, a)?;
                    }
                } else {
                    for e in &edge {
                        self.set_start(e, t)?;
                    }
                    for lane in &every {
                        self.clear(*lane, t, a, &edge, None)?;
                    }
                }
            }
        }
        if let Some(t) = end {
            let t = place(self, t);
            self.out.places.insert("end".into(), json!(t));
            let (a, b) = self.span(id)?;
            if t <= a {
                return no("that would leave a region under 1 sample");
            }
            if t <= b {
                if rippled {
                    self.close_gap(&every, t, b, &none)?;
                } else {
                    for lane in &every {
                        self.clear(*lane, t, b, &none, None)?;
                    }
                }
            } else {
                let edge: HashSet<String> = self
                    .l
                    .regions
                    .iter()
                    .filter(|r| r.at >= a && r.end(self.n(r.lane)) == b)
                    .map(|r| r.id.clone())
                    .collect();
                if rippled {
                    self.open_gap(&every, b, t - b, &edge)?;
                }
                for e in &edge {
                    self.set_end(e, t)?;
                }
                if !rippled {
                    for lane in &every {
                        self.clear(*lane, b, t, &edge, None)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn slip(&mut self, id: &str, by: i64) -> R<()> {
        let i = self.idx(id)?;
        let n = self.n(self.l.regions[i].lane);
        let r = &mut self.l.regions[i];
        if r.lane == Lane::All {
            return no("the cut lane's regions do not slip");
        }
        let Some(out) = r.out else {
            return no("a region at the growing end of a recording does not slip: split it first");
        };
        match (r.start.checked_add_signed(by), out.checked_add_signed(by)) {
            (Some(s), Some(o)) if o <= n => {
                r.start = s;
                r.out = Some(o);
                Ok(())
            }
            _ => no(format!(
                "no more of the recording there on {}",
                r.lane.words()
            )),
        }
    }

    pub(super) fn stretch(&mut self, id: &str, to: StretchTo, ripple: RippleMode) -> R<()> {
        let r = self.l.regions[self.idx(id)?].clone();
        if r.lane == Lane::All {
            return self.stretch_cut(id, to, ripple);
        }
        let n = self.n(r.lane);
        if r.out.is_none() {
            return no(
                "a region at the growing end of a recording does not stretch: split it first",
            );
        }
        let src = r.source_len(n);
        let len = match to {
            StretchTo::Speed(v) if (SPEED_MIN..=SPEED_MAX).contains(&v) => {
                (src as f64 / v).round() as u64
            }
            StretchTo::Speed(_) => 0,
            StretchTo::Length(l) => l,
            StretchTo::End(e) => e.saturating_sub(r.at),
        };
        let ratio = if len == 0 {
            0.0
        } else {
            src as f64 / len as f64
        };
        if !(SPEED_MIN - 1e-9..=SPEED_MAX + 1e-9).contains(&ratio) {
            return no(format!("speed: {SPEED_MIN} to {SPEED_MAX}"));
        }
        let (speed, new) = if len == src {
            (None, None)
        } else {
            let v = match to {
                StretchTo::Speed(v) => v,
                _ => ratio,
            };
            (Some(v), Some(len))
        };
        let (a, b) = (r.at, r.end(n));
        let t = a + len;
        let me = HashSet::from([id.to_owned()]);
        let lanes = self.rippled(ripple, &[r.lane]);
        if let Some(l) = &lanes {
            self.clear(r.lane, a, b, &me, None)?;
            if t > b {
                self.open_gap(l, b, t - b, &me)?;
            }
        }
        let i = self.idx(id)?;
        let x = &mut self.l.regions[i];
        x.speed = speed;
        x.len = new;
        fades_fit(x, n);
        match &lanes {
            Some(l) => self.close_gap(l, t, b, &me)?,
            None => self.settle(id)?,
        }
        self.out.places.insert("alone".into(), json!(true));
        self.out.places.insert("end".into(), json!(t));
        Ok(())
    }

    /// A stretch of a cut-lane region: its span on every lane together. The lanes are
    /// cut at its edges, and every region inside is placed and sized through the one
    /// speed (a gap in it too), so the tracks stay in time with each other.
    fn stretch_cut(&mut self, id: &str, to: StretchTo, ripple: RippleMode) -> R<()> {
        let (a, b) = self.span(id)?;
        let old = b - a;
        let len = match to {
            StretchTo::Speed(v) if (SPEED_MIN..=SPEED_MAX).contains(&v) => {
                (old as f64 / v).round() as u64
            }
            StretchTo::Speed(_) => 0,
            StretchTo::Length(l) => l,
            StretchTo::End(e) => e.saturating_sub(a),
        };
        let by = if len == 0 {
            0.0
        } else {
            old as f64 / len as f64
        };
        if !(SPEED_MIN - 1e-9..=SPEED_MAX + 1e-9).contains(&by) {
            return no(format!("speed: {SPEED_MIN} to {SPEED_MAX}"));
        }
        let group = self.cut_out(a, b)?;
        let every = self.every();
        let rippled = ripple != RippleMode::Off;
        if rippled && len > old {
            self.open_gap(&every, b, len - old, &group)?;
        }
        let scale = |x: u64| -> u64 {
            u64::try_from((u128::from(x) * u128::from(len) + u128::from(old / 2)) / u128::from(old))
                .unwrap_or(u64::MAX)
        };
        for i in 0..self.l.regions.len() {
            if !group.contains(&self.l.regions[i].id) {
                continue;
            }
            let n = self.n(self.l.regions[i].lane);
            let r = &mut self.l.regions[i];
            if r.out.is_none() {
                return no(
                    "a region at the growing end of a recording does not stretch: split it first",
                );
            }
            let (s, e) = (a + scale(r.at - a), a + scale(r.end(n) - a));
            let src = r.source_len(n);
            if e <= s {
                return no("that would leave a region under 1 sample");
            }
            r.at = s;
            if e - s == src {
                (r.speed, r.len) = (None, None);
            } else {
                (r.speed, r.len) = (Some(src as f64 / (e - s) as f64), Some(e - s));
            }
            fades_fit(r, n);
        }
        for m in &mut self.l.markers {
            if m.at >= a && m.at < b {
                m.at = a + scale(m.at - a);
            }
        }
        if rippled {
            self.close_gap(&every, a + len, b, &group)?;
        } else {
            for lane in &every {
                self.clear(*lane, b, a + len, &group, None)?;
            }
        }
        self.out.places.insert("end".into(), json!(a + len));
        Ok(())
    }
}
