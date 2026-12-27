//! The person at the machine asked to allow a session.

use super::*;
use crate::refused::Refusal;

impl Remote {
    /// Asks the person at the machine whether `user` may view (or control) its screen:
    /// `Ok(())` once allowed, else why not. No viewer's input is taken until it is answered,
    /// and what they hold down is let go. (The question is a window like any other: whoever
    /// controlled the screen could answer it for the person.)
    pub(super) async fn ask(
        &self,
        session: &str,
        user: &str,
        control: bool,
    ) -> Result<(), Refusal> {
        struct Asking<'a>(&'a AtomicUsize);
        impl Drop for Asking<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.asking.fetch_add(1, Ordering::SeqCst);
        let _asking = Asking(&self.asking);
        // (The helper lets go of what is held through it as it shows the question.)
        let holding: Vec<String> = self.held.lock_ok().keys().cloned().collect();
        for s in &holding {
            self.release_held(s);
        }
        // The Node in the person's own session, no worker: the question shown from here.
        if self.worker().is_none() && self.interactive() {
            idn_open_protocol::log::log(&format!(
                "remote: asking the person at the machine to allow {user} to {}",
                if control {
                    "control the screen"
                } else {
                    "view the screen"
                }
            ));
            let stopped = || self.cancelled.lock_ok().contains(session);
            return ask_here(user, control, stopped).await;
        }
        // Nobody logged on at the machine (the login screen): nobody to ask.
        #[cfg(windows)]
        if !crate::link::session::active_console_session()
            .is_some_and(crate::link::session::user_logged_on)
        {
            return Err(Code::NotRunning.why(
                "nobody is logged on at this machine to ask (the site's unattended \
                 support is off)",
            ));
        }
        let Some(worker) = self.worker() else {
            return Err(Code::NotRunning.why(
                "nobody to ask: the desktop helper isn't running on this machine (the site's \
                 unattended support is off)",
            ));
        };
        idn_open_protocol::log::log(&format!(
            "remote: asking the person at the machine to allow {user} to {}",
            if control {
                "control the screen"
            } else {
                "view the screen"
            }
        ));
        worker.ask(session, user, control, ASK_WAIT).await
    }

    /// Refused while the person at the machine is asked something ([`Remote::ask`]).
    pub(super) fn not_asking(&self) -> io::Result<()> {
        if self.asking.load(Ordering::SeqCst) == 0 {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            Code::Busy.why(
                "the person at the machine is being asked to allow a session: no input is \
                 taken until they answer",
            ),
        ))
    }
}

/// Asks the person at the machine from the Node's own process (it runs in their session):
/// `Ok(())` once allowed within [`ASK_WAIT`], else why not. The question goes off the screen
/// once `stopped`.
async fn ask_here(user: &str, control: bool, stopped: impl Fn() -> bool) -> Result<(), Refusal> {
    let (tx, mut rx) = tokio::sync::oneshot::channel::<(bool, String)>();
    let q = idn_input::ask::Question::ask(
        idn_input::ask::remote_text(user, control),
        ASK_WAIT,
        move |allow, why| {
            let _ = tx.send((allow, why));
        },
    );
    // (The question ends itself at ASK_WAIT; a little longer here, for it to say so.)
    let until = tokio::time::Instant::now() + ASK_WAIT + Duration::from_secs(5);
    let r = loop {
        match tokio::time::timeout(Duration::from_millis(200), &mut rx).await {
            Err(_) if stopped() => {
                q.close();
                return Err(Code::Conflict.why("stopped before it started"));
            }
            Err(_) if tokio::time::Instant::now() < until => {}
            r => break r,
        }
    };
    match r {
        Ok(Ok((true, _))) => Ok(()),
        Ok(Ok((false, why))) if !why.is_empty() => Err(Code::MachineRefused.why(why)),
        Ok(Ok((false, _))) => Err(Code::MachineRefused.why("refused by the person at the machine")),
        Ok(Err(_)) => Err(Code::Timeout.why("the question went away unanswered")),
        Err(_) => {
            q.close();
            Err(Code::Timeout.why(format!(
                "no answer from the person at the machine in {} s",
                ASK_WAIT.as_secs()
            )))
        }
    }
}
