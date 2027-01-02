//! Pictures of one rate in frames of another: 59.94 a second in a program of 60, 24 on a
//! screen of 60, 60 in 59.94. Which pictures are shown a frame longer, or not at all, is
//! one rule for the switcher and the display ([`Cadence`]): by the pictures' own times and
//! the two rates, spread evenly, never by when each happened to come. (Taken as they came,
//! a picture near a frame's moment fell to either side of it as the network had it: near
//! each crossing pictures were repeated and dropped in turn, several times in a second.)
//!
//! The pictures are counted by their stamps (one lost is still counted), and picture `k`
//! is given frame `base + ⌊k · program / source⌋`: 59.94 in 60 repeats one picture in a
//! thousand, 24 in 60 shows them two and three frames in turn. When the source's clock and
//! the program's drift apart the whole line is moved by one frame, once, where the step
//! nearest it is the uneven one already.
//!
//! Time is an argument everywhere (ns), so tests run on pretend time.

/// A place in the frames, in parts of a frame.
const ONE: i128 = 1 << 16;
/// The line is moved a frame once the pictures are this far from it: a little more than
/// half, so that having moved it they are not at once as far on the other side.
const SLIP: i128 = ONE * 9 / 16;
/// How long before its frame a picture is there: the most it may be off the line, and an
/// eighth of a frame to spare.
const SPARE: i128 = SLIP + ONE / 8;
/// Further off than this the source has jumped: placed afresh.
const JUMP: i128 = ONE * 3 / 2;
/// Pictures looked at before the first is placed.
const START: u32 = 8;
/// Pictures in a stretch of the lateness kept (5 s at 30 a second).
const STRETCH: u32 = 150;
/// Pictures in a row at other times than the rate said: it isn't the source's.
const ODD_MOST: u8 = 3;
/// A gap in the stamps this long is a new start.
const GAP_MOST_NS: i128 = 1_000_000_000;
/// Held longer than this many frames (of the slower of the two), the stamps aren't to be
/// followed.
const HELD_MOST: i128 = 6;

/// Where the program's (or a screen's) frames are: frame `frame` is due at `due`, one every
/// `period`. All ns, on the clock the pictures' arrivals are told in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grid {
    pub frame: i128,
    pub due: i128,
    pub period: i128,
}

/// How late pictures come after their stamps: the second latest of the last two stretches
/// (one alone, held up on its way, moves nothing).
#[derive(Debug, Default)]
struct Lateness {
    latest: [Option<i128>; 2],
    seen: u32,
    before: Option<i128>,
}

impl Lateness {
    fn add(&mut self, late: i128) {
        let [first, second] = self.latest;
        if first.is_none_or(|f| late > f) {
            self.latest = [Some(late), first];
        } else if second.is_none_or(|s| late > s) {
            self.latest[1] = Some(late);
        }
        self.seen += 1;
        if self.seen >= STRETCH {
            *self = Lateness {
                before: self.latest[1],
                ..Lateness::default()
            };
        }
    }

    fn value(&self) -> i128 {
        let [first, second] = self.latest;
        match (second, self.before) {
            (Some(s), Some(b)) => s.max(b),
            (Some(s), None) => s,
            (None, Some(b)) => b,
            (None, None) => first.unwrap_or(0),
        }
    }
}

/// One source's pictures placed in the frames of another rate (the module's description).
#[derive(Debug, Default)]
pub struct Cadence {
    /// The source's and the frames' rates as told, and frames to a picture, reduced.
    rates: ((u32, u32), (u32, u32)),
    ratio: (i128, i128),
    /// A picture's length, ns.
    spacing: i128,
    /// The last picture's stamp; pictures in a row not at the rate's times.
    last: Option<i128>,
    odd: u8,
    /// Pictures since the line's start, and the frame it starts at.
    k: i128,
    base: Option<i128>,
    lateness: Lateness,
    seen: u32,
    /// How far the pictures are from the line, smoothed.
    drift: i128,
    /// The frame the last one was given.
    given: Option<i128>,
    repeated: u64,
    dropped: u64,
}

fn gcd(a: i128, b: i128) -> i128 {
    if b == 0 { a.max(1) } else { gcd(b, a % b) }
}

/// Frames to a picture of `source` at `frames` a second, reduced: (3, 1) is each picture
/// three frames long. `None`: a rate that isn't said.
fn ratio(source: (u32, u32), frames: (u32, u32)) -> Option<(i128, i128)> {
    if [source.0, source.1, frames.0, frames.1].contains(&0) {
        return None;
    }
    let p = i128::from(frames.0) * i128::from(source.1);
    let q = i128::from(frames.1) * i128::from(source.0);
    let g = gcd(p, q);
    Some((p / g, q / g))
}

/// Whether neither of the two rates is a whole multiple of the other: their pictures and
/// frames never settle side by side.
pub fn uneven(source: (u32, u32), frames: (u32, u32)) -> bool {
    ratio(source, frames).is_some_and(|(p, q)| p != 1 && q != 1)
}

