//! The APIs' push channel (IDN as a server and libraries; the UI in the host program): one
//! WebSocket a client, `GET /api/v1/events`, in place of polling. The server sends JSON
//! messages as things change (`{"type": "state", "version": …, "state": …}`, meters once
//! the client asks for them, alerts); the client sends commands
//! (`{"id": 1, "cmd": "cut", "body": {…}, "seq": 5}`) and gets a reply for each
//! (`{"type": "reply", "id": 1, "ok": true, "result": {…}}`), in the order it sent them.
//!
//! Per-control sequence numbers: a change may name its control and carry a number that
//! only grows for it (`"control": "ch1.fader", "seq": 57`); one older than the last applied
//! for that control (a late arrival) is answered `"skipped": true` and not applied
//! ([`Sequencer`]: per WebSocket; over HTTP the headers `X-IDN-Client`, `X-IDN-Control`,
//! `X-IDN-Seq`, per client).

use super::{Code, Refusal, WebSocket};
use serde_json::{Value, json};
use std::time::Duration;
use tungstenite::Message;

/// How often a connection looks for something to send (its read waits this long).
pub const TICK: Duration = Duration::from_millis(50);

/// A ping this often, on its own clock whatever else is sent: a client that only
/// listens has something to answer, so it need send nothing but its pongs.
pub const PING_EVERY: Duration = Duration::from_secs(15);
/// No frame from the client for this long (a pong counts) ends the channel (a tablet
/// that slept kept its connection, and a thread, for good): three pings unanswered.
pub const QUIET_LIMIT: Duration = Duration::from_secs(45);
/// A channel that looks again this long after it last looked was itself not running (its
/// process stopped and continued, as a debugger or a paused machine does, or starved): it
/// can't have heard its client meanwhile, so the client gets a whole [`QUIET_LIMIT`] again
/// from then, and a ping at once. (A channel looks every [`TICK`]; shorter gaps can't make
/// a client that answers its pings look quiet.)
pub const STALL: Duration = Duration::from_secs(5);

/// How a channel makes sure its client is still there: a ping every `ping_every`, and
/// the channel ended when nothing came back for `quiet_limit` while it was running (a gap
/// of `stall` or more in its own looking starts both afresh).
#[derive(Debug, Clone, Copy)]
struct Keepalive {
    ping_every: Duration,
    quiet_limit: Duration,
    stall: Duration,
}

impl Keepalive {
    const DEFAULT: Keepalive = Keepalive {
        ping_every: PING_EVERY,
        quiet_limit: QUIET_LIMIT,
        stall: STALL,
    };
}

/// A channel's keepalive deadlines, judged at the `now` each call is given: when the
/// client was last heard, when it was last pinged, when the channel last looked.
#[derive(Debug, Clone, Copy)]
struct Deadlines {
    keep: Keepalive,
    heard: std::time::Instant,
    pinged: std::time::Instant,
    looked: std::time::Instant,
    /// A ping owed at once (after a stall).
    ping_now: bool,
}

/// What a channel's look finds is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Due {
    Nothing,
    Ping,
    /// Nothing heard for the quiet limit: the channel ends.
    Quiet,
}

impl Deadlines {
    fn new(keep: Keepalive, now: std::time::Instant) -> Deadlines {
        Deadlines {
            keep,
            heard: now,
            pinged: now,
            looked: now,
            ping_now: false,
        }
    }

    /// A frame came from the client.
    fn heard(&mut self, now: std::time::Instant) {
        self.heard = now;
    }

    /// The channel looks (once a round, after its read). A look that comes a stall or
    /// more after the one before: this end was not running, so the client is given the
    /// whole quiet limit again from now and pinged at once (judging it by time this end
    /// was asleep dropped healthy clients after a pause).
    fn look(&mut self, now: std::time::Instant) -> Due {
        if now.saturating_duration_since(self.looked) >= self.keep.stall {
            self.heard = now;
            self.ping_now = true;
        }
        self.looked = now;
        if now.saturating_duration_since(self.heard) >= self.keep.quiet_limit {
            return Due::Quiet;
        }
        if self.ping_now || now.saturating_duration_since(self.pinged) >= self.keep.ping_every {
            return Due::Ping;
        }
        Due::Nothing
    }

    /// The ping went.
    fn pinged(&mut self, now: std::time::Instant) {
        self.pinged = now;
        self.ping_now = false;
    }
}

/// What a channel's `next` gives: messages to send, and whether to end it after them (a
/// session that ended).
pub struct Next {
    pub send: Vec<String>,
    pub end: bool,
}

