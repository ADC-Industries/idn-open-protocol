//! The timed ring: one channel of sound, each sample at the index of its number.
//!
//! One side writes ([`Writer`]); any number of others read ([`Reader`]). Nobody waits and
//! nothing is locked: a slot is one atomic word. A read takes nothing away, so several
//! readers (an output, a meter, a recorder) see the same sound, each at its own place.
//!
//! The ring knows which samples have arrived. A slot holds its sample together with the
//! lap of the ring it was written in, so a reader that asks for a number that was never
//! written, or that was overwritten a lap later, is told so. Missing sound is a known
//! range, never old sound played again.
//!
//! Nothing is changed in place. Levels and fades are applied by whoever reads.

use crate::time::SampleNo;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// Set in a slot that has been written.
const WRITTEN: u64 = 1 << 63;
/// The bits of a slot that hold its lap.
const LAP_BITS: u64 = 0x7FFF_FFFF;

struct Shared {
    slots: Box<[AtomicU64]>,
    /// The ring's length is `1 << shift`.
    shift: u32,
    /// One past the highest number written so far; `i64::MIN` before the first write.
    newest: AtomicI64,
    /// The lowest number written so far; `i64::MAX` before the first write.
    first: AtomicI64,
    /// How often sound was written.
    writes: AtomicU64,
    /// Where the last run of numbers without a jump began that tell the time
    /// ([`Writer::write_numbered`]); `i64::MAX`: not known.
    run: AtomicI64,
    /// How often it was begun again ([`Writer::begin_again`]).
    begun: AtomicU64,
}

impl Shared {
    fn mask(&self) -> u64 {
        (1u64 << self.shift) - 1
    }

    fn index(&self, n: SampleNo) -> usize {
        (n as u64 & self.mask()) as usize
    }

    /// What a written slot of number `n` holds above its sample.
    fn tag(&self, n: SampleNo) -> u64 {
        WRITTEN | (((n >> self.shift) as u64 & LAP_BITS) << 32)
    }
}

/// Makes a ring of at least `samples` slots (rounded up to a power of two, 64 at least)
/// and gives its two ends.
pub fn ring(samples: usize) -> (Writer, Reader) {
    let len = samples.max(64).next_power_of_two();
    let shared = Arc::new(Shared {
        slots: (0..len).map(|_| AtomicU64::new(0)).collect(),
        shift: len.trailing_zeros(),
        newest: AtomicI64::new(i64::MIN),
        first: AtomicI64::new(i64::MAX),
        writes: AtomicU64::new(0),
        run: AtomicI64::new(i64::MAX),
        begun: AtomicU64::new(0),
    });
    (
        Writer {
            shared: shared.clone(),
            sent: i64::MIN,
        },
        Reader { shared },
    )
}

/// The writing end of a ring. There is one.
pub struct Writer {
    shared: Arc<Shared>,
    /// One past the highest number that is known to have been sent.
    sent: SampleNo,
}

impl Writer {
    /// Puts `samples` at the numbers from `first` on. Any order is fine: a late block
    /// fills its own place. More than a ring's length keeps the last of it.
    pub fn write(&mut self, first: SampleNo, samples: &[f32]) {
        self.shared.run.store(i64::MAX, Ordering::Relaxed);
        self.sent = self.sent.max(first + samples.len() as i64);
        self.put(first, samples);
    }

    /// [`Writer::write`] for sound whose numbers are the source's own and tell the time it
    /// was taken at, whether it sends or not. So where they go on without a jump after
    /// nothing came for a while, the source had sent all along ([`Came::run`]).
    pub fn write_numbered(&mut self, first: SampleNo, samples: &[f32]) {
        let run = &self.shared.run;
        if first > self.sent || run.load(Ordering::Relaxed) == i64::MAX {
            run.store(first, Ordering::Relaxed);
        }
        self.sent = self.sent.max(first + samples.len() as i64);
        self.put(first, samples);
    }

    /// Notes that the source had sent the `len` samples from `first` on, numbered as for
    /// [`Writer::write_numbered`], though they came too late to be written: its numbers have
    /// not jumped there.
    pub fn came_too_late(&mut self, first: SampleNo, len: usize) {
        if first <= self.sent {
            self.sent = self.sent.max(first + len as i64);
        }
    }

