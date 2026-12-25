//! What is past its time removed, on a thread of its own: handsets and people past their
//! expiry, and each hour what is past the site's retention. (On the tick's thread, talk
//! limits, call time-outs and link checks waited for the store.) The recordings' disk is
//! looked at there too.

use super::*;
use std::sync::mpsc;
use std::thread::JoinHandle;

/// How often what is past its expiry is looked for.
const EXPIRE_EVERY: Duration = Duration::from_millis(250);
/// The retention's first run after the start, and the time between two.
const PRUNE_FIRST: Duration = Duration::from_secs(60);
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// How often the recordings' disk is looked at, from the start on (it is asked itself once a
/// minute at most).
const DISK_EVERY: Duration = Duration::from_secs(15);
/// How long a stop waits for the store write the clean-up is in.
pub(super) const STOP_WAIT: Duration = Duration::from_secs(5);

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

impl Hub {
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
                let mut disk_at = Instant::now();
                while stopped.recv_timeout(EXPIRE_EVERY) == Err(mpsc::RecvTimeoutError::Timeout) {
                    let Some(h) = hub.upgrade() else { return };
                    if Instant::now() >= disk_at {
                        h.recorder.look_at_disk(h.settings().voice_on);
                        disk_at = Instant::now() + DISK_EVERY;
                    }
                    h.expire();
                    if Instant::now() >= prune_at {
                        // (Between two of its writes: an expiry waits for one alone.)
                        h.prune(&|| {
                            h.expire();
                            stopped.try_recv() == Err(mpsc::TryRecvError::Empty)
                        });
                        prune_at = Instant::now() + PRUNE_EVERY;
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
    pub(super) fn expire(&self) {
        self.handset_expire();
        self.people_expire();
    }

    /// Forgets what is older than the site's retention (§V.7), and the record of who listened
    /// to what older than its own (`listened_keep_days`), in small writes, while `go` (asked
    /// between them) says so. Nothing while the site's settings can't be read: it may keep
    /// them longer than the defaults, or for ever. What fails is said, and tried again at the
    /// next run.
    pub(super) fn prune(&self, go: &dyn Fn() -> bool) {
        if self.settings_error().is_some() {
            return;
        }
        let s = self.settings();
        let now = now_ms();
        if s.keep_days != 0 {
            let before = now - s.keep_days as i64 * 86_400_000;
            if let Err(e) = self.prune_before(before, go) {
                self.not_removed("messages and recordings", &e);
            }
            self.prune_set_aside(before);
        }
        if s.listened_keep_days != 0 {
            let before = now - s.listened_keep_days as i64 * 86_400_000;
            if let Err(e) = self.store.prune_listened_while(before, &mut || go()) {
                self.not_removed("the record of who listened", &e);
            }
        }
    }

    fn not_removed(&self, what: &str, e: &std::io::Error) {
        crate::log_as(
            self.log_name.as_deref(),
            &format!(
                "voice: {what} past the site's retention not removed: {e} (tried again in {} min)",
                PRUNE_EVERY.as_secs() / 60
            ),
        );
    }

    /// Forgets the messages and recordings that ended before `before_ms`, while `go` says so:
    /// the recordings' files after each write, and their objects where each was put (marked
    /// in the store, removed by the sender).
    pub(crate) fn prune_before(
        &self,
        before_ms: i64,
        go: &dyn Fn() -> bool,
    ) -> std::io::Result<()> {
        self.store.prune_batches(before_ms, |gone| {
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
