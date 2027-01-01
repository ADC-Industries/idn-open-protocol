//! An engine's API front, shared (the desk, the switcher, the display service): over HTTP
//! the state (with a long poll), the commands' schema, the audit, a command by
//! `POST /api/v1/<cmd>` (the change header, per-control sequence numbers, a read-only or
//! out-of-scope caller refused and audited); and the push channel (`GET /api/v1/events`):
//! the state when what this caller sees changes, typed events, topics a client subscribes
//! to (`stats`, `meters`, `audit`, the desk's `iem_meters`), and commands answered in
//! order, but for those an engine does behind the channel ([`Engine::turn_of`]). Each engine
//! says what is its own through [`Engine`].

use super::events::{self, Sequencer};
use super::{Code, Request, Response, WebSocket, Who, audit};
use idn_common::code;
use idn_common::line::Line;
use idn_common::sync::LockOk as _;
use serde_json::{Map, Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A command refused or failed: the HTTP status it answers with, its code, and why. A
/// refusal for the caller's rights (403) or a locked engine (423) is also told on the push channel as
/// a `denied` event.
#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    pub status: &'static str,
    pub code: Code,
    pub why: String,
}

impl Refusal {
    /// With the code its status says; [`coded`](Self::coded) where another one is right.
    pub fn new(status: &'static str, why: impl Into<String>) -> Refusal {
        let why = why.into();
        let code = Code::of_answer(super::status_number(status), &why);
        Refusal { status, code, why }
    }

    /// With `status` and the code and text of `e`.
    pub fn coded(status: &'static str, e: code::Refusal) -> Refusal {
        Refusal {
            status,
            code: e.code,
            why: e.text,
        }
    }

    /// What a command answered as an HTTP response, as [`Engine::run_for`] gives it: the
    /// object it said without its `ok`; else its refusal, with the status and the code it has
    /// (a status not in a list kept by hand was answered 400).
    pub fn answer_of(resp: &Response) -> Result<Value, Refusal> {
        if !resp.status.starts_with('2') {
            return Err(Refusal::coded(resp.status, super::refusal_of(resp)));
        }
        Ok(match serde_json::from_slice(&resp.body) {
            Ok(Value::Object(mut m)) => {
                m.remove("ok");
                Value::Object(m)
            }
            _ => Value::Null,
        })
    }

    /// Said to the caller's push channel as `denied`.
    fn denies(&self) -> bool {
        self.status.starts_with("403") || self.status.starts_with("423")
    }
}

impl From<String> for Refusal {
    /// A command that failed (bad values, nothing such): 400.
    fn from(why: String) -> Refusal {
        Refusal::new("400 Bad Request", why)
    }
}

/// A state as the push channels send it: made into text once, however many clients it goes
/// to (a copy shares it).
#[derive(Debug, Clone)]
pub struct StateText {
    /// Its values kept apart from the text: the `version`, and what an engine says anew
    /// each time it hands out the same state.
    head: Map<String, Value>,
    body: Arc<Body>,
}

/// A state without what its head holds.
#[derive(Debug)]
struct Body {
    value: Value,
    text: String,
}

impl StateText {
    /// `state` as text, its `version` and the values named in `apart` kept apart.
    pub fn of(mut state: Value, apart: &[&str]) -> StateText {
        let mut head = Map::new();
        if let Some(o) = state.as_object_mut() {
            for k in ["version"].iter().chain(apart) {
                if let Some(v) = o.remove(*k) {
                    head.insert((*k).to_owned(), v);
                }
            }
        }
        let text = state.to_string();
        StateText {
            head,
            body: Arc::new(Body { value: state, text }),
        }
    }

    /// The same state with `value` for `key`, one of those kept apart.
    pub fn with(mut self, key: &str, value: Value) -> StateText {
        self.head.insert(key.to_owned(), value);
        self
    }

    fn version(&self) -> &Value {
        self.head.get("version").unwrap_or(&Value::Null)
    }

    /// Whether it says the same as `other`, but for its version (which may grow with
    /// changes this caller doesn't see).
    fn same_as(&self, other: &StateText) -> bool {
        let rest = |s: &StateText| {
            let mut h = s.head.clone();
            h.remove("version");
            h
        };
        (Arc::ptr_eq(&self.body, &other.body) || self.body.text == other.body.text)
            && rest(self) == rest(other)
    }

    /// The message with the whole of it: `{"type": "state", "version", "state"}`.
    fn whole(&self) -> String {
        let head = Value::Object(self.head.clone()).to_string();
        let text = &self.body.text;
        let mut m = String::with_capacity(text.len() + head.len() + 64);
        m.push_str("{\"type\":\"state\",\"version\":");
        m.push_str(&self.version().to_string());
        m.push_str(",\"state\":");
        // The head's values and the text's, in one object.
        match (head.strip_suffix('}'), text.strip_prefix('{')) {
            (Some(h), Some(t)) if !self.head.is_empty() => {
                m.push_str(h);
                if t != "}" {
                    m.push(',');
                }
                m.push_str(t);
            }
            _ => m.push_str(text),
        }
        m.push('}');
        m
    }

