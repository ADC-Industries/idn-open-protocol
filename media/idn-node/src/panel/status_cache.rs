//! The panel's status as last made, shared by every caller (the push channels, the long
//! polls, `GET /api/v1/state`): made by one caller at a time, outside the hold, the others
//! waiting for that one (code review 2026-12: the status was made with the hold taken,
//! and every caller, a version asked for included, waited behind it).

use idn_common::sync::{CondvarOk as _, LockOk as _};
use serde_json::Value;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// See the module's text.
#[derive(Default)]
pub(super) struct StatusCache {
    now: Mutex<Cached>,
    /// Told when a status was made, a making ended, or a change was made.
    news: Condvar,
}

#[derive(Default)]
struct Cached {
    /// When the last status was made, it (with its version), and its version.
    made: Option<(Instant, Value, u64)>,
    /// A caller is making it now: the others wait for it.
    making: bool,
    /// Goes up with every change made through the panel: a status begun before one isn't
    /// given again.
    changes: u64,
    /// Goes up with every status made and every change: what a long poll waits on.
    told: u64,
}

/// Ends a making however it ends (a panic in it included: the others don't wait for
/// good).
struct Making<'a>(&'a StatusCache);

impl Drop for Making<'_> {
    fn drop(&mut self) {
        self.0.now.lock_ok().making = false;
        self.0.news.notify_all();
    }
}

impl StatusCache {
    /// The status and its version: the last made, if made less than `fresh` ago and no
    /// change was made since; else made now by `make` (or by the caller making it
    /// already, waited for).
    pub(super) fn get(
        &self,
        fresh: Duration,
        make: impl FnOnce() -> (Value, u64),
    ) -> (Value, u64) {
        let mut g = self.now.lock_ok();
        loop {
            if let Some((at, v, ver)) = g.made.as_ref()
                && at.elapsed() < fresh
            {
                return (v.clone(), *ver);
            }
            if !g.making {
                break;
            }
            g = self.news.wait_ok(g);
        }
        g.making = true;
        let changes = g.changes;
        drop(g);
        let making = Making(self);
        // (Outside the hold: it takes the Node's own locks.)
        let (v, ver) = make();
        {
            let mut g = self.now.lock_ok();
            // A change made meanwhile: this status may be from before it.
            if g.changes == changes {
                g.made = Some((Instant::now(), v.clone(), ver));
            }
            g.told += 1;
        }
        drop(making);
        (v, ver)
    }

    /// A change was made: the next caller makes the status anew, and a long poll waiting
    /// ([`Self::wait_news`]) looks at once.
    pub(super) fn changed(&self) {
        {
            let mut g = self.now.lock_ok();
            g.made = None;
            g.changes += 1;
            g.told += 1;
        }
        self.news.notify_all();
    }

    /// Waits up to `d` for a status made (by anyone) or a change.
    pub(super) fn wait_news(&self, d: Duration) {
        let g = self.now.lock_ok();
        let seen = g.told;
        let _ = self.news.wait_timeout_while_ok(g, d, |c| c.told == seen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    const FRESH: Duration = Duration::from_secs(60);

    /// A status made is given again while fresh, without being made; a change has it
    /// made anew.
    #[test]
    fn a_fresh_status_is_given_again_and_a_change_makes_it_anew() {
        let c = StatusCache::default();
        let made = AtomicU64::new(0);
        let make = || {
            let n = made.fetch_add(1, Ordering::SeqCst) + 1;
            (serde_json::json!({ "n": n }), n)
        };
        assert_eq!(c.get(FRESH, make).1, 1);
        assert_eq!(c.get(FRESH, make).1, 1);
        assert_eq!(made.load(Ordering::SeqCst), 1);
        c.changed();
        assert_eq!(c.get(FRESH, make).1, 2);
        // Stale at once: made every time.
        assert_eq!(c.get(Duration::ZERO, make).1, 3);
    }

    /// Callers at once while it is being made: made once, all given that one.
    #[test]
    fn callers_at_once_wait_for_the_one_making_it() {
        let c = Arc::new(StatusCache::default());
        let made = Arc::new(AtomicU64::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (c, made) = (c.clone(), made.clone());
                std::thread::spawn(move || {
                    c.get(FRESH, || {
                        std::thread::sleep(Duration::from_millis(200));
                        let n = made.fetch_add(1, Ordering::SeqCst) + 1;
                        (serde_json::json!({ "n": n }), n)
                    })
                    .1
                })
            })
            .collect();
        let got: Vec<u64> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(made.load(Ordering::SeqCst), 1, "{got:?}");
        assert!(got.iter().all(|v| *v == 1), "{got:?}");
    }

    /// A change made while the status is being made: that status goes to its caller
    /// but isn't given again.
    #[test]
    fn a_status_begun_before_a_change_is_not_kept() {
        let c = StatusCache::default();
        let v = c.get(FRESH, || {
            c.changed();
            (Value::Null, 7)
        });
        assert_eq!(v.1, 7);
        assert_eq!(c.get(FRESH, || (Value::Null, 8)).1, 8);
        assert_eq!(c.get(FRESH, || (Value::Null, 9)).1, 8);
    }

    /// A making that panics leaves no one waiting: the next caller makes it.
    #[test]
    fn a_failed_making_lets_the_next_caller_make_it() {
        let c = Arc::new(StatusCache::default());
        let c2 = c.clone();
        let failed = std::thread::spawn(move || {
            c2.get(FRESH, || -> (Value, u64) { panic!("making failed on purpose") });
        })
        .join();
        assert!(failed.is_err());
        assert_eq!(c.get(FRESH, || (Value::Null, 1)).1, 1);
    }

    /// A long poll's wait ends at a change, not at its time.
    #[test]
    fn a_wait_ends_at_a_change() {
        let c = Arc::new(StatusCache::default());
        let c2 = c.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            c2.changed();
        });
        let began = Instant::now();
        c.wait_news(Duration::from_secs(20));
        assert!(began.elapsed() < Duration::from_secs(10));
        t.join().unwrap();
        // Nothing new: it waits its time out.
        let began = Instant::now();
        c.wait_news(Duration::from_millis(50));
        assert!(began.elapsed() >= Duration::from_millis(50));
    }
}
