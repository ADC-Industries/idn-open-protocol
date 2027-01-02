//! What the program's frames leave over for reading kept pictures from the GPU (`read_down`): the
//! frames come first. What can't be read in that isn't read, and the input keeps fewer pictures
//! instead ([`PictureStore::fewer`]). Three rules:
//! - Each frame that was on time gives reading a little of the time it left, one that was late
//!   none ([`LeftOver::may`]).
//! - What was read goes up again on the frame clock, all of a picture in the frame that shows it:
//!   where that frame has the time, by how long the last ones took; else its input shows the
//!   picture before once more ([`LeftOver::goes_up`]).
//! - Where either makes frames late nothing is read for a while, longer where it was what went
//!   up (that shows only a delay later), and twice as long each time it comes again
//!   ([`WayBack`]).
//!
//! Where delayed pictures are to be kept whole instead ([`SwitcherConfig::delays_whole`]) none of
//! the three holds: all is read and goes up at once, and what frames are late for it is counted
//! only ([`LeftOver::late_for_it`]).
//!
//! Nothing here reads a clock: the frame clock says each turn as it ends ([`LeftOver::turn`]),
//! the reading what it took ([`LeftOver::took`]).

use super::*;
use crate::way_back::WayBack;
use std::collections::VecDeque;

/// The most of a frame that reading takes unless it is set, percent
/// ([`SwitcherConfig::kept_gpu_read`]).
const PART: u32 = 25;

/// Of the time a frame left over, reading gets one part in so many at most: the pictures read go
/// up again on the frame clock some frames later, which takes about as long once more, and what
/// else the frames do changes too.
const OF_LEFT: u32 = 3;

/// How long nothing goes up for want of time in the frames before one picture does all the same:
/// one of all inputs together, they take turns. (An input that stood still for as long as the
/// frames are full would be taken for broken; and how long it takes is measured again.)
const STANDS_MOST: Duration = Duration::from_millis(500);

/// What a frame leaves over is the second least of so many frames (one that was held up by
/// something else says nothing of the next), and how long a picture takes to go up the middle one
/// of so many.
const FRAMES: usize = 8;
const UPS: usize = 5;

/// Where delayed pictures are kept whole: until when one may be begun, from now on.
const AT_LEISURE: Duration = Duration::from_secs(1);

/// The most of a frame reading takes, percent: `set` ([`SwitcherConfig::kept_gpu_read`]), else
/// `IDN_SWITCHER_KEPT_GPU_READ`'s, else [`PART`].
fn part_most(set: Option<u32>) -> u32 {
    let switch = || {
        let v = idn_common::switches::value("IDN_SWITCHER_KEPT_GPU_READ")?;
        v.trim().parse::<u32>().ok()
    };
    set.or_else(switch).unwrap_or(PART).min(100)
}

/// See the top of the file.
pub(super) struct LeftOver {
    /// The time from one frame to the next, and the most of it reading takes.
    period: Duration,
    most: Duration,
    /// [`STANDS_MOST`] in frames.
    stands_most: u32,
    /// How long all must have gone well before more is tried again, and the longest such time,
    /// in frames ([`SwitcherConfig::kept_gpu_back`]).
    back: (u32, u32),
    of: Mutex<Frames>,
    /// Told of each turn, and of an input that keeps too much.
    told: Condvar,
    /// The frame clock's alone: it never waits for this one.
    ups: Mutex<Ups>,
    /// Delayed pictures are kept whole, at the cost of the program's frames.
    whole: AtomicBool,
    /// The frames that were late for what was read or went up so far, and when the last one was.
    late: Mutex<(u64, Option<Instant>)>,
}