    /// The message with what changed since `before`: `{"type": "state_patch", "from",
    /// "version", "patch"}`, the patch as RFC 6902 has it. `None` when the whole is no
    /// longer than that.
    fn patch_from(&self, before: &StateText) -> Option<String> {
        let mut patch = Vec::new();
        let head = |s: &StateText| Value::Object(s.head.clone());
        changes("", &head(before), &head(self), &mut patch);
        if !Arc::ptr_eq(&self.body, &before.body) {
            changes("", &before.body.value, &self.body.value, &mut patch);
        }
        let m = json!({"type": "state_patch", "from": before.version(), "version": self.version(),
            "patch": patch})
        .to_string();
        (m.len() < self.body.text.len()).then_some(m)
    }
}

/// What makes `now` of `was`, both at the path `at`, onto the end of `out`: `add`, `remove`
/// and `replace` (RFC 6902). A list that became longer or shorter is replaced whole.
fn changes(at: &str, was: &Value, now: &Value, out: &mut Vec<Value>) {
    let key = |k: &str| format!("{at}/{}", k.replace('~', "~0").replace('/', "~1"));
    match (was, now) {
        (Value::Object(a), Value::Object(b)) => {
            for k in a.keys().filter(|k| !b.contains_key(*k)) {
                out.push(json!({"op": "remove", "path": key(k)}));
            }
            for (k, v) in b {
                match a.get(k) {
                    Some(w) if w == v => {}
                    Some(w) => changes(&key(k), w, v, out),
                    None => out.push(json!({"op": "add", "path": key(k), "value": v})),
                }
            }
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => {
            for (i, (w, v)) in a.iter().zip(b).enumerate() {
                if w != v {
                    changes(&format!("{at}/{i}"), w, v, out);
                }
            }
        }
        _ if was != now => out.push(json!({"op": "replace", "path": at, "value": now})),
        _ => {}
    }
}

/// When a push channel does a command its client sent ([`Engine::turn_of`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Turn {
    /// In its place among the others.
    Now,
    /// Behind the channel, which goes on with the commands after it: one that may wait on a
    /// disk. Those behind are done one after another, in the order sent, and each is answered
    /// once it is done.
    Behind,
    /// In its place; but while one sent before it is behind, after that one.
    AfterThose,
}

/// The commands of one push channel that may wait behind it; one more is refused as `busy`.
const BEHIND_AT_MOST: usize = 64;

/// What an engine brings to the shared front.
pub trait Engine: Send + Sync + 'static {
    /// The header a change over HTTP must carry (`X-IDN-Mixer`): no cross-site form can
    /// send it.
    fn change_header(&self) -> &'static str;
    /// The engine's audit (every change, and every refusal, with who).
    fn audit(&self) -> &audit::Audit;
    /// HTTP's per-control sequence numbers (one for the engine; each push channel has its
    /// own).
    fn http_sequencer(&self) -> &Mutex<Sequencer>;
    /// A number that moves with every change worth sending.
    fn version(&self) -> u64;
    /// The long poll: waits up to `timeout` for the version to pass `after` (or for a
    /// change the version doesn't count).
    fn wait_change(&self, after: u64, timeout: Duration);
    /// Whether the engine is being closed: every push channel then ends, so that none keeps
    /// it from ending.
    fn closing(&self) -> bool {
        false
    }
    /// What `who` sees of the state (a scoped token: its part).
    fn state_for(&self, who: &Who) -> Value;
    /// [`state_for`](Self::state_for) `who` as the push channel sends it: an engine whose
    /// callers see the same state may make it once for all of them. It holds every change
    /// up to the version when it is asked for.
    fn state_text(&self, who: &Who) -> StateText {
        StateText::of(self.state_for(who), &[])
    }
    /// What `who` sees of the state besides what its version counts, as a key: while the
    /// version and this stay the same, so does [`state_for`](Self::state_for), and a push
    /// channel doesn't make it to look. `None`: not known, looked at each second.
    fn seen_as(&self, who: &Who) -> Option<String> {
        let _ = who;
        None
    }
    /// The commands' JSON schema.
    fn schema(&self) -> Value;
    /// The state's JSON schema (`GET /api/v1/state_schema`), when the engine has one.
    fn state_schema(&self) -> Option<Value> {
        None
    }
    /// Whether `who` may run `cmd` with `body` (beyond the default: a read-only caller
    /// refused). Refused: 403, audited and told as `denied`.
    fn permits(&self, who: &Who, cmd: &str, body: &Value) -> Result<(), String> {
        let _ = (cmd, body);
        who.may_change().map_err(str::to_owned)
    }
    /// Whether `who` is signed in as somebody known now: what [`permits`](Self::permits)
    /// refuses to a caller who isn't is `not_signed_in`, not `not_allowed`.
    fn signed_in(&self, who: &Who) -> bool {
        who.ready()
    }
    /// Runs `cmd` for `who`, written in the audit as theirs by the engine: its answer (an
    /// object, merged into `{"ok": true}`), or why not.
    fn run_for(&self, who: &Who, cmd: &str, body: &Value) -> Result<Value, Refusal>;
    /// When a push channel does `cmd`.
    fn turn_of(&self, cmd: &str) -> Turn {
        let _ = cmd;
        Turn::Now
    }
    /// What the commands before have changed [`together`](Self::together) on this thread is
    /// put in force now: before a command goes behind the channel.
    fn settle(&self) {}
    /// How many of the commands a push channel's client has sent by the time the channel
    /// looks are done [`together`](Self::together), at most. 1: each by itself.
    fn most_together(&self) -> usize {
        1
    }
    /// Runs `run`, which runs several commands ([`run_for`](Self::run_for)), as one change
    /// where the engine can: it is in force when this returns. What it gives: the commands
    /// that were taken but are not in force after all, by their number among the calls of
    /// `run_for` (from 0, in order), and why.
    fn together(&self, run: &mut dyn FnMut()) -> Vec<(usize, Refusal)> {
        run();
        Vec::new()
    }
    /// The typed failure events after `seen` for `who` (each a message), `seen` moved on;
    /// none to a caller who isn't to have them.
    fn pushed_events(&self, who: &Who, seen: &mut u64) -> Vec<String> {
        let _ = (who, seen);
        Vec::new()
    }
    /// Where the typed events are now (a channel sends those after it opened).
    fn event_seq(&self) -> u64 {
        0
    }
    /// A topic a push channel subscribes to (`stats`, `meters`): how often it is sent,
    /// `1 / every` messages a second on the topic's own schedule (whatever the client
    /// sends meanwhile: [`events::Cadence`]); asked each time the channel looks (each tick,
    /// each message), so it may follow a setting. `None`: no such topic here.
    fn topic_every(&self, name: &str) -> Option<Duration> {
        let _ = name;
        None
    }
    /// The topic's message for `who` (its `type` set to the topic's name here); null:
    /// nothing sent this time.
    fn topic(&self, name: &str, who: &Who) -> Value {
        let _ = (name, who);
        Value::Null
    }
    /// Whether `who` may have the audit (a scoped token: no).
    fn audit_for(&self, who: &Who) -> Result<(), String> {
        let _ = who;
        Ok(())
    }
    /// The engine's own pages, looked at first; `None`: the shared ones.
    fn route(this: &Arc<Self>, r: &Request, who: &Who) -> Option<Response> {
        let _ = (this, r, who);
        None
    }
}

