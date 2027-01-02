//! Typed failure events and the problems now (idn-node.md §N.41): what an engine, a
//! Node or the Site Manager says went wrong, four ways at once.
//!
//! - **The push channel**: each event as `{"type": "event", "event": NAME, "level",
//!   "text", "at", …fields}` ([`Events::emit`], [`Events::pushed`]).
//! - **The state**: what is wrong now, `problems: [{"problem": NAME, "level", "text",
//!   …fields}]`, kept by whoever owns the state (a problem is a condition, an event a
//!   change).
//! - **The Node's one list** ([`LogForward::problems_now`]): the problems themselves, each
//!   program's whole list whenever it changes and every [`FAULTS_AGAIN`] besides, for the
//!   machine's `faults`. (Not made from the events: those are held back, and some problems
//!   have none.)
//! - **The Site Manager's log**: through the machine's IDN Node, as an alert carrying the
//!   event's name and fields (idn-site-manager.md §SM.7.1). Rate-limited and deduplicated ([`LogForward`]): the
//!   same event about the same thing (an input, a screen, a destination) goes at most once
//!   a minute, so a source that comes and goes doesn't flood the log. What is held back is
//!   counted in the next line's `repeats`; when no more come, the newest one held back goes
//!   as a line by itself once the minute is over.
//!
//! **`repeats`**, a whole number, there only when above 0: how many more events a line stands
//! for than the one it shows, all of the same event, thing and state (wrong, or over). They
//! are those held back since the last such line. On the line of an event that comes after the
//! minute: all of them. On a line written by itself: all but the newest, which is the one it
//! shows. So for each event, thing and state, the lines and their `repeats` added up are the
//! events there were. (What is held back when the program ends is not told.)
//!
//! What was held back about a thing goes before a later line about it, of whatever event
//! (`lost` before `recovered`) or state, whether its own minute is over or not: after it, the
//! log would end on how the thing no longer is.
//!
//! Not MQTT.

use crate::ring::Ring;
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Condvar, Mutex};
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
    "service",
    "site",
    "slot",
    "file",
    "waiting",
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
    let subject = subject_of(ev);
    let over = if is_over(ev) { OVER } else { "" };
    format!("{name}\u{1f}{subject}{over}")
}

/// What an event or a problem is about ([`SUBJECTS`], else all its [`SUBJECT_PARTS`]).
fn subject_of(v: &Value) -> String {
    SUBJECTS
        .iter()
        .find_map(|k| v.get(*k).filter(|v| !v.is_null()).map(Value::to_string))
        .unwrap_or_else(|| {
            SUBJECT_PARTS
                .iter()
                .filter_map(|k| Some(format!("{k}={}", v.get(*k).filter(|v| !v.is_null())?)))
                .collect::<Vec<_>>()
                .join("\u{1f}")
        })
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
    /// the line stands for more events than this one (see the module).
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
    /// The problems now, on their way to the Node.
    faults: Arc<Faults>,
}

impl Drop for Forward {
    /// The thread that tells the Node the problems ends.
    fn drop(&mut self) {
        self.faults.now.lock_ok().serving += 1;
        self.faults.changed.notify_all();
    }
}

/// A program's problems go to the Node at least this often, changed or not: a Node that
/// started again has them within it.
pub const FAULTS_AGAIN: Duration = Duration::from_secs(10);

/// After a list the Node didn't take, the next try.
const FAULTS_RETRY: Duration = Duration::from_secs(2);

/// The problems of one program told at most, and the characters of a text.
pub const FAULTS_MOST: usize = 64;
/// The characters of a fault's text at most.
pub const FAULT_TEXT_MOST: usize = 1000;

/// The problems of this process's programs, for the Node ([`LogForward::problems_now`]).
#[derive(Default)]
struct Faults {
    now: Mutex<FaultsNow>,
    changed: Condvar,
}

