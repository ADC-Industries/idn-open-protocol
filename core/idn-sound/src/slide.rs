//! Whether a source's clock slides against this machine's.
//!
//! A source that names this machine's clock is played by its numbers. Two machines on one
//! clock differ by a little that stays the same. A machine whose clock has stopped
//! following (it runs on by its own crystal, or worse) differs by more and more, evenly,
//! second after second. Its numbers are then wrong long before they are far off.
//!
//! What can be seen is how late its blocks arrive. A network makes that jump up and come
//! back; the **least** lateness is what the way takes at least, and that stays. So the
//! least of each stretch of time is kept, and a clock slides when those of some seconds
//! lie on a straight line that goes up or down: by more than a little, and by more than
//! the lateness of single blocks jumps about ([`Slide::found`]). A step lies on no line,
//! nor does a queue that fills and empties again within
//! [`TrustSettings::slide_for_ns`]. (One that fills evenly for longer does. That can't be
//! told from a clock while it lasts.)
//!
//! There are two records: one of short stretches, which finds a fast slide within seconds,
//! and one of stretches ten times as long, for a crystal's few parts in a million.
//!
//! One thing needs no line: sound cannot arrive before it was taken. A source whose
//! blocks all do is on a clock that is ahead ([`Slide::ahead`]). And it cannot take longer
//! than the way here does: one whose blocks all do has old numbers ([`Slide::later`]).

use crate::aside::Creep;
use crate::delay::Learned;
use crate::ends::TrustSettings;
use crate::time::{Ns, SampleNo, length_ns, samples_up};

/// How many stretches are kept.
const KEPT: usize = 64;
/// How many short stretches make [`TrustSettings::slide_for_ns`], and how many tell a
/// slide at least: that time from the first to the last.
const PARTS: i64 = 6;
const LEAST: usize = PARTS as usize + 1;
/// How many times as long a long stretch is, and how many of those tell a slide at least.
const LONG: i64 = 10;
const LEAST_LONG: usize = 13;
/// How far the stretches may lie off a line and still tell where a source's sound belongs
/// and at what pace it comes, in nanoseconds: jitter does that, a step does more.
const BEND_NS: f64 = 3e6;
/// From what movement on it shows whether the numbers' jumps make it, in nanoseconds: in
/// the last few stretches, and in all that are kept.
const CLEAR_NS: f64 = 5e6;
const CLEAR_OVER_ALL_NS: f64 = 5e5;
/// By what part of a slide its first and its last step may go against it: noise does, and
/// a queue that turns there goes back by more.
const STEP_BACK: f64 = 1.0 / 20.0;
/// By how many samples a source's sound must be placed further from its numbers than before
/// to make a stretch of its own: some 10 ms. (A little more with each block does not: a
/// stretch would be no longer than a block.)
const ANOTHER: i64 = 480;

/// One stretch of time.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Point {
    /// The block that was the least late: when it arrived, how late it was (less than 0:
    /// ahead), the number after its last sample, and how far the numbers had moved against
    /// a plain count of the samples by then.
    pub at: Ns,
    pub off_ns: i64,
    pub end: SampleNo,
    pub moved: i64,
    /// How far its numbers lay ahead of where its sound was placed ([`crate::aside`]).
    pub by: i64,
    /// The one that was the latest.
    pub most_at: Ns,
    pub most_ns: i64,
    pub most_by: i64,
}

/// The least lateness of one stretch after another.
#[derive(Clone, Copy, Debug)]
struct Record {
    since: Option<Ns>,
    open: Option<Point>,
    /// The stretches that have ended, the newest last, and how many there are.
    points: [Point; KEPT],
    kept: usize,
}

impl Default for Record {
    fn default() -> Self {
        Self {
            since: None,
            open: None,
            points: [Point::default(); KEPT],
            kept: 0,
        }
    }
}

impl Record {
    /// Notes one block. Says whether a stretch has ended with it.
    fn note(&mut self, block: Point, stretch_ns: i64) -> bool {
        let since = *self.since.get_or_insert(block.at);
        let mut ended = false;
        // (Numbers that are taken another way from here on make a stretch of their own.)
        let another = |open: Point| open.by.saturating_sub(block.by).saturating_abs() >= ANOTHER;
        let another = self.open.is_some_and(another);
        if (another || block.at - since >= i128::from(stretch_ns))
            && let Some(point) = self.open.take()
        {
            self.points.copy_within(1.., 0);
            self.points[KEPT - 1] = point;
            self.kept = (self.kept + 1).min(KEPT);
            self.since = Some(block.at);
            ended = true;
        }
        let open = self.open.get_or_insert(block);
        if block.off_ns < open.off_ns {
            *open = Point {
                most_at: open.most_at,
                most_ns: open.most_ns,
                most_by: open.most_by,
                ..block
            };
        }
        if block.off_ns > open.most_ns {
            (open.most_at, open.most_ns) = (block.at, block.off_ns);
            open.most_by = block.by;
        }
        ended
    }

