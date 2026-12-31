//! What the sound's threads have to say (a device's errors, its rate found wrong), said by
//! threads of their own: a program's logger may write to a pipe nobody reads or a slow
//! disk, and the sound card's thread waited for it. Two threads: one takes the words into
//! the stream's health and makes the log's lines, which never waits for the logger; the
//! other writes them.

use crate::capture::{State, Verdict};
use crate::playback::Timing;
use idn_common::sync::LockOk as _;
use idn_open_protocol::log::Throttle;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// What waits for either thread, at most: more is lost, and counted.
const WAITING: usize = 64;
/// A device's errors in the log: the first at once, then a line this often with the count
/// (a card that can't keep its buffer gives about 30 a second).
const ERROR_LINES: Duration = Duration::from_secs(10);

/// A log line's throttle, shared with the thread that writes.
pub(crate) type Often = Arc<Mutex<Throttle>>;

enum Line {
    Once(String),
    /// By its throttle, what the others are called.
    Often(Often, String, &'static str),
}

enum Told {
    /// A device's error, with the callbacks' longest wait and longest run (µs).
    Fault(Arc<Faults>, cpal::Error, (u64, u64)),
    /// A device's buffer ran empty, found here and not told by the audio system.
    #[cfg_attr(not(windows), allow(dead_code))]
    Empty(Arc<RanEmpty>),
    /// A capture's rate judged; whether its blocks are held to the rate from here.
    Rate(Arc<State>, Verdict, bool),
}

static TOLD: OnceLock<SyncSender<Told>> = OnceLock::new();
static LINES: OnceLock<SyncSender<Line>> = OnceLock::new();
static LOST: AtomicU64 = AtomicU64::new(0);

/// The two threads, started once: called where a stream is opened, not on a sound thread.
pub(crate) fn ready() {
    LINES.get_or_init(|| {
        let (tx, rx) = sync_channel(WAITING);
        let _ = std::thread::Builder::new()
            .name("idn-audio-log".into())
            .spawn(move || write(&rx, idn_open_protocol::log::log));
        tx
    });
    TOLD.get_or_init(|| {
        let (tx, rx) = sync_channel(WAITING);
        let _ = std::thread::Builder::new()
            .name("idn-audio-told".into())
            .spawn(move || {
                for t in rx {
                    take(t);
                }
            });
        tx
    });
}

/// `line` for the log: never waits.
pub(crate) fn say(line: String) {
    give(LINES.get(), Line::Once(line));
}

/// `line` for the log by its throttle (`what` the lines held back are called): never waits.
pub(crate) fn say_often(often: &Often, line: String, what: &'static str) {
    give(LINES.get(), Line::Often(often.clone(), line, what));
}

/// A capture's rate judged, from its own thread: allocates nothing, never waits.
pub(crate) fn rate(state: &Arc<State>, v: Verdict, held: bool) {
    give(TOLD.get(), Told::Rate(state.clone(), v, held));
}

fn give<T>(to: Option<&SyncSender<T>>, x: T) {
    if to.is_none_or(|t| t.try_send(x).is_err()) {
        LOST.fetch_add(1, Ordering::Relaxed);
    }
}

fn take(t: Told) {
    match t {
        Told::Fault(f, e, timing) => {
            (f.note)(&e);
            say_often(&f.often, f.line(&e, timing), "errors");
        }
        Told::Empty(e) => {
            e.health.error(RAN_EMPTY.to_owned());
            say_often(&e.often, format!("audio playback: {RAN_EMPTY}"), "errors");
        }
        Told::Rate(state, v, held) => say(format!("audio capture: {}", state.rate_judged(v, held))),
    }
}

/// Each line to `log`, and how many were lost before it.
fn write(lines: &Receiver<Line>, log: impl Fn(&str)) {
    for line in lines {
        let lost = LOST.swap(0, Ordering::Relaxed);
        if lost > 0 {
            log(&format!(
                "audio: {lost} lines of the sound threads lost: the log didn't keep up"
            ));
        }
        match line {
            Line::Once(l) => log(&l),
            Line::Often(t, l, what) => {
                t.lock_ok().log(&l, what);
            }
        }
    }
}

/// What is said of a device's buffer that ran empty.
const RAN_EMPTY: &str = "the device's buffer ran empty (its thread was kept from running)";

/// A playing device's times without sound where the audio system tells of none (Windows'
/// low-latency mode), handed over by the thread that fills it.
pub(crate) struct RanEmpty {
    health: crate::health::SharedHealth,
    often: Often,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl RanEmpty {
    pub(crate) fn new(health: crate::health::SharedHealth) -> Arc<RanEmpty> {
        Arc::new(RanEmpty {
            health,
            often: Arc::new(Mutex::new(Throttle::new(ERROR_LINES))),
        })
    }

    /// It ran empty, from the stream's own thread: allocates nothing, never waits.
    pub(crate) fn tell(self: &Arc<Self>) {
        give(TOLD.get(), Told::Empty(self.clone()));
    }
}

/// One device stream's errors, handed over by its error callback, which cpal calls on the
/// stream's own thread.
pub(crate) struct Faults {
    /// `audio playback`, `audio capture`.
    what: &'static str,
    /// The device's buffer asked for (none: its default) and its rate.
    frames: Option<u32>,
    rate: u32,
    /// After the error's words.
    hint: String,
    timing: Arc<Timing>,
    /// Takes the error into the stream's health.
    note: Box<dyn Fn(&cpal::Error) + Send + Sync>,
    often: Often,
}

impl Faults {
    pub(crate) fn new(
        what: &'static str,
        (frames, rate): (Option<u32>, u32),
        hint: String,
        timing: Arc<Timing>,
        note: impl Fn(&cpal::Error) + Send + Sync + 'static,
    ) -> Arc<Faults> {
        Arc::new(Faults {
            what,
            frames,
            rate,
            hint,
            timing,
            note: Box::new(note),
            often: Arc::new(Mutex::new(Throttle::new(ERROR_LINES))),
        })
    }