impl From<Vec<String>> for Next {
    fn from(send: Vec<String>) -> Self {
        Next { send, end: false }
    }
}

/// Runs one client's channel until it closes, a send fails, it goes quiet past
/// [`QUIET_LIMIT`] (time this end itself wasn't running not counted against it: [`STALL`])
/// or `next` says to end: each tick `next` gives what to send now (each a
/// JSON text); each message the client sends goes to `on_message`, whose answer (when there
/// is one) is sent back at once. A message that isn't JSON, or a binary one, is answered
/// with an error. The server pings every [`PING_EVERY`] however much else it sends.
pub fn run(
    ws: WebSocket,
    next: impl FnMut() -> Next,
    mut on_message: impl FnMut(Value) -> Option<Value>,
) {
    run_kept(ws, Keepalive::DEFAULT, 1, next, |more| {
        let mut replies = Vec::new();
        while let Some(v) = more() {
            replies.push(on_message(v));
        }
        replies
    });
}

/// [`run`] for messages that may be done together: `on_messages` is given what fetches the
/// next of those that are here already (`None`: no more now, or `most` of them, or a
/// [`TICK`] has gone by) and gives the answer to each, in order; they are sent once all are
/// done.
pub fn run_together(
    ws: WebSocket,
    most: usize,
    next: impl FnMut() -> Next,
    on_messages: impl FnMut(&mut dyn FnMut() -> Option<Value>) -> Vec<Option<Value>>,
) {
    run_kept(ws, Keepalive::DEFAULT, most, next, on_messages);
}

/// What reading a channel gave.
type Read = Result<Message, tungstenite::Error>;

/// The text messages a client has sent by now, fetched one by one for a channel to do them
/// together.
struct Here<'a> {
    ws: &'a mut WebSocket,
    /// The first of them, already read.
    first: Option<Message>,
    since: std::time::Instant,
    /// How many more may be fetched.
    room: usize,
    /// Reads don't wait now: to be set right after ([`Here::end`]).
    at_once: bool,
    /// What came that isn't one of them: for the channel's next round.
    held: Option<Read>,
    /// For each fetched, in order: `None`, or the error a text that isn't JSON is answered
    /// with (it isn't given out).
    bad: Vec<Option<Value>>,
}

impl Here<'_> {
    fn fetch(&mut self) -> Option<Value> {
        loop {
            let text = match self.first.take() {
                Some(m) => m,
                None => self.read()?,
            };
            self.room = self.room.saturating_sub(1);
            let Message::Text(t) = text else {
                return None;
            };
            match serde_json::from_str::<Value>(t.as_str()) {
                Ok(v) => {
                    self.bad.push(None);
                    return Some(v);
                }
                Err(e) => self.bad.push(Some(
                    json!({"type": "error", "error": format!("bad JSON: {e}"),
                    "code": Code::BadRequest}),
                )),
            }
        }
    }

    /// One more text message, if it is here.
    fn read(&mut self) -> Option<Message> {
        if self.room == 0 || self.held.is_some() || self.since.elapsed() >= TICK {
            return None;
        }
        if !self.at_once {
            self.at_once = true;
            if let Err(e) = self.ws.get_mut().set_waiting(false) {
                self.held = Some(Err(tungstenite::Error::Io(e)));
                return None;
            }
        }
        match self.ws.read() {
            Ok(m @ Message::Text(_)) => return Some(m),
            // (Nothing more now.)
            Err(tungstenite::Error::Io(e)) if nothing_now(&e) => {}
            other => self.held = Some(other),
        }
        None
    }

    /// Reads wait again. What came last that wasn't fetched, and the errors to answer.
    fn end(self) -> std::io::Result<(Option<Read>, Vec<Option<Value>>)> {
        if self.at_once {
            self.ws.get_mut().set_waiting(true)?;
        }
        Ok((self.held, self.bad))
    }
}

/// A read that found nothing (its timeout; or cut short by the process being stopped and
/// continued: on Linux a socket read with a timeout then fails with EINTR, and a healthy
/// client was dropped).
fn nothing_now(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{Interrupted, TimedOut, WouldBlock};
    matches!(e.kind(), WouldBlock | TimedOut | Interrupted)
}