/// A request from `who` (already checked by its front: this machine, a token, a
/// password).
pub fn handle_as<E: Engine>(e: &Arc<E>, r: Request, who: Who) -> Response {
    if !who.ready() && r.path != "/api/v1/events" {
        return Response::json_err("401 Unauthorized", "not logged in");
    }
    if let Some(resp) = E::route(e, &r, &who) {
        return resp;
    }
    match (r.method.as_str(), r.path.as_str()) {
        ("GET", "/api/v1/events") => {
            let e = e.clone();
            Response::websocket(&r, move |ws| events_as(&e, ws, who))
        }
        ("GET", "/api/v1/audit") => match e.audit_for(&who) {
            Ok(()) => audit::answer(e.audit(), &r),
            Err(why) => Response::json_err("403 Forbidden", &why),
        },
        ("GET", "/api/v1/schema") => Response::json(e.schema().to_string()),
        ("GET", "/api/v1/state_schema") => match e.state_schema() {
            Some(s) => Response::json(s.to_string()),
            None => Response::json_err("404 Not Found", "no state schema here"),
        },
        ("GET", "/api/v1/state") => {
            if let Some(after) = r.param("after").and_then(|v| v.parse::<u64>().ok()) {
                e.wait_change(after, Duration::from_secs(20));
            }
            Response::json(e.state_for(&who).to_string()).with("Cache-Control", "no-store")
        }
        ("POST", p) => post(e, &r, p, &who),
        _ => Response::json_err("404 Not Found", "no such page"),
    }
}

/// `POST /api/v1/<cmd>`.
fn post<E: Engine>(e: &Arc<E>, r: &Request, path: &str, who: &Who) -> Response {
    let header = e.change_header();
    if let Some(why) = r.change_refused(header) {
        return Response::json_err("403 Forbidden", &why);
    }
    let Some(cmd) = path.strip_prefix("/api/v1/") else {
        return Response::json_err("404 Not Found", "no such page");
    };
    let body: Value = if r.body.is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&r.body) {
            Ok(v) => v,
            Err(err) => {
                return Response::json_err("400 Bad Request", &format!("bad JSON: {err}"));
            }
        }
    };
    // A read-only caller, or one outside its scope (idn-site-manager.md §SM.3.5): refused, and said in the
    // audit.
    if let Err(why) = e.permits(who, cmd, &body) {
        e.audit().record(who, cmd, &body, Some(&why));
        return Response::json_refused("403 Forbidden", not_permitted(&**e, who), &why);
    }
    // A change older than one already applied to its control: not applied.
    let key = Sequencer::of_request(r);
    if let Some((c, n)) = &key
        && !e.http_sequencer().lock_ok().fresh(c, *n)
    {
        return Response::json(json!({"ok": true, "skipped": true}).to_string());
    }
    match e.run_for(who, cmd, &body) {
        Ok(extra) => Response::json(merged(extra).to_string()),
        Err(no) => {
            // Refused: its number isn't used up (the client sends it again, fixed).
            if let Some((c, _)) = &key {
                e.http_sequencer().lock_ok().revert(c);
            }
            Response::json_refused(no.status, no.code, &no.why)
        }
    }
}

/// The code of what [`Engine::permits`] refuses `who`.
fn not_permitted<E: Engine>(e: &E, who: &Who) -> Code {
    if e.signed_in(who) {
        Code::NotAllowed
    } else {
        Code::NotSignedIn
    }
}

/// `{"ok": true}` with the answer's fields.
fn merged(extra: Value) -> Value {
    let mut out = json!({"ok": true});
    if let Value::Object(m) = extra {
        for (k, x) in m {
            out[k] = x;
        }
    }
    out
}

