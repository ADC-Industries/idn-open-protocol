//! An input's pictures ([`PictureStore`]): one short list for each input, each picture with the
//! time it is due to be shown. What gives that time on arrival is not here (the frame
//! synchroniser, the rule for other rates, the input's own delay), and none of it shows a
//! picture: the store is asked, "the newest picture due at or before this moment" ([`at`]).
//! The frame clock asks for its frame's due time ([`pick`]); a delay input, for that much
//! before it.
//!
//! In the order they are due, the list is in three stretches:
//! - those that were shown before the one shown now, kept only while delay inputs ask for
//!   them, and of those only the ones a frame will show;
//! - the one shown now. It stays until another is due, however long that takes: a stopped
//!   source's last picture, a still's only one;
//! - those not due yet.
//!
//! Nothing here reads a clock: every moment is given.
//!
//! [`at`]: PictureStore::at
//! [`pick`]: PictureStore::pick

use super::*;
use crate::way_back::WayBack;
use std::collections::VecDeque;

/// Pictures that may wait to be shown at most, per input (2.5 s at 120 a second). (Those kept
/// for delay inputs aren't counted: as many as the longest delay needs.)
pub(super) const HELD_MOST: usize = 300;

/// Frames the frame clock may be behind the pictures that come before what is kept for delay
/// inputs goes by the pictures: with the clock held up it would grow without end.
const BEHIND_MOST: u32 = 4;

/// Pictures let go, for whoever drops them: freeing a large one takes a moment, not to be
/// spent under the store's lock or on the frame clock's thread.
pub(super) type Gone = Vec<Arc<Frame>>;

/// Of a picture made of others (a scene's, a virtual shot's, a preset input's): the times of
/// those, as their sources stamp them (100 ns), by the input whose they are. What a sound is
/// placed by that goes with one of them.
pub(super) type Inside = BTreeMap<u32, i64>;

/// A picture for the store. (No `frame`: from then on the input shows nothing.)
pub(super) struct New {
    /// When it came: its input's delay is counted from here. After now: made ahead, for the
    /// frame due then.
    pub(super) came: Instant,
    /// When it was ready to be shown (its filters had run).
    pub(super) there: Instant,
    /// Due then, whatever its input's delay (which is counted in): what the frame
    /// synchroniser or the rule for other rates gave it.
    pub(super) not_before: Option<Instant>,
    /// As shown (through its filters), and as it came.
    pub(super) frame: Option<Arc<Frame>>,
    pub(super) raw: Option<Arc<Frame>>,
    /// Its time, as its source stamps it (100 ns).
    pub(super) ts: Option<i64>,
    /// How long the frame synchroniser holds it beyond its input's delay, µs.
    pub(super) wait_us: u32,
    /// Made for one frame: the time between frames. Its input's delay counts in whole ones
    /// then, so that it is due halfway between two frames still.
    pub(super) framed: Option<Duration>,
    /// The times of the pictures it is made of, if it is.
    pub(super) inside: Option<Arc<Inside>>,
}

impl New {
    /// One made for the frame due at `due`, the next one `period` after it: due half a frame
    /// before that, as the frame synchroniser places pictures. When a frame is due is known
    /// only as it comes (the site's clock and this machine's differ a little): one due at the
    /// moment reckoned ahead would be a frame late whenever that was a moment too late.
    pub(super) fn for_frame(
        frame: Option<Arc<Frame>>,
        raw: Option<Arc<Frame>>,
        (due, period): (Instant, Duration),
    ) -> New {
        let at = due.checked_sub(period / 2).unwrap_or(due);
        New {
            framed: Some(period),
            ..New::plain(frame, raw, at)
        }
    }

    /// One without a time, for the moment `at`.
    pub(super) fn plain(frame: Option<Arc<Frame>>, raw: Option<Arc<Frame>>, at: Instant) -> New {
        New {
            came: at,
            there: at,
            not_before: None,
            frame,
            raw,
            ts: None,
            wait_us: 0,
            framed: None,
            inside: None,
        }
    }

    /// When it is due, its input's delay being `hold` now.
    fn due(&self, hold: Duration) -> Instant {
        let hold = self
            .framed
            .map_or(hold, |period| whole_frames(hold, period));
        self.not_before.unwrap_or(self.came + hold)
    }

    /// Its time as it is shown at `t`, its input's delay being `hold`: that much later too (the
    /// sound is placed by the picture shown as by one that came then).
    fn time_at(&self, t: Instant, hold: Duration) -> Option<i64> {
        let waited = stamped_wait(t.saturating_duration_since(self.came), hold);
        self.ts.map(|ts| ts + waited.as_micros() as i64 * 10)
    }
}

/// `by` as the nearest whole number of frames, `period` apart.
pub(super) fn whole_frames(by: Duration, period: Duration) -> Duration {
    let period = period.as_nanos().max(1);
    let n = (by.as_nanos() + period / 2) / period;
    Duration::from_nanos((n * period) as u64)
}

/// One not due yet.
struct Waiting {
    seq: u64,
    new: New,
    /// The picture shown drawn again for a moment (a filter that moves): since when the
    /// picture it is drawn from has been shown.
    again: Option<Instant>,
}

/// The one shown.
struct Shown {
    seq: u64,
    /// Since when, and since when what it is drawn from.
    since: Instant,
    raw_since: Instant,
    frame: Option<Arc<Frame>>,
    raw: Option<Arc<Frame>>,
    inside: Option<Arc<Inside>>,
}

/// One shown before that.
struct Past {
    seq: u64,
    since: Instant,
    frame: Option<Arc<Frame>>,
}

/// The answer to "which picture is due at that moment".
pub(super) struct Due {
    pub(super) seq: u64,
    /// `None`: the input showed nothing then.
    pub(super) frame: Option<Arc<Frame>>,
    /// As it came (not of one shown earlier: only what was shown of those is kept).
    pub(super) raw: Option<Arc<Frame>>,
    /// Since when it is shown, and what it is drawn from.
    pub(super) since: Instant,
    pub(super) raw_since: Instant,
    /// Its time as it is shown then (0: none, or one shown earlier), and those of the pictures
    /// it is made of.
    pub(super) time: i64,
    pub(super) inside: Option<Arc<Inside>>,
    /// The one asked for was let go for want of room: this is the oldest left.
    pub(super) short: Option<CutBy>,
}

/// Which of its delayed pictures an input keeps: all of them, or one in so many, evenly, while
/// there is no room for more ([`PictureStore::fewer`]).
#[derive(Default)]
struct OneIn {
    /// How many are left out after each that is kept, and how many were since the last one kept.
    between: u32,
    passed: u32,
    /// Those left out so far.
    out: u64,
    /// The frames since that number changed, and since there was no room last; how many of these
    /// it takes before fewer are left out.
    since: u32,
    well: u32,
    back: WayBack,
    /// Those held back for the input's own delay are fewer too: they alone are too many.
    own: bool,
    /// All are kept again: how many were left out after each until then, and for how many frames
    /// more pictures of that time are shown.
    was: (u32, u32),
}

impl OneIn {
    /// Whether the next one in the row is kept.
    fn keeps(&mut self) -> bool {
        if self.passed < self.between {
            self.passed += 1;
            self.out += 1;
            return false;
        }
        self.passed = 0;
        true
    }

    /// A frame of the program went by; a picture stays for `stay` of them.
    fn frame(&mut self, stay: u32) {
        self.since = self.since.saturating_add(1);
        self.back.goes_well();
        if self.between == 0 {
            self.was.1 = self.was.1.saturating_sub(1);
            return;
        }
        self.well = self.well.saturating_add(1);
        if self.well >= self.back.asked() {
            // (Half as many are left out. Where that is too much, `fewer` says how many again.)
            self.between /= 2;
            (self.well, self.since) = (0, 0);
            self.back.back();
            if self.between == 0 {
                self.was = (1, stay);
            }
        }
    }

    /// There is room for all of them, without any being read: all are kept from now on, and the
    /// next time there isn't begins as the first.
    #[cfg(feature = "gpu")]
    fn fits(&mut self, stay: u32) {
        if self.between > 0 {
            *self = OneIn {
                out: self.out,
                was: (self.between, stay),
                ..OneIn::default()
            };
        }
    }

    /// Of so many it keeps one; those shown now too (1: all).
    fn says(&self) -> u32 {
        match self.between {
            0 if self.was.1 > 0 => self.was.0 + 1,
            n => n + 1,
        }
    }

