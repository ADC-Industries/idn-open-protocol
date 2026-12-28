//! What is past its time removed, on a thread of its own: handsets and people past their
//! expiry, and every few hours what is past the site's retention. (On the tick's thread, talk
//! limits, call time-outs and link checks waited for the store.) The recordings' disk is
//! looked at there too.

use super::*;
use crate::store::{Ages, Numbers};
use std::sync::mpsc;
use std::thread::JoinHandle;

/// How often what is past its expiry is looked for.
const EXPIRE_EVERY: Duration = Duration::from_millis(250);
/// The retention's first run after the start, and the time between two: each reads every record
/// (one removed too late by some hours is within what a limit in days means).
const PRUNE_FIRST: Duration = Duration::from_secs(60);
const PRUNE_EVERY: Duration = Duration::from_secs(6 * 3600);
/// How soon it runs again after one that didn't remove all it should have, or once the site
/// keeps things for another time than at the last run; and how often it looks at the clock
/// ([`Hub::look_at_ages`]).
const PRUNE_AGAIN: Duration = Duration::from_secs(3600);
/// How often the recordings' disk is looked at, from the start on (it is asked itself once a
/// minute at most).
const DISK_EVERY: Duration = Duration::from_secs(15);
/// How long a stop waits for the store write the clean-up is in.
pub(super) const STOP_WAIT: Duration = Duration::from_secs(5);

/// The waits between two tries to write what is past its expiry, while the store fails.
const EXPIRE_FIRST: Duration = Duration::from_secs(1);
const EXPIRE_MAX: Duration = Duration::from_secs(60);

/// `f`, whose panic ends nothing but itself: said (as `what`) once, until it runs through.
pub(super) fn guarded(
    log_name: Option<&str>,
    panicked: &idn_common::log::Troubles,
    what: &str,
    f: impl FnOnce(),
) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_ok() {
        panicked.over(what);
    } else if panicked.is_new(what, "panicked") {
        crate::log_as(
            log_name,
            &format!("voice: {what} panicked: left, the rest goes on"),
        );
    }
}

/// The clean-up's thread, once started.
#[derive(Default)]
pub(super) struct Cleaner(Mutex<Option<Cleaning>>);

impl Cleaner {
    /// Asks the thread to end, after the write it is in; what to wait for it with (none:
    /// not started, or asked already).
    pub(super) fn stop(&self) -> Option<Stopping> {
        let Cleaning { stop, stopping } = self.0.lock_ok().take()?;
        drop(stop);
        Some(stopping)
    }
}

impl Drop for Cleaner {
    /// The hub let go without a stop.
    fn drop(&mut self) {
        if let Some(s) = self.stop() {
            s.wait();
        }
    }
}

struct Cleaning {
    /// Dropped: the thread is to end. (Nothing is ever sent.)
    stop: mpsc::Sender<()>,
    stopping: Stopping,
}

/// The clean-up's thread, asked to end.
pub(super) struct Stopping {
    thread: JoinHandle<()>,
    /// Its other end goes with the thread.
    ended: mpsc::Receiver<()>,
    log_name: Option<String>,
}

impl Stopping {
    /// Waits for the thread to end, [`STOP_WAIT`] at most; a store that doesn't answer keeps
    /// it longer, and it ends by itself then.
    pub(super) fn wait(self) {
        // (The thread itself let the hub go last: it ends once this returns.)
        if self.thread.thread().id() == std::thread::current().id() {
            return;
        }
        if self.ended.recv_timeout(STOP_WAIT) == Err(mpsc::RecvTimeoutError::Timeout) {
            crate::log_as(
                self.log_name.as_deref(),
                "voice: the clean-up still waits for the store: not waited for",
            );
            return;
        }
        let _ = self.thread.join();
    }
}

/// The retention's last run that removed all it should have: when it began, and the days the
/// site kept things then ([`Hub::kept_days`]).
#[derive(Debug, Clone, Copy)]
struct Pruned {
    at: Instant,
    days: (u32, u32),
}

/// Whether the retention is to run now, `last` being its last whole run and `days` what the
/// site says now: asked every [`PRUNE_AGAIN`].
fn prune_due(last: Option<Pruned>, days: (u32, u32), now: Instant) -> bool {
    last.is_none_or(|l| l.days != days || now.saturating_duration_since(l.at) >= PRUNE_EVERY)
}

