//! An edit list as it is heard (§M.37): for a span of the timeline, each lane's sound
//! from its regions, with their gain and fades.
//!
//! A [`Plan`] is a list made ready to play: each lane's regions in the timeline's
//! order, with the fades their edges are played with. An edge with no fade of its own
//! takes a short one so a cut doesn't click, but not where the next region goes on
//! exactly where this one stops, nor at the recording's own start and end: a new list
//! plays as the recording, sample for sample.

use super::{Curve, EditList, Ground, Lane, Region};
use std::collections::BTreeMap;
use std::io;

/// The fade a cut edge is played with when a desk's setting doesn't say (milliseconds).
pub const CUT_FADE_MS: u64 = 5;

/// What gives a track's samples: `fetch(from, into)` fills `into` (a list a channel)
/// with them from sample `from` of its recording on.
pub type Fetch<'a> = dyn FnMut(u64, &mut [Vec<f32>]) -> io::Result<()> + 'a;

/// A region made ready to play.
#[derive(Debug, Clone, PartialEq)]
pub struct Piece {
    pub id: String,
    /// Its first sample on the timeline, and the one after its last (`None`: it grows
    /// with the recording).
    pub at: u64,
    pub end: Option<u64>,
    /// Its first sample in the lane's recording.
    pub start: u64,
    /// The samples of the recording it holds (`None`: it grows), and whether they are
    /// stretched to its length.
    pub source: Option<u64>,
    pub stretched: bool,
    /// Its gain, as a factor (0: muted).
    pub gain: f32,
    /// The fades it is played with: their lengths (0: none) and shapes.
    pub fade_in: (u64, Curve),
    pub fade_out: (u64, Curve),
    /// For a track's region stretched with every other track ([`Group`]): which of
    /// the plan's groups, and where its sound starts in the group before the stretch.
    pub group: Option<(usize, u64)>,
}

/// A span stretched on every lane together (a stretched region of the cut lane): the
/// tracks' regions in it go through one stretcher on one timeline, so they stay
/// sample-aligned with each other.
#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    /// The cut lane's region.
    pub id: String,
    /// Its span on the timeline.
    pub at: u64,
    pub end: u64,
    /// Its length before the stretch: the cut region's samples of the recording.
    pub source: u64,
}

impl Piece {
    /// The timeline sample after its last, its lane holding `n` samples now.
    pub fn end_now(&self, n: u64) -> u64 {
        self.end
            .unwrap_or_else(|| self.at + n.saturating_sub(self.start))
    }

    /// The sample of the lane's recording it plays at timeline sample `t` (held to its
    /// start), the lane holding `n` samples: a stretched one's recording spread over its
    /// length.
    pub fn source_at(&self, t: u64, n: u64) -> u64 {
        let d = t.saturating_sub(self.at);
        let end = self.end_now(n);
        let d = match self.source {
            Some(s) if self.stretched && end > self.at => {
                u64::try_from(u128::from(d) * u128::from(s) / u128::from(end - self.at))
                    .unwrap_or(u64::MAX)
            }
            _ => d,
        };
        self.start.saturating_add(d)
    }

    /// Its gain at timeline sample `t` (held to it), its own with its fades, the lane
    /// holding `n` samples.
    pub fn gain_now(&self, t: u64, n: u64) -> f32 {
        let end = self.end_now(n);
        if end <= self.at {
            return 0.0;
        }
        self.gain_at(t.clamp(self.at, end - 1), end)
    }

    /// Its gain at timeline sample `t` inside it: its own with its fades.
    fn gain_at(&self, t: u64, end: u64) -> f32 {
        let mut g = f64::from(self.gain);
        let (len, curve) = self.fade_in;
        if t - self.at < len {
            g *= curve.gain(((t - self.at) as f64 + 0.5) / len as f64);
        }
        let (len, curve) = self.fade_out;
        if end - t <= len {
            g *= curve.gain(((end - t) as f64 - 0.5) / len as f64);
        }
        g as f32
    }
}

/// An edit list made ready to play.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Plan {
    /// The list's name and revision.
    pub edit: String,
    pub rev: u64,
    lanes: BTreeMap<Lane, Vec<Piece>>,
    groups: Vec<Group>,
}

fn db(gain_db: f64) -> f32 {
    10f64.powf(gain_db / 20.0) as f32
}