    /// The newest `count` stretches, or as many as there are.
    fn newest(&self, count: usize) -> &[Point] {
        &self.points[KEPT - count.min(self.kept)..]
    }

    /// The slide these stretches show, with `least` of them or more: the shortest time in
    /// which it does.
    fn found(&self, s: &TrustSettings, least: usize) -> Option<Slid> {
        (least..=self.kept).find_map(|count| {
            let points = self.newest(count);
            let line = Line::through(points)?;
            let moved = line.moved_ns.abs();
            let slides = moved >= stands_out(s, points)
                && line.per_ns.abs() * 1e9 >= s.slide_ns_per_s as f64
                && line.bend_ns <= moved / 6.0
                && line.runs_from_end_to_end(points);
            slides.then(|| Slid {
                per_s: line.per_ns.abs() * 1e9,
                before_ns: points[0].off_ns.max(0),
            })
        })
    }
}

/// By how much the least lateness must move to stand out from the jitter, in nanoseconds:
/// the setting, or half of what the blocks of a stretch differ by if that is more.
fn stands_out(s: &TrustSettings, points: &[Point]) -> f64 {
    let spread: f64 = points
        .iter()
        .map(|p| p.most_ns as f64 - p.off_ns as f64)
        .sum();
    (s.slide_least_ns.max(0) as f64).max(spread / points.len().max(1) as f64 / 2.0)
}

/// The straight way from the first of some stretches to the last.
#[derive(Clone, Copy, Debug)]
struct Line {
    from: Ns,
    from_ns: f64,
    /// How far the least lateness moved, and how far for each nanosecond.
    moved_ns: f64,
    per_ns: f64,
    /// How far the stretches between lie off it at most.
    bend_ns: f64,
}

impl Line {
    fn through(points: &[Point]) -> Option<Self> {
        let (a, b) = (points.first()?, points.last()?);
        let time = (b.at - a.at) as f64;
        if time <= 0.0 {
            return None;
        }
        let moved_ns = b.off_ns as f64 - a.off_ns as f64;
        let mut line = Self {
            from: a.at,
            from_ns: a.off_ns as f64,
            moved_ns,
            per_ns: moved_ns / time,
            bend_ns: 0.0,
        };
        line.bend_ns = points
            .iter()
            .map(|p| (p.off_ns as f64 - line.at(p.at)).abs())
            .fold(0.0, f64::max);
        Some(line)
    }

    /// Whether the first and the last step of its stretches go the way it does, or hardly
    /// against it. (Between them they do, or lie off it.)
    fn runs_from_end_to_end(&self, points: &[Point]) -> bool {
        let way = self.moved_ns.signum();
        let back = -self.moved_ns.abs() * STEP_BACK;
        let along = |step: &[Point]| (step[1].off_ns as f64 - step[0].off_ns as f64) * way >= back;
        let mut steps = points.windows(2);
        steps.next().is_none_or(along) && steps.next_back().is_none_or(along)
    }

    /// The least lateness at a time.
    fn at(&self, at: Ns) -> f64 {
        self.from_ns + (at - self.from) as f64 * self.per_ns
    }
}

/// A slide that was found.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Slid {
    /// How fast it is, in nanoseconds a second, either way.
    pub per_s: f64,
    /// The least lateness as it began, in nanoseconds (never less than 0): what the way
    /// here takes, as far as is known.
    pub before_ns: i64,
}

/// Where a source's sound belongs by its arrivals, from what was seen of it last.
pub(crate) struct Seen {
    pub points: Vec<Point>,
    line: Line,
    /// The numbers were moved against the count of the samples, and that alone is what
    /// slid: its sound comes at the right pace, and it is the count that tells its place.
    pub by_count: bool,
}

impl Seen {
    /// Notes how late the latest blocks were against the earliest, for a source whose way
    /// here takes `way_ns` at least.
    pub(crate) fn teach(&self, learned: &mut Learned, way_ns: i64) {
        for p in &self.points {
            let late = (p.most_ns as f64 - self.line.at(p.most_at)).max(0.0) as i64;
            learned.note(late.saturating_add(way_ns), p.most_at);
        }
    }
}

