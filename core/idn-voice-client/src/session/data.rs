//! App data in the session: the app's requests to the site's program waiting for their
//! answers, and what the program pushes. At most once: a request is handed to the
//! connection it was made on and to no other, and ends with it; a push is acknowledged once
//! the app has had it, and one that comes again (the server didn't hear that) is dropped.

use super::state::Shared;
use crate::LockOk as _;
use crate::data::{Acks, DataAnswer, Had, Joiner, Payload, ToSend, id_ok, join, topic_ok};
use crate::event::Event;
use crate::framing::MAX_FRAME;
use idn_common::code::{Code, Refusal};
use idn_voice_audio::hello as H;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::hash::{BuildHasher as _, Hasher as _, RandomState};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// What is told of a request's end.
pub(crate) type Done = Box<dyn FnOnce(Result<DataAnswer, Refusal>) + Send>;

/// Where a connection takes app data.
pub(crate) struct DataLink {
    pub out: mpsc::Sender<ToSend>,
    acks: Arc<Acks>,
    /// The longest message it takes, bytes (a frame of IDN's link; the WebSocket's pieces
    /// have none).
    most: usize,
}

impl DataLink {
    pub fn new(out: mpsc::Sender<ToSend>, acks: Arc<Acks>, quic: bool) -> DataLink {
        // (A frame's length counts its kind byte.)
        let most = if quic { MAX_FRAME - 1 } else { usize::MAX };
        DataLink { out, acks, most }
    }
}

/// The site's limits until told others, bytes: a payload at most, and the longest message
/// that goes whole on a WebSocket.
const LIMITS: (usize, usize) = (
    H::DATA_MAX_BYTES.default as usize,
    H::DATA_PIECE_BYTES.default as usize,
);

/// A request's id: the library's own a number, the app's a text (echoed as it was sent).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Id {
    Made(u64),
    Given(String),
}

impl Id {
    fn read(v: &Value) -> Option<Id> {
        v.as_u64()
            .map(Id::Made)
            .or_else(|| v.as_str().map(|s| Id::Given(s.to_owned())))
    }

    fn json(&self) -> Value {
        match self {
            Id::Made(n) => json!(n),
            Id::Given(s) => json!(s),
        }
    }
}

/// A request not answered yet.
struct Pending {
    /// Which request it is: an id may be used again once its request has ended.
    serial: u64,
    done: Done,
    timer: tokio::task::AbortHandle,
}

/// The session's app data.
pub(crate) struct AppData {
    /// On at this site (`features.data`; not told: on).
    on: bool,
    /// As [`LIMITS`], from `hello`'s `link`.
    limits: (usize, usize),
    /// The connection's; none while connecting.
    link: Option<DataLink>,
    waiting: HashMap<Id, Pending>,
    joiner: Joiner,
    /// The pushes the app has had.
    had: Had,
    /// The last request's number, the id of one the app gave none. It begins anywhere below
    /// 2^52 each time the app starts (so the program never takes a new request for an older
    /// one tried again), and stays a whole number in any JSON reader.
    serial: u64,
}

impl Default for AppData {
    fn default() -> AppData {
        AppData {
            on: true,
            limits: LIMITS,
            link: None,
            waiting: HashMap::new(),
            joiner: Joiner::default(),
            had: Had::default(),
            serial: RandomState::new().build_hasher().finish() >> 12,
        }
    }
}

