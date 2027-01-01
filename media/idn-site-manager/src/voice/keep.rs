//! The Voice a Site Manager was asked for, started and kept ([`idn_voice_server::Kept`]): in
//! this process, or the part that answers a Voice server ([`super::elsewhere`]).

use super::{Asked, Found, Parts, Running, Told, elsewhere, events_to, say_as, start_inner};
#[cfg(test)]
use idn_voice::Voice;
use idn_voice_server::By;
use idn_voice_server::keep::RETRY;
use std::time::Duration;

/// The one Voice of a Site Manager: running, or waiting for its next try. Dropped, it stops,
/// and so do the tries.
pub(crate) struct Kept {
    kept: idn_voice_server::Kept<Running>,
    apart: bool,
}

impl Kept {
    /// Voice started with `parts`, `told` how it went before this returns; `None` when it has
    /// neither voice nor messaging to run with ([`Parts::options`]). `apart`: it runs in a
    /// program of its own (`idn-voice-server`), which is answered here.
    pub(crate) fn start(parts: Parts, apart: bool, told: Told) -> Option<Kept> {
        Kept::start_as(parts, apart, told, RETRY)
    }

    /// [`start`](Self::start) in this process, the tries `gaps` apart: the first wait and the
    /// longest.
    #[cfg(test)]
    pub(super) fn start_every(
        parts: Parts,
        told: Told,
        gaps: (Duration, Duration),
    ) -> Option<Kept> {
        Kept::start_as(parts, false, told, gaps)
    }

    fn start_as(parts: Parts, apart: bool, told: Told, gaps: (Duration, Duration)) -> Option<Kept> {
        if !parts.options.runs() {
            return None;
        }
        let by = By {
            program: "the Site Manager",
            say: say_as(parts.log_name.clone()),
            events: events_to(parts.journal.clone()),
            quiet: Duration::ZERO,
        };
        let try_one: fn(Parts) -> std::io::Result<Running> = match apart {
            true => elsewhere::start,
            false => start_inner,
        };
        let start = Box::new(move || try_one(parts.clone()));
        let kept = idn_voice_server::Kept::start(start, told, by, gaps);
        Some(Kept { kept, apart })
    }

    /// Whether it runs in a program of its own, or is to once that part of it has started here:
    /// its store is that program's, open for as long as that one runs.
    pub(crate) fn apart(&self) -> bool {
        self.apart
    }

    /// The Voice that runs in this process.
    #[cfg(test)]
    pub(crate) fn voice(&self) -> Option<Voice> {
        self.kept.with(Running::voice).flatten()
    }

    /// The Voice there is, for a change of it ([`super::set_features`]) or its app data.
    pub(crate) fn asked(&self) -> Option<Asked> {
        self.kept.with(Running::asked).flatten()
    }

    /// Its HTTPS port, when it serves one now.
    pub(crate) fn port(&self) -> Option<u16> {
        self.kept.with(Running::port).flatten()
    }

    /// Where it is ([`Running::found`]).
    pub(crate) fn found(&self) -> Option<Found> {
        self.kept.with(Running::found).flatten()
    }

    /// Why it doesn't run, or what it runs without ([`Running::error`]).
    pub(crate) fn error(&self) -> Option<String> {
        match self.kept.off() {
            Some(off) => Some(off.error),
            None => self.kept.with(Running::error).flatten(),
        }
    }

    /// When it is tried again (Unix ms), while it waits for that.
    pub(crate) fn retry_at_ms(&self) -> Option<u64> {
        self.kept.off()?.next_ms()
    }

    /// Voice stops: app data handed to nobody from now on, and nothing tried again.
    pub(crate) fn data_off(&self) {
        self.kept.no_more_tries();
        match self.asked() {
            Some(Asked::Here(v)) => v.set_data_host(None),
            Some(Asked::Elsewhere(e)) => e.data_off(),
            None => {}
        }
    }

    /// Its routes (the API and the WebSocket), to mount at `/voice` on the HTTP port:
    /// `not_running` while it doesn't run; passed on to a Voice server, `not_reached` while
    /// that one doesn't answer.
    pub(crate) fn router(&self) -> axum::Router {
        self.kept.router()
    }
}