    fn put(&mut self, first: SampleNo, samples: &[f32]) {
        let s = &*self.shared;
        let len = s.slots.len();
        let skip = samples.len().saturating_sub(len);
        for (i, sample) in samples.iter().enumerate().skip(skip) {
            let n = first + i as i64;
            let word = s.tag(n) | u64::from(sample.to_bits());
            s.slots[s.index(n)].store(word, Ordering::Relaxed);
        }
        if !samples.is_empty() {
            s.first.fetch_min(first, Ordering::Relaxed);
            s.writes.fetch_add(1, Ordering::Relaxed);
        }
        let end = first + samples.len() as i64;
        // Published last: a reader that sees the new end finds the samples there.
        s.newest.fetch_max(end, Ordering::Release);
    }

    /// Lets go of all sound from number `from` on: as if it had never arrived, until it is
    /// written. For when what is written from here on does not go on from what was there:
    /// whoever reads across the place finds a hole to cover, not a step.
    pub fn forget_from(&mut self, from: SampleNo) {
        self.sent = i64::MIN;
        let s = &*self.shared;
        s.run.store(i64::MAX, Ordering::Relaxed);
        let newest = s.newest.load(Ordering::Relaxed);
        if newest == i64::MIN {
            return;
        }
        for n in from.max(newest - s.slots.len() as i64)..newest {
            s.slots[s.index(n)].store(0, Ordering::Relaxed);
        }
    }

    /// Lets go of all sound, and of where it began and ended: as a ring newly made. For
    /// when the numbers from here on are of another time than those before.
    pub fn begin_again(&mut self) {
        self.sent = i64::MIN;
        let s = &*self.shared;
        s.run.store(i64::MAX, Ordering::Relaxed);
        s.begun.fetch_add(1, Ordering::Relaxed);
        s.newest.store(i64::MIN, Ordering::Release);
        s.first.store(i64::MAX, Ordering::Relaxed);
        for slot in &s.slots {
            slot.store(0, Ordering::Relaxed);
        }
    }

    /// Another reading end.
    pub fn reader(&self) -> Reader {
        Reader {
            shared: self.shared.clone(),
        }
    }

    /// The ring's length in samples.
    pub fn len(&self) -> usize {
        self.shared.slots.len()
    }

    /// Never: a ring has 64 slots at least.
    pub fn is_empty(&self) -> bool {
        false
    }
}

/// What a ring has been given so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Came {
    /// One past the highest number ([`Reader::newest`]).
    pub newest: Option<SampleNo>,
    /// How often something was written, wherever it belongs.
    pub writes: u64,
    /// The first number of the sound that came last and that the source sent without a break,
    /// by its own numbers ([`Writer::write_numbered`]). `None`: they don't tell.
    pub run: Option<SampleNo>,
    /// How often the ring was begun again ([`Writer::begin_again`]): what was read before says
    /// nothing of what is in it now.
    pub begun: u64,
}

/// What a read found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// How many of the samples asked for were not there. They read as silence.
    pub missing: usize,
    /// How many separate stretches the missing samples make.
    pub gaps: usize,
}

impl Found {
    /// Whether every sample asked for was there.
    pub fn whole(&self) -> bool {
        self.missing == 0
    }
}

/// A reading end of a ring. Cheap to copy; each reads at its own place.
#[derive(Clone)]
pub struct Reader {
    shared: Arc<Shared>,
}

impl Reader {
    /// Copies the samples of the numbers from `first` on into `out`. A sample that is
    /// not there (never written, or overwritten since) reads as 0.0 and is counted.
    pub fn read(&self, first: SampleNo, out: &mut [f32]) -> Found {
        let s = &*self.shared;
        let mut found = Found::default();
        let mut in_gap = false;
        for (i, o) in out.iter_mut().enumerate() {
            let n = first + i as i64;
            let word = s.slots[s.index(n)].load(Ordering::Relaxed);
            if word & !0xFFFF_FFFF == s.tag(n) {
                *o = f32::from_bits(word as u32);
                in_gap = false;
            } else {
                *o = 0.0;
                found.missing += 1;
                if !in_gap {
                    found.gaps += 1;
                    in_gap = true;
                }
            }
        }
        found
    }