/// The numbers of a block.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Numbers {
    pub first: SampleNo,
    pub len: i64,
    /// How far they lie ahead of where its sound is placed.
    pub by: i64,
}

/// See the module's text.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Slide {
    /// The number the next block has if nothing jumps, and all jumps so far added up.
    next: Option<SampleNo>,
    moved: i64,
    short: Record,
    long: Record,
    /// Whether a stretch of either has just ended.
    ended: (bool, bool),
}

/// The length of a short stretch, in nanoseconds.
fn stretch_ns(s: &TrustSettings) -> i64 {
    (s.slide_for_ns / PARTS).max(10_000_000)
}

impl Slide {
    /// Notes a block that was `off_ns` old as it arrived at `now`; `block`: its numbers,
    /// where it has any.
    pub(crate) fn note(&mut self, s: &TrustSettings, off_ns: i64, now: Ns, block: Option<Numbers>) {
        if self.short.since.is_some_and(|since| now < since) {
            // This machine's own time was set back: nothing before compares.
            *self = Self::default();
        }
        let (mut end, mut by) = (0, 0);
        if let Some(block) = block {
            if let Some(next) = self.next {
                self.moved = self.moved.saturating_add(block.first.saturating_sub(next));
            }
            end = block.first.saturating_add(block.len);
            by = block.by;
            self.next = Some(end);
        }
        let point = Point {
            at: now,
            off_ns,
            end,
            moved: self.moved,
            by,
            most_at: now,
            most_ns: off_ns,
            most_by: by,
        };
        let stretch = stretch_ns(s);
        self.ended = (
            self.short.note(point, stretch),
            self.long.note(point, stretch.saturating_mul(LONG)),
        );
    }

    /// The source was found [`Slide::steady`]: what came before that time says nothing of
    /// how its clock runs now.
    pub(crate) fn stood(&mut self, s: &TrustSettings, slid: Option<Slid>, now: Ns) {
        let since = now - self.steady_for_ns(s, slid) as Ns;
        for record in [&mut self.short, &mut self.long] {
            let points = record.newest(KEPT);
            record.kept = points.iter().rev().take_while(|p| p.at >= since).count();
        }
    }

    /// Whether the last block ended a short stretch: from one to the next nothing here
    /// changes.
    pub(crate) fn ended(&self) -> bool {
        self.ended.0
    }

    /// How far the numbers have moved against a plain count of the samples.
    pub(crate) fn moved(&self) -> i64 {
        self.moved
    }

    /// The slide that shows as of the last block, if one does.
    pub(crate) fn found(&self, s: &TrustSettings) -> Option<Slid> {
        if s.slide_ns_per_s <= 0 {
            return None;
        }
        let short = || self.short.found(s, LEAST);
        let long = || self.long.found(s, LEAST_LONG);
        (self.ended.0.then(short).flatten()).or_else(|| self.ended.1.then(long).flatten())
    }

    /// Whether all sound of the last [`TrustSettings::slide_for_ns`] arrived before it was
    /// taken, by its numbers.
    pub(crate) fn ahead(&self, s: &TrustSettings) -> bool {
        s.ahead_most_ns > 0
            && self.ended.0
            && self.short.kept >= LEAST
            && (self.short.newest(LEAST).iter()).all(|p| p.off_ns < -s.ahead_most_ns)
    }

    /// The stretches that are kept, the newest last.
    pub(crate) fn stretches(&self) -> &[Point] {
        self.short.newest(KEPT)
    }

    /// Whether all sound of the last [`TrustSettings::least_late_for_ns`] was more than
    /// `most_ns` late (0: it may be as late as it likes).
    pub(crate) fn later(&self, s: &TrustSettings, most_ns: i64) -> bool {
        let for_ns = s.least_late_for_ns;
        let stretch = stretch_ns(s);
        let count = for_ns.max(0) / stretch;
        let count = (count + i64::from(count * stretch < for_ns)).clamp(1, KEPT as i64);
        most_ns > 0
            && self.ended.0
            && self.short.kept >= count as usize
            && (self.short.newest(count as usize).iter()).all(|p| p.off_ns > most_ns)
    }

    /// The least lateness of the last [`TrustSettings::slide_for_ns`], in nanoseconds.
    pub(crate) fn least_ns(&self) -> Option<i64> {
        let points = self.short.newest(LEAST).iter().chain(&self.short.open);
        points.map(|p| p.off_ns).min()
    }

