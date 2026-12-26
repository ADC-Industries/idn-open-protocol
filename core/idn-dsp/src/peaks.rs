//! Waveform pairs: the lowest and the highest sample of every `per` samples, each as a
//! signed byte (full scale ±127), so a long sound is drawn without reading it. The desk's
//! recordings keep them in a file beside each track (a pair for every 256 samples); IDN
//! Voice keeps them with each recorded talk. Both build them here ([`Pairs`]) and read
//! them at a coarser level here ([`reduce`]). A recording's file begins with a [`Head`].

/// A sample as its low byte: rounded down, so the pair always holds the sound (a quiet
/// track still shows as a line, not as nothing).
pub fn low(x: f32) -> i8 {
    (x.clamp(-1.0, 1.0) * 127.0).floor() as i8
}

/// A sample as its high byte: rounded up.
pub fn high(x: f32) -> i8 {
    (x.clamp(-1.0, 1.0) * 127.0).ceil() as i8
}

/// The start of a recording's peaks file: `IDNPEAK1`, then the numbers below in this order,
/// all little-endian; after it the pairs (low, high) to the file's end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Head {
    /// The track's samples a second.
    pub rate: u32,
    /// Samples a pair covers.
    pub per: u32,
    /// The track's samples; 0 while it is being written.
    pub frames: u64,
}

impl Head {
    /// Its length in bytes.
    pub const LEN: usize = 24;
    const MAGIC: &'static [u8; 8] = b"IDNPEAK1";

    pub fn bytes(&self) -> [u8; Head::LEN] {
        let mut h = [0u8; Head::LEN];
        h[..8].copy_from_slice(Head::MAGIC);
        h[8..12].copy_from_slice(&self.rate.to_le_bytes());
        h[12..16].copy_from_slice(&self.per.to_le_bytes());
        h[16..].copy_from_slice(&self.frames.to_le_bytes());
        h
    }

    /// The head `b` starts with; `None` for another file, a cut one, or one that says a
    /// rate or a pair of no samples.
    pub fn parse(b: &[u8]) -> Option<Head> {
        let h: &[u8; Head::LEN] = b.first_chunk()?;
        let word = |at: usize| u32::from_le_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]);
        let head = Head {
            rate: word(8),
            per: word(12),
            frames: u64::from(word(16)) | (u64::from(word(20)) << 32),
        };
        (h[..8] == Head::MAGIC[..] && head.rate > 0 && head.per > 0).then_some(head)
    }
}

/// Pairs built as samples come: one (low, high) for every `per` samples.
#[derive(Debug, Clone)]
pub struct Pairs {
    per: u32,
    /// The pair being filled, and how many samples it has.
    lo: f32,
    hi: f32,
    n: u32,
}

impl Pairs {
    /// A pair for every `per` samples (1 at least).
    pub fn new(per: u32) -> Pairs {
        Pairs {
            per: per.max(1),
            lo: 0.0,
            hi: 0.0,
            n: 0,
        }
    }

    /// Samples a pair covers.
    pub fn per(&self) -> u32 {
        self.per
    }

    /// The next samples: each pair they complete appended to `out` as two bytes (low,
    /// high, as `i8`). How many pairs were appended.
    pub fn push(&mut self, samples: &[f32], out: &mut Vec<u8>) -> usize {
        let mut made = 0;
        for &x in samples {
            if self.n == 0 {
                (self.lo, self.hi) = (x, x);
            } else {
                self.lo = self.lo.min(x);
                self.hi = self.hi.max(x);
            }
            self.n += 1;
            if self.n == self.per {
                out.push(low(self.lo) as u8);
                out.push(high(self.hi) as u8);
                self.n = 0;
                made += 1;
            }
        }
        made
    }

    /// The pair of the samples taken since the last whole one (a sound's end), if any:
    /// a short last pair. The next sample starts a new pair.
    pub fn finish(&mut self) -> Option<(i8, i8)> {
        if self.n == 0 {
            return None;
        }
        self.n = 0;
        Some((low(self.lo), high(self.hi)))
    }
}