impl Cadence {
    /// The source's rate and the frames' (numerator, denominator). A change of either
    /// starts afresh. Returns whether the two differ, that is, whether there is anything to
    /// do: at one rate pictures are taken as they come.
    pub fn rates(&mut self, source: (u32, u32), frames: (u32, u32)) -> bool {
        if self.rates != (source, frames) {
            self.rates = (source, frames);
            self.restart();
            (self.ratio, self.spacing) = match ratio(source, frames) {
                Some(r) => (
                    r,
                    1_000_000_000 * i128::from(source.1) / i128::from(source.0),
                ),
                None => ((1, 1), 0),
            };
        }
        self.works()
    }

    fn works(&self) -> bool {
        self.ratio != (1, 1) && self.ratio.1 > 0 && self.spacing > 0
    }

    /// The pictures so far forgotten (a new connection); the counts stay.
    pub fn restart(&mut self) {
        (self.last, self.odd, self.k, self.base) = (None, 0, 0, None);
        (self.lateness, self.seen) = (Lateness::default(), 0);
        (self.drift, self.given) = (0, None);
    }

    /// Whether pictures are placed now.
    pub fn placing(&self) -> bool {
        self.base.is_some()
    }

    /// Frames so far that showed a picture again, and pictures no frame showed.
    pub fn counts(&self) -> (u64, u64) {
        (self.repeated, self.dropped)
    }

    /// The next picture, stamped `stamp` (its source's clock), there at `came` (the grid's
    /// clock): when the frame it is shown from is due. Of two given the same frame the
    /// later is the one shown. `None`: take it as it comes (the first few, or a source
    /// that isn't at the rate it says).
    pub fn place(&mut self, stamp: i128, came: i128, grid: &Grid) -> Option<i128> {
        if !self.works() || grid.period <= 0 {
            return None;
        }
        // How many pictures on from the last, by the stamps.
        let mut on = 0;
        if let Some(was) = self.last.replace(stamp) {
            let gap = stamp - was;
            if gap <= 0 || gap > GAP_MOST_NS {
                return self.afresh(stamp);
            }
            on = (2 * gap + self.spacing) / (2 * self.spacing);
            if on == 0 || (gap - on * self.spacing).abs() * 4 > self.spacing {
                self.odd += 1;
                if self.odd >= ODD_MOST {
                    return self.afresh(stamp);
                }
            } else {
                self.odd = 0;
            }
        }
        let (p, q) = self.ratio;
        let up_to = self.k * p / q;
        self.k += on;
        let mut place = self.k * p / q;
        let step = place - up_to;
        self.lateness.add(came - stamp);
        self.seen = self.seen.saturating_add(1);
        if self.seen < START {
            return None;
        }
        // Where the picture may be shown from at the earliest, on the frames.
        let there = stamp + self.lateness.value() - grid.due;
        let want = (grid.frame + 1) * ONE + (there * ONE).div_euclid(grid.period) + SPARE;
        let off = |base: i128, k: i128| want - (base * ONE + k * p * ONE / q);
        let base = match self.base {
            Some(b) if off(b, self.k).abs() <= JUMP => {
                self.drift += (off(b, self.k) - self.drift) / 32;
                // Moved where the picture's step is the short one (made long) or the long
                // one (made short): the steps stay the two the rates give.
                let (short, long) = (p / q, (p + q - 1) / q);
                if self.drift > SLIP && (on != 1 || step == short) {
                    self.drift -= ONE;
                    b + 1
                } else if self.drift < -SLIP && (on != 1 || step == long) {
                    self.drift += ONE;
                    b - 1
                } else {
                    b
                }
            }
            _ => {
                (self.k, self.drift, place) = (0, 0, 0);
                (want + ONE / 2).div_euclid(ONE)
            }
        };
        self.base = Some(base);
        let mut frame = base + place;
        if let Some(was) = self.given {
            frame = frame.max(was);
            match frame - was {
                0 => self.dropped += 1,
                n => self.repeated += (n - 1) as u64,
            }
        }
        self.given = Some(frame);
        let due = grid.due + (frame - grid.frame) * grid.period;
        // (Stamps that run away from the arrivals: not held for seconds.)
        if due - came > HELD_MOST * grid.period.max(self.spacing) {
            return self.afresh(stamp);
        }
        Some(due)
    }

