//! The queue in front of the logger: a line is handed over and written by the log's own
//! thread, in the order said and with the time it was said ([`line_ms`]). Whoever logs waits
//! for nothing but the queue's own short lock. (The logger ran on the thread that logged: with
//! a log disk that hung or a pipe nobody read, each such thread stood still, holding whatever
//! it had locked.) A full queue takes no more: how many lines were left out is said where
//! they are missing, once the log takes lines again.
//!
//! What a program says on standard output has a queue and a thread of its own: a full pipe
//! there holds up neither the logger nor standard error, and so not the program's log file.

use super::{give, to_stderr, to_stdout};
use crate::epoch;
use crate::sync::{CondvarOk as _, LockOk as _};
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

/// Lines that may wait for the logger, and as many for standard output, unless
/// `IDN_LOG_QUEUE` says another number.
pub const LINES: usize = 2000;

/// The most `IDN_LOG_QUEUE` may say.
const LINES_MOST: usize = 100_000;

/// How long [`before_exit`] waits for the lines still to be written.
pub const LAST_LINES: Duration = Duration::from_secs(1);

const SIZE: &str = "IDN_LOG_QUEUE";

/// The logger's lines and standard error's.
static LOG: Writer = Writer::new("idn-log-lines", Out::Log);
/// Standard output's.
static STDOUT: Writer = Writer::new("idn-out-lines", Out::Stdout);

thread_local! {
    /// Whose lines this thread writes (`None`: it is no writer).
    static WRITES: Cell<Option<Out>> = const { Cell::new(None) };
    /// When the line this thread writes now was said (ms since 1970).
    static SAID: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Where a line goes: the installed logger, or standard error.
type To = fn(&str);

/// Lines left out one after the other.
struct Lost {
    lines: u64,
    to: To,
}

struct Line {
    to: To,
    text: String,
    ms: u64,
    /// What was left out just before it.
    lost: Option<Lost>,
}

struct Waiting {
    lines: VecDeque<Line>,
    /// The lines that may wait.
    most: usize,
    /// Left out since the last line taken.
    lost: Option<Lost>,
    /// Lines taken since the start, and written of them.
    taken: u64,
    written: u64,
}

struct Queue {
    waiting: Mutex<Waiting>,
    came: Condvar,
    wrote: Condvar,
}

impl Queue {
    const fn new(most: usize) -> Queue {
        Queue {
            waiting: Mutex::new(Waiting {
                lines: VecDeque::new(),
                most,
                lost: None,
                taken: 0,
                written: 0,
            }),
            came: Condvar::new(),
            wrote: Condvar::new(),
        }
    }

    /// `text`, said at `ms`, for `to`: left out when the queue is full.
    fn add(&self, to: To, text: String, ms: u64) {
        let mut w = self.waiting.lock_ok();
        if w.lines.len() >= w.most {
            w.lost.get_or_insert(Lost { lines: 0, to }).lines += 1;
            return;
        }
        let lost = w.lost.take();
        w.lines.push_back(Line { to, text, ms, lost });
        w.taken += 1;
        drop(w);
        self.came.notify_one();
    }

    /// The next line, waited for: when none is left, how many were left out after the last.
    fn next(&self) -> Line {
        let mut w = self.waiting.lock_ok();
        loop {
            if let Some(line) = w.lines.pop_front() {
                return line;
            }
            if let Some(lost) = w.lost.take() {
                w.taken += 1;
                return Line {
                    to: lost.to,
                    text: left_out(lost.lines),
                    ms: epoch::millis(),
                    lost: None,
                };
            }
            w = self.came.wait_ok(w);
        }
    }

    /// The next line written, with nothing locked.
    fn write_next(&self) {
        let line = self.next();
        if let Some(lost) = &line.lost {
            write(lost.to, &left_out(lost.lines), line.ms);
        }
        write(line.to, &line.text, line.ms);
        self.waiting.lock_ok().written += 1;
        self.wrote.notify_all();
    }

    /// Waits until what was said before is written, `within` at most: whether it is.
    fn flush(&self, within: Duration) -> bool {
        let w = self.waiting.lock_ok();
        // (What was left out last is a line still to be written.)
        let all = w.taken + u64::from(w.lost.is_some());
        let (_w, late) = (self.wrote).wait_timeout_while_ok(w, within, |w| w.written < all);
        !late
    }
}

fn left_out(lines: u64) -> String {
    format!("{lines} log lines were left out: the log took none")
}

fn write(to: To, text: &str, ms: u64) {
    SAID.set(Some(ms));
    give(to, text);
    SAID.set(None);
}

/// `IDN_LOG_QUEUE` as set: the lines that may wait, `None` for what is no such number.
fn size(set: Option<&str>) -> Option<usize> {
    match set {
        None => Some(LINES),
        Some(v) => (v.trim().parse::<usize>().ok()).filter(|n| (1..=LINES_MOST).contains(n)),
    }
}

/// What a writer writes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Out {
    Log,
    Stdout,
}

