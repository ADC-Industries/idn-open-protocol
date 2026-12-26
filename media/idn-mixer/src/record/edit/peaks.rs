//! An edit list's waveform data (§M.37): a lane's peaks on the timeline, made from the
//! recorded ones (§M.34) by region, with their gain and fades. Nothing is written.

use super::Lane;
use super::play::Plan;
use crate::record::peaks::Range;
use std::io;

/// What reads a lane's recorded peaks: `read(a, b)` gives them from sample `a` of its
/// recording up to `b`, a pair every `level` samples ([`crate::record::peaks::read`]).
pub type ReadPeaks<'a> = dyn FnMut(u64, u64) -> io::Result<Range> + 'a;

/// A span of a lane's recorded peaks: a pair every `level` samples from `from`.
struct Recorded {
    from: u64,
    level: u64,
    min: Vec<i8>,
    max: Vec<i8>,
}

impl Recorded {
    /// The recording's samples `a..b`, read again where one read ends early.
    fn read(a: u64, b: u64, level: u64, read: &mut ReadPeaks<'_>) -> io::Result<Recorded> {
        let from = a / level * level;
        let mut r = Recorded {
            from,
            level,
            min: Vec::new(),
            max: Vec::new(),
        };
        let mut at = from;
        while at < b {
            let got = read(at, b)?;
            if got.min.is_empty() || u64::from(got.level) != level || got.from != at {
                break;
            }
            at += level * got.min.len() as u64;
            r.min.extend(got.min);
            r.max.extend(got.max);
        }
        Ok(r)
    }

    /// The lowest and the highest of the pairs that cover the recording's samples
    /// `a..b` (`None`: none read there).
    fn over(&self, a: u64, b: u64) -> Option<(f32, f32)> {
        let i = usize::try_from(a.checked_sub(self.from)? / self.level).ok()?;
        let last = b.max(a + 1) - 1 - self.from;
        let j = usize::try_from(last / self.level)
            .ok()?
            .min(self.min.len().checked_sub(1)?);
        if i > j {
            return None;
        }
        let lo = *self.min[i..=j].iter().min()?;
        let hi = *self.max[i..=j].iter().max()?;
        Some((f32::from(lo), f32::from(hi)))
    }
}

/// One pair of the timeline being made.
#[derive(Debug, Clone, Copy, Default)]
struct Pair {
    lo: f32,
    hi: f32,
    any: bool,
    /// The timeline samples of it a region covers, and the furthest one covered yet.
    covered: u64,
    reach: u64,
    /// The last region's part of it: where that ends, its lowest and highest.
    last: Option<(u64, f32, f32)>,
}

impl Pair {
    fn take(&mut self, lo: f32, hi: f32) {
        if self.any {
            self.lo = self.lo.min(lo);
            self.hi = self.hi.max(hi);
        } else {
            (self.lo, self.hi, self.any) = (lo, hi, true);
        }
    }

    /// A region's part `x0..x1` of it (regions in the timeline's order), its lowest and
    /// highest.
    fn add(&mut self, x0: u64, x1: u64, lo: f32, hi: f32) {
        if let Some((end, l, h)) = self.last
            && x0 < end
        {
            // (Two regions over each other, a crossfade: their sound adds up.)
            self.take(l + lo, h + hi);
        }
        self.take(lo, hi);
        self.covered += x1.saturating_sub(x0.max(self.reach));
        self.reach = self.reach.max(x1);
        self.last = Some((x1, lo, hi));
    }

    /// As the waveform data has it, `span` timeline samples long: silence where no
    /// region is counts too.
    fn done(mut self, span: u64) -> (i8, i8) {
        if self.covered < span {
            self.take(0.0, 0.0);
        }
        (
            self.lo.clamp(-127.0, 127.0).floor() as i8,
            self.hi.clamp(-127.0, 127.0).ceil() as i8,
        )
    }
}