impl Plan {
    /// The list as it plays, edges without a fade of their own given one of `cut_fade`
    /// samples (half the region at most).
    pub fn new(list: &EditList, g: &dyn Ground, cut_fade: u64) -> Plan {
        let mut lanes: BTreeMap<Lane, Vec<Piece>> = BTreeMap::new();
        let all: std::collections::BTreeSet<Lane> = list.regions.iter().map(|r| r.lane).collect();
        for lane in all {
            let n = g.len(lane).unwrap_or(0);
            let on: Vec<&Region> = list.lane(lane);
            let mut pieces = Vec::with_capacity(on.len());
            for (i, r) in on.iter().enumerate() {
                let len = r.len_now(n);
                let cut = cut_fade.min(len / 2);
                let joined_before = i > 0 && on[i - 1].joins(r, n);
                let joined_after = on.get(i + 1).is_some_and(|x| r.joins(x, n));
                // (The recording's own start and end are no cuts.)
                let fade_in = match r.fade_in {
                    Some(f) => (f.len, f.curve),
                    None if joined_before || r.start == 0 => (0, Curve::Linear),
                    None => (cut, Curve::Linear),
                };
                let fade_out = match r.fade_out {
                    Some(f) => (f.len, f.curve),
                    None if joined_after || r.out.is_none_or(|o| o >= n) => (0, Curve::Linear),
                    None => (cut, Curve::Linear),
                };
                pieces.push(Piece {
                    id: r.id.clone(),
                    at: r.at,
                    end: r.out.map(|_| r.at + len),
                    start: r.start,
                    source: r.out.map(|o| o.saturating_sub(r.start)),
                    stretched: r.stretched(),
                    gain: if r.mute { 0.0 } else { db(r.gain_db) },
                    fade_in,
                    fade_out,
                    group: None,
                });
            }
            lanes.insert(lane, pieces);
        }
        // The spans stretched on every lane together: each stretched region of the cut
        // lane, with the tracks' regions inside it that are stretched as it is.
        let groups: Vec<Group> = lanes
            .get(&Lane::All)
            .into_iter()
            .flatten()
            .filter(|c| c.stretched)
            .filter_map(|c| {
                Some(Group {
                    id: c.id.clone(),
                    at: c.at,
                    end: c.end?,
                    source: c.source?,
                })
            })
            .collect();
        for (lane, pieces) in &mut lanes {
            if *lane == Lane::All {
                continue;
            }
            for p in pieces.iter_mut().filter(|p| p.stretched) {
                let (Some(end), Some(source)) = (p.end, p.source) else {
                    continue;
                };
                p.group = groups.iter().enumerate().find_map(|(i, g)| {
                    let len = u128::from((g.end - g.at).max(1));
                    let src = u128::from(g.source);
                    // (Stretched as the group is: its length what the group's speed
                    // makes of its samples, to a sample or two of rounding.)
                    let fits = u128::from(source) * len / src.max(1);
                    let inside = p.at >= g.at && end <= g.end;
                    (inside && fits.abs_diff(u128::from(end - p.at)) <= 2).then(|| {
                        let before = u128::from(p.at - g.at) * src / len;
                        (i, u64::try_from(before).unwrap_or(u64::MAX))
                    })
                });
            }
        }
        Plan {
            edit: list.edit.clone(),
            rev: list.rev,
            lanes,
            groups,
        }
    }

    /// A lane's pieces, in the timeline's order.
    pub fn lane(&self, lane: Lane) -> &[Piece] {
        self.lanes.get(&lane).map_or(&[], Vec::as_slice)
    }

    /// The spans stretched on every lane together.
    pub fn groups(&self) -> &[Group] {
        &self.groups
    }

    /// The timeline's length, each lane holding what `len` says now.
    pub fn frames(&self, len: impl Fn(Lane) -> u64) -> u64 {
        self.lanes
            .iter()
            .flat_map(|(lane, p)| p.iter().map(|x| x.end_now(len(*lane))))
            .max()
            .unwrap_or(0)
    }

    /// A lane's pieces that touch the span `t..t + len`, the lane holding `n` samples.
    pub fn touching(&self, lane: Lane, t: u64, len: u64, n: u64) -> &[Piece] {
        let Some(p) = self.lanes.get(&lane) else {
            return &[];
        };
        // (In the timeline's order; only neighbours overlap, so the ends rise too.)
        let from = p.partition_point(|x| x.end_now(n) <= t);
        let to = p.partition_point(|x| x.at < t + len);
        if from >= to { &[] } else { &p[from..to] }
    }

    /// The recording sample of the cut lane at timeline sample `t` (`None`: nothing of
    /// the recording is there), the recording holding `n` samples.
    pub fn recording_at(&self, t: u64, n: u64) -> Option<u64> {
        let p = self.touching(Lane::All, t, 1, n).first()?;
        let end = p.end_now(n);
        let d = t - p.at;
        Some(match p.source {
            Some(s) if p.stretched && end > p.at => {
                p.start
                    + u64::try_from(u128::from(d) * u128::from(s) / u128::from(end - p.at)).ok()?
            }
            _ => p.start + d,
        })
    }

