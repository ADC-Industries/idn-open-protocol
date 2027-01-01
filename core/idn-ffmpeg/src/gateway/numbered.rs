//! Sound placed by its sample numbers: arithmetic only, nothing of FFmpeg's.
//!
//! A block of sound may say the number of its first sample on the sample timeline
//! (`idn_sound::time`). Pictures are stamped by the same clock, in 100 ns since 1970, so a
//! stamp is the moment of a certain sample too ([`number_at`]). The output's time starts at
//! a stamp, its origin; a sample's time in the output is its number less the origin's
//! ([`pts`]). It is worked out from the number each time and never by adding lengths, so
//! nothing adds up over hours, and sound and a picture of one moment have one time.
//!
//! The encoder's count only says how far the track is written. [`place`] compares the two:
//! missing numbers are that much silence, numbers written already are left out.
//!
//! Before that, [`Numbers`] looks whether a block's number can be right: one alone that is
//! far from where the track is costs that block, and numbers that stay elsewhere are
//! followed there.
//!
//! And before all, [`Names`] looks whether the numbers are by the clock the pictures are
//! stamped by at all, by its name and, for a while, by whether they go on.

use idn_open_protocol::ptp::UTC_OFFSET_S;
use idn_sound::convert::{Converter, Position, Settings};
use idn_sound::time::{Account, Clock, Ns, SampleNo, at_rate, sample_at, samples_up};
use std::time::{Duration, Instant};

/// The clock's time (TAI) less a stamp's (UTC), ns.
const STAMPS_BEHIND: Ns = UTC_OFFSET_S as Ns * 1_000_000_000;

/// The least rate sound is encoded at as it comes.
const LEAST_RATE: u32 = 8_000;

/// The rate [`To48k`] converts to.
const OUT: u32 = 48_000;

/// Whether a block's numbers may place it beside the pictures ([`Names::look`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Named {
    /// They are by the clock the pictures are stamped by.
    Same,
    /// The two clocks have different names since so long, but the numbers go on from those
    /// before that, and beside the pictures as they did.
    Carried(Duration),
    /// They say nothing here.
    Other,
}

impl Named {
    /// Whether the block is placed by its numbers where they are carried for `most`.
    pub(super) fn placed(self, most: Duration) -> bool {
        match self {
            Named::Same => true,
            Named::Carried(since) => since < most,
            Named::Other => false,
        }
    }
}

/// Whose numbers the sound comes with, and by which clock the pictures are stamped.
///
/// A site's clock gets another name when another machine leads it. The sound's sender and
/// this machine learn of it up to seconds apart, and the time itself goes on. In between the
/// names differ though the numbers are as good as before: they are used on while they go on,
/// as a receiver's sound engine does. (The sound went by its frames' stamps meanwhile, each
/// up to some milliseconds off, with a seam at both ends.)
#[derive(Debug, Default)]
pub(super) struct Names(Option<Known>);

/// What is known from the last block whose numbers were right.
#[derive(Debug, Clone, Copy)]
struct Known {
    /// The clock of the sound, and that of the stamps.
    clocks: (Clock, Clock),
    rate: u32,
    /// The number after the block.
    next: SampleNo,
    /// A number less that of its block's stamp, of the last three blocks with one name.
    offs: [i64; 3],
    /// Since when the names differ.
    since: Option<Instant>,
    /// For how many samples running the numbers have lain elsewhere beside the stamps since
    /// then ([`Limits::same`]): more than 0, further on; less, further back.
    aside: i64,
}

impl Known {
    /// Where the numbers lay beside the stamps with one name: one stamp may be off.
    fn off(&self) -> i64 {
        let [a, b, c] = self.offs;
        a.max(b).min(a.min(b).max(c))
    }
}

