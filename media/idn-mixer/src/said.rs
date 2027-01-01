//! What the sound's threads, and the watch on what goes wrong, have to say for the log,
//! written there by a thread of its own: a program's logger may write to a pipe nobody reads
//! or a slow disk, and the desk's clock waited for it, at its worst moments (a late block,
//! its priority lost).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

/// Lines waiting for the logger, at most: more are lost, and counted.
const WAITING: usize = 64;

/// What a sound thread leaves for the log: words made beforehand, or numbers whose words
/// the thread that writes them makes (a line made on the desk's clock allocated there).
pub(crate) enum Said {
    Line(&'static str),
    /// Words made now: never from a sound thread.
    Text(String),
    /// Network audio's writing further ahead by this many ms from now on.
    NetFurther(usize),
    /// Network audio's writing back to this many ms ahead of the usual.
    NetCloser(usize),
}

impl From<&'static str> for Said {
    fn from(line: &'static str) -> Said {
        Said::Line(line)
    }
}

impl std::fmt::Display for Said {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Said::Line(l) => f.write_str(l),
            Said::Text(l) => f.write_str(l),
            Said::NetFurther(ms) => write!(
                f,
                "mixer: network audio: a block reached the device late; writing {ms} ms further ahead from now on"
            ),
            Said::NetCloser(ms) => write!(
                f,
                "mixer: network audio: no late block for 10 minutes; writing {ms} ms ahead of the usual now"
            ),
        }
    }
}

static TO_LOG: OnceLock<SyncSender<Said>> = OnceLock::new();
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

/// `what` for the log, from a sound thread or another that may not wait: never waits, and
/// formats and allocates nothing.
pub(crate) fn say(what: impl Into<Said>) {
    give(TO_LOG.get(), what.into());
}

fn give(to: Option<&SyncSender<Said>>, what: Said) {
    if to.is_none_or(|t| t.try_send(what).is_err()) {
        LOST.fetch_add(1, Ordering::Relaxed);
    }
}

/// Each line to `log`, and how many were lost before it.
fn write(lines: &Receiver<Said>, log: impl Fn(&str)) {
    for line in lines {
        let lost = LOST.swap(0, Ordering::Relaxed);
        if lost > 0 {
            log(&format!(
                "mixer: {lost} lines for the log lost: it didn't keep up"
            ));
        }
        match line {
            Said::Line(l) => log(l),
            said => log(&said.to_string()),
        }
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
            give(Some(&tx), Said::NetFurther(k));
        }
        drop(tx);
        let got = RefCell::new(Vec::new());
        write(&rx, |l| got.borrow_mut().push(l.to_owned()));
        let got = got.into_inner();
        assert!(got[0].contains("3 lines"), "{got:?}");
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[1].contains("writing 0 ms further ahead"), "{got:?}");
        assert!(got[2].contains("writing 1 ms further ahead"), "{got:?}");
    }
}