/// [`run_together`] with its ping and quiet times.
fn run_kept(
    mut ws: WebSocket,
    keep: Keepalive,
    most: usize,
    mut next: impl FnMut() -> Next,
    mut on_messages: impl FnMut(&mut dyn FnMut() -> Option<Value>) -> Vec<Option<Value>>,
) {
    use std::time::Instant;
    // (The pings on a clock of their own: a desk that sends often still pings, or a
    // client that only listens would have nothing to answer and be ended as quiet.)
    let mut deadlines = Deadlines::new(keep, Instant::now());
    let mut held = None;
    loop {
        let got = held.take().unwrap_or_else(|| ws.read());
        if got.is_ok() {
            deadlines.heard(Instant::now());
        }
        match got {
            Ok(first @ Message::Text(_)) => {
                let mut here = Here {
                    ws: &mut ws,
                    first: Some(first),
                    since: Instant::now(),
                    room: most,
                    at_once: false,
                    held: None,
                    bad: Vec::new(),
                };
                let mut done = on_messages(&mut || here.fetch()).into_iter();
                let Ok((after, bad)) = here.end() else {
                    return;
                };
                held = after;
                for error in bad {
                    if let Some(r) = error.or_else(|| done.next().flatten())
                        && ws.send(Message::text(r.to_string())).is_err()
                    {
                        return;
                    }
                }
                deadlines.heard(Instant::now());
            }
            Ok(Message::Binary(_)) => {
                let e = json!({"type": "error", "error": "JSON text messages only",
                    "code": Code::BadRequest});
                if ws.send(Message::text(e.to_string())).is_err() {
                    return;
                }
            }
            Ok(Message::Close(_)) => {
                let _ = ws.close(None);
                let _ = ws.flush();
                return;
            }
            Ok(_) => {}
            // (Nothing this tick.)
            Err(tungstenite::Error::Io(e)) if nothing_now(&e) => {}
            Err(_) => return,
        }
        let due = deadlines.look(Instant::now());
        if due == Due::Quiet {
            let _ = ws.close(None);
            let _ = ws.flush();
            return;
        }
        let n = next();
        for m in n.send {
            if ws.send(Message::text(m)).is_err() {
                return;
            }
        }
        if n.end {
            let _ = ws.close(None);
            let _ = ws.flush();
            return;
        }
        if due == Due::Ping {
            if ws.send(Message::Ping(Default::default())).is_err() {
                return;
            }
            deadlines.pinged(Instant::now());
        }
    }
}

/// When a topic sent every so often is next due, on its own schedule: each due time the
/// one before plus the period (not "now" plus it), so a channel that looks more often
/// than its tick (each message from the client makes it look) sends no more, and one that
/// looks a little late sends no less: `every` gives `1 / every` messages a second however
/// the looks fall. Fallen behind by a whole period (a stall), it starts again from now.
#[derive(Debug, Default, Clone, Copy)]
pub struct Cadence {
    at: Option<std::time::Instant>,
}

impl Cadence {
    /// Whether the topic is due at `now` (the first look: at once); if so, it is sent and
    /// the next due time set.
    pub fn due(&mut self, every: Duration, now: std::time::Instant) -> bool {
        let Some(at) = self.at else {
            self.at = Some(now);
            return true;
        };
        let next = at + every;
        if now < next {
            return false;
        }
        self.at = Some(if now >= next + every { now } else { next });
        true
    }
}

/// The reply to a message that isn't a command (no `cmd`), so a client waiting on its id
/// isn't left waiting.
pub fn not_a_command(v: &Value) -> Value {
    let no = Code::BadRequest.why("not a command: {\"id\", \"cmd\", \"body\"}");
    reply(v["id"].clone(), Err(no))
}

/// The last sequence number applied per control (one client's, or per client over HTTP):
/// a change older than it is skipped. A control not changed for [`SEQ_IDLE`] is forgotten
/// (a client started again counts from 1). Bounded: the oldest controls
/// forgotten past 4096.
#[derive(Debug, Default)]
pub struct Sequencer {
    /// Per control: the last number taken, when, and the one before (given back by
    /// [`Sequencer::revert`]).
    last: std::collections::HashMap<String, (u64, std::time::Instant, Option<u64>)>,
}

/// How long a control's last number counts (late arrivals come within milliseconds).
pub const SEQ_IDLE: Duration = Duration::from_secs(30);

impl Sequencer {
    /// Whether the change to `control` numbered `seq` is to be applied (newer than the last
    /// applied, or the control idle); it is then the last.
    pub fn fresh(&mut self, control: &str, seq: u64) -> bool {
        let now = std::time::Instant::now();
        let before = self
            .last
            .get(control)
            .filter(|(_, at, _)| now.duration_since(*at) < SEQ_IDLE)
            .map(|(n, _, _)| *n);
        if before.is_some_and(|last| seq <= last) {
            return false;
        }
        if self.last.len() >= 4096
            && !self.last.contains_key(control)
            && let Some(oldest) = self
                .last
                .iter()
                .min_by_key(|(_, (_, at, _))| *at)
                .map(|(k, _)| k.clone())
        {
            self.last.remove(&oldest);
        }
        self.last.insert(control.to_owned(), (seq, now, before));
        true
    }

