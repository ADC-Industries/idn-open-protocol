//! The Voice a program was asked for, started and kept: one that couldn't start for a reason
//! that passes by itself (its database held by another program or out of reach, a disk that is
//! full or away) is tried again until it runs or the program stops, told as an event
//! ([`FAILED`](crate::FAILED)) once and once when it is over, where it goes on for longer than
//! [`By::quiet`]. (It was tried once: the site had no Voice until the program was started again.)

use crate::{Events, Say, not_running};
use axum::http::StatusCode;
use idn_common::backoff::Backoff;
use idn_common::code::Code;
use idn_common::sync::{CondvarOk as _, LockOk as _};
use std::io;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

/// The wait before the next try, and the most it grows to, in a Site Manager.
pub const RETRY: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(300));

/// What the health says of a Voice that was asked for and doesn't run ([`Off`] says when it
/// is tried again).
pub const NOT_STARTED: &str = "not_started";

/// Why the Voice asked for doesn't run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Off {
    /// The error, which may name the database: for the log and the program that hosts it,
    /// never for the health or an event.
    pub error: String,
    /// When it is tried again (Unix ms); `None`: not until the program is started again.
    pub retry_at_ms: Option<u64>,
}

impl Off {
    /// [`retry_at_ms`](Self::retry_at_ms), unless that time has passed (the try is under way).
    pub fn next_ms(&self) -> Option<u64> {
        self.retry_at_ms
            .filter(|at| *at > idn_common::epoch::millis())
    }
}

/// Told after every try, the first one and those that follow: Voice as it runs now, or why
/// it doesn't. What a start has the program do is done here, whichever try it was.
pub type Told<R> = Box<dyn FnMut(Result<&R, &Off>) + Send>;

/// What is kept: a Voice that runs, as its program holds it.
pub trait Runs: Send + 'static {
    /// Its routes (the API and the WebSocket); `None`: it has none here.
    fn routes(&self) -> Option<axum::Router>;
}

impl Runs for crate::Running {
    fn routes(&self) -> Option<axum::Router> {
        self.router()
    }
}

/// The program that keeps it, as its log and events name it.
#[derive(Clone)]
pub struct By {
    /// What is started again to try again (`the Site Manager`).
    pub program: &'static str,
    pub say: Say,
    pub events: Events,
    /// How long a start may fail for a reason that passes by itself before that is an event;
    /// zero: at once. (The log has it at once.)
    pub quiet: Duration,
}

/// The one Voice of a program: running, or waiting for its next try. One thread makes
/// the tries, one after the other and none after the one that worked, so there is never a
/// second Voice beside it. Dropped, Voice stops, and so do the tries (a wait at once, a try
/// under way when it ends).
pub struct Kept<R: Runs> {
    shared: Arc<Shared<R>>,
    /// What makes the tries after the first, when that one failed.
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Shared<R> {
    state: Mutex<State<R>>,
    /// Told when it stops.
    wake: Condvar,
}

struct State<R> {
    /// Voice stops: no try begins any more, and one under way keeps nothing.
    stopped: bool,
    /// The next try is made now ([`View::try_now`]).
    now: bool,
    up: Option<Up<R>>,
    /// Why it doesn't run; `None` while it does.
    off: Option<Off>,
}

struct Up<R> {
    running: R,
    routes: Option<axum::Router>,
}

impl<R> Shared<R> {
    fn new() -> Shared<R> {
        Shared {
            state: Mutex::new(State {
                stopped: false,
                now: false,
                up: None,
                off: None,
            }),
            wake: Condvar::new(),
        }
    }

    fn stopped(&self) -> bool {
        self.state.lock_ok().stopped
    }

    fn stop(&self) {
        self.state.lock_ok().stopped = true;
        self.wake.notify_all();
    }

    /// Waits `d`; `None` as soon as it stops, `Some(true)` as soon as a try is wanted now.
    fn wait(&self, d: Duration) -> Option<bool> {
        let g = self.state.lock_ok();
        let idle = |s: &mut State<R>| !(s.stopped || s.now);
        let mut g = self.wake.wait_timeout_while_ok(g, d, idle).0;
        let now = std::mem::take(&mut g.now);
        (!g.stopped).then_some(now)
    }