/// A lane's waveform data on the list's timeline: the lowest and the highest (full scale
/// ±127) of each `level` samples from timeline sample `from` (a multiple of `level`), at
/// most `pairs` of them and none past `frames` (the timeline's length), the lane holding
/// `n` samples. `read` gives the lane's recorded peaks at `level`.
///
/// Made by region: each pair from the recorded pairs that cover what the regions there
/// play of the recording, scaled by the region's gain and by its fade's gain at the
/// middle of the region's part of the pair; where two regions are over each other (a
/// crossfade) their peaks add up (lowest with lowest, highest with highest); silence
/// where no region is. Accurate to a pair, not a sample: pairs' edges don't line up
/// with regions' edges, so a pair may show up to a recorded pair's sound more than is
/// played in it. A stretched region's recorded pairs are spread over its length on the
/// timeline (the nearest pairs).
#[allow(clippy::too_many_arguments)]
pub fn lane_peaks(
    plan: &Plan,
    lane: Lane,
    n: u64,
    frames: u64,
    level: u64,
    from: u64,
    pairs: usize,
    read: &mut ReadPeaks<'_>,
) -> io::Result<(Vec<i8>, Vec<i8>)> {
    let level = level.max(1);
    let end = from
        .saturating_add(level.saturating_mul(pairs as u64))
        .min(frames);
    if end <= from {
        return Ok((Vec::new(), Vec::new()));
    }
    let count = usize::try_from((end - from).div_ceil(level)).unwrap_or(pairs);
    let mut out = vec![Pair::default(); count];
    for p in plan.touching(lane, from, end - from, n) {
        let (ta, tb) = (p.at.max(from), p.end_now(n).min(end));
        if ta >= tb {
            continue;
        }
        let recorded = Recorded::read(p.source_at(ta, n), p.source_at(tb, n), level, read)?;
        let first = ((ta - from) / level) as usize;
        let last = (((tb - 1 - from) / level) as usize).min(count - 1);
        for (k, pair) in out.iter_mut().enumerate().take(last + 1).skip(first) {
            let b0 = from + k as u64 * level;
            let (x0, x1) = (ta.max(b0), tb.min(b0 + level));
            let g = p.gain_now(x0 + (x1 - x0) / 2, n);
            // (Past what is read of a recording still being made: silence.)
            let (lo, hi) = recorded
                .over(p.source_at(x0, n), p.source_at(x1, n))
                .unwrap_or((0.0, 0.0));
            pair.add(x0, x1, lo * g, hi * g);
        }
    }
    let mut min = Vec::with_capacity(count);
    let mut max = Vec::with_capacity(count);
    for (k, pair) in out.into_iter().enumerate() {
        let b0 = from + k as u64 * level;
        let (lo, hi) = pair.done((b0 + level).min(end) - b0);
        min.push(lo);
        max.push(hi);
    }
    Ok((min, max))
}

#[cfg(test)]
mod tests {
    use super::super::ops::{Op, apply};
    use super::super::{EditList, Lengths};
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    const LEN: u64 = 10_000;
    const LEVEL: u64 = 256;

    fn ground() -> Lengths {
        Lengths {
            tracks: BTreeMap::from([(1, LEN)]),
            frames: None,
            growing: false,
        }
    }

    fn plan(ops: &[serde_json::Value], cut_fade: u64) -> Plan {
        let mut l = EditList::new("t", 48_000, &ground());
        let ops: Vec<Op> = ops
            .iter()
            .map(|o| Op::parse(o, 48_000).expect("an op"))
            .collect();
        apply(&mut l, &ops, &ground()).expect("done");
        Plan::new(&l, &ground(), cut_fade)
    }

    /// The recorded pair `i` (samples `i × 256` on): from `-(i + 1)` to `i + 1`.
    fn read(a: u64, b: u64) -> io::Result<Range> {
        let first = a / LEVEL;
        let end = b.min(LEN).div_ceil(LEVEL).max(first);
        let (min, max) = (first..end).map(|i| (-(i as i8 + 1), i as i8 + 1)).unzip();
        Ok(Range {
            truncated: false,
            rate: 48_000,
            level: LEVEL as u32,
            from: first * LEVEL,
            frames: LEN,
            growing: false,
            min,
            max,
        })
    }