    /// A new start with the picture stamped `stamp`, taken as it comes.
    fn afresh(&mut self, stamp: i128) -> Option<i128> {
        self.restart();
        self.last = Some(stamp);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i128 = 1_000_000;

    /// `seconds` of a source at `source` into frames at `frames`, in pretend time: each
    /// picture comes 30 ms after its time and up to `jitter` ns more, its clock `ppm` fast
    /// or slow, one in `lose` lost. The frames between one picture shown and the next, and
    /// the counts; none may be given a frame that was over when it came.
    fn steps(
        source: (u32, u32),
        frames: (u32, u32),
        (seconds, jitter, ppm, lose): (i128, i128, i128, i128),
    ) -> (Vec<i128>, (u64, u64)) {
        let mut c = Cadence::default();
        assert!(c.rates(source, frames));
        let period = 1_000_000_000 * i128::from(frames.1) / i128::from(frames.0);
        let count = seconds * i128::from(source.0) / i128::from(source.1);
        let (mut given, mut rand) = (Vec::new(), 12345u64);
        for i in 0..count {
            rand = rand
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let r = i128::from(rand >> 33);
            if lose > 0 && r % lose == 0 {
                continue;
            }
            let stamp = i * 1_000_000_000 * i128::from(source.1) / i128::from(source.0);
            let late = if jitter > 0 { r % jitter } else { 0 };
            let came = stamp + stamp * ppm / 1_000_000 + 5_000 * MS + 30 * MS + late;
            let frame = came / period;
            let grid = Grid {
                frame,
                due: frame * period,
                period,
            };
            if let Some(due) = c.place(stamp, came, &grid) {
                assert!(due >= came, "picture {i} came too late for its frame");
                given.push(due / period);
            }
        }
        let steps = given.windows(2).map(|w| w[1] - w[0]).collect();
        (steps, c.counts())
    }

    /// The pictures between one uneven step and the next.
    fn apart(steps: &[i128], even: i128) -> Vec<usize> {
        let at: Vec<usize> = (0..steps.len()).filter(|&i| steps[i] != even).collect();
        at.windows(2).map(|w| w[1] - w[0]).collect()
    }

    #[test]
    fn a_picture_in_a_thousand_is_repeated_or_dropped() {
        for jitter in [0, 3 * MS] {
            for (source, frames) in [
                ((60000, 1001), (60, 1)),
                ((30000, 1001), (30, 1)),
                ((24000, 1001), (24, 1)),
            ] {
                let (up, (repeated, dropped)) = steps(source, frames, (120, jitter, 0, 0));
                assert!(up.iter().all(|s| [1, 2].contains(s)));
                assert!(
                    repeated >= 2 && dropped == 0,
                    "{source:?}: {repeated}, {dropped}"
                );
                assert!(apart(&up, 1).iter().all(|&n| n == 1000), "{source:?}");
                // And the other way round.
                let (down, (repeated, dropped)) = steps(frames, source, (120, jitter, 0, 0));
                assert!(down.iter().all(|s| [0, 1].contains(s)));
                assert!(
                    repeated == 0 && dropped >= 2,
                    "{source:?}: {repeated}, {dropped}"
                );
                assert!(apart(&down, 1).iter().all(|&n| n == 1001), "{source:?}");
            }
        }
    }

    #[test]
    fn film_is_two_and_three_frames_in_turn() {
        let (s, _) = steps((24, 1), (60, 1), (30, 3 * MS, 0, 0));
        assert!(s.windows(2).all(|w| w[0] + w[1] == 5), "{s:?}");
        // 25 in 30: every fifth twice; 60 in 30: every second one left out.
        let (s, _) = steps((25, 1), (30, 1), (30, 3 * MS, 0, 0));
        assert!(apart(&s, 1).iter().all(|&n| n == 5), "{s:?}");
        let (s, (repeated, _)) = steps((60, 1), (30, 1), (30, 3 * MS, 0, 0));
        assert!(
            repeated == 0 && s.windows(2).all(|w| w[0] + w[1] == 1),
            "{s:?}"
        );
    }

    /// Two clocks that drift apart: a frame more or less now and then, each alone.
    #[test]
    fn a_drifting_clock_moves_the_line_a_frame_at_a_time() {
        for ppm in [-200, 200] {
            let (s, _) = steps((60000, 1001), (60, 1), (600, 3 * MS, ppm, 0));
            assert!(s.iter().all(|s| [1, 2].contains(s)));
            assert!(apart(&s, 1).iter().all(|&n| n > 30), "{ppm}");
        }
    }

    /// A lost picture leaves the ones after it where they were to be.
    #[test]
    fn a_lost_picture_is_one_frame_shown_longer() {
        let (s, (repeated, dropped)) = steps((60000, 1001), (60, 1), (120, 3 * MS, 0, 100));
        assert!(dropped == 0 && repeated > 20, "{repeated}, {dropped}");
        assert!(s.iter().all(|s| (1..=4).contains(s)));
    }

    #[test]
    fn a_source_not_at_its_rate_is_taken_as_it_comes() {
        let mut c = Cadence::default();
        assert!(!c.rates((30, 1), (30, 1)), "one rate: nothing to do");
        assert!(!c.rates((0, 1), (30, 1)), "a rate not said");
        assert!(c.rates((24, 1), (60, 1)));
        let grid = Grid {
            frame: 0,
            due: 0,
            period: 16 * MS,
        };
        let mut stamp = 0;
        for i in 0..200 {
            // (Spacings that are no whole number of pictures.)
            stamp += 41 * MS + [15, 21, 18][i % 3] * MS;
            assert_eq!(c.place(stamp, stamp, &grid), None);
        }
        assert!(!c.placing());
    }

    #[test]
    fn rates_that_never_settle_are_told_from_multiples() {
        assert!(uneven((60000, 1001), (60, 1)) && uneven((24, 1), (60, 1)));
        assert!(!uneven((30, 1), (60, 1)) && !uneven((60, 1), (30, 1)));
        assert!(!uneven((60, 1), (60, 1)) && !uneven((0, 1), (60, 1)));
    }
}