impl Hub {
    /// The days messages and recordings, and the record of who listened, are kept (0: for
    /// ever).
    fn kept_days(&self) -> (u32, u32) {
        let s = self.settings();
        (s.keep_days, s.listened_keep_days)
    }

    /// Starts the clean-up's thread. (A thread, not a task: a Site Manager may build its
    /// routes before its runtime runs. It holds the hub weakly between two rounds, so it
    /// ends with it.)
    pub(crate) fn start_cleaner(self: &Arc<Self>) -> std::io::Result<()> {
        let hub = Arc::downgrade(self);
        let (stop, stopped) = mpsc::channel::<()>();
        let (end, ended) = mpsc::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("idn-voice-clean".into())
            .spawn(move || {
                let _end = end;
                let mut prune_at = Instant::now() + PRUNE_FIRST;
                let mut pruned: Option<Pruned> = None;
                let mut disk_at = Instant::now();
                while stopped.recv_timeout(EXPIRE_EVERY) == Err(mpsc::RecvTimeoutError::Timeout) {
                    let Some(h) = hub.upgrade() else { return };
                    if Instant::now() >= disk_at {
                        h.guarded("looking at the recordings' disk", || {
                            h.recorder.look_at_disk(h.settings().voice_on);
                        });
                        disk_at = Instant::now() + DISK_EVERY;
                    }
                    let expire = || h.guarded("the expiry of handsets and people", || h.expire());
                    expire();
                    if Instant::now() >= prune_at {
                        let (at, days) = (Instant::now(), h.kept_days());
                        if prune_due(pruned, days, at) {
                            pruned = None;
                            // (Between two of its writes: an expiry waits for one alone.)
                            h.guarded("the retention", || {
                                let whole = h.prune(&|| {
                                    expire();
                                    stopped.try_recv() == Err(mpsc::TryRecvError::Empty)
                                });
                                pruned = whole.then_some(Pruned { at, days });
                            });
                        } else {
                            // (An error: the next look counts this hour too.)
                            h.guarded("the retention's clock", || {
                                let _ = h.look_at_ages(now_ms());
                            });
                        }
                        prune_at = Instant::now() + PRUNE_AGAIN;
                    }
                }
            })?;
        *self.cleaner.0.lock_ok() = Some(Cleaning {
            stop,
            stopping: Stopping {
                thread,
                ended,
                log_name: self.log_name.clone(),
            },
        });
        Ok(())
    }

    /// Handsets and people past their expiry: revoked or forgotten, their sessions ended.
    /// While the store doesn't take it their sessions end all the same (neither can sign in
    /// any more), and it is written again after a back-off.
    pub(super) fn expire(&self) {
        let now = Instant::now();
        let waits = self.expiring.lock_ok().as_ref().map(|(_, until)| *until);
        let write = waits.is_none_or(|until| until <= now);
        let handsets = self.handset_expire(write);
        let people = self.people_expire(write && handsets.is_none());
        if !write {
            return;
        }
        let mut expiring = self.expiring.lock_ok();
        let Some(e) = handsets.or(people) else {
            if expiring.take().is_some() {
                crate::log_as(
                    self.log_name.as_deref(),
                    "voice: what is past its expiry is written again",
                );
            }
            return;
        };
        if expiring.is_none() {
            crate::log_as(
                self.log_name.as_deref(),
                &format!(
                    "voice: a handset or person past their expiry is signed out, but the store \
                     doesn't take it: {e} (tried again until it does)"
                ),
            );
        }
        let (backoff, until) = expiring.get_or_insert_with(|| {
            (
                idn_common::backoff::Backoff::new(EXPIRE_FIRST, EXPIRE_MAX),
                now,
            )
        });
        *until = Instant::now() + backoff.next();
    }

    /// `f`, one piece of the hub's own work (`what`), kept from ending the thread it runs on
    /// by a panic (the host's code runs in it).
    pub(crate) fn guarded(&self, what: &str, f: impl FnOnce()) {
        guarded(self.log_name.as_deref(), &self.panicked, what, f);
    }