/// What the frames so far came to, for reading.
#[derive(Default)]
struct Frames {
    /// The turns so far.
    turns: u64,
    /// An input keeps too much: the thread is to look.
    asked: bool,
    /// What may be spent now, ns (below zero: a picture took longer than there was; the next
    /// frames make up for it), and until when in this turn.
    left: i64,
    until: Option<Instant>,
    /// What reading took since the last turn, when the last of it ended, and since when a picture
    /// is being read.
    read: Duration,
    ended: Option<Instant>,
    begun: Option<Instant>,
    /// The turns since one with something read in the turn itself or gone up, and since the last
    /// frame that was counted late though the clock's own turn was short enough (the GPU was busy).
    idle: u32,
    busy: u32,
    /// Nothing is read for so many frames more, as frames were late for it; and how many that is
    /// the next time.
    pause: u32,
    back: WayBack,
    /// Twice as long as a picture is kept at most, in frames: whether what was read could go up
    /// in time is known by then.
    seen: u32,
}

/// What goes up again in the frames.
#[derive(Default)]
struct Ups {
    /// The late frames counted at the last turn.
    late: u64,
    /// The program is composed on the GPU: pictures here go up there.
    on_gpu: bool,
    /// What each of the last frames left over beside what went up, and how long a MiB took to go
    /// up the last times, ns.
    free: VecDeque<Duration>,
    took: VecDeque<u64>,
    /// The turns since something went up.
    quiet: u32,
    /// The last pictures that were to go up didn't: their inputs are in use, but nothing the frame
    /// clock draws shows them (only the multiview, a recording).
    unspent: bool,
    /// The bytes that go up in this frame, as far as it was asked.
    going_up: usize,
    /// Of the inputs that had to wait, the one that has for longest: for how many frames, and its
    /// picture's bytes; in the last frame and in this one.
    waits: (u32, usize),
    waits_now: (u32, usize),
}

/// A time in nanoseconds (292 years at most).
fn ns(t: Duration) -> i64 {
    i64::try_from(t.as_nanos()).unwrap_or(i64::MAX)
}

/// `new` behind the others of `of`, which keeps the last `most`.
fn keep<T>(of: &mut VecDeque<T>, new: T, most: usize) {
    of.push_back(new);
    while of.len() > most {
        of.pop_front();
    }
}

/// The `n`th least of `of`, or the largest where there are fewer.
fn least<T: Copy + Ord>(of: &VecDeque<T>, n: usize) -> Option<T> {
    let mut of: Vec<T> = of.iter().copied().collect();
    of.sort_unstable();
    of.get(n).or(of.last()).copied()
}

impl Ups {
    /// Whether `bytes` go up in the time a frame leaves over beside `others`. (Not known yet how
    /// long they take: one picture does, which says it.)
    fn fit(&self, bytes: usize, others: usize) -> bool {
        let Some(took) = least(&self.took, self.took.len().saturating_sub(1) / 2) else {
            return others == 0;
        };
        let bytes = bytes as u128 + others as u128;
        let takes = Duration::from_nanos(((u128::from(took) * bytes) >> 20) as u64);
        least(&self.free, 1).is_none_or(|free| takes < free)
    }

    /// A frame is over that left `free` beside what went up again in `took`.
    fn turn(&mut self, free: Duration, took: Duration) {
        keep(&mut self.free, free, FRAMES);
        let bytes = std::mem::take(&mut self.going_up);
        if bytes > 0 || !took.is_zero() {
            self.unspent = took.is_zero();
        }
        self.quiet = match took.is_zero() {
            true => self.quiet.saturating_add(1),
            false => 0,
        };
        if bytes > 0 && !took.is_zero() {
            let took = (took.as_nanos() << 20) / bytes as u128;
            keep(&mut self.took, took as u64, UPS);
        }
        self.waits = std::mem::take(&mut self.waits_now);
    }
}

