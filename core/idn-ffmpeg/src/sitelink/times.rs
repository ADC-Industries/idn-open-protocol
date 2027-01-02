//! The times of a far source's pictures and sound. The source stamps both on one clock of
//! its own; here one offset is added to both, so what was between them at the source is
//! between them here, however long each took on the way. The two ends need no common clock.
//!
//! The offset is what the quickest of all that came took, by this machine's clock: no time
//! given here lies ahead of its arrival, and a picture that was long in an encoder or on the
//! way is known to be that much older than the sound beside it. It is chosen as a stream
//! starts and moved only slowly from then on, as the two clocks drift apart or the way
//! changes; anew only when the source's times have jumped.

use super::*;
use idn_open_protocol::api::AudioOptions;

/// How a far source's times are placed on this end's clock ([`LinkSettings::times`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeSettings {
    /// While a stream has run no longer than this, what is added to its times is still
    /// being chosen: a quicker arrival sets it at once (default 1 s).
    pub settle: Duration,
    /// The quickest arrival is looked for over this long (default 10 s).
    pub window: Duration,
    /// Nothing is moved for less than this (default 5 ms).
    pub slack: Duration,
    /// How fast it is moved then, parts per million (default 500: half a millisecond a
    /// second).
    pub slew_ppm: u32,
    /// Times further off than this have jumped: chosen anew at once (default 1 s).
    pub jump: Duration,
}

impl Default for TimeSettings {
    fn default() -> Self {
        TimeSettings {
            settle: Duration::from_secs(1),
            window: Duration::from_secs(10),
            slack: Duration::from_millis(5),
            slew_ppm: 500,
            jump: Duration::from_secs(1),
        }
    }
}

/// 100 ns units in a length.
fn units(d: Duration) -> i64 {
    i64::try_from(d.as_nanos() / 100).unwrap_or(i64::MAX)
}

/// `n` samples at `rate`, in 100 ns units.
fn samples(n: i64, rate: u32) -> i64 {
    n.saturating_mul(10_000_000) / i64::from(rate.max(1))
}

/// A moment here: on the clock outputs stamp with (100 ns units), and on the one that never
/// steps (ns).
#[derive(Debug, Clone, Copy)]
pub(super) struct At {
    pub wall: i64,
    pub mono: i64,
}

impl At {
    pub fn now() -> At {
        At::ago(Duration::ZERO)
    }

    /// The moment `age` ago.
    pub fn ago(age: Duration) -> At {
        let ns = i64::try_from(age.as_nanos()).unwrap_or(i64::MAX);
        At {
            wall: idn_open_protocol::api::timestamp_now().saturating_sub(ns / 100),
            mono: idn_open_protocol::ptp::mono_ns().saturating_sub(ns),
        }
    }
}

/// A time given here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Placed {
    /// 100 ns units, on this machine's clock.
    pub stamp: i64,
    /// It is the source's own stamp, of the site clock this machine follows. Nothing else
    /// may be called site time.
    pub site: bool,
}

/// What is added to one source's times, for its pictures and its sound alike.
#[derive(Debug, Default)]
pub(super) struct Times(Option<Run>);

/// Since the offset was last chosen.
#[derive(Debug)]
struct Run {
    offset: i64,
    began: i64,
    /// When `offset` was last moved, or last found right.
    moved: i64,
    moving: bool,
    /// The least any arrival took, for each tenth of the window (by its number).
    least: VecDeque<(i64, i64)>,
    /// When something last came that isn't on the clock followed here.
    foreign: Option<i64>,
}

/// The parts the window is kept in, and how many of them must have seen something before the
/// offset grows: after a gap, what was held up on the way comes late all at once.
const PARTS: i64 = 10;
const PARTS_SEEN: usize = 8;

impl Run {
    fn new(offset: i64, at: At) -> Run {
        Run {
            offset,
            began: at.mono,
            moved: at.mono,
            moving: false,
            least: VecDeque::new(),
            foreign: None,
        }
    }

    /// Notes that something took `took` to come.
    fn note(&mut self, took: i64, at: At, window: i64) {
        let part = at.mono.div_euclid((window / PARTS).max(1));
        match self.least.back_mut() {
            // (The two streams' threads: one may come a moment after the other's newer.)
            Some((p, least)) if *p >= part => *least = took.min(*least),
            _ => self.least.push_back((part, took)),
        }
        while self.least.front().is_some_and(|(p, _)| *p <= part - PARTS) {
            self.least.pop_front();
        }
    }
}

impl Times {
    /// A new stream of the source starts, with none of it still coming in.
    pub fn begin(&mut self) {
        self.0 = None;
    }

