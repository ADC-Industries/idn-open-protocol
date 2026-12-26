//! The Voice a Site Manager was asked for, started and kept: one that couldn't start for a
//! reason that passes by itself (its database held by another program or out of reach, a
//! disk that is full or away) is tried again until it runs or the Site Manager stops, told
//! as an event ([`super::FAILED`]) once and once when it is over. (It was tried once: the
//! site had no Voice until the Site Manager was started again.)

use super::{FAILED, Found, Parts, Running, not_running, start_inner};
use axum::http::StatusCode;
use idn_common::backoff::Backoff;
use idn_common::code::Code;
use idn_common::sync::{CondvarOk as _, LockOk as _};
use idn_voice::Voice;
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// The wait before the next try, and the most it grows to.
const RETRY: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(300));

/// Why the Voice asked for doesn't run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Off {
    /// The error, which may name the database: for the log and the program that hosts it,
    /// never for the health or an event.
    pub(crate) error: String,
    /// When it is tried again (Unix ms); `None`: not until the Site Manager is started again.
    pub(crate) retry_at_ms: Option<u64>,
}

impl Off {
    /// [`retry_at_ms`](Self::retry_at_ms), unless that time has passed (the try is under way).
    pub(crate) fn next_ms(&self) -> Option<u64> {
        self.retry_at_ms
            .filter(|at| *at > idn_common::epoch::millis())
    }
}

/// Told after every try, the first one and those that follow: Voice as it runs now, or why
/// it doesn't. What a start has the Site Manager do is done here, whichever try it was.
pub(crate) type Told = Box<dyn FnMut(Result<&Running, &Off>) + Send>;

/// The one Voice of a Site Manager: running, or waiting for its next try. One thread makes
/// the tries, one after the other and none after the one that worked, so there is never a
/// second Voice beside it. Dropped, Voice stops, and so do the tries (a wait at once, a try
/// under way when it ends).
pub(crate) struct Kept {
    shared: Arc<Shared>,
    /// What makes the tries after the first, when that one failed.
    thread: Option<std::thread::JoinHandle<()>>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// Told when it stops.
    wake: Condvar,
}

#[derive(Default)]
struct State {
    /// Voice stops: no try begins any more, and one under way keeps nothing.
    stopped: bool,
    up: Option<Up>,
    /// Why it doesn't run; `None` while it does.
    off: Option<Off>,
}

struct Up {
    running: Running,
    routes: Option<axum::Router>,
}

impl Shared {
    fn stopped(&self) -> bool {
        self.state.lock_ok().stopped
    }

    fn stop(&self) {
        self.state.lock_ok().stopped = true;
        self.wake.notify_all();
    }

    /// Waits `d`; `false` as soon as it stops.
    fn wait(&self, d: Duration) -> bool {
        let g = self.state.lock_ok();
        let g = self.wake.wait_timeout_while_ok(g, d, |s| !s.stopped).0;
        !g.stopped
    }

    fn routes(&self) -> Option<axum::Router> {
        self.state.lock_ok().up.as_ref()?.routes.clone()
    }
}

impl Kept {
    /// Voice started with `parts`, `told` how it went before this returns; `None` when it has
    /// neither voice nor messaging to run with ([`Parts::options`]).
    pub(crate) fn start(parts: Parts, told: Told) -> Option<Kept> {
        Kept::start_every(parts, told, RETRY)
    }

    /// [`start`](Self::start), the tries `gaps` apart: the first wait and the longest.
    pub(super) fn start_every(
        parts: Parts,
        told: Told,
        gaps: (Duration, Duration),
    ) -> Option<Kept> {
        if !parts.options.runs() {
            return None;
        }
        let shared = Arc::<Shared>::default();
        let mut tries = Tries {
            parts,
            told,
            shared: shared.clone(),
            waits: Backoff::new(gaps.0, gaps.1),
        };
        let log_name = tries.parts.log_name.clone();
        let thread = tries.look().and_then(|wait| {
            std::thread::Builder::new()
                .name("idn-voice-start".into())
                .spawn(move || tries.go_on(wait))
                .map_err(|e| {
                    let line = format!("site manager: Voice isn't tried again: no thread: {e}");
                    crate::link::server::log_as(log_name.as_deref(), &line);
                    if let Some(off) = &mut shared.state.lock_ok().off {
                        off.retry_at_ms = None;
                    }
                })
                .ok()
        });
        Some(Kept { shared, thread })
    }

