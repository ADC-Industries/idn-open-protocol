//! A step's operations done on a list ([`apply`]): what they are made of (spans cleared,
//! gaps opened and closed, regions cut and healed), and each op handed to its own part.

use super::check::{check, crossfaded};
use super::{Lanes, Op, Outcome, R, Refused, Ripple, RippleMode, Snap, no};
use crate::record::edit::{
    EditList, Ground, Lane, MARKERS_MAX, Marker, REGIONS_MAX, Region, RegionMarker,
};
use serde_json::json;
use std::collections::HashSet;

mod place;
mod resize;
mod values;

/// A region's start moved to timeline sample `t`, its sound staying where it is: more
/// of the recording uncovered, or less of it used.
fn start_to(r: &mut Region, t: u64, n: u64) -> R<()> {
    if t >= r.end(n) {
        return no("that would leave a region under 1 sample");
    }
    if t >= r.at {
        let d = t - r.at;
        let sd = r.source_of(d, n).min(r.source_len(n).saturating_sub(1));
        if r.stretched() {
            r.len = r.len.map(|l| l - d);
        }
        r.start += sd;
    } else {
        let d = r.at - t;
        let sd = r.source_of(d, n);
        if sd > r.start {
            return no(format!(
                "no more of the recording before that on {}",
                r.lane.words()
            ));
        }
        if r.stretched() {
            r.len = r.len.map(|l| l + d);
        }
        r.start -= sd;
    }
    r.at = t;
    fades_fit(r, n);
    Ok(())
}

/// A region's end moved to timeline sample `t`.
fn end_to(r: &mut Region, t: u64, n: u64) -> R<()> {
    let end = r.end(n);
    if t <= r.at {
        return no("that would leave a region under 1 sample");
    }
    if t <= end {
        let d = end - t;
        let sd = r.source_of(d, n).min(r.source_len(n).saturating_sub(1));
        let out = r.out_now(n) - sd;
        if r.stretched() {
            r.len = r.len.map(|l| l - d);
        }
        r.out = Some(out);
    } else {
        let d = t - end;
        let sd = r.source_of(d, n);
        let out = r.out_now(n).saturating_add(sd);
        if r.out.is_none() || out > n {
            return no(format!(
                "no more of the recording after that on {}",
                r.lane.words()
            ));
        }
        if r.stretched() {
            r.len = r.len.map(|l| l + d);
        }
        r.out = Some(out);
    }
    fades_fit(r, n);
    Ok(())
}

/// A region's fades kept inside it.
fn fades_fit(r: &mut Region, n: u64) {
    let len = r.len_now(n);
    for f in [&mut r.fade_in, &mut r.fade_out] {
        if let Some(x) = f {
            x.len = x.len.min(len);
            if x.len == 0 {
                *f = None;
            }
        }
    }
}

struct Work<'a> {
    l: &'a mut EditList,
    g: &'a dyn Ground,
    out: Outcome,
}