    /// [`Reader::read`], and in the same pass the missing stretches as places in `out`,
    /// in order. So a sample that arrives meanwhile is either read or missing, never
    /// both.
    pub fn read_gaps(
        &self,
        first: SampleNo,
        out: &mut [f32],
        gaps: &mut Vec<Range<usize>>,
    ) -> Found {
        let s = &*self.shared;
        gaps.clear();
        let mut found = Found::default();
        let mut start = None;
        for (i, o) in out.iter_mut().enumerate() {
            let n = first + i as i64;
            let word = s.slots[s.index(n)].load(Ordering::Relaxed);
            if word & !0xFFFF_FFFF == s.tag(n) {
                *o = f32::from_bits(word as u32);
                if let Some(from) = start.take() {
                    gaps.push(from..i);
                }
            } else {
                *o = 0.0;
                found.missing += 1;
                if start.is_none() {
                    start = Some(i);
                    found.gaps += 1;
                }
            }
        }
        if let Some(from) = start {
            gaps.push(from..out.len());
        }
        found
    }

    /// The stretches of numbers in `first .. first + len` that are not there.
    pub fn missing(&self, first: SampleNo, len: usize, into: &mut Vec<Range<SampleNo>>) {
        let s = &*self.shared;
        into.clear();
        let mut start = None;
        for n in first..first + len as i64 {
            let word = s.slots[s.index(n)].load(Ordering::Relaxed);
            let there = word & !0xFFFF_FFFF == s.tag(n);
            match (there, start) {
                (false, None) => start = Some(n),
                (true, Some(from)) => {
                    into.push(from..n);
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(from) = start {
            into.push(from..first + len as i64);
        }
    }

    /// One past the highest number written so far. `None` before the first write.
    pub fn newest(&self) -> Option<SampleNo> {
        let n = self.shared.newest.load(Ordering::Acquire);
        (n != i64::MIN).then_some(n)
    }

    /// What has been written so far: as long as it is the same, nothing more came.
    pub fn came(&self) -> Came {
        let newest = self.newest();
        let run = self.shared.run.load(Ordering::Relaxed);
        Came {
            newest,
            writes: self.shared.writes.load(Ordering::Relaxed),
            run: (run != i64::MAX).then_some(run),
            begun: self.shared.begun.load(Ordering::Relaxed),
        }
    }

    /// The lowest number ever written: where the sound begins. `None` before the first
    /// write.
    pub fn first(&self) -> Option<SampleNo> {
        let n = self.shared.first.load(Ordering::Relaxed);
        (n != i64::MAX).then_some(n)
    }

    /// The oldest number that can still be there: a ring's length before the newest.
    pub fn oldest(&self) -> Option<SampleNo> {
        self.newest().map(|n| n - self.shared.slots.len() as i64)
    }

    /// Whether `other` reads the same ring.
    pub fn same_ring(&self, other: &Reader) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// The ring's length in samples.
    pub fn len(&self) -> usize {
        self.shared.slots.len()
    }

    /// Never: a ring has 64 slots at least.
    pub fn is_empty(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp(first: i64, n: usize) -> Vec<f32> {
        (0..n).map(|i| (first + i as i64) as f32).collect()
    }

    #[test]
    fn what_is_written_is_read_at_its_number() {
        let (mut w, r) = ring(256);
        assert_eq!((w.len(), r.len()), (256, 256));
        assert_eq!((r.newest(), r.first()), (None, None));
        w.write(5, &[]);
        assert_eq!(r.first(), None, "nothing is no sound");
        // Numbers as a site clock gives them: large.
        let base = 1_800_000_000i64 * 48_000;
        w.write(base, &ramp(0, 100));
        assert_eq!(r.newest(), Some(base + 100));
        assert_eq!(r.first(), Some(base));
        assert_eq!(r.oldest(), Some(base + 100 - 256));
        let mut out = [9.0f32; 40];
        assert!(r.read(base + 30, &mut out).whole());
        assert_eq!(out.to_vec(), ramp(30, 40));
    }

    #[test]
    fn what_is_let_go_of_is_missing_until_it_is_written_again() {
        let (mut w, r) = ring(256);
        w.forget_from(0);
        w.write(1_000, &ramp(0, 200));
        w.forget_from(1_150);
        let mut out = [9.0f32; 100];
        let found = r.read(1_100, &mut out);
        assert_eq!((found.missing, found.gaps), (50, 1));
        assert_eq!(out[..50].to_vec(), ramp(100, 50));
        w.write(1_160, &ramp(0, 90));
        assert_eq!(r.read(1_150, &mut out).missing, 10);
        // From before all that is there: all of it.
        w.forget_from(-5_000);
        assert_eq!(r.read(1_100, &mut out).missing, 100);
    }

    /// Numbers that tell the time: a run goes on over blocks that come out of turn or too
    /// late to be written, and begins where they jump. Of others nothing is known.
    #[test]
    fn a_run_begins_where_the_sources_numbers_jump() {
        let (mut w, r) = ring(1_024);
        assert_eq!(r.came(), Came::default());
        w.write_numbered(1_000, &[1.0; 100]);
        w.write_numbered(1_100, &[1.0; 100]);
        assert_eq!(r.came().run, Some(1_000));
        w.came_too_late(1_200, 100);
        w.write_numbered(1_300, &[1.0; 100]);
        assert_eq!(r.came().run, Some(1_000));
        w.write_numbered(1_200, &[1.0; 100]);
        assert_eq!(r.came().run, Some(1_000), "out of turn");
        w.came_too_late(1_500, 100);
        w.write_numbered(1_600, &[1.0; 100]);
        assert_eq!(r.came().run, Some(1_600), "it jumped");
        w.write(1_700, &[1.0; 100]);
        assert_eq!(r.came().run, None);
        w.write_numbered(1_800, &[1.0; 100]);
        assert_eq!(r.came().run, Some(1_800));
        w.forget_from(1_850);
        assert_eq!(r.came().run, None);
        w.write_numbered(1_900, &[1.0; 100]);
        assert_eq!(r.came().run, Some(1_900));
        assert_eq!(r.came().begun, 0);
        w.begin_again();
        assert_eq!((r.came().run, r.came().begun), (None, 1));
        w.write_numbered(100, &[1.0; 100]);
        assert_eq!((r.came().newest, r.came().run), (Some(200), Some(100)));
    }

    /// Begun again, numbers far below those before are the newest there are.
    #[test]
    fn a_ring_begun_again_knows_nothing_of_before() {
        let (mut w, r) = ring(256);
        w.write(1_800_000_000 * 48_000, &ramp(0, 200));
        w.begin_again();
        assert_eq!((r.newest(), r.first(), r.oldest()), (None, None, None));
        let mut out = [9.0f32; 100];
        assert_eq!(r.read(1_800_000_000 * 48_000, &mut out).missing, 100);
        w.write(1_000, &ramp(0, 100));
        assert_eq!((r.newest(), r.first()), (Some(1_100), Some(1_000)));
        assert!(r.read(1_000, &mut out).whole());
    }

    #[test]
    fn what_never_arrived_is_silence_and_is_counted() {
        let (mut w, r) = ring(256);
        w.write(1_000, &[1.0; 10]);
        w.write(1_020, &[2.0; 10]);
        let mut out = [9.0f32; 40];
        let found = r.read(995, &mut out);
        // 5 before, 10 between, 5 after.
        assert_eq!(
            found,
            Found {
                missing: 20,
                gaps: 3
            }
        );
        assert_eq!(out[..5], [0.0; 5]);
        assert_eq!(out[5..15], [1.0; 10]);
        assert_eq!(out[15..25], [0.0; 10]);
        assert_eq!(out[25..35], [2.0; 10]);
        let mut gaps = Vec::new();
        r.missing(995, 40, &mut gaps);
        assert_eq!(gaps, [995..1_000, 1_010..1_020, 1_030..1_035]);

        // A late block fills its own place.
        w.write(1_010, &[1.5; 10]);
        assert_eq!(r.read(1_000, &mut out[..30]), Found::default());
        r.missing(1_000, 30, &mut gaps);
        assert!(gaps.is_empty());
        // The newest end did not go back.
        assert_eq!(r.newest(), Some(1_030));

        // One pass gives the samples and the places in the block.
        let mut places = Vec::new();
        let found = r.read_gaps(995, &mut out, &mut places);
        assert_eq!((found.missing, found.gaps), (10, 2));
        assert_eq!(places, [0..5, 35..40]);
        assert_eq!(out[5..35], [[1.0; 10], [1.5; 10], [2.0; 10]].concat()[..]);
    }

    #[test]
    fn a_lap_later_the_old_sound_is_gone_not_played_again() {
        let (mut w, r) = ring(64);
        w.write(0, &ramp(0, 64));
        let mut out = [0.0f32; 64];
        assert!(r.read(0, &mut out).whole());
        // The next lap overwrites the first half.
        w.write(64, &ramp(64, 32));
        let found = r.read(0, &mut out);
        assert_eq!(
            found,
            Found {
                missing: 32,
                gaps: 1
            }
        );
        assert_eq!(out[32..].to_vec(), ramp(32, 32));
        // And a number a lap ahead of what was written is not there either.
        assert_eq!(r.read(64 + 32, &mut out[..8]).missing, 8);
        // Nor one many laps away that falls on a written slot.
        assert_eq!(r.read(64 * 1_000, &mut out[..8]).missing, 8);
    }

    #[test]
    fn numbers_below_zero_work() {
        let (mut w, r) = ring(64);
        w.write(-10, &ramp(-10, 20));
        let mut out = [0.0f32; 20];
        assert!(r.read(-10, &mut out).whole());
        assert_eq!(out.to_vec(), ramp(-10, 20));
        assert_eq!(r.read(-74, &mut out[..10]).missing, 10);
    }

    #[test]
    fn more_than_a_ring_keeps_the_last_of_it() {
        let (mut w, r) = ring(64);
        w.write(100, &ramp(100, 200));
        let mut out = [0.0f32; 64];
        assert!(r.read(236, &mut out).whole());
        assert_eq!(out.to_vec(), ramp(236, 64));
        assert_eq!(r.read(235, &mut out[..1]).missing, 1);
    }

    #[test]
    fn two_readers_see_the_same_sound() {
        let (mut w, a) = ring(128);
        let b = w.reader();
        w.write(500, &ramp(500, 64));
        let (mut x, mut y) = ([0.0f32; 16], [0.0f32; 16]);
        a.read(510, &mut x);
        b.read(510, &mut y);
        assert_eq!(x, y);
        a.read(540, &mut x);
        assert_eq!(x.to_vec(), ramp(540, 16));
    }

    #[test]
    fn a_reader_beside_a_running_writer_never_hears_a_wrong_sample() {
        // Each sample's value is its own number, so a wrong one shows.
        let (mut w, r) = ring(1 << 10);
        let total = 2_000_000i64;
        let writer = std::thread::spawn(move || {
            let mut n = 0i64;
            let mut block = [0.0f32; 48];
            while n < total {
                for (i, s) in block.iter_mut().enumerate() {
                    *s = ((n + i as i64) % 1_000_003) as f32;
                }
                w.write(n, &block);
                n += 48;
            }
        });
        let mut out = [0.0f32; 64];
        let (mut heard, mut missing) = (0usize, 0usize);
        while r.newest().is_none_or(|n| n < total) {
            let Some(newest) = r.newest() else { continue };
            // Sometimes close behind the writer, sometimes a lap behind.
            let first = newest - 64 - (heard as i64 % 3) * 600;
            let before = r.read(first, &mut out);
            let mut gaps = Vec::new();
            r.missing(first, 64, &mut gaps);
            for (i, s) in out.iter().enumerate() {
                let n = first + i as i64;
                let want = (n % 1_000_003) as f32;
                // Either the sample of this number, or silence counted as missing.
                assert!(*s == want || *s == 0.0, "{n}: {s}");
            }
            heard += 64 - before.missing;
            missing += before.missing;
        }
        writer.join().unwrap();
        assert!(heard > 0, "{heard} {missing}");
    }
}