#[derive(Default)]
struct FaultsNow {
    /// By program: what the Node is told, and since when each problem is one, by its name
    /// and what it is about.
    programs: BTreeMap<String, (Vec<Value>, BTreeMap<String, u64>)>,
    /// Moves with every change.
    turn: u64,
    /// The thread that tells the Node (its number; another one, or none, once it moves).
    serving: u64,
}

impl FaultsNow {
    /// `problems` are what is wrong in `program` at `now` (Unix seconds); whether that is
    /// news for the Node. A problem whose text changed is the same one, since the same time.
    fn tell(&mut self, program: &str, problems: &[Value], now: u64) -> bool {
        let before = self.programs.get(program);
        let mut since = BTreeMap::new();
        let mut list = Vec::with_capacity(problems.len().min(FAULTS_MOST));
        for p in problems.iter().take(FAULTS_MOST) {
            let name = p["problem"].as_str().unwrap_or("");
            let key = format!("{name}\u{1f}{}", subject_of(p));
            let from = before.and_then(|b| b.1.get(&key)).copied().unwrap_or(now);
            since.insert(key, from);
            let text = p["text"].as_str().unwrap_or("");
            let text: String = text.chars().take(FAULT_TEXT_MOST).collect();
            list.push(json!({"problem": name, "level": p["level"], "text": text, "since": from}));
        }
        if before.is_some_and(|b| b.0 == list) {
            return false;
        }
        self.programs.insert(program.to_owned(), (list, since));
        self.turn += 1;
        true
    }
}

impl Faults {
    /// Gives each program's list to `send` when one changed, and every `again` besides,
    /// until another thread serves. One the Node can't be given now is tried again after
    /// `retry`.
    fn serve(
        &self,
        me: u64,
        (again, retry): (Duration, Duration),
        send: impl Fn(&str, &[Value]) -> std::io::Result<()>,
    ) {
        let mut told = 0;
        let mut wait = Duration::ZERO;
        loop {
            let lists: Vec<(String, Vec<Value>)> = {
                let now = self.now.lock_ok();
                let (now, _) = self
                    .changed
                    .wait_timeout_while(now, wait, |n| n.serving == me && n.turn == told)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if now.serving != me {
                    return;
                }
                told = now.turn;
                let lists = now.programs.iter();
                lists.map(|(p, (l, _))| (p.clone(), l.clone())).collect()
            };
            // (Each program's, whatever became of the one before. One refused, by a Node
            // that knows no such list, waits as one told does.)
            let away = lists
                .iter()
                .filter(|(p, l)| send(p, l).is_err_and(|e| node_away(&e)))
                .count();
            wait = if away > 0 { retry } else { again };
        }
    }
}

#[derive(Default)]
struct Sent {
    /// By event key ([`key_of`]).
    keys: HashMap<String, Last>,
    /// Events held back so far: their order.
    order: u64,
    /// A thread waits to send what was held back.
    waiting: bool,
}

/// What the log has of an event key.
struct Last {
    /// When a line of it last went.
    at: Instant,
    /// What was held back since.
    held: Option<Held>,
}

/// Events of one key held back.
struct Held {
    /// How many.
    count: u64,
    /// The newest, and its place among all those held back.
    newest: Value,
    order: u64,
}

/// Event keys remembered at most.
const MOST_SUBJECTS: usize = 4096;

/// How many events `ev` stands for: itself, and its `repeats` when it is another program's
/// line passed on by the Node, which limits them again.
fn weight(ev: &Value) -> u64 {
    ev["repeats"].as_u64().unwrap_or(0).saturating_add(1)
}

/// The thing an event key ([`key_of`]) is about: the same for each of its events and states.
fn thing_of(key: &str) -> &str {
    let key = key.strip_suffix(OVER).unwrap_or(key);
    key.split_once('\u{1f}').map_or("", |(_, thing)| thing)
}