impl AppData {
    /// Hands a request to the connection: its id, number and length, or why not.
    fn send(
        &mut self,
        topic: &str,
        payload: &str,
        id: Option<&str>,
    ) -> Result<(Id, u64, usize), Refusal> {
        if !topic_ok(topic) {
            return Err(Code::BadRequest.why("a topic is 1 to 64 of A-Z a-z 0-9 . _ / -"));
        }
        if id.is_some_and(|i| !id_ok(i)) {
            return Err(Code::BadRequest.why("an id is a text of 1 to 64 bytes"));
        }
        let serial = self.serial + 1;
        let id = id.map_or(Id::Made(serial), |i| Id::Given(i.to_owned()));
        if self.waiting.contains_key(&id) {
            return Err(Code::BadRequest.why("a request with this id is still waiting"));
        }
        let Some(link) = &self.link else {
            return Err(Code::MachineOffline.why("not connected"));
        };
        if !self.on {
            return Err(Code::TurnedOff.why("app data is switched off for this site"));
        }
        let too_large = || Code::TooLarge.why("the payload is too large");
        if payload.len() > self.limits.0 {
            return Err(too_large());
        }
        let message =
            json!({"t": "data", "id": id.json(), "topic": topic, "payload": payload}).to_string();
        let bytes = message.len();
        if bytes > link.most {
            return Err(too_large());
        }
        link.out
            .try_send((message, self.limits.1))
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => {
                    Code::TooMany.why("too many requests waiting to be sent")
                }
                mpsc::error::TrySendError::Closed(_) => link_lost(),
            })?;
        self.serial = serial;
        Ok((id, serial, bytes))
    }
}

fn link_lost() -> Refusal {
    Code::MachineOffline.why("link lost before the answer")
}

impl Shared {
    /// A request to the site's program ([`Client::request_data`](crate::Client::request_data)).
    /// `done` runs on the library's threads (`rt`'s), as events do, never inside this call.
    pub fn request_data(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        (topic, payload): (&str, &str),
        id: Option<&str>,
        timeout: Duration,
        done: Done,
    ) {
        let sh = self.clone();
        let mut d = self.data.lock_ok();
        match d.send(topic, payload, id) {
            Ok((id, serial, bytes)) => {
                // (Ahead of the next ping on the way: it is given time for them.)
                self.uplink.lock_ok().wrote(bytes, Instant::now());
                let key = id.clone();
                let timer = rt
                    .spawn(async move {
                        tokio::time::sleep(timeout).await;
                        let why = Code::Timeout.why("no answer in time");
                        sh.data_done(&key, Some(serial), Err(why));
                    })
                    .abort_handle();
                let p = Pending {
                    serial,
                    done,
                    timer,
                };
                d.waiting.insert(id, p);
            }
            Err(why) => {
                drop(d);
                rt.spawn(async move { sh.in_turn(|| done(Err(why))) });
            }
        }
    }

    /// The request waiting with this id (`serial`: that one only) ended so. One that isn't
    /// waiting any more (an answer after its time) is passed over.
    fn data_done(&self, id: &Id, serial: Option<u64>, r: Result<DataAnswer, Refusal>) {
        let p = {
            let mut d = self.data.lock_ok();
            match d.waiting.get(id) {
                Some(p) if serial.is_none_or(|s| s == p.serial) => d.waiting.remove(id),
                _ => None,
            }
        };
        if let Some(p) = p {
            p.timer.abort();
            self.in_turn(|| (p.done)(r));
        }
    }

    /// The connection changed (`None`: it went): what waited on the one before is lost,
    /// the unfinished pieces with it.
    pub(super) fn data_link(&self, link: Option<DataLink>) {
        let lost = {
            let mut d = self.data.lock_ok();
            d.link = link;
            d.joiner = Joiner::default();
            std::mem::take(&mut d.waiting)
        };
        for p in lost.into_values() {
            p.timer.abort();
            self.in_turn(|| (p.done)(Err(link_lost())));
        }
    }

    /// Whether app data is on, from `hello`'s `features` or a `features` message.
    pub(super) fn data_feature(&self, features: &Value) {
        self.data.lock_ok().on = features["data"].as_bool() != Some(false);
    }

    /// The site's limits from a `link` block: `hello`'s (one it leaves out has its default),
    /// or a later message's (one left out stays); each kept within the setting's range.
    pub(super) fn data_limits(&self, link: &Value, hello: bool) {
        let mut d = self.data.lock_ok();
        if hello {
            d.limits = LIMITS;
        }
        let get = |s: H::Setting| link[s.name].as_u64().map(|v| s.clamp(v) as usize);
        if let Some(v) = get(H::DATA_MAX_BYTES) {
            d.limits.0 = v;
        }
        if let Some(v) = get(H::DATA_PIECE_BYTES) {
            d.limits.1 = v;
        }
    }