    /// There is no room: one in `want` from now on, where that is fewer than now; else one in one
    /// more than now, once all that is kept is of this number (`stay`, in frames: as long as a
    /// picture stays), one in `most` at the least. `back`: how long until the way back, in
    /// frames, at first and at most; twice `stay` at least, as what one more in the row takes is
    /// seen only after that.
    #[cfg(feature = "gpu")]
    fn fewer(&mut self, (want, most): (u32, u32), stay: u32, back: (u32, u32)) {
        self.well = 0;
        let between = match want.saturating_sub(1) {
            n if n > self.between => n,
            _ if self.since > stay && self.between + 1 < most => self.between + 1,
            _ => return,
        };
        (self.between, self.since) = (between, 0);
        let seen = stay.saturating_mul(2).max(1);
        self.back.limits(back.0.max(seen), back.1);
        self.back.settles(seen);
        self.back.trouble();
    }

    /// No delay any more.
    fn all(&mut self) {
        if self.between > 0 || self.was.1 > 0 {
            *self = OneIn {
                out: self.out,
                ..OneIn::default()
            };
        }
    }
}

/// A picture of the row an input keeps ([`PictureStore::row`]).
#[cfg(feature = "gpu")]
struct InRow {
    seq: u64,
    at: Instant,
    /// What it takes on the GPU.
    bytes: usize,
    /// It is kept for a delay (not the one shown); held back for the input's own.
    kept: bool,
    waits: bool,
    /// Nothing shows it now or in the next two frames.
    may_go: bool,
}

/// An input's pictures in numbers: how many come a second, and the bytes they would take on the
/// GPU with all kept there, those held back for its own delay and all.
#[cfg(feature = "gpu")]
struct Rates {
    comes: f64,
    own: f64,
    all: f64,
}

/// Those of `row` (by number) that go for the rest to take no more than `most` bytes: each time
/// the one with the smallest gap between its neighbours, of several the newest; never the oldest
/// or the newest of all, nor one that is shown in a moment; those held back for the input's own
/// delay only where `own` says so.
#[cfg(feature = "gpu")]
fn to_go(row: &[InRow], most: usize, own: bool) -> std::collections::BTreeSet<u64> {
    use std::cmp::Reverse;
    let mut out = std::collections::BTreeSet::new();
    let mut bytes: usize = row.iter().map(|p| p.bytes).sum();
    // Each one's neighbours among those left.
    let mut before: Vec<usize> = (0..row.len()).map(|k| k.saturating_sub(1)).collect();
    let mut after: Vec<usize> = (1..=row.len()).collect();
    let gap = |b: usize, a: usize| Reverse(row[a].seq.saturating_sub(row[b].seq));
    let may = |k: &usize| row[*k].may_go && row[*k].bytes > 0 && (own || !row[*k].waits);
    let mut next: std::collections::BinaryHeap<_> = (1..row.len().saturating_sub(1))
        .filter(may)
        .map(|k| (gap(k - 1, k + 1), k))
        .collect();
    while bytes > most
        && let Some((was, k)) = next.pop()
    {
        let (b, a) = (before[k], after[k]);
        let now = gap(b, a);
        if now != was {
            // (A neighbour went: its gap is larger now.)
            next.push((now, k));
            continue;
        }
        (after[b], before[a]) = (a, b);
        bytes -= row[k].bytes;
        out.insert(row[k].seq);
    }
    out
}

/// An input's newest picture ([`newest_now`]).
pub(super) struct Newest {
    pub(super) pic: Arc<Frame>,
    pub(super) raw: Arc<Frame>,
}

/// An input's pictures.
#[derive(Default)]
pub(super) struct PictureStore {
    /// The count of its pictures; each has its number from the moment it comes.
    seq: u64,
    past: VecDeque<Past>,
    shown: Option<Shown>,
    waiting: VecDeque<Waiting>,
    /// The time of the newest picture shown that has one (0: none yet), and how long the
    /// frame synchroniser held that one, µs.
    time: (i64, u32),
    /// How long the picture shown last waited for its input's delay.
    reached: Duration,
    /// The last moment pictures were let become the shown one.
    looked: Option<Instant>,
    /// The frame clock's last frame: when it was due, and the time to the next.
    frame: Option<(Instant, Duration)>,
    /// How much earlier than its frames each delay input of this one asks.
    asks: Vec<Duration>,
    /// Pictures a delay input still wanted were let go for want of room.
    short: Option<CutBy>,
    /// The next picture is the first of a new beginning ([`PictureStore::anew`]).
    anew: bool,
    /// Its input's delay, as last told.
    hold: Duration,
    /// How many of its delayed pictures it keeps.
    one_in: OneIn,
}

/// `frame` and what it came as, to be let go.
fn let_go(frame: Option<Arc<Frame>>, raw: Option<Arc<Frame>>, gone: &mut Gone) {
    let same = matches!((&frame, &raw), (Some(f), Some(r)) if Arc::ptr_eq(f, r));
    gone.extend(frame);
    gone.extend(raw.filter(|_| !same));
}

/// The memory of a picture as shown, and as it came when that is another.
fn bytes_of(frame: Option<&Arc<Frame>>, raw: Option<&Arc<Frame>>) -> usize {
    let same = matches!((frame, raw), (Some(f), Some(r)) if Arc::ptr_eq(f, r));
    frame.map_or(0, |f| f.bytes()) + raw.filter(|_| !same).map_or(0, |r| r.bytes())
}

impl Waiting {
    fn bytes(&self) -> usize {
        bytes_of(self.new.frame.as_ref(), self.new.raw.as_ref())
    }

    /// As shown, and as it came where that is another.
    #[cfg(feature = "gpu")]
    fn frames(&self) -> impl Iterator<Item = &Arc<Frame>> {
        let (frame, raw) = (self.new.frame.as_ref(), self.new.raw.as_ref());
        let same = matches!((frame, raw), (Some(f), Some(r)) if Arc::ptr_eq(f, r));
        frame.into_iter().chain(raw.filter(|_| !same))
    }
}

/// What a held picture's time is moved by when it is shown after `all`, its input's hold
/// being `hold`: what it waited, and no more than the hold. One sent on early has waited
/// less. One the frame synchroniser placed has waited longer, up to a frame: that wait is
/// not a delay that was asked for, and the picture's age has it, by which its sound is placed:
/// a time moved by it put the program's sound that much too early for whoever lines sound and
/// pictures up by their times.
fn stamped_wait(all: Duration, hold: Duration) -> Duration {
    all.min(hold)
}

impl PictureStore {
    /// What is made for this input begins anew (a scene comes into use again): what waited is
    /// of the last time and goes, and the first picture is shown as soon as it is made for a
    /// frame, whatever the input's delay, in place of the last one of that time. It stays until
    /// the second has waited for that delay.
    pub(super) fn anew(&mut self, gone: &mut Gone) {
        for w in std::mem::take(&mut self.waiting) {
            let_go(w.new.frame, w.new.raw, gone);
        }
        self.anew = true;
    }

    /// A picture that comes `now`, its input's delay being `hold`: shown from now on where
    /// it is due and none waits before it, else in its turn. The pictures that wait may be
    /// [`HELD_MOST`] and take `most` bytes, here and on the GPU; past that the oldest are
    /// shown at once. Said back: what cut a delay short, if this did.
    pub(super) fn put(
        &mut self,
        mut new: New,
        now: Instant,
        hold: Duration,
        most: usize,
        gone: &mut Gone,
    ) -> Option<CutBy> {
        self.hold = hold;
        self.seq += 1;
        if std::mem::take(&mut self.anew) && !hold.is_zero() {
            new.not_before.get_or_insert(new.came);
        }
        let w = Waiting {
            seq: self.seq,
            new,
            again: None,
        };
        if hold.is_zero() && w.new.not_before.is_none() && w.new.came <= now {
            // (What was made ahead is of the picture before this one.)
            for old in std::mem::take(&mut self.waiting) {
                if old.new.came > now {
                    let_go(old.new.frame, old.new.raw, gone);
                } else {
                    self.waiting.push_back(old);
                }
            }
            if self.waiting.is_empty() {
                self.reached = Duration::ZERO;
                // (Since it came, which for one made for a frame is before that frame.)
                let since = self
                    .not_yet(&w.new)
                    .map_or(w.new.came, |l| w.new.came.max(l));
                self.show(w, since, gone);
                self.looked = self.looked.max(Some(now));
                return None;
            }
        }
        self.waiting.push_back(w);
        self.leave_out_waiting(gone);
        let mut over = self.waiting.len().saturating_sub(HELD_MOST);
        let by = if over > 0 {
            CutBy::Pictures
        } else {
            CutBy::Memory
        };
        let mut bytes: usize = self.waiting.iter().map(Waiting::bytes).sum();
        while bytes > most && over + 1 < self.waiting.len() {
            bytes -= self.waiting[over].bytes();
            over += 1;
        }
        // (Only pictures sent on before their time cut it: one due anyway doesn't.)
        let early = over > 0
            && self
                .waiting
                .get(over - 1)
                .is_some_and(|w| w.new.came + hold > now);
        self.release(now, hold, over, gone);
        early.then_some(by)
    }

