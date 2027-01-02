//! Changes handed to a sound thread, and what they replaced handed back.
//!
//! A sound thread owns what it runs. Whoever wants it changed makes the change ready
//! elsewhere (that may take memory and time), posts it here, and the sound thread takes
//! it between two blocks, puts it in force and hands back what it replaced, to be freed
//! elsewhere too.
//!
//! - The sound thread never waits: it only tries the two slots, and what it could not
//!   hand back at once it keeps for its next block. It takes no memory and gives none
//!   back: a change travels in the box it was posted in, and so does the answer.
//! - A change is in force exactly once: by the sound thread, or by its sender, who can
//!   take back a change that was not taken (the sound thread stands still, or has
//!   ended) and put it in force itself.
//! - A sender learns what became of its change, also when the sound thread ended with
//!   it in hand.
//! - Changes are taken one at a time, in the order they were posted. A few answers can
//!   wait to be fetched ([`ANSWERS`]), so a sender that is slow to fetch its own holds
//!   up nobody else's change.
//!
//! Nothing here waits or reads a clock: a sender asks again ([`Mail::answer`]) as often
//! and for as long as it sees fit.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, TryLockError};

/// A change on its way, with room for the answer.
struct Letter<M, R> {
    turn: u64,
    change: Option<M>,
    answer: Option<R>,
}

/// What a sound thread could not hand back yet. It keeps it from block to block.
pub struct Kept<M, R>(Option<Box<Letter<M, R>>>);

impl<M, R> Kept<M, R> {
    /// Nothing kept.
    pub fn none() -> Self {
        Self(None)
    }
}

impl<M, R> Default for Kept<M, R> {
    fn default() -> Self {
        Self::none()
    }
}

/// A posted change, for asking what became of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    turn: u64,
}

/// A change that was not posted. It comes back.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused<M> {
    /// No sound thread takes changes now: the sender puts it in force itself.
    NotTaken(M),
    /// Another change waits to be taken: once more in a moment.
    Full(M),
}

/// What became of a posted change.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer<R> {
    /// In force. What it replaced.
    Done(R),
    /// In force, but the sound thread ended before it handed back what was replaced.
    DoneLost,
    /// The sound thread ended with the change in hand and not in force. The change is
    /// gone: the sender makes it again.
    Lost,
}

/// One sound thread's changes: see the module's text.
pub struct Mail<M, R> {
    posted: Mutex<Option<Box<Letter<M, R>>>>,
    /// Answers not fetched yet: [`ANSWERS`] at the most, their room made at the start.
    done: Mutex<Vec<Box<Letter<M, R>>>>,
    /// A sound thread runs, and takes changes.
    alive: AtomicBool,
    taking: AtomicBool,
    /// How many times a sound thread has begun.
    run: AtomicU64,
    /// The turn given last, and the turn put in force last.
    turns: AtomicU64,
    in_force: AtomicU64,
    /// How many changes sound threads have put in force.
    count: AtomicU64,
    /// The turn taken last, and the run that took it.
    taken_turn: AtomicU64,
    taken_run: AtomicU64,
    /// Turns that went with a sound thread that ended with them in hand and not in
    /// force: the last [`LOST`] of them, their room made at the start.
    lost: Mutex<Vec<u64>>,
}

/// How many changes lost with ended sound threads are remembered as lost.
const LOST: usize = 64;

/// How many answers can wait to be fetched before the sound thread keeps the next one
/// (and takes no further change until it could hand that one back).
pub const ANSWERS: usize = 8;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A sound thread's run: while it lasts changes may be posted. Dropped when the thread
/// ends, also when it ends badly.
pub struct Run<'a, M, R>(&'a Mail<M, R>);

impl<M, R> Drop for Run<'_, M, R> {
    fn drop(&mut self) {
        self.0.taking.store(false, Ordering::Release);
        self.0.alive.store(false, Ordering::Release);
    }
}