    /// The last [`fresh`](Self::fresh) for `control` undone: a change refused (the desk
    /// locked, a bad body) doesn't use up its number.
    pub fn revert(&mut self, control: &str) {
        let prev = self.last.get(control).map(|(_, _, p)| *p);
        match prev {
            Some(Some(p)) => {
                if let Some(e) = self.last.get_mut(control) {
                    *e = (p, e.1, None);
                }
            }
            Some(None) => {
                self.last.remove(control);
            }
            None => {}
        }
    }

    /// The number applied for `control` before its last one.
    pub fn before(&self, control: &str) -> Option<u64> {
        self.last.get(control).and_then(|(_, _, before)| *before)
    }

    /// `seq` of `control` given back, though others may have come after it: a change that was
    /// taken and is not in force after all. `before`: the number applied before it
    /// ([`before`](Self::before), asked when it was taken). With a later one applied it stays
    /// used: an older value never follows a newer one. (Several: the last one first.)
    pub fn give_back(&mut self, control: &str, seq: u64, before: Option<u64>) {
        let Some(e) = self.last.get_mut(control).filter(|e| e.0 == seq) else {
            return;
        };
        match before {
            Some(n) => *e = (n, e.1, None),
            None => {
                self.last.remove(control);
            }
        }
    }

    /// A message's control and number, when it names both.
    pub fn of(v: &Value) -> Option<(String, u64)> {
        Some((v["control"].as_str()?.to_owned(), v["seq"].as_u64()?))
    }

    /// An HTTP request's (`X-IDN-Client`, `X-IDN-Control`, `X-IDN-Seq`): the key (client
    /// and control) and the number.
    pub fn of_request(r: &super::Request) -> Option<(String, u64)> {
        Some((
            format!(
                "{}\u{1f}{}",
                r.header("x-idn-client")?,
                r.header("x-idn-control")?
            ),
            r.header("x-idn-seq")?.parse().ok()?,
        ))
    }
}

/// The reply to a change skipped as older than one already applied.
pub fn skipped(id: Value) -> Value {
    with_id(json!({"type": "reply", "ok": true, "skipped": true}), id)
}

/// A reply with the message's `id`, left out when the message had none (`"id": null`
/// before).
fn with_id(mut reply: Value, id: Value) -> Value {
    if !id.is_null()
        && let Some(o) = reply.as_object_mut()
    {
        o.insert("id".into(), id);
    }
    reply
}

/// A command message's parts (`{"id", "cmd", "body", "seq"}`): the command, its body
/// (`{}` when none) and its id (echoed in the reply).
pub fn command_of(v: &Value) -> Option<(String, Value, Value)> {
    let cmd = v["cmd"].as_str()?.to_owned();
    let body = if v["body"].is_null() {
        json!({})
    } else {
        v["body"].clone()
    };
    Some((cmd, body, v["id"].clone()))
}

/// The reply to command `id`: `ok` and what the command answered (`result`: as the HTTP
/// API's reply holds it beside `ok`; apart here, so a command's own `id` doesn't meet the
/// message's), or its error and that error's code.
pub fn reply(id: Value, r: Result<Value, Refusal>) -> Value {
    match r {
        Ok(result) => with_id(json!({"type": "reply", "ok": true, "result": result}), id),
        Err(e) => with_id(
            json!({"type": "reply", "ok": false, "error": e.text, "code": e.code}),
            id,
        ),
    }
}

/// A topic a channel pushes ([`run_as_requests_awaiting`]): its name, the GET whose answer it is,
/// how often it is looked at, and whether it is sent without being asked for.
#[derive(Debug, Clone, Copy)]
pub struct Topic {
    pub name: &'static str,
    pub path: &'static str,
    pub every: Duration,
    pub always: bool,
}