impl LeftOver {
    pub(super) fn of(cfg: &SwitcherConfig) -> LeftOver {
        let (num, den) = (cfg.fps.0.max(1), cfg.fps.1.max(1));
        let period = Duration::from_secs(1) * den / num;
        let frames = |t: Duration| {
            let n = t.as_nanos() / period.as_nanos().max(1);
            u32::try_from(n).unwrap_or(u32::MAX).max(1)
        };
        let (first, longest) = cfg.kept_gpu_back;
        let back = (frames(first), frames(longest));
        let mut of = Frames {
            busy: u32::MAX,
            ..Frames::default()
        };
        of.back.limits(back.0, back.1);
        LeftOver {
            period,
            most: period * part_most(cfg.kept_gpu_read) / 100,
            stands_most: frames(STANDS_MOST),
            back,
            of: Mutex::new(of),
            told: Condvar::new(),
            ups: Mutex::default(),
            whole: AtomicBool::new(kept_limits::delays_whole_set(cfg)),
            late: Mutex::default(),
        }
    }

    /// Delayed pictures are kept whole from now on, at the cost of the program's frames, or not.
    pub(super) fn keep_whole(&self, whole: bool) {
        if self.whole.swap(whole, Ordering::Relaxed) != whole {
            self.anew();
            self.of.lock_ok().left = 0;
        }
    }

    pub(super) fn is_whole(&self) -> bool {
        self.whole.load(Ordering::Relaxed)
    }

    /// The frames that were late for what was read from the GPU or went up there again so far, and
    /// when the last one was.
    pub(super) fn late_for_it(&self) -> (u64, Option<Instant>) {
        *self.late.lock_ok()
    }

    /// How long all must go well before more is tried again, in frames, at first and at most.
    pub(super) fn back(&self) -> (u32, u32) {
        self.back
    }

    /// The longest a picture is kept is `stay` now. What is read goes up again that much later:
    /// whether that was too much is known only then, and it is not tried again before. (Whether
    /// reading itself was is known at once.)
    pub(super) fn stays(&self, stay: Duration) {
        let n = (stay * 2)
            .as_nanos()
            .div_ceil(self.period.as_nanos().max(1));
        let n = u32::try_from(n).unwrap_or(u32::MAX).max(1);
        let mut f = self.of.lock_ok();
        f.seen = n;
        f.back.settles(n);
    }

    /// Whether nothing is read for a while, as frames were late for it.
    pub(super) fn is_paused(&self) -> bool {
        self.of.lock_ok().pause > 0
    }

    /// Nothing has to be read any more: when something has to again, it may be at once.
    pub(super) fn anew(&self) {
        let mut f = self.of.lock_ok();
        (f.pause, f.back) = (0, WayBack::default());
        f.back.limits(self.back.0, self.back.1);
    }

    /// Whether a picture of `bytes` that was read from the GPU may go up again in the frame that
    /// is made now, its input having waited for that for `waited` frames. By the frame clock. Of
    /// several inputs the one that waited longest is first.
    pub(super) fn goes_up(&self, bytes: usize, waited: u32) -> bool {
        let mut u = self.ups.lock_ok();
        if !u.on_gpu {
            return true;
        }
        let first = match waited < u.waits.0 {
            true => u.waits.1,
            false => 0,
        };
        let others = u.going_up + first;
        let long_quiet = u.quiet >= self.stands_most;
        // (Where none went up that were to, this costs the frame nothing: none has to wait, until
        // one does go up.)
        let costs_nothing = u.unspent && (u.took.is_empty() || long_quiet);
        let goes =
            self.is_whole() || costs_nothing || u.fit(bytes, others) || (others == 0 && long_quiet);
        if goes {
            u.going_up += bytes;
            if waited >= u.waits.0 {
                u.waits = (0, 0);
            }
        } else if waited >= u.waits_now.0 {
            u.waits_now = (waited + 1, bytes);
        }
        goes
    }

