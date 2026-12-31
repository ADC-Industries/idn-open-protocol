//! Changes as events on the desk's sample timeline.
//!
//! New settings take effect at a sample. A change that names none takes effect at the first
//! sample of the next block, and is in force as soon as it is taken. One that names a sample
//! still to come waits for it ([`Desk::set_shared_at`]); the block that sample is in is then
//! mixed in two parts, the levels before it by the settings before, from it on by the new
//! ones. All the levels one change moves (a scene's) begin to move at that one sample.
//!
//! Each change carries the whole of the settings as they are to be from its sample on, so it
//! replaces those waiting for its own sample or a later one:
//!
//! - whoever makes it gives those for later samples again, with its values in them
//!   ([`Room::then`], from what [`Desk::timeline_into`] tells): they keep their samples, and
//!   what they change is not in force before. Not given again, they are in it, and begin
//!   with it;
//! - with [`EVENTS`] of them waiting, one goes together with the next (the last but one with
//!   the last, or the new one with the one after it): later than asked, never sooner, and
//!   nothing is lost;
//! - what is said of the settings ([`Said`]) is the newest, waiting or not, so that the next
//!   change is made on top of it.
//!
//! Nothing here takes or gives back memory on the desk's thread: what a waiting change
//! replaced when its sample came, and the changes dropped, go back with the next change
//! ([`Room`]), or with the desk.

use super::glide::Go;
use super::*;

/// The most changes that wait for their sample.
pub const EVENTS: usize = 16;

/// A change on its way to its sample.
pub(super) struct Waiting {
    /// The number of its first sample.
    at: i64,
    s: Arc<Settings>,
    /// A recall's: the seconds its levels take.
    over: Option<f32>,
    made: Prepared,
}

/// A change still to come, as it is told and given again: the number of its first sample, the
/// settings from there on, and a recall's seconds.
#[derive(Clone)]
pub struct Later {
    pub at: i64,
    pub s: Arc<Settings>,
    pub over: Option<f32>,
}

/// The settings in force, and those that wait for their sample, in its order
/// ([`Desk::timeline_into`]).
pub struct Timeline {
    /// (`None`: not told yet.)
    pub now: Option<Arc<Settings>>,
    pub waiting: Vec<Later>,
}

impl Default for Timeline {
    fn default() -> Timeline {
        Timeline {
            now: None,
            waiting: Vec::with_capacity(EVENTS),
        }
    }
}

/// What goes with a change and comes back from it: the changes for later samples given again,
/// and room for what it drops and hands back. Made, and freed, by the thread that changes the
/// desk.
pub struct Room {
    after: Vec<Waiting>,
    dropped: Vec<Waiting>,
    spent: Vec<Replaced>,
}

impl Room {
    /// After the change this goes with, `later` as before, its settings with that change's
    /// values in them: in the order of their samples, all after its own. The last one's are
    /// what is said of the settings. (One more than there are places takes the last's.)
    pub fn then(&mut self, later: Later, made: Prepared) {
        let Later { at, s, over } = later;
        self.after.truncate(EVENTS - 1);
        self.after.push(Waiting { at, s, over, made });
    }
}

impl Default for Room {
    fn default() -> Room {
        Room {
            after: Vec::with_capacity(EVENTS),
            // (All that waited, and the change itself.)
            dropped: Vec::with_capacity(EVENTS + 1),
            spent: Vec::with_capacity(EVENTS),
        }
    }
}

/// Which levels the changes at one sample move, and over how many samples.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Moved {
    /// A recall's fade: every level, but for those below (0: none).
    all: u32,
    /// A change by hand: the levels marked (0: none).
    quick: u32,
    strips: [u64; 4],
    buses: u64,
    talkback: bool,
}

impl Moved {
    /// A recall over `len` samples: every level follows it.
    pub fn recall(&mut self, len: u32) {
        *self = Moved {
            all: len.max(1),
            ..Moved::default()
        };
    }

    /// A change by hand over `len` samples, from `old` to `new`: the levels it moves.
    pub fn by_hand(&mut self, len: u32, old: &Settings, new: &Settings) {
        self.quick = len.max(1);
        // (A DCA's or a mute group's change reaches every channel in it.)
        let all = old.dca != new.dca || old.mute_groups != new.mute_groups;
        let moved = |i: usize| match (old.channels.get(i), new.channels.get(i)) {
            (Some(a), Some(b)) => change::channel_levels_moved(a, b),
            _ => true,
        };
        for i in 0..new.channels.len().min(64 * self.strips.len()) {
            if all || moved(i) || moved(new.lead_of(i)) {
                self.strips[i / 64] |= 1 << (i % 64);
            }
        }
        for k in 0..BUS_STRIPS {
            let moved = match (old.bus(k), new.bus(k)) {
                (Some(a), Some(b)) => change::bus_levels_moved(a, b),
                _ => true,
            };
            self.buses |= u64::from(moved) << k;
        }
        if old.talkback != new.talkback {
            self.talkback = true;
            // (Talkback dims the main bus too.)
            self.buses |= 1;
        }
    }