    /// Whether the source's time stands still again, and is right as far as that can be
    /// told: the least lateness has not moved for [`TrustSettings::right_for_ns`] (longer
    /// after a slow slide: as long as that one took to show), it is not ahead, it is
    /// `back_ns` at most (0: any), and after a slide it is back at what it was before (or
    /// less).
    pub(crate) fn steady(&self, s: &TrustSettings, slid: Option<Slid>, back_ns: i64) -> bool {
        let near = |least: i64| back_ns <= 0 || least <= back_ns;
        if s.slide_ns_per_s <= 0 {
            // (Not looked for.)
            let last = self.short.newest(1).first();
            return !self.ahead(s) && last.is_none_or(|p| near(p.off_ns));
        }
        let stretch = stretch_ns(s);
        let short = self.short.newest(KEPT);
        if short.is_empty() {
            return slid.is_none();
        }
        let out = stands_out(s, short);
        let time = self.steady_for_ns(s, slid);
        let (record, stretch) = if time <= (KEPT as i64 - 4) as f64 * stretch as f64 {
            (&self.short, stretch)
        } else {
            (&self.long, stretch.saturating_mul(LONG))
        };
        // (One less at each end: the source may have become right within them.)
        let wanted = ((time / stretch as f64) as usize)
            .saturating_sub(2)
            .clamp(4, KEPT);
        let points = record.newest(wanted);
        if points.len() < wanted && slid.is_some() {
            return false;
        }
        if points.len() < 4 {
            return slid.is_none() && points.iter().all(|p| near(p.off_ns));
        }
        // The least of each quarter: one stretch may have had none but late sound.
        let (mut low, mut high) = (f64::INFINITY, f64::NEG_INFINITY);
        for part in points.chunks(points.len().div_ceil(4)) {
            let least = part.iter().map(|p| p.off_ns).min().unwrap_or(0) as f64;
            (low, high) = (low.min(least), high.max(least));
        }
        high - low <= out / 4.0
            && (s.ahead_most_ns <= 0 || low >= -(s.ahead_most_ns as f64) * 0.75)
            && near(low as i64)
            && slid.is_none_or(|slid| low <= slid.before_ns as f64 + out)
    }

    /// For how long the least lateness must not have moved for that, in nanoseconds.
    fn steady_for_ns(&self, s: &TrustSettings, slid: Option<Slid>) -> f64 {
        let right_for = s.right_for_ns.max(0) as f64;
        slid.map_or(right_for, |slid| {
            let out = stands_out(s, self.short.newest(KEPT));
            right_for.max(out / slid.per_s.max(1.0) * 1e9)
        })
    }

    /// Where the source's sound belongs by its arrivals, from the last seconds. `None`:
    /// too little was seen since it began or its clock was set, or that lies on no line.
    pub(crate) fn seen(&self, rate: u32) -> Option<Seen> {
        if self.short.kept < LEAST {
            return None;
        }
        let points = self.short.newest(LEAST);
        let line = Line::through(points)?;
        if line.bend_ns > (line.moved_ns.abs() / 4.0).max(BEND_NS) {
            return None;
        }
        // The numbers were moved by as much as the blocks got older, or newer: then the
        // samples themselves came evenly. (A slow slide shows that over a longer time.)
        let by_count = [
            (points, CLEAR_NS),
            (self.short.newest(KEPT), CLEAR_OVER_ALL_NS),
            (self.long.newest(KEPT), CLEAR_OVER_ALL_NS),
        ]
        .iter()
        .find_map(|(over, clear)| {
            let (a, b) = (over.first()?, over.last()?);
            let off = b.off_ns as f64 - a.off_ns as f64;
            let moved = length_ns(b.moved.saturating_sub(a.moved), rate) as f64;
            (off.abs() >= *clear).then(|| (off + moved).abs() < off.abs() / 2.0)
        });
        Some(Seen {
            points: points.to_vec(),
            line,
            by_count: by_count.unwrap_or(false),
        })
    }
}

/// The place of a source's blocks by the count of their samples: where its sound goes on
/// though its numbers move, evenly ([`Seen::by_count`]) or in a step (its clock was set).
/// Sound that was lost on the way, and time in which nothing was sent, is counted in.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ByCount {
    next: SampleNo,
    /// How far the numbers lie ahead of the count.
    pub ahead: i64,
    /// By how many samples the numbers must jump at least to be moved against the count.
    least: i64,
    /// The last jump ahead that was taken for lost sound, for as long as it may still show
    /// that it was not.
    lost: Option<Lost>,
}