/// A channel whose every message is answered as the same request over HTTP would be, in
/// the session `base` (the WebSocket's request) carried: `handle` is the API's own handler,
/// so its logins, roles and audit apply.
/// - Pushed: each topic's GET when its answer changed (`{"type": name, name: answer}`);
///   `always` ones from the start, the others after `{"subscribe": [names]}` (until
///   `{"unsubscribe": [names]}`). An answer that isn't 2xx (the session ended) is said as
///   `{"type": "error"}`.
/// - Commands `{"id", "cmd", "body"}`: `POST /api/v1/<cmd>` with that body (and `with`'s
///   headers: the API's change header), replied `{"type": "reply", "id", "ok", …}`.
/// - `{"token": "idn1…"}` (a site-signed token, idn-site-manager.md §SM.3.5): the requests carry
///   it from then on (`Authorization: Bearer`), so the API checks it as over HTTP.
///
/// With `awaiting`, nothing is pushed or done until the client's
/// first message gives its token (`{"token": …}`; a browser can't set a WebSocket's
/// headers), and the channel ends if none comes within
/// [`TOKEN_WAIT`](super::auth::TOKEN_WAIT).
pub fn run_as_requests_awaiting(
    ws: WebSocket,
    base: &super::Request,
    with: &[(&str, &str)],
    topics: &[Topic],
    awaiting: bool,
    handle: impl Fn(super::Request) -> super::Response,
) {
    run_as_requests_with(ws, base, with, topics, awaiting, None, handle)
}