/// A queue and the thread that writes its lines.
struct Writer {
    queue: Queue,
    thread: &'static str,
    out: Out,
    /// Whether the thread runs, once it was to.
    started: OnceLock<bool>,
}

impl Writer {
    const fn new(thread: &'static str, out: Out) -> Writer {
        Writer {
            queue: Queue::new(LINES),
            thread,
            out,
            started: OnceLock::new(),
        }
    }

    /// Starts the thread, once a process. `false`: there is none.
    fn start(&'static self) -> bool {
        *self.started.get_or_init(|| {
            let most = size(crate::switches::value(SIZE).as_deref());
            self.queue.waiting.lock_ok().most = most.unwrap_or(LINES);
            let writer = std::thread::Builder::new().name(self.thread.into());
            let begun = writer.spawn(move || {
                WRITES.set(Some(self.out));
                if most.is_none() && self.out == Out::Log {
                    super::log_or_stderr(&format!(
                        "{SIZE} is not a number of lines, 1 to {LINES_MOST}: {LINES} used"
                    ));
                }
                loop {
                    self.queue.write_next();
                }
            });
            if begun.is_err() {
                return false;
            }
            at_exit();
            true
        })
    }

    fn hand(&'static self, to: To, msg: &str) {
        if self.is_here() || !self.start() {
            give(to, msg);
        } else {
            self.queue.add(to, msg.to_owned(), epoch::millis());
        }
    }

    /// Whether this is its thread.
    fn is_here(&self) -> bool {
        WRITES.get() == Some(self.out)
    }

    fn flush(&self, within: Duration) -> bool {
        self.is_here() || self.queue.flush(within)
    }
}

/// Starts the logger's thread, for the lines to come.
pub(super) fn start() {
    LOG.start();
}

/// `msg` for `to`, by the log's own thread, in its turn among the other lines. (What a logger
/// itself logs is written at once, and so is every line of a process that could start no
/// thread.)
pub fn hand(to: To, msg: &str) {
    LOG.hand(to, msg);
}

/// One line on standard error, as [`to_stderr`] writes it, but never waited for: in its turn
/// among the [`log`](super::log)'s lines, by the thread that writes those.
pub fn stderr_later(msg: &str) {
    hand(to_stderr, msg);
}

/// [`stderr_later`] for a line that isn't over: `msg` as it is, without a line end (a count
/// that is written over itself).
pub fn stderr_part_later(msg: &str) {
    hand(to_stderr_part, msg);
}

fn to_stderr_part(msg: &str) {
    use std::io::Write as _;
    let _ = std::io::stderr().lock().write_all(msg.as_bytes());
}

/// One line on standard output, never waited for: a program's own lines about what it does
/// (not a command's answer, which is written whole however slowly it is read). Written by a
/// thread of its own, in the order of these lines.
pub fn stdout_later(msg: &str) {
    STDOUT.hand(to_stdout, msg);
}