    /// The time here of what the source stamped `t`, which arrived at `at`. `ours`: its
    /// clock is the site clock this machine follows; its times are then right as they are.
    pub fn place(&mut self, with: &TimeSettings, t: SourceTime, ours: bool, at: At) -> Placed {
        let took = at.wall.saturating_sub(t.stamp);
        let window = i64::try_from(with.window.as_nanos()).unwrap_or(i64::MAX);
        let run = self.0.get_or_insert_with(|| Run::new(took, at));
        run.note(took, at, window);
        if !ours {
            run.foreign = Some(at.mono);
        }
        // One offset for both: right as they are only while all that comes is on our clock.
        let ours_all = run
            .foreign
            .is_none_or(|f| at.mono.saturating_sub(f) > window);
        let least = run.least.iter().map(|l| l.1).min().unwrap_or(took);
        let goal = if ours_all { 0 } else { least };
        let away = goal.saturating_sub(run.offset);
        let settled = at.mono.saturating_sub(run.began)
            >= i64::try_from(with.settle.as_nanos()).unwrap_or(i64::MAX);
        let sure = ours_all || away < 0 || run.least.len() >= PARTS_SEEN;
        if !settled {
            (run.offset, run.moved) = (goal, at.mono);
        } else if away.saturating_abs() > units(with.jump) && sure {
            let foreign = run.foreign;
            *run = Run::new(goal, at);
            run.foreign = foreign;
            run.note(took, at, window);
        } else {
            run.moving =
                sure && away != 0 && (run.moving || away.saturating_abs() > units(with.slack));
            if run.moving {
                let ns = i128::from(at.mono.saturating_sub(run.moved).max(0));
                let step = (ns * i128::from(with.slew_ppm) / 100_000_000) as i64;
                // (What is less than a unit is left to count with the next.)
                if step > 0 {
                    run.offset += away.clamp(-step, step);
                    run.moved = at.mono;
                }
            } else {
                run.moved = run.moved.max(at.mono);
            }
        }
        Placed {
            stamp: t.stamp.saturating_add(run.offset),
            site: ours && run.offset == 0 && ours_all,
        }
    }
}

/// The times of Opus packets: 20 ms each, begun anywhere in the blocks they are made of, so
/// counted in samples from the block's own.
#[derive(Debug, Default)]
pub(super) struct PacketTimes {
    /// Samples given to the encoder, and of them those in packets.
    fed: i64,
    coded: i64,
    /// The blocks not yet all in packets: the place of each one's first sample, and its time.
    blocks: VecDeque<(i64, SourceTime)>,
}

impl PacketTimes {
    /// A block of `n` samples with the time `t` goes into the encoder.
    pub fn fed(&mut self, t: Option<SourceTime>, n: usize) {
        self.blocks.extend(t.map(|t| (self.fed, t)));
        self.fed += n as i64;
    }

    /// The times of the `packets` that came out, in order.
    pub fn of(&mut self, packets: usize) -> Vec<Option<SourceTime>> {
        // (One the encoder left out, as there was nothing in it, was the earlier.)
        let whole = (self.fed - self.coded) / crate::opus::PACKET;
        self.coded += (whole - packets as i64).max(0) * crate::opus::PACKET;
        (0..packets).map(|_| self.next()).collect()
    }

    /// By the last block that begins in the packet: where the sound had stopped, the few
    /// samples left from before go with what follows.
    fn next(&mut self) -> Option<SourceTime> {
        let first = self.coded;
        self.coded += crate::opus::PACKET;
        while self.blocks.get(1).is_some_and(|b| b.0 < self.coded) {
            self.blocks.pop_front();
        }
        let &(place, t) = self.blocks.front().filter(|b| b.0 < self.coded)?;
        let before = place - first + crate::opus::LOOK_AHEAD;
        Some(SourceTime {
            stamp: t.stamp - samples(before, 48_000),
            ..t
        })
    }
}

/// The timecodes of a source's sound: by its samples, from its time, as an output counts
/// them itself for sound without one; from its time again once that is 50 ms off.
#[derive(Debug, Default)]
pub(super) struct SoundCount(Option<(i64, i64, u32)>);

