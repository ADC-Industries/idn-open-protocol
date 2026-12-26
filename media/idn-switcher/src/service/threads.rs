//! The service's own threads (its problems watched, its show followed, what it keeps saved):
//! each started again after a panic, and a problem the host sees until it does its work
//! again. (A panic ended the thread alone: nothing it kept was saved any more, or no cue
//! followed on, while the state said nothing.)

use super::*;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, Ordering};

/// What the service's threads are told and tell. Dropped with the service: one waiting to be
/// started again ends then.
#[derive(Default)]
pub(super) struct Threads(Arc<Watched>);

#[derive(Default)]
struct Watched {
    stop: AtomicBool,
    /// The parts whose thread stopped on an error and hasn't done its work since: what each
    /// does.
    failed: Mutex<std::collections::BTreeMap<&'static str, String>>,
}

impl Drop for Threads {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Relaxed);
    }
}

/// How a thread's loop says that it did its work once ([`Service::keep_thread`]).
pub(super) struct Rounds {
    part: &'static str,
    what: String,
    failed: AtomicBool,
    all: Arc<Watched>,
    service: Weak<Service>,
}

impl Rounds {
    /// The loop did its work: after a failure, the problem is over.
    pub(super) fn done(&self) {
        if self.failed.swap(false, Ordering::Relaxed) {
            self.all.failed.lock_ok().remove(self.part);
            let text = format!("{} works again", self.what);
            self.tell("ok", &text, json!({"part": self.part, "over": true}));
        }
    }

    /// The loop panicked: a problem until it did its work again.
    fn stopped(&self) {
        if !self.failed.swap(true, Ordering::Relaxed) {
            let what = self.what.clone();
            self.all.failed.lock_ok().insert(self.part, what);
            let text = failed_text(&self.what);
            self.tell("error", &text, json!({"part": self.part}));
        }
    }

    fn tell(&self, level: &str, text: &str, fields: Value) {
        if let Some(api) = self.service.upgrade() {
            api.show_changed();
            api.events.emit("thread_failed", level, text, fields);
        }
    }
}

fn failed_text(what: &str) -> String {
    format!("{what} stopped on an error and is started again (the crash report has it)")
}

impl Service {
    /// Starts the thread `name`, which runs `run` until it returns, and again after a panic
    /// (the shared back-off), until the service is gone. `run` is a loop that holds the
    /// service only while it looks, and calls [`Rounds::done`] each time it has; what it
    /// remembers is outside it, kept over a restart. `part` and `what` name it in the problem
    /// `thread_failed` (§S.37).
    pub(super) fn keep_thread(
        self: &Arc<Self>,
        name: &str,
        part: &'static str,
        what: &str,
        mut run: impl FnMut(&Weak<Service>, &Rounds) + Send + 'static,
    ) -> std::io::Result<()> {
        let rounds = Rounds {
            part,
            what: what.to_owned(),
            failed: AtomicBool::new(false),
            all: self.threads.0.clone(),
            service: Arc::downgrade(self),
        };
        std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || {
                let beat = idn_common::heartbeat::Heartbeat::new();
                idn_common::heartbeat::keep_running(&rounds.what, &rounds.all.stop, &beat, || {
                    match catch_unwind(AssertUnwindSafe(|| run(&rounds.service, &rounds))) {
                        // (Ended by itself: nothing left for it to do.)
                        Ok(()) => rounds.done(),
                        Err(panic) => {
                            rounds.stopped();
                            resume_unwind(panic);
                        }
                    }
                });
            })?;
        Ok(())
    }

    /// The threads that stopped on an error and haven't done their work since, as problems
    /// (§S.37).
    pub(super) fn failed_threads(&self) -> Vec<Value> {
        let failed = self.threads.0.failed.lock_ok();
        failed
            .iter()
            .map(|(part, what)| {
                idn_web::problems::problem(
                    "thread_failed",
                    "error",
                    &failed_text(what),
                    json!({"part": part}),
                )
            })
            .collect()
    }
}