/// Pairs (bytes low, high, low, high, … as `i8`) taken `group` at a time (1 at least): the
/// lowest low and the highest high of each group appended to `min` and `max`; a short last
/// group gives one too.
pub fn reduce(pairs: &[u8], group: usize, min: &mut Vec<i8>, max: &mut Vec<i8>) {
    for g in pairs.chunks(2 * group.max(1)) {
        let (mut lo, mut hi) = (i8::MAX, i8::MIN);
        for p in g.as_chunks::<2>().0 {
            lo = lo.min(p[0] as i8);
            hi = hi.max(p[1] as i8);
        }
        min.push(lo);
        max.push(hi);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A peaks file's head as it lies in the file, and back; what isn't one is refused.
    #[test]
    fn a_files_head() {
        let h = Head {
            rate: 48_000,
            per: 256,
            frames: 0x0102_0304_0506,
        };
        let b = h.bytes();
        assert_eq!(&b[..8], b"IDNPEAK1");
        assert_eq!(b[8..16], [0x80, 0xBB, 0, 0, 0, 1, 0, 0]);
        assert_eq!(b[16..], [6, 5, 4, 3, 2, 1, 0, 0]);
        let mut file = b.to_vec();
        file.extend_from_slice(&[1, 2]);
        assert_eq!(Head::parse(&file), Some(h));
        assert_eq!(Head::parse(&b[..23]), None);
        assert_eq!(Head::parse(&Head { rate: 0, ..h }.bytes()), None);
        assert_eq!(Head::parse(&Head { per: 0, ..h }.bytes()), None);
        file[0] = b'X';
        assert_eq!(Head::parse(&file), None);
    }

    #[test]
    fn bytes_hold_the_sound() {
        assert_eq!((low(0.0), high(0.0)), (0, 0));
        assert_eq!((low(1.0), high(1.0)), (127, 127));
        assert_eq!((low(-1.0), high(-1.0)), (-127, -127));
        // Rounded outwards: a quiet sample is still seen.
        assert_eq!((low(-0.001), high(0.001)), (-1, 1));
        // Past full scale: held there.
        assert_eq!((low(-3.0), high(3.0)), (-127, 127));
    }

    /// A pair for every `per` samples however the samples come; the rest as a short last
    /// pair.
    #[test]
    fn pairs_come_whatever_the_pieces() {
        let s: Vec<f32> = (0..1000).map(|k| (k as f32 / 999.0) * 2.0 - 1.0).collect();
        let mut whole = Vec::new();
        let mut p = Pairs::new(100);
        assert_eq!(p.per(), 100);
        assert_eq!(p.push(&s, &mut whole), 10);
        assert_eq!(p.finish(), None);
        let mut pieces = Vec::new();
        let mut q = Pairs::new(100);
        let mut at = 0;
        for step in [1usize, 99, 100, 101, 7].iter().cycle() {
            if at >= s.len() {
                break;
            }
            let k = (*step).min(s.len() - at);
            q.push(&s[at..at + k], &mut pieces);
            at += k;
        }
        assert_eq!(pieces, whole);
        // A ramp: each pair's low is its first sample, its high its last.
        assert_eq!(whole[0] as i8, -127);
        assert_eq!(whole.last().copied().map(|b| b as i8), Some(127));
        // 50 more samples: no whole pair, a short last one.
        assert_eq!(q.push(&[0.5; 50], &mut pieces), 0);
        assert_eq!(q.finish(), Some((63, 64)));
        assert_eq!(q.finish(), None);
    }

    /// Groups of pairs: the lowest low and the highest high of each; a short last group.
    #[test]
    fn pairs_reduce_to_coarser_ones() {
        let pairs: Vec<u8> = [(-3i8, 4i8), (-10, 1), (0, 9), (-1, 2), (-5, 5)]
            .iter()
            .flat_map(|(l, h)| [*l as u8, *h as u8])
            .collect();
        let (mut min, mut max) = (Vec::new(), Vec::new());
        reduce(&pairs, 2, &mut min, &mut max);
        assert_eq!(min, [-10, -1, -5]);
        assert_eq!(max, [4, 9, 5]);
        let (mut min, mut max) = (Vec::new(), Vec::new());
        reduce(&pairs, 1, &mut min, &mut max);
        assert_eq!(min.len(), 5);
        assert_eq!(max[2], 9);
    }
}