/// [`stdout_later`] for a tool run by hand: it ends once nobody reads its output any more (`|
/// head`, a closed terminal), with the status it has when `println!` finds that.
pub fn stdout_while_read(msg: &str) {
    STDOUT.hand(to_stdout_or_end, msg);
}

fn to_stdout_or_end(msg: &str) {
    use std::io::Write as _;
    // (Let go before the end: the logger may want it for its last lines.)
    let written = writeln!(std::io::stdout().lock(), "{msg}");
    if let Err(e) = written
        && e.kind() == std::io::ErrorKind::BrokenPipe
    {
        exit(if cfg!(unix) { 141 } else { 1 });
    }
}

/// For a logger: when the line it is given was said, in ms since 1970. (It may have waited
/// for the ones before it.) Anywhere else: now.
pub fn line_ms() -> u64 {
    SAID.get().unwrap_or_else(epoch::millis)
}

/// Waits until every line said before this is written, `within` at most: whether they are.
/// Called by the logger itself it doesn't wait for the logger's lines.
pub fn flush(within: Duration) -> bool {
    let end = Instant::now() + within;
    let log = LOG.flush(within);
    STDOUT.flush(end.saturating_duration_since(Instant::now())) && log
}

/// [`flush`] for the logger's lines and standard error's alone, whatever standard output does.
pub fn flush_log(within: Duration) -> bool {
    LOG.flush(within)
}

/// The lines still waiting written before the process ends, once, for [`LAST_LINES`] at most.
/// For who ends it in a way of their own (a signal, `abort`): [`exit`] does it, and so does
/// a return from `main`.
pub fn before_exit() {
    static ONCE: Once = Once::new();
    // (Not by the logger's own thread: the one that ends the process may wait for that.)
    if !LOG.is_here() {
        ONCE.call_once(|| {
            flush(LAST_LINES);
        });
    }
}

/// `std::process::exit`, the lines still waiting written first ([`before_exit`]): that one
/// ends a Windows process at once, with whatever its log hadn't written yet.
pub fn exit(status: i32) -> ! {
    before_exit();
    std::process::exit(status)
}

