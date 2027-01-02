//! The input card's way into the desk: its callback writes the rings and says how far they
//! go, and the desk's thread reads both. Neither waits for the other, and neither takes
//! memory: each opening of a card has rings of its own, made before the card is opened, and
//! the desk's thread changes to them once there is sound in them.

use super::{Inner, Moment, RING};
use idn_common::fine_wait::Waker;
use idn_common::sync::LockOk as _;
use idn_open_protocol::api::AudioBlock;
use idn_sound::delay::{LearnSettings, Learned};
use idn_sound::ring::{Reader, Writer, ring};
use idn_sound::time::{Account, Clock, Ns, SampleNo, length_ns};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering, fence};

/// The newest sound the input card gave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Latest {
    /// The number after its last sample.
    pub(super) end: SampleNo,
    /// What its account says was added since it was taken, in nanoseconds.
    pub(super) added_ns: i64,
    /// How much of that is the length of the card's own block: its first sample waited
    /// for its last.
    pub(super) block_ns: i64,
    /// How late beyond that the card's blocks are handed over, as learned.
    pub(super) need_ns: i64,
    pub(super) clock: Clock,
    /// When it was handed over, on this machine's steady clock.
    pub(super) at_mono: i64,
    /// How many channels the card gave.
    pub(super) channels: usize,
}

const WORDS: usize = 8;

impl Latest {
    fn words(&self) -> [u64; WORDS] {
        let (kind, name) = match self.clock {
            Clock::Unlocked => (0, 0),
            Clock::Site(name) => (1, name),
            Clock::Own(name) => (2, name),
            Clock::Counted(name) => (3, name),
        };
        [
            self.end as u64,
            self.added_ns as u64,
            self.need_ns as u64,
            kind,
            name,
            self.at_mono as u64,
            self.channels as u64,
            self.block_ns as u64,
        ]
    }

    fn from_words(w: [u64; WORDS]) -> Self {
        Self {
            end: w[0] as i64,
            added_ns: w[1] as i64,
            block_ns: w[7] as i64,
            need_ns: w[2] as i64,
            clock: match w[3] {
                1 => Clock::Site(w[4]),
                2 => Clock::Own(w[4]),
                3 => Clock::Counted(w[4]),
                _ => Clock::Unlocked,
            },
            at_mono: w[5] as i64,
            channels: w[6] as usize,
        }
    }
}

/// [`Latest`] as the card's callback leaves it and others read it, with no lock: two
/// copies, one read while the other is written. A callback stopped half-way holds up
/// nobody.
#[derive(Default)]
pub(super) struct Newest {
    /// The copy to read.
    at: AtomicUsize,
    copies: [Copied; 2],
}

#[derive(Default)]
struct Copied {
    /// Odd while it is written; 0: never was.
    turn: AtomicU64,
    words: [AtomicU64; WORDS],
}

impl Newest {
    /// One writer at a time: the card's end has the only one ([`TakingEnd`]).
    fn put(&self, latest: &Latest) {
        let next = 1 - self.at.load(Ordering::Relaxed);
        let copy = &self.copies[next];
        let turn = copy.turn.load(Ordering::Relaxed);
        copy.turn.store(turn.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        for (to, word) in copy.words.iter().zip(latest.words()) {
            to.store(word, Ordering::Relaxed);
        }
        copy.turn.store(turn.wrapping_add(2), Ordering::Release);
        // Named last: who reads it finds in the rings what it tells of.
        self.at.store(next, Ordering::Release);
    }

    /// The newest put, never older than what an earlier call gave. `None` before the first.
    pub(super) fn get(&self) -> Option<Latest> {
        loop {
            let at = self.at.load(Ordering::Acquire);
            let copy = &self.copies[at];
            let turn = copy.turn.load(Ordering::Acquire);
            if turn == 0 {
                return None;
            }
            let mut words = [0; WORDS];
            for (to, from) in words.iter_mut().zip(&copy.words) {
                *to = from.load(Ordering::Relaxed);
            }
            fence(Ordering::Acquire);
            // (Still the one to read: a copy written whole but not named yet would be
            // followed by the one before it at the next call.)
            if turn.is_multiple_of(2)
                && self.at.load(Ordering::Acquire) == at
                && copy.turn.load(Ordering::Relaxed) == turn
            {
                return Some(Latest::from_words(words));
            }
            std::hint::spin_loop();
        }
    }
}

/// The desk's end of one opening of the input card.
pub(super) struct FromCard {
    pub(super) readers: Vec<Reader>,
    pub(super) newest: Arc<Newest>,
}

/// The card's end: lives on its callback.
#[doc(hidden)]
pub struct TakingEnd {
    inner: Arc<Inner>,
    writers: Vec<Writer>,
    newest: Arc<Newest>,
    /// How late the card hands its blocks over, and the clock of their numbers.
    learned: Learned,
    clock: Option<Clock>,
    /// The desk's clock thread, woken when sound comes in, and its count as last seen.
    desk: Option<Waker>,
    desk_turn: u64,
}

impl TakingEnd {
    /// For a card about to be opened. Makes the rings and leaves the desk its end of them:
    /// not on a sound thread.
    pub(super) fn new(inner: Arc<Inner>) -> Self {
        inner.bury();
        let (writers, readers) = (0..inner.inputs).map(|_| ring(RING)).unzip();
        let newest = Arc::new(Newest::default());
        *inner.newest.lock_ok() = Some(newest.clone());
        // (One the desk never took is freed here, with the lock let go.)
        let _unused = {
            let mut slot = inner.card.lock_ok();
            inner.card_waits.store(true, Ordering::Release);
            slot.replace(FromCard {
                readers,
                newest: newest.clone(),
            })
        };
        Self {
            inner,
            writers,
            newest,
            learned: Learned::new(LearnSettings::default()),
            clock: None,
            desk: None,
            desk_turn: 0,
        }
    }

