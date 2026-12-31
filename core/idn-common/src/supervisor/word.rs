//! What tells a program that it is stopped because somebody asked for that, from any other
//! end: a file, named to the program in `IDN_STOP_WORD` as it starts and made by its
//! supervisor before it asks the program to stop for good. Without the file the end is one
//! nobody asked for: whoever ran it is ending or gone (a supervisor started again for an
//! update, one that crashed, a person logged off). A signal says the same for both, and
//! the program may run behind another one (`idn` on Windows): a file named in the
//! environment reaches it on every system.

use crate::log::log_or_stderr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The variable that names the file.
pub(super) const VARIABLE: &str = "IDN_STOP_WORD";

/// One program's file: not there until it is [said](Word::say), and gone with this.
#[derive(Debug)]
pub(super) struct Word {
    file: PathBuf,
    said: bool,
}

impl Word {
    /// For a program about to start: a name no other program has.
    pub(super) fn new() -> Word {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            "idn-stop-{}-{}-{}",
            std::process::id(),
            crate::epoch::now().as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        Word {
            file: crate::paths::runtime_dir_or_temp().join(name),
            said: false,
        }
    }

    /// What [`VARIABLE`] is for the program.
    pub(super) fn file(&self) -> &Path {
        &self.file
    }

    /// The stop to come is one somebody asked for. (To be said before the program is asked
    /// to stop.)
    pub(super) fn say(&mut self) {
        // (Never through a link, nor over a file there.)
        let made = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.file);
        match made {
            Ok(_) => self.said = true,
            Err(e) => log_or_stderr(&format!(
                "children: {}: {e}: a program that is stopped takes it for an end nobody asked for",
                self.file.display()
            )),
        }
    }
}

impl Drop for Word {
    fn drop(&mut self) {
        if self.said {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

/// Whether the stop this program was just asked for (a signal, on Windows the event) is one
/// somebody wants: true for a program that no [`Supervisor`](super::Supervisor) runs, as
/// only a person or its host stops it then; for one of a supervisor's, when that said so
/// before it asked. For a program that comes back to where it was unless it was stopped.
pub fn stop_was_asked() -> bool {
    let word = std::env::var_os(VARIABLE).filter(|v| !v.is_empty());
    asked_by(word.map(PathBuf::from).as_deref())
}

/// [`stop_was_asked`] with the file named, if one is.
fn asked_by(word: Option<&Path>) -> bool {
    word.is_none_or(|w| w.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program of a supervisor's was asked to stop only once that is said; one that has
    /// none always was. The file goes with its word, and two programs share none.
    #[test]
    fn a_stop_is_asked_for_once_it_is_said() {
        assert!(asked_by(None));
        let (mut word, other) = (Word::new(), Word::new());
        assert_ne!(word.file(), other.file());
        assert!(!asked_by(Some(word.file())));
        word.say();
        assert!(asked_by(Some(word.file())) && !asked_by(Some(other.file())));
        let file = word.file().to_owned();
        drop(word);
        assert!(!file.exists() && !asked_by(Some(&file)));
    }
}