impl Work<'_> {
    fn n(&self, lane: Lane) -> u64 {
        self.g.len(lane).unwrap_or(0)
    }

    fn idx(&self, id: &str) -> R<usize> {
        match self.l.regions.iter().position(|r| r.id == id) {
            Some(i) => Ok(i),
            None => no(format!("no region {id}")),
        }
    }

    fn span(&self, id: &str) -> R<(u64, u64)> {
        let r = &self.l.regions[self.idx(id)?];
        Ok((r.at, r.end(self.n(r.lane))))
    }

    /// Every lane: the cut lane, the recording's tracks, and any other a region is on.
    fn every(&self) -> Vec<Lane> {
        let mut v = vec![Lane::All];
        v.extend(self.g.tracks().into_iter().map(Lane::Track));
        for r in &self.l.regions {
            if !v.contains(&r.lane) {
                v.push(r.lane);
            }
        }
        v
    }

    fn lanes(&self, lanes: &Lanes) -> R<Vec<Lane>> {
        match lanes {
            Lanes::All => Ok(self.every()),
            Lanes::Tracks(t) => t
                .iter()
                .map(|n| match self.g.len(Lane::Track(*n)) {
                    Some(_) => Ok(Lane::Track(*n)),
                    None => no(format!("no track {n} in the recording")),
                })
                .collect(),
        }
    }

    /// The lanes a ripple moves: none, the op's own, or every one.
    fn rippled(&self, mode: RippleMode, own: &[Lane]) -> Option<Vec<Lane>> {
        match mode {
            RippleMode::Off => None,
            RippleMode::Lanes => Some(own.to_vec()),
            RippleMode::All => Some(self.every()),
        }
    }

    fn set_start(&mut self, id: &str, t: u64) -> R<()> {
        let i = self.idx(id)?;
        let n = self.n(self.l.regions[i].lane);
        start_to(&mut self.l.regions[i], t, n)
    }

    fn set_end(&mut self, id: &str, t: u64) -> R<()> {
        let i = self.idx(id)?;
        let n = self.n(self.l.regions[i].lane);
        end_to(&mut self.l.regions[i], t, n)
    }

    fn remove(&mut self, id: &str) {
        self.l.regions.retain(|r| r.id != id);
    }

    fn add(&mut self, r: Region) -> R<()> {
        if self.l.regions.len() >= REGIONS_MAX {
            return Err(Refused::Limit("regions"));
        }
        self.l.regions.push(r);
        Ok(())
    }

    /// The region cut at timeline sample `t` inside it: the earlier piece keeps the id,
    /// the later one's new id is answered.
    fn split(&mut self, id: &str, t: u64) -> R<String> {
        let i = self.idx(id)?;
        let n = self.n(self.l.regions[i].lane);
        let mut right = self.l.regions[i].clone();
        let end = right.end(n);
        if t <= right.at || t >= end || right.source_len(n) < 2 {
            return no("that would leave a region under 1 sample");
        }
        let d = t - right.at;
        let cut = right.start + right.source_of(d, n).clamp(1, right.source_len(n) - 1);
        let stretched = right.stretched();
        let total = right.len_now(n);
        right.id = self.l.id('r');
        let left = &mut self.l.regions[i];
        left.out = Some(cut);
        left.fade_out = None;
        left.markers.retain(|m| m.at < cut);
        right.start = cut;
        right.at = t;
        right.fade_in = None;
        right.markers.retain(|m| m.at >= cut);
        if stretched {
            left.len = Some(d);
            right.len = Some(total - d);
        }
        fades_fit(left, n);
        fades_fit(&mut right, n);
        let new = right.id.clone();
        self.add(right)?;
        Ok(new)
    }

    /// A lane's regions that lie across timeline sample `t` cut there.
    fn split_lane(&mut self, lane: Lane, t: u64, except: &HashSet<String>) -> R<()> {
        let n = self.n(lane);
        let under: Vec<String> = self
            .l
            .regions
            .iter()
            .filter(|r| r.lane == lane && r.at < t && t < r.end(n) && !except.contains(&r.id))
            .map(|r| r.id.clone())
            .collect();
        for id in under {
            self.split(&id, t)?;
        }
        Ok(())
    }

    fn crossfaded(&self, a: &Region, b: &Region) -> bool {
        crossfaded(a, b, self.n(a.lane))
    }

    /// The span `a..b` of a lane made empty of every region but those in `keep`: what
    /// is underneath is trimmed, removed when covered whole, split round it when
    /// covered in the middle. A region still in a crossfade with `partner` is left.
    fn clear(
        &mut self,
        lane: Lane,
        a: u64,
        b: u64,
        keep: &HashSet<String>,
        partner: Option<&str>,
    ) -> R<()> {
        if a >= b {
            return Ok(());
        }
        let n = self.n(lane);
        let partner = partner.and_then(|p| self.l.region(p).cloned());
        let under: Vec<String> = self
            .l
            .regions
            .iter()
            .filter(|r| r.lane == lane && r.at < b && a < r.end(n) && !keep.contains(&r.id))
            .map(|r| r.id.clone())
            .collect();
        for id in under {
            let r = &self.l.regions[self.idx(&id)?];
            let (s, e) = (r.at, r.end(n));
            if partner.as_ref().is_some_and(|p| self.crossfaded(p, r)) {
                continue;
            }
            if s >= a && e <= b {
                self.remove(&id);
            } else if s < a && e > b {
                self.split(&id, b)?;
                self.set_end(&id, a)?;
            } else if s < a {
                self.set_end(&id, a)?;
            } else {
                self.set_start(&id, b)?;
            }
        }
        Ok(())
    }

    /// What lies under a region placed or moved trimmed away (its crossfades that still
    /// hold are kept).
    fn settle(&mut self, id: &str) -> R<()> {
        let (a, b) = self.span(id)?;
        let lane = self.l.regions[self.idx(id)?].lane;
        let keep = HashSet::from([id.to_owned()]);
        self.clear(lane, a, b, &keep, Some(id))
    }

    /// Everything from `from` on moved by `by` on `lanes`; with the cut lane, the
    /// timeline's markers too.
    fn shift(&mut self, lanes: &[Lane], from: u64, by: i64, except: &HashSet<String>) -> R<()> {
        if by == 0 {
            return Ok(());
        }
        for r in &mut self.l.regions {
            if lanes.contains(&r.lane) && r.at >= from && !except.contains(&r.id) {
                r.at = match r.at.checked_add_signed(by) {
                    Some(at) => at,
                    None => return no("that would move a region before the timeline's start"),
                };
            }
        }
        if lanes.contains(&Lane::All) {
            for m in &mut self.l.markers {
                if m.at >= from {
                    m.at = m.at.saturating_add_signed(by);
                }
            }
        }
        self.out.ripples.push(Ripple {
            lanes: lanes.to_vec(),
            from,
            by,
        });
        Ok(())
    }

    /// A gap of `len` opened at `p` on `lanes`: what lies across `p` is cut there, and
    /// everything from `p` on moves later.
    fn open_gap(&mut self, lanes: &[Lane], p: u64, len: u64, except: &HashSet<String>) -> R<()> {
        for lane in lanes {
            self.split_lane(*lane, p, except)?;
        }
        let by = i64::try_from(len).map_err(|_| Refused::Other("too far".into()))?;
        self.shift(lanes, p, by, except)
    }

    /// The span `a..b` closed on `lanes`: what is in it is cut away, and everything
    /// after it moves earlier.
    fn close_gap(&mut self, lanes: &[Lane], a: u64, b: u64, except: &HashSet<String>) -> R<()> {
        if a >= b {
            return Ok(());
        }
        for lane in lanes {
            self.clear(*lane, a, b, except, None)?;
        }
        if lanes.contains(&Lane::All) {
            for m in &mut self.l.markers {
                if m.at >= a && m.at < b {
                    m.at = b;
                }
            }
        }
        let by = i64::try_from(b - a).map_err(|_| Refused::Other("too far".into()))?;
        self.shift(lanes, b, -by, except)
    }

    /// Overlaps that are no crossfade taken away: the earlier region stops where the
    /// later one starts.
    fn heal(&mut self) -> R<()> {
        let lanes: HashSet<Lane> = self.l.regions.iter().map(|r| r.lane).collect();
        let mut gone: HashSet<usize> = HashSet::new();
        for lane in lanes {
            let n = self.n(lane);
            // (The lane's regions by their place in the list, in the timeline's order: a
            // trimmed end changes neither.)
            let mut ix: Vec<usize> = (0..self.l.regions.len())
                .filter(|i| self.l.regions[*i].lane == lane)
                .collect();
            ix.sort_by_key(|i| self.l.regions[*i].at);
            let mut w = 0;
            while w + 1 < ix.len() {
                let (a, b) = (&self.l.regions[ix[w]], &self.l.regions[ix[w + 1]]);
                let (a_end, b_at) = (a.end(n), b.at);
                let third = ix.get(w + 2).is_some_and(|c| a_end > self.l.regions[*c].at);
                if a_end <= b_at || (crossfaded(a, b, n) && !third) {
                    w += 1;
                } else if b_at > a.at {
                    end_to(&mut self.l.regions[ix[w]], b_at, n)?;
                    w += 1;
                } else {
                    gone.insert(ix.remove(w));
                    w = w.saturating_sub(1);
                }
            }
        }
        if !gone.is_empty() {
            let mut i = 0;
            self.l.regions.retain(|_| {
                i += 1;
                !gone.contains(&(i - 1))
            });
        }
        Ok(())
    }

    /// The place `t` on a track's lane moved to the nearest zero crossing of its sound.
    fn snapped(&self, track: u32, t: u64, snap: Snap) -> u64 {
        let lane = Lane::Track(track);
        let n = self.n(lane);
        let Some((r, src)) = self.l.under(lane, t, self.g).into_iter().next() else {
            return t;
        };
        self.snapped_in(r, src, snap, n).unwrap_or(t)
    }

    /// The timeline place of the zero crossing nearest sample `src` of a region's lane.
    fn snapped_in(&self, r: &Region, src: u64, snap: Snap, n: u64) -> Option<u64> {
        let Lane::Track(track) = r.lane else {
            return None;
        };
        let z = self.g.zero(track, src, snap.within)?;
        if z >= r.start {
            Some(r.at + r.timeline_of(z - r.start, n))
        } else {
            r.at.checked_sub(r.timeline_of(r.start - z, n))
        }
    }

    /// The regions that lie whole inside `a..b`, on every lane.
    fn inside(&self, a: u64, b: u64) -> HashSet<String> {
        self.l
            .regions
            .iter()
            .filter(|r| r.at >= a && r.end(self.n(r.lane)) <= b)
            .map(|r| r.id.clone())
            .collect()
    }

    /// Every lane cut at the edges of `a..b`: what lies inside then goes as one.
    fn cut_out(&mut self, a: u64, b: u64) -> R<HashSet<String>> {
        let none = HashSet::new();
        for lane in self.every() {
            self.split_lane(lane, a, &none)?;
            self.split_lane(lane, b, &none)?;
        }
        Ok(self.inside(a, b))
    }

    fn one(&mut self, op: &Op) -> R<()> {
        match op {
            Op::Split { at, lanes, snap } => self.split_op(*at, lanes, *snap),
            Op::Trim {
                region,
                start,
                end,
                ripple,
                snap,
            } => self.trim(region, *start, *end, *ripple, *snap),
            Op::Slip { region, by } => self.slip(region, *by),
            Op::Stretch { region, to, ripple } => self.stretch(region, *to, *ripple),
            Op::Move { region, to, ripple } => self.move_op(region, *to, *ripple),
            Op::Delete { region, ripple } => self.delete(region, *ripple),
            Op::DeleteRange {
                from,
                to,
                lanes,
                ripple,
            } => self.delete_range(*from, *to, lanes, *ripple),
            Op::Duplicate { region, at, ripple } => self.duplicate(region, *at, *ripple),
            Op::Insert {
                lane,
                start,
                out,
                at,
                ripple,
            } => self.insert(*lane, *start, *out, *at, *ripple),
            Op::Set { region, values } => self.set(region, values),
            Op::Crossfade {
                left,
                right,
                len,
                curve,
            } => self.crossfade(left, right, *len, *curve),
            Op::MarkerAdd { at, name, color } => {
                if self.marker_count() >= MARKERS_MAX {
                    return Err(Refused::Limit("markers"));
                }
                let id = self.l.id('m');
                self.out.places.insert("marker".into(), json!(id));
                self.l.markers.push(Marker {
                    id,
                    at: *at,
                    name: name.clone(),
                    color: color.clone(),
                });
                Ok(())
            }
            Op::MarkerSet {
                marker,
                at,
                name,
                color,
            } => {
                let m = self.marker(marker)?;
                if let Some(at) = at {
                    m.at = *at;
                }
                if let Some(n) = name {
                    m.name.clone_from(n);
                }
                if let Some(c) = color {
                    m.color.clone_from(c);
                }
                Ok(())
            }
            Op::MarkerDelete { marker } => {
                self.marker(marker)?;
                self.l.markers.retain(|m| m.id != *marker);
                Ok(())
            }
            Op::RegionMarkerAdd { region, at, name } => {
                if self.marker_count() >= MARKERS_MAX {
                    return Err(Refused::Limit("markers"));
                }
                let i = self.idx(region)?;
                let id = self.l.id('k');
                self.out.places.insert("marker".into(), json!(id));
                self.l.regions[i].markers.push(RegionMarker {
                    id,
                    at: *at,
                    name: name.clone(),
                });
                Ok(())
            }
            Op::RegionMarkerSet {
                region,
                marker,
                at,
                name,
            } => {
                let i = self.idx(region)?;
                let Some(m) = self.l.regions[i]
                    .markers
                    .iter_mut()
                    .find(|m| m.id == *marker)
                else {
                    return no(format!("no marker {marker} in region {region}"));
                };
                if let Some(at) = at {
                    m.at = *at;
                }
                if let Some(n) = name {
                    m.name.clone_from(n);
                }
                Ok(())
            }
            Op::RegionMarkerDelete { region, marker } => {
                let i = self.idx(region)?;
                let had = self.l.regions[i].markers.len();
                self.l.regions[i].markers.retain(|m| m.id != *marker);
                if self.l.regions[i].markers.len() == had {
                    return no(format!("no marker {marker} in region {region}"));
                }
                Ok(())
            }
        }
    }
}

/// A step's `ops` done on `list`, in order. An `Err` leaves `list` part-changed: the
/// caller works on a copy.
pub fn apply(list: &mut EditList, ops: &[Op], g: &dyn Ground) -> R<Outcome> {
    let mut w = Work {
        l: list,
        g,
        out: Outcome::default(),
    };
    for op in ops {
        w.one(op)?;
        w.heal()?;
    }
    let out = w.out;
    check(list, g)?;
    Ok(out)
}
