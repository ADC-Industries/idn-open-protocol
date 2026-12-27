//! Library diagnostics. The library never writes to stdout or stderr itself; an
//! application that wants these messages installs a logger, or picks a format for the
//! standard one ([`set_format`]: plain lines on stderr, JSON lines on stdout, or none). It
//! is `idn_common::log`'s one logger, so the shared pieces below the library log to the
//! same place.

pub use idn_common::log::{log, log_as, named_line, set_logger, to_stderr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, OnceLock};

/// Lines of sound threads waiting for the logger, at most: more are lost, and counted.
const WAITING: usize = 64;

static LATER: OnceLock<SyncSender<Later>> = OnceLock::new();
static LOST: AtomicU64 = AtomicU64::new(0);

/// What a sound thread leaves for the log.
enum Later {
    Line(String),
    Clock(ClockLine),
}

/// What a program's clock has to say, as it is: its words are made by the thread that
/// writes them (a line made on the clock's own thread allocated there).
pub(crate) enum ClockLine {
    /// Site time stepped, `back` or forward by `ms`.
    Stepped {
        what: &'static str,
        back: bool,
        ms: f64,
    },
    /// Another source followed.
    Follows {
        what: &'static str,
        now: Followed,
        was: Followed,
    },
}

/// A clock's source, for the log: a device with its name.
pub(crate) struct Followed {
    pub by: &'static str,
    pub device: Option<Arc<str>>,
}

impl std::fmt::Display for Followed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.device {
            Some(name) => write!(f, "device {name}"),
            None => f.write_str(self.by),
        }
    }
}

impl std::fmt::Display for ClockLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClockLine::Stepped { what, back, ms } => write!(
                f,
                "{what} clock: its time stepped {} {ms:.0} ms; on from now",
                if *back { "back" } else { "forward" }
            ),
            ClockLine::Follows { what, now, was } => {
                write!(f, "{what} clock follows {now} (was {was})")
            }
        }
    }
}

/// Starts the thread that writes [`log_later`]'s lines, once a process: called where a
/// sound thread is started, not on one.
pub(crate) fn later_ready() {
    LATER.get_or_init(|| {
        let (tx, rx) = sync_channel(WAITING);
        let _ = std::thread::Builder::new()
            .name("idn-sound-log".into())
            .spawn(move || write_later(&rx, log));
        tx
    });
}

/// `line` for the log, from a sound thread: written by a thread of its own, never waited
/// for. A program's logger may write to a pipe nobody reads or to a slow disk (a clock
/// used to wait for it, at its worst moments: what it follows changed).
pub(crate) fn log_later(line: String) {
    give(LATER.get(), Later::Line(line));
}

/// [`log_later`] for a clock's own words: nothing is allocated or formatted here.
pub(crate) fn clock_later(line: ClockLine) {
    give(LATER.get(), Later::Clock(line));
}

fn give(to: Option<&SyncSender<Later>>, line: Later) {
    if to.is_none_or(|t| t.try_send(line).is_err()) {
        LOST.fetch_add(1, Ordering::Relaxed);
    }
}

/// Each line to `log`, and how many were lost before it.
fn write_later(lines: &Receiver<Later>, log: impl Fn(&str)) {
    for line in lines {
        let lost = LOST.swap(0, Ordering::Relaxed);
        if lost > 0 {
            log(&format!(
                "sound: {lost} lines of the sound threads lost: the log didn't keep up"
            ));
        }
        match line {
            Later::Line(l) => log(&l),
            Later::Clock(c) => log(&c.to_string()),
        }
    }
}

/// A logger that prints to stdout (used by the command-line tools).
/// A line that can't be written is lost.
pub fn print_logger(msg: &str) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stdout().lock(), "{msg}");
}

/// A logger that prints to stderr (a tool whose stdout is data, such as `idn doctor
/// --json`). A line that can't be written is lost.
pub fn eprint_logger(msg: &str) {
    to_stderr(msg);
}

/// How [`format_logger`] writes a line ([`set_format`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Format {
    /// The line as it is, on stderr.
    Plain,
    /// One JSON object per line on stdout, `{"level", "msg", "name", "time"}`: pino's
    /// shape, which an application's log collector reads. `time` is ms since 1970,
    /// `level` a word ([`level_of`]), `name` the program's.
    Json {
        /// The program's name, in each line's `name`.
        name: String,
    },
    /// Nothing.
    Off,
}

static FORMAT: std::sync::RwLock<Format> = std::sync::RwLock::new(Format::Plain);

/// Writes the process's log lines as `f` says from now on (it may be changed again), and
/// installs [`format_logger`] as the one logger (the first logger installed stays: one
/// installed before this keeps writing as it did). Plain until set.
pub fn set_format(f: Format) {
    use idn_common::sync::RwLockOk as _;
    *FORMAT.write_ok() = f;
    set_logger(format_logger);
}

/// A logger that writes each line in the format [`set_format`] chose, its level guessed
/// from its words ([`level_of`]).
pub fn format_logger(msg: &str) {
    line_at(level_of(msg), msg);
}