/// The log's line of `ev`, which stands for `count` events.
fn line_of(ev: &Value, count: u64) -> LogLine {
    let mut detail = ev.clone();
    if let Some(m) = detail.as_object_mut() {
        for k in ["type", "event", "level", "text", "repeats"] {
            m.remove(k);
        }
        if count > 1 {
            m.insert("repeats".into(), json!(count - 1));
        }
    }
    LogLine {
        level: ev["level"].as_str().unwrap_or("warning").to_owned(),
        event: ev["event"].as_str().unwrap_or("").to_owned(),
        text: ev["text"].as_str().unwrap_or("").to_owned(),
        detail,
    }
}

impl Sent {
    /// Puts into `lines` what was held back about `thing`, each event's newest up to the place
    /// `upto`, in their order.
    fn tell_held(&mut self, thing: &str, upto: u64, now: Instant, lines: &mut Vec<LogLine>) {
        let mut keys: Vec<(u64, String)> = self
            .keys
            .iter()
            .filter_map(|(k, l)| Some((l.held.as_ref()?.order, k)))
            .filter(|(order, k)| *order <= upto && thing_of(k) == thing)
            .map(|(order, k)| (order, k.clone()))
            .collect();
        keys.sort_unstable();
        for (_, k) in keys {
            if let Some(last) = self.keys.get_mut(&k)
                && let Some(held) = last.held.take()
            {
                last.at = now;
                lines.push(line_of(&held.newest, held.count));
            }
        }
    }
}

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
        let n = node.clone();
        self.faults_by((FAULTS_AGAIN, FAULTS_RETRY), move |program, list| {
            n.faults(program, list)
        });
        self.to_node_by(move |l| node.event(&l.level, &l.event, &l.text, &l.detail));
    }

    /// What is wrong now in `program` (`desk`, `switcher`): its whole list of problems
    /// ([`problem`]), given each time it is looked at. Once there is a Node
    /// ([`to_node`](Self::to_node)) it has them, from a thread of their own, and gives the
    /// machine's in one list (its status's `faults`).
    pub fn problems_now(&self, program: &str, problems: &[Value]) {
        let faults = &self.0.faults;
        let news = faults
            .now
            .lock_ok()
            .tell(program, problems, idn_common::epoch::secs());
        if news {
            faults.changed.notify_all();
        }
    }

    /// Has a thread give the problems to `send` (`every`: [`Faults::serve`]'s times), the
    /// one before it ending.
    fn faults_by(
        &self,
        every: (Duration, Duration),
        send: impl Fn(&str, &[Value]) -> std::io::Result<()> + Send + 'static,
    ) {
        let faults = self.0.faults.clone();
        let me = {
            let mut now = faults.now.lock_ok();
            now.serving += 1;
            now.serving
        };
        self.0.faults.changed.notify_all();
        let started = std::thread::Builder::new()
            .name("idn-faults-node".into())
            .spawn(move || faults.serve(me, every, send));
        if let Err(e) = started {
            idn_common::log::log_or_stderr(&format!("problems aren't told to the Node: {e}"));
        }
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
    /// held back goes by itself when that time is over and none came since: something lost,
    /// back and lost again within a minute isn't left as back, and no count is lost.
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
            if sent.waiting || sent.keys.values().all(|l| l.held.is_none()) {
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
            let mut lines = Vec::new();
            {
                let mut sent = self.sent.lock_ok();
                let first = sent
                    .keys
                    .iter()
                    .filter_map(|(k, l)| Some((l.at, l.held.as_ref()?.order, k)))
                    .min()
                    .map(|(at, order, k)| (at + LOG_EVERY, order, k.clone()));
                let Some((due, order, key)) = first else {
                    sent.waiting = false;
                    return None;
                };
                if due > now {
                    return Some(due);
                }
                sent.tell_held(thing_of(&key), order, now, &mut lines);
            }
            self.send(&lines);
        }
    }

    fn offer(&self, ev: &Value, now: Instant) -> Option<LogLine> {
        let key = key_of(ev);
        let mut lines = Vec::new();
        {
            let mut sent = self.sent.lock_ok();
            let sent = &mut *sent;
            if let Some(last) = sent.keys.get_mut(&key)
                && now.duration_since(last.at) < LOG_EVERY
            {
                sent.order += 1;
                let before = last.held.as_ref().map_or(0, |h| h.count);
                last.held = Some(Held {
                    count: before.saturating_add(weight(ev)),
                    newest: ev.clone(),
                    order: sent.order,
                });
                return None;
            }
            let own = sent.keys.get_mut(&key).and_then(|l| l.held.take());
            let held = own.map_or(0, |h| h.count);
            sent.tell_held(thing_of(&key), u64::MAX, now, &mut lines);
            // Bounded: the oldest let go past this many, what it held back told first.
            if sent.keys.len() >= MOST_SUBJECTS
                && !sent.keys.contains_key(&key)
                && let Some(old) = sent
                    .keys
                    .iter()
                    .min_by_key(|(_, l)| l.at)
                    .map(|(k, _)| k.clone())
            {
                let order = sent.keys[&old].held.as_ref().map(|h| h.order);
                if let Some(order) = order {
                    sent.tell_held(thing_of(&old), order, now, &mut lines);
                }
                sent.keys.remove(&old);
            }
            sent.keys.insert(
                key,
                Last {
                    at: now,
                    held: None,
                },
            );
            lines.push(line_of(ev, held.saturating_add(weight(ev))));
        }
        self.send(&lines);
        lines.pop()
    }

    /// Gives `lines` to the sink, in their order.
    fn send(&self, lines: &[LogLine]) {
        if let Some(s) = self.sink.lock_ok().as_ref() {
            for l in lines {
                s(l);
            }
        }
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
    use std::sync::atomic::AtomicBool;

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
    /// newest event held back goes once its minute is over.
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
        // Lost and back again, both held back: both go, in their order.
        assert!(f.offer(&ev(true), at(66)).is_some());
        assert!(f.offer(&ev(false), at(70)).is_none());
        assert!(f.offer(&ev(true), at(75)).is_none());
        assert_eq!(f.send_held(at(200)), None);
        let over: Vec<Value> = lines
            .lock_ok()
            .iter()
            .map(|l| l.detail["over"].clone())
            .collect();
        assert_eq!(over, [false, true, false, true]);
    }

    /// A [`Forward`], and the lines it sent.
    fn forward() -> (Forward, Arc<Mutex<Vec<LogLine>>>) {
        let f = Forward::default();
        let lines = Arc::new(Mutex::new(Vec::<LogLine>::new()));
        let l = lines.clone();
        *f.sink.lock_ok() = Some(Box::new(move |x| l.lock_ok().push(x.clone())));
        (f, lines)
    }

    /// The `n`th event about input `input`, lost or back.
    fn nth(n: u64, input: u64, over: bool) -> Value {
        event(
            "lost",
            "warning",
            "Cam",
            json!({"input": input, "over": over, "n": n}),
        )
    }

    /// Per line: which event it shows, and its `repeats` (0: none).
    fn told(lines: &Mutex<Vec<LogLine>>) -> Vec<(u64, u64)> {
        lines
            .lock_ok()
            .iter()
            .map(|l| {
                let repeats = l.detail.get("repeats").map_or(0, |r| r.as_u64().unwrap());
                (l.detail["n"].as_u64().unwrap(), repeats)
            })
            .collect()
    }

    #[test]
    fn the_next_line_says_how_many_were_held_back() {
        let (f, lines) = forward();
        let t0 = Instant::now();
        for (n, s) in [0, 10, 20, 61, 130].into_iter().enumerate() {
            f.offer(&nth(n as u64, 1, false), t0 + Duration::from_secs(s));
        }
        assert_eq!(told(&lines), [(0, 0), (3, 2), (4, 0)]);
        assert!(lines.lock_ok()[2].detail.get("repeats").is_none());
    }

    /// Repeats after which nothing more comes are told once, as the minute ends: the newest
    /// is the line, the others its `repeats`.
    #[test]
    fn a_run_that_stops_is_told_when_its_minute_is_over() {
        let (f, lines) = forward();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        for n in 0..4 {
            f.offer(&nth(n, 1, false), at(n * 10));
        }
        assert_eq!(f.send_held(at(59)), Some(at(60)));
        assert_eq!(told(&lines), [(0, 0)]);
        assert_eq!(f.send_held(at(60)), None);
        assert_eq!(told(&lines), [(0, 0), (3, 2)]);
        assert_eq!(f.send_held(at(500)), None);
        assert_eq!(told(&lines).len(), 2);
        // That line counts for the limit as any other.
        assert!(f.offer(&nth(4, 1, false), at(100)).is_none());
        assert_eq!(f.send_held(at(100)), Some(at(120)));
    }

    /// The end of something goes at once, the repeats of its start before it: told when their
    /// minute is over, they would leave the log saying that it is lost.
    #[test]
    fn the_repeats_of_a_start_go_before_its_end() {
        let (f, lines) = forward();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        for (n, over) in [(0, false), (1, false), (2, false), (3, true)] {
            f.offer(&nth(n, 1, over), at(n));
        }
        assert_eq!(told(&lines), [(0, 0), (2, 1), (3, 0)]);
        assert_eq!(f.send_held(at(200)), None);
        assert_eq!(told(&lines).len(), 3);
    }

    /// So too when the end is an event of its own, and none about another thing goes with it.
    #[test]
    fn the_repeats_of_a_loss_go_before_its_recovery() {
        let (f, lines) = forward();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let other = |name: &str, n: u64| event(name, "info", "t", json!({"input": 1, "n": n}));
        f.offer(&nth(0, 1, false), at(0));
        f.offer(&nth(1, 2, false), at(1));
        f.offer(&nth(2, 2, false), at(2));
        f.offer(&other("reconnecting", 3), at(3));
        f.offer(&nth(4, 1, false), at(4));
        f.offer(&other("reconnecting", 5), at(5));
        f.offer(&nth(6, 1, false), at(6));
        f.offer(&other("recovered", 7), at(7));
        let first = [(0, 0), (1, 0), (3, 0), (5, 0), (6, 1), (7, 0)];
        assert_eq!(told(&lines), first);
        assert_eq!(f.send_held(at(200)), None);
        assert_eq!(told(&lines)[first.len()..], [(2, 0)]);
    }

    /// However a thing comes and goes, the lines and their `repeats` are the events there
    /// were, of each state, and the last line is how the thing is.
    #[test]
    fn lines_and_repeats_are_all_the_events() {
        let t0 = Instant::now();
        for step in [1, 7, 13, 29, 61] {
            for pattern in 1..64u64 {
                let (f, lines) = forward();
                let mut offered = [0u64; 2];
                let mut last = false;
                for n in 0..40 {
                    let now = t0 + Duration::from_secs(n * step);
                    f.send_held(now);
                    last = (pattern >> (n % 6)) & 1 == 1;
                    offered[usize::from(last)] += 1;
                    f.offer(&nth(n, 1, last), now);
                }
                assert_eq!(f.send_held(t0 + Duration::from_secs(1_000_000)), None);
                let mut counted = [0u64; 2];
                for (n, repeats) in told(&lines) {
                    counted[((pattern >> (n % 6)) & 1) as usize] += 1 + repeats;
                }
                assert_eq!(counted, offered, "step {step}, pattern {pattern:b}");
                let end = lines.lock_ok().last().unwrap().detail["over"] == true;
                assert_eq!(end, last, "step {step}, pattern {pattern:b}");
            }
        }
    }

    /// The Node limits the lines of the machine's programs again: what they stand for
    /// still adds up.
    #[test]
    fn lines_limited_again_keep_their_count() {
        let (f, lines) = forward();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let line = |n: u64, repeats: u64| {
            let mut ev = nth(n, 1, false);
            ev["repeats"] = json!(repeats);
            ev
        };
        f.offer(&line(0, 3), at(0));
        f.offer(&line(1, 4), at(59));
        f.offer(&line(2, 5), at(119));
        f.offer(&line(3, 6), at(178));
        assert_eq!(f.send_held(at(200)), None);
        assert_eq!(told(&lines), [(0, 3), (2, 10), (3, 6)]);
    }

    /// The things remembered are bounded; what one let go of held back is told.
    #[test]
    fn the_things_remembered_are_bounded() {
        let (f, lines) = forward();
        let t0 = Instant::now();
        let most = MOST_SUBJECTS as u64;
        for n in 0..most + 10 {
            let now = t0 + Duration::from_millis(n);
            f.offer(&nth(n, n, false), now);
            if n < 20 {
                f.offer(&nth(n, n, false), now);
            }
            assert!(f.sent.lock_ok().keys.len() <= MOST_SUBJECTS);
        }
        assert_eq!(told(&lines).len() as u64, most + 10 + 10);
        assert_eq!(f.send_held(t0 + Duration::from_secs(100)), None);
        assert_eq!(told(&lines).len() as u64, most + 10 + 20);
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
    /// with how many were held back; another subject or another event goes at once (what was
    /// held back about its subject before it); the push channel gets every one.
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
        assert_eq!(l.len(), 4, "{l:?}");
        assert_eq!(
            (&l[2].detail["input"], &l[2].detail["repeats"]),
            (&json!(1), &json!(3))
        );
        assert_eq!(l[3].event, "recovered");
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
        let f = Forward::default();
        let ev = event("lost", "warning", "t", json!({"screen": "HDMI-1"}));
        let t0 = Instant::now();
        assert!(f.offer(&ev, t0).is_some());
        assert!(f.offer(&ev, t0).is_none());
        assert!(f.offer(&ev, t0).is_none());
        assert_eq!(f.offer(&ev, t0 + LOG_EVERY).unwrap().detail["repeats"], 2);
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
                    "clip_player_failed",
                ],
                &input,
            ),
            by_engine(
                "switcher",
                &["desk_link_lost", "desk_link"],
                &json!({"output": "PGM", "desk": "FOH"}),
            ),
            by_engine("switcher", &["source_clock_wrong"], &source),
            by_engine(
                "switcher",
                &["overloaded", "thread_failed"],
                &json!({"part": "encoder"}),
            ),
            by_engine(
                "switcher",
                &["voices_left_out"],
                &json!({"part": "program", "left_out": 2}),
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
                    "source_clock_wrong",
                    "refresh_locked",
                    "refresh_unlocked",
                ],
                &screen,
            ),
            by_engine("desk", &["lost", "recovered"], &source),
            by_engine("desk", &["source_clock_wrong", "sound_missing"], &source),
            by_engine(
                "Node",
                &["service_crashed", "service_restarted"],
                &json!({"service": "mixer", "title": "Desk"}),
            ),
            by_engine("desk", &["failover"], &json!({"channel": 3})),
            by_engine(
                "desk",
                &["plugin_failed"],
                &json!({"strip": "1", "index": 0}),
            ),
            by_engine("desk", &["plugins_late"], &json!({"strip": "1"})),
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
                "switcher",
                &[
                    "back_on_air",
                    "not_back_on_air",
                    "was_running",
                    "stream_started_again",
                    "recording_started_again",
                    "clock_not_set",
                ],
                &json!({"label": "a"}),
            ),
            by_engine(
                "desk",
                &["recorder_failed", "recorder_late", "disk_low"],
                &json!({"folder": "a", "path": "/a"}),
            ),
            by_engine("desk", &["x32_unreachable"], &json!({"address": "x"})),
            by_engine("desk", &["behind"], &json!({"now": true, "count": 1})),
            by_engine("desk", &["clock_held"], &json!({"times": 4, "last_cpu": 3})),
            by_engine(
                "desk",
                &["clock_here_wrong"],
                &json!({"off_ms": 3000, "way": "ahead", "sources": 2}),
            ),
            by_engine("desk", &["realtime_refused"], &json!({})),
            by_engine(
                "switcher",
                &["clock_here_wrong"],
                &json!({"off_ms": 3000, "way": "ahead", "sources": 2}),
            ),
            by_engine(
                "switcher",
                &["clock_changed"],
                &json!({"kind": "site", "step_ms": 3, "times": 1}),
            ),
            by_engine(
                "switcher",
                &["mixing_changed"],
                &json!({"from": "coded", "to": "linear", "why": "x", "on_air": false}),
            ),
            by_engine(
                "desk",
                &["clock_restarted"],
                &json!({"times": 1, "recent": 1, "count": 1}),
            ),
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
        // Told apart by the site, the slot or the file.
        let by_part = [
            by_engine(
                "Node",
                &["outbox_damaged"],
                &json!({"file": "/s/a", "error": "x"}),
            ),
            by_engine("switcher", &["picture_failed"], &json!({"file": "a.png"})),
            by_engine(
                "switcher",
                &["start_again_failed"],
                &json!({"name": "a", "waiting": 1}),
            ),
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
        let listed: Vec<(&str, &str)> = [&with_subject, &without, &by_part, &push_only]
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
        for (engine, name, fields) in with_subject.iter().chain(&by_part) {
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

    /// A problem keeps its time while it lasts, also as its text changes; gone and back it
    /// has a new one. The Node is told on a change only, of the fields it shows.
    #[test]
    fn a_problem_keeps_since_when_it_is_one() {
        let mut f = FaultsNow::default();
        let lost = |n: u64, text: &str| problem("lost", "warning", text, json!({"input": n}));
        assert!(f.tell("switcher", &[lost(1, "Cam 1")], 100));
        assert!(!f.tell("switcher", &[lost(1, "Cam 1")], 101), "no news");
        assert!(f.tell(
            "switcher",
            &[lost(1, "Cam 1, try 2"), lost(2, "Cam 2")],
            105
        ));
        assert_eq!(
            f.programs["switcher"].0,
            [
                json!({"problem": "lost", "level": "warning", "text": "Cam 1, try 2", "since": 100}),
                json!({"problem": "lost", "level": "warning", "text": "Cam 2", "since": 105}),
            ]
        );
        assert!(f.tell("switcher", &[], 110));
        assert!(f.tell("switcher", &[lost(1, "Cam 1")], 120));
        assert_eq!(f.programs["switcher"].0[0]["since"], 120);
        // Too many, or too long a text: cut.
        let many: Vec<Value> = (0..100).map(|n| lost(n, &"x".repeat(5000))).collect();
        assert!(f.tell("desk", &many, 130));
        let l = &f.programs["desk"].0;
        assert_eq!(l.len(), FAULTS_MOST);
        assert_eq!(l[0]["text"].as_str().unwrap().len(), FAULT_TEXT_MOST);
    }

    /// The Node gets each program's list as it changes, again after a while without a
    /// change, again soon where it was away; and nothing more once the events are gone.
    #[test]
    fn the_node_is_given_the_problems() {
        let log = LogForward::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let (failed, long) = (AtomicBool::new(false), Duration::from_secs(20));
        // (Told before there is a Node: it has it once there is.)
        log.problems_now(
            "desk",
            &[problem("overloaded", "warning", "busy", json!({}))],
        );
        let short = Duration::from_millis(5);
        log.faults_by((short, short), move |program, list| {
            let _ = tx.send((program.to_owned(), list.len()));
            if !failed.swap(true, std::sync::atomic::Ordering::Relaxed) {
                return Err(std::io::ErrorKind::NotConnected.into());
            }
            Ok(())
        });
        // The first try, the one after it failed, and one again without a change.
        for _ in 0..3 {
            assert_eq!(rx.recv_timeout(long).unwrap(), ("desk".to_owned(), 1));
        }
        log.problems_now("desk", &[]);
        while rx.recv_timeout(long).unwrap().1 != 0 {}
        drop(log);
        // (Its end is the sender's: the channel closes.)
        while rx.recv_timeout(long).is_ok() {}
        assert_eq!(
            rx.recv_timeout(long),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
