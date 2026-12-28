//! Typed failure events and the problems now (idn-node.md §N.41): what an engine, a
//! Node or the Site Manager says went wrong, three ways at once.
//!
//! - **The push channel**: each event as `{"type": "event", "event": NAME, "level",
//!   "text", "at", …fields}` ([`Events::emit`], [`Events::pushed`]).
//! - **The state**: what is wrong now, `problems: [{"problem": NAME, "level", "text",
//!   …fields}]`, kept by whoever owns the state (a problem is a condition, an event a
//!   change).
//! - **The Site Manager's log**: through the machine's IDN Node, as an alert carrying the
//!   event's name and fields (idn-site-manager.md §SM.7.1). Rate-limited and deduplicated ([`LogForward`]): the
//!   same event about the same thing (an input, a screen, a destination) goes at most once
//!   a minute, the next one saying how many were held back (`repeats`), so a source that
//!   comes and goes doesn't flood the log.
//!
//! Not MQTT.

use crate::ring::Ring;
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// An engine overloaded (frames or blocks late, pictures skipped) is no longer after this
/// long without: the same in every engine.
pub const CALM_AFTER: Duration = Duration::from_secs(10);

/// How full a recording's disk is, the same for every recorder: `error` under 1 GB free,
/// `warning` under 5 GB or a twentieth of it, `""` over 10 GB and a tenth; between those,
/// `was` (what it was last, so that it doesn't come and go at a limit).
pub fn disk_level(free: u64, total: u64, was: &'static str) -> &'static str {
    const GB: u64 = 1_000_000_000;
    if free < GB {
        "error"
    } else if free < 5 * GB || free < total / 20 {
        "warning"
    } else if free > 10 * GB && free > total / 10 {
        ""
    } else {
        was
    }
}

/// The same event about the same thing goes to the Site Manager's log at most this often.
pub const LOG_EVERY: Duration = Duration::from_secs(60);

/// Events kept for the push channels (a client's place moves past older ones).
const KEPT: usize = 500;

/// The fields that say what an event is about (the first one there is its subject): an
/// event about another of these is a different event for the log.
pub const SUBJECTS: &[&str] = &[
    "input",
    "screen",
    "destination",
    "id",
    "machine",
    "fingerprint",
    "feed",
    "output",
    "desk",
    "channel",
    "camera",
    "receiver",
    "source",
    "cmd",
];

/// For an event with none of [`SUBJECTS`]: every one of these it has, together. (Feedback
/// on two strips, or a sound card's input and output, was one event for the log; so were
/// two sites a machine was removed from.)
const SUBJECT_PARTS: &[&str] = &[
    "part",
    "strip",
    "index",
    "recording",
    "user",
    "app",
    "site",
    "slot",
];

/// A typed event: `{"type": "event", "event", "level", "text", "at", …fields}`.
/// `level`: `error`, `warning`, `info` or `ok` (a problem over).
pub fn event(name: &str, level: &str, text: &str, fields: Value) -> Value {
    let mut v = match fields {
        Value::Object(m) => Value::Object(m),
        _ => json!({}),
    };
    v["type"] = json!("event");
    v["event"] = json!(name);
    v["level"] = json!(level);
    v["text"] = json!(text);
    if v.get("at").is_none() {
        v["at"] = json!(idn_common::epoch::secs());
    }
    v
}

/// A problem for a state's `problems` list: `{"problem", "level", "text", …fields}`.
pub fn problem(name: &str, level: &str, text: &str, fields: Value) -> Value {
    let mut v = match fields {
        Value::Object(m) => Value::Object(m),
        _ => json!({}),
    };
    v["problem"] = json!(name);
    v["level"] = json!(level);
    v["text"] = json!(text);
    v
}

/// What makes two events the same one for the log: the name, its subject's value, and
/// whether it says the thing is over, by `over: true` or `now: false` (an end soon after its start is not held back with
/// the start's repeats: the log would show the outage for good).
pub fn key_of(ev: &Value) -> String {
    let name = ev["event"].as_str().unwrap_or("");
    let subject = SUBJECTS
        .iter()
        .find_map(|k| ev.get(*k).filter(|v| !v.is_null()).map(Value::to_string))
        .unwrap_or_else(|| {
            SUBJECT_PARTS
                .iter()
                .filter_map(|k| Some(format!("{k}={}", ev.get(*k).filter(|v| !v.is_null())?)))
                .collect::<Vec<_>>()
                .join("\u{1f}")
        });
    let over = if is_over(ev) { OVER } else { "" };
    format!("{name}\u{1f}{subject}{over}")
}

/// The end of the key of an event that says its thing is over.
const OVER: &str = "\u{1f}over";

/// Whether an event says that its thing is over.
fn is_over(ev: &Value) -> bool {
    ev["over"] == true || ev["now"] == false
}

/// One line for the Site Manager's log.
#[derive(Debug, Clone, PartialEq)]
pub struct LogLine {
    pub level: String,
    pub event: String,
    pub text: String,
    /// The event's fields (without `type`, `event`, `level`, `text`), and `repeats` when
    /// some were held back since the last one.
    pub detail: Value,
}

type Sink = Box<dyn Fn(&LogLine) + Send + Sync>;

/// The rate limit and deduplication in front of the Site Manager's log.
#[derive(Default)]
pub struct LogForward(Arc<Forward>);

/// What a [`LogForward`] and its waiting thread share.
#[derive(Default)]
struct Forward {
    sent: Mutex<Sent>,
    sink: Mutex<Option<Sink>>,
}

#[derive(Default)]
struct Sent {
    /// Per event key: when one last went, and how many were held back since.
    keys: HashMap<String, (Instant, u64)>,
    /// Per event and subject: what the log has it as.
    subjects: HashMap<String, Subject>,
    /// A thread waits to send what was held back.
    waiting: bool,
}

/// What the log says of a subject.
struct Subject {
    /// The last event that went said it is over.
    over: bool,
    /// The newest event held back, when it says otherwise than the log does, and when it
    /// may go.
    held: Option<(Value, Instant)>,
}

/// Subjects remembered at most.
const MOST_SUBJECTS: usize = 4096;

impl std::fmt::Debug for LogForward {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LogForward")
    }
}