    /// A lane's sound over the timeline span `t..t + out[0].len()` added into `out` (one
    /// list a channel of the lane's track, silence where they are given), the lane
    /// holding `n` samples. `fetch(from, into)` fills `into` (a list a channel) with the
    /// track's samples from `from` on. A stretched region is not played here: its
    /// reader runs it through a stretcher of its own.
    pub fn lane_into(
        &self,
        lane: Lane,
        n: u64,
        t: u64,
        out: &mut [Vec<f32>],
        scratch: &mut Vec<Vec<f32>>,
        fetch: &mut Fetch<'_>,
    ) -> io::Result<()> {
        let len = out.first().map_or(0, Vec::len) as u64;
        for p in self.touching(lane, t, len, n) {
            if p.gain == 0.0 || p.stretched {
                continue;
            }
            let end = p.end_now(n);
            let (a, b) = (p.at.max(t), end.min(t + len));
            if a >= b {
                continue;
            }
            let k = (b - a) as usize;
            scratch.resize(out.len(), Vec::new());
            for s in scratch.iter_mut() {
                s.clear();
                s.resize(k, 0.0);
            }
            fetch(p.start + (a - p.at), scratch)?;
            let off = (a - t) as usize;
            let plain = p.gain == 1.0 && a - p.at >= p.fade_in.0 && end - b >= p.fade_out.0;
            for (o, s) in out.iter_mut().zip(scratch.iter()) {
                let o = &mut o[off..off + k];
                if plain {
                    // (As recorded: the samples themselves.)
                    for (x, y) in o.iter_mut().zip(s) {
                        *x += *y;
                    }
                } else {
                    for (i, (x, y)) in o.iter_mut().zip(s).enumerate() {
                        *x += *y * p.gain_at(a + i as u64, end);
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::Lengths;
    use super::super::ops::{Op, apply};
    use super::*;
    use serde_json::json;

    const LEN: u64 = 10_000;

    fn ground() -> Lengths {
        Lengths {
            tracks: BTreeMap::from([(1, LEN)]),
            frames: None,
            growing: false,
        }
    }

    fn list(ops: &[serde_json::Value]) -> EditList {
        let mut l = EditList::new("t", 48_000, &ground());
        let ops: Vec<Op> = ops
            .iter()
            .map(|o| Op::parse(o, 48_000).expect("an op"))
            .collect();
        apply(&mut l, &ops, &ground()).expect("done");
        l
    }

    /// Track 1 over `t..t + len`, its recording's sample `i` holding `i + 1`.
    fn heard(plan: &Plan, t: u64, len: usize) -> Vec<f32> {
        let mut out = vec![vec![0f32; len]];
        let mut scratch = Vec::new();
        plan.lane_into(
            Lane::Track(1),
            LEN,
            t,
            &mut out,
            &mut scratch,
            &mut |from, into| {
                for (i, x) in into[0].iter_mut().enumerate() {
                    *x = (from + i as u64 + 1) as f32;
                }
                Ok(())
            },
        )
        .expect("fetched");
        out.remove(0)
    }

    #[test]
    fn a_new_list_plays_the_samples_themselves() {
        let plan = Plan::new(&list(&[]), &ground(), 240);
        assert_eq!(plan.frames(|_| LEN), LEN);
        let all = heard(&plan, 0, LEN as usize);
        assert!(all.iter().enumerate().all(|(i, x)| *x == (i + 1) as f32));
        // (A split by itself is not heard.)
        let l = list(&[json!({"op": "split", "at": 5000, "lanes": "all"})]);
        assert_eq!(heard(&Plan::new(&l, &ground(), 240), 0, LEN as usize), all);
        assert_eq!(
            heard(&Plan::new(&l, &ground(), 240), 4990, 20),
            all[4990..5010]
        );
        // (Past the end: silence.)
        assert_eq!(
            heard(&plan, LEN - 2, 4),
            [(LEN - 1) as f32, LEN as f32, 0.0, 0.0]
        );
    }

    #[test]
    fn a_cut_edge_takes_a_short_fade() {
        // (2000..3000 cut away, the rest closed up: a cut at 2000.)
        let l = list(&[
            json!({"op": "delete", "from": 2000, "to": 3000, "lanes": "all", "ripple": true}),
        ]);
        let plan = Plan::new(&l, &ground(), 100);
        assert_eq!(plan.frames(|_| LEN), LEN - 1000);
        let h = heard(&plan, 1800, 400);
        assert_eq!(h[0], 1801.0, "before the fade: as recorded");
        assert_eq!(h[99], 1900.0);
        assert!(h[199] < 2000.0 * 0.01, "faded out into the cut");
        assert!(h[200] < 3001.0 * 0.01, "and in after it");
        assert_eq!(h[300], 3101.0);
        assert!((h[150] / 1951.0 - 0.495).abs() < 0.01, "half way: half");
        // (None asked for: the samples themselves on both sides.)
        let h = heard(&Plan::new(&l, &ground(), 0), 1999, 2);
        assert_eq!(h, [2000.0, 3001.0]);
        assert_eq!(plan.recording_at(1999, LEN), Some(1999));
        assert_eq!(plan.recording_at(2000, LEN), Some(3000));
        assert_eq!(plan.recording_at(LEN - 1000, LEN), None);
    }

    #[test]
    fn gain_mute_fades_and_crossfades_are_heard() {
        let l = list(&[
            json!({"op": "split", "at": 5000, "lanes": [1]}),
            json!({"op": "set", "region": "r2", "gain_db": -6.0206}),
            json!({"op": "crossfade", "left": "r2", "right": "r3", "len": 1000, "curve": "linear"}),
        ]);
        let plan = Plan::new(&l, &ground(), 240);
        let h = heard(&plan, 0, LEN as usize);
        assert!((h[100] - 101.0 * 0.5).abs() < 0.01, "the region's gain");
        // (In the middle of a linear crossfade: half of each side, the same sample.)
        let mid = 5000.0 + 1.0;
        let want = mid * 0.5 * 0.5 + mid * 0.5;
        assert!((h[5000] - want).abs() < 2.0, "{} vs {want}", h[5000]);
        assert_eq!(h[6000], 6001.0, "after it: the later region alone");
        let l = list(&[
            json!({"op": "split", "at": 5000, "lanes": [1]}),
            json!({"op": "set", "region": "r2", "mute": true}),
            json!({"op": "set", "region": "r3", "fade_in": {"len": 10, "curve": "power"}}),
        ]);
        let h = heard(&Plan::new(&l, &ground(), 0), 4998, 14);
        assert_eq!(h[..2], [0.0, 0.0]);
        assert!(h[2] > 0.0 && h[2] < 5001.0 * 0.1);
        assert!(h[3] > h[2] && h[11] > 5009.0 * 0.99);
        assert_eq!(h[12], 5011.0);
    }

    #[test]
    fn a_growing_region_plays_what_is_there() {
        let g = Lengths {
            growing: true,
            ..ground()
        };
        let l = EditList::new("t", 48_000, &g);
        let plan = Plan::new(&l, &g, 240);
        assert_eq!(plan.frames(|_| LEN), LEN);
        assert_eq!(plan.frames(|_| LEN + 500), LEN + 500);
        assert_eq!(
            plan.touching(Lane::Track(1), LEN + 100, 10, LEN + 500)
                .len(),
            1
        );
        assert!(plan.touching(Lane::Track(1), LEN + 100, 10, LEN).is_empty());
    }

    #[test]
    fn a_piece_says_its_recording_and_gain_at_a_place() {
        let l = list(&[
            json!({"op": "delete", "from": 2000, "to": 3000, "lanes": "all", "ripple": true}),
            json!({"op": "set", "region": "r2", "gain_db": -6.0206}),
        ]);
        let plan = Plan::new(&l, &ground(), 100);
        let p = plan.touching(Lane::Track(1), 0, LEN, LEN);
        assert_eq!(p.len(), 2);
        assert_eq!(
            (p[0].source_at(1500, LEN), p[1].source_at(2500, LEN)),
            (1500, 3500)
        );
        // (Held to its start; gain held to it, with its cut fades.)
        assert_eq!(p[1].source_at(0, LEN), 3000);
        assert!((p[0].gain_now(1000, LEN) - 0.5).abs() < 1e-3);
        assert!(p[0].gain_now(1999, LEN) < 0.01, "faded out into the cut");
        assert_eq!(p[0].gain_now(LEN, LEN), p[0].gain_now(1999, LEN));
        // (A stretched one: its recording spread over its length.)
        let l = list(&[json!({"op": "stretch", "region": "r2", "length": 2 * LEN})]);
        let plan = Plan::new(&l, &ground(), 0);
        let p = &plan.touching(Lane::Track(1), 0, 2 * LEN, LEN)[0];
        assert!(p.stretched);
        assert_eq!(p.source_at(5000, LEN), 2500);
        assert_eq!(p.source_at(2 * LEN, LEN), LEN);
    }
}