    /// The Voice that runs, for a change of it ([`super::set_features`]) or its app data.
    pub(crate) fn voice(&self) -> Option<Voice> {
        self.shared.state.lock_ok().up.as_ref()?.running.voice()
    }

    /// Its HTTPS port, when it serves one now.
    pub(crate) fn port(&self) -> Option<u16> {
        self.shared.state.lock_ok().up.as_ref()?.running.port()
    }

    /// Where it is ([`Running::found`]).
    pub(crate) fn found(&self) -> Option<Found> {
        self.shared.state.lock_ok().up.as_ref()?.running.found()
    }

    /// Why it doesn't run, or what it runs without ([`Running::error`]).
    pub(crate) fn error(&self) -> Option<String> {
        let s = self.shared.state.lock_ok();
        match &s.up {
            Some(up) => up.running.error(),
            None => s.off.as_ref().map(|o| o.error.clone()),
        }
    }

    /// When it is tried again (Unix ms), while it waits for that.
    pub(crate) fn retry_at_ms(&self) -> Option<u64> {
        self.shared.state.lock_ok().off.as_ref()?.next_ms()
    }

    /// Voice stops: app data handed to nobody from now on, and nothing tried again.
    pub(crate) fn data_off(&self) {
        self.shared.stop();
        if let Some(v) = self.voice() {
            v.set_data_host(None);
        }
    }

    /// Its routes (the API and the WebSocket), to mount at `/voice` on the HTTP port: those of
    /// the Voice that runs as each request comes, `not_running` while none does.
    pub(crate) fn router(&self) -> axum::Router {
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

impl Drop for Kept {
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
struct Tries {
    parts: Parts,
    told: Told,
    shared: Arc<Shared>,
    waits: Backoff,
}

impl Tries {
    /// The tries after the first, that one's `wait` from now on.
    fn go_on(mut self, mut wait: Duration) {
        while self.shared.wait(wait) {
            match self.look() {
                Some(next) => wait = next,
                None => return,
            }
        }
    }

    /// One try: how long until the next one, `None` when there is to be none.
    fn look(&mut self) -> Option<Duration> {
        match start_inner(self.parts.clone()) {
            Ok(running) => {
                self.runs(running);
                None
            }
            Err(e) => self.failed(&e),
        }
    }

    fn runs(&mut self, running: Running) {
        // (Stopped meanwhile: it ends again.)
        if self.shared.stopped() {
            return;
        }
        (self.told)(Ok(&running));
        let mut up = Some(Up {
            routes: running.router(),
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
            self.say("Voice runs now");
            self.event(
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
        let again = match to_do {
            None => "tried again until it runs",
            Some(_) => "not tried again until the Site Manager is started again",
        };
        if was.as_ref().map(|w| &w.error) != Some(&off.error) {
            self.say(&format!("Voice off: {e} ({again})"));
        }
        // (Told again only when it turns out that somebody must do something.)
        if was.is_none_or(|w| w.retry_at_ms.is_some() != wait.is_some()) {
            // (Without the error: it may name the database.)
            let text = match to_do {
                None => {
                    "IDN Voice couldn't start (the log says why): it is tried again until it runs"
                }
                Some(t) => t,
            };
            self.event(
                "error",
                text,
                serde_json::json!({"part": "start", "retry_at": off.retry_at_ms.map(|m| m / 1000)}),
            );
        }
        (self.told)(Err(&off));
        wait
    }

    fn say(&self, line: &str) {
        let line = format!("site manager: {line}");
        crate::link::server::log_as(self.parts.log_name.as_deref(), &line);
    }

    fn event(&self, level: &str, text: &str, fields: serde_json::Value) {
        if let Some(j) = &self.parts.journal {
            j.emit(FAILED, level, text, fields);
        }
    }
}

/// What somebody must do about a start that failed with `e`, when trying again can't help: a
/// setting that is wrong (they are read once, as the program starts), a damaged database.
/// `None`: it may pass by itself.
fn lasting(e: &io::Error) -> Option<&'static str> {
    if e.kind() == io::ErrorKind::InvalidInput {
        Some(
            "IDN Voice can't start with a setting it has (the log says which): correct it and \
             start the Site Manager again",
        )
    } else if idn_store::Store::is_damaged(e) {
        Some(
            "IDN Voice can't start, its database is damaged (the log says how): put it back \
             from a backup or move it away, and start the Site Manager again",
        )
    } else {
        None
    }
}