    /// The question of the frame clock: the newest picture due at or before `due`, the moment
    /// its frame is, is the input's from here on; those before it are passed over. A
    /// picture's time is its input's delay after it came, the delay as it is now (`hold`): one
    /// made shorter is in force at once. `period`: the time to the next frame. `asks`: how
    /// much earlier than the frames the delay inputs of this one ask.
    pub(super) fn pick(
        &mut self,
        (due, period): (Instant, Duration),
        asks: Vec<Duration>,
        hold: Duration,
        gone: &mut Gone,
    ) {
        self.pick_same((due, period), asks, hold);
        self.release(due, hold, 0, gone);
        // (One that came between the frame's moment and this look is the frame's: a delay input
        // that asks for that moment gets it too.)
        if let Some(s) = self.shown.as_mut() {
            s.since = s.since.min(due);
        }
    }

    /// The same for a frame that shows the picture of the one before once more, whatever is due.
    pub(super) fn pick_same(
        &mut self,
        (due, period): (Instant, Duration),
        asks: Vec<Duration>,
        hold: Duration,
    ) {
        self.asks = asks;
        self.frame = Some((due, period));
        self.hold = hold;
        match self.longest_stay().is_zero() {
            true => self.one_in.all(),
            false => self.one_in.frame(self.stays_frames()),
        }
    }

    /// The picture that waits and is due at `t`, if there is one: what [`pick`](Self::pick) would
    /// show in place of the one shown now.
    #[cfg(feature = "gpu")]
    pub(super) fn next_due(&self, t: Instant, hold: Duration) -> Option<Arc<Frame>> {
        let n = self.due_by(t, hold).checked_sub(1)?;
        self.shown.as_ref()?.frame.as_ref()?;
        self.waiting.get(n)?.new.frame.clone()
    }

    /// Those that wait and are due at `now` (and the first `at_least`, due or not): the
    /// newest of them shown.
    fn release(&mut self, now: Instant, hold: Duration, at_least: usize, gone: &mut Gone) {
        let due = self.due_by(now, hold).max(at_least).min(self.waiting.len());
        let last = {
            let mut those = self.waiting.drain(..due);
            let last = those.next_back();
            for w in those {
                let_go(w.new.frame, w.new.raw, gone);
            }
            last
        };
        if let Some(mut w) = last {
            // Since it was due; not since before the last look, when it wasn't yet (a delay
            // made shorter).
            let since = w.new.due(hold).min(now);
            let since = self.not_yet(&w.new).map_or(since, |l| since.max(l));
            if w.again.is_none() {
                self.reached = stamped_wait(now.saturating_duration_since(w.new.came), hold);
                w.new.ts = w.new.time_at(now, hold);
            }
            self.show(w, since, gone);
        }
        self.looked = self.looked.max(Some(now));
    }

    /// Until when the input is known not to have shown `new`: the last look. One made for the
    /// frame that look was for is that frame's from the start, and a frame's pictures count
    /// from half a frame before it: with the look's own moment, a delay input, which asks for
    /// that very moment some frames later, had it or the one before as the frames' moments
    /// moved by a millionth of a second.
    fn not_yet(&self, new: &New) -> Option<Instant> {
        let looked = self.looked?;
        let half = new.framed.unwrap_or_default() / 2;
        let from = looked.checked_sub(half).unwrap_or(looked);
        // (Never before the one it follows.)
        Some(self.shown.as_ref().map_or(from, |s| from.max(s.since)))
    }

    /// How many of those that wait are due at `t` (none before one that isn't).
    fn due_by(&self, t: Instant, hold: Duration) -> usize {
        self.waiting
            .iter()
            .take_while(|w| w.new.due(hold) <= t)
            .count()
    }

    /// `w` is the input's picture `since` then, or since it was ready.
    fn show(&mut self, w: Waiting, since: Instant, gone: &mut Gone) {
        if let Some(ts) = w.new.ts {
            self.time = (ts, w.new.wait_us);
        }
        let since = since.max(w.new.there);
        let before = self.shown.replace(Shown {
            seq: w.seq,
            since,
            raw_since: w.again.unwrap_or(since),
            frame: w.new.frame,
            raw: w.new.raw,
            inside: w.new.inside,
        });
        let Some(old) = before else { return };
        if self.asks.is_empty() {
            let_go(old.frame, old.raw, gone);
            return;
        }
        // (Not as it came: a delay input shows what this one showed.)
        gone.extend(old.raw);
        // (Where those held back before this are fewer, some were left out as they came.)
        if self.hold.is_zero() || !self.one_in.own {
            let needed = old.frame.is_none() || self.past.is_empty() || self.was_asked(old.since);
            if needed {
                self.one_in.passed = 0;
            } else if !self.one_in.keeps() {
                gone.extend(old.frame);
                return;
            }
        }
        self.past.push_back(Past {
            seq: old.seq,
            since: old.since,
            frame: old.frame,
        });
    }

    /// Whether a delay input has shown the picture shown since then, or is to now or in the next
    /// frame (for which scenes are drawn ahead): it would go back to the one before if that went.
    fn was_asked(&self, since: Instant) -> bool {
        let Some((due, period)) = self.frame else {
            return false;
        };
        let asked = |by: &Duration| (due + period).checked_sub(*by).is_some_and(|t| since <= t);
        self.asks.iter().any(asked)
    }

    /// Of those held back for the input's delay one in so many stays ([`OneIn`]), where they
    /// alone are too many: the last but one goes, if it is to, once another has come (a stopped
    /// source's last picture stays).
    fn leave_out_waiting(&mut self, gone: &mut Gone) {
        let Some(n) = self.waiting.len().checked_sub(2) else {
            return;
        };
        let all = self.one_in.between == 0 || !self.one_in.own;
        if self.hold.is_zero() || all || self.waiting[n].again.is_some() {
            return;
        }
        if !self.one_in.keeps()
            && let Some(w) = self.waiting.remove(n)
        {
            let_go(w.new.frame, w.new.raw, gone);
        }
    }

    /// The newest picture due at or before `t`, the input's delay being `hold`. Changes
    /// nothing. `None`: there was none yet.
    pub(super) fn at(&self, t: Instant, hold: Duration) -> Option<Due> {
        let due = self.due_by(t, hold);
        if let Some(w) = due.checked_sub(1).and_then(|n| self.waiting.get(n)) {
            let since = w.new.due(hold);
            return Some(Due {
                seq: w.seq,
                frame: w.new.frame.clone(),
                raw: w.new.raw.clone(),
                since,
                raw_since: w.again.unwrap_or(since),
                time: w.new.time_at(t, hold).unwrap_or(self.time.0),
                inside: w.new.inside.clone(),
                short: None,
            });
        }
        let shown = self.shown.as_ref()?;
        let now = |short| Due {
            seq: shown.seq,
            frame: shown.frame.clone(),
            raw: shown.raw.clone(),
            since: shown.since,
            raw_since: shown.raw_since,
            time: self.time.0,
            inside: shown.inside.clone(),
            short,
        };
        if shown.since <= t {
            return Some(now(None));
        }
        let then = |p: &Past, short| Due {
            seq: p.seq,
            frame: p.frame.clone(),
            raw: None,
            since: p.since,
            raw_since: p.since,
            time: 0,
            inside: None,
            short,
        };
        if let Some(p) = self.past.iter().rev().find(|p| p.since <= t) {
            return Some(then(p, None));
        }
        // Before the oldest there is: that one where older ones had to go, else none was
        // there yet.
        self.short?;
        Some(match self.past.front() {
            Some(p) => then(p, self.short),
            None => now(self.short),
        })
    }

    /// The picture shown now drawn again for the frame due at `due` (the next one `period`
    /// after it: a filter that moves), if the one due then is still number `of`. In the list as
    /// one made for that frame is ([`New::for_frame`]), and after the one it is drawn from.
    pub(super) fn draw_again(
        &mut self,
        of: u64,
        frame: Arc<Frame>,
        (due, period): (Instant, Duration),
        hold: Duration,
    ) -> bool {
        let Some(base) = self.at(due, hold).filter(|b| b.seq == of) else {
            return false;
        };
        self.seq += 1;
        let new = New::for_frame(Some(frame), base.raw, (due, period));
        let at = new.came.max(base.since);
        let w = Waiting {
            seq: self.seq,
            new: New {
                not_before: Some(at),
                inside: base.inside,
                ..new
            },
            again: Some(base.raw_since),
        };
        self.waiting.insert(self.due_by(at, hold), w);
        true
    }