impl SoundCount {
    /// How a block of `n` samples at `rate` is sent: with the time `placed`, or without one
    /// as it comes.
    pub fn options(&mut self, placed: Option<Placed>, n: usize, rate: u32) -> AudioOptions {
        let Some(p) = placed else {
            self.0 = None;
            return AudioOptions::default();
        };
        let on = self
            .0
            .filter(|c| c.2 == rate)
            .filter(|c| (c.0 + samples(c.1, rate)).abs_diff(p.stamp) <= 500_000);
        let (base, count, _) = on.unwrap_or((p.stamp, 0, rate));
        self.0 = Some((base, count + n as i64, rate));
        AudioOptions {
            timecode: Some(base + samples(count, rate)),
            timestamp: Some(p.stamp),
            own_clock: !p.site,
            ..AudioOptions::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 10_000;
    const W: TimeSettings = TimeSettings {
        settle: Duration::from_secs(1),
        window: Duration::from_secs(10),
        slack: Duration::from_millis(5),
        slew_ppm: 500,
        jump: Duration::from_secs(1),
    };

    /// The far source's clock is this far from the one here.
    const APART: i64 = 1_234_567 * MS;

    fn at(ms: i64) -> At {
        At {
            wall: APART + ms * MS,
            mono: ms * 1_000_000,
        }
    }

    fn time(ms: i64) -> SourceTime {
        SourceTime {
            stamp: ms * MS,
            clock: 0,
        }
    }

    /// Sound and pictures, one every 20 ms, the picture made `apart` ms after the sound;
    /// `ways(ms)`: how long the sound and the picture of that moment take to come. What is
    /// given to each arrival, in the order of arrival: when it was made, whether it is a
    /// picture, and its time here.
    fn run(
        times: &mut Times,
        span: std::ops::Range<i64>,
        apart: i64,
        ways: impl Fn(i64) -> (i64, i64),
    ) -> Vec<(i64, bool, i64)> {
        let mut coming = Vec::new();
        for ms in span.step_by(20) {
            let (sound, picture) = ways(ms);
            coming.push((ms + sound, ms, false));
            coming.push((ms + apart + picture, ms + apart, true));
        }
        coming.sort();
        coming
            .into_iter()
            .map(|(came, made, picture)| {
                let p = times.place(&W, time(made), false, at(came));
                assert!(!p.site, "no site time without a mark");
                (made, picture, p.stamp)
            })
            .collect()
    }

    /// The offset between a sound and a picture is the same here as at the source, whatever
    /// each takes on the way: from the first second on to a hundredth of a millisecond.
    #[test]
    fn what_is_between_sound_and_pictures_crosses() {
        type Ways = fn(i64) -> (i64, i64);
        let ways: [Ways; 4] = [
            |_| (5, 5),
            |_| (20, 90),
            // The pictures the quicker.
            |_| (80, 30),
            // Both uneven.
            |ms| (20 + ms / 20 % 7, 60 + ms / 20 * 13 % 40),
        ];
        for way in ways {
            for apart in [0, 7, -12] {
                let mut times = Times::default();
                let all = run(&mut times, 0..30_000, apart, way);
                let settled = all.iter().filter(|a| a.0 > 2_000);
                let added: Vec<i64> = settled.map(|a| a.2 - a.0 * MS).collect();
                let (least, most) = (added.iter().min(), added.iter().max());
                assert!(most.unwrap() - least.unwrap() < MS / 100, "{apart}");
            }
        }
    }

    /// Nothing is given a time after it came, and the quickest is given the moment it came.
    #[test]
    fn a_time_is_the_quickest_arrival() {
        let mut times = Times::default();
        for (made, _, stamp) in run(&mut times, 0..5_000, 0, |_| (20, 90)) {
            // (The very first is sound: right at once.)
            assert_eq!(stamp, APART + (made + 20) * MS);
        }
    }

    /// The way takes 40 ms more from one moment on: followed at half a millisecond a second,
    /// both kinds together, and never by a step.
    #[test]
    fn a_longer_way_is_followed_slowly() {
        let mut times = Times::default();
        let way = |ms: i64| if ms < 10_000 { (20, 60) } else { (60, 100) };
        let all = run(&mut times, 0..120_000, 0, way);
        let added = |a: &(i64, bool, i64)| a.2 - a.0 * MS - APART;
        for two in all.windows(2) {
            // (Two arrivals are at most 20 ms apart: 0.01 ms, and one unit.)
            assert!((added(&two[1]) - added(&two[0])).abs() <= MS / 100 + 1);
        }
        assert_eq!(added(&all[0]), 20 * MS);
        assert_eq!(added(all.last().unwrap()), 60 * MS);
    }

    /// A link held up for some seconds, whose sound and pictures then come all at once, moves
    /// nothing.
    #[test]
    fn a_link_held_up_moves_nothing() {
        for held in [3_000i64, 15_000] {
            let mut times = Times::default();
            let way = |ms: i64| {
                let late = (20_000 + held - ms).max(0);
                if ms < 20_000 {
                    (20, 60)
                } else {
                    (20 + late, 60 + late)
                }
            };
            for (made, _, stamp) in run(&mut times, 0..60_000, 0, way) {
                let off = stamp - APART - (made + 20) * MS;
                assert!(off.abs() <= 5 * MS, "{held}: {made}: {off}");
            }
        }
    }

    /// The source's clock is set, an hour on or back: its times are placed anew, on or a few
    /// seconds after the moment.
    #[test]
    fn a_source_whose_clock_is_set_is_placed_anew() {
        for (jump, within) in [(3_600_000, 0), (-3_600_000, 10_000)] {
            let mut times = Times::default();
            for ms in (0..60_000).step_by(20) {
                let made = if ms < 20_000 { ms } else { ms + jump };
                let p = times.place(&W, time(made), false, at(ms + 20));
                if !(20_000..20_000 + within).contains(&ms) {
                    assert_eq!(p.stamp, APART + (ms + 20) * MS, "{jump}: {ms}");
                }
            }
        }
    }

    /// Times of the site clock followed here are left as they are and may be called site
    /// time; beside anything that isn't of it, nothing may.
    #[test]
    fn only_our_clocks_times_are_site_time() {
        let mut times = Times::default();
        let of_ours = |ms: i64, took: i64| At {
            wall: (ms + took) * MS,
            mono: (ms + took) * 1_000_000,
        };
        for ms in (0..5_000).step_by(20) {
            let p = times.place(&W, time(ms), true, of_ours(ms, 150));
            assert_eq!((p.stamp, p.site), (ms * MS, true));
        }
        let mut times = Times::default();
        for ms in (0..5_000).step_by(20) {
            let marked = times.place(&W, time(ms), true, of_ours(ms, 150));
            let plain = times.place(&W, time(ms), false, of_ours(ms, 150));
            assert!(!plain.site);
            if ms > 0 {
                assert_eq!(marked, plain, "one offset for both");
            }
        }
    }

    /// Blocks of 10.7 ms, coded in packets of 20: each packet has the time its first decoded
    /// sample had at the source.
    #[test]
    fn a_packets_time_is_counted_in_samples() {
        let mut times = PacketTimes::default();
        let (start, mut fed, mut n) = (7_000 * MS, 0i64, 0i64);
        for _ in 0..50 {
            let stamp = start + samples(fed, 48_000);
            times.fed(Some(SourceTime { stamp, clock: 3 }), 512);
            fed += 512;
            let whole = fed / 960 - n;
            for t in times.of(whole as usize) {
                let want = start + samples(n * 960 - crate::opus::LOOK_AHEAD, 48_000);
                let t = t.expect("a time");
                assert!((t.stamp - want).abs() <= 2, "{n}");
                assert_eq!(t.clock, 3);
                n += 1;
            }
        }
        assert!(n > 20);
        // A pause of 5 s: the packet begun before it goes with what follows.
        let left = fed - n * 960;
        let stamp = start + samples(fed, 48_000) + 5_000 * MS;
        times.fed(Some(SourceTime { stamp, clock: 3 }), 960);
        let t = times.of(1)[0].expect("a time");
        let want = stamp - samples(left + crate::opus::LOOK_AHEAD, 48_000);
        assert!((t.stamp - want).abs() <= 2);
        // Sound without a time has none.
        let mut none = PacketTimes::default();
        none.fed(None, 1920);
        assert_eq!(none.of(2), [None, None]);
    }

    /// Sound without a time is sent as ever; with one, its timecodes count its samples and
    /// it isn't called site time unless it is.
    #[test]
    fn sound_is_sent_with_its_time() {
        let mut count = SoundCount::default();
        assert_eq!(count.options(None, 480, 48_000), AudioOptions::default());
        let mut sent = |stamp, site| count.options(Some(Placed { stamp, site }), 480, 48_000);
        let first = sent(1_000 * MS, false);
        assert_eq!(
            (first.timestamp, first.timecode, first.own_clock),
            (Some(1_000 * MS), Some(1_000 * MS), true)
        );
        // Its stamps uneven: its timecodes are not.
        let next = sent(1_013 * MS, true);
        assert_eq!(
            (next.timestamp, next.timecode, next.own_clock),
            (Some(1_013 * MS), Some(1_010 * MS), false)
        );
        // After a gap: from its time again.
        assert_eq!(sent(2_000 * MS, false).timecode, Some(2_000 * MS));
    }
}
