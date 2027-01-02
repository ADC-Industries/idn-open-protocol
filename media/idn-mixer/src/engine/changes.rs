//! The settings' changes on their way to the desk.
//!
//! The desk takes one ask a block, and a change takes two: what it needs made ahead, then
//! the change itself. So changes don't queue one behind the other. While one is being put
//! in force, all that come meanwhile are made on top of each other, each on what the one
//! before left (the newest value of a setting wins), and go to the desk as one change, at
//! one sample. However many come, a change is in force after the one under way and its own:
//! four asks, as many blocks, while nothing waits for a later sample. The desk's thread has
//! no more to do for it: one ask a block, whatever the changes are.
//!
//! Whoever makes a change waits until it is in force; the first that finds none under way
//! puts it there, for the others too. One with a sample or a fade of its own, and a move
//! played back, goes alone ([`Changes::alone`]).
//!
//! A change that can't be put in force is in all that were made on top of it. Those are made
//! once more, on the settings that are in force, one by one in the order they came, before
//! any newer one: only the one that fails by itself is told so. So a change is a function
//! that may be called twice; what the first call gave is then nowhere in force.

use super::*;
use idn_common::sync::CondvarOk as _;
use std::collections::BTreeSet;
use std::sync::{Condvar, MutexGuard, OnceLock};

/// What became of a change.
enum Became {
    InForce,
    /// Not in force, and why.
    Failed(String),
    /// Not in force, for one that failed beside it or before it: to be made once more.
    Undone,
}

/// [`Became`], for all who wait for it.
type Told = Arc<OnceLock<Became>>;

/// The change that goes to the desk next: from the settings `before`, which are said of the
/// desk by then, to `s`.
struct Next {
    before: Arc<Settings>,
    s: Arc<Settings>,
    told: Told,
    /// Those in it, by their numbers.
    who: Vec<u64>,
}

/// Whose turn it is.
#[derive(Default)]
struct Turns {
    /// Being put in force, by one of those who wait for it.
    putting: Option<Arc<Settings>>,
    /// Joined by all that come while another is being put in force.
    next: Option<Next>,
    /// How many wait to change the desk alone: no more join before them.
    alone: usize,
    /// The changes numbered so far, in the order they came.
    count: u64,
    /// Those to be made once more: the first has its turn, and no more join before them.
    again: BTreeSet<u64>,
}

/// Whether settings can't be put in force, for the tests.
#[cfg(test)]
type Fails = Box<dyn Fn(&Settings) -> bool + Send>;

/// See the module's text. Always taken before `desk`, never while it is held.
#[derive(Default)]
pub(super) struct Changes {
    turns: Mutex<Turns>,
    moved: Condvar,
    #[cfg(test)]
    fails: Mutex<Option<Fails>>,
}

/// The desk's settings held still ([`Changes::alone`]), until dropped.
pub(super) struct Alone<'a> {
    changes: &'a Changes,
    turns: Option<MutexGuard<'a, Turns>>,
}

impl Drop for Alone<'_> {
    fn drop(&mut self) {
        if let Some(mut t) = self.turns.take() {
            t.alone -= 1;
        }
        self.changes.moved.notify_all();
    }
}

/// A change being put in force: those who wait for it are told, and the next has its turn,
/// also when the thread that does it panics.
struct Putting<'a> {
    changes: &'a Changes,
    sh: &'a Shared,
    s: Arc<Settings>,
    told: Told,
    who: Vec<u64>,
    /// The change of the thread that does it.
    own: u64,
    done: Option<Result<(), String>>,
}

impl Drop for Putting<'_> {
    fn drop(&mut self) {
        let mut t = self.changes.turns.lock_ok();
        t.putting = None;
        let became = match self.done.take() {
            Some(Ok(())) => Became::InForce,
            // (Panicked with it in force already: not made twice.)
            None if Arc::ptr_eq(&self.sh.said.settings(), &self.s) => Became::InForce,
            Some(Err(e)) if self.who.len() == 1 => Became::Failed(e),
            // Which of several failed isn't known. (A thread that panics makes nothing more.)
            done => {
                let ends = done.is_none();
                let again = self.who.iter().filter(|n| !ends || **n != self.own);
                t.again.extend(again);
                Became::Undone
            }
        };
        // (Those made on top of one that failed have it in them.)
        if !matches!(became, Became::InForce)
            && let Some(n) = t.next.take()
        {
            t.again.extend(n.who);
            let _ = n.told.set(Became::Undone);
        }
        let _ = self.told.set(became);
        drop(t);
        self.changes.moved.notify_all();
    }
}

/// The turn of a change made once more, until dropped: the next one has it then.
struct Again<'a> {
    changes: &'a Changes,
    no: u64,
}

impl Drop for Again<'_> {
    fn drop(&mut self) {
        self.changes.turns.lock_ok().again.remove(&self.no);
        self.changes.moved.notify_all();
    }
}

