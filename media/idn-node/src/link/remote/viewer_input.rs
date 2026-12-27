//! A viewer's input put into the machine, and what they hold down let go.

use super::*;
use crate::link::input::Event;
use idn_open_protocol::trust::check_remote_text;

#[derive(Deserialize)]
struct InputBody {
    #[serde(default)]
    session: String,
    events: Vec<Event>,
}

impl Remote {
    /// Lets go of the keys and mouse buttons a session's viewer still holds down on the
    /// Node-injected desktop. Every way a session ends comes here (a stop, the link or
    /// stream dropping, remote support switched off), so nothing stays pressed.
    pub(super) fn release_held(&self, session: &str) {
        // Taken out first, its lock let go: `input` takes the injector, then `held`, and
        // holding `held` here while taking the injector deadlocked the two.
        let held = self.held.lock_ok().remove(session);
        if let Some(mut h) = held {
            let mut inj = self.injector.lock_ok();
            for e in h.release() {
                let _ = inj.inject(&e);
            }
        }
    }

    pub(super) async fn input(&self, payload: &[u8]) -> io::Result<serde_json::Value> {
        self.check_enabled()?;
        let b: InputBody = serde_json::from_slice(payload).map_err(bad_request)?;
        for e in &b.events {
            if let Event::ClipboardSet { text } = e {
                check_remote_text("the clipboard", text).map_err(too_large)?;
            }
        }
        // Only for a session this machine is showing (its banner on, its start audited).
        // A new viewer's first input often follows a join; ask for a keyframe so a late
        // decoder can start. (Harmless if one is already due.)
        let worker = self.worker();
        match self.sessions.lock_ok().get(&b.session) {
            // Ended (its pump still closing; a worker session's capture already let go):
            // nothing is injected for it any more, by the helper or the Node.
            Some(h) if h.stop.load(Ordering::Relaxed) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    Code::NotFound.why("no such screen session"),
                ));
            }
            // A worker's session waiting for the next worker ([`Remote::detach_worker`]):
            // nothing is injected from the Node meanwhile.
            Some(h) if h.params.is_some() && worker.is_none() => {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    Code::NotRunning.why("the desktop helper is reconnecting"),
                ));
            }
            Some(h) if h.controlling => h.want_key.store(true, Ordering::Relaxed),
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    Code::NotAllowed.why("this screen session is view-only"),
                ));
            }
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    Code::NotFound.why("no such screen session"),
                ));
            }
        }
        // The helper injects on the interactive desktop when one is connected; otherwise
        // the Node does (Linux, tests).
        self.not_asking()?;
        if let Some(worker) = worker {
            let events = serde_json::to_value(&b.events).unwrap_or_default();
            let clip = worker.input(&b.session, &events).await;
            return clipboard_answer(clip);
        }
        let mut clipboard = None;
        let mut inj = self.injector.lock_ok();
        let mut held = self.held.lock_ok();
        // Checked again under the locks: a session that ended since the check above has
        // already let go of its keys, and nothing may be pressed for it afterwards.
        let live = self
            .sessions
            .lock_ok()
            .get(&b.session)
            .is_some_and(|h| !h.stop.load(Ordering::Relaxed));
        if !live {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                Code::NotFound.why("no such screen session"),
            ));
        }
        // (Under the locks too: a question opened since lets go of what is held under them.)
        self.not_asking()?;
        let h = held.entry(b.session.clone()).or_default();
        for e in &b.events {
            match inj.inject(e) {
                Ok(Some(text)) => {
                    h.note(e);
                    clipboard = Some(text);
                }
                Ok(None) => h.note(e),
                Err(e) => return Err(e),
            }
        }
        drop((inj, held));
        clipboard_answer(clipboard)
    }
}

/// The answer to `remote.input` with the station's clipboard when one was read: refused
/// when it is over [`MAX_REMOTE_TEXT`](idn_open_protocol::trust::MAX_REMOTE_TEXT) as it
/// travels (a larger answer would close the trust connection), whichever way it goes.
pub(super) fn clipboard_answer(clipboard: Option<String>) -> io::Result<serde_json::Value> {
    match clipboard {
        Some(t) => {
            check_remote_text("the machine's clipboard", &t).map_err(too_large)?;
            Ok(serde_json::json!({ "clipboard": t }))
        }
        None => Ok(serde_json::json!({})),
    }
}