    /// What filters set anew are to run on: the picture shown, then those that wait, the
    /// soonest due first; each by its number, as it came, and the moment it is shown (`now` for
    /// the first). What the filters before drew ahead goes.
    pub(super) fn those_to_filter(
        &mut self,
        now: Instant,
        hold: Duration,
        gone: &mut Gone,
    ) -> Vec<(u64, Arc<Frame>, Instant)> {
        for w in std::mem::take(&mut self.waiting) {
            if w.again.is_some() {
                let_go(w.new.frame, w.new.raw, gone);
            } else {
                self.waiting.push_back(w);
            }
        }
        let shown = self.shown.iter().map(|s| (s.seq, &s.raw, now));
        let waiting = (self.waiting.iter()).map(|w| (w.seq, &w.new.raw, w.new.due(hold)));
        shown
            .chain(waiting)
            .filter_map(|(seq, raw, at)| Some((seq, raw.clone()?, at)))
            .collect()
    }

    /// Picture `of` is `frame` from `now` on (its input's filters were set anew): in its place
    /// and with its times, under a new number. Nothing where it is gone meanwhile.
    pub(super) fn refilter(&mut self, of: u64, frame: Arc<Frame>, now: Instant, gone: &mut Gone) {
        self.seq += 1;
        if let Some(w) = self.waiting.iter_mut().find(|w| w.seq == of) {
            w.seq = self.seq;
            gone.extend(w.new.frame.replace(frame));
            return;
        }
        let Some(s) = self.shown.as_mut().filter(|s| s.seq == of) else {
            return;
        };
        let before = Past {
            seq: s.seq,
            since: s.since,
            frame: s.frame.replace(frame),
        };
        (s.seq, s.since) = (self.seq, s.since.max(now));
        if self.asks.is_empty() {
            gone.extend(before.frame);
        } else {
            self.past.push_back(before);
        }
    }

    /// The input shows nothing from `now` on, and nothing waits (disconnected). A delay
    /// input still gets what was shown before.
    pub(super) fn clear(&mut self, now: Instant, gone: &mut Gone) {
        for w in std::mem::take(&mut self.waiting) {
            let_go(w.new.frame, w.new.raw, gone);
        }
        self.seq += 1;
        let nothing = Waiting {
            seq: self.seq,
            new: New::plain(None, None, now),
            again: None,
        };
        self.show(nothing, now, gone);
        self.looked = self.looked.max(Some(now));
    }

    /// Lets go of the pictures shown before that no delay input will show, and of the
    /// oldest while they take more than `most` bytes. By the thread a picture came on and by
    /// one that looks now and then; never by the frame clock.
    pub(super) fn let_go(&mut self, most: usize, gone: &mut Gone) {
        let past = std::mem::take(&mut self.past);
        let (Some(frame), Some(newest)) = (self.frame, self.shown.as_ref().map(|s| s.since)) else {
            self.past = past;
            return;
        };
        if self.asks.is_empty() {
            self.short = None;
            gone.extend(past.into_iter().filter_map(|p| p.frame));
            return;
        }
        // From the last frame on; where the frame clock is held up, from a frame near the
        // newest picture.
        let near = newest.checked_sub(frame.1 * BEHIND_MOST);
        let frame = (near.map_or(frame.0, |t| frame_at(frame, t)), frame.1);
        let mut those = past.into_iter().peekable();
        while let Some(p) = those.next() {
            let until = those.peek().map_or(newest, |n| n.since);
            let before = self.past.back().map(|b| b.since);
            if self.wanted(before, (p.since, until), frame) {
                self.past.push_back(p);
            } else {
                gone.extend(p.frame);
            }
        }
        // Back to the earliest that is asked for: nothing is short any more.
        let first = self.past.front().map_or(newest, |p| p.since);
        let from = self
            .asks
            .iter()
            .max()
            .and_then(|by| frame.0.checked_sub(*by));
        if from.is_some_and(|from| first <= from) {
            self.short = None;
        }
        let of = |p: &Past| bytes_of(p.frame.as_ref(), None);
        let mut bytes: usize = self.past.iter().map(of).sum();
        while bytes > most
            && let Some(p) = self.past.pop_front()
        {
            bytes -= of(&p);
            gone.extend(p.frame);
            self.short = Some(CutBy::DelayMemory);
        }
    }

    /// Whether a delay input will still show the picture that was shown from `since` until
    /// `until`, in a frame from the last one (`due`) on; `before`: since when the one kept
    /// before it was. Of a source clearly faster than the program only the pictures the
    /// frames fall on are wanted; of any other, all: its times may move a little against the
    /// frames'.
    fn wanted(
        &self,
        before: Option<Instant>,
        (since, until): (Instant, Instant),
        (due, period): (Instant, Duration),
    ) -> bool {
        self.asks.iter().any(|by| {
            // (Asked for a time before this machine's clock began: later.)
            let Some(from) = due.checked_sub(*by) else {
                return true;
            };
            if until <= from {
                return false;
            }
            let fast = before.is_some_and(|b| until.saturating_duration_since(b) < period * 3 / 2);
            !fast || frame_at((from, period), since) < until
        })
    }

    /// When the first frame at or after `t` is due, as far as the frames are known.
    pub(super) fn frame_from(&self, t: Instant) -> Instant {
        self.frame.map_or(t, |f| frame_at(f, t))
    }

    /// Whether delay inputs ask for its pictures.
    pub(super) fn is_asked(&self) -> bool {
        !self.asks.is_empty()
    }

    /// The number of the last picture that came.
    pub(super) fn last(&self) -> u64 {
        self.seq
    }

    /// The times of the pictures the one shown is made of, if it is.
    pub(super) fn inside(&self) -> Option<Arc<Inside>> {
        self.shown.as_ref()?.inside.clone()
    }

    /// Its newest picture, as the last frame or a picture that came since left it.
    pub(super) fn newest(&self) -> Option<Newest> {
        let s = self.shown.as_ref()?;
        let pic = s.frame.clone()?;
        Some(Newest {
            raw: s.raw.clone().unwrap_or_else(|| pic.clone()),
            pic,
        })
    }

    /// The picture shown: its number (0: none ever), itself, its time and how long the frame
    /// synchroniser held it, µs.
    pub(super) fn shown(&self) -> (u64, Option<Arc<Frame>>, (i64, u32)) {
        let s = self.shown.as_ref();
        let (seq, pic) = s.map_or((0, None), |s| (s.seq, s.frame.clone()));
        (seq, pic, self.time)
    }

    /// The pictures kept beside the one shown (those that wait, and those delay inputs will
    /// ask for), and their memory in bytes.
    pub(super) fn held(&self) -> (usize, usize) {
        // (Not one made ahead for the next frame.)
        let here = |w: &&Waiting| self.looked.is_some_and(|l| w.new.came <= l);
        let waiting = self.waiting.iter().filter(here);
        let (n, bytes) = waiting.fold((0, 0), |(n, b), w| (n + 1, b + w.bytes()));
        let past: usize = self
            .past
            .iter()
            .map(|p| bytes_of(p.frame.as_ref(), None))
            .sum();
        (n + self.past.len(), bytes + past)
    }

    /// The pictures kept beside the one shown, the oldest first; one both as shown and as it
    /// came once.
    #[cfg(feature = "gpu")]
    fn kept(&self) -> impl Iterator<Item = &Arc<Frame>> {
        let past = self.past.iter().filter_map(|p| p.frame.as_ref());
        past.chain(self.waiting.iter().flat_map(Waiting::frames))
    }

    /// Those of them that are kept for a delay, the input's own or a delay input's: not those
    /// that only wait for their frame, a few that are shown in a moment.
    #[cfg(feature = "gpu")]
    fn delayed(&self) -> impl Iterator<Item = &Arc<Frame>> {
        let waiting = match self.hold.is_zero() {
            true => 0,
            false => self.waiting.len(),
        };
        let past = self.past.iter().filter_map(|p| p.frame.as_ref());
        past.chain(self.waiting.iter().take(waiting).flat_map(Waiting::frames))
    }

    /// What is kept beside the one shown takes together, each `size`.
    #[cfg(feature = "gpu")]
    pub(super) fn beside(&self, size: impl Fn(&Frame) -> usize) -> usize {
        self.kept().map(|f| size(f)).sum()
    }