    fn peaks(p: &Plan, frames: u64) -> (Vec<i8>, Vec<i8>) {
        lane_peaks(
            p,
            Lane::Track(1),
            LEN,
            frames,
            LEVEL,
            0,
            1000,
            &mut |a, b| read(a, b),
        )
        .expect("read")
    }

    #[test]
    fn a_new_list_has_the_recorded_peaks() {
        let p = plan(&[], 240);
        let (min, max) = peaks(&p, p.frames(|_| LEN));
        let pairs = LEN.div_ceil(LEVEL) as usize;
        assert_eq!(max, (1..=pairs as i8).collect::<Vec<_>>());
        assert_eq!(min, (1..=pairs as i8).map(|x| -x).collect::<Vec<_>>());
        // (From the middle, a few.)
        let (_, max) = lane_peaks(
            &p,
            Lane::Track(1),
            LEN,
            LEN,
            LEVEL,
            5 * LEVEL,
            3,
            &mut |a, b| read(a, b),
        )
        .unwrap();
        assert_eq!(max, [6, 7, 8]);
    }

    #[test]
    fn a_cut_closes_up_and_a_muted_region_is_silent() {
        // (2000..3000 cut away, the rest closed up: a cut at 2000.)
        let p = plan(
            &[json!({"op": "delete", "from": 2000, "to": 3000, "lanes": "all", "ripple": true})],
            0,
        );
        let frames = p.frames(|_| LEN);
        assert_eq!(frames, LEN - 1000);
        let (min, max) = peaks(&p, frames);
        assert_eq!(max.len(), frames.div_ceil(LEVEL) as usize);
        assert_eq!(max[6], 7, "before the cut: as recorded");
        // (The pair with the cut: 1792..2000 of pair 7, 3000..3048 of pair 11.)
        assert_eq!((min[7], max[7]), (-12, 12));
        // (After it, from 3048: pairs 11 and 12.)
        assert_eq!(max[8], 13);
        let p = plan(
            &[
                json!({"op": "split", "at": 2560, "lanes": [1]}),
                json!({"op": "split", "at": 5120, "lanes": [1]}),
                json!({"op": "set", "region": "r3", "mute": true}),
            ],
            0,
        );
        let (min, max) = peaks(&p, LEN);
        assert_eq!(max[9], 10);
        assert!(max[10..20].iter().chain(&min[10..20]).all(|x| *x == 0));
        assert_eq!(max[20], 21);
    }

    #[test]
    fn gain_and_crossfades_are_applied() {
        let p = plan(
            &[
                json!({"op": "split", "at": 5120, "lanes": [1]}),
                json!({"op": "set", "region": "r2", "gain_db": -6.0}),
            ],
            0,
        );
        let (min, max) = peaks(&p, LEN);
        // (10 × 0.501, rounded outwards.)
        assert_eq!((min[9], max[9]), (-6, 6), "about half of 10");
        assert_eq!(max[25], 26, "the later region as recorded");
        // (Over each other from 4608 to 5632, equal power: in the middle the two fades
        // add up to more than either, and than the recording.)
        let p = plan(
            &[
                json!({"op": "split", "at": 5120, "lanes": [1]}),
                json!({"op": "crossfade", "left": "r2", "right": "r3", "len": 1024, "curve": "power"}),
            ],
            0,
        );
        let (_, max) = peaks(&p, LEN);
        assert!(max[19] > 20 && max[20] > 21, "summed: {:?}", &max[18..22]);
        assert_eq!(max[17], 18, "before it");
        assert_eq!(max[30], 31, "after it");
    }

    #[test]
    fn a_stretched_region_is_spread_over_its_length() {
        let p = plan(
            &[json!({"op": "stretch", "region": "r2", "length": 2 * LEN})],
            0,
        );
        let frames = p.frames(|_| LEN);
        assert_eq!(frames, 2 * LEN);
        let (_, max) = peaks(&p, frames);
        assert_eq!(max.len(), (2 * LEN).div_ceil(LEVEL) as usize);
        // (Timeline pair 10, 2560..2816: the recording's 1280..1408, its pair 5.)
        assert_eq!(max[10], 6);
        assert_eq!(max[11], 6);
        assert_eq!(max[12], 7);
    }
}