/// [`run_as_requests_awaiting`], also sending the typed events of `feed` as they come
/// (`{"type": "event", …}`, idn-node.md §N.41; those after the channel opened). A command
/// refused (403) gets a `denied` event on this channel beside its reply.
pub fn run_as_requests_with(
    ws: WebSocket,
    base: &super::Request,
    with: &[(&str, &str)],
    topics: &[Topic],
    awaiting: bool,
    feed: Option<&super::problems::Events>,
    handle: impl Fn(super::Request) -> super::Response,
) {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::time::Instant;
    let opened = Instant::now();
    // A token given in a message: carried by every request from then on.
    let token: RefCell<Option<String>> = RefCell::new(None);
    let like = |method: &str, path: &str, body: Vec<u8>| {
        let mut headers = base.headers.clone();
        if let Some(t) = token.borrow().as_ref() {
            headers.insert("authorization".into(), format!("Bearer {t}"));
        }
        // Not an upgrade any more; a body of this length.
        headers.retain(|k, _| {
            !matches!(
                k.as_str(),
                "upgrade" | "connection" | "content-length" | "origin"
            ) && !k.starts_with("sec-websocket")
        });
        for (k, v) in with {
            headers.insert(k.to_ascii_lowercase(), (*v).to_owned());
        }
        super::Request {
            method: method.into(),
            path: path.into(),
            query: String::new(),
            headers,
            body,
            peer: base.peer,
            tls: base.tls,
        }
    };
    let wanted = RefCell::new(
        topics
            .iter()
            .map(|t| (t.name, t.always))
            .collect::<BTreeMap<_, _>>(),
    );
    let last: RefCell<BTreeMap<&str, (Instant, Vec<u8>)>> = RefCell::default();
    let mut seq = Sequencer::default();
    let ev_seen = std::cell::Cell::new(feed.map_or(0, |f| f.seq()));
    // A refused command's `denied` event, sent after its reply.
    let denied: RefCell<Vec<String>> = RefCell::default();
    run(
        ws,
        || {
            let mut out = Vec::new();
            let mut end = false;
            if awaiting && token.borrow().is_none() {
                return Next {
                    send: out,
                    end: opened.elapsed() >= super::auth::TOKEN_WAIT,
                };
            }
            for t in topics {
                if !wanted.borrow().get(t.name).copied().unwrap_or(false)
                    || last
                        .borrow()
                        .get(t.name)
                        .is_some_and(|(at, _)| at.elapsed() < t.every)
                {
                    continue;
                }
                let resp = handle(like("GET", t.path, Vec::new()));
                let before = last
                    .borrow_mut()
                    .insert(t.name, (Instant::now(), resp.body.clone()));
                if before.is_some_and(|(_, b)| b == resp.body) {
                    continue;
                }
                if !resp.status.starts_with('2') {
                    let no = super::refusal_of(&resp);
                    out.push(
                        json!({"type": "error", "topic": t.name, "error": no.text,
                            "code": no.code})
                        .to_string(),
                    );
                    // The session ended (logged out, expired, the password changed): the
                    // channel ends too; the client opens it again after a
                    // login. A 403 is "logged in, not allowed this" (idn-site-manager.md §SM.3.7): that topic's
                    // error only, the channel kept (its client would reopen it in a loop).
                    end |= resp.status.starts_with("401");
                    continue;
                }
                let mut m = json!({"type": t.name});
                m[t.name] = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
                out.push(m.to_string());
            }
            if let Some(f) = feed {
                let mut seen = ev_seen.get();
                out.extend(f.pushed(&mut seen));
                ev_seen.set(seen);
            }
            out.append(&mut denied.borrow_mut());
            Next { send: out, end }
        },
        |v| {
            if let Some(t) = v.get("token").and_then(Value::as_str) {
                let before = token.replace(Some(t.trim().to_owned()));
                // Tried on the first topic before saying it's taken (an
                // expired or wrong token was "ok", and the channel died at the first push).
                // With no topic to try it on, it isn't taken either: "ok" would be unchecked.
                let Some(topic) = topics.first() else {
                    *token.borrow_mut() = before;
                    return Some(json!({
                        "type": "token",
                        "ok": false,
                        "error": "this channel has nothing to check a token by",
                        "code": Code::NotSignedIn,
                    }));
                };
                let r = handle(like("GET", topic.path, Vec::new()));
                if r.status.starts_with("401") {
                    *token.borrow_mut() = before;
                    let mut no = super::refusal_of(&r);
                    if no.text.is_empty() {
                        no.text = "the token wasn't taken".into();
                    }
                    return Some(json!({"type": "token", "ok": false, "error": no.text,
                        "code": no.code}));
                }
                // Every topic sent again, as this caller now sees it.
                last.borrow_mut().clear();
                return Some(json!({"type": "token", "ok": true}));
            }
            if awaiting && token.borrow().is_none() {
                let no = Code::NotSignedIn.why("not logged in: send {\"token\": …} first");
                return Some(reply(v["id"].clone(), Err(no)));
            }
            for (k, on) in [("subscribe", true), ("unsubscribe", false)] {
                if let Some(l) = v[k].as_array() {
                    for name in l.iter().filter_map(Value::as_str) {
                        if let Some(x) = wanted.borrow_mut().get_mut(name) {
                            *x = on;
                        }
                        // Asked again: sent at once.
                        last.borrow_mut().remove(name);
                    }
                    return Some(json!({"type": k, "ok": true}));
                }
            }
            let Some((cmd, body, id)) = command_of(&v) else {
                return Some(not_a_command(&v));
            };
            let numbered = Sequencer::of(&v);
            if let Some((c, n)) = &numbered
                && !seq.fresh(c, *n)
            {
                return Some(skipped(id));
            }
            let resp = handle(like(
                "POST",
                &format!("/api/v1/{cmd}"),
                body.to_string().into_bytes(),
            ));
            let answer: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
            let r = if resp.status.starts_with('2') {
                Ok(answer)
            } else {
                if let Some((c, _)) = &numbered {
                    seq.revert(c);
                }
                let e = super::refusal_of(&resp);
                if resp.status.starts_with("403") {
                    denied.borrow_mut().push(super::problems::denied(&cmd, &e));
                }
                Err(e)
            };
            Some(reply(id, r))
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reply echoes the message's id, and has none when the message had none.
    #[test]
    fn replies_echo_an_id_only_when_given() {
        assert_eq!(
            reply(json!(3), Ok(json!({}))),
            json!({"type": "reply", "id": 3, "ok": true, "result": {}})
        );
        assert_eq!(
            reply(Value::Null, Err(Code::NotFound.why("no preset"))),
            json!({"type": "reply", "ok": false, "error": "no preset", "code": "not_found"})
        );
        assert_eq!(
            skipped(Value::Null),
            json!({"type": "reply", "ok": true, "skipped": true})
        );
        assert_eq!(not_a_command(&json!({"id": "a"}))["id"], "a");
        assert!(not_a_command(&json!({})).get("id").is_none());
        assert_eq!(not_a_command(&json!({}))["code"], "bad_request");
    }

    /// A topic looked at far more often than its period (a client sending every 15 ms) is
    /// sent once a period; looked at late, not less; after a stall, not in a burst.
    #[test]
    fn cadence_keeps_its_rate() {
        use std::time::Instant;
        let every = Duration::from_millis(100);
        let t0 = Instant::now();
        let mut c = Cadence::default();
        // Looked at every 15 ms for 10 s: 100 sends (the first at once).
        let n = (0..=666u64)
            .filter(|i| c.due(every, t0 + Duration::from_millis(15 * *i)))
            .count();
        assert!((100..=101).contains(&n), "{n}");
        // Looked at every 52 ms (a tick and its lateness): still 10 a second.
        let mut c = Cadence::default();
        let n = (0..=192u64)
            .filter(|i| c.due(every, t0 + Duration::from_millis(52 * *i)))
            .count();
        assert!((99..=101).contains(&n), "{n}");
        // A stall of a second: one send, then the period again from there.
        let mut c = Cadence::default();
        assert!(c.due(every, t0));
        assert!(c.due(every, t0 + Duration::from_secs(1)));
        assert!(!c.due(every, t0 + Duration::from_millis(1050)));
        assert!(c.due(every, t0 + Duration::from_millis(1100)));
    }

    /// A channel's server end on a local connection, its client's end, and the server
    /// running it with `keep`, sending a message every tick.
    fn busy_channel(
        keep: Keepalive,
    ) -> (
        tungstenite::WebSocket<std::net::TcpStream>,
        std::thread::JoinHandle<()>,
    ) {
        use tungstenite::protocol::Role;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        server
            .set_read_timeout(Some(Duration::from_millis(10)))
            .unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let io: Box<dyn crate::Duplex> = Box::new(server);
        let ws = tungstenite::WebSocket::from_raw_socket(io, Role::Server, None);
        let run = std::thread::spawn(move || {
            run_kept(
                ws,
                keep,
                1,
                || vec![json!({"type": "state"}).to_string()].into(),
                |more| {
                    while more().is_some() {}
                    Vec::new()
                },
            );
        });
        let client = tungstenite::WebSocket::from_raw_socket(client, Role::Client, None);
        (client, run)
    }

    /// The messages a client has sent by the time its channel looks are given out together,
    /// up to a number, and answered in order, one that isn't JSON in its place.
    #[test]
    fn messages_that_are_here_already_are_done_together() {
        use tungstenite::protocol::Role;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        server.set_read_timeout(Some(TICK)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut client = tungstenite::WebSocket::from_raw_socket(client, Role::Client, None);
        for id in 0..6 {
            client
                .send(Message::text(json!({"id": id}).to_string()))
                .unwrap();
            if id == 1 {
                client.send(Message::text("{")).unwrap();
            }
        }
        let io: Box<dyn crate::Duplex> = Box::new(server);
        let ws = tungstenite::WebSocket::from_raw_socket(io, Role::Server, None);
        let run = std::thread::spawn(move || {
            let mut groups = Vec::new();
            run_together(
                ws,
                5,
                || Vec::new().into(),
                |more| {
                    let mut replies = Vec::new();
                    while let Some(v) = more() {
                        replies.push(Some(reply(v["id"].clone(), Ok(json!({})))));
                    }
                    groups.push(replies.len());
                    replies
                },
            );
            groups
        });
        let mut ids = Vec::new();
        while ids.len() < 7 {
            if let Message::Text(t) = client.read().unwrap() {
                let v: Value = serde_json::from_str(t.as_str()).unwrap();
                ids.push(v["id"].as_i64());
            }
        }
        assert_eq!(
            ids,
            [Some(0), Some(1), None, Some(2), Some(3), Some(4), Some(5)]
        );
        drop(client);
        let groups = run.join().unwrap();
        assert_eq!(groups.iter().sum::<usize>(), 6);
        assert!(
            groups[0] > 1 && groups.iter().all(|n| *n <= 5),
            "{groups:?}"
        );
    }

    /// A busy channel (a message every tick) still pings on its own clock: a client that
    /// only listens, answering the pings, stays connected well past the quiet limit; one
    /// that answers nothing is let go.
    #[test]
    fn a_client_that_only_listens_stays_connected() {
        use std::time::Instant;
        let keep = Keepalive {
            ping_every: Duration::from_millis(100),
            quiet_limit: Duration::from_millis(300),
            stall: Duration::from_secs(1),
        };
        let (mut client, run) = busy_channel(keep);
        let (start, mut pings, mut texts) = (Instant::now(), 0, 0);
        // (Each read sends the pong for a ping read before it.)
        while start.elapsed() < 5 * keep.quiet_limit {
            match client.read() {
                Ok(Message::Ping(_)) => pings += 1,
                Ok(Message::Text(_)) => texts += 1,
                Ok(m) => panic!("ended after {:?}: {m:?}", start.elapsed()),
                Err(e) => panic!("ended after {:?}: {e}", start.elapsed()),
            }
        }
        assert!(pings >= 10, "{pings} pings, {texts} messages");
        assert!(texts > pings, "{pings} pings, {texts} messages");
        drop(client);
        run.join().unwrap();

        // (Never read: no pong goes back.)
        let (client, run) = busy_channel(keep);
        let start = Instant::now();
        run.join().unwrap();
        let took = start.elapsed();
        assert!(took < 10 * keep.quiet_limit, "let go after {took:?}");
        drop(client);
    }

    /// Looks every `step` after `from` until `to`, sending each ping due (answered at once
    /// when `answers`): when the client was found quiet, if it was.
    fn looks(
        d: &mut Deadlines,
        t0: std::time::Instant,
        (from, to, step): (Duration, Duration, Duration),
        answers: bool,
    ) -> Option<Duration> {
        let mut t = from;
        while t < to {
            t += step;
            match d.look(t0 + t) {
                Due::Quiet => return Some(t),
                Due::Ping => {
                    d.pinged(t0 + t);
                    if answers {
                        d.heard(t0 + t);
                    }
                }
                Due::Nothing => {}
            }
        }
        None
    }

    /// Running, a client that answers its pings stays and one that doesn't is let go at
    /// the quiet limit; after a gap in the channel's own looking (its process stopped and
    /// continued) the client gets a ping at once and a whole limit again from then, however
    /// long the gap; a squeeze shorter than a stall changes nothing.
    #[test]
    fn a_pause_of_the_server_itself_doesnt_end_its_client() {
        let s = Duration::from_secs;
        let t0 = std::time::Instant::now();
        let fresh = || Deadlines::new(Keepalive::DEFAULT, t0);

        assert_eq!(looks(&mut fresh(), t0, (s(0), s(600), TICK), true), None);
        assert_eq!(
            looks(&mut fresh(), t0, (s(0), s(120), TICK), false),
            Some(QUIET_LIMIT)
        );

        // Nothing heard for 14 s (no ping due yet), then the server stopped.
        for pause in [STALL, s(40), s(60), s(3600)] {
            let mut d = fresh();
            assert_eq!(looks(&mut d, t0, (s(0), s(14), TICK), true), None);
            let woke = s(14) + pause;
            assert_eq!(d.look(t0 + woke), Due::Ping, "{pause:?}");
            d.pinged(t0 + woke);
            let mut silent = d;
            assert_eq!(
                looks(&mut d, t0, (woke, woke + s(600), TICK), true),
                None,
                "{pause:?}"
            );
            assert_eq!(
                looks(&mut silent, t0, (woke, woke + s(120), TICK), false),
                Some(woke + QUIET_LIMIT),
                "{pause:?}"
            );
        }

        // Looked at only every 5 s less a millisecond: a silent client still let go.
        let step = STALL - Duration::from_millis(1);
        let ended = looks(&mut fresh(), t0, (s(0), s(120), step), false).unwrap();
        assert!(
            ended >= QUIET_LIMIT && ended < QUIET_LIMIT + step,
            "{ended:?}"
        );
    }

    /// A change older than the last applied to its control is skipped; other controls are
    /// apart; numbers named in a message or in HTTP headers.
    #[test]
    fn late_changes_are_skipped_per_control() {
        let mut s = Sequencer::default();
        assert!(s.fresh("ch1.fader", 5));
        assert!(!s.fresh("ch1.fader", 4));
        assert!(!s.fresh("ch1.fader", 5));
        assert!(s.fresh("ch2.fader", 1));
        assert!(s.fresh("ch1.fader", 6));
        assert_eq!(
            Sequencer::of(&json!({"cmd": "channel", "control": "ch1.fader", "seq": 7})),
            Some(("ch1.fader".to_owned(), 7))
        );
        assert_eq!(Sequencer::of(&json!({"cmd": "channel"})), None);
        // Several given back, the last one first: all may be sent again, but not what was
        // applied before them.
        let taken = [7, 8].map(|n| {
            assert!(s.fresh("ch1.fader", n));
            (n, s.before("ch1.fader"))
        });
        for (n, before) in taken.into_iter().rev() {
            s.give_back("ch1.fader", n, before);
        }
        assert!(!s.fresh("ch1.fader", 6));
        assert!(s.fresh("ch1.fader", 7));
        // One before a later one that is applied stays used.
        let before = s.before("ch1.fader");
        assert!(s.fresh("ch1.fader", 8));
        s.give_back("ch1.fader", 7, before);
        assert!(!s.fresh("ch1.fader", 7));
        // The first of a control.
        assert!(s.fresh("ch3.fader", 9));
        let before = s.before("ch3.fader");
        s.give_back("ch3.fader", 9, before);
        assert!(s.fresh("ch3.fader", 9));
        // Bounded.
        for k in 0..5000 {
            s.fresh(&format!("c{k}"), 1);
        }
        assert!(s.last.len() <= 4096);
    }
}
