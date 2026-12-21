//! The one logger every IDN crate's diagnostics go to (`idn_open_protocol::log` is this,
//! with its extras): a program installs it once, and the library's lines and these
//! shared pieces' lines both reach it.

use std::sync::OnceLock;

static LOGGER: OnceLock<fn(&str)> = OnceLock::new();

/// Installs the process-wide logger (first call wins).
pub fn set_logger(f: fn(&str)) {
    let _ = LOGGER.set(f);
}

/// Logs a diagnostic message through the installed logger ([`set_logger`]); nothing when
/// none is installed (a library never writes to stdout or stderr itself). A host may call
/// it for its own lines, to have them beside the library's.
pub fn log(msg: &str) {
    if let Some(f) = LOGGER.get() {
        f(msg);
    }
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
        Some(f) => f(msg),
        None => eprintln!("{msg}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_goes_before_the_line() {
        assert_eq!(named_line(Some("acme"), "store: x"), "[acme] store: x");
        assert_eq!(named_line(Some(" acme "), "store: x"), "[acme] store: x");
        assert_eq!(named_line(Some(" "), "store: x"), "store: x");
        assert_eq!(named_line(None, "store: x"), "store: x");
    }
}
