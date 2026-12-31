//! What the Site Manager sends down (idn-site-manager.md §SM.6.3, §SM.6.4): messages
//! handed to the local taker once each, and commands claimed by id on disk, then run by
//! the machine's program.

use super::*;
use idn_common::code::{Code, Refusal};

/// An item sent down being handed over ([`LinkClient::downlink`]): its claim goes when
/// this drops (taken, refused, not taken, or the stream gone).
struct DownlinkClaim<'a>(&'a LinkClient, [u8; 16]);

impl Drop for DownlinkClaim<'_> {
    fn drop(&mut self) {
        self.0.0.down.claims.lock_ok().remove(&self.1);
    }
}

/// A command marked running ([`LinkClient::command`]). Its run's answer goes to those
/// that came meanwhile ([`RunningMark::answered`]); a run that ends without one (its task
/// dropped half-way) takes its mark away all the same, and they are told the first run
/// ended rather than left waiting.
struct RunningMark<'a>(&'a LinkClient, [u8; 16]);

impl RunningMark<'_> {
    /// The run's answer `a` to those that came meanwhile; the mark goes with them.
    fn answered(self, a: &(u8, Vec<u8>)) {
        let waiting = self.0.0.down.running.lock_ok().remove(&self.1);
        for w in waiting.unwrap_or_default() {
            let _ = w.send(a.clone());
        }
        // (Taken away already: a later mark of the same id isn't this one's to take.)
        std::mem::forget(self);
    }
}

impl Drop for RunningMark<'_> {
    fn drop(&mut self) {
        self.0.0.down.running.lock_ok().remove(&self.1);
    }
}

/// What a command sent again after a restart of the Node is answered: its first run was
/// cut short, and may have done its work.
const CUT_SHORT: &str =
    "this command started before the Node restarted and may have run; it isn't run again";

impl LinkClient {
    /// An item sent down: to the handler, once (by id). While a handler is expected and
    /// not set yet (the Node starting), it waits for it: the Site Manager waits for the
    /// answer and sends the rest in order after it.
    pub(super) async fn downlink(&self, it: &Item) -> (u8, Vec<u8>) {
        // Claimed at the check (under the `seen` lock): one sent again while this one is
        // still being handed over (waiting for the taker) isn't handed over twice. It is
        // answered as an error, so the Site Manager sends it again later: by then it was
        // taken (a duplicate) or not (the claim let go, handed over then).
        let _claim = {
            let seen = self.0.down.seen.lock_ok();
            if seen.contains(&it.id) {
                return (wire::ST_DUPLICATE, Vec::new());
            }
            if !self.0.down.claims.lock_ok().insert(it.id) {
                return wire::refused(
                    wire::ST_ERROR,
                    Code::Busy.why("this item is being taken already"),
                );
            }
            DownlinkClaim(self, it.id)
        };
        let f = loop {
            // (Listening before looking: a handler set in between still wakes this.)
            let set = self.0.down.set.notified();
            tokio::pin!(set);
            set.as_mut().enable();
            let f = self.0.down.taker.lock_ok().clone();
            if f.is_some()
                || !self
                    .0
                    .down
                    .expected
                    .load(std::sync::atomic::Ordering::Relaxed)
                || self.stopped()
            {
                break f;
            }
            set.await;
        };
        let id = short_id(&it.id);
        let Some(f) = f else {
            static NONE: Mutex<idn_open_protocol::log::Throttle> = Mutex::new(
                idn_open_protocol::log::Throttle::new(Duration::from_secs(1)),
            );
            NONE.lock_ok().log(
                &format!(
                    "link: down {id} ({}): nothing on this machine takes it",
                    it.kind
                ),
                "not taken",
            );
            return wire::refused(
                wire::ST_UNKNOWN,
                Code::NotRunning.why("nothing on this machine takes it"),
            );
        };
        if !f(it) {
            idn_open_protocol::log::log(&format!("link: down {id} ({}): refused", it.kind));
            return (wire::ST_REFUSED, Vec::new());
        }
        // Each taken one said, at most one line a second (a plant's setpoints).
        static TAKEN: Mutex<idn_open_protocol::log::Throttle> = Mutex::new(
            idn_open_protocol::log::Throttle::new(Duration::from_secs(1)),
        );
        TAKEN
            .lock_ok()
            .log(&format!("link: down {id} ({}): taken", it.kind), "taken");
        // Seen before the claim goes (as `_claim` drops): no moment where it is neither.
        let mut seen = self.0.down.seen.lock_ok();
        seen.push_back(it.id);
        if seen.len() > 10_000 {
            seen.pop_front();
        }
        (wire::ST_OK, Vec::new())
    }