    fn routes(&self) -> Option<axum::Router> {
        self.state.lock_ok().up.as_ref()?.routes.clone()
    }
}

/// A look at the Voice of a [`Kept`] that keeps nothing running.
pub struct View<R>(Weak<Shared<R>>);

impl<R> Clone for View<R> {
    fn clone(&self) -> View<R> {
        View(self.0.clone())
    }
}

impl<R> View<R> {
    /// As [`Kept::with`]; `None` too once that one is gone.
    pub fn with<T>(&self, f: impl FnOnce(&R) -> T) -> Option<T> {
        let shared = self.0.upgrade()?;
        let state = shared.state.lock_ok();
        state.up.as_ref().map(|up| f(&up.running))
    }

    /// What it couldn't start for may be over: tried again now, not after its wait, and the
    /// waits after that begin anew. Nothing happens where it runs.
    pub fn try_now(&self) {
        if let Some(shared) = self.0.upgrade() {
            shared.state.lock_ok().now = true;
            shared.wake.notify_all();
        }
    }
}

impl<R: Runs> Kept<R> {
    /// Voice started by `start`, which makes one try each time it is called; `told` how it
    /// went before this returns; the tries after the first `gaps` apart: the first wait and
    /// the longest.
    pub fn start(
        start: Box<dyn FnMut() -> io::Result<R> + Send>,
        told: Told<R>,
        by: By,
        gaps: (Duration, Duration),
    ) -> Kept<R> {
        let shared = Arc::new(Shared::new());
        let say = by.say.clone();
        let mut tries = Tries {
            start,
            told,
            by,
            shared: shared.clone(),
            waits: Backoff::new(gaps.0, gaps.1),
            since: None,
            untold: None,
            told_as: None,
        };
        let thread = tries.look().and_then(|wait| {
            std::thread::Builder::new()
                .name("idn-voice-start".into())
                .spawn(move || tries.go_on(wait))
                .map_err(|e| {
                    say(&format!("Voice isn't tried again: no thread: {e}"));
                    if let Some(off) = &mut shared.state.lock_ok().off {
                        off.retry_at_ms = None;
                    }
                })
                .ok()
        });
        Kept { shared, thread }
    }

    /// What `f` finds at the Voice that runs; `None`: none does. (Under the lock: `f` never
    /// waits.)
    pub fn with<T>(&self, f: impl FnOnce(&R) -> T) -> Option<T> {
        self.shared
            .state
            .lock_ok()
            .up
            .as_ref()
            .map(|up| f(&up.running))
    }

    /// A look at it that doesn't keep it running.
    pub fn view(&self) -> View<R> {
        View(Arc::downgrade(&self.shared))
    }

    /// Why none runs; `None` while one does.
    pub fn off(&self) -> Option<Off> {
        self.shared.state.lock_ok().off.clone()
    }

    /// Nothing is tried again from now on.
    pub fn no_more_tries(&self) {
        self.shared.stop();
    }