/// How many lines wait for a Node at most ([`LogForward::to_node`]).
const LINES_WAITING: usize = 256;

impl LogForward {
    /// Where lines go (the machine's Node; the Site Manager's own log).
    pub fn set_sink(&self, f: impl Fn(&LogLine) + Send + Sync + 'static) {
        *self.0.sink.lock_ok() = Some(Box::new(f));
    }

    /// Lines go to the machine's Node (`Node::event`), as `app`'s: from a thread of their
    /// own (a Node slow to answer holds up no engine), at most [`LINES_WAITING`] waiting.
    /// While the Node is away they wait, the first one tried again with a growing wait;
    /// the next line that goes says how many were lost past that (`dropped`).
    pub fn to_node(&self, node: Arc<idn_open_protocol::node::Node>) {
        self.to_node_by(move |l| node.event(&l.level, &l.event, &l.text, &l.detail));
    }

    fn to_node_by(&self, send: impl Fn(&LogLine) -> std::io::Result<()> + Send + 'static) {
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        let (tx, rx) = std::sync::mpsc::sync_channel::<LogLine>(LINES_WAITING);
        // Held by the sink: once it is gone nothing is tried again.
        let dropped = Arc::new(AtomicU64::new(0));
        let counted = Arc::downgrade(&dropped);
        let spawned = std::thread::Builder::new()
            .name("idn-events-node".into())
            .spawn(move || {
                while let Ok(mut l) = rx.recv() {
                    let mut waits = idn_common::backoff::Backoff::new(
                        Duration::from_secs(1),
                        Duration::from_secs(30),
                    );
                    if let Some(n) = counted.upgrade().map(|c| c.swap(0, Relaxed))
                        && n > 0
                        && let Some(m) = l.detail.as_object_mut()
                    {
                        m.insert("dropped".into(), json!(n));
                    }
                    while let Err(e) = send(&l)
                        && node_away(&e)
                    {
                        let until = Instant::now() + waits.next();
                        while Instant::now() < until && counted.strong_count() > 0 {
                            std::thread::sleep(Duration::from_millis(100));
                        }
                        if counted.strong_count() == 0 {
                            break;
                        }
                    }
                }
            });
        if spawned.is_ok() {
            self.set_sink(move |l| {
                if tx.try_send(l.clone()).is_err() {
                    dropped.fetch_add(1, Relaxed);
                }
            });
        }
    }

    /// An event offered to the log: the line that goes now, or `None` (held back: the
    /// same one went less than [`LOG_EVERY`] ago; counted for the next). The newest one
    /// held back goes by itself when that time is over, if the log says otherwise by then:
    /// something lost, back and lost again within a minute isn't left as back.
    pub fn offer(&self, ev: &Value) -> Option<LogLine> {
        let line = self.0.offer(ev, Instant::now());
        if line.is_none() {
            self.wait_for_held();
        }
        line
    }

    /// Has a thread send what was held back once it may go, if there is any. It keeps no
    /// engine's events: once they are let go of, it ends.
    fn wait_for_held(&self) {
        {
            let mut sent = self.0.sent.lock_ok();
            if sent.waiting || sent.subjects.values().all(|s| s.held.is_none()) {
                return;
            }
            sent.waiting = true;
        }
        let me = Arc::downgrade(&self.0);
        let spawned = std::thread::Builder::new()
            .name("idn-events-held".into())
            .spawn(move || {
                while let Some(f) = me.upgrade() {
                    let Some(next) = f.send_held(Instant::now()) else {
                        return;
                    };
                    drop(f);
                    let left = next.saturating_duration_since(Instant::now());
                    std::thread::sleep(left.clamp(Duration::from_millis(10), LOG_EVERY / 12));
                }
            });
        if spawned.is_err() {
            self.0.sent.lock_ok().waiting = false;
        }
    }
}