impl Names {
    /// Looks at a block of `len` samples at `rate` with the account `a`, stamped `stamp` by
    /// the clock `here` (`None`: the system's, which numbers nothing), that came at `now`.
    pub(super) fn look(
        &mut self,
        a: &Account,
        (rate, len): (u32, usize),
        (stamp, here): (i64, Option<Clock>),
        now: Instant,
    ) -> Named {
        let known = self.0.take();
        let Some(here) = here.filter(|_| rate >= LEAST_RATE && a.rate == rate) else {
            return Named::Other;
        };
        let len = i64::try_from(len).unwrap_or(i64::MAX);
        let next = a.first.saturating_add(len);
        let off = a.first.saturating_sub(number_at(stamp, rate));
        let clocks = (a.clock, here);
        if here.same_as(&a.clock) {
            let before = known.filter(|k| k.rate == rate && k.since.is_none());
            self.0 = Some(Known {
                clocks,
                rate,
                next,
                offs: before.map_or([off; 3], |k| [k.offs[1], k.offs[2], off]),
                since: None,
                aside: 0,
            });
            return Named::Same;
        }
        // (A count made here says nothing of a clock.)
        let Some(k) =
            known.filter(|k| k.rate == rate && !a.clock.is_counted() && !here.is_counted())
        else {
            return Named::Other;
        };
        let limits = Limits::default();
        let apart = |a: i64, b: i64| a.saturating_sub(b).saturating_abs();
        // Under a name just come the numbers have to go on where they were.
        if clocks != k.clocks && apart(a.first, k.next) > samples(limits.near, rate).max(len) {
            return Named::Other;
        }
        let by = off.saturating_sub(k.off());
        if by.saturating_abs() > samples(limits.stamp, rate) {
            // (One number may be wrong: the next may be right again.)
            self.0 = Some(k);
            return Named::Other;
        }
        // Not that much, but each time: the clock that took over shows another time, and the
        // numbers' place beside the pictures is gone until both have one name again.
        let aside = if by.saturating_abs() <= samples(limits.same, rate) {
            0
        } else if by.signum() == k.aside.signum() {
            k.aside.saturating_add(by.signum().saturating_mul(len))
        } else {
            by.signum().saturating_mul(len)
        };
        if aside.saturating_abs() >= samples(limits.steady, rate) {
            return Named::Other;
        }
        let since = k.since.unwrap_or(now);
        self.0 = Some(Known {
            clocks,
            next,
            since: Some(since),
            aside,
            ..k
        });
        Named::Carried(now.saturating_duration_since(since))
    }
}

/// The number of the sample a stamp (100 ns since 1970, UTC) is of, at `rate`.
///
/// A stamp has lost up to 99 ns of its moment, and a sample that begins within those is the
/// one it was made for: taken as it is, the stamp of a sample's own start gave the sample
/// before.
pub(super) fn number_at(stamp: i64, rate: u32) -> SampleNo {
    sample_at(Ns::from(stamp) * 100 + 99 + STAMPS_BEHIND, rate)
}

/// The time of sample `n` in an output that starts at the stamp `t0`, in samples.
pub(super) fn pts(n: SampleNo, t0: i64, rate: u32) -> i64 {
    n.saturating_sub(number_at(t0, rate))
}

/// Where a block goes in a track ([`place`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    /// After what is written: `silence` samples first, and the block without its first
    /// `skip`. (One of the two is 0.)
    On { silence: usize, skip: usize },
    /// At its own time, the track's count set to it: nothing is written yet, or the hole is
    /// longer than is filled.
    Jump,
    /// Nowhere: all of it is written already.
    There,
}

/// Where `len` samples that belong at `at` go in a track written up to `next` (`None`:
/// not begun), a hole of `most` samples at most being filled.
pub(super) fn place(next: Option<i64>, at: i64, len: usize, most: i64) -> Place {
    let Some(next) = next else {
        return Place::Jump;
    };
    let hole = at.saturating_sub(next);
    if hole > most {
        Place::Jump
    } else if hole >= 0 {
        Place::On {
            silence: hole as usize,
            skip: 0,
        }
    } else if hole.unsigned_abs() >= len as u64 {
        Place::There
    } else {
        Place::On {
            silence: 0,
            skip: hole.unsigned_abs() as usize,
        }
    }
}

/// How far numbers may be from where they are expected, and for how long before they are
/// followed.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// This near to the end of the sound before it a block is taken as it is (or nearer
    /// than its own length: a block that came twice).
    pub(super) near: Duration,
    /// A number and its block's stamp move together when they do so to within this (what
    /// stamps may jitter by).
    pub(super) stamp: Duration,
    /// Numbers carried under another name ([`Names`]) that lie further than this from where
    /// they lay beside the stamps,
    pub(super) same: Duration,
    /// and do so to one side for this much sound running, are by a clock that shows another
    /// time.
    pub(super) steady: Duration,
    /// A hole may be this much longer than the time that really passed.
    pub(super) ahead: Duration,
    /// Numbers that agree with each other for this long are followed.
    pub(super) stay: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            near: Duration::from_millis(20),
            stamp: Duration::from_millis(100),
            same: Duration::from_millis(20),
            steady: Duration::from_secs(1),
            ahead: Duration::from_millis(500),
            stay: Duration::from_millis(250),
        }
    }
}

/// A length of time in samples at `rate`.
pub(super) fn samples(t: Duration, rate: u32) -> i64 {
    samples_up(i64::try_from(t.as_nanos()).unwrap_or(i64::MAX), rate)
}

/// What becomes of a block, by its number ([`Numbers::judge`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Judged {
    /// It is taken.
    Taken,
    /// Its number can't be right, as far as is known: the block is left out.
    LeftOut,
    /// So can't it, but the numbers have stayed there: they are followed from this block
    /// on. ([`Numbers::moved`] gives what is needed to place them.)
    Followed,
}