    /// Its routes (the API and the WebSocket), to mount at `/voice` on the HTTP port: those of
    /// the Voice that runs as each request comes, `not_running` while none does.
    pub fn router(&self) -> axum::Router {
        use tower::ServiceExt as _;
        let shared = Arc::downgrade(&self.shared);
        axum::Router::new().fallback(move |req: axum::extract::Request| {
            let routes = shared.upgrade().and_then(|s| s.routes());
            async move {
                match routes {
                    Some(r) => match r.oneshot(req).await {
                        Ok(answer) => answer,
                        Err(never) => match never {},
                    },
                    None => idn_web::axum::refused(
                        StatusCode::SERVICE_UNAVAILABLE,
                        Code::NotRunning,
                        not_running(),
                    ),
                }
            }
        })
    }
}

impl<R: Runs> Drop for Kept<R> {
    fn drop(&mut self) {
        self.shared.stop();
        // (Voice ends here, not under the lock nor in a request that still holds the state.)
        let up = self.shared.state.lock_ok().up.take();
        drop(up);
        if let Some(t) = self.thread.take() {
            // (Its own thread may let go of the last of the Site Manager.)
            if t.thread().id() != std::thread::current().id() {
                let _ = t.join();
            }
        }
    }
}

/// What makes the tries. Gone with the one that worked: it holds the site's door and store.
struct Tries<R: Runs> {
    start: Box<dyn FnMut() -> io::Result<R> + Send>,
    told: Told<R>,
    by: By,
    shared: Arc<Shared<R>>,
    waits: Backoff,
    /// Since when it fails.
    since: Option<Instant>,
    /// The event not told yet ([`By::quiet`]).
    untold: Option<Failed>,
    /// An event was told: whether it said that it is tried again.
    told_as: Option<bool>,
}

/// The event of a start that failed.
struct Failed {
    text: String,
    fields: serde_json::Value,
    /// It is tried again.
    again: bool,
}

impl<R: Runs> Tries<R> {
    /// The tries after the first, that one's `wait` from now on.
    fn go_on(mut self, mut wait: Duration) {
        loop {
            // (The event may be due before the next try is.)
            let quiet = self.quiet_left().filter(|q| *q < wait);
            match self.shared.wait(quiet.unwrap_or(wait)) {
                None => return,
                Some(true) => self.waits.reset(),
                Some(false) => {
                    if let Some(quiet) = quiet {
                        self.tell();
                        wait -= quiet;
                        continue;
                    }
                }
            }
            match self.look() {
                Some(next) => wait = next,
                None => return,
            }
        }
    }

    /// How long until the event not told yet is; `None`: there is none.
    fn quiet_left(&self) -> Option<Duration> {
        self.untold.as_ref()?;
        Some(self.by.quiet.saturating_sub(self.since?.elapsed()))
    }

    fn tell(&mut self) {
        if let Some(f) = self.untold.take() {
            self.told_as = Some(f.again);
            (self.by.events)("error", &f.text, f.fields);
        }
    }

    /// One try: how long until the next one, `None` when there is to be none.
    fn look(&mut self) -> Option<Duration> {
        match (self.start)() {
            Ok(running) => {
                self.runs(running);
                None
            }
            Err(e) => self.failed(&e),
        }
    }

    fn runs(&mut self, running: R) {
        // (Stopped meanwhile: it ends again.)
        if self.shared.stopped() {
            return;
        }
        (self.told)(Ok(&running));
        let mut up = Some(Up {
            routes: running.routes(),
            running,
        });
        let was = {
            let mut s = self.shared.state.lock_ok();
            if s.stopped {
                None
            } else {
                s.up = up.take();
                s.off.take()
            }
        };
        if was.is_some() {
            (self.by.say)("Voice runs now");
        }
        if was.is_some() && self.told_as.is_some() {
            (self.by.events)(
                "ok",
                "IDN Voice runs now",
                serde_json::json!({"part": "start", "over": true}),
            );
        }
    }

