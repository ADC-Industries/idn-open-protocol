//! What the sound's threads have to say for the log, written there by a thread of its own:
//! a program's logger may write to a pipe nobody reads or a slow disk, and the desk's
//! clock waited for it, at its worst moments (a late block, its priority lost).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

/// Lines waiting for the logger, at most: more are lost, and counted.
const WAITING: usize = 64;

static TO_LOG: OnceLock<SyncSender<String>> = OnceLock::new();
static LOST: AtomicU64 = AtomicU64::new(0);

/// The thread that writes them, started once: called where a sound thread is started, not
/// on one.
pub(crate) fn ready() {
    TO_LOG.get_or_init(|| {
        let (tx, rx) = sync_channel(WAITING);
        let _ = std::thread::Builder::new()
            .name("idn-mixer-log".into())
            .spawn(move || write(&rx, idn_common::log::log));
        tx
    });
}

/// `line` for the log, from a sound thread: never waits.
pub(crate) fn say(line: String) {
    give(TO_LOG.get(), line);
}

fn give(to: Option<&SyncSender<String>>, line: String) {
    if to.is_none_or(|t| t.try_send(line).is_err()) {
        LOST.fetch_add(1, Ordering::Relaxed);
    }
}

/// Each line to `log`, and how many were lost before it.
fn write(lines: &Receiver<String>, log: impl Fn(&str)) {
    for line in lines {
        let lost = LOST.swap(0, Ordering::Relaxed);
        if lost > 0 {
            log(&format!(
                "mixer: {lost} lines of the sound threads lost: the log didn't keep up"
            ));
        }
        log(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A log that takes nothing holds up nobody: what doesn't fit is lost, and said.
    #[test]
    fn a_full_log_is_not_waited_for() {
        let (tx, rx) = sync_channel(2);
        for k in 0..5 {
            give(Some(&tx), format!("line {k}"));
        }
        drop(tx);
        let got = RefCell::new(Vec::new());
        write(&rx, |l| got.borrow_mut().push(l.to_owned()));
        let got = got.into_inner();
        assert!(got[0].contains("3 lines"), "{got:?}");
        assert_eq!(got[1..], ["line 0", "line 1"]);
    }
}