/// Whether the numbers of a source's sound can be right, held against the sound before,
/// the blocks' own stamps and the time that passes.
#[derive(Debug, Default)]
pub(super) struct Numbers {
    rate: u32,
    /// Added to the source's numbers: 0, unless they moved and its pictures didn't.
    shift: i64,
    last: Option<Last>,
    /// The blocks left out one after another that agree with each other.
    run: Option<Run>,
    /// Followed, and not placed yet: the number less the stamp's as it was before.
    moved: Option<i64>,
}

/// The last block taken: the number after it (with the shift), its number less its
/// stamp's, and when it came.
#[derive(Debug, Clone, Copy)]
struct Last {
    next: SampleNo,
    off: i64,
    at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct Run {
    /// The number after it, as the source gives them.
    next: SampleNo,
    len: i64,
}

impl Numbers {
    /// A block of `len` samples at `rate` whose first is `first`, stamped `stamp` (100 ns
    /// since 1970, UTC), that came at `now`.
    pub(super) fn judge(
        &mut self,
        (first, len): (SampleNo, usize),
        rate: u32,
        stamp: i64,
        now: Instant,
        limits: &Limits,
    ) -> Judged {
        self.at(rate);
        let len = len as i64;
        let near = samples(limits.near, rate).max(len);
        let n = first.saturating_add(self.shift);
        let off = n.saturating_sub(number_at(stamp, rate));
        let ahead = samples(limits.ahead, rate);
        let right = match self.last {
            None => off.saturating_abs() <= ahead,
            Some(last) => {
                let hole = n.saturating_sub(last.next);
                let with_stamp =
                    off.saturating_sub(last.off).saturating_abs() <= samples(limits.stamp, rate);
                let passed = samples(now.saturating_duration_since(last.at), rate);
                hole.saturating_abs() <= near
                    || (hole > 0 && with_stamp && hole <= passed.saturating_add(ahead))
            }
        };
        let end = n.saturating_add(len);
        let judged = if right {
            Judged::Taken
        } else {
            let run = match self.run {
                Some(r) if first.saturating_sub(r.next).saturating_abs() <= near => r.len + len,
                _ => len,
            };
            self.run = Some(Run {
                next: first.saturating_add(len),
                len: run,
            });
            if run < samples(limits.stay, rate) {
                return Judged::LeftOut;
            }
            let before = self.last.map_or(0, |l| l.off);
            self.moved = self.moved.or(Some(before));
            Judged::Followed
        };
        self.run = None;
        let next = match self.last {
            // (A block that came again: the sound goes on after the last.)
            Some(last) if judged == Judged::Taken => last.next.max(end),
            _ => end,
        };
        self.last = Some(Last { next, off, at: now });
        judged
    }

    /// The numbers were followed somewhere since this was last asked: what a number was
    /// more than its block's stamp's before.
    pub(super) fn moved(&mut self) -> Option<i64> {
        self.moved.take()
    }

    pub(super) fn shift(&self) -> i64 {
        self.shift
    }

    /// `shift` is added to the source's numbers from the block just judged on.
    pub(super) fn set_shift(&mut self, shift: i64) {
        let by = shift.saturating_sub(self.shift);
        self.shift = shift;
        if let Some(last) = &mut self.last {
            last.next = last.next.saturating_add(by);
            last.off = last.off.saturating_add(by);
        }
    }

    /// The sound is at `rate` from here on: what is known, counted in its samples.
    fn at(&mut self, rate: u32) {
        let was = std::mem::replace(&mut self.rate, rate);
        if was == rate || was == 0 {
            return;
        }
        let to = |n: i64| at_rate(n, was, rate);
        self.shift = to(self.shift);
        self.moved = self.moved.map(to);
        self.last = self.last.map(|l| Last {
            next: to(l.next),
            off: to(l.off),
            at: l.at,
        });
        self.run = None;
    }
}

/// Where numbers that are followed go on in a track ([`choose`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Goes {
    /// Where they say.
    ByNumber,
    /// Where the block's stamp says: the numbers moved, and the stamps didn't.
    ByStamp,
    /// Where the track is by now: neither says anything that can be.
    OnTrack,
}

/// Where a block goes whose place in the track is `own` by its number and `stamped` by its
/// stamp, when the track is written up to `next` and would be at `due` by the time that
/// passed (`None`: nothing is written). `near`, `stamp`, `ahead`: [`Limits`], in samples.
pub(super) fn choose(
    (own, stamped): (i64, i64),
    track: Option<(i64, i64)>,
    (near, stamp, ahead): (i64, i64, i64),
) -> Goes {
    let fits = |at: i64| {
        track.is_none_or(|(next, due)| {
            at >= next.saturating_sub(near) && at <= due.saturating_add(ahead)
        })
    };
    let agree = own.saturating_sub(stamped).saturating_abs() <= stamp;
    if fits(own) && (agree || !fits(stamped)) {
        Goes::ByNumber
    } else if fits(stamped) && !agree {
        Goes::ByStamp
    } else {
        Goes::OnTrack
    }
}