impl<M, R> Default for Mail<M, R> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M, R> Mail<M, R> {
    /// No sound thread yet: every change is refused as [`Refused::NotTaken`].
    pub fn new() -> Self {
        Self {
            posted: Mutex::new(None),
            done: Mutex::new(Vec::with_capacity(ANSWERS)),
            alive: AtomicBool::new(false),
            taking: AtomicBool::new(false),
            run: AtomicU64::new(0),
            turns: AtomicU64::new(0),
            in_force: AtomicU64::new(0),
            count: AtomicU64::new(0),
            taken_turn: AtomicU64::new(0),
            taken_run: AtomicU64::new(0),
            lost: Mutex::new(Vec::with_capacity(LOST)),
        }
    }

    /// The sound thread begins. Keep what comes back for as long as it runs.
    pub fn begin(&self) -> Run<'_, M, R> {
        // What the run before took and did not put in force went with it: remembered,
        // for the sender that asks only after this run has taken further changes.
        let taken = self.taken_turn.load(Ordering::Acquire);
        if taken > self.in_force.load(Ordering::Acquire) {
            let mut lost = lock(&self.lost);
            if !lost.contains(&taken) {
                if lost.len() == LOST {
                    lost.remove(0);
                }
                lost.push(taken);
            }
        }
        self.run.fetch_add(1, Ordering::AcqRel);
        self.alive.store(true, Ordering::Release);
        Run(self)
    }

    /// Whether a sound thread takes changes now.
    pub fn taken(&self) -> bool {
        self.taking.load(Ordering::Acquire)
    }

    /// How many changes sound threads have put in force.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Acquire)
    }

    /// On the sound thread, between two blocks: hands back what is kept, and, while
    /// `takes`, puts a posted change in force with `apply`, which gives what it
    /// replaced. Say `takes` false while the thread runs no blocks of its own (the
    /// senders then put their changes in force themselves).
    ///
    /// Never waits, takes no memory. True when a change was put in force.
    pub fn turn(&self, kept: &mut Kept<M, R>, takes: bool, apply: impl FnOnce(M) -> R) -> bool {
        self.taking.store(takes, Ordering::Release);
        self.hand_back(kept);
        // (One at a time: the answer before is handed back first.)
        if !takes || kept.0.is_some() {
            return false;
        }
        // (A lock left poisoned is taken all the same: "held by another" for ever
        // would mean that no change is put in force again.)
        let letter = match self.posted.try_lock() {
            Ok(mut slot) => slot.take(),
            Err(TryLockError::Poisoned(p)) => p.into_inner().take(),
            Err(TryLockError::WouldBlock) => None,
        };
        let Some(mut letter) = letter else {
            return false;
        };
        let Some(change) = letter.change.take() else {
            return false;
        };
        let turn = letter.turn;
        // (The run before the turn: whoever reads the turn finds the run that took it.)
        self.taken_run
            .store(self.run.load(Ordering::Acquire), Ordering::Release);
        self.taken_turn.store(turn, Ordering::Release);
        // (Kept from here on: should `apply` end the thread, the letter goes with it
        // and its sender is told so.)
        kept.0 = Some(letter);
        let answer = apply(change);
        if let Some(letter) = &mut kept.0 {
            letter.answer = Some(answer);
        }
        self.in_force.store(turn, Ordering::Release);
        self.count.fetch_add(1, Ordering::AcqRel);
        self.hand_back(kept);
        true
    }

    fn hand_back(&self, kept: &mut Kept<M, R>) {
        if kept.0.is_none() {
            return;
        }
        let slot = match self.done.try_lock() {
            Ok(slot) => Some(slot),
            Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        };
        if let Some(mut slot) = slot
            && slot.len() < ANSWERS
            && let Some(letter) = kept.0.take()
        {
            slot.push(letter);
        }
    }

    /// Posts a change for the sound thread's next block.
    pub fn post(&self, change: M) -> Result<Ticket, Refused<M>> {
        if !self.taken() {
            return Err(Refused::NotTaken(change));
        }
        let mut slot = lock(&self.posted);
        if slot.is_some() {
            return Err(Refused::Full(change));
        }
        let turn = self.turns.fetch_add(1, Ordering::AcqRel) + 1;
        *slot = Some(Box::new(Letter {
            turn,
            change: Some(change),
            answer: None,
        }));
        Ok(Ticket { turn })
    }

    /// What became of the change, if that is known by now. `None`: it waits to be
    /// taken, or the sound thread has it and has not handed it back yet.
    pub fn answer(&self, ticket: &Ticket) -> Option<Answer<R>> {
        let handed_back = || {
            let mut slot = lock(&self.done);
            let at = slot.iter().position(|l| l.turn == ticket.turn)?;
            slot.swap_remove(at).answer.take()
        };
        if let Some(answer) = handed_back() {
            return Some(Answer::Done(answer));
        }
        let taken = self.taken_turn.load(Ordering::Acquire);
        if ticket.turn > taken {
            // Not taken: it waits for this run or the next, or for its sender to take
            // it back.
            return None;
        }
        if ticket.turn == taken {
            let by = self.taken_run.load(Ordering::Acquire);
            if self.alive.load(Ordering::Acquire) && self.run.load(Ordering::Acquire) == by {
                // In the hand of a sound thread that runs: also one that began after
                // the change was posted.
                return None;
            }
            // The thread that took it has ended. (Looked at once more: it may have
            // handed the answer back as its last deed.)
            if let Some(answer) = handed_back() {
                return Some(Answer::Done(answer));
            }
            return Some(if self.in_force.load(Ordering::Acquire) >= ticket.turn {
                Answer::DoneLost
            } else {
                Answer::Lost
            });
        }
        // A later change was taken since: this one was dealt with before. (Looked at
        // once more: it may have been handed back between the two looks.)
        if let Some(answer) = handed_back() {
            return Some(Answer::Done(answer));
        }
        Some(if lock(&self.lost).contains(&ticket.turn) {
            Answer::Lost
        } else {
            Answer::DoneLost
        })
    }

    /// Takes back a change the sound thread has not taken: the sender then puts it in
    /// force itself. `None`: it was taken (ask for its [`Mail::answer`]).
    pub fn take_back(&self, ticket: &Ticket) -> Option<M> {
        let mut slot = lock(&self.posted);
        if slot.as_ref().is_some_and(|l| l.turn == ticket.turn) {
            slot.take().and_then(|mut l| l.change.take())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sound thread's side only tries its slots: with either of them held by
    /// another (a sender that was stopped in the middle), it goes on at once, and
    /// what it could not hand back it hands back at its next block.
    #[test]
    fn the_sound_thread_never_waits_for_a_sender() {
        let mail: Mail<u32, u32> = Mail::new();
        let _run = mail.begin();
        let mut kept = Kept::none();
        assert!(!mail.turn(&mut kept, true, |c| c));
        let ticket = mail.post(7).expect("posted");
        {
            // A sender holds the slot of posted changes: none is taken this block.
            let _held = lock(&mail.posted);
            assert!(!mail.turn(&mut kept, true, |c| c + 1));
        }
        {
            // A sender holds the slot of answers: the change is put in force, and its
            // answer kept.
            let _held = lock(&mail.done);
            assert!(mail.turn(&mut kept, true, |c| c + 1));
            assert!(kept.0.is_some());
        }
        assert_eq!(mail.answer(&ticket), None, "not handed back yet");
        assert!(!mail.turn(&mut kept, true, |c| c + 1));
        assert!(kept.0.is_none());
        assert_eq!(mail.answer(&ticket), Some(Answer::Done(8)));
        assert_eq!(mail.count(), 1);
    }

    /// A sender that is slow to fetch its answer holds up nobody: the next changes are
    /// taken and answered meanwhile, each answer found by its own ticket. Only with as
    /// many answers waiting as there is room for does the sound thread keep one, and
    /// take no further change until it could hand that one back.
    #[test]
    fn a_slow_sender_holds_up_nobody() {
        let mail: Mail<u32, u32> = Mail::new();
        let _run = mail.begin();
        let mut kept = Kept::none();
        mail.turn(&mut kept, true, |c| c);
        let first = mail.post(1).expect("posted");
        assert!(mail.turn(&mut kept, true, |c| c * 10));
        // (Its answer lies there, not fetched.)
        let second = mail.post(2).expect("posted");
        assert_eq!(mail.post(3), Err(Refused::Full(3)));
        assert!(mail.turn(&mut kept, true, |c| c * 10));
        assert!(kept.0.is_none());
        assert_eq!(mail.answer(&second), Some(Answer::Done(20)));
        // The room for answers filled up by senders that don't fetch theirs.
        let mut tickets = vec![first];
        for c in 0..ANSWERS as u32 - 1 {
            tickets.push(mail.post(100 + c).expect("posted"));
            assert!(mail.turn(&mut kept, true, |c| c));
            assert!(kept.0.is_none());
        }
        let over = mail.post(7).expect("posted");
        assert!(mail.turn(&mut kept, true, |c| c));
        assert!(kept.0.is_some(), "no room: kept");
        let waits = mail.post(8).expect("posted");
        assert!(!mail.turn(&mut kept, true, |c| c), "none taken meanwhile");
        assert_eq!(mail.answer(&over), None);
        assert_eq!(mail.answer(&tickets[0]), Some(Answer::Done(10)));
        assert!(
            mail.turn(&mut kept, true, |c| c),
            "handed back, the next taken"
        );
        assert_eq!(mail.answer(&over), Some(Answer::Done(7)));
        assert!(!mail.turn(&mut kept, true, |c| c));
        assert_eq!(mail.answer(&waits), Some(Answer::Done(8)));
        assert_eq!(mail.answer(&tickets[3]), Some(Answer::Done(102)));
    }

    /// A change posted to a sound thread that ended before it took it is taken by the
    /// next: its sender is not told it was lost while that thread has it in hand, so
    /// it is not made a second time.
    #[test]
    fn a_change_taken_by_the_next_thread_is_not_called_lost() {
        let mail: Mail<u32, u32> = Mail::new();
        let mut kept = Kept::none();
        let ticket = {
            let _run = mail.begin();
            mail.turn(&mut kept, true, |c| c);
            mail.post(5).expect("posted")
        };
        assert_eq!(
            mail.answer(&ticket),
            None,
            "it waits: to be taken back, or taken"
        );
        let _run = mail.begin();
        assert!(mail.turn(&mut kept, true, |c| {
            // (Asked while the change is being put in force.)
            assert_eq!(mail.answer(&ticket), None);
            c + 1
        }));
        assert_eq!(mail.answer(&ticket), Some(Answer::Done(6)));
    }

    /// A change that went with its sound thread stays lost for its sender, also when
    /// it asks only after the next thread has put later changes in force.
    #[test]
    fn a_lost_change_stays_lost_after_later_ones() {
        let mail: Mail<u32, u32> = Mail::new();
        let lost = {
            let run = mail.begin();
            let mut kept = Kept::none();
            mail.turn(&mut kept, true, |c| c);
            let ticket = mail.post(1).expect("posted");
            // The thread ends with the change in hand: neither in force nor answered.
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                mail.turn(&mut kept, true, |_| panic!("the sound thread ends"));
            }));
            assert!(ended.is_err());
            drop(run);
            ticket
        };
        let _run = mail.begin();
        let mut kept = Kept::none();
        mail.turn(&mut kept, true, |c| c);
        let later = mail.post(2).expect("posted");
        assert!(mail.turn(&mut kept, true, |c| c));
        assert_eq!(mail.answer(&later), Some(Answer::Done(2)));
        assert_eq!(mail.answer(&lost), Some(Answer::Lost));
    }
}