    fn failed(&mut self, e: &io::Error) -> Option<Duration> {
        let to_do = lasting(e);
        let wait = to_do.is_none().then(|| self.waits.next());
        let off = Off {
            error: e.to_string(),
            retry_at_ms: wait.map(|w| idn_common::epoch::millis() + w.as_millis() as u64),
        };
        let was = {
            let mut s = self.shared.state.lock_ok();
            if s.stopped {
                return None;
            }
            s.off.replace(off.clone())
        };
        let program = self.by.program;
        let again = match to_do {
            None => "tried again until it runs".to_owned(),
            Some(_) => format!("not tried again until {program} is started again"),
        };
        if was.as_ref().map(|w| &w.error) != Some(&off.error) {
            (self.by.say)(&format!("Voice off: {e} ({again})"));
        }
        let since = *self.since.get_or_insert_with(Instant::now);
        // (Told again only when it turns out that somebody must do something, and that at once.)
        if self.told_as != Some(wait.is_some()) {
            // (Without the error: it may name the database.)
            let text = match to_do {
                None => {
                    "IDN Voice couldn't start (the log says why): it is tried again until it runs"
                        .to_owned()
                }
                Some(t) => format!("{t} start {program} again"),
            };
            self.untold = Some(Failed {
                text,
                fields: serde_json::json!({"part": "start",
                    "retry_at": off.retry_at_ms.map(|m| m / 1000)}),
                again: wait.is_some(),
            });
            if wait.is_none() || since.elapsed() >= self.by.quiet {
                self.tell();
            }
        }
        (self.told)(Err(&off));
        wait
    }
}

/// What somebody must do about a start that failed with `e`, when trying again can't help: a
/// setting that is wrong (they are read once, as the program starts), a damaged database.
/// `None`: it may pass by itself. (Its text goes on with what is started again.)
fn lasting(e: &io::Error) -> Option<&'static str> {
    if e.kind() == io::ErrorKind::InvalidInput {
        Some("IDN Voice can't start with a setting it has (the log says which): correct it and")
    } else if idn_store::Store::is_damaged(e) {
        Some(
            "IDN Voice can't start, its database is damaged (the log says how): put it back \
             from a backup or move it away, and",
        )
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const HOUR: Duration = Duration::from_secs(3600);
    const SOON: Duration = Duration::from_millis(1);

    struct Fake;

    impl Runs for Fake {
        fn routes(&self) -> Option<axum::Router> {
            None
        }
    }

    type Told = Arc<Mutex<Vec<(String, Value)>>>;

    /// One whose start fails `fails` times with an error of `kind`, and the events told.
    fn kept(fails: u32, kind: io::ErrorKind, quiet: Duration, gap: Duration) -> (Kept<Fake>, Told) {
        let told = Told::default();
        let events = told.clone();
        let by = By {
            program: "the test",
            say: Arc::new(|_: &str| {}),
            events: Arc::new(move |level: &str, _: &str, fields: Value| {
                events.lock_ok().push((level.to_owned(), fields));
            }),
            quiet,
        };
        let mut left = fails;
        let start = move || {
            if left == 0 {
                return Ok(Fake);
            }
            left -= 1;
            Err(io::Error::new(kind, "not now"))
        };
        let kept = Kept::start(Box::new(start), Box::new(|_| {}), by, (gap, gap));
        (kept, told)
    }

    fn levels(told: &Told) -> Vec<String> {
        told.lock_ok()
            .iter()
            .map(|(level, _)| level.clone())
            .collect()
    }

    fn until(what: &str, f: impl FnMut() -> bool) {
        idn_common::testing::wait_for(what, Duration::from_secs(60), f);
    }

    /// A start that takes some tries is no event, neither that it failed nor that it runs. One
    /// somebody must do something about is told at once.
    #[test]
    fn a_start_that_is_only_late_is_no_event() {
        let (k, told) = kept(3, io::ErrorKind::NotConnected, HOUR, SOON);
        until("Voice", || k.with(|_| ()).is_some());
        assert!(k.off().is_none());
        // (With its thread ended nothing more is told.)
        drop(k);
        assert_eq!(levels(&told), [""; 0]);

        let (k, told) = kept(1, io::ErrorKind::InvalidInput, HOUR, SOON);
        assert_eq!(levels(&told), ["error"]);
        assert!(told.lock_ok()[0].1["retry_at"].is_null());
        assert!(k.off().unwrap().retry_at_ms.is_none());
    }

    /// One that goes on failing is told when its time is up, though the next try is long to come;
    /// asked to try now it does, and that it runs is told then.
    #[test]
    fn a_start_that_goes_on_failing_is_told_in_time() {
        let (k, told) = kept(1, io::ErrorKind::NotConnected, SOON, HOUR);
        until("the event", || levels(&told) == ["error"]);
        assert!(k.with(|_| ()).is_none());
        k.view().try_now();
        until("the other one", || levels(&told) == ["error", "ok"]);
        assert!(k.with(|_| ()).is_some());
    }
}
