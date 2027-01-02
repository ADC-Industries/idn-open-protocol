//! Pictures waiting between two threads, limited by time: the one rule of every such queue
//! on a picture's way (a sender's to each receiver, an input's to its program, an output's
//! to an input of the same process, a plugin's to its host, OMT's). A queue limited by a
//! number of pictures alone holds twice the delay at 30 pictures a second as at 60, and
//! several of them behind each other add up.
//!
//! The rule ([`make_room`]), applied as a picture comes: the oldest waiting ones go, while
//! as many as may wait do, or while the oldest has waited [`Limit::wait`]. The one that
//! comes always stays. Each that goes is counted. One already taken out (being shown, sent
//! or encoded) is never touched, and nothing is dropped only because nothing newer came: a
//! source that holds still keeps its picture.
//!
//! For pictures that stand alone only. One that others are based on (H.264, HEVC, a changed
//! region) can't go by itself: those queues go on from a whole picture.
//!
//! The time now is always given, so that tests run on pretend time.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// How long, and how many, pictures may wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    /// The longest the oldest may have waited when another comes. Zero: no limit by time.
    pub wait: Duration,
    /// Pictures at most, whatever their time (their memory): at least one.
    pub most: usize,
}

impl Limit {
    /// The time a picture may wait at one place, unless `IDN_PICTURE_WAIT_MS` says.
    pub const WAIT: Duration = Duration::from_millis(100);

    /// `most` pictures, and the machine's time ([`WAIT`](Self::WAIT), or
    /// `IDN_PICTURE_WAIT_MS`, read once).
    pub fn of(most: usize) -> Limit {
        static WAIT: OnceLock<Duration> = OnceLock::new();
        let wait = *WAIT
            .get_or_init(|| wait_from(crate::switches::value("IDN_PICTURE_WAIT_MS").as_deref()));
        Limit { wait, most }
    }

    /// Whether the oldest of `waiting` pictures, which came at `oldest`, must go for one
    /// more at `now`.
    pub fn over(&self, waiting: usize, oldest: Instant, now: Instant) -> bool {
        waiting >= self.most.max(1)
            || (!self.wait.is_zero() && now.saturating_duration_since(oldest) >= self.wait)
    }
}

/// `IDN_PICTURE_WAIT_MS`'s value as a time: 0 is no limit by time, else 20 to 5000 ms; not
/// a number: the default.
fn wait_from(value: Option<&str>) -> Duration {
    match value.and_then(|v| v.trim().parse::<u64>().ok()) {
        Some(0) => Duration::ZERO,
        Some(ms) => Duration::from_millis(ms.clamp(20, 5000)),
        None => Limit::WAIT,
    }
}

/// A queue of pictures as a state reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Waited {
    /// Pictures waiting now.
    pub waiting: usize,
    /// How long the oldest of them has waited.
    pub oldest: Duration,
    /// Pictures dropped so far to make room.
    pub dropped: u64,
}

/// How old pictures were at one place on their way, over about the last second.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Age {
    pub mean: Duration,
    pub worst: Duration,
}

/// Counts the [`Age`]s of the pictures that pass a place: a few additions a picture.
#[derive(Debug, Clone, Copy, Default)]
pub struct Ages {
    /// The second being counted: when it began, its pictures, their ages summed and the
    /// highest.
    began: Option<Instant>,
    n: u32,
    sum: Duration,
    worst: Duration,
    /// The second before it, and when that ended.
    last: Option<(Instant, Age)>,
}

impl Ages {
    /// What one figure is taken over.
    const OVER: Duration = Duration::from_secs(1);
    /// With no picture for this long there is no figure.
    const KEPT: Duration = Duration::from_secs(5);

    /// A picture `age` old passed at `now`.
    pub fn note(&mut self, now: Instant, age: Duration) {
        if self
            .began
            .is_some_and(|t| now.saturating_duration_since(t) >= Self::OVER)
        {
            *self = Ages {
                last: self.counting().map(|a| (now, a)),
                ..Ages::default()
            };
        }
        self.began.get_or_insert(now);
        self.n += 1;
        self.sum += age;
        self.worst = self.worst.max(age);
    }

    fn counting(&self) -> Option<Age> {
        (self.n > 0).then(|| Age {
            mean: self.sum / self.n,
            worst: self.worst,
        })
    }

    /// The last full second's figure, else the one being counted; `None` when no picture
    /// passed lately.
    pub fn told(&self, now: Instant) -> Option<Age> {
        let lately = |t: Instant| now.saturating_duration_since(t) < Self::KEPT;
        match self.last {
            Some((ended, age)) if lately(ended) => Some(age),
            _ => self.counting().filter(|_| self.began.is_some_and(lately)),
        }
    }
}