    /// The stream of pushes a `hello` names (`first`: its connection's first).
    pub(super) fn data_stream(&self, token: Option<&str>, first: bool) {
        self.data.lock_ok().had.stream(token, first);
    }

    /// The stream of pushes the app is on, for the next connection to go on with.
    pub(super) fn data_from(&self) -> Option<String> {
        self.data.lock_ok().had.token().map(str::to_owned)
    }

    pub fn data_on(&self) -> bool {
        self.data.lock_ok().on
    }

    /// `data`, `data_answer` or `data_part` from the server.
    pub(super) fn on_data(&self, v: &Value) {
        let text = |v: &Value| v.as_str().map(str::to_owned);
        match v["t"].as_str() {
            Some("data_part") => {
                let whole = join(&mut self.data.lock_ok().joiner, v);
                // (Only app data comes in pieces, and no piece is itself in pieces.)
                if let Some(v) = whole.and_then(|w| serde_json::from_str::<Value>(&w).ok())
                    && v["t"] != "data_part"
                {
                    self.on_data(&v);
                }
            }
            Some("data_answer") => {
                if let (Some(id), Some(status)) = (Id::read(&v["id"]), text(&v["status"])) {
                    let payload = text(&v["payload"]).map(Payload::from);
                    self.data_done(&id, None, Ok(DataAnswer { status, payload }));
                }
            }
            Some("data") => {
                // (Numbered: one the server keeps until it is acknowledged.)
                let seq = v["seq"].as_u64();
                let fresh = seq.is_none_or(|n| self.data.lock_ok().had.fresh(n));
                if let (true, Some(topic), Some(payload)) =
                    (fresh, text(&v["topic"]), text(&v["payload"]))
                {
                    let payload = Payload::from(payload);
                    self.emit(Event::Data { topic, payload });
                }
                // (Closed meanwhile: the app may not have had it.)
                if let Some(n) = seq
                    && !self.closed.load(Ordering::SeqCst)
                    && let Some(link) = &self.data.lock_ok().link
                {
                    link.acks.add(n);
                }
            }
            _ => {}
        }
    }