/// The state as a push channel last sent it.
#[derive(Default)]
struct StateSent {
    /// Its version, and what the client has of it.
    sent: Option<(u64, StateText)>,
    /// What the caller saw it as ([`Engine::seen_as`]).
    seen_as: Option<String>,
    sent_at: Option<Instant>,
    looked_at: Option<Instant>,
    /// Only what changed is sent (`state_patch`).
    patches: bool,
    /// The whole state is sent once first (asked for with `state_patch`).
    whole_first: bool,
}

impl StateSent {
    /// The state's message for `who`, when it is to be sent `now`: the version moved, the
    /// whole state was asked for, or the look each second found that `who` sees something
    /// else.
    fn next<E: Engine>(&mut self, e: &E, who: &Who, now: Instant) -> Option<String> {
        // (The channel's 50 ms tick, less its jitter: a tick a little early isn't skipped.)
        const EVERY: Duration = Duration::from_millis(40);
        const RECHECK: Duration = Duration::from_secs(1);
        let passed = |t: Option<Instant>, d: Duration| {
            t.is_none_or(|t| now.saturating_duration_since(t) >= d)
        };
        let v = e.version();
        let moved = self.sent.as_ref().is_none_or(|(sv, _)| *sv != v);
        if !passed(self.sent_at, EVERY)
            || !(moved || self.whole_first || passed(self.looked_at, RECHECK))
        {
            return None;
        }
        self.looked_at = Some(now);
        // (Asked before the state is made: a role changed in between is seen at the next
        // look.)
        let seen_as = e.seen_as(who);
        if !moved && !self.whole_first && seen_as.is_some() && seen_as == self.seen_as {
            return None;
        }
        self.seen_as = seen_as;
        let st = e.state_text(who);
        let whole = std::mem::take(&mut self.whole_first) || !self.patches;
        let asked = whole && self.patches;
        // (What was sent is kept while nothing changed: a patch is made from what the
        // client has.)
        let (has, out) = match self.sent.take() {
            Some((_, before)) if !asked && before.same_as(&st) => (before, None),
            before => {
                let patch = before
                    .filter(|_| !whole)
                    .and_then(|(_, b)| st.patch_from(&b));
                self.sent_at = Some(now);
                let out = patch.unwrap_or_else(|| st.whole());
                (st, Some(out))
            }
        };
        self.sent = Some((v, has));
        out
    }
}

/// A command's control and the number it used up, with the number before it.
type Used = (String, u64, Option<u64>);

/// How a command done behind its push channel went.
struct Late {
    id: Value,
    cmd: String,
    used: Option<Used>,
    done: Result<Value, Refusal>,
}

/// `cmd` run for `who` behind a push channel.
fn run_behind<E: Engine>(e: &E, who: &Who, cmd: &str, body: &Value) -> Result<Value, Refusal> {
    // (An engine that closes ends its own recordings.)
    if e.closing() {
        return Err(Refusal::new("503 Service Unavailable", "closing"));
    }
    let run = std::panic::AssertUnwindSafe(|| e.run_for(who, cmd, body));
    // (Answered whatever happens: a client waits for it.)
    std::panic::catch_unwind(run).unwrap_or_else(|_| {
        let why = format!("{cmd}: failed inside");
        Err(Refusal::new("500 Internal Server Error", why))
    })
}