/// Numbered sound at another rate made 48 kHz, its numbers with it: each sample out is the
/// sound at that very sample's moment, so the filter's delay moves nothing. (The last
/// 1.5 ms or so wait for the next block.)
#[derive(Default)]
pub(super) struct To48k(Option<Running>);

struct Running {
    rate: u32,
    /// One for each channel, fed and read alike.
    channels: Vec<Converter>,
    /// The number after the last sample taken (`None`: it starts afresh), at `rate`.
    next_in: Option<SampleNo>,
    /// The number of the next sample out, at 48 kHz.
    next_out: SampleNo,
}

impl To48k {
    /// `sound` at `rate`, its first sample number `first`: what is ready at 48 kHz, and
    /// the number of its first sample. Numbers missing are silence (`fill_s` seconds of it
    /// at most, else it starts afresh there), numbers taken already are left out. `None`:
    /// there is no converter for this rate, or no channel.
    pub(super) fn push<C: AsRef<[f32]>>(
        &mut self,
        sound: &[C],
        rate: u32,
        first: SampleNo,
        fill_s: i64,
    ) -> Option<(SampleNo, Vec<Vec<f32>>)> {
        let len = sound.first()?.as_ref().len();
        if self
            .0
            .as_ref()
            .is_none_or(|r| r.rate != rate || r.channels.len() != sound.len())
        {
            self.0 = Some(Running::new(rate, sound.len())?);
        }
        let r = self.0.as_mut()?;
        let (silence, skip) = match place(r.next_in, first, len, fill_s * i64::from(rate)) {
            Place::On { silence, skip } => (silence, skip),
            Place::Jump => {
                r.start(first);
                (0, 0)
            }
            Place::There => return Some((r.next_out, vec![Vec::new(); sound.len()])),
        };
        let from = r.next_out;
        // (Every channel as long as the first: cut, or filled up with silence.)
        let mut input = vec![0f32; silence + len - skip];
        let mut out = Vec::with_capacity(sound.len());
        for (c, s) in r.channels.iter_mut().zip(sound) {
            let s = s.as_ref();
            let s = &s[skip.min(s.len())..len.min(s.len()).max(skip.min(s.len()))];
            let (new, rest) = input[silence..].split_at_mut(s.len());
            new.copy_from_slice(s);
            rest.fill(0.0);
            out.push(convert(c, &input));
        }
        r.next_in = Some(first + len as i64);
        r.next_out += out.first().map_or(0, Vec::len) as i64;
        Some((from, out))
    }

    /// The sound stopped: what comes next starts afresh.
    pub(super) fn forget(&mut self) {
        if let Some(r) = &mut self.0 {
            r.next_in = None;
        }
    }
}

impl Running {
    fn new(rate: u32, channels: usize) -> Option<Running> {
        let first = Converter::new(rate, OUT, Settings::default())?;
        let mut all: Vec<Converter> = (1..channels).map(|_| first.another()).collect();
        all.push(first);
        Some(Running {
            rate,
            channels: all,
            next_in: None,
            next_out: 0,
        })
    }

    /// Afresh with the sample `first`: the first one out is the first that begins with it
    /// or after it.
    fn start(&mut self, first: SampleNo) {
        let (rate, out) = (i128::from(self.rate), i128::from(OUT));
        let n = (i128::from(first) * out + rate - 1).div_euclid(rate);
        // Where that one lies among the samples in.
        let (whole, part) = ((n * rate).div_euclid(out), (n * rate).rem_euclid(out));
        let at = Position::new(whole as SampleNo, part as f64 / f64::from(OUT));
        for c in &mut self.channels {
            c.restart(first);
            // (Ahead of what is held, so it is always taken.)
            c.seek(at);
        }
        self.next_out = n as SampleNo;
    }
}

