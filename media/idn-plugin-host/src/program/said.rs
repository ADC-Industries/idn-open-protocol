//! What the thread that gathers the blocks has to say on standard error, written by a
//! thread of its own: standard error may be a pipe nobody reads, and the write then waited
//! with every chain's sound (or ended the program, once that pipe was closed).

use idn_common::log::to_stderr;
use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

/// Words that may wait to be written; one more is lost, and counted.
const WAITING: usize = 64;

static WORDS: OnceLock<SyncSender<Word>> = OnceLock::new();
static LOST: AtomicU64 = AtomicU64::new(0);

/// What happened to a chain; made into a line where it is written.
#[derive(Debug, Clone, Copy)]
pub(super) enum Word {
    /// It missed block `block`: left out until it answers.
    Missed { chain: u32, block: u64 },
    /// It answers again.
    Back { chain: u32 },
    /// Its audio thread ended: left out.
    Ended { chain: u32 },
}

impl fmt::Display for Word {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Word::Missed { chain, block } => write!(
                f,
                "chain {chain} missed block {block}: left out until it answers"
            ),
            Word::Back { chain } => write!(f, "chain {chain} answers again"),
            Word::Ended { chain } => write!(f, "chain {chain}'s audio thread ended: left out"),
        }
    }
}

/// Starts the thread that writes, once a process: before the caller is real-time.
pub(super) fn ready() {
    WORDS.get_or_init(|| {
        let (tx, rx) = sync_channel(WAITING);
        let _ = std::thread::Builder::new()
            .name("said".into())
            .spawn(move || write(&rx, &LOST, to_stderr));
        tx
    });
}

/// `word` for standard error, from a sound thread: nothing is formatted, written or waited
/// for here.
pub(super) fn say(word: Word) {
    give(WORDS.get(), &LOST, word);
}

fn give(to: Option<&SyncSender<Word>>, lost: &AtomicU64, word: Word) {
    if to.is_none_or(|t| t.try_send(word).is_err()) {
        lost.fetch_add(1, Ordering::Relaxed);
    }
}

/// Each word as a line `to`, and before it how many were lost.
fn write(words: &Receiver<Word>, lost: &AtomicU64, to: impl Fn(&str)) {
    for word in words {
        let n = lost.swap(0, Ordering::Relaxed);
        if n > 0 {
            to(&format!("idn-plugin-host: {n} lines lost"));
        }
        to(&format!("idn-plugin-host: {word}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// With nobody writing, the sound thread goes on at once: what doesn't fit is counted,
    /// and said when the writer comes to it.
    #[test]
    fn a_word_never_waits_for_the_writer() {
        let (tx, rx) = sync_channel(1);
        let lost = AtomicU64::new(0);
        give(Some(&tx), &lost, Word::Missed { chain: 3, block: 7 });
        give(Some(&tx), &lost, Word::Back { chain: 3 });
        give(None, &lost, Word::Ended { chain: 4 });
        assert_eq!(lost.load(Ordering::Relaxed), 2);
        drop(tx);
        let lines = RefCell::new(Vec::new());
        write(&rx, &lost, |l| lines.borrow_mut().push(l.to_owned()));
        assert_eq!(
            lines.into_inner(),
            [
                "idn-plugin-host: 2 lines lost",
                "idn-plugin-host: chain 3 missed block 7: left out until it answers",
            ]
        );
        assert_eq!(lost.load(Ordering::Relaxed), 0);
    }
}
