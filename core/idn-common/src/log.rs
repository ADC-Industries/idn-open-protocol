//! The one logger every IDN crate's diagnostics go to (`idn_open_protocol::log` is this,
//! with its extras): a program installs it once, and the library's lines and these
//! shared pieces' lines both reach it.

use crate::sync::LockOk as _;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

static LOGGER: OnceLock<fn(&str)> = OnceLock::new();

/// Installs the process-wide logger (first call wins).
pub fn set_logger(f: fn(&str)) {
    let _ = LOGGER.set(f);
}

/// Logs a diagnostic message through the installed logger ([`set_logger`]); nothing when
/// none is installed (a library never writes to stdout or stderr itself). A host may call
/// it for its own lines, to have them beside the library's.
///
/// A logger that panics loses its line, not the thread that logs. (One written with
/// `eprintln!` panics once standard error is gone or its disk is full: the first line after
/// that ended whichever thread said it.)
pub fn log(msg: &str) {
    if let Some(f) = LOGGER.get() {
        give(*f, msg);
    }
}

/// `msg` to logger `f`, whose panic stays here.
fn give(f: fn(&str), msg: &str) {
    let _ = std::panic::catch_unwind(|| f(msg));
}

/// One line on standard error; one that can't be written there is lost. (`eprintln!`
/// panics instead.)
pub fn to_stderr(msg: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr().lock(), "{msg}");
}

/// A log line `msg` after `name` (`[name] msg`); as it is without a name (or a blank one).
/// For a part of an application that runs more than once in one process, each under its
/// own name.
pub fn named_line(name: Option<&str>, msg: &str) -> String {
    match name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => format!("[{n}] {msg}"),
        None => msg.to_owned(),
    }
}

/// [`log`]s `msg` after `name` when there is one ([`named_line`]): the one way a line of a
/// part that runs more than once in a process (a Site Manager, the store it opened) is
/// told apart from the others'.
pub fn log_as(name: Option<&str>, msg: &str) {
    log(&named_line(name, msg));
}

/// [`log`], or stderr when no logger is installed: for the few lines that must not go
/// unsaid in a program that installs none (a real-time clock restarted after a panic, a
/// port range typed wrong).
#[doc(hidden)]
pub fn log_or_stderr(msg: &str) {
    match LOGGER.get() {
        Some(f) => give(*f, msg),
        None => to_stderr(msg),
    }
}

/// What fails now, each thing by a name of the caller's, for lines said once per change and
/// not at every try: when it starts to fail, when it fails for another reason, and when it
/// is over. (A file that couldn't be read was said at every read of it.)
#[derive(Debug, Default)]
pub struct Troubles(Mutex<BTreeMap<String, String>>);

impl Troubles {
    pub const fn new() -> Troubles {
        Troubles(Mutex::new(BTreeMap::new()))
    }

    /// `what` fails now because of `why`: whether that is news (it didn't, or for another
    /// reason), so whether to say it.
    pub fn is_new(&self, what: &str, why: &str) -> bool {
        let mut now = self.0.lock_ok();
        if now.get(what).is_some_and(|w| w == why) {
            return false;
        }
        now.insert(what.to_owned(), why.to_owned());
        true
    }

    /// `what` works now: whether it didn't before, so whether to say that it is over.
    pub fn over(&self, what: &str) -> bool {
        self.0.lock_ok().remove(what).is_some()
    }
}

/// The saved files that can't be used now, by path ([`file_trouble`]).
static FILES: Troubles = Troubles::new();

/// A saved file that is read again and again, as just read: `why` it couldn't be used, or
/// `None` when it could. Whether to say it: once for each reason, until it is read again.
pub fn file_trouble(path: &Path, why: Option<&str>) -> bool {
    let path = path.to_string_lossy();
    match why {
        Some(why) => FILES.is_new(&path, why),
        None => {
            FILES.over(&path);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_logger_that_panics_loses_its_line_only() {
        give(|_| panic!("standard error is gone"), "a line");
    }

    #[test]
    fn a_file_that_cant_be_read_is_said_once_until_it_is() {
        let (a, b) = (Path::new("log-test/a.json"), Path::new("log-test/b.json"));
        assert!(!file_trouble(a, None));
        assert!(file_trouble(a, Some("no access")));
        assert!(!file_trouble(a, Some("no access")));
        assert!(file_trouble(b, Some("no access")));
        assert!(!file_trouble(a, None));
        assert!(
            file_trouble(a, Some("no access")),
            "again, after it was read"
        );
    }

    #[test]
    fn a_trouble_is_news_once_until_it_changes_or_is_over() {
        static T: Troubles = Troubles::new();
        assert!(!T.over("a"));
        assert!(T.is_new("a", "no access"));
        assert!(!T.is_new("a", "no access"));
        assert!(T.is_new("b", "no access"), "each thing on its own");
        assert!(T.is_new("a", "i/o error"), "another reason");
        assert!(T.over("a"));
        assert!(!T.over("a"));
        assert!(T.is_new("a", "i/o error"));
        assert!(!T.is_new("b", "no access"));
    }

    #[test]
    fn a_name_goes_before_the_line() {
        assert_eq!(named_line(Some("acme"), "store: x"), "[acme] store: x");
        assert_eq!(named_line(Some(" acme "), "store: x"), "[acme] store: x");
        assert_eq!(named_line(Some(" "), "store: x"), "store: x");
        assert_eq!(named_line(None, "store: x"), "store: x");
    }
}