    /// Forgets what is older than the site's retention (§V.7), and the record of who listened
    /// to what older than its own (`listened_keep_days`), in small writes, while `go` (asked
    /// between them) says so. Nothing while the site's settings can't be read: it may keep
    /// them longer than the defaults, or for ever. A record goes once both its own time and
    /// the looks at the clock ([`Hub::look_at_ages`]) say it is past them: a clock that jumped
    /// removes nothing. What fails is said, and tried again after [`PRUNE_AGAIN`]. Whether all
    /// that is past them is gone.
    pub(super) fn prune(&self, go: &dyn Fn() -> bool) -> bool {
        self.prune_at(now_ms(), go)
    }

    /// [`prune`](Self::prune) with the clock at `now` (ms).
    pub(super) fn prune_at(&self, now: i64, go: &dyn Fn() -> bool) -> bool {
        let ages = self.look_at_ages(now);
        if self.settings_error().is_some() {
            return false;
        }
        let ages = match ages {
            Ok(a) => a,
            Err(e) => {
                self.not_removed("what is", &e);
                return false;
            }
        };
        let mut whole = true;
        let s = self.settings();
        if s.keep_days != 0 {
            let before = now - s.keep_days as i64 * 86_400_000;
            if let Err(e) = self.prune_before(before, ages.older_than(s.keep_days), go) {
                self.not_removed("messages and recordings", &e);
                whole = false;
            }
            self.prune_set_aside(before, &ages, s.keep_days);
        }
        if s.listened_keep_days != 0 {
            let before = now - s.listened_keep_days as i64 * 86_400_000;
            let numbers = ages.older_than(s.listened_keep_days);
            if let Err(e) = self
                .store
                .prune_listened_while(before, numbers, &mut || go())
            {
                self.not_removed("the record of who listened", &e);
                whole = false;
            }
        }
        // (Told to stop between: some may be left.)
        whole && go()
    }

    /// The retention's look at the clock (`now`, ms), once an hour: how long each record has
    /// been there, by the time counted between the looks. A time that can't be believed (the
    /// clock put forward or back) isn't counted, and is said.
    fn look_at_ages(&self, now: i64) -> std::io::Result<Ages> {
        let keep = if self.settings_error().is_some() {
            // (Not known: nothing noted for a longer one is let go.)
            u32::MAX
        } else {
            let (days, listened) = self.kept_days();
            days.max(listened)
        };
        let aside = record::unlisted_files(&self.dir);
        let (ages, counted) = self.store.look_at_ages(now, keep, &aside)?;
        if !counted {
            crate::log_as(
                self.log_name.as_deref(),
                "voice: the clock is before the retention's last look at it, or far after it: \
                 that time isn't counted, and what is kept stays that much longer",
            );
        }
        Ok(ages)
    }

    fn not_removed(&self, what: &str, e: &std::io::Error) {
        crate::log_as(
            self.log_name.as_deref(),
            &format!(
                "voice: {what} past the site's retention not removed: {e} (tried again in {} min)",
                PRUNE_AGAIN.as_secs() / 60
            ),
        );
    }