    /// A command, claimed by its id first (idn-site-manager.md §SM.6.3): one sent again (a retry, a Site
    /// Manager restart) gets the first one's answer, waits for it while it runs, or is
    /// said to have been cut short by a restart of the Node; never run twice. `slot`: the
    /// slot whose site's link it came on.
    pub(super) async fn command(&self, it: Item, slot: &str) -> (u8, Vec<u8>) {
        // Remote support (mouse and keys, the screen, chat) isn't claimed on disk: a
        // session's many inputs pushed the plant's commands out of the claims kept, and a
        // held plant command sent again would then run twice.
        // Sent again, an input is at worst repeated.
        // (A direct link's offer alike: a path asked again is a new one.)
        if it.kind.starts_with("remote.") || it.kind == crate::punch::DIRECT_OFFER {
            return self.run_command(it, slot).await.unwrap_or_else(|a| a);
        }
        let id = it.id;
        // Running here now: wait for that run's answer. Not running: marked so in the same
        // lock take as the look. (In two takes, with the claim on disk between them, the
        // same command arriving twice at once, as after a reconnect, passed the look
        // twice, and the second was answered "may have run" while the first ran.)
        let waiting = {
            let mut r = self.0.down.running.lock_ok();
            match r.entry(id) {
                std::collections::hash_map::Entry::Occupied(mut w) => {
                    let (tx, rx) = oneshot::channel();
                    w.get_mut().push(tx);
                    Some(rx)
                }
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(Vec::new());
                    None
                }
            }
        };
        if let Some(rx) = waiting {
            return rx.await.unwrap_or_else(|_| {
                wire::refused(wire::ST_ERROR, Code::Conflict.why("the first run ended"))
            });
        }
        let mark = RunningMark(self, id);
        // Claimed and answered on disk off the runtime's threads: each is a commit, and a
        // slow disk held up the pings and the serving.
        let me = self.clone();
        let claim = crate::blocking::run("claiming a command", move || me.0.outbox.claim(&id))
            .await
            .and_then(|r| r);
        let a = match claim {
            Ok(crate::store::Claim::Answered(st, p)) => (st, p),
            Ok(crate::store::Claim::CutShort) => {
                wire::refused(wire::ST_ERROR, Code::Conflict.why(CUT_SHORT))
            }
            Err(e) => wire::refused(
                wire::ST_ERROR,
                Refusal::from(e).said(|e| format!("claiming the command: {e}")),
            ),
            Ok(crate::store::Claim::New) => {
                let kind = it.kind.clone();
                let a = match self.run_command(it, slot).await {
                    Ok(a) => a,
                    // Never handed to the program (its queue full): nothing ran, so the
                    // claim goes and the same command sent again runs (
                    // kept, a passing full queue was its answer for good).
                    Err(a) => {
                        let me = self.clone();
                        let gone =
                            crate::blocking::run("letting a command's claim go", move || {
                                me.0.outbox.unclaim(&id)
                            })
                            .await
                            .and_then(|r| r);
                        if let Err(e) = gone {
                            idn_open_protocol::log::log(&format!(
                                "link: command {} ({}): its claim wasn't let go: {e}",
                                short_id(&id),
                                kind
                            ));
                        }
                        mark.answered(&a);
                        return a;
                    }
                };
                // Not kept: a resend of this command finds it claimed but unanswered (cut
                // short), and isn't run again.
                let (me, kept) = (self.clone(), a.clone());
                let kept = crate::blocking::run("keeping a command's answer", move || {
                    me.0.outbox.answered(&id, kept.0, &kept.1)
                })
                .await
                .and_then(|r| r);
                if let Err(e) = kept {
                    idn_open_protocol::log::log(&format!(
                        "link: command {} ({}): its answer wasn't kept: {e}",
                        short_id(&id),
                        kind
                    ));
                }
                a
            }
        };
        // Those that came meanwhile get the same answer.
        mark.answered(&a);
        a
    }

    /// A command run by the program: its answer, or `Err` with the answer when it was
    /// never handed over (nothing ran).
    async fn run_command(&self, it: Item, slot: &str) -> Result<(u8, Vec<u8>), (u8, Vec<u8>)> {
        let c_kind_is_screen_start = it.kind == "remote.screen.start";
        let (tx, rx) = oneshot::channel();
        let c = Command {
            kind: it.kind,
            payload: it.payload,
            id: idn_common::hex::hex(&it.id),
            slot: slot.to_owned(),
            reply: tx,
        };
        if self.0.commands.try_send(c).is_err() {
            return Err(wire::refused(
                wire::ST_UNKNOWN,
                Code::NotRunning.why("no program takes commands on this machine"),
            ));
        }
        let wait = if c_kind_is_screen_start {
            SCREEN_START_TIMEOUT
        } else {
            ANSWER_TIMEOUT
        };
        Ok(match tokio::time::timeout(wait, rx).await {
            Ok(Ok(a)) => a,
            Ok(Err(_)) => (wire::ST_UNKNOWN, Vec::new()),
            Err(_) => wire::refused(
                wire::ST_TIMEOUT,
                Code::Timeout.why("the program didn't answer in time"),
            ),
        })
    }
}
