//! Recordings that ended, their files still being written: waited for on a thread of their
//! own. A recordings' disk that doesn't answer holds up what waits for it, not the messages,
//! SOS records and entries the store's writer has.

use super::Transmission;
use super::writer::{Entry, Job, Shared};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, SyncSender};

/// What the thread is handed, in order.
pub(super) enum Ended {
    /// Run to wait for the file: the transmission to keep, or none. With the size counted
    /// for it; none: there was no room, it is waited for and left out.
    Recorded(
        Box<dyn FnOnce() -> Option<Transmission> + Send>,
        Option<u64>,
    ),
    /// Handed on to the writer once every recording before it is.
    Flush(SyncSender<Result<(), String>>),
}

/// The thread's loop, until the store lets go of its end of `rx`: each recording's entry to
/// the store's writer once its file is closed.
pub(super) fn run(rx: &Receiver<Ended>, writer: &Sender<Job>, shared: &Arc<Shared>) {
    while let Ok(e) = rx.recv() {
        match e {
            Ended::Recorded(wait, size) => {
                match (wait(), size) {
                    (Some(t), Some(size)) => {
                        let entry = Entry::Recorded(Box::new(t));
                        // (An error: the writer is gone, and nothing is kept any more.)
                        let _ = writer.send(Job::Entry(entry, size));
                    }
                    (None, Some(size)) => shared.done(size),
                    (_, None) => {}
                }
                // (After its entry is handed on: what finds none waiting asks the writer.)
                shared.file_closed();
            }
            Ended::Flush(answer) => {
                let _ = writer.send(Job::Flush(answer));
            }
        }
    }
}