/// Whether a Node that answers so is away for now (a line for it is kept), not refusing
/// the line.
fn node_away(e: &std::io::Error) -> bool {
    use std::io::ErrorKind as K;
    matches!(
        e.kind(),
        K::NotConnected
            | K::TimedOut
            | K::WouldBlock
            | K::BrokenPipe
            | K::ConnectionReset
            | K::ConnectionAborted
            | K::ConnectionRefused
            | K::UnexpectedEof
    )
}

impl Forward {
    /// Sends what was held back and may go at `now`; when the next may, or `None` with
    /// none left (the waiting is over).
    fn send_held(&self, now: Instant) -> Option<Instant> {
        loop {
            let ev = {
                let mut sent = self.sent.lock_ok();
                let first = sent
                    .subjects
                    .values_mut()
                    .filter(|s| s.held.is_some())
                    .min_by_key(|s| s.held.as_ref().map(|(_, due)| *due));
                let Some(first) = first else {
                    sent.waiting = false;
                    return None;
                };
                match first.held.take() {
                    Some((ev, due)) if due <= now => {
                        // (It goes itself: not one of those held back.)
                        if let Some((_, held)) = sent.keys.get_mut(&key_of(&ev)) {
                            *held = held.saturating_sub(1);
                        }
                        ev
                    }
                    later => {
                        let due = later.as_ref().map(|(_, due)| *due);
                        first.held = later;
                        return due;
                    }
                }
            };
            self.offer(&ev, now);
        }
    }

    fn offer(&self, ev: &Value, now: Instant) -> Option<LogLine> {
        let key = key_of(ev);
        let over = is_over(ev);
        let subject = key.strip_suffix(OVER).unwrap_or(&key).to_owned();
        let repeats = {
            let mut sent = self.sent.lock_ok();
            let sent = &mut *sent;
            let repeats = match sent.keys.get_mut(&key) {
                Some((at, held)) if now.duration_since(*at) < LOG_EVERY => {
                    *held += 1;
                    if let Some(s) = sent.subjects.get_mut(&subject) {
                        s.held = (s.over != over).then(|| (ev.clone(), *at + LOG_EVERY));
                    }
                    return None;
                }
                Some((at, held)) => {
                    let r = *held;
                    *at = now;
                    *held = 0;
                    r
                }
                None => {
                    // Bounded: the oldest let go past this many subjects.
                    if sent.keys.len() >= MOST_SUBJECTS
                        && let Some(old) = sent
                            .keys
                            .iter()
                            .min_by_key(|(_, (at, _))| *at)
                            .map(|(k, _)| k.clone())
                    {
                        sent.keys.remove(&old);
                    }
                    sent.keys.insert(key, (now, 0));
                    0
                }
            };
            if sent.subjects.len() >= MOST_SUBJECTS && !sent.subjects.contains_key(&subject) {
                let keys = &sent.keys;
                sent.subjects.retain(|k, s| {
                    s.held.is_some()
                        || keys.contains_key(k)
                        || keys.contains_key(&(k.clone() + OVER))
                });
            }
            sent.subjects.insert(subject, Subject { over, held: None });
            repeats
        };
        let mut detail = ev.clone();
        if let Some(m) = detail.as_object_mut() {
            for k in ["type", "event", "level", "text"] {
                m.remove(k);
            }
            if repeats > 0 {
                m.insert("repeats".into(), json!(repeats));
            }
        }
        let line = LogLine {
            level: ev["level"].as_str().unwrap_or("warning").to_owned(),
            event: ev["event"].as_str().unwrap_or("").to_owned(),
            text: ev["text"].as_str().unwrap_or("").to_owned(),
            detail,
        };
        if let Some(s) = self.sink.lock_ok().as_ref() {
            s(&line);
        }
        Some(line)
    }
}

/// An engine's (a Node's, the Site Manager's) typed events: kept for its push channels,
/// and offered to the Site Manager's log.
#[derive(Default)]
pub struct Events {
    inner: Mutex<Ring<Value, KEPT>>,
    /// Told when an event is put (for [`Events::wait`]).
    put_cv: std::sync::Condvar,
    /// The log's rate limit, and where its lines go.
    pub log: LogForward,
}

impl std::fmt::Debug for Events {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Events({})", self.seq())
    }
}

impl Events {
    pub fn new() -> Arc<Events> {
        Arc::new(Events::default())
    }