    /// A block of the card, on its callback: into the rings, and the desk is woken. No
    /// memory is taken and nothing is waited for.
    pub fn block_at(&mut self, block: &AudioBlock, account: &Account, at: Moment) {
        let inner = &*self.inner;
        let len = block.channels.iter().map(|c| c.len()).min().unwrap_or(0);
        if len == 0 || account.rate != inner.rate {
            return;
        }
        for (writer, channel) in self.writers.iter_mut().zip(&block.channels) {
            writer.write(account.first, &channel[..len]);
        }
        if self.clock.replace(account.clock) != Some(account.clock) {
            self.learned.forget();
        }
        if at.clock == account.clock {
            // (Not what it lay here for because the desk's thread stood still as well.)
            let late = (at.now - account.earliest()).clamp(0, Ns::from(i64::MAX)) as i64;
            let stood = inner.still.within(at.now - Ns::from(late), at.now);
            self.learned.note(late - stood, at.now);
        }
        self.newest.put(&Latest {
            end: account.first + len as i64,
            added_ns: i64::from(account.added_ns),
            block_ns: length_ns(len as i64, account.rate),
            need_ns: self.learned.need(at.now),
            clock: account.clock,
            at_mono: at.mono,
            channels: block.channels.len(),
        });
        let turn = inner.desk_turn.load(Ordering::Acquire);
        if turn != self.desk_turn
            // (Being put there this moment: looked at again at the next block.)
            && let Some(desks) = inner.desks.try_lock_ok()
        {
            // (Never the last to let go of a thread's handle: the list keeps them all.)
            self.desk = desks.last().cloned();
            self.desk_turn = turn;
        }
        if let Some(desk) = &self.desk {
            desk.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn latest(n: i64) -> Latest {
        Latest {
            end: n,
            added_ns: -n,
            block_ns: 7 * n,
            need_ns: 3 * n,
            clock: Clock::Site(n as u64),
            at_mono: 5 * n,
            channels: n as usize,
        }
    }

    #[test]
    fn what_was_put_is_read_whole() {
        let newest = Newest::default();
        assert_eq!(newest.get(), None);
        for clock in [
            Clock::Unlocked,
            Clock::Site(7),
            Clock::Own(u64::MAX),
            Clock::Counted(7),
        ] {
            let one = Latest {
                clock,
                ..latest(-9)
            };
            newest.put(&one);
            assert_eq!(newest.get(), Some(one));
        }
    }

    /// Read beside a running writer: always one block's figures, never a mix of two, and
    /// never older than those read before.
    #[test]
    fn a_reader_beside_the_writer_never_sees_half_of_one() {
        let newest = Arc::new(Newest::default());
        let last = 200_000;
        let writer = {
            let newest = newest.clone();
            std::thread::spawn(move || (1..=last).for_each(|n| newest.put(&latest(n))))
        };
        let mut seen = 0;
        while seen < last {
            if let Some(one) = newest.get() {
                assert_eq!(one, latest(one.end));
                assert!(one.end >= seen, "{} after {seen}", one.end);
                seen = one.end;
            }
        }
        writer.join().expect("the writer");
    }
}