/// Room in `q` for one more picture at `now`, by `limit`. `came`: when an item came, for
/// one that is a picture and may go by itself (`None`: not touched). `gone` is given each
/// picture that goes, and gives back what stays in its place (its sound), if anything.
/// Returns how many went.
pub fn make_room<T>(
    q: &mut VecDeque<T>,
    limit: Limit,
    now: Instant,
    came: impl Fn(&T) -> Option<Instant>,
    mut gone: impl FnMut(T) -> Option<T>,
) -> u64 {
    let mut waiting = q.iter().filter(|x| came(x).is_some()).count();
    let mut went = 0;
    loop {
        let first = q
            .iter()
            .enumerate()
            .find_map(|(i, x)| came(x).map(|at| (i, at)));
        let Some((i, _)) = first.filter(|&(_, at)| limit.over(waiting, at, now)) else {
            return went;
        };
        let Some(old) = q.remove(i) else {
            return went;
        };
        // (What stays is no picture: one would be found again for ever.)
        if let Some(rest) = gone(old).filter(|r| came(r).is_none()) {
            q.insert(i, rest);
        }
        waiting -= 1;
        went += 1;
    }
}

/// Pictures (`T`) between two threads, and what waits in order with them (sound on its
/// own): the queue by [`make_room`]'s rule. Its lock and its wake-up are its owner's.
#[derive(Debug)]
pub struct Pictures<T> {
    /// When each picture came; `None`: no picture.
    q: VecDeque<(Option<Instant>, T)>,
    limit: Limit,
    dropped: u64,
}

impl<T> Pictures<T> {
    pub fn new(limit: Limit) -> Pictures<T> {
        Pictures {
            q: VecDeque::new(),
            limit,
            dropped: 0,
        }
    }

    /// Picture `p`, come at `now`: the ones that went for it, oldest first.
    pub fn put(&mut self, now: Instant, p: T) -> Vec<T> {
        let mut went = Vec::new();
        self.dropped += make_room(
            &mut self.q,
            self.limit,
            now,
            |x| x.0,
            |(_, old)| {
                went.push(old);
                None
            },
        );
        self.q.push_back((Some(now), p));
        went
    }

    /// Something that is no picture, in its order: never dropped by the rule.
    pub fn put_other(&mut self, x: T) {
        self.q.push_back((None, x));
    }

    /// The oldest.
    pub fn take(&mut self) -> Option<T> {
        self.q.pop_front().map(|(_, x)| x)
    }

    /// The oldest given up, picture or not (too much of any kind waits); a picture is
    /// counted.
    pub fn give_up(&mut self) -> Option<T> {
        let (came, x) = self.q.pop_front()?;
        self.dropped += u64::from(came.is_some());
        Some(x)
    }

    /// The oldest that is no picture given up (too much of what isn't one waits).
    pub fn give_up_other(&mut self) -> Option<T> {
        let i = self.q.iter().position(|(came, _)| came.is_none())?;
        self.q.remove(i).map(|(_, x)| x)
    }