    /// An event ([`event`]): to the push channels, and to the log (rate-limited). The
    /// event as sent.
    pub fn emit(&self, name: &str, level: &str, text: &str, fields: Value) -> Value {
        let ev = event(name, level, text, fields);
        self.put(ev.clone());
        self.log.offer(&ev);
        ev
    }

    /// An event to the push channels only (one the log has already, e.g. another
    /// program's passed on by the Node).
    pub fn put(&self, ev: Value) {
        self.inner.lock_ok().put(ev);
        self.put_cv.notify_all();
    }

    /// The events after place `seq`, oldest first, each with its place; the place now;
    /// and whether some after `seq` are no longer kept (only the newest 500 are: the
    /// caller then reads the whole state again).
    ///
    /// A place past the newest (from before this program restarted, its count from 0
    /// again): all the events kept, and lost (missed silently otherwise).
    pub fn since_numbered(&self, seq: u64) -> (Vec<(u64, Value)>, u64, bool) {
        let g = self.inner.lock_ok();
        if seq > g.seq() {
            return (g.since(0).cloned().collect(), g.seq(), true);
        }
        (g.since(seq).cloned().collect(), g.seq(), g.lost(seq))
    }

    /// [`since_numbered`](Self::since_numbered), waiting up to `timeout` for one when
    /// there is none after `seq` yet.
    pub fn wait(&self, seq: u64, timeout: Duration) -> (Vec<(u64, Value)>, u64, bool) {
        let end = Instant::now() + timeout;
        let mut g = self.inner.lock_ok();
        // (A place past the newest: answered at once, as lost.)
        while g.seq() == seq {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            g = self
                .put_cv
                .wait_timeout(g, left)
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        drop(g);
        self.since_numbered(seq)
    }

    /// The place of the newest event.
    pub fn seq(&self) -> u64 {
        self.inner.lock_ok().seq()
    }

    /// The events after place `seq`, oldest first, and the place now.
    pub fn since(&self, seq: u64) -> (Vec<Value>, u64) {
        let g = self.inner.lock_ok();
        (g.since(seq).map(|(_, v)| v.clone()).collect(), g.seq())
    }

    /// The newest `n` events, newest first (`GET …/events/recent`).
    pub fn newest(&self, n: usize) -> Vec<Value> {
        self.inner.lock_ok().newest().take(n).cloned().collect()
    }

    /// A push channel's new events since `seen` (each a message), `seen` moved on.
    pub fn pushed(&self, seen: &mut u64) -> Vec<String> {
        let (evs, now) = self.since(*seen);
        *seen = now;
        evs.into_iter().map(|e| e.to_string()).collect()
    }
}

/// The `denied` event for a push channel whose command was refused (403: a read-only
/// token, a scope that doesn't cover it): sent to that caller's channel only, beside the
/// reply. The audit has the refusal already.
pub fn denied(cmd: &str, no: &super::Refusal) -> String {
    event(
        "denied",
        "warning",
        &format!("{cmd}: {no}"),
        json!({"cmd": cmd, "error": no.text, "code": no.code}),
    )
    .to_string()
}

/// What a lost source's reason says, for a typed event's `cause`: `other_site` (the source
/// is enrolled with another site), `refused` (its certificate or this one's was refused:
/// revoked, or not a member), `not_found` (not on the network), `unreachable` (found, no
/// answer), `ended` (it stopped), else `other`.
pub fn loss_cause(reason: &str) -> &'static str {
    let r = reason.to_ascii_lowercase();
    if r.contains("another site") {
        "other_site"
    } else if r.contains("refused") && (r.contains("certificate") || r.contains("revoked")) {
        "refused"
    } else if r.contains("not found") || r.contains("no source") || r.contains("isn't on") {
        "not_found"
    } else if r.contains("timed out")
        || r.contains("unreachable")
        || r.contains("no answer")
        || r.contains("connection refused")
    {
        "unreachable"
    } else if r.contains("ended") || r.contains("closed") || r.contains("gone") {
        "ended"
    } else {
        "other"
    }
}

#[cfg(test)]
mod tests {
    /// A client's place from before a restart (past the newest now): every event kept,
    /// and told lost, at once.
    #[test]
    fn a_place_from_before_a_restart_is_lost_not_silent() {
        let p = super::Events::new();
        for n in 0..3 {
            p.put(serde_json::json!({ "event": "e", "n": n }));
        }
        let (l, now, lost) = p.since_numbered(900);
        assert_eq!((l.len(), now, lost), (3, 3, true));
        let t0 = std::time::Instant::now();
        let (l, _, lost) = p.wait(900, std::time::Duration::from_secs(5));
        assert!(t0.elapsed() < std::time::Duration::from_secs(1));
        assert_eq!((l.len(), lost), (3, true));
        // From a place it knows: as before.
        let (l, now, lost) = p.since_numbered(1);
        assert_eq!((l.len(), now, lost), (2, 3, false));
    }

