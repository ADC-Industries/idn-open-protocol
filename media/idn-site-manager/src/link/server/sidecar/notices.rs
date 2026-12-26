//! Voice's live notices on their way to the event streams connected now: never kept for a
//! later stream, never sent again, and never waiting for a reader. One that falls behind
//! loses the oldest; those of an SOS have room of their own, so ordinary talk never pushes
//! one out.

use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::broadcast::{
    self,
    error::{RecvError, TryRecvError},
};

/// A notice, with its place in the order they came.
type Numbered = (u64, Arc<Value>);

/// Where notices are sent from.
pub(super) struct Notices {
    sos: broadcast::Sender<Numbered>,
    others: broadcast::Sender<Numbered>,
    next: AtomicU64,
}

impl Notices {
    /// With room for `room` of an SOS's and `room` of the others for each reader (at least
    /// one, taken up to a power of two).
    pub fn new(room: usize) -> Notices {
        Notices {
            sos: broadcast::channel(room.max(1)).0,
            others: broadcast::channel(room.max(1)).0,
            next: AtomicU64::new(0),
        }
    }

    /// Notice `v` of type `kind` to the readers there are now. `false`: there is none.
    pub fn send(&self, kind: &str, v: Value) -> bool {
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let to = match kind {
            "voice.sos" | "voice.sos_realert" | "voice.sos_ack" => &self.sos,
            _ => &self.others,
        };
        to.send((n, Arc::new(v))).is_ok()
    }

    /// How many of the others the reader furthest behind hasn't read.
    pub fn unread(&self) -> usize {
        self.others.len()
    }

    /// A reader of the notices from now on.
    pub fn reader(&self) -> Reader {
        Reader {
            sos: self.sos.subscribe(),
            others: self.others.subscribe(),
            held: None,
        }
    }
}

/// One stream's reader.
pub(crate) struct Reader {
    sos: broadcast::Receiver<Numbered>,
    others: broadcast::Receiver<Numbered>,
    /// One taken while waiting ([`ready`](Self::ready)), given with the next
    /// [`take`](Self::take).
    held: Option<Numbered>,
}

impl Reader {
    /// Whether one waits that [`ready`](Self::ready) took.
    pub fn holds(&self) -> bool {
        self.held.is_some()
    }

    /// Waits until there is a notice, or some were lost: how many. (Let go of before it
    /// ends, nothing is lost.)
    pub async fn ready(&mut self) -> u64 {
        if self.holds() {
            return 0;
        }
        let r = tokio::select! {
            r = self.sos.recv() => r,
            r = self.others.recv() => r,
        };
        match r {
            Ok(v) => self.held = Some(v),
            Err(RecvError::Lagged(n)) => return n,
            // (The sender lives as long as the Site Manager, which the reader's holder holds.)
            Err(RecvError::Closed) => {}
        }
        0
    }

    /// The notices that came since the last take, oldest first, and how many were lost
    /// (past the room).
    pub fn take(&mut self) -> (Vec<Value>, u64) {
        let mut lost = 0;
        let mut all: Vec<Numbered> = self.held.take().into_iter().collect();
        for from in [&mut self.sos, &mut self.others] {
            loop {
                match from.try_recv() {
                    Ok(v) => all.push(v),
                    Err(TryRecvError::Lagged(n)) => lost += n,
                    Err(_) => break,
                }
            }
        }
        all.sort_by_key(|(n, _)| *n);
        (all.into_iter().map(|(_, v)| (*v).clone()).collect(), lost)
    }
}