    /// Everything waiting, pictures or not.
    pub fn len(&self) -> usize {
        self.q.len()
    }

    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    /// For a state.
    pub fn waited(&self, now: Instant) -> Waited {
        let mut pictures = self.q.iter().filter_map(|x| x.0);
        let first = pictures.next();
        Waited {
            waiting: usize::from(first.is_some()) + pictures.count(),
            oldest: first.map_or(Duration::ZERO, |at| now.saturating_duration_since(at)),
            dropped: self.dropped,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn all<T>(q: &mut Pictures<T>) -> Vec<T> {
        std::iter::from_fn(|| q.take()).collect()
    }

    /// The delay is the limit's at any picture rate: with nothing taken, what waits is
    /// never older than the limit when a picture comes, and the newest is always there.
    #[test]
    fn what_waits_is_bounded_by_time_at_any_rate() {
        let t = Instant::now();
        for period in [8u32, 16, 33, 200] {
            let mut q = Pictures::new(Limit {
                wait: 100 * MS,
                most: 64,
            });
            let mut went = 0;
            for n in 0..100 {
                let now = t + period * n * MS;
                went += q.put(now, n).len();
                let w = q.waited(now);
                assert!(w.oldest < 100 * MS, "{period} ms apart: {w:?}");
                assert_eq!(w.dropped, went as u64);
                assert_eq!(w.waiting + went, n as usize + 1, "none lost uncounted");
            }
            let left = all(&mut q);
            assert_eq!(left.last(), Some(&99), "the newest stays");
            assert!(left.windows(2).all(|w| w[1] == w[0] + 1), "in order");
        }
    }

    /// The number bounds the memory where pictures come in a burst; the oldest go.
    #[test]
    fn a_burst_is_bounded_by_its_number() {
        let t = Instant::now();
        let mut q = Pictures::new(Limit {
            wait: 100 * MS,
            most: 3,
        });
        let went: Vec<i32> = (0..5).flat_map(|n| q.put(t, n)).collect();
        assert_eq!(went, [0, 1]);
        assert_eq!(all(&mut q), [2, 3, 4]);
        assert_eq!(q.waited(t).dropped, 2);
    }

    /// A picture nothing newer came for stays however long it waits; one taken out is out
    /// of the rule's reach; and no limit by time leaves the number alone.
    #[test]
    fn nothing_goes_without_a_newer_one() {
        let t = Instant::now();
        let limit = Limit {
            wait: 100 * MS,
            most: 4,
        };
        let mut q = Pictures::new(limit);
        assert!(q.put(t, 0).is_empty());
        let w = q.waited(t + 10_000 * MS);
        assert_eq!((w.waiting, w.oldest, w.dropped), (1, 10_000 * MS, 0));
        assert_eq!(q.take(), Some(0));
        assert!(q.put(t + 10_000 * MS, 1).is_empty());
        let mut q = Pictures::new(Limit {
            wait: Duration::ZERO,
            ..limit
        });
        assert!(q.put(t, 0).is_empty());
        assert!(q.put(t + 10_000 * MS, 1).is_empty());
    }

    /// What isn't a picture is never dropped for one nor counted.
    #[test]
    fn what_is_no_picture_stays_in_its_order() {
        let t = Instant::now();
        let mut q = Pictures::new(Limit {
            wait: 100 * MS,
            most: 1,
        });
        q.put_other("sound 0");
        q.put(t, "picture 1");
        q.put_other("sound 2");
        assert_eq!(q.put(t + MS, "picture 3"), ["picture 1"]);
        let w = q.waited(t + 5 * MS);
        assert_eq!((w.waiting, w.oldest, w.dropped), (1, 4 * MS, 1));
        assert_eq!((q.len(), q.is_empty()), (3, false));
        // Given up because too much of any kind waits: only a picture is counted.
        assert_eq!(q.give_up(), Some("sound 0"));
        assert_eq!(q.waited(t).dropped, 1);
        assert_eq!(all(&mut q), ["sound 2", "picture 3"]);
        q.put(t, "picture 4");
        assert_eq!(q.give_up(), Some("picture 4"));
        assert_eq!(q.waited(t).dropped, 2);
        // Or only of what is no picture: the pictures stay, and none is counted.
        q.put(t, "picture 5");
        q.put_other("sound 6");
        q.put_other("sound 7");
        assert_eq!(q.give_up_other(), Some("sound 6"));
        assert_eq!(all(&mut q), ["picture 5", "sound 7"]);
        assert_eq!((q.give_up_other(), q.waited(t).dropped), (None, 2));
    }

    /// An age is the last second's mean and worst, not mixed with what was before; and with
    /// no picture there is none.
    #[test]
    fn ages_are_told_by_the_second() {
        let t = Instant::now();
        let mut a = Ages::default();
        assert_eq!(a.told(t), None);
        a.note(t, 10 * MS);
        a.note(t + 500 * MS, 30 * MS);
        let first = Age {
            mean: 20 * MS,
            worst: 30 * MS,
        };
        assert_eq!(a.told(t + 500 * MS), Some(first), "the second so far");
        a.note(t + 1000 * MS, 90 * MS);
        assert_eq!(a.told(t + 1500 * MS), Some(first), "the last full one");
        a.note(t + 2000 * MS, MS);
        let second = a.told(t + 2000 * MS).unwrap();
        assert_eq!((second.mean, second.worst), (90 * MS, 90 * MS));
        assert_eq!(a.told(t + 9000 * MS), None);
    }

    #[test]
    fn the_setting_is_a_time_within_bounds() {
        for (said, ms) in [
            (None, 100),
            (Some("250"), 250),
            (Some(" 50 "), 50),
            (Some("0"), 0),
            (Some("1"), 20),
            (Some("99999"), 5000),
            (Some("soon"), 100),
        ] {
            assert_eq!(wait_from(said), ms * MS, "{said:?}");
        }
    }
}