    /// Forgets the messages and recordings that ended before `before_ms`, of those below
    /// `numbers`, while `go` says so: the recordings' files after each write, and their objects
    /// where each was put (marked in the store, removed by the sender).
    pub(crate) fn prune_before(
        &self,
        before_ms: i64,
        numbers: Numbers,
        go: &dyn Fn() -> bool,
    ) -> std::io::Result<()> {
        self.store.prune_batches(before_ms, numbers, |gone| {
            for (id, object) in gone {
                record::remove(&self.dir, id);
                if let (Some(at), Some(c)) = (object, self.clips()) {
                    c.delete(at);
                }
            }
            go()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LoginRefused, User};
    use idn_common::testing::{TempDir, wait_for};

    struct NoHost;

    impl Host for NoHost {
        fn session_user(&self, _: &axum::http::HeaderMap) -> Option<User> {
            None
        }
        fn login(&self, _: &str, _: &str, _: std::net::IpAddr) -> Result<User, LoginRefused> {
            Err(LoginRefused::Wrong)
        }
        fn users(&self) -> Vec<User> {
            Vec::new()
        }
        fn audit(&self, _: &str, _: &str, _: Value) {}
    }

    fn hub(d: &TempDir) -> Arc<Hub> {
        let store = Store::open(d.path(), None).unwrap();
        Hub::new(store, d.path().to_path_buf(), Arc::new(NoHost), None).unwrap()
    }

    fn person(h: &Hub, id: &str) {
        let who = serde_json::from_value(json!({"id": id, "name": "Kim"})).unwrap();
        h.person_put(who, false, None, false, "test").unwrap();
    }

    fn expires(h: &Hub, id: &str, at: i64) {
        h.people.lock_ok().get_mut(id).unwrap().expires_ms = at;
    }

    /// The thread forgets who is past their time without a tick, ends when it is stopped
    /// (once), and with a hub let go without a stop.
    #[test]
    fn its_thread_runs_until_it_is_stopped() {
        let d = TempDir::new("voice-clean-thread");
        let h = hub(&d);
        h.start_cleaner().unwrap();
        person(&h, "K1");
        expires(&h, "K1", now_ms() - 1);
        wait_for("forgotten", Duration::from_secs(10), || {
            h.people.lock_ok().is_empty()
        });
        assert!(h.store.people().unwrap().is_empty());
        h.cleaner.stop().expect("running").wait();
        assert!(h.cleaner.stop().is_none());
        person(&h, "K2");
        expires(&h, "K2", now_ms() - 1);
        std::thread::sleep(EXPIRE_EVERY * 3);
        assert_eq!(h.people.lock_ok().len(), 1, "stopped");
        h.start_cleaner().unwrap();
        let gone = Arc::downgrade(&h);
        drop(h);
        wait_for("the hub gone", Duration::from_secs(10), || {
            gone.strong_count() == 0
        });
    }

    /// The retention runs every few hours: sooner after a run that couldn't remove all, and
    /// once the site keeps things for another time.
    #[test]
    fn the_retention_runs_again_when_it_is_due() {
        let at = Instant::now();
        let last = Some(Pruned {
            at,
            days: (90, 365),
        });
        assert!(prune_due(None, (90, 365), at));
        assert!(!prune_due(last, (90, 365), at + PRUNE_AGAIN));
        assert!(prune_due(last, (30, 365), at + PRUNE_AGAIN));
        assert!(prune_due(last, (90, 30), at + PRUNE_AGAIN));
        assert!(prune_due(last, (90, 365), at + PRUNE_EVERY));
    }

    /// A whole run removes all that is due: messages of every conversation, wherever they
    /// stand in the store, and says so; one told to stop, or that the store refuses, says that
    /// some may be left.
    #[test]
    fn a_run_of_the_retention_says_whether_all_is_gone() {
        let d = TempDir::new("voice-clean-whole");
        let h = hub(&d);
        let day = 86_400_000;
        assert!(h.settings().keep_days > 0);
        let long_ago = now_ms() - (i64::from(h.settings().keep_days) + 1) * day;
        // (The first conversation's are young, those after it past their time.)
        for (conv, at) in [("c:1", now_ms()), ("c:2", long_ago), ("d:a\nb", long_ago)] {
            h.store.add_message(conv, "Kim", "Go", at).unwrap();
        }
        h.store.aged(h.settings().keep_days);
        assert!(!h.prune(&|| false), "told to stop");
        assert!(h.prune(&|| true));
        let left = h.store.messages_between(0, i64::MAX, None).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].conv, "c:1");
    }

    fn talk(h: &Hub, end_ms: i64) -> u64 {
        let id = h.store.next_transmission().unwrap();
        let t = crate::store::Transmission {
            id,
            channel: Some(1),
            from: "Kim".into(),
            start_ms: end_ms - 1000,
            end_ms,
            frames: 1,
            ..Default::default()
        };
        h.store.put_transmission(&t).unwrap();
        id
    }