/// One client's push channel: the state when what `who` sees changes (`{"type":
/// "state", "version", "state"}`; at most every 40 ms, and looked at again each second
/// for changes the version doesn't count; to a client that subscribes to `state_patch`, once
/// whole and then only what changed, `{"type": "state_patch", "from", "version", "patch"}`), the
/// typed events after it opened, a `denied`
/// event when its command is refused for its rights or a lock, the topics it subscribes
/// to (`{"subscribe": ["stats" | "meters" | "audit" | "iem_meters", …]}`), and its
/// commands (`{"id", "cmd", "body"}`) answered in order (an engine may do those that are here
/// at once together: [`Engine::together`]), those that may wait on a disk behind the others,
/// each answered once it is done ([`Engine::turn_of`]). Opened on the network without a
/// token, it sends nothing until its first message gives one (`{"token": …}`,
/// idn-site-manager.md §SM.3.5).
///
/// A subscription's reply: `{"type": "subscribe", "ok": true}`; a topic refused (the
/// audit to a scoped token) leaves the others subscribed, and is said: `"ok": false`,
/// `"refused": [names]`, `"error"` (the first one's why) and its `"code"`. A token given later that may
/// not have the audit ends its subscription, said the same way.
pub fn events_as<E: Engine>(e: &Arc<E>, ws: WebSocket, who: Who) {
    let caller = super::auth::Channel::new(who);
    let audit_seen = std::cell::Cell::new(None::<u64>);
    // Subscribed topics, each with its period and schedule.
    let topics: std::cell::RefCell<Vec<(String, Duration, events::Cadence)>> =
        std::cell::RefCell::default();
    let state = std::cell::RefCell::new(StateSent::default());
    let seq = std::cell::RefCell::new(Sequencer::default());
    // The commands run since the last replies.
    let ran: std::cell::RefCell<Vec<Option<Used>>> = std::cell::RefCell::default();
    let mut ev_seen = e.event_seq();
    let denied: std::cell::RefCell<Vec<String>> = std::cell::RefCell::default();
    // The commands done behind this thread, and how they went.
    let behind = Line::new("idn-web-behind", BEHIND_AT_MOST);
    let (went, late) = std::sync::mpsc::channel::<Late>();
    let next = || {
        let mut out = Vec::new();
        if caller.ended() || e.closing() {
            return events::Next {
                send: out,
                end: true,
            };
        }
        if !caller.ready() {
            return out.into();
        }
        for l in late.try_iter() {
            let done = l.done.map_err(|no| {
                // Refused: its number isn't used up.
                if let Some((c, n, before)) = l.used {
                    seq.borrow_mut().give_back(&c, n, before);
                }
                let denies = no.denies();
                let no = no.code.why(no.why);
                if denies {
                    denied
                        .borrow_mut()
                        .push(super::problems::denied(&l.cmd, &no));
                }
                no
            });
            out.push(events::reply(l.id, done).to_string());
        }
        let who = caller.who();
        out.extend(state.borrow_mut().next(&**e, &who, Instant::now()));
        let now = Instant::now();
        for (name, every, cadence) in topics.borrow_mut().iter_mut() {
            // (Asked again each look: a topic's rate may be a setting that changes.)
            if let Some(period) = e.topic_every(name) {
                *every = period;
            }
            // (On the topic's own schedule: a message from the client, which makes the
            // channel look between ticks, adds no sends.)
            if cadence.due(*every, now) {
                let mut m = e.topic(name, &who);
                // (Null: nothing to send now, the topic turned off.)
                if m.is_null() {
                    continue;
                }
                if m.is_object() {
                    m["type"] = json!(name);
                }
                out.push(m.to_string());
            }
        }
        if let Some(mut seen) = audit_seen.get() {
            out.extend(audit::pushed(e.audit(), &mut seen));
            audit_seen.set(Some(seen));
        }
        out.extend(e.pushed_events(&who, &mut ev_seen));
        out.append(&mut denied.borrow_mut());
        out.into()
    };
    let on_message = |v: Value| {
        if let Some(r) = caller.intercept(&v) {
            // Another token (perhaps a weaker one): the audit only while it may have it.
            if v.get("token").is_some()
                && audit_seen.get().is_some()
                && let Err(why) = e.audit_for(&caller.who())
            {
                audit_seen.set(None);
                denied.borrow_mut().push(
                    json!({"type": "subscribe", "ok": false, "refused": ["audit"], "error": why,
                        "code": Code::NotAllowed})
                    .to_string(),
                );
            }
            return Some(r);
        }
        for (k, on) in [("subscribe", true), ("unsubscribe", false)] {
            if let Some(l) = v[k].as_array() {
                let who = caller.who();
                // A topic refused doesn't stop the others.
                let (mut refused, mut why_first) = (Vec::new(), None);
                for name in l.iter().filter_map(Value::as_str) {
                    if name == "audit" {
                        if on && let Err(why) = e.audit_for(&who) {
                            refused.push(name.to_owned());
                            if why_first.is_none() {
                                why_first = Some(why);
                            }
                            continue;
                        }
                        audit_seen.set(on.then(|| e.audit().seq()));
                    } else if name == "state_patch" {
                        let mut st = state.borrow_mut();
                        st.patches = on;
                        st.whole_first = on;
                    } else if let Some(every) = e.topic_every(name) {
                        let mut t = topics.borrow_mut();
                        t.retain(|(n, _, _)| n != name);
                        if on {
                            t.push((name.to_owned(), every, events::Cadence::default()));
                        }
                    }
                }
                return Some(match why_first {
                    None => json!({"type": k, "ok": true}),
                    Some(why) => {
                        json!({"type": k, "ok": false, "refused": refused, "error": why,
                            "code": Code::NotAllowed})
                    }
                });
            }
        }
        let Some((cmd, body, id)) = events::command_of(&v) else {
            return Some(events::not_a_command(&v));
        };
        let who = caller.who();
        if let Err(why) = e.permits(&who, &cmd, &body) {
            e.audit().record(&who, &cmd, &body, Some(&why));
            let no = not_permitted(&**e, &who).why(why);
            denied.borrow_mut().push(super::problems::denied(&cmd, &no));
            return Some(events::reply(id, Err(no)));
        }
        let key = Sequencer::of(&v);
        if let Some((c, n)) = &key
            && !seq.borrow_mut().fresh(c, *n)
        {
            return Some(events::skipped(id));
        }
        let is_behind = match e.turn_of(&cmd) {
            Turn::Now => false,
            Turn::Behind => true,
            Turn::AfterThose => behind.busy(),
        };
        if is_behind {
            // (It finds those before it in force.)
            e.settle();
            let used = key.map(|(c, n)| {
                let before = seq.borrow().before(&c);
                (c, n, before)
            });
            let (e, went) = (e.clone(), went.clone());
            let (used_up, asked) = (used.clone(), id.clone());
            let given = behind.give(move || {
                let done = run_behind(&*e, &who, &cmd, &body);
                // (Its client may have gone meanwhile.)
                let _ = went.send(Late {
                    id: asked,
                    cmd,
                    used: used_up,
                    done,
                });
            });
            let Err(full) = given else {
                return None;
            };
            if let Some((c, n, before)) = used {
                seq.borrow_mut().give_back(&c, n, before);
            }
            return Some(events::reply(id, Err(Code::Busy.why(full))));
        }
        let done = e.run_for(&who, &cmd, &body).map_err(|no| {
            // Refused: its number isn't used up.
            if let Some((c, _)) = &key {
                seq.borrow_mut().revert(c);
            }
            let denies = no.denies();
            let no = no.code.why(no.why);
            if denies {
                denied.borrow_mut().push(super::problems::denied(&cmd, &no));
            }
            no
        });
        let used = key.filter(|_| done.is_ok()).map(|(c, n)| {
            let before = seq.borrow().before(&c);
            (c, n, before)
        });
        ran.borrow_mut().push(used);
        Some(events::reply(id, done))
    };
    events::run_together(ws, e.most_together(), next, |more| {
        let mut replies = Vec::new();
        // Which reply is each command's.
        let mut reply_of = Vec::new();
        ran.borrow_mut().clear();
        let failed = e.together(&mut || {
            while let Some(v) = more() {
                let reply = on_message(v);
                reply_of.resize(ran.borrow().len(), replies.len());
                replies.push(reply);
            }
        });
        // (The last one first, for their numbers.)
        for (n, no) in failed.into_iter().rev() {
            if let Some((c, k, before)) = ran.borrow_mut().get_mut(n).and_then(Option::take) {
                seq.borrow_mut().give_back(&c, k, before);
            }
            let reply = reply_of.get(n).and_then(|i| replies.get_mut(*i));
            if let Some(Some(r)) = reply {
                *r = events::reply(r["id"].take(), Err(no.code.why(no.why)));
            }
        }
        replies
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A command answered as an HTTP response keeps its own status and code, whichever
    /// they are; a done one its object without `ok`.
    #[test]
    fn an_answer_keeps_its_status_and_code() {
        for status in [
            "409 Conflict",
            "413 Payload Too Large",
            "418 I'm a teapot",
            "504 Gateway Timeout",
            "507 Insufficient Storage",
        ] {
            let no = Response::json_refused(status, Code::MachineOffline, "why not");
            let r = Refusal::answer_of(&no).unwrap_err();
            assert_eq!((r.status, r.code), (status, Code::MachineOffline));
            assert_eq!(r.why, "why not");
        }
        let done = |body: &str| Refusal::answer_of(&Response::json(body)).ok();
        assert_eq!(done(r#"{"ok":true,"id":3}"#), Some(json!({"id": 3})));
        assert_eq!(done("[1]"), Some(Value::Null));
    }

    /// `state` with `patch` done to it, as a client does.
    fn patched(mut state: Value, patch: &Value) -> Value {
        for op in patch.as_array().unwrap() {
            let path = op["path"].as_str().unwrap();
            let (parent, key) = path.rsplit_once('/').unwrap();
            let key = key.replace("~1", "/").replace("~0", "~");
            let at = state.pointer_mut(parent).unwrap();
            match (op["op"].as_str().unwrap(), at) {
                ("remove", Value::Object(o)) => {
                    o.remove(&key).unwrap();
                }
                ("add", Value::Object(o)) => {
                    assert!(o.insert(key, op["value"].clone()).is_none());
                }
                ("replace", Value::Object(o)) => {
                    o.insert(key, op["value"].clone()).unwrap();
                }
                ("replace", Value::Array(a)) => {
                    a[key.parse::<usize>().unwrap()] = op["value"].clone();
                }
                (op, at) => panic!("{op} at {at}"),
            }
        }
        state
    }

    /// The whole message is the state as it is, whatever is kept apart; a state is the same
    /// but for its version.
    #[test]
    fn a_state_as_text_is_the_state() {
        let read = |t: &StateText| serde_json::from_str::<Value>(&t.whole()).unwrap();
        let none: &[&str] = &[];
        for state in [
            json!({"version": 7, "ran": 5, "name": "a \"b\" {c}", "list": [1, {"x": null}]}),
            json!({"version": 7, "ran": 5}),
            json!({"name": "no version"}),
            json!({}),
            Value::Null,
        ] {
            for apart in [none, &["ran", "not there"]] {
                let t = StateText::of(state.clone(), apart);
                assert_eq!(
                    read(&t),
                    json!({"type": "state", "version": state["version"], "state": state})
                );
            }
        }
        let of = |version: u64, ran: u64| {
            StateText::of(json!({"version": version, "ran": ran, "a": 1}), &["ran"])
        };
        assert!(of(1, 5).same_as(&of(2, 5)));
        assert!(!of(1, 5).same_as(&of(1, 6)));
        assert!(!of(1, 5).same_as(&StateText::of(
            json!({"version": 1, "ran": 5, "a": 2}),
            &["ran"]
        )));
        let shared = of(1, 5);
        let later = shared.clone().with("ran", json!(6));
        assert!(Arc::ptr_eq(&shared.body, &later.body));
        assert_eq!(
            read(&later)["state"],
            json!({"version": 1, "ran": 6, "a": 1})
        );
    }

    /// A patch done to the state before it gives the state it is made for, and holds only
    /// what changed; one longer than the state isn't made.
    #[test]
    fn a_patch_gives_the_state_after_it() {
        let long = "x".repeat(2000);
        let was = json!({"version": 3, "ran": 1, "text": long, "gone": 1, "null": null,
            "ch": [{"fader": -3.0, "eq": [1, 2, 3]}, {"fader": 0.0, "eq": [1, 2, 3]}],
            "odd/key~": {"a": 1}, "sends": [1, 2]});
        let now = json!({"version": 4, "ran": 2, "text": long, "new": {"b": [1]}, "null": 5,
            "ch": [{"fader": -4.5, "eq": [1, 9, 3]}, {"fader": 0.0, "eq": [1, 2, 3]}],
            "odd/key~": {"a": null}, "sends": [1, 2, 3]});
        let text = |v: &Value| StateText::of(v.clone(), &["ran"]);
        let m = text(&now).patch_from(&text(&was)).unwrap();
        let m: Value = serde_json::from_str(&m).unwrap();
        assert_eq!(
            (&m["type"], &m["from"], &m["version"]),
            (&json!("state_patch"), &json!(3), &json!(4))
        );
        assert_eq!(patched(was.clone(), &m["patch"]), now);
        let paths: Vec<&str> = m["patch"]
            .as_array()
            .unwrap()
            .iter()
            .map(|op| op["path"].as_str().unwrap())
            .collect();
        assert!(paths.contains(&"/ch/0/fader") && paths.contains(&"/odd~1key~0/a"));
        assert!(!paths.iter().any(|p| p.starts_with("/ch/1")), "{paths:?}");
        // Everything another: the whole is sent.
        let other = json!({"version": 5, "a": 1});
        assert!(text(&other).patch_from(&text(&was)).is_none());
    }

    #[test]
    fn answers_merge_into_ok_and_refusals_keep_their_status() {
        assert_eq!(merged(json!({"id": "e1"})), json!({"ok": true, "id": "e1"}));
        assert_eq!(merged(Value::Null), json!({"ok": true}));
        let r: Refusal = "no such channel".to_owned().into();
        assert_eq!((r.status, r.code), ("400 Bad Request", Code::BadRequest));
        assert!(!r.denies());
        assert!(Refusal::new("423 Locked", "the desk is locked").denies());
        assert!(Refusal::new("403 Forbidden", "read-only").denies());
        assert_eq!(
            Refusal::new("409 Conflict", "in use").code,
            Code::Conflict,
            "its status's"
        );
        let r = Refusal::coded("400 Bad Request", Code::NotFound.why("no preset"));
        assert_eq!((r.status, r.code), ("400 Bad Request", Code::NotFound));
    }

    /// An engine whose state is made anew each time it is asked for, and counted.
    struct Counted {
        audit: Arc<audit::Audit>,
        seq: Mutex<Sequencer>,
        version: AtomicU64,
        made: AtomicU64,
        role: Mutex<Option<String>>,
        /// The commands run together, and whether they come to nothing after all.
        ran: std::sync::atomic::AtomicUsize,
        fails: std::sync::atomic::AtomicBool,
        /// What a `slow` command waits for: a disk that doesn't answer.
        disk: Mutex<()>,
    }

    impl Counted {
        fn new(role: Option<&str>, fails: bool) -> Counted {
            Counted {
                audit: audit::Audit::new(None),
                seq: Mutex::default(),
                version: 1.into(),
                made: 0.into(),
                role: Mutex::new(role.map(str::to_owned)),
                ran: 0.into(),
                fails: fails.into(),
                disk: Mutex::default(),
            }
        }
    }

    type Client = tungstenite::WebSocket<std::net::TcpStream>;

    /// A push channel of `e`'s: its client, and the thread that serves it.
    fn channel_of(e: &Arc<Counted>) -> (Client, std::thread::JoinHandle<()>) {
        use tungstenite::protocol::Role;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        server.set_read_timeout(Some(events::TICK)).unwrap();
        let wait = Some(Duration::from_secs(10));
        client.set_read_timeout(wait).unwrap();
        let client = tungstenite::WebSocket::from_raw_socket(client, Role::Client, None);
        let io: Box<dyn crate::Duplex> = Box::new(server);
        let ws = tungstenite::WebSocket::from_raw_socket(io, Role::Server, None);
        let e = e.clone();
        let run = std::thread::spawn(move || events_as(&e, ws, Who::host("")));
        (client, run)
    }

    fn send(client: &mut Client, m: Value) {
        client
            .send(tungstenite::Message::text(m.to_string()))
            .unwrap();
    }

    /// The next reply `client` gets.
    fn reply(client: &mut Client) -> Value {
        loop {
            if let tungstenite::Message::Text(t) = client.read().unwrap() {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                if v["type"] == "reply" {
                    return v;
                }
            }
        }
    }

    impl Engine for Counted {
        fn change_header(&self) -> &'static str {
            crate::guard::OBS.header
        }
        fn audit(&self) -> &audit::Audit {
            &self.audit
        }
        fn http_sequencer(&self) -> &Mutex<Sequencer> {
            &self.seq
        }
        fn version(&self) -> u64 {
            self.version.load(Ordering::Relaxed)
        }
        fn wait_change(&self, _after: u64, _timeout: Duration) {}
        fn state_for(&self, _who: &Who) -> Value {
            self.made.fetch_add(1, Ordering::Relaxed);
            json!({"version": self.version(), "role": *self.role.lock_ok(),
                "thing": self.version()})
        }
        fn seen_as(&self, _who: &Who) -> Option<String> {
            self.role.lock_ok().clone()
        }
        fn schema(&self) -> Value {
            Value::Null
        }
        fn run_for(&self, _who: &Who, cmd: &str, body: &Value) -> Result<Value, Refusal> {
            if cmd == "slow" {
                drop(self.disk.lock_ok());
                assert!(body["breaks"] != true, "a command that fails inside");
                if body["refused"] == true {
                    return Err(Refusal::new("423 Locked", "the desk is locked"));
                }
                return Ok(json!({"slow": true}));
            }
            self.ran.fetch_add(1, Ordering::Relaxed);
            Ok(Value::Null)
        }
        fn turn_of(&self, cmd: &str) -> Turn {
            match cmd {
                "slow" => Turn::Behind,
                "after" => Turn::AfterThose,
                _ => Turn::Now,
            }
        }
        fn most_together(&self) -> usize {
            8
        }
        fn together(&self, run: &mut dyn FnMut()) -> Vec<(usize, Refusal)> {
            self.ran.store(0, Ordering::Relaxed);
            run();
            let ran = self.ran.load(Ordering::Relaxed);
            let failed = if self.fails.load(Ordering::Relaxed) {
                ran
            } else {
                0
            };
            (0..failed)
                .map(|n| (n, Refusal::new("409 Conflict", "not now")))
                .collect()
        }
    }

    /// Commands run together that come to nothing are answered so, and don't use up their
    /// numbers: sent again with the same ones they are done.
    #[test]
    fn a_failed_groups_numbers_may_be_sent_again() {
        let e = Arc::new(Counted::new(None, true));
        let (mut client, run) = channel_of(&e);
        let mut both = || {
            for n in [5, 6] {
                let m = json!({"id": n, "cmd": "move", "control": "fader", "seq": n});
                send(&mut client, m);
            }
            [reply(&mut client), reply(&mut client)]
        };
        for (n, r) in [5, 6].into_iter().zip(both()) {
            assert_eq!((&r["id"], &r["ok"]), (&json!(n), &json!(false)), "{r}");
            assert_eq!(r["error"], "not now");
        }
        e.fails.store(false, Ordering::Relaxed);
        for (n, r) in [5, 6].into_iter().zip(both()) {
            assert_eq!((&r["id"], &r["ok"]), (&json!(n), &json!(true)), "{r}");
            assert!(r.get("skipped").is_none(), "{r}");
        }
        assert!(both().iter().all(|r| r["skipped"] == true));
        drop(client);
        run.join().unwrap();
    }

    /// A command that waits on a disk holds up none that its client sends after it: those are
    /// answered meanwhile. The ones behind are done in the order sent, each answered with its
    /// own id, whatever becomes of it; a refused one's number may be sent again.
    #[test]
    fn a_waiting_command_holds_up_none_after_it() {
        let e = Arc::new(Counted::new(None, false));
        let (mut client, run) = channel_of(&e);
        let hangs = e.disk.lock_ok();
        let slow = |id: u64, body: Value| json!({"id": id, "cmd": "slow", "body": body, "control": "disk", "seq": id});
        send(&mut client, slow(1, json!({})));
        send(&mut client, json!({"id": 2, "cmd": "after"}));
        send(&mut client, slow(3, json!({"breaks": true})));
        send(&mut client, slow(4, json!({"refused": true})));
        for id in [5, 6] {
            send(&mut client, json!({"id": id, "cmd": "move"}));
            let r = reply(&mut client);
            assert_eq!((&r["id"], &r["ok"]), (&json!(id), &json!(true)), "{r}");
        }
        drop(hangs);
        let late: Vec<Value> = (0..4).map(|_| reply(&mut client)).collect();
        let of = |k: &str| late.iter().map(|r| r[k].clone()).collect::<Vec<_>>();
        assert_eq!(of("id"), [1, 2, 3, 4], "{late:?}");
        assert_eq!(of("ok"), [true, true, false, false], "{late:?}");
        assert_eq!(late[0]["result"]["slow"], true);
        assert_eq!(late[3]["error"], "the desk is locked");
        // The refused one again, with its number.
        send(&mut client, slow(4, json!({})));
        let r = reply(&mut client);
        assert_eq!((&r["ok"], r.get("skipped")), (&json!(true), None), "{r}");
        drop(client);
        run.join().unwrap();
    }

    /// A push channel's looks over a quiet minute make no state for an engine that says what
    /// its caller sees; a moved version is sent at the next look, a changed role within a
    /// second. An engine that doesn't say is looked at each second.
    #[test]
    fn a_quiet_channel_makes_no_state() {
        let e = Counted::new(Some("admin"), false);
        let who = Who::host("");
        let mut sent = StateSent::default();
        let mut now = Instant::now();
        let mut look = |ms: u64| {
            now += Duration::from_millis(ms);
            sent.next(&e, &who, now)
        };
        let made = || e.made.swap(0, Ordering::Relaxed);
        assert!(look(0).unwrap().contains("admin"));
        assert_eq!(made(), 1);
        assert!((0..1200).all(|_| look(50).is_none()));
        assert_eq!(made(), 0);
        e.version.store(2, Ordering::Relaxed);
        assert!(look(50).unwrap().contains("\"thing\":2"));
        *e.role.lock_ok() = Some("viewer".into());
        let n = (1..=20).find(|_| look(50).is_some());
        assert!(n.is_some(), "a changed role within a second");
        made();
        *e.role.lock_ok() = None;
        assert!((0..20).any(|_| look(50).is_some()));
        made();
        assert!((0..1200).all(|_| look(50).is_none()));
        assert!((59..=61).contains(&made()));
    }
}