/// A jump ahead taken for lost sound.
#[derive(Clone, Copy, Debug)]
struct Lost {
    /// By how many samples, and up to which number of the source it is looked at.
    jump: i64,
    until: SampleNo,
    /// How early a block may be with it counted in, in nanoseconds.
    early_ns: i64,
}

/// How a jump of a source's numbers is told from time that passed ([`ByCount::place`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Telling {
    /// From how much on a jump may hide a pause as well, in nanoseconds (0: none does).
    pub pause_ns: i64,
    /// How much sooner than any before a block may come after lost sound, in nanoseconds,
    /// and for how long the blocks after a jump are looked at for that. (0: only half of what
    /// was lost counts, at the jump alone.)
    pub early_ns: i64,
    pub for_ns: i64,
}

impl Telling {
    /// `settled`: it is known how soon blocks come at the soonest.
    pub(crate) fn of(s: &TrustSettings, settled: bool) -> Self {
        Self {
            pause_ns: s.step_least_ns,
            early_ns: if settled { s.back_least_ns.max(0) } else { 0 },
            for_ns: s.step_for_ns.max(0),
        }
    }
}

impl ByCount {
    /// From the block that begins with number `first` on.
    pub(crate) fn new(first: SampleNo, ahead: i64, least: i64) -> Self {
        Self {
            next: first,
            ahead,
            least: least.max(1),
            lost: None,
        }
    }

    /// The number the next block has if nothing jumps.
    pub(crate) fn next(&self) -> SampleNo {
        self.next
    }

    /// The count after the last block.
    pub(crate) fn end(&self) -> SampleNo {
        self.next.saturating_sub(self.ahead)
    }