    /// What of that is kept for a delay.
    #[cfg(feature = "gpu")]
    pub(super) fn for_delay(&self, size: impl Fn(&Frame) -> usize) -> usize {
        self.delayed().map(|f| size(f)).sum()
    }

    /// While those kept for a delay take more than `most` together: the newest of them that
    /// takes any of it, but for those of `stay`; of those shown before, then of those that wait
    /// (which the input itself shows soon). (The newest stays longest: of each it leaves room for
    /// that long. Of the oldest, each picture had to be taken before it was shown.)
    #[cfg(feature = "gpu")]
    pub(super) fn over(
        &self,
        most: usize,
        size: impl Fn(&Frame) -> usize,
        stay: &[Arc<Frame>],
    ) -> Option<Arc<Frame>> {
        if self.for_delay(&size) <= most {
            return None;
        }
        let stays = |f: &Arc<Frame>| stay.iter().any(|s| Arc::ptr_eq(s, f));
        let goes = |f: &&Arc<Frame>| size(f) > 0 && !stays(f);
        let past = self.past.iter().filter_map(|p| p.frame.as_ref());
        if let Some(f) = past.rev().find(goes) {
            return Some(f.clone());
        }
        self.delayed().filter(goes).last().cloned()
    }

    /// Those kept for a delay, the oldest first, and the one shown, each `size`.
    #[cfg(feature = "gpu")]
    fn row(&self, size: impl Fn(&Frame) -> usize) -> Vec<InRow> {
        // What each delay input shows now, or is to in this frame or the next two: scenes are
        // drawn ahead of them, and would go back to the one before.
        let moments = |by: Duration| {
            let of = |n: u32| {
                self.frame
                    .and_then(|(due, p)| (due + p * n).checked_sub(by))
            };
            [of(0), of(1), of(2)].into_iter().flatten()
        };
        let then = |t: Instant| self.past.iter().rev().find(|p| p.since <= t).map(|p| p.seq);
        let asked = self.asks.iter().flat_map(|by| moments(*by));
        let now: std::collections::BTreeSet<u64> = asked.filter_map(then).collect();
        let soon = self.frame.map(|(due, period)| due + period * 2);
        let past = self.past.iter().map(|p| InRow {
            seq: p.seq,
            at: p.since,
            bytes: p.frame.as_ref().map_or(0, |f| size(f)),
            kept: true,
            waits: false,
            may_go: p.frame.is_some() && !now.contains(&p.seq),
        });
        let shown = self.shown.iter().map(|s| InRow {
            seq: s.seq,
            at: s.since,
            bytes: 0,
            kept: false,
            waits: false,
            may_go: false,
        });
        let waiting = (self.waiting.iter())
            .filter(|w| !self.hold.is_zero() && w.again.is_none())
            .map(|w| {
                let at = w.new.due(self.hold);
                InRow {
                    seq: w.seq,
                    at,
                    bytes: w.frames().map(|f| size(f)).sum(),
                    kept: true,
                    waits: true,
                    may_go: soon.is_none_or(|t| at > t),
                }
            });
        past.chain(shown).chain(waiting).collect()
    }

    /// What `row` says of its pictures, each `size` ([`Rates`]); `None`: it can't be told (a
    /// single one, or none that takes any of the GPU).
    #[cfg(feature = "gpu")]
    fn rates(&self, row: &[InRow], size: impl Fn(&Frame) -> usize) -> Option<Rates> {
        let (first, last) = (row.first()?, row.last()?);
        let span = last.at.saturating_duration_since(first.at).as_secs_f64();
        let came = last.seq.saturating_sub(first.seq) as f64;
        let shown = self.shown.iter().filter_map(|s| s.frame.as_ref());
        let past = row.iter().filter(|p| !p.waits).map(|p| p.bytes);
        let one = past.chain(shown.map(|f| size(f))).max().unwrap_or(0);
        let waits = row.iter().filter(|p| p.waits).map(|p| p.bytes).max();
        // (Those that wait are kept as they came too, where that is another. All of one kind may
        // have been read.)
        let waits = waits.unwrap_or(0).max(one);
        let one = if one > 0 { one } else { waits };
        if span <= 0.0 || came <= 0.0 || waits == 0 {
            return None;
        }
        let comes = came / span;
        let own = comes * self.hold.as_secs_f64() * waits as f64;
        let asked = comes * self.longest_ask().as_secs_f64() * one as f64;
        Some(Rates {
            comes,
            own,
            all: own + asked,
        })
    }

    /// What its delays would take on the GPU with all its pictures kept there, each `size`:
    /// those held back for its own, and all.
    #[cfg(feature = "gpu")]
    pub(super) fn need(&self, size: impl Fn(&Frame) -> usize) -> Option<(usize, usize)> {
        let of = self.rates(&self.row(&size), &size)?;
        Some((of.own as usize, of.all as usize))
    }

    /// Whether it keeps only one in so many now.
    #[cfg(feature = "gpu")]
    pub(super) fn is_thinned(&self) -> bool {
        self.one_in.between > 0
    }

    /// All its pictures are kept again from now on: there is more room, or none is to be left out
    /// any more.
    #[cfg(feature = "gpu")]
    pub(super) fn keep_all(&mut self) {
        let stay = self.stays_frames();
        self.one_in.fits(stay);
    }

    /// Its delays need so much ([`need`](Self::need)) and may take `most` bytes: where there is
    /// room for all its pictures it keeps them all again, at once (a delay made shorter, another
    /// input gone, a higher limit); where there is for its own delay's, all of those.
    #[cfg(feature = "gpu")]
    pub(super) fn may_take(&mut self, (own, all): (usize, usize), most: usize) {
        if all <= most {
            self.keep_all();
        } else if own <= most {
            self.one_in.own = false;
        }
    }

    /// Those kept for a delay take too much, and can't be read into this memory fast enough: from
    /// now on only one in so many is kept, evenly, as many as there is room for (`most`, and
    /// what was read of late), and of those there are now so many go that they take no more than
    /// `most` ([`to_go`]). Those held back for the input's own delay stay whole where they alone
    /// have room: the input itself shows every picture then, its delay inputs fewer. `back`: the
    /// frames until one more is kept again, at first and at most.
    #[cfg(feature = "gpu")]
    pub(super) fn fewer(
        &mut self,
        most: usize,
        size: impl Fn(&Frame) -> usize,
        back: (u32, u32),
        gone: &mut Gone,
    ) {
        let row = self.row(&size);
        let bytes: usize = row.iter().map(|p| p.bytes).sum();
        if bytes <= most {
            return;
        }
        // (Before the first frame nothing is known of them.)
        if let Some(of) = self.rates(&row, &size).filter(|_| self.frame.is_some()) {
            let own = of.own > most as f64;
            self.one_in.own = own;
            // Those that are fewer: how long each stays, and what there is room for.
            let (stay, room) = match own {
                true => (self.longest_stay(), most as f64),
                false => (self.longest_ask(), most as f64 - of.own),
            };
            let those = || row.iter().filter(move |p| p.kept && (own || !p.waits));
            let on_gpu = those().filter(|p| p.bytes > 0).count();
            if let (Some(first), Some(last)) = (those().next(), those().next_back())
                && on_gpu > 0
                && !stay.is_zero()
            {
                let stay = stay.as_secs_f64();
                let taken: usize = those().map(|p| p.bytes).sum();
                let one = taken as f64 / on_gpu as f64;
                // (Pictures a second: that there is room for, and that were read.)
                let here = (those().count() - on_gpu) as f64;
                let span = last.at.saturating_duration_since(first.at).as_secs_f64();
                let read = if span > 0.0 { here / span } else { 0.0 };
                let keeps = room / one / stay + read;
                // (One on its way at least. A little over a whole number is that number.)
                let least = (of.comes * stay).ceil().max(1.0);
                let want = (of.comes / keeps - 0.02).ceil().clamp(1.0, least);
                let stays = self.stays_frames();
                self.one_in.fewer((want as u32, least as u32), stays, back);
            }
        }
        let out = to_go(&row, most, self.one_in.own);
        self.one_in.out += out.len() as u64;
        for w in std::mem::take(&mut self.waiting) {
            if out.contains(&w.seq) {
                let_go(w.new.frame, w.new.raw, gone);
            } else {
                self.waiting.push_back(w);
            }
        }
        for p in std::mem::take(&mut self.past) {
            if out.contains(&p.seq) {
                gone.extend(p.frame);
            } else {
                self.past.push_back(p);
            }
        }
    }