    /// The frame clock's turn ended at `end` after `took`; `late`: the late frames so far; `up`:
    /// how long pictures that were read took to go up again in it (`None`: the program isn't
    /// composed on the GPU).
    pub(super) fn turn(&self, end: Instant, took: Duration, late: u64, up: Option<Duration>) {
        let went_up = up.unwrap_or_default();
        let counted = {
            let mut u = self.ups.lock_ok();
            u.on_gpu = up.is_some();
            let without = took.saturating_sub(went_up);
            u.turn(self.period.saturating_sub(without), went_up);
            std::mem::replace(&mut u.late, late) != late
        };
        // (The frame clock waits for nobody: a turn while another thread has this gives nothing.)
        let mut f = match self.of.try_lock() {
            Ok(f) => f,
            Err(std::sync::TryLockError::Poisoned(f)) => f.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return,
        };
        f.turns += 1;
        if let Some(first) = self.blamed(&mut f, (end, took), counted, went_up) {
            let mut late = self.late.lock_ok();
            *late = (late.0 + 1, Some(end));
            drop(late);
            if !self.is_whole() {
                f.back.limits(first, self.back.1);
                f.back.trouble();
                f.pause = f.back.asked();
            }
        } else {
            f.back.goes_well();
            if f.pause > 0 {
                f.pause -= 1;
                if f.pause == 0 {
                    f.back.back();
                }
            }
        }
        let free = self.period.saturating_sub(took);
        f.until = Some(end + free / 2);
        let gives = match counted || f.pause > 0 {
            true => 0,
            false => ns(self.most.min(free / OF_LEFT)),
        };
        // (Not saved up: each frame has its own.)
        f.left = f.left.saturating_add(gives).min(gives);
        drop(f);
        self.told.notify_one();
    }

    /// For how many frames nothing is read at first where the turn that ended at `end` after
    /// `took` was late for what was read in it or went up again (`up`); `None`: it wasn't.
    /// `counted`: the frame was counted late.
    fn blamed(
        &self,
        f: &mut Frames,
        (end, took): (Instant, Duration),
        counted: bool,
        up: Duration,
    ) -> Option<u32> {
        // (Only what was read in the turn itself: most is in what the one before left over.)
        let into = |t: Instant| (t + took).saturating_duration_since(end);
        let read = std::mem::take(&mut f.read).min(f.ended.map_or(Duration::ZERO, into));
        let reading = f.begun.map(|from| took.saturating_sub(into(from)));
        let read = read + reading.unwrap_or_default();
        f.idle = match (read + up).is_zero() {
            true => f.idle.saturating_add(1),
            false => 0,
        };
        let (at_once, later) = (self.back.0, self.back.0.max(f.seen));
        if took > self.period {
            // On time but for that; one that took longer still was late for something else.
            let but_for = |ours: Duration| took.saturating_sub(ours) <= self.period;
            return match but_for(read) {
                true => Some(at_once),
                false => but_for(read + up).then_some(later),
            };
        }
        if !counted {
            f.busy = f.busy.saturating_add(1);
            return None;
        }
        // The GPU was busy, and what ours had of it isn't known: one such frame, or several in a
        // row, can be anything's. Again within a second is ours where a picture went up in this
        // turn or the one before, or was still being read as that began (which of the two isn't
        // known). Reading that is over by then doesn't count: that is most of it, so this is
        // nearly always about what goes up. (Where it costs no reading, those in a row count too:
        // a GPU that has too much to do for it leaves out one after the other.)
        let since = std::mem::take(&mut f.busy);
        let least = u32::from(!self.is_whole());
        (f.idle <= 1 && (least..=self.stands_most * 2).contains(&since)).then_some(later)
    }

    /// Until when a picture may be begun, where one may at `now`.
    pub(super) fn may(&self, now: Instant) -> Option<Instant> {
        if self.is_whole() {
            return Some(now + AT_LEISURE);
        }
        let f = self.of.lock_ok();
        f.until.filter(|until| f.left > 0 && now < *until)
    }

    /// A picture is read from `now` on.
    pub(super) fn begins(&self, now: Instant) {
        self.of.lock_ok().begun = Some(now);
    }

