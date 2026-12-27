//! The desktop worker as remote support has it: connected, gone and back, its sessions'
//! captures and pictures.

use super::*;

impl Remote {
    /// A helper connected to be the worker (idn-node.md §N.48.2): taken when no worker is
    /// connected, or when `replace` (the worker the service launched last, after a desktop
    /// switch say); else refused (`false`): one connection can't take over another's
    /// screen, questions and input. Any sessions already running (a desktop switch
    /// relaunched the helper) have their captures re-requested, so the screen keeps
    /// flowing to the same session on the new desktop.
    pub fn attach_worker(&self, conn: Arc<crate::link::worker::WorkerConn>, replace: bool) -> bool {
        {
            let mut w = self.worker.lock_ok();
            if w.is_some() && !replace {
                drop(w);
                idn_open_protocol::log::log(
                    "remote: a second desktop worker refused (one is connected)",
                );
                return false;
            }
            *w = Some(conn.clone());
            self.worker_attaches.fetch_add(1, Ordering::Relaxed);
        }
        for (session, h) in self.sessions.lock_ok().iter() {
            if let Some(p) = h.params {
                conn.resume_capture(session, p, &h.notice());
            }
        }
        idn_open_protocol::log::log("remote: the desktop worker connected");
        true
    }

    /// The worker disconnected (if this is still the current worker: a newer one may have
    /// replaced it): the sessions it was serving wait [`WORKER_RETURN_WAIT`] for the next
    /// one, and end unless one connected by then. On a desktop switch the old helper
    /// exits before the service launches the new one, so ending them at once left the new
    /// helper nothing to resume.
    pub fn detach_worker(self: &Arc<Self>, conn: &Arc<crate::link::worker::WorkerConn>) {
        let mut w = self.worker.lock_ok();
        if w.as_ref().is_some_and(|c| Arc::ptr_eq(c, conn)) {
            *w = None;
            let at = self.worker_attaches.load(Ordering::Relaxed);
            drop(w);
            idn_open_protocol::log::log("remote: the desktop worker disconnected");
            let me = Arc::downgrade(self);
            crate::link::client::runtime().spawn(async move {
                tokio::time::sleep(WORKER_RETURN_WAIT).await;
                let Some(me) = me.upgrade() else {
                    return;
                };
                // Under the worker's lock: a helper attaching meanwhile either came first
                // (and resumed them) or finds them ended.
                let w = me.worker.lock_ok();
                if w.is_none() && me.worker_attaches.load(Ordering::Relaxed) == at {
                    me.end_sessions();
                }
            });
        }
    }

    /// The capture of worker session `session` ended on `conn`'s helper by itself: the
    /// session waits [`WORKER_RETURN_WAIT`] for another helper (a desktop switch ends the
    /// old one's capture before the new one connects), which resumes it, and ends unless
    /// one connected by then.
    pub fn capture_ended(
        self: &Arc<Self>,
        conn: &Arc<crate::link::worker::WorkerConn>,
        session: &str,
    ) {
        if !self.is_worker(conn) {
            return;
        }
        let Some(stop) = self.sessions.lock_ok().get(session).map(|h| h.stop.clone()) else {
            return;
        };
        let at = self.worker_attaches.load(Ordering::Relaxed);
        let (me, session) = (Arc::downgrade(self), session.to_owned());
        crate::link::client::runtime().spawn(async move {
            tokio::time::sleep(WORKER_RETURN_WAIT).await;
            let Some(me) = me.upgrade() else {
                return;
            };
            if me.worker_attaches.load(Ordering::Relaxed) == at
                && let Some(h) = me.sessions.lock_ok().get_mut(&session)
                && Arc::ptr_eq(&h.stop, &stop)
            {
                idn_open_protocol::log::log(&format!(
                    "remote: session {session} ends: its capture on the desktop ended"
                ));
                h.end();
            }
        });
    }

    /// Whether `conn` is still the worker (not replaced by a newer launch).
    pub fn is_worker(&self, conn: &Arc<crate::link::worker::WorkerConn>) -> bool {
        self.worker
            .lock_ok()
            .as_ref()
            .is_some_and(|c| Arc::ptr_eq(c, conn))
    }

    pub(super) fn worker(&self) -> Option<Arc<crate::link::worker::WorkerConn>> {
        self.worker.lock_ok().clone()
    }

    /// Whether an in-session helper is connected (the worker path is in use).
    pub fn has_worker(&self) -> bool {
        self.worker.lock_ok().is_some()
    }

    /// A picture arrived from the helper for `session`: hand it to the session's pump
    /// (dropped if the pump is behind, and then those after it up to the next keyframe).
    pub fn feed_frame(&self, session: &str, frame: crate::link::worker::ScreenFrame) {
        let tx = self
            .sessions
            .lock_ok()
            .get(session)
            .and_then(|h| h.frame_tx.clone());
        if let Some(tx) = tx {
            tx.hand(frame);
        }
    }
}