    /// How many frames the longest one of its pictures stays.
    fn stays_frames(&self) -> u32 {
        let period = self.frame.map_or(0, |f| f.1.as_nanos()).max(1);
        let n = self.longest_stay().as_nanos().div_ceil(period);
        u32::try_from(n).unwrap_or(u32::MAX)
    }

    /// Of so many of its delayed pictures it keeps one (1: all, and those shown now are of a time
    /// when it did), and how many it left out so far.
    pub(super) fn one_in(&self) -> (u32, u64) {
        (self.one_in.says(), self.one_in.out)
    }

    /// The longest one of its pictures stays: its own delay, then the longest of its delay inputs.
    pub(super) fn longest_stay(&self) -> Duration {
        self.hold + self.longest_ask()
    }

    /// The longest its pictures are kept for a delay input.
    pub(super) fn longest_ask(&self) -> Duration {
        self.asks.iter().max().copied().unwrap_or_default()
    }

    /// How long the picture shown last waited for its input's delay.
    pub(super) fn reached(&self) -> Duration {
        self.reached
    }

    /// Its pictures of which `is` says so, each once, and whether the input can't do without:
    /// the one shown, and the last that came (a stopped source sends no other).
    #[cfg(feature = "gpu")]
    pub(super) fn those(&self, is: impl Fn(&Frame) -> bool) -> Vec<(Arc<Frame>, bool)> {
        let mut out: Vec<(Arc<Frame>, bool)> = Vec::new();
        let mut add = |f: Option<&Arc<Frame>>, needed| {
            if let Some(f) = f.filter(|f| is(f))
                && !out.iter().any(|(o, _)| Arc::ptr_eq(o, f))
            {
                out.push((f.clone(), needed));
            }
        };
        if let Some(s) = &self.shown {
            add(s.frame.as_ref(), true);
            add(s.raw.as_ref(), true);
        }
        for (n, w) in self.waiting.iter().rev().enumerate() {
            add(w.new.frame.as_ref(), n == 0);
            add(w.new.raw.as_ref(), n == 0);
        }
        for p in self.past.iter().rev() {
            add(p.frame.as_ref(), false);
        }
        out
    }

    /// `old` is `new` from here on, in its place and under its number; without a `new`, what
    /// waits or was shown of it goes.
    #[cfg(feature = "gpu")]
    pub(super) fn change(&mut self, old: &Arc<Frame>, new: Option<&Arc<Frame>>, gone: &mut Gone) {
        let is = |f: &Option<Arc<Frame>>| f.as_ref().is_some_and(|f| Arc::ptr_eq(f, old));
        let Some(new) = new else {
            for w in std::mem::take(&mut self.waiting) {
                if is(&w.new.frame) || is(&w.new.raw) {
                    let_go(w.new.frame, w.new.raw, gone);
                } else {
                    self.waiting.push_back(w);
                }
            }
            for p in std::mem::take(&mut self.past) {
                if is(&p.frame) {
                    gone.extend(p.frame);
                } else {
                    self.past.push_back(p);
                }
            }
            return;
        };
        let shown = self.shown.iter_mut().map(|s| [&mut s.frame, &mut s.raw]);
        let waiting = (self.waiting.iter_mut()).map(|w| [&mut w.new.frame, &mut w.new.raw]);
        let past = self.past.iter_mut().map(|p| &mut p.frame);
        for f in shown.chain(waiting).flatten().chain(past) {
            if is(&*f) {
                gone.extend(f.replace(new.clone()));
            }
        }
    }

    /// For a test: the time of its picture.
    #[cfg(test)]
    pub(super) fn set_time(&mut self, time: i64) {
        self.time.0 = time;
    }
}