/// `input` through `c`: all that is ready then.
fn convert(c: &mut Converter, mut input: &[f32]) -> Vec<f32> {
    let mut out = Vec::new();
    while !input.is_empty() {
        let took = c.push(input);
        input = &input[took..];
        let had = out.len();
        out.resize(had + c.ready(), 0.0);
        let got = c.pull(&mut out[had..]);
        out.truncate(had + got);
        if took == 0 && got == 0 {
            break; // (Not reached: with nothing left to give there is room.)
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_sound::time::start_of;

    const RATES: [u32; 3] = [44_100, 48_000, 96_000];
    /// A second of the clock's time, some 60 years on from its start.
    const SECOND: i64 = 1_900_000_000;

    /// The stamp of the moment sample `n` begins, as pictures get theirs.
    fn stamp_of(n: SampleNo, rate: u32) -> i64 {
        ((start_of(n, rate) - STAMPS_BEHIND) / 100) as i64
    }

    /// A track as an encoder writes it: its samples with their times.
    #[derive(Default)]
    struct Track {
        next: Option<i64>,
        written: Vec<(i64, f32)>,
    }

    impl Track {
        fn put(&mut self, at: i64, block: &[f32], most: i64) -> Place {
            let p = place(self.next, at, block.len(), most);
            let (silence, skip) = match p {
                Place::On { silence, skip } => (silence, skip),
                Place::Jump => {
                    self.next = Some(at);
                    (0, 0)
                }
                Place::There => return p,
            };
            let mut next = self.next.expect("set");
            let quiet = std::iter::repeat_n(&0f32, silence);
            for &v in quiet.chain(&block[skip..]) {
                self.written.push((next, v));
                next += 1;
            }
            self.next = Some(next);
            p
        }
    }

    /// A click in the sample a picture's stamp is of has that picture's time, whatever the
    /// rate, the frame rate and the stamp the output starts at.
    #[test]
    fn a_click_with_a_picture_has_the_pictures_time() {
        for rate in RATES {
            let start = SECOND * i64::from(rate);
            for fps in [25, 30, 50, 60] {
                for early in [0, 1, 7, 12_345] {
                    let t0 = stamp_of(start, rate) - early;
                    let per = i64::from(rate) / fps;
                    let mut track = Track::default();
                    // Sound in blocks of 100, a click with every seventh picture.
                    let blocks = i64::from(rate) / 100;
                    let is_click = |n: i64| (n - start) % (7 * per) == 0;
                    for b in 0..blocks {
                        let first = start + b * 100;
                        let sound: Vec<f32> = (first..first + 100)
                            .map(|n| f32::from(u8::from(is_click(n))))
                            .collect();
                        track.put(pts(first, t0, rate), &sound, 0);
                    }
                    let clicks: Vec<i64> = track
                        .written
                        .iter()
                        .filter(|w| w.1 == 1.0)
                        .map(|w| w.0)
                        .collect();
                    assert!(clicks.len() >= 3);
                    for (k, &click) in clicks.iter().enumerate() {
                        let stamp = stamp_of(start + k as i64 * 7 * per, rate);
                        // The picture's time in samples, and as it is written (90 kHz).
                        let picture = number_at(stamp, rate) - number_at(t0, rate);
                        assert_eq!(click, picture, "{rate} Hz, {fps}/s, {early}");
                        let written = (stamp - t0) * 9 / 1000;
                        let apart = click * 90_000 / i64::from(rate) - written;
                        // (Both cut to whole ticks, the sound's to its samples too.)
                        assert!(apart.abs() <= 3, "{rate} Hz, {fps}/s, {early}: {apart}");
                    }
                }
            }
        }
    }

    /// Every sample's own start, cut to a stamp's 100 ns, is that sample still.
    #[test]
    fn a_samples_stamp_is_of_that_sample() {
        for rate in RATES {
            for n in (0..1000).map(|k| SECOND * i64::from(rate) + k) {
                assert_eq!(number_at(stamp_of(n, rate), rate), n, "{rate} Hz");
            }
        }
    }

    /// Ten hours in blocks of uneven sizes: the last sample's time is its number's, and the
    /// time of a picture of that moment; no block needed silence or lost a sample.
    #[test]
    fn ten_hours_add_up_to_nothing() {
        for rate in RATES {
            let start = SECOND * i64::from(rate) + 17;
            let t0 = stamp_of(start, rate);
            let end = start + 36_000 * i64::from(rate);
            let (mut n, mut next, mut k) = (start, None, 0u64);
            while n < end {
                k += 1;
                let len = (64 + (k * 7_919) % 1_987).min((end - n) as u64) as i64;
                let at = pts(n, t0, rate);
                let p = place(next, at, len as usize, 0);
                match next {
                    None => assert_eq!(p, Place::Jump),
                    Some(_) => assert_eq!(
                        p,
                        Place::On {
                            silence: 0,
                            skip: 0
                        }
                    ),
                }
                next = Some(next.unwrap_or(at) + len);
                n += len;
            }
            assert_eq!(next, Some(36_000 * i64::from(rate)), "{rate} Hz");
            let picture = (stamp_of(end, rate) - t0) * 9 / 1000;
            assert!((picture - 36_000 * 90_000).abs() <= 1, "{rate} Hz");
        }
    }

    /// Missing numbers are that many samples of silence; what was written is left out, a
    /// part of a block or all of it; the sound after either is in its place.
    #[test]
    fn gaps_are_silence_and_overlaps_are_left_out() {
        let block = |first: i64| -> Vec<f32> { (first..first + 100).map(|n| n as f32).collect() };
        let mut t = Track::default();
        assert_eq!(t.put(1_000, &block(1_000), 5_000), Place::Jump);
        let on = |silence, skip| Place::On { silence, skip };
        assert_eq!(t.put(1_100, &block(1_100), 5_000), on(0, 0));
        // 37 missing.
        assert_eq!(t.put(1_237, &block(1_237), 5_000), on(37, 0));
        // Again, and from before.
        assert_eq!(t.put(1_237, &block(1_237), 5_000), Place::There);
        assert_eq!(t.put(1_000, &block(1_000), 5_000), Place::There);
        // 40 of it there already.
        assert_eq!(t.put(1_297, &block(1_297), 5_000), on(0, 40));
        assert_eq!(t.next, Some(1_397));
        // As long a hole as is filled, and one longer: the time jumps.
        assert_eq!(t.put(6_397, &block(6_397), 5_000), on(5_000, 0));
        assert_eq!(t.put(11_498, &block(11_498), 5_000), Place::Jump);
        let mut last = 999;
        for &(at, v) in &t.written {
            assert!(at == last + 1 || at == 11_498, "{at} after {last}");
            let silent = (1_200..1_237).contains(&at) || (1_397..6_397).contains(&at);
            assert_eq!(v, if silent { 0.0 } else { at as f32 }, "at {at}");
            last = at;
        }
        assert_eq!(last, 11_597);
        // Nothing to place.
        assert_eq!(place(Some(5), 3, 0, 10), Place::There);
    }

    /// A minute in blocks of 10 ms, each with what is wrong with it: `wrong(k)` gives by
    /// how many samples block `k`'s number and its stamp are off. Gives what became of each.
    fn judged(wrong: impl Fn(i64) -> (i64, i64)) -> Vec<Judged> {
        let (rate, len) = (48_000, 480);
        let start = SECOND * i64::from(rate);
        let zero = Instant::now();
        let mut numbers = Numbers::default();
        (0..6_000)
            .map(|k| {
                let n = start + k * len;
                let (number, stamp) = wrong(k);
                let now = zero + Duration::from_millis(10 * k as u64);
                let stamp = stamp_of(n + stamp, rate);
                let block = (n + number, len as usize);
                numbers.judge(block, rate, stamp, now, &Limits::default())
            })
            .collect()
    }

    /// One block numbered far off is left out, and the one after it is taken: ahead or
    /// behind, whether its stamp is as wrong or right, and the very first one too.
    #[test]
    fn one_wrong_number_costs_one_block() {
        for bad in [0, 1_000] {
            for off in [600 * 48_000i64, 2 * 48_000, 9_600, -9_600, -600 * 48_000] {
                for with_stamp in [false, true] {
                    // (The first block has nothing but its stamp to be held against.)
                    if bad == 0 && (with_stamp || off.abs() < 48_000) {
                        continue;
                    }
                    // (A short hole in both is taken for lost sound.)
                    if with_stamp && off == 9_600 {
                        continue;
                    }
                    let got = judged(|k| {
                        let off = if k == bad { off } else { 0 };
                        (off, if with_stamp { off } else { 0 })
                    });
                    for (k, j) in got.iter().enumerate() {
                        let want = if k as i64 == bad {
                            Judged::LeftOut
                        } else {
                            Judged::Taken
                        };
                        assert_eq!(*j, want, "block {k}, {bad} off by {off}, {with_stamp}");
                    }
                }
            }
        }
    }

    /// Numbers that stay elsewhere are followed after a quarter of a second, once; those
    /// that are elsewhere at every block never are.
    #[test]
    fn numbers_that_stay_are_followed() {
        for off in [600 * 48_000, 48_000, -2 * 48_000] {
            for with_stamp in [false, true] {
                let got = judged(|k| {
                    let off = if k >= 1_000 { off } else { 0 };
                    (off, if with_stamp { off } else { 0 })
                });
                assert!(got[..1_000].iter().all(|j| *j == Judged::Taken));
                assert!(got[1_000..1_024].iter().all(|j| *j == Judged::LeftOut));
                assert_eq!(got[1_024], Judged::Followed, "off by {off}");
                assert!(got[1_025..].iter().all(|j| *j == Judged::Taken));
            }
        }
        let got = judged(|k| (if k < 1_000 { 0 } else { (k % 7 + 1) * 480_000 }, 0));
        assert!(got[1_000..].iter().all(|j| *j == Judged::LeftOut));
    }

    /// Lost sound is a hole as long as it was, taken at once: the stamps have it too, and
    /// the time passed.
    #[test]
    fn lost_sound_is_no_wrong_number() {
        let (rate, len) = (48_000, 480);
        let zero = Instant::now();
        let mut numbers = Numbers::default();
        // (10 s missing after the first second, 50 ms after the next.)
        for k in (0..100).chain(1_100..1_200).chain(1_205..1_300) {
            let n = SECOND * i64::from(rate) + k * len;
            let now = zero + Duration::from_millis(10 * k as u64);
            let block = (n, len as usize);
            let got = numbers.judge(block, rate, stamp_of(n, rate), now, &Limits::default());
            assert_eq!(got, Judged::Taken, "block {k}");
        }
    }

    /// Numbers that are followed go where they say if that can be, else where their stamps
    /// say, else on after the sound before.
    #[test]
    fn followed_numbers_go_where_they_can_be() {
        let limits = (960, 4_800, 24_000);
        let track = Some((480_000, 492_000));
        let far = 48_000 * 600;
        assert_eq!(choose((492_000, 492_000), track, limits), Goes::ByNumber);
        assert_eq!(
            choose((492_000 + far, 492_000), track, limits),
            Goes::ByStamp
        );
        assert_eq!(choose((500_000, 492_000), track, limits), Goes::ByStamp);
        assert_eq!(
            choose((492_000, 492_000 - far), track, limits),
            Goes::ByNumber
        );
        let back = 492_000 - 96_000;
        assert_eq!(choose((back, back), track, limits), Goes::OnTrack);
        assert_eq!(choose((back, 492_000 + far), track, limits), Goes::OnTrack);
        assert_eq!(choose((far, 0), None, limits), Goes::ByStamp);
        assert_eq!(choose((far, far), None, limits), Goes::ByNumber);
    }

    /// Numbers count only beside stamps of the same clock, and at the sound's own rate.
    #[test]
    fn numbers_of_another_clock_are_not_used() {
        let named = |a: Clock, rate, here| {
            let a = Account::taken(5, 48_000, a);
            Names::default().look(&a, (rate, 480), (0, here), Instant::now())
        };
        let site = Clock::Site(7);
        assert_eq!(named(site, 48_000, Some(site)), Named::Same);
        for here in [Some(Clock::Site(8)), Some(Clock::Own(7)), None] {
            assert_eq!(named(site, 48_000, here), Named::Other, "{here:?}");
        }
        assert_eq!(named(site, 44_100, Some(site)), Named::Other);
        let unknown = Clock::Unlocked;
        assert_eq!(named(unknown, 48_000, Some(unknown)), Named::Other);
    }

    /// A sender and this machine in pretend time, blocks of 10 ms at 48 kHz.
    struct Site {
        names: Names,
        zero: Instant,
        /// How far the clock of the stamps is ahead of the numbers', in samples.
        ahead: i64,
    }

    impl Site {
        fn new() -> Site {
            Site {
                names: Names::default(),
                zero: Instant::now(),
                ahead: 0,
            }
        }

        /// The block `ms` after the start, by the clock `of` and stamped by `here`, its number
        /// `off` samples from where it should be.
        fn at(&mut self, ms: i64, of: Clock, here: Clock, off: i64) -> Named {
            let first = SECOND * 48_000 + ms * 48;
            let a = Account::taken(first + off, 48_000, of);
            let stamp = stamp_of(first + self.ahead, 48_000);
            let now = self.zero + Duration::from_millis(ms as u64);
            self.names.look(&a, (48_000, 480), (stamp, Some(here)), now)
        }
    }

    const A: Clock = Clock::Site(1);
    const B: Clock = Clock::Site(2);

    /// The site's clock gets another leader. Whoever learns of it first, the sender or this
    /// machine, the numbers are used on without one block by its stamp, and once both know
    /// they are as before. A second change counts from its own beginning.
    #[test]
    fn numbers_go_on_while_a_clocks_name_changes() {
        for sender_first in [true, false] {
            let mut s = Site::new();
            let half = |s: &mut Site, from: i64, was: Clock, is: Clock| {
                assert_eq!(s.at(from, was, was, 0), Named::Same);
                for ms in (10..3_000).step_by(10) {
                    let (of, here) = if sender_first { (is, was) } else { (was, is) };
                    let since = Duration::from_millis(ms as u64 - 10);
                    assert_eq!(s.at(from + ms, of, here, 0), Named::Carried(since));
                }
                assert_eq!(s.at(from + 3_000, is, is, 0), Named::Same);
            };
            half(&mut s, 0, A, B);
            half(&mut s, 3_010, B, A);
        }
    }

    /// They are used on for as long as is set, not at all with 0.
    #[test]
    fn numbers_under_another_name_are_used_for_so_long() {
        let long = Duration::from_secs(30);
        let mut s = Site::new();
        s.at(0, A, A, 0);
        for ms in (10..40_000).step_by(10) {
            let named = s.at(ms, B, A, 0);
            assert_eq!(named.placed(long), ms < 30_010, "at {ms} ms");
            assert!(!named.placed(Duration::ZERO));
        }
        let same = s.at(40_000, B, B, 0);
        assert!(same.placed(Duration::ZERO), "the names agree again");
    }

    /// Another clock's numbers aren't taken for this one's: where they step as the name
    /// changes, or their time isn't the stamps', however near; nor a count of samples made
    /// where they came in.
    #[test]
    fn numbers_that_dont_go_on_are_not_carried() {
        for off in [-48_000, -1_500, 1_500, 48_000] {
            let mut s = Site::new();
            s.at(0, A, A, 0);
            for ms in (10..500).step_by(10) {
                assert_eq!(s.at(ms, B, A, off), Named::Other, "{off} at {ms} ms");
            }
        }
        let mut s = Site::new();
        s.at(0, A, A, 0);
        assert_eq!(s.at(10, Clock::Counted(1), A, 0), Named::Other);
        // One wrong number later on costs its own block.
        let mut s = Site::new();
        s.at(0, A, A, 0);
        assert!(matches!(s.at(10, B, A, 0), Named::Carried(_)));
        assert_eq!(s.at(20, B, A, 48_000), Named::Other);
        assert!(matches!(s.at(30, B, A, 0), Named::Carried(_)));
    }

    /// The clock that took over shows another time, by 50 ms: after a second of it the numbers
    /// are let go of, until both have one name again. By 15 ms they are used on.
    #[test]
    fn numbers_of_a_clock_that_shows_another_time_are_let_go_of() {
        for (ahead, until) in [(2_400, 1_090), (-2_400, 1_090), (720, 3_000), (-720, 3_000)] {
            let mut s = Site::new();
            for ms in (0..100).step_by(10) {
                assert_eq!(s.at(ms, A, A, 0), Named::Same);
            }
            s.ahead = ahead;
            for ms in (100..3_000).step_by(10) {
                let carried = matches!(s.at(ms, A, B, 0), Named::Carried(_));
                assert_eq!(carried, ms < until, "{ahead} samples, at {ms} ms");
            }
            assert_eq!(s.at(3_000, B, B, 0), Named::Same);
            assert!(matches!(s.at(3_010, A, B, 0), Named::Carried(_)));
        }
    }

    /// Single stamps that are 50 ms off, also the last one before the names differ, or that
    /// jitter to both sides: the numbers are used on.
    #[test]
    fn stamps_that_jitter_let_go_of_no_numbers() {
        let one_in_ten = |ms: i64| if ms % 100 == 90 { 2_400 } else { 0 };
        let both_sides = |ms: i64| if ms % 1_000 < 500 { 1_440 } else { -1_440 };
        for wide in [false, true] {
            let mut s = Site::new();
            for ms in (0..10_000).step_by(10) {
                let before = ms < 100;
                s.ahead = match wide && !before {
                    true => both_sides(ms),
                    false => one_in_ten(ms),
                };
                let named = s.at(ms, A, if before { A } else { B }, 0);
                let carried = matches!(named, Named::Carried(_));
                assert_eq!(carried, !before, "{wide}, at {ms} ms");
            }
        }
    }

    /// Sound made 48 kHz stays at its moment: pulses in blocks of uneven sizes come out at
    /// the number of the same moment, on both sides of a gap that is filled and of one that
    /// isn't; and the numbers out go on without a hole but at that last one.
    #[test]
    fn converted_sound_keeps_its_moment() {
        for rate in [44_100u32, 96_000] {
            let r = i64::from(rate);
            let start = SECOND * r + 11;
            // A pulse at each tenth of a second, a whole number at both rates.
            let value = |n: i64| {
                let off = (n + r / 20).rem_euclid(r / 10) - r / 20;
                (-(off as f32 / 8.0).powi(2)).exp()
            };
            let mut conv = To48k::default();
            let mut track = Track::default();
            let (mut n, mut k, mut jumps) = (start, 0, 0);
            while n < start + 8 * r {
                k += 1;
                let len = 100 + (k * 313) % 900;
                let sound: Vec<f32> = (n..n + len).map(value).collect();
                let two = [sound.clone(), sound];
                let (first, out) = conv.push(&two, rate, n, 3).expect("a converter");
                assert_eq!(out[0], out[1]);
                // The same block again gives nothing.
                let (_, again) = conv.push(&two, rate, n, 3).expect("a converter");
                assert!(again.iter().all(Vec::is_empty));
                let p = track.put(first - SECOND * 48_000, &out[0], 3 * 48_000);
                jumps += usize::from(p == Place::Jump);
                n += len;
                if k == 60 {
                    n += r / 2;
                } else if k == 120 {
                    n += 4 * r;
                }
            }
            assert_eq!(jumps, 2, "{rate} Hz: the start and the long gap");
            let mut pulses = 0;
            for w in track.written.windows(3) {
                let [(_, a), (at, b), (_, c)] = [w[0], w[1], w[2]];
                if b > 0.9 && b > a && b >= c {
                    assert_eq!(at % 4_800, 0, "{rate} Hz: a pulse at {at}");
                    pulses += 1;
                }
            }
            assert!(pulses >= 15, "{rate} Hz: {pulses}");
        }
    }
}