/// [`before_exit`] at the end of `main`, and (not on Windows) at `std::process::exit`.
fn at_exit() {
    static ONCE: Once = Once::new();
    extern "C" fn last_lines() {
        before_exit();
    }
    #[cfg(unix)]
    use libc::atexit;
    #[cfg(windows)]
    unsafe extern "C" {
        fn atexit(call: extern "C" fn()) -> std::ffi::c_int;
    }
    // SAFETY: the C runtime's own list of what to call at the end; a plain function.
    ONCE.call_once(|| unsafe {
        atexit(last_lines);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::MutexGuard;

    const LONG: Duration = Duration::from_secs(20);

    /// A log that can be held up, and what it was given: each line and when it was said.
    struct Log {
        held: Mutex<()>,
        got: Mutex<Vec<(String, u64)>>,
    }

    impl Log {
        const fn new() -> Log {
            Log {
                held: Mutex::new(()),
                got: Mutex::new(Vec::new()),
            }
        }

        fn take(&self, line: &str) {
            drop(self.held.lock_ok());
            self.got.lock_ok().push((line.to_owned(), line_ms()));
        }

        fn lines(&self) -> Vec<(String, u64)> {
            self.got.lock_ok().clone()
        }
    }

    /// The queue `q` written by a thread of its own, its log held up by the guard given; the
    /// writer already has the first line, `line 0`.
    fn held_up(q: &'static Queue, log: &'static Log, to: To) -> MutexGuard<'static, ()> {
        let held = log.held.lock_ok();
        std::thread::spawn(move || {
            loop {
                q.write_next();
            }
        });
        q.add(to, "line 0".into(), 100);
        crate::testing::wait_for("the line at the log", LONG, || {
            q.waiting.lock_ok().lines.is_empty()
        });
        held
    }

    fn line(k: u64) -> (String, u64) {
        (format!("line {k}"), 100 + k)
    }

    /// While the log takes nothing every line is handed over at once, on the thread that
    /// holds the log up; what fits is written afterwards in its order, with the time each was
    /// said, and how many didn't fit where they are missing.
    #[test]
    fn a_log_that_hangs_is_not_waited_for() {
        static Q: Queue = Queue::new(3);
        static LOG: Log = Log::new();
        let to: To = |l| LOG.take(l);
        let held = held_up(&Q, &LOG, to);
        for k in 1..=5 {
            Q.add(to, line(k).0, line(k).1);
        }
        assert!(!Q.flush(Duration::ZERO), "nothing is written yet");
        assert!(LOG.lines().is_empty());
        drop(held);
        assert!(Q.flush(LONG));
        let mut got = LOG.lines();
        // (Nothing said since: told once the others are written.)
        assert_eq!(got.pop().unwrap().0, left_out(2));
        assert_eq!(got, [line(0), line(1), line(2), line(3)]);
        Q.add(to, line(6).0, line(6).1);
        assert!(Q.flush(LONG));
        assert_eq!(LOG.lines().last(), Some(&line(6)), "counted once");
    }

    /// Lines left out between two that were taken are said between those two.
    #[test]
    fn lines_left_out_are_said_where_they_are_missing() {
        static Q: Queue = Queue::new(1);
        static LOG: Log = Log::new();
        let to: To = |l| LOG.take(l);
        for k in 0..3 {
            Q.add(to, line(k).0, line(k).1);
        }
        // (One round of the writer's, here.)
        Q.write_next();
        Q.add(to, line(3).0, line(3).1);
        Q.write_next();
        assert_eq!(LOG.lines(), [line(0), (left_out(2), 103), line(3)]);
        assert!(Q.flush(Duration::ZERO), "nothing is left to say");
    }

    /// A logger that panics loses its line only: the next is written.
    #[test]
    fn the_writer_outlives_a_logger_that_panics() {
        static Q: Queue = Queue::new(4);
        static LOG: Log = Log::new();
        Q.add(|_| panic!("standard error is gone"), "lost".into(), 1);
        Q.add(|l| LOG.take(l), line(1).0, line(1).1);
        Q.write_next();
        Q.write_next();
        assert_eq!(LOG.lines(), [line(1)]);
    }

    /// The process's own logger, as a program has it: called on another thread, and what was
    /// said is written once the end of the process waited for it.
    #[test]
    fn the_last_lines_are_written_before_the_end() {
        static HERE: Mutex<Vec<(String, bool)>> = Mutex::new(Vec::new());
        super::super::set_logger(|l| {
            // (Other tests of this process may log too.)
            if l.starts_with("queue test ") {
                HERE.lock_ok().push((l.to_owned(), LOG.is_here()));
            }
        });
        for k in 0..50 {
            super::super::log(&format!("queue test {k}"));
        }
        before_exit();
        let got = HERE.lock_ok().clone();
        let all: Vec<_> = (0..50).map(|k| (format!("queue test {k}"), true)).collect();
        assert_eq!(got, all);
    }

    /// Standard output that takes nothing holds up only its own lines: the log's are written,
    /// and waiting for all of them ends with the time given.
    #[test]
    fn a_full_standard_output_holds_up_no_log() {
        static OUT: Log = Log::new();
        static HEARD: Log = Log::new();
        let held = OUT.held.lock_ok();
        STDOUT.hand(|l| OUT.take(l), "to standard output");
        LOG.hand(|l| HEARD.take(l), "to the log");
        assert!(flush_log(LONG));
        assert_eq!(HEARD.lines().len(), 1);
        assert!(!flush(Duration::ZERO));
        assert!(OUT.lines().is_empty());
        drop(held);
        assert!(flush(LONG));
        assert_eq!(OUT.lines().len(), 1);
    }

    #[test]
    fn the_size_set_is_a_number_of_lines() {
        assert_eq!(size(None), Some(LINES));
        assert_eq!(size(Some(" 50 ")), Some(50));
        for wrong in ["0", "-1", "many", "100001"] {
            assert_eq!(size(Some(wrong)), None, "{wrong}");
        }
    }
}
