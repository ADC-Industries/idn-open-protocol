//! Pictures above the rate a program needs, left out: a 4K60 camera or file on a 30 fps
//! program was decoded and handed over 60 times a second, every second picture for
//! nothing. Used by inputs ([`InputConfig::picture_rate`]) and by
//! video decoders (`idn-ffmpeg`'s `Ffmpeg::with_picture_rate`).
//!
//! Which pictures are kept follows from their own times alone, not from where a receiver
//! started counting: two receivers of one source at one rate (two switchers of a site, a
//! 60 a second camera, 30 a second programs) keep the same pictures. Counted from each
//! receiver's first picture, one could keep the odd pictures and the other the even ones,
//! whichever joined when (a lab check).
//!
//! [`InputConfig::picture_rate`]: crate::input::InputConfig::picture_rate

use std::collections::VecDeque;

/// Of a stream at twice the pictures a second wanted or more, the pictures kept: the
/// first of each stretch of the wanted rate's period, by the pictures' own times (not
/// their arrival: a decoder behind takes them in as fast as it decodes).
#[derive(Debug, Clone)]
pub struct Thin {
    /// The rate wanted, pictures a second (numerator, denominator).
    fps: (u64, u64),
    /// Seconds between the pictures wanted.
    every: f64,
    /// The last pictures' times (100 ns), in the order they came (with B-frames, access
    /// units' times go back and forth).
    times: VecDeque<i64>,
    /// Seconds between pictures: their times' spread over their number.
    gap: f64,
    /// The time of the picture asked about last ([`keep`](Self::keep)).
    was: Option<i64>,
}

impl Thin {
    const WINDOW: usize = 32;

    /// At most `fps` pictures a second; `None` for a rate of zero.
    pub fn new(fps: (u32, u32)) -> Option<Thin> {
        let rate = fps.0 as f64 / fps.1.max(1) as f64;
        (rate > 0.0).then(|| Thin {
            fps: (u64::from(fps.0), u64::from(fps.1.max(1))),
            every: 1.0 / rate,
            times: VecDeque::new(),
            gap: 0.0,
            was: None,
        })
    }

    /// A picture (or access unit) of time `t` (100 ns) came.
    pub fn arrived(&mut self, t: i64) {
        // A jump (a loop, a seek, a new stream) starts again.
        if self
            .times
            .back()
            .is_some_and(|&b| t.abs_diff(b) > 10_000_000)
        {
            self.times.clear();
        }
        self.times.push_back(t);
        if self.times.len() > Self::WINDOW {
            self.times.pop_front();
        }
        self.gap = if self.times.len() == Self::WINDOW {
            let (lo, hi) = self
                .times
                .iter()
                .fold((i64::MAX, i64::MIN), |(l, h), &t| (l.min(t), h.max(t)));
            hi.abs_diff(lo) as f64 / 1e7 / (Self::WINDOW - 1) as f64
        } else {
            0.0
        };
    }

    /// Whether the picture of time `t` (100 ns) is kept. Of a stream at twice the rate
    /// wanted or more (60 a second for 30, 120 for 30; of 50 for 30 all are kept, thinned
    /// they'd be 25): the first picture in each stretch of the wanted period, the
    /// stretches whole periods of time from zero, moved half a picture's spacing earlier
    /// (so the picture nearest each whole period is the one, and times a little early or
    /// late of it fall the same way). The first picture, and one after a step back of its
    /// time, are kept.
    pub fn keep(&mut self, t: i64) -> bool {
        let was = self.was.replace(t);
        let k = if self.gap > 0.0 {
            ((self.every / self.gap) + 0.15).floor().clamp(1.0, 8.0) as u64
        } else {
            1
        };
        if k < 2 {
            return true;
        }
        let Some(was) = was.filter(|&w| w < t) else {
            return true;
        };
        let (num, den) = (i128::from(self.fps.0), i128::from(self.fps.1));
        let half = (self.gap * 1e7 / 2.0).round() as i128;
        let stretch = |x: i64| ((i128::from(x) + half) * num).div_euclid(den * 10_000_000);
        stretch(t) != stretch(was)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept_from(fps_in: f64, fps_out: (u32, u32), from: usize, n: usize) -> Vec<usize> {
        let mut t = Thin::new(fps_out).unwrap();
        (from..from + n)
            .filter(|&i| {
                let at = (i as f64 * 1e7 / fps_in) as i64;
                t.arrived(at);
                t.keep(at)
            })
            .collect()
    }

    fn kept(fps_in: f64, fps_out: (u32, u32), n: usize) -> usize {
        kept_from(fps_in, fps_out, 0, n).len()
    }

    #[test]
    fn only_whole_multiples_are_thinned() {
        // Until a window's worth (31) all are kept; then every second, fourth, all.
        assert_eq!(kept(60.0, (30, 1), 632), 31 + 300);
        assert_eq!(kept(120.0, (30, 1), 632), 31 + 150);
        assert_eq!(kept(50.0, (30, 1), 632), 632);
        assert_eq!(kept(59.94, (30000, 1001), 632), 31 + 300);
        assert_eq!(kept(30.0, (30, 1), 632), 632);
        assert!(Thin::new((0, 1)).is_none());
    }

    /// Two receivers of one 60 a second source, at 30, one joining a picture after the
    /// other (and one more later still): once each has its window, they keep the same
    /// pictures, those nearest the whole thirtieths of a second. Counted from each one's
    /// first picture, the second kept the other half.
    #[test]
    fn receivers_joining_at_different_pictures_keep_the_same_ones() {
        // (Pictures 200 to 479: each has its window by then, and all saw them.)
        let late = |v: Vec<usize>| -> Vec<usize> {
            v.into_iter()
                .filter(|i| (200..480).contains(i))
                .collect()
        };
        let a = late(kept_from(60.0, (30, 1), 100, 400));
        let b = late(kept_from(60.0, (30, 1), 101, 400));
        let c = late(kept_from(60.0, (30, 1), 137, 400));
        assert!(!a.is_empty());
        assert_eq!(a, b);
        assert_eq!(a, c);
        // The even pictures: those at whole thirtieths of a second.
        assert!(a.iter().all(|i| i % 2 == 0));
        // A picture lost on the way (not seen by one of them): the next in its stretch
        // stands in, and the two agree again after it.
        let mut t = Thin::new((30, 1)).unwrap();
        let at = |i: usize| (i as f64 * 1e7 / 60.0) as i64;
        let mut got = Vec::new();
        for i in (100..500).filter(|&i| i != 300) {
            t.arrived(at(i));
            if t.keep(at(i)) && (200..480).contains(&i) {
                got.push(i);
            }
        }
        let want: Vec<usize> = a.iter().map(|&i| if i == 300 { 301 } else { i }).collect();
        assert_eq!(got, want);
    }
}