/// Of moments a `period` apart from `from` on, the first at or after `t`.
fn frame_at((from, period): (Instant, Duration), t: Instant) -> Instant {
    let after = t.saturating_duration_since(from).as_nanos();
    let n = after.div_ceil(period.as_nanos().max(1));
    from + Duration::from_nanos((n * period.as_nanos()) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;
    const NO_LIMIT: usize = usize::MAX;

    fn frame() -> Arc<Frame> {
        Arc::new(Frame::solid(16, 16, Ycc::WHITE))
    }

    /// Whether `a` is that very picture.
    fn is(a: &Option<Arc<Frame>>, b: &Arc<Frame>) -> bool {
        a.as_ref().is_some_and(|a| Arc::ptr_eq(a, b))
    }

    /// A source of a picture every `every`, as it comes, and a program with a frame every
    /// `period`, for `secs` with delay inputs `asks`: each delay input's picture in each
    /// frame is the newest the source had shown that much earlier. The most pictures and
    /// memory kept, and the store at the end.
    fn delayed(
        every: Duration,
        period: Duration,
        asks: &[Duration],
        secs: u64,
        most: usize,
    ) -> (usize, PictureStore, Vec<(Instant, Arc<Frame>)>, Instant) {
        let t0 = Instant::now();
        let mut s = PictureStore::default();
        let (mut gone, mut came, mut kept) = (Gone::new(), Vec::new(), 0);
        let mut next = t0 + MS(3);
        let mut t = t0;
        s.pick((t0, period), asks.to_vec(), Duration::ZERO, &mut gone);
        while t < t0 + Duration::from_secs(secs) {
            t += period;
            while next <= t {
                let f = frame();
                let new = New::plain(Some(f.clone()), Some(f.clone()), next);
                assert!(s.put(new, next, Duration::ZERO, most, &mut gone).is_none());
                s.let_go(most, &mut gone);
                came.push((next, f));
                next += every;
            }
            s.pick((t, period), asks.to_vec(), Duration::ZERO, &mut gone);
            kept = kept.max(s.held().0);
            gone.clear();
            if s.short.is_some() {
                continue;
            }
            for by in asks {
                let got = t.checked_sub(*by).and_then(|t| s.at(t, Duration::ZERO));
                let then = came.iter().rev().find(|(c, _)| *c + *by <= t);
                match (then, got) {
                    (Some((_, f)), Some(got)) => {
                        assert!(is(&got.frame, f), "{every:?} {by:?} at {:?}", t - t0);
                    }
                    (then, got) => assert!(then.is_none() && got.is_none()),
                }
            }
        }
        (kept, s, came, t)
    }

    /// What a delay input shows is what its source showed that much earlier, for sources
    /// slower than the program, as fast and faster, and delays of whole frames and not; and
    /// no more pictures are kept for it than its own queue held (one for each three quarters
    /// of a frame, and eight), one list for several of them.
    #[test]
    fn a_delay_input_gets_what_its_source_showed_then() {
        let period = Duration::from_nanos(33_333_333);
        for every in [40_000, 41_708, 33_333, 20_000, 16_667, 8_000] {
            let every = Duration::from_micros(every);
            for asks in [vec![MS(100)], vec![MS(510)], vec![MS(2000), MS(70)]] {
                let (kept, ..) = delayed(every, period, &asks, 5, NO_LIMIT);
                let gap = (period * 3 / 4).as_secs_f64();
                let queue = |by: &Duration| (by.as_secs_f64() / gap).ceil() as usize + 8;
                let most: usize = asks.iter().map(queue).sum();
                assert!(kept <= most, "{every:?}, {asks:?}: {kept} of {most}");
            }
        }
    }

    /// The longest delay there is gets every picture of a source at 60 a second, 1800 of them;
    /// with the frame clock held up what is kept grows no further than that delay.
    #[test]
    fn the_longest_delay_is_kept_whole() {
        let (period, by) = (Duration::from_nanos(16_666_667), MS(30_000));
        let (kept, mut s, came, t) = delayed(period, period, &[by], 32, NO_LIMIT);
        assert!((1795..=1810).contains(&kept), "{kept}");
        assert!(s.short.is_none());
        let got = s.at(t - by, Duration::ZERO).expect("30 s ago");
        let then = came.iter().rev().find(|(c, _)| *c + by <= t).unwrap();
        assert!(is(&got.frame, &then.1));
        // No frame for a minute, the source going on.
        let mut gone = Gone::new();
        for n in 1..3600u32 {
            let at = t + period * n;
            let new = New::plain(Some(frame()), None, at);
            s.put(new, at, Duration::ZERO, NO_LIMIT, &mut gone);
            s.let_go(NO_LIMIT, &mut gone);
            gone.clear();
        }
        assert!(s.held().0 <= 1820, "{}", s.held().0);
    }

    /// Past the memory set for it the oldest pictures kept for a delay go, the delay input
    /// shows the oldest left, and it is said; a delay input that went away takes its pictures
    /// with it, but not on the frame clock.
    #[test]
    fn a_delay_takes_no_more_memory_than_is_set() {
        let period = MS(20);
        let ten = 10 * frame().bytes();
        let (kept, mut s, came, t) = delayed(period, period, &[MS(1000)], 3, ten);
        assert!(kept <= 11, "{kept}");
        assert_eq!(s.short, Some(CutBy::DelayMemory));
        let got = s.at(t - MS(1000), Duration::ZERO).expect("the oldest");
        assert_eq!(got.short, Some(CutBy::DelayMemory));
        let at = came.iter().position(|(_, f)| is(&got.frame, f)).unwrap();
        assert!(came.len() - at >= 9);
        let mut gone = Gone::new();
        s.pick((t + period, period), Vec::new(), Duration::ZERO, &mut gone);
        assert!(gone.is_empty() && s.held().0 >= 9, "not by the frame clock");
        s.let_go(ten, &mut gone);
        assert!(gone.len() >= 9 && s.held() == (0, 0) && s.short.is_none());
        assert!(s.newest().is_some());
    }

    /// An input's own picture delay without the room for all its pictures: one in so many is
    /// shown, evenly, each its delay after it came; the last one of a source that stopped too.
    #[cfg(feature = "gpu")]
    #[test]
    fn a_picture_delay_without_the_room_shows_one_in_so_many() {
        let (t0, period, hold) = (Instant::now(), MS(20), MS(1000));
        let mut s = PictureStore::default();
        let mut gone = Gone::new();
        let size = |_: &Frame| 10;
        let made: Vec<Arc<Frame>> = (0..400).map(|_| frame()).collect();
        let mut shown: Vec<usize> = Vec::new();
        for k in 0..460u32 {
            let t = t0 + period * k;
            if let Some(f) = made.get(k as usize) {
                let new = New::plain(Some(f.clone()), Some(f.clone()), t);
                s.put(new, t, hold, NO_LIMIT, &mut gone);
                if s.for_delay(size) > 125 {
                    s.fewer(100, size, (10_000, 10_000), &mut gone);
                }
                assert!(s.for_delay(size) <= 125, "picture {k}");
            }
            s.pick((t, period), Vec::new(), hold, &mut gone);
            gone.clear();
            let Some(pic) = s.shown().1 else { continue };
            let n = made.iter().position(|f| Arc::ptr_eq(f, &pic)).unwrap();
            if shown.last() != Some(&n) {
                assert_eq!(n + 50, k as usize);
                shown.push(n);
            }
        }
        assert!(shown.is_sorted());
        assert_eq!(shown.last(), Some(&399));
        // (Room for ten in a second of fifty.)
        let steady = shown.iter().filter(|n| (150..399).contains(*n));
        let steady: Vec<usize> = steady.copied().collect();
        assert!(steady.len() > 45 && steady.windows(2).all(|w| w[1] - w[0] == 5));
        assert!(s.one_in().0 == 5 && s.one_in().1 > 300);
        // Without the delay it has them all again.
        let t = t0 + period * 460;
        s.pick((t, period), Vec::new(), Duration::ZERO, &mut gone);
        assert_eq!(s.one_in().0, 1);
    }

    /// A camera with a short picture delay of its own and a delay input of 10 s, and room for 20
    /// pictures: the camera itself shows every picture, the delay input one in so many. With the
    /// long delay made short there is room for all: they are all kept again at once, and that is
    /// said once those of before have been shown.
    #[cfg(feature = "gpu")]
    #[test]
    fn a_long_delay_input_leaves_the_input_itself_whole() {
        let (t0, period, hold) = (Instant::now() + MS(60_000), MS(20), MS(100));
        let (by, most) = (MS(10_000), 200);
        let mut s = PictureStore::default();
        let mut gone = Gone::new();
        let size = |_: &Frame| 10;
        let (mut made, mut late): (Vec<Arc<Frame>>, Vec<usize>) = (Vec::new(), Vec::new());
        for k in 0..1500usize {
            let t = t0 + period * k as u32;
            let f = frame();
            let new = New::plain(Some(f.clone()), Some(f.clone()), t);
            made.push(f);
            s.put(new, t, hold, NO_LIMIT, &mut gone);
            s.let_go(NO_LIMIT, &mut gone);
            if s.for_delay(size) > most * 5 / 4 {
                s.fewer(most, size, (100_000, 100_000), &mut gone);
            }
            assert!(s.for_delay(size) <= most * 5 / 4, "picture {k}");
            s.pick((t, period), vec![by], hold, &mut gone);
            gone.clear();
            if let Some(n) = k.checked_sub(5) {
                assert!(is(&s.shown().1, &made[n]), "frame {k}");
            }
            let then = s.at(t - by, hold).and_then(|d| d.frame);
            let then = then.and_then(|f| made.iter().position(|m| Arc::ptr_eq(m, &f)));
            if let Some(n) = then.filter(|n| late.last() != Some(n)) {
                late.push(n);
            }
        }
        assert!(
            late.is_sorted() && (20..=60).contains(&late.len()),
            "{late:?}"
        );
        let (one_in, out) = s.one_in();
        assert!((25..=45).contains(&one_in) && out > 1300, "{one_in}, {out}");
        // 300 ms need 15 pictures.
        let t = t0 + period * 1500;
        s.pick((t, period), vec![MS(200)], hold, &mut gone);
        let need = s.need(size).expect("known");
        assert!(need.0 <= 60 && need.1 <= 160, "{need:?}");
        s.may_take(need, most);
        assert!(!s.is_thinned() && s.one_in().0 == one_in);
        for k in 1..=15u32 {
            assert_eq!(s.one_in().0, one_in, "frame {k}");
            s.pick((t + period * k, period), vec![MS(200)], hold, &mut gone);
        }
        assert_eq!(s.one_in().0, 1);
    }

    /// Of pictures let go for want of room the newest goes first where the gaps are the same, and
    /// never one a delay input shows in this frame or the next two: what was drawn ahead of them
    /// has it already.
    #[cfg(feature = "gpu")]
    #[test]
    fn what_is_shown_in_a_moment_stays() {
        let (t0, period, by) = (Instant::now() + MS(60_000), MS(20), MS(1000));
        let mut s = PictureStore::default();
        let mut gone = Gone::new();
        let size = |_: &Frame| 10;
        let made: Vec<Arc<Frame>> = (0..100).map(|_| frame()).collect();
        for (k, f) in made.iter().enumerate() {
            let t = t0 + period * k as u32;
            let new = New::plain(Some(f.clone()), Some(f.clone()), t);
            s.put(new, t, Duration::ZERO, NO_LIMIT, &mut gone);
            s.pick((t, period), vec![by], Duration::ZERO, &mut gone);
            s.let_go(NO_LIMIT, &mut gone);
        }
        let asked = t0 + period * 99 - by;
        let soon = |s: &PictureStore| {
            let of = |n: u32| s.at(asked + period * n, Duration::ZERO).map(|d| d.seq);
            [of(0), of(1), of(2)]
        };
        let before = soon(&s);
        assert!(before[0].is_some() && before[0] < before[1] && before[1] < before[2]);
        gone.clear();
        let all = s.for_delay(size);
        s.fewer(all - 10, size, (100, 100), &mut gone);
        assert!(gone.len() == 1 && Arc::ptr_eq(&gone[0], &made[98]));
        s.fewer(10, size, (100, 100), &mut gone);
        assert!(gone.len() > 40);
        assert_eq!(soon(&s), before);
    }

    /// Pictures that took too much again and again for half an hour, one in eight kept: the way
    /// back is tried every ten minutes. Once there is room, each step that held for as long as a
    /// picture stays is followed by the next after the first time again, not ten minutes later.
    #[cfg(feature = "gpu")]
    #[test]
    fn the_way_back_is_short_once_it_holds() {
        let mut one = OneIn::default();
        // (At 60 frames a second: pictures stay for 2 s; 10 s and 10 minutes.)
        let (stay, back) = (120, (600, 36_000));
        let mut tried = 0;
        one.fewer((8, 120), stay, back);
        for _ in 0..30 * 3600 {
            one.frame(stay);
            if one.between < 7 {
                tried += 1;
                one.fewer((8, 120), stay, back);
            }
        }
        assert!((5..=10).contains(&tried), "{tried}");
        let steps = (1..200_000).find(|_| {
            one.frame(stay);
            one.between == 0
        });
        let steps = steps.expect("all again");
        // (One in eight, four, two, and all.)
        assert!(steps <= 36_000 + 2 * 600, "{steps}");
        // (All are said to be kept once the last of before have been shown.)
        assert_eq!(one.says(), 2);
        (0..stay).for_each(|_| one.frame(stay));
        assert_eq!(one.says(), 1);
    }

    /// What one more in the row takes is seen only as the last of them have come, after as long as
    /// a picture stays: that is trouble soon after the way back still, and the waits grow.
    #[cfg(feature = "gpu")]
    #[test]
    fn trouble_a_delay_later_is_soon_after() {
        let mut one = OneIn::default();
        let (stay, back) = (120, (600, 36_000));
        let (mut tried, mut fewer) = (0, 0);
        one.fewer((8, 120), stay, back);
        for _ in 0..60 * 3600 {
            one.frame(stay);
            fewer = if one.between < 7 { fewer + 1 } else { 0 };
            if fewer > stay {
                tried += 1;
                one.fewer((8, 120), stay, back);
            }
        }
        assert!((8..=14).contains(&tried), "{tried}");
    }

    /// The last picture of a source that stopped stays, and a delay input gets to it and
    /// stays there; one that disconnected shows nothing, and its delay input that much later.
    #[test]
    fn the_last_picture_stays() {
        let (period, by) = (MS(20), MS(200));
        let (_, mut s, came, t) = delayed(period, period, &[by], 1, NO_LIMIT);
        let last = &came.last().unwrap().1;
        let mut gone = Gone::new();
        for n in 1..500 {
            let t = t + period * n;
            s.pick((t, period), vec![by], Duration::ZERO, &mut gone);
            s.let_go(NO_LIMIT, &mut gone);
            assert!(is(&s.shown().1, last));
            if n >= 11 {
                assert!(is(&s.at(t - by, Duration::ZERO).unwrap().frame, last));
                assert_eq!(s.held().0, 0);
            }
        }
        let t = t + period * 500;
        let number = s.shown().0;
        s.clear(t, &mut gone);
        assert!(s.shown().1.is_none() && s.newest().is_none() && s.shown().0 != number);
        s.pick((t + MS(1), period), vec![by], Duration::ZERO, &mut gone);
        s.let_go(NO_LIMIT, &mut gone);
        let at = |after| s.at(t + after - by, Duration::ZERO).unwrap().frame;
        assert!(is(&at(MS(100)), last) && at(by).is_none());
    }

    /// A picture drawn again for a frame to come is that frame's, under a number of its own,
    /// and leaves the picture's time as it is; it isn't there before, isn't counted as held
    /// back, and goes when a new picture comes first.
    #[test]
    fn a_picture_is_drawn_again_for_its_frame() {
        let (t0, period) = (Instant::now(), MS(20));
        let mut s = PictureStore::default();
        let mut gone = Gone::new();
        let (still, moved) = (frame(), frame());
        let new = New {
            ts: Some(77),
            ..New::plain(Some(still.clone()), Some(still.clone()), t0)
        };
        s.put(new, t0, Duration::ZERO, NO_LIMIT, &mut gone);
        s.pick((t0, period), Vec::new(), Duration::ZERO, &mut gone);
        let t = t0 + period;
        let base = s.at(t, Duration::ZERO).unwrap();
        let its = (t, period);
        assert!(s.draw_again(base.seq, moved.clone(), its, Duration::ZERO));
        assert!(
            !s.draw_again(base.seq, frame(), its, Duration::ZERO),
            "once"
        );
        assert!(is(&s.shown().1, &still) && s.held().0 == 0);
        s.pick((t, period), Vec::new(), Duration::ZERO, &mut gone);
        let (seq, pic, (time, _)) = s.shown();
        assert!(is(&pic, &moved) && seq > base.seq && time == 77);
        // What it is drawn from has been there since the beginning.
        let base = s.at(t + period, Duration::ZERO).unwrap();
        assert!(is(&base.raw, &still) && base.raw_since == t0);
        let its = (t + period, period);
        assert!(s.draw_again(base.seq, frame(), its, Duration::ZERO));
        let (new, now) = (frame(), t + MS(5));
        let at = New::plain(Some(new.clone()), Some(new.clone()), now);
        s.put(at, now, Duration::ZERO, NO_LIMIT, &mut gone);
        assert!(is(&s.shown().1, &new));
        s.pick((t + period, period), Vec::new(), Duration::ZERO, &mut gone);
        assert!(is(&s.shown().1, &new));
    }

    /// A delay is taken in whole frames, the nearest.
    #[test]
    fn a_delay_is_whole_frames() {
        let us = Duration::from_micros;
        for (by, period, want) in [
            (MS(100), MS(40), 3),
            (MS(99), MS(40), 2),
            (MS(100), Duration::from_nanos(33_333_333), 3),
            (MS(50), MS(20), 3),
            (us(1), MS(20), 0),
            (Duration::ZERO, MS(20), 0),
        ] {
            assert_eq!(
                whole_frames(by, period),
                period * want,
                "{by:?}, {period:?}"
            );
        }
    }

    /// A picture made for a frame once that frame's pictures are picked (a scene) is shown from
    /// half a frame before it, as one made ahead for it is: a delay input of it has each of them
    /// once, in order, whichever way the frames' moments move a little; with a picture delay too
    /// short to be a frame, too.
    #[test]
    fn one_made_for_a_frame_counts_from_before_it() {
        let period = Duration::from_nanos(16_666_667);
        for hold in [Duration::ZERO, MS(1)] {
            let t0 = Instant::now() + MS(1000);
            let mut s = PictureStore::default();
            let (mut gone, mut made) = (Gone::new(), Vec::new());
            let moved = [0i64, 1_300, -700, 200, -2_000, 900, -100];
            for k in 0..60u32 {
                let off = moved[k as usize % moved.len()] + i64::from(k) * 40;
                let due = t0 + period * k + Duration::from_nanos((off + 2_000) as u64);
                s.pick((due, period), vec![period * 3], hold, &mut gone);
                // What the delay input asks for: before this frame's own is there.
                let got = s.at(due - period * 3, hold).map(|d| d.frame);
                match k.checked_sub(3) {
                    Some(n) => assert!(is(&got.unwrap(), &made[n as usize]), "{hold:?}: {k}"),
                    None => assert!(got.is_none()),
                }
                let f = frame();
                let new = New::for_frame(Some(f.clone()), Some(f.clone()), (due, period));
                s.put(new, due, hold, NO_LIMIT, &mut gone);
                assert!(is(&s.shown().1, &f));
                made.push(f);
            }
        }
    }

    /// Filters set anew run on the pictures in their places: the one shown and those that wait
    /// keep their order and their times, nothing is added at the end, and the pictures of the
    /// source go on as they came. A delay input has the picture as it was shown until then.
    #[test]
    fn filters_set_anew_change_no_order() {
        let (t0, period, hold) = (Instant::now(), MS(20), MS(60));
        let mut s = PictureStore::default();
        let mut gone = Gone::new();
        let raw: Vec<Arc<Frame>> = (0..20).map(|_| frame()).collect();
        let filtered: Vec<Arc<Frame>> = (0..20).map(|_| frame()).collect();
        let set_at = 10usize;
        for k in 0..20usize {
            let came = t0 + period * k as u32;
            let through = if k <= set_at {
                frame()
            } else {
                filtered[k].clone()
            };
            let new = New {
                ts: Some(k as i64 * 1_000_000),
                not_before: Some(came + hold + MS(5)),
                ..New::plain(Some(through), Some(raw[k].clone()), came)
            };
            s.put(new, came, hold, NO_LIMIT, &mut gone);
            let due = came + MS(10);
            s.pick((due, period), vec![MS(40)], hold, &mut gone);
            if k == set_at {
                let old = s.shown().1.expect("shown");
                let those = s.those_to_filter(due, hold, &mut gone);
                assert_eq!(those.len(), 4, "the one shown, and three that wait");
                assert!(those.is_sorted_by_key(|t| t.2));
                for (of, its, _) in those {
                    let n = raw.iter().position(|r| Arc::ptr_eq(r, &its)).unwrap();
                    s.refilter(of, filtered[n].clone(), due, &mut gone);
                }
                let before = s.at(due - MS(1), hold).expect("what was shown");
                assert!(is(&before.frame, &old));
            }
            // (Each is due 65 ms after it came, and a frame 10 ms after a picture comes.)
            if k >= set_at {
                let n = k - 3;
                let (_, pic, (time, _)) = s.shown();
                assert!(is(&pic, &filtered[n]), "frame {k}");
                assert_eq!(time, n as i64 * 1_000_000 + 600_000, "frame {k}");
            }
        }
        // One that is gone meanwhile changes nothing.
        let shown = s.shown().0;
        s.refilter(1, frame(), t0 + period * 20, &mut gone);
        assert_eq!(s.shown().0, shown);
    }
}