/// One line in the format [`set_format`] chose at `level` (`error`, `warn`, `info`), not
/// through the installed logger: for a program's own line whose level it knows (the
/// error that ends it).
pub fn line_at(level: &str, msg: &str) {
    use idn_common::sync::RwLockOk as _;
    use std::io::Write as _;
    // The line made under the lock, written after it: a slow stdout or stderr never holds
    // up a set_format() (nor, behind it, every other thread's line).
    let line = match &*FORMAT.read_ok() {
        Format::Off => return,
        Format::Plain => None,
        Format::Json { name } => Some(serde_json::json!({
            "time": idn_common::epoch::millis(),
            "level": level,
            "name": name,
            "msg": msg,
        })),
    };
    match line {
        None => to_stderr(msg),
        Some(line) => {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    }
}

/// A line's level from its words, since the one logger's lines carry none: `error` for a
/// panic, `warn` for something that failed or was refused, else `info`.
pub fn level_of(msg: &str) -> &'static str {
    let m = msg.to_ascii_lowercase();
    if m.contains("panic") {
        "error"
    } else if [
        "error",
        "failed",
        "can't",
        "cannot",
        "not taken",
        "damaged",
        "refused",
    ]
    .iter()
    .any(|w| m.contains(w))
    {
        "warn"
    } else {
        "info"
    }
}

/// A message that may repeat many times a second (a device's errors, refused peers): the
/// first logged at once, then at most one line per period with how many came since the
/// last line (and how long ago that was).
#[derive(Debug, Clone)]
pub struct Throttle {
    every: std::time::Duration,
    said: Option<std::time::Instant>,
    since: u64,
    /// The last message held back, and what they are called, for [`flush`](Self::flush).
    held: Option<(String, String)>,
}

impl Throttle {
    /// At most one line per `every`.
    pub const fn new(every: std::time::Duration) -> Throttle {
        Throttle {
            every,
            said: None,
            since: 0,
            held: None,
        }
    }

    /// One more `msg`: logged if due, with " (N more `what` in the last … s)" when others
    /// were held back. Whether it was logged.
    pub fn log(&mut self, msg: &str, what: &str) -> bool {
        let now = std::time::Instant::now();
        if self
            .said
            .is_some_and(|t| now.duration_since(t) < self.every)
        {
            self.since += 1;
            self.held = Some((msg.to_owned(), what.to_owned()));
            return false;
        }
        self.say(msg, what, now);
        true
    }

    /// The last message held back, if any, logged now with its count (before the throttle
    /// is dropped: else they went unsaid).
    pub fn flush(&mut self) {
        if let Some((msg, what)) = self.held.take() {
            self.since -= 1;
            self.say(&msg, &what, std::time::Instant::now());
        }
    }

    fn say(&mut self, msg: &str, what: &str, now: std::time::Instant) {
        match self.said {
            Some(t) if self.since > 0 => log(&format!(
                "{msg} ({} more {what} in the last {} s)",
                self.since,
                now.duration_since(t).as_secs().max(1)
            )),
            _ => log(msg),
        }
        (self.said, self.since, self.held) = (Some(now), 0, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A log that takes nothing holds up no sound thread: what doesn't fit is lost, and
    /// said.
    #[test]
    fn a_full_log_is_not_waited_for() {
        let (tx, rx) = sync_channel(2);
        for k in 0..5 {
            give(Some(&tx), Later::Line(format!("line {k}")));
        }
        drop(tx);
        let got = std::cell::RefCell::new(Vec::new());
        write_later(&rx, |l| got.borrow_mut().push(l.to_owned()));
        let got = got.into_inner();
        assert!(got[0].ends_with("the log didn't keep up"), "{got:?}");
        assert_eq!(got[1..], ["line 0", "line 1"]);
    }

    /// A clock's records in words, a device by its name.
    #[test]
    fn a_clocks_records_become_lines() {
        let follows = ClockLine::Follows {
            what: "desk",
            now: Followed {
                by: "device",
                device: Some("USB card".into()),
            },
            was: Followed {
                by: "own",
                device: None,
            },
        };
        assert_eq!(
            follows.to_string(),
            "desk clock follows device USB card (was own)"
        );
        let stepped = |back| ClockLine::Stepped {
            what: "desk",
            back,
            ms: 1500.4,
        };
        assert_eq!(
            stepped(true).to_string(),
            "desk clock: its time stepped back 1500 ms; on from now"
        );
        assert_eq!(
            stepped(false).to_string(),
            "desk clock: its time stepped forward 1500 ms; on from now"
        );
    }

    #[test]
    fn levels_come_from_the_words() {
        assert_eq!(level_of("thread 'x' panicked at src/a.rs"), "error");
        assert_eq!(level_of("site manager: join from 1.2.3.4: Refused"), "warn");
        assert_eq!(level_of("STUN failed: no answer"), "warn");
        assert_eq!(level_of("the config can't be read"), "warn");
        assert_eq!(
            level_of("site manager: QUIC seen from outside at 1.2.3.4:5"),
            "info"
        );
    }
}