    /// The count at the first sample of a block. `creep`: the jumps of the numbers until
    /// now, of a source that has numbers of its own: where those don't jump about, small
    /// steps are moved against the count too. `late` says how late a block that ended with
    /// a count would be now, in nanoseconds (less than 0: it is not due yet). One that is
    /// late by [`Telling::pause_ns`] or more after a jump as large: the source paused as well.
    ///
    /// Sound that was lost took its time, so with it counted in no block comes sooner than
    /// blocks ever did. One block alone doesn't tell: on an uneven way it may be late by as
    /// much as the numbers jumped. So the blocks after it are looked at too, and the first
    /// that comes too soon shows that the numbers were moved. (Not where they jump about: a
    /// block then seems early by that alone.)
    pub(crate) fn place(
        &mut self,
        block: Numbers,
        rate: u32,
        telling: Telling,
        creep: Option<&mut Creep>,
        late: impl Fn(SampleNo) -> Option<i64>,
    ) -> SampleNo {
        let jump = block.first.saturating_sub(self.next);
        let end = block.first.saturating_add(block.len);
        let mut least = self.least;
        let mut calm = false;
        if let Some(creep) = creep {
            if jump < 0 && jump.saturating_neg() >= (block.len / 2).max(1) {
                let set = self.ahead.saturating_add(jump);
                let half = length_ns(block.len, rate) / 2;
                if late(end.saturating_sub(set)).is_some_and(|late| late < -half) {
                    // Too soon to be the next: it comes after those that follow it, or a
                    // second time, and goes where it belongs.
                    return block.first.saturating_sub(self.ahead);
                }
            }
            creep.note(jump, block.len);
            calm = creep.calm();
            if creep.creeps() {
                least = 1;
            } else if calm {
                least = least.min(creep.least);
            }
        }
        self.next = end;
        let pause_ns = telling.pause_ns;
        let looks = calm && telling.early_ns > 0;
        if jump != 0 && jump.saturating_abs() >= least {
            // Lost sound is whole blocks, and took its time: the block is not too early
            // with it counted in.
            let size = length_ns(jump.saturating_abs(), rate);
            let mut early_ns = size / 2;
            if pause_ns > 0 {
                early_ns = early_ns.min(pause_ns / 2);
            }
            if looks {
                early_ns = early_ns.min(telling.early_ns);
            }
            // (Numbers that slide ahead do so by less than half a block at a time.)
            let may_be = jump > 0 && (self.least > 1 || jump >= block.len / 2);
            let lost = may_be
                && late(self.next.saturating_sub(self.ahead)).is_some_and(|late| late >= -early_ns);
            self.lost = (lost && looks).then(|| Lost {
                jump,
                until: end.saturating_add(samples_up(telling.for_ns, rate)),
                early_ns,
            });
            if !lost {
                self.ahead = self.ahead.saturating_add(jump);
                let over = late(self.next.saturating_sub(self.ahead)).unwrap_or(0);
                if pause_ns > 0 && size >= pause_ns && over >= pause_ns {
                    self.ahead = self.ahead.saturating_sub(samples_up(over, rate));
                }
            }
        } else if let Some(lost) = self.lost {
            // (Sooner by more than the jump explains is something else.)
            let most = length_ns(lost.jump, rate).saturating_add(lost.early_ns);
            let too_soon = |late: i64| late < -lost.early_ns && late >= -most;
            if !looks || end >= lost.until {
                self.lost = None;
            } else if late(end.saturating_sub(self.ahead)).is_some_and(too_soon) {
                self.ahead = self.ahead.saturating_add(lost.jump);
                self.lost = None;
            }
        }
        block.first.saturating_sub(self.ahead)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_sound_bench::rng::Rng;

    const RATE: u32 = 48_000;
    const LEN: i64 = 240;
    const MS: f64 = 1e6;
    const TELLING: Telling = Telling {
        pause_ns: 20_000_000,
        early_ns: 1_000_000,
        for_ns: 500_000_000,
    };

    fn numbers(first: SampleNo) -> Numbers {
        Numbers {
            first,
            len: LEN,
            by: 0,
        }
    }

    /// Blocks of 5 ms for `seconds`, each arriving in order and `late(t, rng)` after its
    /// numbers say it was whole. Gives when the first slide was found, in seconds, and the
    /// record.
    fn run(seconds: i64, late: impl Fn(f64, &mut Rng) -> f64) -> (Option<f64>, Slide) {
        let s = TrustSettings::default();
        let mut slide = Slide::default();
        let mut rng = Rng::new(5);
        let (mut now, mut found) = (0, None);
        for i in 0..seconds * 200 {
            let t = i as f64 / 200.0;
            let whole = i128::from(i) * 5_000_000;
            now = (whole + late(t, &mut rng) as i128).max(now);
            slide.note(&s, (now - whole) as i64, now, Some(numbers(i * LEN)));
            if found.is_none() && (slide.found(&s).is_some() || slide.ahead(&s)) {
                found = Some(t);
            }
        }
        (found, slide)
    }

    /// Slides from a crystal's to a broken clock's, either way, on a network that jitters
    /// by half a millisecond: found within seconds, or once they are a millisecond off.
    #[test]
    fn an_even_slide_is_found_at_every_pace() {
        // (Milliseconds a second, and within how many seconds after its start.)
        for (pace, within) in [(10.0, 5.0), (2.0, 5.0), (0.1, 20.0), (0.02, 80.0)] {
            for way in [1.0, -1.0] {
                let (found, _) = run(120, |t, rng| {
                    let slid = (t - 10.0).max(0.0) * pace * way;
                    (3.0 + slid + rng.unit() * 0.5) * MS
                });
                let found = found.expect("found") - 10.0;
                assert!((0.0..within).contains(&found), "{pace} {way}: {found} s");
            }
        }
    }

    /// Jitter of 30 ms with a stall now and then, a way that takes longer for a while or
    /// for good, and a queue that fills and empties again within three seconds: no slide in
    /// ten minutes. A queue that takes longer looks like one while it fills.
    #[test]
    fn a_network_is_no_slide() {
        let stall = |t: f64| (100.0 - t.rem_euclid(7.3) * 1_000.0).max(0.0);
        let (found, _) = run(600, |t, rng| (stall(t) + rng.unit() * 30.0) * MS);
        assert_eq!(found, None, "jitter and stalls");
        let (found, _) = run(600, |t, rng| {
            let longer = if t.rem_euclid(20.0) > 14.0 { 8.0 } else { 0.0 };
            (1.0 + longer + rng.unit()) * MS
        });
        assert_eq!(found, None, "a longer way");
        let (found, _) = run(600, |t, rng| {
            let queue = (t.rem_euclid(5.0) - 2.5).abs() * 10.0;
            (1.0 + queue + rng.unit()) * MS
        });
        assert_eq!(found, None, "a queue");
        let (found, _) = run(30, |t, rng| {
            (1.0 + (t - 10.0).clamp(0.0, 5.0) * 10.0 + rng.unit()) * MS
        });
        assert!(found.is_some_and(|t| t < 14.0), "it fills for five");
    }

    /// A source that slid for long and has stood still for ten seconds since: what is kept of
    /// the slide does not make it one again, however long it is looked at.
    #[test]
    fn a_slide_that_is_over_is_not_found_again() {
        let s = TrustSettings::default();
        let (mut slide, mut rng, mut now) = (Slide::default(), Rng::new(5), 0);
        for i in 0..190 * 200 {
            let t = i as f64 / 200.0;
            let off = ((100.0 - t).max(0.0) * 6.0 + rng.unit() * 10.0) * MS;
            let whole = i128::from(i) * 5_000_000;
            now = (whole + off as i128).max(now);
            slide.note(&s, (now - whole) as i64, now, Some(numbers(i * LEN)));
            if i == 111 * 200 {
                assert!(slide.steady(&s, None, 0));
                slide.stood(&s, None, now);
            }
            if i > 111 * 200 {
                assert!(slide.found(&s).is_none(), "at {t} s");
            }
        }
    }

    /// Sound that arrives before it was taken: found though it does not move. Within what
    /// two machines on one clock may differ by, it is not.
    #[test]
    fn sound_from_ahead_of_its_time_is_found() {
        let (found, slide) = run(20, |_, rng| (-4.0 + rng.unit() * 0.5) * MS);
        assert!(found.is_some_and(|t| t < 5.0), "{found:?}");
        assert!(!slide.steady(&TrustSettings::default(), None, 0));
        let (found, slide) = run(20, |_, rng| (-1.0 + rng.unit() * 0.5) * MS);
        assert_eq!(found, None);
        assert!(slide.steady(&TrustSettings::default(), None, 0));
    }

    /// A slide that has stopped is no reason to believe the source while its time is still
    /// off by what it slid; once that is made good, it is steady after ten seconds.
    #[test]
    fn a_slide_that_stops_is_right_only_where_it_began() {
        let s = TrustSettings::default();
        let slid = Slid {
            per_s: 1e6,
            before_ns: 3_000_000,
        };
        let there = |back: f64| {
            move |t: f64, rng: &mut Rng| {
                let off = match t {
                    ..20.0 => t,
                    ..40.0 => 20.0,
                    _ => back,
                };
                (3.0 + off + rng.unit() * 0.5) * MS
            }
        };
        assert!(
            !run(12, there(0.0)).1.steady(&s, Some(slid), 0),
            "it slides"
        );
        assert!(!run(39, there(0.0)).1.steady(&s, Some(slid), 0), "off");
        assert!(!run(43, there(0.0)).1.steady(&s, Some(slid), 0), "too soon");
        assert!(run(52, there(0.0)).1.steady(&s, Some(slid), 0), "right");
        assert!(
            !run(52, there(10.0)).1.steady(&s, Some(slid), 0),
            "half way"
        );
    }

    /// Sound that is all later than the way here can take is found once it has lasted, not
    /// before and not where some of it comes sooner; and it is right again only well inside.
    #[test]
    fn sound_later_than_its_way_is_found() {
        let s = TrustSettings::default();
        let late = |_: f64, rng: &mut Rng| (20.0 + rng.unit()) * MS;
        assert!(!run(3, late).1.later(&s, 10_000_000), "too soon");
        // (Asked at the block that ends a stretch.)
        let asked = |most_ns: i64, seconds: i64, way: &dyn Fn(f64, &mut Rng) -> f64| {
            let (mut slide, mut rng, mut found) = (Slide::default(), Rng::new(5), false);
            for i in 0..seconds * 200 {
                let whole = i128::from(i) * 5_000_000;
                let late = way(i as f64 / 200.0, &mut rng) as i64;
                let now = whole + i128::from(late);
                slide.note(&s, late, now, Some(numbers(i * LEN)));
                found |= slide.later(&s, most_ns);
            }
            found
        };
        assert!(asked(10_000_000, 6, &late));
        assert!(!asked(10_000_000, 3, &late), "too soon");
        assert!(!asked(30_000_000, 60, &late), "the way may take that long");
        assert!(!asked(0, 60, &late), "not looked for");
        let now_and_then = |t: f64, rng: &mut Rng| {
            let sooner = t.rem_euclid(3.0) < 0.01;
            (if sooner { 2.0 } else { 20.0 } + rng.unit()) * MS
        };
        assert!(!asked(10_000_000, 60, &now_and_then));
        let (_, slide) = run(20, late);
        assert!(slide.steady(&s, None, 0));
        assert!(slide.steady(&s, None, 30_000_000));
        assert!(!slide.steady(&s, None, 10_000_000));
    }

    /// Numbers that move against the count of the samples, and sound that is lost on the
    /// way: the first counts for nothing, the second does.
    #[test]
    fn the_count_goes_on_where_the_numbers_do_not() {
        let mut count = ByCount::new(1_000, 40, 0);
        let mut place = |first: SampleNo, due: SampleNo| {
            // (On time where the block ends at `due` by the count.)
            count.place(numbers(first), RATE, TELLING, None, |end| {
                Some(length_ns(due - end, RATE))
            })
        };
        assert_eq!(place(1_000, 1_200), 960);
        assert_eq!(place(1_238, 1_440), 1_200);
        assert_eq!(place(1_482, 1_680), 1_440);
        // A block is lost, and the next comes when it should.
        let first = 1_482 + 2 * LEN;
        assert_eq!(place(first, 2_160), 1_920);
        // The same jump, but the block follows at once.
        let first = first + 2 * LEN;
        assert_eq!(place(first, 2_400), 2_160);
        // Far, and it follows at once too: the clock was set.
        let first = first + 48_000;
        assert_eq!(place(first, 2_640), 2_400);
        // Set back by as much, and half a second of nothing before it.
        let first = first + LEN - 48_000;
        assert_eq!(place(first, 2_880 + 24_000), 2_640 + 24_000);
    }

    /// Numbers that jump about by less than counts are taken as they are.
    #[test]
    fn a_small_jump_is_no_set_clock() {
        let mut count = ByCount::new(0, 0, 960);
        let mut place = |first: SampleNo, due: SampleNo| {
            count.place(numbers(first), RATE, TELLING, None, |end| {
                Some(length_ns(due - end, RATE))
            })
        };
        assert_eq!(place(0, 240), 0);
        assert_eq!(place(340, 480), 340);
        assert_eq!(place(480, 720), 480);
        assert_eq!(place(720 + 960, 960), 720);
    }

    /// Where numbers go on without a jump, a small one is meant: the count goes on through a
    /// step of 2 ms back and one of 1 ms ahead. A block that comes after the one that follows
    /// it is no step.
    #[test]
    fn a_small_step_of_numbers_that_go_on_is_moved_against_the_count() {
        let mut count = ByCount::new(0, 0, 960);
        let mut creep = Creep::default();
        let mut place = |first: SampleNo, due: SampleNo| {
            creep.begin(Ns::from(length_ns(due, RATE)), 500_000_000, 48);
            count.place(numbers(first), RATE, TELLING, Some(&mut creep), |end| {
                Some(length_ns(due - end, RATE))
            })
        };
        for i in 0..300 {
            let moved = match i {
                ..200 => 0,
                200..250 => -96,
                _ => -48,
            };
            assert_eq!(place(i * LEN + moved, (i + 1) * LEN), i * LEN, "block {i}");
        }
        let due = 302 * LEN;
        assert_eq!(place(301 * LEN - 48, due), 301 * LEN);
        assert_eq!(place(300 * LEN - 48, due), 300 * LEN, "out of turn");
        assert_eq!(place(302 * LEN - 48, due + LEN), 302 * LEN);
    }

    /// The numbers jump ahead by 10 ms before a block that is as late as that by its way
    /// here, so it looks as if sound was lost. The next that comes sooner shows that none
    /// was, and the sound goes on where it would have. Where two blocks were lost none comes
    /// sooner, and it stays.
    #[test]
    fn a_jump_that_looked_like_lost_sound_is_put_right() {
        for lost in [true, false] {
            let mut count = ByCount::new(0, 0, 960);
            let mut creep = Creep::default();
            // (How late block `i` is on its way, in samples.)
            let way = |i: i64| if i % 10 == 0 { 480 } else { 160 };
            let mut now = 0;
            for i in 0..400 {
                let moved = if i >= 200 { 480 } else { 0 };
                let passed = if lost { moved } else { 0 };
                // (In order: held up by the one before it too.)
                now = now.max((i + 1) * LEN + passed + way(i));
                creep.begin(Ns::from(length_ns(now, RATE)), 500_000_000, 48);
                let block = numbers(i * LEN + moved);
                let at = count.place(block, RATE, TELLING, Some(&mut creep), |end| {
                    Some(length_ns(now - end, RATE))
                });
                let right = i * LEN + if lost || i == 200 { moved } else { 0 };
                assert_eq!(at, right, "block {i}, lost: {lost}");
            }
        }
    }
}