    use super::*;

    /// A disk's level changes at its limits, and between them stays what it was.
    #[test]
    fn a_disks_level_does_not_come_and_go() {
        const GB: u64 = 1_000_000_000;
        let small = 50 * GB;
        for (free, was, now) in [
            (20 * GB, "", ""),
            (9 * GB, "", ""),
            (4 * GB, "", "warning"),
            (9 * GB, "warning", "warning"),
            (GB - 1, "warning", "error"),
            (6 * GB, "error", "error"),
            (11 * GB, "error", ""),
        ] {
            assert_eq!(disk_level(free, small, was), now, "{free} {was:?}");
        }
        // A share of a large disk.
        assert_eq!(disk_level(90 * GB, 2000 * GB, ""), "warning");
        assert_eq!(disk_level(150 * GB, 2000 * GB, "warning"), "warning");
    }

    /// Something lost, back and lost again within a minute ends as lost in the log: the
    /// newest event held back goes once its minute is over, unless the log says the same.
    #[test]
    fn the_log_ends_on_how_things_are() {
        let f = Forward::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let ev = |over: bool| {
            event(
                "lost",
                "warning",
                "Cam 1",
                json!({"input": 1, "over": over}),
            )
        };
        assert!(f.offer(&ev(false), at(0)).is_some());
        assert!(f.offer(&ev(true), at(5)).is_some());
        assert!(f.offer(&ev(false), at(10)).is_none());
        let lines = Arc::new(Mutex::new(Vec::<LogLine>::new()));
        let l = lines.clone();
        *f.sink.lock_ok() = Some(Box::new(move |x| l.lock_ok().push(x.clone())));
        assert_eq!(f.send_held(at(20)), Some(at(60)));
        assert!(lines.lock_ok().is_empty());
        assert_eq!(f.send_held(at(61)), None);
        {
            let l = lines.lock_ok();
            assert_eq!(l.len(), 1);
            assert_eq!(l[0].detail["over"], false);
            assert!(l[0].detail.get("repeats").is_none());
        }
        // Held back, and then as the log has it: nothing goes.
        assert!(f.offer(&ev(true), at(66)).is_some());
        assert!(f.offer(&ev(false), at(70)).is_none());
        assert!(f.offer(&ev(true), at(75)).is_none());
        assert_eq!(f.send_held(at(200)), None);
        assert_eq!(lines.lock_ok().len(), 2);
    }