    /// An error, from the stream's own thread: allocates nothing, never waits.
    pub(crate) fn tell(self: &Arc<Self>, e: cpal::Error) {
        give(TOLD.get(), Told::Fault(self.clone(), e, self.timing.take()));
    }

    fn line(&self, e: &cpal::Error, timing: (u64, u64)) -> String {
        let when = Timing::words(timing, self.frames, self.rate);
        format!("{}: {e}{when}{}", self.what, self.hint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::time::Instant;

    /// A log that takes nothing holds up nobody: what doesn't fit is lost.
    #[test]
    fn a_full_log_is_not_waited_for() {
        let (tx, rx) = sync_channel(2);
        for k in 0..5 {
            give(Some(&tx), Line::Once(format!("line {k}")));
        }
        drop(tx);
        let got = RefCell::new(Vec::new());
        write(&rx, |l| got.borrow_mut().push(l.to_owned()));
        let got: Vec<String> = got.into_inner();
        let lines: Vec<&String> = got.iter().filter(|l| l.starts_with("line")).collect();
        assert_eq!(lines, ["line 0", "line 1"]);
    }

    /// An error reaches the stream's health, on another thread than the one that told it.
    #[test]
    fn an_error_is_taken_in_on_another_thread() {
        ready();
        let noted: Arc<Mutex<Option<(String, std::thread::ThreadId)>>> = Arc::default();
        let n = noted.clone();
        let faults = Faults::new(
            "audio playback",
            (Some(480), 48_000),
            " (hint)".into(),
            Arc::default(),
            move |e| *n.lock_ok() = Some((e.to_string(), std::thread::current().id())),
        );
        let kind = cpal::ErrorKind::StreamInvalidated;
        let e = || cpal::Error::with_message(kind, "ran empty".to_owned());
        faults.tell(e());
        let since = Instant::now();
        while noted.lock_ok().is_none() && since.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let (words, by) = noted.lock_ok().take().expect("noted");
        assert_eq!(words, e().to_string());
        assert_ne!(by, std::thread::current().id());
        let line = faults.line(&e(), (12_300, 400));
        assert!(line.starts_with("audio playback: "), "{line}");
        assert!(
            line.ends_with(
                " [since the last: longest wait between callbacks 12.3 ms, longest callback 0.4 ms, the device buffer 10.0 ms] (hint)"
            ),
            "{line}"
        );
    }
}