    /// A clock put years ahead removes nothing, at that run and at the next ones; put right, the
    /// retention goes on, and removes what has been there its days.
    #[test]
    fn a_clock_far_ahead_removes_nothing() {
        const HOUR: i64 = 3_600_000;
        let d = TempDir::new("voice-clean-ahead");
        let h = hub(&d);
        let now = now_ms();
        let id = talk(&h, now);
        h.store.add_message("c:1", "Kim", "Go", now).unwrap();
        h.store.add_listened(id, "Kim", now, None).unwrap();
        let left = || {
            let all = crate::store::ListenedPick {
                limit: 10,
                ..Default::default()
            };
            (
                h.store.transmission(id).unwrap().is_some(),
                h.store.messages_between(0, i64::MAX, None).unwrap().len(),
                h.store.listened(&all).unwrap().len(),
            )
        };
        assert!(h.prune_at(now, &|| true));
        let ahead = now + 3_650 * 24 * HOUR;
        for at in [ahead, ahead + HOUR, ahead + 2 * HOUR, now + 3 * HOUR] {
            assert!(h.prune_at(at, &|| true));
            assert_eq!(left(), (true, 1, 1));
        }
        let days = i64::from(h.settings().keep_days);
        for n in 1..=days * 24 / 20 + 2 {
            assert!(h.prune_at(now + (3 + 20 * n) * HOUR, &|| true));
        }
        assert_eq!(left(), (false, 0, 1));
    }

    /// What was recorded while the clock was far behind isn't old once it is put right.
    #[test]
    fn what_was_recorded_by_a_clock_behind_stays() {
        let d = TempDir::new("voice-clean-behind");
        let h = hub(&d);
        let old = talk(&h, 5_000);
        h.store.aged(h.settings().keep_days);
        let new = talk(&h, 5_000);
        assert!(h.prune(&|| true));
        assert!(h.store.transmission(old).unwrap().is_none());
        assert!(h.store.transmission(new).unwrap().is_some());
    }

    /// A store that doesn't take what is past its expiry: tried again after a back-off, not
    /// at each round, and nobody else's work waits for it.
    #[test]
    fn an_expiry_the_store_doesnt_take_is_tried_again_later() {
        let d = TempDir::new("voice-clean-later");
        let h = hub(&d);
        person(&h, "K1");
        expires(&h, "K1", now_ms() - 1);
        let backoff = idn_common::backoff::Backoff::new(EXPIRE_FIRST, EXPIRE_MAX);
        *h.expiring.lock_ok() = Some((backoff, Instant::now() + Duration::from_secs(60)));
        h.expire();
        assert_eq!(h.people.lock_ok().len(), 1, "waits");
        h.expiring.lock_ok().as_mut().unwrap().1 = Instant::now();
        h.expire();
        assert!(h.people.lock_ok().is_empty());
        assert!(h.expiring.lock_ok().is_none());
    }

    /// A piece of work that panics ends neither its thread nor the next piece.
    #[test]
    fn a_panic_ends_its_own_piece_of_work_alone() {
        let d = TempDir::new("voice-clean-panic");
        let h = hub(&d);
        h.guarded("work", || panic!("the host's"));
        assert!(!h.panicked.is_new("work", "panicked"), "said once");
        let mut ran = false;
        h.guarded("work", || ran = true);
        assert!(ran && h.panicked.is_new("work", "panicked"));
    }

    /// The recordings' disk is looked at from the start, with nothing recorded yet.
    #[test]
    fn the_recordings_disk_is_looked_at_from_the_start() {
        let d = TempDir::new("voice-clean-disk");
        let h = hub(&d);
        assert!(!h.recorder.disk_seen());
        h.start_cleaner().unwrap();
        wait_for("looked at", Duration::from_secs(40), || {
            h.recorder.disk_seen()
        });
    }

    /// Someone signed in anew while the clean-up waits for its turn is kept, in the store
    /// too; and nobody's sign-in waits for the clean-up's writes.
    #[test]
    fn one_signed_in_anew_meanwhile_is_kept() {
        let d = TempDir::new("voice-clean-anew");
        let h = hub(&d);
        person(&h, "K1");
        expires(&h, "K1", now_ms() - 1);
        let turn = h.records.lock_ok();
        let h2 = h.clone();
        let t = std::thread::spawn(move || h2.expire());
        std::thread::sleep(Duration::from_millis(100));
        let people = h.people.try_lock();
        assert!(people.is_ok(), "held while it waits");
        drop(people);
        expires(&h, "K1", now_ms() + 60_000);
        drop(turn);
        t.join().unwrap();
        assert_eq!(h.people.lock_ok().len(), 1);
        assert_eq!(h.store.people().unwrap().len(), 1);
    }
}