    /// Lines for a Node that is away wait for it; one it refuses holds up none after it.
    #[test]
    fn lines_wait_for_a_node_that_is_away() {
        let f = LogForward::default();
        let got = Arc::new(Mutex::new(Vec::<String>::new()));
        let tries = std::sync::atomic::AtomicUsize::new(0);
        let g = got.clone();
        f.to_node_by(move |l| {
            if tries.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                return Err(std::io::ErrorKind::NotConnected.into());
            }
            if l.event == "refused" {
                return Err(std::io::Error::other("too long"));
            }
            g.lock_ok().push(l.event.clone());
            Ok(())
        });
        for name in ["one", "refused", "two"] {
            f.offer(&event(name, "warning", "x", json!({"input": 1})));
        }
        idn_common::testing::wait_for("both lines", Duration::from_secs(10), || {
            *got.lock_ok() == ["one", "two"]
        });
    }

    /// The same event about the same thing reaches the log once a minute, the next one
    /// with how many were held back; another subject or another event goes at once; the
    /// push channel gets every one.
    #[test]
    fn the_log_gets_an_event_once_and_the_channel_every_time() {
        let e = Events::new();
        let lines = Arc::new(Mutex::new(Vec::<LogLine>::new()));
        {
            let l = lines.clone();
            e.log.set_sink(move |x| l.lock_ok().push(x.clone()));
        }
        for _ in 0..5 {
            e.emit(
                "lost",
                "warning",
                "Cam 1 lost",
                json!({"input": 1, "reason": "x"}),
            );
        }
        e.emit("lost", "warning", "Cam 2 lost", json!({"input": 2}));
        e.emit("recovered", "ok", "Cam 1 back", json!({"input": 1}));
        let l = lines.lock_ok().clone();
        assert_eq!(l.len(), 3, "{l:?}");
        assert_eq!(l[0].event, "lost");
        assert_eq!(l[0].detail["input"], 1);
        assert!(l[0].detail.get("type").is_none());
        let (all, seq) = e.since(0);
        assert_eq!((all.len(), seq), (7, 7));
        assert_eq!(all[0]["type"], "event");
        assert_eq!(all[0]["event"], "lost");
        let mut seen = 6;
        assert_eq!(e.pushed(&mut seen).len(), 1);
        assert_eq!(seen, 7);
        // The end of an outage goes at once, however soon after its start.
        let f = LogForward::default();
        let ev = |over: bool| {
            let fields = if over {
                json!({"id": "a", "over": true})
            } else {
                json!({"id": "a"})
            };
            event("failed", "warning", "t", fields)
        };
        assert!(f.offer(&ev(false)).is_some());
        assert!(f.offer(&ev(true)).is_some());
        assert!(f.offer(&ev(false)).is_none() && f.offer(&ev(true)).is_none());
        // Held back ones are counted on the next that goes.
        let f = LogForward::default();
        let ev = event("lost", "warning", "t", json!({"screen": "HDMI-1"}));
        assert!(f.offer(&ev).is_some());
        assert!(f.offer(&ev).is_none());
        assert!(f.offer(&ev).is_none());
        f.0.sent
            .lock_ok()
            .keys
            .values_mut()
            .for_each(|(at, _)| *at = Instant::now() - LOG_EVERY - Duration::from_secs(1));
        assert_eq!(f.offer(&ev).unwrap().detail["repeats"], 2);
    }

    /// An event without a subject field is told apart by the parts it is about.
    #[test]
    fn events_about_different_parts_each_reach_the_log() {
        let f = LogForward::default();
        let goes =
            |name: &str, fields: Value| f.offer(&event(name, "warning", "t", fields)).is_some();
        for over in [false, true] {
            for strip in [3, 9] {
                let fields = json!({"bus": "main", "strip": strip, "over": over});
                assert!(goes("feedback", fields), "strip {strip}, over {over}");
            }
        }
        assert!(goes("card_lost", json!({"part": "input", "device": "USB"})));
        assert!(goes(
            "card_lost",
            json!({"part": "output", "device": "USB"})
        ));
        assert!(!goes(
            "card_lost",
            json!({"part": "output", "device": "USB"})
        ));
        assert!(goes("plugin_failed", json!({"strip": "1", "index": 0})));
        assert!(goes("plugin_failed", json!({"strip": "1", "index": 1})));
        assert!(goes("moves_failed", json!({"recording": "a"})));
        assert!(goes("moves_failed", json!({"recording": "b"})));
        // A phone that comes and goes is one phone, whatever session it is on.
        let phone = |client: &str, user: &str| json!({"client": client, "user": user});
        assert!(goes("iem_phone_dropped", phone("01", "ann")));
        assert!(!goes("iem_phone_dropped", phone("02", "ann")));
        assert!(goes("iem_phone_dropped", phone("03", "ben")));
        // Two sites, and two places kept for sites not known by their id.
        for site in ["s1", "s2"] {
            let fields = json!({"site": site, "server": "sm"});
            assert!(goes("site_revoked", fields.clone()), "{site}");
            assert!(!goes("site_revoked", fields), "{site}");
        }
        for slot in ["a", "b"] {
            let fields = json!({"site": "", "slot": slot});
            assert!(goes("site_record_damaged", fields.clone()), "{slot}");
            assert!(!goes("site_record_damaged", fields), "{slot}");
        }
        // An end said by `now: false` is a line of its own, soon after its start.
        for now in [true, false] {
            assert!(goes("behind", json!({"now": now})), "now {now}");
            assert!(!goes("behind", json!({"now": now})), "now {now}");
        }
        // With a subject field, that alone says it.
        assert!(goes("lost", json!({"input": 1, "part": "a"})));
        assert!(!goes("lost", json!({"input": 1, "part": "b"})));
    }

    /// Every event has a subject for the log, or is on a list of those without one. The
    /// event names are the table's in docs/MEDIA-API.md, so a new one there has to be
    /// put in here, with the fields its sender gives it that say what it is about.
    #[test]
    fn every_event_has_a_subject() {
        use std::collections::BTreeSet;
        let docs = include_str!("../../../docs/MEDIA-API.md");
        let documented: BTreeSet<(&str, &str)> = docs
            .lines()
            .skip_while(|l| *l != "| Engine | Event | Fields |")
            .skip(2)
            .take_while(|l| l.starts_with('|'))
            .flat_map(|row| {
                let mut cells = row.split('|').skip(1).map(str::trim);
                let engine = cells.next().unwrap_or("");
                let names = cells.next().unwrap_or("");
                // (What stands between backticks.)
                names
                    .split('`')
                    .skip(1)
                    .step_by(2)
                    .map(move |n| (engine, n))
            })
            .collect();
        assert!(documented.len() > 60, "the table was read: {documented:?}");
        let stream = json!({"destination": 2, "name": "Web"});
        let screen = json!({"screen": "HDMI-1", "feed": "Cam"});
        let input = json!({"input": 1, "label": "Cam"});
        let source = json!({"source": "BOOTH (Cam)", "label": "Cam", "inputs": [1]});
        let machine = json!({"fingerprint": "ab", "name": "Booth", "machine": "booth"});
        let request = json!({"id": 7});
        let location = json!({"id": "nas", "name": "NAS"});
        let by_engine = |engine: &'static str, names: &[&'static str], fields: &Value| {
            names
                .iter()
                .map(|n| (engine, *n, fields.clone()))
                .collect::<Vec<_>>()
        };
        let with_subject = [
            by_engine("all", &["denied"], &json!({"cmd": "cut"})),
            by_engine(
                "switcher",
                &[
                    "lost",
                    "other_site",
                    "reconnecting",
                    "recovered",
                    "gone",
                    "renamed",
                    "format_mismatch",
                    "camera_unreachable",
                    "delay_short",
                    "stream_input_lost",
                ],
                &input,
            ),
            by_engine(
                "switcher",
                &["desk_link_lost", "desk_link"],
                &json!({"output": "PGM", "desk": "FOH"}),
            ),
            by_engine(
                "switcher",
                &["overloaded", "thread_failed"],
                &json!({"part": "encoder"}),
            ),
            by_engine(
                "switcher",
                &["stream_auth_expired", "stream_failed", "dropped_frames"],
                &stream,
            ),
            by_engine(
                "display",
                &[
                    "lost",
                    "other_site",
                    "reconnecting",
                    "fallback",
                    "recovered",
                    "decoder_trouble",
                    "playing",
                    "hidden",
                    "shown",
                    "format",
                    "routed",
                    "stopped",
                    "restarted",
                    "tv",
                    "tv_asked",
                ],
                &screen,
            ),
            by_engine("desk", &["lost", "recovered"], &source),
            by_engine("desk", &["failover"], &json!({"channel": 3})),
            by_engine(
                "desk",
                &["plugin_failed"],
                &json!({"strip": "1", "index": 0}),
            ),
            by_engine("desk", &["card_lost"], &json!({"part": "input"})),
            by_engine("desk", &["overloaded"], &json!({"part": "dsp"})),
            by_engine(
                "desk",
                &["iem_phone_dropped"],
                &json!({"mix": "1", "client": "01", "user": "ann"}),
            ),
            by_engine("desk", &["feedback"], &json!({"bus": "main", "strip": 3})),
            by_engine("desk", &["render_done", "render_failed"], &request),
            by_engine(
                "desk",
                &[
                    "recording_finished",
                    "record_finished",
                    "recording_desk_unread",
                    "soundcheck_late",
                    "edit_stored",
                    "mix_stored",
                    "moves_failed",
                ],
                &json!({"recording": "a"}),
            ),
            by_engine("listening", &["listener_dropped"], &json!({"channel": "a"})),
            by_engine(
                "Node",
                &[
                    "offline_desk_unsent",
                    "offline_desk_discarded",
                    "offline_desk_beside_live",
                ],
                &json!({"recording": "a"}),
            ),
            by_engine("Node", &["storage_location_failed"], &location),
            by_engine(
                "Site Manager",
                &[
                    "online",
                    "offline",
                    "joined",
                    "left",
                    "revoked",
                    "compat_changed",
                    "service_failed",
                    "update_failed",
                    "update_rolled_back",
                    "clock_unlocked",
                    "clock_offset",
                    "link_down",
                    "link_slow",
                    "stream_loss",
                    "join_denied",
                    "join_refused",
                    "join_code_wrong",
                    "join_passphrase_wrong",
                    "passphrase_join_off",
                    "join_withdrawn",
                    "join_waiting",
                    "join_waiting_ended",
                    "site_link_slow",
                    "site_link_tested",
                    "cloud_backup_failed",
                    "cloud_backup_overdue",
                    "cloud_backup_restored",
                    "cloud_backup_restore_failed",
                    "requests_limit",
                    "audit_limit",
                    "values_limit",
                    "files_limit",
                    "name_taken",
                    "note",
                ],
                &machine,
            ),
            by_engine(
                "Site Manager",
                &[
                    "join_code_burned",
                    "join_code_expired",
                    "join_code_used",
                    "join_requested",
                    "join_cancelled",
                    "join_failed",
                    "key_requested",
                    "key_request_cancelled",
                ],
                &request,
            ),
            by_engine("Site Manager", &["storage_location_failed"], &location),
            by_engine("Site Manager", &["voice_failed"], &json!({"part": "https"})),
        ]
        .concat();
        // One of a kind in its program: there is no other thing it could be about.
        let without = [
            by_engine(
                "desk",
                &["recorder_failed", "disk_low"],
                &json!({"folder": "a", "path": "/a"}),
            ),
            by_engine("desk", &["x32_unreachable"], &json!({"address": "x"})),
            by_engine("desk", &["clock_device_missing"], &json!({"device": "x"})),
            by_engine("desk", &["behind"], &json!({"now": true, "count": 1})),
            by_engine("desk", &["clock_held"], &json!({"times": 4, "last_cpu": 3})),
            by_engine("desk", &["plugins_missing"], &json!({"plugins": []})),
            by_engine("desk", &["state_unread"], &json!({"files": ["desk.json"]})),
            by_engine(
                "switcher",
                &["state_unread"],
                &json!({"files": ["scenes.json"]}),
            ),
            by_engine(
                "switcher",
                &["iso_reduced", "iso_restored"],
                &json!({"level": "half", "why": "late", "ids": [1]}),
            ),
            by_engine(
                "Node",
                &["join_denied", "join_code_expired", "join_code_burned"],
                &json!({}),
            ),
            by_engine(
                "Node",
                &[
                    "site_error",
                    "settings_unread",
                    "settings_lost",
                    "link_not_started",
                    "mqtt_not_started",
                ],
                &json!({"error": "x"}),
            ),
            by_engine(
                "Node",
                &["outbox_damaged"],
                &json!({"file": "/s/a", "error": "x"}),
            ),
            by_engine("Node", &["join_code_wrong"], &json!({"tries_left": 2})),
            by_engine("Node", &["already_in_site"], &json!({"server": "x"})),
            by_engine("Node", &["site_switched"], &json!({"from": "a", "to": "b"})),
            by_engine("Node", &["too_many_sites"], &json!({"max": 8})),
            by_engine("Node", &["site_manager_unreachable"], &json!({"for_s": 60})),
            by_engine("Node", &["two_sites"], &json!({"sites": []})),
            by_engine("Node", &["clock_unlocked"], &json!({"state": "free"})),
            by_engine(
                "Node",
                &["settings_not_taken"],
                &json!({"settings": ["clock.leader"], "error": "x"}),
            ),
            by_engine(
                "Node",
                &["clock_leader_changed"],
                &json!({"from": "a", "to": "b", "leads": false}),
            ),
            by_engine(
                "Site Manager",
                &["site_backup_failed"],
                &json!({"error": "x"}),
            ),
            by_engine(
                "Site Manager",
                &["store_files_behind"],
                &json!({"files": 1, "since": 1}),
            ),
            by_engine(
                "Site Manager",
                &["cloud_backup_verify_failed", "cloud_backup_verified"],
                &json!({"copies": 1, "folders": []}),
            ),
            by_engine(
                "Site Manager",
                &["revocations_applied"],
                &json!({"added": 1, "already": 0}),
            ),
        ]
        .concat();
        // Told apart by the site, or by the slot.
        let by_site = [
            by_engine(
                "Node",
                &["site_revoked"],
                &json!({"site": "a", "server": "x"}),
            ),
            by_engine(
                "Node",
                &["site_record_damaged"],
                &json!({"site": "a", "slot": "1"}),
            ),
        ]
        .concat();
        // For the push channels alone: never offered to the log.
        let push_only = [
            by_engine(
                "display",
                &["screens"],
                &json!({"added": [], "removed": []}),
            ),
            by_engine("desk", &["osc_client"], &json!({"what": "joined"})),
        ]
        .concat();
        let listed: Vec<(&str, &str)> = [&with_subject, &without, &by_site, &push_only]
            .into_iter()
            .flatten()
            .map(|(engine, name, _)| (*engine, *name))
            .collect();
        let once: BTreeSet<(&str, &str)> = listed.iter().copied().collect();
        assert_eq!(once.len(), listed.len(), "an event is listed twice");
        assert_eq!(once, documented);
        let subject = |name: &str, fields: &Value| {
            let key = key_of(&event(name, "warning", "t", fields.clone()));
            key.split('\u{1f}').nth(1).unwrap_or("").to_owned()
        };
        for (engine, name, fields) in with_subject.iter().chain(&by_site) {
            assert!(!subject(name, fields).is_empty(), "{engine} {name}");
        }
        for (engine, name, fields) in &without {
            assert_eq!(subject(name, fields), "", "{engine} {name}");
        }
    }

    #[test]
    fn a_losss_reason_has_a_cause() {
        assert_eq!(
            loss_cause("BOOTH (Cam) is enrolled with another site authority"),
            "other_site"
        );
        assert_eq!(loss_cause("source not found"), "not_found");
        assert_eq!(loss_cause("connect: timed out"), "unreachable");
        assert_eq!(loss_cause("something odd"), "other");
        let no = crate::Code::NotAllowed.why("read-only");
        let d: Value = serde_json::from_str(&denied("cut", &no)).unwrap();
        assert_eq!(
            (d["event"].as_str(), d["cmd"].as_str()),
            (Some("denied"), Some("cut"))
        );
        assert_eq!(
            (&d["error"], &d["code"]),
            (&json!("read-only"), &json!("not_allowed"))
        );
    }
}