    /// The samples until all of them have arrived.
    fn len(&self) -> u32 {
        self.all.max(self.quick)
    }

    fn go(&self, moved: bool, block: u32) -> Go {
        let by_hand = moved && self.quick > 0;
        Go {
            len: if !by_hand && self.all > 0 {
                self.all
            } else {
                self.quick
            },
            moved: by_hand || self.all > 0,
            block,
        }
    }
}

/// The part of a block mixed by one state of the settings.
pub(super) struct Span {
    pub s: Arc<Settings>,
    /// Its first sample in the block, and the one after its last.
    from: usize,
    to: usize,
    /// The count of the desk's samples before it.
    pub at: u64,
    block: u32,
    moved: Moved,
}

impl Span {
    pub fn range(&self) -> std::ops::Range<usize> {
        self.from..self.to
    }

    pub fn len(&self) -> usize {
        self.to - self.from
    }

    /// Whether a change begins with it.
    pub fn changes(&self) -> bool {
        self.moved.len() > 0
    }

    /// How channel strip `i`'s levels go to theirs.
    pub fn strip(&self, i: usize) -> Go {
        // (A strip past those marked: as moved.)
        let moved = (self.moved.strips.get(i / 64)).is_none_or(|m| (m >> (i % 64)) & 1 == 1);
        self.moved.go(moved, self.block)
    }

    /// How bus strip `k`'s levels go to theirs.
    pub fn bus(&self, k: usize) -> Go {
        self.moved.go((self.moved.buses >> k) & 1 == 1, self.block)
    }

    pub fn talkback(&self) -> Go {
        self.moved.go(self.moved.talkback, self.block)
    }
}

/// The desk's place on its timeline, and the changes waiting on it.
pub(super) struct Events {
    /// The samples the desk has run: what its levels' ways are counted by (it never jumps,
    /// as the numbers may when the clock they are of is another).
    ran: u64,
    /// The number of the next block's first sample.
    first: i64,
    /// In the order of their samples.
    waiting: Vec<Waiting>,
    /// What those whose sample came replaced, until it can be handed back.
    spent: Vec<Replaced>,
    /// The levels moved by the changes taken since the last block: they begin with the next.
    moved: Moved,
    /// The block's parts: kept as room for the next block's.
    spans: Vec<Span>,
    /// Samples until every level a change moved has arrived.
    left: u64,
}

impl Events {
    pub fn new() -> Events {
        Events {
            ran: 0,
            first: 0,
            waiting: Vec::with_capacity(EVENTS),
            spent: Vec::with_capacity(EVENTS),
            moved: Moved::default(),
            spans: Vec::with_capacity(EVENTS + 1),
            left: 0,
        }
    }

    /// Whether the next block, of `block` samples, has nothing of a change in it.
    pub fn still(&self, block: usize) -> bool {
        self.left == 0 && self.moved.len() == 0 && !self.due(block)
    }

    fn due(&self, block: usize) -> bool {
        (self.waiting.first()).is_some_and(|w| w.at < self.first.saturating_add(block as i64))
    }

    /// The levels the change being put in force moves are marked here.
    pub fn moved(&mut self) -> &mut Moved {
        &mut self.moved
    }

    /// The settings of the changes that wait, and what was made for them, in the order they
    /// take effect.
    pub fn waiting(&self) -> impl Iterator<Item = (&Settings, &Prepared)> {
        self.waiting.iter().map(|w| (&*w.s, &w.made))
    }

    /// Every change still waiting is let go (they are in the one put in force now).
    pub fn forget(&mut self) {
        self.waiting.clear();
    }

    /// `block` samples have been run.
    pub fn ran(&mut self, block: usize) {
        self.ran += block as u64;
        self.first = self.first.saturating_add(block as i64);
        self.left = self.left.saturating_sub(block as u64);
    }
}

impl Desk {
    /// The number of the next block's first sample, on the timeline the desk's blocks are
    /// numbered by. Set by whoever runs them ([`Desk::begins_at`]), else counted from 0.
    pub fn next_sample(&self) -> i64 {
        self.events.first
    }