    /// An `error` for a request (`what` "data", its `ref`). False: not one.
    pub(super) fn on_data_error(&self, v: &Value) -> bool {
        let (Some("data"), Some(id)) = (v["what"].as_str(), Id::read(&v["ref"])) else {
            return false;
        };
        let code = Code::sent(v["code"].as_str(), Code::Internal);
        let why = code.why(v["error"].as_str().unwrap_or("refused"));
        self.data_done(&id, None, Err(why));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use std::sync::Mutex;
    use tokio::sync::{oneshot, watch};

    type Answer = oneshot::Receiver<Result<DataAnswer, Refusal>>;
    type Events = Arc<Mutex<Vec<Event>>>;
    const LONG: Duration = Duration::from_secs(60);

    /// A session on a connection, and what it was handed. `link`: the `hello`'s.
    fn session(quic: bool, link: Value) -> (Arc<Shared>, mpsc::Receiver<ToSend>, Events) {
        let mut cfg =
            Config::from_json(r#"{"credential": "c", "urls": ["https://h/voice"]}"#).unwrap();
        cfg.check().unwrap();
        let events = Events::default();
        let seen = events.clone();
        let sh = Arc::new(Shared::new(
            cfg,
            Box::new(move |e| seen.lock_ok().push(e)),
            watch::channel(false).0,
        ));
        let (tx, rx) = mpsc::channel(crate::data::QUEUE);
        sh.data_link(Some(DataLink::new(tx, Arc::default(), quic)));
        sh.on_json(&json!({"t": "hello", "link": link}).to_string(), true);
        events.lock_ok().clear();
        (sh, rx, events)
    }

    fn ask(
        sh: &Arc<Shared>,
        topic: &str,
        payload: &str,
        id: Option<&str>,
        timeout: Duration,
    ) -> Answer {
        let (tx, rx) = oneshot::channel();
        let done: Done = Box::new(move |r| {
            let _ = tx.send(r);
        });
        let rt = tokio::runtime::Handle::current();
        sh.request_data(&rt, (topic, payload), id, timeout, done);
        rx
    }

    async fn code(a: Answer) -> Code {
        a.await.unwrap().unwrap_err().code
    }

    #[tokio::test]
    async fn answers_and_refusals_go_to_the_request_of_their_id() {
        let (sh, mut out, events) = session(false, json!({}));
        let first = ask(&sh, "orders", "1", None, LONG);
        let second = ask(&sh, "orders", "2", Some("7"), LONG);
        let third = ask(&sh, "orders", "3", None, LONG);
        let mut sent = Vec::new();
        for _ in 0..3 {
            let (m, piece) = out.recv().await.unwrap();
            assert_eq!(piece, 4_096);
            sent.push(serde_json::from_str::<Value>(&m).unwrap());
        }
        assert_eq!(sent[0]["t"], "data");
        assert_eq!(sent[0]["topic"], "orders");
        // The library's ids are numbers, the app's a text, whatever it looks like.
        assert!(sent[0]["id"].is_u64() && sent[2]["id"].is_u64());
        assert_ne!(sent[0]["id"], sent[2]["id"]);
        assert_eq!(sent[1]["id"], "7");
        // An id still waiting isn't taken again; once answered it is.
        let again = ask(&sh, "orders", "", Some("7"), LONG);
        assert_eq!(code(again).await, Code::BadRequest);
        let say = |v: Value| sh.on_json(&v.to_string(), false);
        say(
            json!({"t": "error", "what": "data", "error": "nobody listens",
                   "code": "not_running", "ref": sent[2]["id"]}),
        );
        say(json!({"t": "data_answer", "id": 7, "status": "other"}));
        say(json!({"t": "data_answer", "id": "7", "status": "ok", "payload": "two"}));
        say(json!({"t": "data_answer", "id": sent[0]["id"], "status": "no"}));
        let first = first.await.unwrap().unwrap();
        assert_eq!((first.status.as_str(), first.payload), ("no", None));
        let second = second.await.unwrap().unwrap();
        assert_eq!(second.status, "ok");
        assert_eq!(second.payload.unwrap().as_str(), "two");
        assert_eq!(code(third).await, Code::NotRunning);
        let _again = ask(&sh, "orders", "", Some("7"), LONG);
        assert!(out.recv().await.is_some());
        assert!(events.lock_ok().is_empty(), "answers are no events");
    }

    #[tokio::test]
    async fn a_request_ends_at_its_time_and_a_late_answer_is_passed_over() {
        let (sh, _out, events) = session(false, json!({}));
        let a = ask(&sh, "t", "", Some("x"), Duration::from_millis(20));
        assert_eq!(code(a).await, Code::Timeout);
        let late = json!({"t": "error", "what": "data", "code": "timeout", "ref": "x"});
        sh.on_json(&late.to_string(), false);
        assert!(events.lock_ok().is_empty());
    }

    #[tokio::test]
    async fn a_lost_link_ends_what_waits_and_nothing_is_sent_again() {
        let (sh, _out, _) = session(false, json!({}));
        let a = ask(&sh, "t", "", None, LONG);
        sh.data_link(None);
        assert_eq!(code(a).await, Code::MachineOffline);
        let away = ask(&sh, "t", "", None, LONG);
        assert_eq!(code(away).await, Code::MachineOffline);
        // The next connection gets nothing of either.
        let (tx, mut next) = mpsc::channel(4);
        sh.data_link(Some(DataLink::new(tx, Arc::default(), true)));
        assert!(next.try_recv().is_err());
        assert_eq!(sh.outbox.lock_ok().waiting(), 0);
    }

    #[tokio::test]
    async fn what_cannot_go_is_refused_here() {
        let (sh, mut out, _) = session(true, json!({"data_piece_bytes": 2_048}));
        let bad = ask(&sh, "a b", "", None, LONG);
        assert_eq!(code(bad).await, Code::BadRequest);
        let bad = ask(&sh, "t", "", Some(""), LONG);
        assert_eq!(code(bad).await, Code::BadRequest);
        // The limit is on the payload's bytes: the default, then what the site says.
        let most = "é".repeat(8_192);
        let _goes = ask(&sh, "t", &most, None, LONG);
        assert_eq!(out.recv().await.unwrap().1, 2_048);
        let more = ask(&sh, "t", &format!("{most}x"), None, LONG);
        assert_eq!(code(more).await, Code::TooLarge);
        let link = json!({"t": "link", "link": {"data_max_bytes": 32_768}});
        sh.on_json(&link.to_string(), false);
        let _goes = ask(&sh, "t", &format!("{most}x"), None, LONG);
        assert_eq!(out.recv().await.unwrap().1, 2_048, "left out: as it was");
        // Within the site's limit, but longer than a frame of the link once coded.
        let quotes = ask(&sh, "t", &"\"".repeat(32_768), None, LONG);
        assert_eq!(code(quotes).await, Code::TooLarge);
        assert!(sh.data_on(), "not told: on");
        sh.on_json(&json!({"t": "features", "data": false}).to_string(), false);
        assert!(!sh.data_on());
        let off = ask(&sh, "t", "", None, LONG);
        assert_eq!(code(off).await, Code::TurnedOff);
        assert!(out.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_push_is_an_event_whole_or_in_pieces() {
        let (sh, _out, events) = session(false, json!({}));
        let push = json!({"t": "data", "topic": "news", "payload": "grüße"}).to_string();
        sh.on_json(&push, false);
        let (a, b) = push.split_at(10);
        for (i, s) in [a, b].into_iter().enumerate() {
            let part = json!({"t": "data_part", "n": 0, "i": i, "of": 2, "s": s});
            sh.on_json(&part.to_string(), false);
        }
        let want = Event::Data {
            topic: "news".into(),
            payload: "grüße".to_owned().into(),
        };
        assert_eq!(*events.lock_ok(), [want.clone(), want]);
    }

    /// Each numbered push is an event once and acknowledged each time it comes; on the next
    /// connection too, which the stream's name is told. One without a number is neither held
    /// against another nor acknowledged.
    #[tokio::test]
    async fn a_push_that_comes_again_is_acknowledged_and_no_event() {
        let (sh, _out, events) = session(false, json!({}));
        let told = || -> Value {
            let m = sh.data.lock_ok().link.as_ref().unwrap().acks.take();
            serde_json::from_str(&m.unwrap()).unwrap()
        };
        let hello = |from: &str| {
            let v = json!({"t": "hello", "data_from": from, "link": {}});
            sh.on_json(&v.to_string(), true);
            events.lock_ok().clear();
        };
        let push = |seq: Value, payload: &str| {
            let v = json!({"t": "data", "seq": seq, "topic": "t", "payload": payload});
            sh.on_json(&v.to_string(), false);
        };
        let had = || -> Vec<String> {
            let all = std::mem::take(&mut *events.lock_ok());
            all.into_iter()
                .map(|e| match e {
                    Event::Data { payload, .. } => payload.into_string(),
                    e => panic!("{e:?}"),
                })
                .collect()
        };
        assert_eq!(sh.data_from(), None);
        hello("one");
        assert_eq!(sh.back().0.data_from.as_deref(), Some("one"));
        push(json!(1), "a");
        push(json!(2), "b");
        push(json!(1), "a");
        push(Value::Null, "plain");
        push(Value::Null, "plain");
        assert_eq!(had(), ["a", "b", "plain", "plain"]);
        assert_eq!(told(), json!({"t": "data_ack", "seq": [1, 2, 1]}));
        // The link lost with the last word on it: both come again, and one more.
        sh.data_link(None);
        push(json!(2), "b");
        let (tx, _next) = mpsc::channel(4);
        sh.data_link(Some(DataLink::new(tx, Arc::default(), true)));
        hello("one");
        for (n, p) in [(1, "a"), (2, "b"), (3, "c")] {
            push(json!(n), p);
        }
        assert_eq!(had(), ["c"]);
        assert_eq!(told(), json!({"t": "data_ack", "seq": [1, 2, 3]}));
        // Another stream (the server doesn't know the last one any more): from its start.
        hello("two");
        push(json!(1), "new");
        assert_eq!(had(), ["new"]);
    }
}