    /// A picture was read, or tried, and took that long.
    pub(super) fn took(&self, t: Duration) {
        let mut f = self.of.lock_ok();
        if !self.is_whole() {
            f.left = f.left.saturating_sub(ns(t));
        }
        f.read += t;
        f.ended = f.begun.take().map(|from| from + t);
    }

    /// An input keeps too much (its own thread says so).
    pub(super) fn ask(&self) {
        let mut f = self.of.lock_ok();
        if !std::mem::replace(&mut f.asked, true) {
            drop(f);
            self.told.notify_one();
        }
    }

    /// Waits for the frame clock's next turn (`busy`), or until an input keeps too much; `most`
    /// at most.
    pub(super) fn wait(&self, busy: bool, most: Duration) {
        let f = self.of.lock_ok();
        let turns = f.turns;
        let waits = |f: &mut Frames| !(if busy { f.turns != turns } else { f.asked });
        let woken = self.told.wait_timeout_while(f, most, waits);
        let (mut f, _) = woken.unwrap_or_else(std::sync::PoisonError::into_inner);
        f.asked = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const US: fn(u64) -> Duration = Duration::from_micros;

    /// At 50 frames a second, a quarter of a frame at most.
    fn left_over() -> LeftOver {
        LeftOver::of(&SwitcherConfig {
            fps: (50, 1),
            kept_gpu_read: Some(25),
            kept_gpu_back: (Duration::from_secs(1), Duration::from_secs(8)),
            ..Default::default()
        })
    }

    /// A picture was read for `took`, until `end`.
    fn read_until(l: &LeftOver, end: Instant, took: Duration) {
        l.begins(end - took);
        l.took(took);
    }

    /// The pictures read in `n` frames that take `frame` each, a picture taking `read`.
    fn read_in(l: &LeftOver, n: u32, frame: Duration, read: Duration) -> u32 {
        let t0 = Instant::now();
        let mut pictures = 0;
        for k in 0..n {
            let mut now = t0 + US(20_000) * k + frame;
            l.turn(now, frame, 0, Some(Duration::ZERO));
            while l.may(now).is_some() {
                l.begins(now);
                l.took(read);
                now += read;
                pictures += 1;
            }
        }
        pictures
    }

    /// Reading gets no more than its part of a frame, however long one picture takes; no more
    /// than a third of what the frames leave over; and nothing of a frame that is full.
    #[test]
    fn reading_gets_a_part_of_what_is_left_over() {
        // 5 ms a frame of 20 that take 2: a picture of 10 ms every other frame.
        let n = read_in(&left_over(), 1000, US(2_000), US(10_000));
        assert!((495..=501).contains(&n), "{n}");
        // Frames of 14 ms leave 6, of which 2.
        let n = read_in(&left_over(), 1000, US(14_000), US(10_000));
        assert!((195..=201).contains(&n), "{n}");
        assert_eq!(read_in(&left_over(), 1000, US(20_000), US(1_000)), 0);
        // None at all where that is set.
        let none = LeftOver::of(&SwitcherConfig {
            kept_gpu_read: Some(0),
            ..Default::default()
        });
        assert_eq!(read_in(&none, 100, US(1_000), US(100)), 0);
    }

    /// A late frame gives nothing. One that was late for what was read in it, or went up, stops
    /// reading until the frames have been on time for a while, a longer one where it comes again
    /// soon after; one that was late for something else stops nothing.
    #[test]
    fn a_late_frame_stops_reading_for_a_while() {
        let l = left_over();
        let t0 = Instant::now();
        let mut late = 0;
        let mut turn = |took: Duration, read: Duration| {
            late += u64::from(took > US(20_000));
            if !read.is_zero() {
                read_until(&l, t0, read);
            }
            l.turn(t0, took, late, None);
            l.may(t0).is_some()
        };
        let (none, on_time) = (Duration::ZERO, US(2_000));
        assert!(turn(on_time, none));
        assert!(!turn(US(24_000), none) && turn(on_time, none), "its own");
        assert!(!turn(US(60_000), US(6_000)) && turn(on_time, none), "more");
        // A second (50 frames), then two.
        for pause in [50, 100] {
            assert!(!turn(US(24_000), US(6_000)));
            assert!(l.is_paused());
            assert!((1..pause).all(|_| !turn(on_time, none)));
            assert!(turn(on_time, none) && !l.is_paused());
        }
        turn(US(24_000), US(6_000));
        l.anew();
        assert!(turn(on_time, none));
    }

    /// What was read before a frame began, in what the one before left over, didn't make it late;
    /// of what went on into it that part counts.
    #[test]
    fn only_what_was_read_in_the_frame_makes_it_late() {
        let l = left_over();
        let t0 = Instant::now();
        // A frame that took `took`, and 2.5 ms of reading that went `into` it.
        let late = |took: Duration, into: Duration| {
            let end = t0 + US(40_000);
            read_until(&l, end - took + into, US(2_500));
            l.turn(end, took, 0, Some(Duration::ZERO));
            let late = l.is_paused();
            l.anew();
            late
        };
        assert!(!late(US(21_500), US(0)));
        assert!(!late(US(21_500), US(1_000)));
        assert!(late(US(21_500), US(1_500)));
        // Still being read as the frame ends: since then, the last of them since before it began.
        for (since, late) in [(1_000, false), (2_000, true), (30_000, true)] {
            let l = left_over();
            l.begins(t0 - US(since));
            l.turn(t0, US(21_500), 0, Some(Duration::ZERO));
            assert_eq!(l.is_paused(), late, "{since}");
        }
    }

    /// Frames late for reading show that at once: the first pause is as long as it is set. Ones
    /// late for a picture that went up again do a delay later: it is two delays long.
    #[test]
    fn the_first_pause_is_as_long_as_its_cause_takes_to_show() {
        let (t0, six, none) = (Instant::now(), US(6_000), Duration::ZERO);
        for (read, up, pause) in [(six, none, 50), (none, six, 200), (six, six, 50)] {
            let l = left_over();
            l.stays(Duration::from_secs(2));
            read_until(&l, t0, read);
            l.turn(t0, US(24_000), 1, Some(up));
            let paused = (0..1000).position(|_| {
                let paused = l.is_paused();
                l.turn(t0, US(2_000), 1, Some(none));
                !paused
            });
            assert_eq!(paused, Some(pause), "{read:?} {up:?}");
        }
    }

    /// A turn for which reading could not be told (its thread had the lock): a late frame counted
    /// in it takes nothing from the next one.
    #[test]
    fn a_late_frame_nobody_was_told_of_stays_with_its_turn() {
        let l = left_over();
        let t0 = Instant::now();
        let held = l.of.lock_ok();
        l.turn(t0, US(24_000), 1, None);
        drop(held);
        l.turn(t0, US(2_000), 1, None);
        assert!(l.may(t0).is_some());
    }

    /// Delayed pictures kept whole: they are read and go up whatever the frames leave over, late
    /// frames pause nothing, and those that are late for it are counted, each of several in a row
    /// that the GPU was too busy for too; others aren't. Kept whole no more, the frames come first
    /// again at once.
    #[test]
    fn kept_whole_the_program_pays_and_that_is_counted() {
        let l = left_over();
        let (t0, one) = (Instant::now(), 16 << 20);
        l.keep_whole(true);
        let mut late = 0;
        let mut turn = |took: u64, up: u64, counted: bool| {
            late += u64::from(counted);
            l.turn(t0, US(took), late, Some(US(up)));
            assert!(l.may(t0).is_some() && !l.is_paused());
            assert!(l.goes_up(one, 0) && l.goes_up(one, 0));
            l.late_for_it().0
        };
        assert_eq!(turn(19_000, 14_000, false), 0);
        assert_eq!(turn(50_000, 14_000, true), 0, "late without it too");
        assert_eq!(turn(30_000, 14_000, true), 1);
        assert_eq!(turn(15_000, 7_000, true), 1, "the GPU, once");
        assert_eq!(
            (turn(15_000, 7_000, true), turn(15_000, 7_000, true)),
            (2, 3)
        );
        assert_eq!(l.late_for_it().1, Some(t0));
        read_until(&l, t0, US(900_000));
        l.keep_whole(false);
        l.turn(t0, US(2_000), 5, Some(Duration::ZERO));
        assert!(l.may(t0).is_some(), "nothing is owed");
        l.turn(t0, US(20_000), 5, Some(Duration::ZERO));
        assert!(l.may(t0).is_none());
    }

    /// Nothing is begun late in a turn, when the next frame is near.
    #[test]
    fn nothing_is_begun_shortly_before_the_next_frame() {
        let l = left_over();
        let t0 = Instant::now();
        l.turn(t0, US(4_000), 0, None);
        assert_eq!(l.may(t0 + US(7_999)), Some(t0 + US(8_000)));
        assert_eq!(l.may(t0 + US(8_000)), None);
    }

    /// A delay of 20 s, for which something is read and goes up in every frame, for two hours: a
    /// frame late for something else every 15 s, by the clock or as the GPU was busy, takes
    /// nothing from reading. The GPU busy again and again while pictures go up does.
    #[test]
    fn what_is_late_for_something_else_stops_nothing() {
        let l = left_over();
        l.stays(Duration::from_secs(20));
        let t0 = Instant::now();
        let mut late = 0;
        let mut turn = |took: Duration, counted: bool| {
            late += u64::from(counted);
            read_until(&l, t0, US(3_000));
            l.turn(t0, took, late, Some(US(3_000)));
            l.is_paused()
        };
        for k in 1..=360_000u32 {
            let paused = match k % 1_500 {
                0 => turn(US(50_000), true),
                // (One left out for the GPU, or two in a row.)
                700 | 701 => turn(US(8_000), true),
                _ => turn(US(8_000), false),
            };
            assert!(!paused, "frame {k}");
        }
        assert!(!turn(US(8_000), true));
        assert!((0..10).all(|_| !turn(US(8_000), false)));
        assert!(turn(US(8_000), true));
    }

    /// What is read right after a pause goes up again only when its delay has passed: late frames
    /// then are trouble soon after the way back still, and the pauses grow.
    #[test]
    fn late_frames_a_delay_later_are_soon_after() {
        let l = LeftOver::of(&SwitcherConfig {
            fps: (50, 1),
            kept_gpu_read: Some(25),
            ..Default::default()
        });
        l.stays(Duration::from_secs(2));
        let t0 = Instant::now();
        // An hour; each time 2 s and a frame after reading began, one late for what goes up.
        let (mut late, mut reading) = (0, 0);
        for _ in 0..180_000 {
            reading += 1;
            let trouble = reading > 101;
            late += u64::from(trouble);
            let (took, up) = if trouble { (24, 6) } else { (2, 0) };
            l.turn(t0, US(took * 1_000), late, Some(US(up * 1_000)));
            if l.is_paused() {
                reading = 0;
            }
        }
        // (10 s, 20, 40 and on up to 10 minutes.)
        assert!((8..=14).contains(&late), "{late}");
    }

    /// A picture goes up again in a frame that has the time for it, by what the last ones took and
    /// what the frames leave over; two inputs that there is time for one of take turns, and do
    /// before that is known; and where there is time for none, one goes up every half second.
    #[test]
    fn a_picture_goes_up_where_there_is_time() {
        let l = left_over();
        let (t0, one) = (Instant::now(), 16 << 20);
        l.turn(t0, US(10_000), 0, Some(Duration::ZERO));
        // Frames that leave 10 ms of 20 beside what goes up, and 7 for a picture.
        let mut waited = [0u32; 2];
        let mut went = [0u32; 2];
        for k in 0..100 {
            let before = went[0] + went[1];
            for (waited, went) in waited.iter_mut().zip(&mut went) {
                match l.goes_up(one, *waited) {
                    true => (*waited, *went) = (0, *went + 1),
                    false => *waited += 1,
                }
            }
            let n = went[0] + went[1] - before;
            assert_eq!(n, 1, "frame {k}");
            // (A frame now and then that something else holds up changes nothing.)
            let own = if k % 20 == 10 { 30_000 } else { 10_000 };
            let up = US(7_000) * n;
            l.turn(t0, US(own) + up, 0, Some(up));
        }
        assert!(went[0].abs_diff(went[1]) <= 2, "{went:?}");
        // Frames that leave 5.
        let (mut waited, mut went) = (0, 0);
        for _ in 0..110 {
            let goes = l.goes_up(one, waited);
            waited = if goes { 0 } else { waited + 1 };
            went += u32::from(goes);
            let up = US(7_000) * u32::from(goes);
            l.turn(t0, US(15_000) + up, 0, Some(up));
        }
        assert!((4..=7).contains(&went), "{went}");
        // Composed on the CPU nothing has to go up.
        l.turn(t0, US(15_000), 0, None);
        assert!(l.goes_up(one, 0));
    }

    /// Three inputs that only the multiview shows: what is to go up for them never does on the
    /// frame clock, and costs it nothing. None waits after the first frame; once pictures do go up
    /// there they are measured and take turns; and half a second after the last none waits again.
    #[test]
    fn what_never_goes_up_holds_up_none() {
        let l = left_over();
        let (t0, one) = (Instant::now(), 16 << 20);
        l.turn(t0, US(10_000), 0, Some(Duration::ZERO));
        let mut waited = [0u32; 3];
        // How many may in a frame that leaves 10 ms, each taking `ms`.
        let mut frame = |ms: u32| {
            let mut n = 0;
            for waited in &mut waited {
                let goes = l.goes_up(one, *waited);
                *waited = if goes { 0 } else { *waited + 1 };
                n += u32::from(goes);
            }
            let up = US(1_000) * (ms * n);
            l.turn(t0, US(10_000) + up, 0, Some(up));
            n
        };
        assert_eq!(frame(0), 1);
        assert!((0..100).all(|_| frame(0) == 3));
        frame(7);
        assert!((0..10).all(|_| frame(7) == 1));
        assert_eq!((0..100).position(|_| frame(0) == 3), Some(25));
        assert!((0..100).all(|_| frame(0) == 3));
    }

    /// A picture that took 50 ms to go up, as its thread was set aside meanwhile, where the others
    /// take 3: the next goes up in its frame all the same; where it was the first of all, within a
    /// second; and with no picture left to go up, reading comes back.
    #[test]
    fn one_slow_picture_stops_nothing_for_good() {
        let (t0, one) = (Instant::now(), 16 << 20);
        for known in [5, 0] {
            let l = left_over();
            l.stays(Duration::from_secs(1));
            let (mut late, mut waited) = (0, 0);
            let mut up = |ms: u32| {
                let goes = l.goes_up(one, waited);
                waited = if goes { 0 } else { waited + 1 };
                let up = US(1_000) * if goes { ms } else { 0 };
                late += u64::from(up > US(10_000));
                l.turn(t0, US(10_000) + up, late, Some(up));
                goes
            };
            up(0);
            assert!((0..known).all(|_| up(3)));
            assert!(up(50) && l.is_paused());
            let first = (0..50).position(|_| up(3)).expect("one goes up");
            assert!(first == 0 || known == 0, "{first}");
            assert!((0..20).all(|_| up(3)));
            // The 50 that were waiting are gone: nothing goes up any more.
            let back = (0..100).position(|_| {
                l.turn(t0, US(10_000), late, Some(Duration::ZERO));
                l.may(t0).is_some()
            });
            assert!(back.is_some());
        }
    }
}