    /// The next block's first sample has number `first`. Numbers that go back (another
    /// clock, or its time was set) leave no waiting change behind for a time that may never
    /// come: it takes effect with this block.
    pub fn begins_at(&mut self, first: i64) {
        if first < self.events.first {
            for w in &mut self.events.waiting {
                w.at = first;
            }
        }
        self.events.first = first;
    }

    /// What is in force now and what waits for its sample, into `t`, made before
    /// ([`Timeline::default`]): only counts go up here.
    pub fn timeline_into(&self, t: &mut Timeline) {
        t.now = Some(self.settings.clone());
        t.waiting.clear();
        t.waiting.extend(self.events.waiting.iter().map(|w| Later {
            at: w.at,
            s: w.s.clone(),
            over: w.over,
        }));
    }

    /// [`Desk::set_shared_with`] at sample `at` of the desk's timeline (`None`, or one gone
    /// by: at the next block's first), and after it the changes for later samples in `room`
    /// ([`Room::then`]); where the sample of one of those has gone by meanwhile, that one is
    /// in force at once instead. Gives what it replaced; `None` while it waits for its
    /// sample, and then that comes with a later change, in its `room`. Takes and frees no
    /// memory for the waiting.
    pub fn set_shared_at(
        &mut self,
        at: Option<i64>,
        s: Arc<Settings>,
        slow: bool,
        made: Prepared,
        room: &mut Room,
    ) -> Option<Replaced> {
        let over = slow.then(|| self.take_fade());
        let e = &mut self.events;
        room.spent.append(&mut e.spent);
        let first = e.first;
        let at = at.filter(|n| *n > first);
        let mut new = Waiting {
            at: at.unwrap_or(first),
            s,
            over,
            made,
        };
        // (Those said before are held by the desk, by a change that waits or by `room`: only
        // a count goes down here.)
        let newest = room.after.last().map_or(&new.s, |w| &w.s).clone();
        drop(self.said.put_settings(newest));
        let keep = at.map_or(0, |n| e.waiting.iter().take_while(|w| w.at < n).count());
        // The last whose sample went by while it was on its way has all before it in it: that
        // one in place of this, which goes back in `room`.
        let gone = room.after.iter().take_while(|w| w.at <= first).count();
        if at.is_none() && gone > 0 {
            std::mem::swap(&mut new, &mut room.after[gone - 1]);
            new.over = new.over.or(over);
        }
        let later = room.after.drain(gone..);
        // All places taken: this one goes with the next after it, or, as the last, the one
        // before goes with it.
        let after = later.len();
        let places = EVENTS - after;
        let with_next = at.is_some() && after > 0 && keep >= places;
        let own = usize::from(at.is_some() && !with_next);
        room.dropped
            .extend(e.waiting.drain(keep.min(places - own)..));
        let mut now = None;
        if at.is_none() {
            now = Some(new);
        } else if with_next {
            room.dropped.push(new);
        } else {
            e.waiting.push(new);
        }
        e.waiting.extend(later);
        now.map(|w| self.put_in_place(w.s, w.over, w.made))
    }

    /// The parts of the next block, the changes whose sample is in it put in force. The last
    /// part is by the settings as they are then. Handed back with [`Desk::done_spans`].
    pub(super) fn take_spans(&mut self) -> Vec<Span> {
        let mut spans = std::mem::take(&mut self.events.spans);
        let block = self.block;
        let mut from = 0;
        while self.events.due(block) {
            let w = self.events.waiting.remove(0);
            let offset = usize::try_from(w.at - self.events.first).unwrap_or(0);
            if offset > from {
                spans.push(self.span(from, offset));
                from = offset;
            }
            // (Held here until the next change takes it along: at most as many as wait.)
            let old = self.put_in_place(w.s, w.over, w.made);
            self.events.spent.push(old);
        }
        spans.push(self.span(from, block));
        spans
    }

    fn span(&mut self, from: usize, to: usize) -> Span {
        let e = &mut self.events;
        let moved = std::mem::take(&mut e.moved);
        if moved.len() > 0 {
            e.left = e.left.max(from as u64 + u64::from(moved.len()));
        }
        Span {
            s: self.settings.clone(),
            from,
            to,
            at: e.ran + from as u64,
            block: self.block as u32,
            moved,
        }
    }

    /// The block's parts given back once it is mixed. (Their settings are held by the desk,
    /// or among what is to be handed back: only counts go down.)
    pub(super) fn done_spans(&mut self, mut spans: Vec<Span>) {
        spans.clear();
        self.events.spans = spans;
    }
}