impl Changes {
    /// The newest settings: those on their way to the desk, else what is said of it.
    pub(super) fn newest(&self, sh: &Shared) -> Arc<Settings> {
        newest(&self.turns.lock_ok(), sh)
    }

    /// Changes the settings with `change`, made on the newest of them, together with all
    /// other changes that wait; returns once it is in force. Refused by `change`, or while
    /// an export runs, it changes nothing. (`change` is called again where what it was made on
    /// couldn't be put in force.)
    pub(super) fn join(
        &self,
        sh: &Shared,
        mut change: impl FnMut(&Arc<Settings>) -> Result<Arc<Settings>, String>,
    ) -> Result<(), String> {
        let mut t = self.turns.lock_ok();
        while t.alone > 0 || !t.again.is_empty() {
            t = self.moved.wait_ok(t);
        }
        if sh.render.running() {
            return Err(render::BUSY.into());
        }
        let before = newest(&t, sh);
        let s = change(&before)?;
        let no = t.count;
        t.count += 1;
        let told = match &mut t.next {
            Some(n) => {
                n.s = s;
                n.who.push(no);
                n.told.clone()
            }
            None => {
                let told = Told::default();
                t.next = Some(Next {
                    before,
                    s,
                    told: told.clone(),
                    who: vec![no],
                });
                told
            }
        };
        loop {
            match told.get() {
                Some(Became::InForce) => return Ok(()),
                Some(Became::Failed(e)) => return Err(e.clone()),
                Some(Became::Undone) => return self.once_more(sh, t, no, change),
                None => {}
            }
            if t.putting.is_none()
                && let Some(next) = t.next.take()
            {
                t.putting = Some(next.s.clone());
                drop(t);
                let mut putting = Putting {
                    changes: self,
                    sh,
                    s: next.s.clone(),
                    told: next.told,
                    who: next.who,
                    own: no,
                    done: None,
                };
                putting.done = Some(put(sh, None, &next.before, next.s, false));
                drop(putting);
                t = self.turns.lock_ok();
            } else {
                t = self.moved.wait_ok(t);
            }
        }
    }

    /// Change `no`, one of those to be made once more, by itself in its turn. (With the lock
    /// let go: until it is done nobody else changes the settings.)
    fn once_more(
        &self,
        sh: &Shared,
        mut t: MutexGuard<'_, Turns>,
        no: u64,
        change: impl FnOnce(&Arc<Settings>) -> Result<Arc<Settings>, String>,
    ) -> Result<(), String> {
        while t.again.first() != Some(&no) {
            t = self.moved.wait_ok(t);
        }
        drop(t);
        let _turn = Again { changes: self, no };
        let before = sh.said.settings();
        let s = change(&before)?;
        put(sh, None, &before, s, false)
    }

    /// Waits until every change made before is in force, and lets nobody change the settings
    /// until what it gives is dropped.
    pub(super) fn alone(&self) -> Alone<'_> {
        let mut t = self.turns.lock_ok();
        t.alone += 1;
        // (Those who made them put them in force.)
        while t.putting.is_some() || t.next.is_some() || !t.again.is_empty() {
            t = self.moved.wait_ok(t);
        }
        Alone {
            changes: self,
            turns: Some(t),
        }
    }

    /// A change by itself, from sample `at` ([`put_in_force`]), its levels slowly with
    /// `slow`. While an export runs only its own moves are taken.
    pub(super) fn change_alone(
        &self,
        sh: &Shared,
        at: Option<i64>,
        slow: bool,
        change: impl FnOnce(&Arc<Settings>) -> Result<Arc<Settings>, String>,
    ) -> Result<(), String> {
        let _turn = self.alone();
        if sh.render.running() && !moves::replaying() {
            return Err(render::BUSY.into());
        }
        let before = sh.said.settings();
        let s = change(&before)?;
        put(sh, at, &before, s, slow)
    }
}

fn newest(t: &Turns, sh: &Shared) -> Arc<Settings> {
    let on_the_way = t.next.as_ref().map(|n| &n.s).or(t.putting.as_ref());
    on_the_way.cloned().unwrap_or_else(|| sh.said.settings())
}

/// Puts `s` in force in place of `before`, and tells those who keep something of the
/// settings: in this change's turn, so what they keep is never an older one's.
fn put(
    sh: &Shared,
    at: Option<i64>,
    before: &Arc<Settings>,
    s: Arc<Settings>,
    slow: bool,
) -> Result<(), String> {
    #[cfg(test)]
    if let Some(fails) = &*sh.editing.fails.lock_ok()
        && fails(&s)
    {
        return Err(tests::CANNOT_BE.into());
    }
    let (iem_meter_hz, iem_frame_ms, behind_ms) = (s.iem_meter_hz, s.iem_frame_ms, s.behind_ms);
    let mdns_fallback = s.mdns_fallback.unwrap_or(sh.cfg.mdns_fallback);
    // (What it needs is made here first, and what it replaces freed here, below.)
    let old = put_in_force(sh, at, before, s, slow)?;
    // To the mix moves' writer while it records (§M.35).
    moves::changed(sh, before);
    sh.iem_meter_hz.store(iem_meter_hz, Ordering::Relaxed);
    sh.iem.set_frame_ms(iem_frame_ms);
    sh.behind.set_threshold_ms(behind_ms);
    sh.mdns_fallback.set(mdns_fallback);
    drop(old);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why the tests' settings can't be put in force.
    pub(super) const CANNOT_BE: &str = "cannot be put in force";

    /// How the change that is wrong goes wrong.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Wrong {
        /// By itself, the others on top of it.
        Alone,
        /// Together with the others, behind another change.
        Among,
        /// Its thread panics.
        Panics,
    }

    /// A change that can't be put in force is told so, and only that one: those made on top
    /// of it, or with it, are in force when they return, each once, the latest last.
    fn only_the_wrong_one_fails(wrong: Wrong) {
        const WAITS: Duration = Duration::from_secs(20);
        let c = pretend::desk("wrong change", 8, 128);
        let clock = pretend::Clock::begin(&c);
        let sh = &*c.shared;
        let before = sh.said.settings();
        // (The first that is put in force waits there until the others have come.)
        let go = Arc::new(AtomicBool::new(false));
        let gone = go.clone();
        *sh.editing.fails.lock_ok() = Some(Box::new(move |s: &Settings| {
            let since = Instant::now();
            while !gone.load(Ordering::Acquire) && since.elapsed() < WAITS {
                std::thread::sleep(Duration::from_millis(1));
            }
            let is_it = s.channels[7].mute;
            assert!(!is_it || wrong != Wrong::Panics, "as the test wants it");
            is_it
        }));
        let came = |putting: bool, waiting: usize| {
            let since = Instant::now();
            loop {
                let t = sh.editing.turns.lock_ok();
                let who = t.next.as_ref().map_or(0, |n| n.who.len());
                if (t.putting.is_some(), who) == (putting, waiting) {
                    return;
                }
                drop(t);
                assert!(since.elapsed() < WAITS, "{who} came");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let make = |ch: usize, is_it: bool| {
            change_settings(sh, false, |s| {
                s.channels[0].fader = -10.0 - ch as f32;
                s.channels[ch].fader = -5.0;
                // (Turned over and taken down: seen if it is done twice.)
                s.main.mute = !s.main.mute;
                s.main.fader -= 1.0;
                s.channels[7].mute |= is_it;
                Ok(())
            })
        };
        let make = &make;
        std::thread::scope(|threads| {
            let first = usize::from(wrong == Wrong::Among);
            let another = (first == 1).then(|| {
                let t = threads.spawn(move || make(4, false));
                came(true, 0);
                t
            });
            let a = threads.spawn(move || make(1, true));
            came(true, first);
            let b = threads.spawn(move || make(2, false));
            came(true, first + 1);
            let d = threads.spawn(move || make(3, false));
            came(true, first + 2);
            go.store(true, Ordering::Release);
            while !(a.is_finished() && b.is_finished() && d.is_finished()) {
                clock.block();
                std::thread::sleep(Duration::from_millis(1));
            }
            match a.join() {
                Ok(done) => assert_eq!(done, Err(CANNOT_BE.to_owned())),
                Err(_) => assert_eq!(wrong, Wrong::Panics),
            }
            assert_eq!(b.join().unwrap(), Ok(()));
            assert_eq!(d.join().unwrap(), Ok(()));
            if let Some(t) = another {
                assert_eq!(t.join().unwrap(), Ok(()));
            }
        });
        let s = sh.said.settings();
        assert_eq!(s.channels[0].fader, -13.0, "the latest");
        assert_eq!(s.channels[1].fader, before.channels[1].fader);
        assert_eq!((s.channels[2].fader, s.channels[3].fader), (-5.0, -5.0));
        assert!(!s.channels[7].mute);
        let done = if wrong == Wrong::Among { 3 } else { 2 };
        assert_eq!(s.main.fader, before.main.fader - done as f32);
        assert_eq!(s.main.mute, before.main.mute ^ (done == 3));
        assert!(Arc::ptr_eq(&s, &sh.desk.lock_ok().settings_arc()));
        let state = c.state();
        assert_eq!(state["settings"]["channels"][2]["fader"], -5.0);
        // None waits, and the next change is taken as ever.
        let t = sh.editing.turns.lock_ok();
        assert!(t.putting.is_none() && t.next.is_none() && t.again.is_empty());
        drop(t);
        make(5, false).unwrap();
        assert_eq!(sh.said.settings().channels[5].fader, -5.0);
    }

    #[test]
    fn those_made_on_top_of_one_that_fails_are_in_force() {
        only_the_wrong_one_fails(Wrong::Alone);
    }

    #[test]
    fn of_several_together_only_the_one_that_fails_does() {
        only_the_wrong_one_fails(Wrong::Among);
    }

    #[test]
    fn those_made_on_top_of_one_that_panics_are_in_force() {
        only_the_wrong_one_fails(Wrong::Panics);
    }
}
