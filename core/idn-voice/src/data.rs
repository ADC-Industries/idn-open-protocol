//! App data: small texts between the site's program and a person's session, on the
//! connection Voice already has. The program takes requests as a [`DataHost`]
//! ([`Voice::set_data_host`](crate::Voice::set_data_host)) and pushes with
//! [`Voice::send_data`](crate::Voice::send_data). Voice reads no payload, keeps none and
//! shows none: the `Debug` of these types gives sizes alone. At most once. A push is kept
//! for a client that acknowledges them until it has (`pushes.rs`), for `data_keep_s` at
//! most; nothing is kept for any other.
//!
//! Here too, what waits for one connection (`DataQueue`) and the pieces a long message
//! travels in on a WebSocket. The hub's side is in `hub/data.rs`.

use crate::model::Settings;
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_voice_audio::data::{Joined, Joiner, cut};
use idn_voice_audio::hello::DATA_MAX_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

/// Whose session it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataFrom {
    /// Who they are for good: a site user's name, `driver:ID`, `handset:ID`, `person:ID`; a
    /// program signed in with an API key at a Site Manager's endpoint: `key:link`, a named
    /// key's `key:ID`.
    pub key: String,
    /// The session's number (`sid` in its `hello`).
    pub session: u64,
    /// Their name as shown.
    pub name: String,
}

/// A request from a session.
#[derive(Clone, PartialEq, Eq)]
pub struct DataRequest {
    pub from: DataFrom,
    /// The client's own id for it, as text (a number in decimal). An app that tries again
    /// may use the same one: Voice doesn't look for repeats.
    pub id: String,
    pub topic: String,
    pub payload: String,
}

impl fmt::Debug for DataRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataRequest")
            .field("from", &self.from)
            .field("id", &self.id)
            .field("topic", &self.topic)
            .field("payload_bytes", &self.payload.len())
            .finish()
    }
}

/// The program's answer.
#[derive(Clone, PartialEq, Eq)]
pub struct DataAnswer {
    /// The program's own word: 1 to 32 of `a-z`, `0-9` and `_`.
    pub status: String,
    pub payload: Option<String>,
}

impl fmt::Debug for DataAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DataAnswer")
            .field("status", &self.status)
            .field("payload_bytes", &self.payload.as_ref().map(String::len))
            .finish()
    }
}

/// Where the answer to one request goes, from any thread. Dropped unused: no answer, and
/// the client gets `timeout` once `data_timeout_s` is over.
pub struct DataReply(Answered);

/// What an answer, or a refusal, is given to.
type Answered = Box<dyn FnOnce(Result<DataAnswer, Refusal>) + Send>;

impl DataReply {
    /// One whose answer goes to `f`: for a program that hands requests on to another.
    pub fn to(f: impl FnOnce(Result<DataAnswer, Refusal>) + Send + 'static) -> DataReply {
        DataReply(Box::new(f))
    }

    /// Answers the request. Too late (the time over, the session ended): dropped.
    pub fn send(self, a: DataAnswer) {
        (self.0)(Ok(a));
    }

    /// Refuses the request: the client gets an `error` with `r`'s code and words. Too
    /// late: dropped.
    pub fn refuse(self, r: Refusal) {
        (self.0)(Err(r));
    }
}

impl fmt::Debug for DataReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DataReply")
    }
}

/// What became of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    Started,
    /// Back on a new connection.
    Resumed,
    /// Over: past its resume window, `bye`, taken over or removed.
    Ended,
}

/// What became of a push for one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushState {
    /// Kept: its app hasn't acknowledged it yet. The one state that isn't final.
    Waiting,
    /// The app has it.
    Delivered,
    /// Not acknowledged within `data_keep_s`, or let go before (past the limits kept, the
    /// person signed out). It may have arrived all the same.
    NotInTime,
    /// Handed to the session's connection, and nothing more is known: the client doesn't
    /// acknowledge, or the site keeps no pushes (`data_keep_s` 0).
    NoAck,
}

impl PushState {
    /// As in JSON.
    pub fn word(self) -> &'static str {
        match self {
            PushState::Waiting => "waiting",
            PushState::Delivered => "delivered",
            PushState::NotInTime => "not_in_time",
            PushState::NoAck => "no_ack",
        }
    }
}

/// One push and one session it was for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataDelivery {
    /// The push ([`DataPushed::push`]).
    pub push: u64,
    /// Whose session ([`DataFrom::key`]).
    pub key: String,
    /// The session it was handed to, or whose app it was kept for. (An app back on a new
    /// session may have had it there: this is still the first one.)
    pub session: u64,
    pub state: PushState,
}

/// What [`Voice::send_data`](crate::Voice::send_data) did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataPushed {
    /// The sessions connected then, which it was handed to.
    pub sessions: usize,
    /// The push's id: up to 2^53, and above every one before.
    pub push: u64,
    /// The apps away then that it is kept for, should they be back in time.
    pub kept: usize,
}

/// The program's side of app data. None of these calls may block: they come on the threads that
/// carry everyone's sound. All may call back into Voice.
pub trait DataHost: Send + Sync + 'static {
    /// A request from a session, answered through `answer` whenever the answer is there.
    fn request(&self, r: DataRequest, answer: DataReply);
    /// A session started, resumed on a new connection, or ended. In order for each session.
    /// A handset given another driver has ended for the one and started for the other,
    /// with the same number.
    fn session(&self, what: SessionEvent, who: DataFrom);
    /// What became of a push for one session: once for each, never
    /// [`PushState::Waiting`]. It may come before `send_data` has returned.
    fn delivered(&self, _d: DataDelivery) {}
}

/// The site's limits for app data now.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub on: bool,
    pub max: usize,
    pub per_min: usize,
    pub wait: Duration,
    pub piece: usize,
}

impl Limits {
    pub fn of(s: &Settings) -> Limits {
        Limits {
            on: s.data_on,
            max: s.data_max_bytes as usize,
            per_min: s.data_per_min as usize,
            wait: Duration::from_secs(s.data_timeout_s.into()),
            piece: s.data_piece_bytes as usize,
        }
    }

    /// Refused while the site has app data switched off.
    pub fn need_on(&self) -> Result<(), Refusal> {
        if self.on {
            return Ok(());
        }
        Err(Code::TurnedOff.why("app data is switched off for this site"))
    }

    pub fn size(&self, payload: &str) -> Result<(), Refusal> {
        if payload.len() <= self.max {
            return Ok(());
        }
        Err(Code::TooLarge.why(format!("a payload: at most {} bytes", self.max)))
    }
}

/// A topic's form: 1 to 64 of `A-Z a-z 0-9 . _ / -`.
pub(crate) fn topic_ok(t: &str) -> Result<(), Refusal> {
    if idn_voice_audio::data::topic_ok(t) {
        return Ok(());
    }
    Err(Code::BadRequest.why("topic: 1 to 64 of A-Z a-z 0-9 . _ / -"))
}

/// A status word's form: 1 to 32 of `a-z 0-9 _`.
pub(crate) fn status_ok(s: &str) -> bool {
    let fits = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
    (1..=32).contains(&s.len()) && s.bytes().all(fits)
}

/// Pushes without a number waiting for one connection at most; past it the oldest goes.
const PUSHES_WAITING: usize = 32;
/// Answers waiting for one connection at most, bytes (its client asks faster than it
/// reads).
const ANSWERS_WAITING: usize = 4 << 20;
/// The longest `data` message taken, as it is encoded: the largest payload a site may
/// allow, every character of it escaped, and room for the rest. One within it but over
/// the site's own limit is answered `too_large` with its id.
pub(crate) const MAX_ENCODED: usize = 6 * DATA_MAX_BYTES.max as usize + 4096;

/// One message for a connection, encoded.
#[derive(Clone)]
pub(crate) struct Item {
    pub text: Arc<str>,
    /// The piece size it is cut to on a WebSocket.
    pub piece: usize,
}

impl Item {
    /// The same message with its push's number in it.
    fn numbered(&self, seq: u64) -> Item {
        let rest = self.text.strip_prefix('{').unwrap_or_default();
        Item {
            text: format!("{{\"seq\":{seq},{rest}").into(),
            piece: self.piece,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Answer,
    /// To a client that doesn't acknowledge.
    Push,
    /// Kept in `pushes.rs` under this number, which bounds them.
    Numbered(u64),
}

#[derive(Default)]
struct Waiting {
    /// In order.
    q: VecDeque<(Item, Kind)>,
    /// Those without a number.
    pushes: usize,
    answers: usize,
}

/// App data waiting for one connection, apart from its other messages: those and its
/// sound go first.
#[derive(Default)]
pub(crate) struct DataQueue {
    w: Mutex<Waiting>,
    /// For the connection's writer, and for its data stream's.
    pub ready: Notify,
    pub stream_ready: Notify,
    /// The client has its data stream open (IDN's link): what waits goes there.
    on_stream: AtomicBool,
    /// How often it was emptied: the rest of a message under way goes with it.
    cleared: AtomicU64,
    /// The last of the writer's pings the client answered.
    ponged: AtomicU64,
}

impl DataQueue {
    fn wake(&self) {
        self.ready.notify_one();
        self.stream_ready.notify_one();
    }

    /// Queues a push; how many older ones it took the place of.
    pub fn push(&self, item: Item) -> u64 {
        let mut w = self.w.lock_ok();
        let mut lost = 0;
        if w.pushes >= PUSHES_WAITING
            && let Some(i) = w.q.iter().position(|(_, kind)| *kind == Kind::Push)
        {
            w.q.remove(i);
            w.pushes -= 1;
            lost = 1;
        }
        w.q.push_back((item, Kind::Push));
        w.pushes += 1;
        drop(w);
        self.wake();
        lost
    }

    /// Queues a push that is kept under number `seq`.
    pub fn push_numbered(&self, seq: u64, item: Item) {
        let mut w = self.w.lock_ok();
        w.q.push_back((item, Kind::Numbered(seq)));
        drop(w);
        self.wake();
    }

    /// The pushes numbered `seqs` aren't kept any more: not sent if they still wait.
    pub fn forget(&self, seqs: &[u64]) {
        let gone = |k: &Kind| matches!(k, Kind::Numbered(n) if seqs.contains(n));
        self.w.lock_ok().q.retain(|(_, kind)| !gone(kind));
    }

    /// Queues all that are kept once more, in place of those that wait.
    pub fn resend(&self, kept: Vec<(u64, Item)>) {
        let mut w = self.w.lock_ok();
        w.q.retain(|(_, kind)| !matches!(kind, Kind::Numbered(_)));
        let kept = kept.into_iter();
        w.q.extend(kept.map(|(seq, item)| (item, Kind::Numbered(seq))));
        drop(w);
        self.wake();
    }

    /// Queues an answer; `false`: too much of them waits.
    pub fn answer(&self, item: Item) -> bool {
        let mut w = self.w.lock_ok();
        if w.answers + item.text.len() > ANSWERS_WAITING {
            return false;
        }
        w.answers += item.text.len();
        w.q.push_back((item, Kind::Answer));
        drop(w);
        self.wake();
        true
    }

    /// The next message for the connection's writer, or (`stream`) for its data stream's;
    /// none for the one that doesn't carry them now.
    pub fn take(&self, stream: bool) -> Option<Item> {
        if self.on_stream() != stream {
            return None;
        }
        let mut w = self.w.lock_ok();
        let (item, kind) = w.q.pop_front()?;
        match kind {
            Kind::Answer => w.answers -= item.text.len(),
            Kind::Push => w.pushes -= 1,
            Kind::Numbered(seq) => return Some(item.numbered(seq)),
        }
        Some(item)
    }

    /// Drops what waits.
    pub fn clear(&self) {
        *self.w.lock_ok() = Waiting::default();
        self.cleared.fetch_add(1, Ordering::Release);
    }

    pub fn cleared(&self) -> u64 {
        self.cleared.load(Ordering::Acquire)
    }

    pub fn on_stream(&self) -> bool {
        self.on_stream.load(Ordering::Acquire)
    }

    /// The client opened its data stream, or it is gone.
    pub fn set_stream(&self, on: bool) {
        self.on_stream.store(on, Ordering::Release);
        self.wake();
    }

    pub fn pong(&self, n: u64) {
        self.ponged.fetch_max(n, Ordering::AcqRel);
        self.ready.notify_one();
    }

    pub fn ponged(&self) -> u64 {
        self.ponged.load(Ordering::Acquire)
    }
}

/// Message `text` as it goes on a WebSocket: itself, or longer than `max` bytes as the
/// pieces `data_part` of message `n`, each cut at a character's boundary.
pub(crate) fn pieces(text: &str, n: u32, max: usize) -> VecDeque<String> {
    if text.len() <= max {
        return [text.to_owned()].into();
    }
    let cut = cut(text, max);
    let of = cut.len();
    cut.iter()
        .enumerate()
        .map(|(i, s)| json!({"t": "data_part", "n": n, "i": i, "of": of, "s": s}).to_string())
        .collect()
}

/// Takes one `data_part` of a client's: the whole message with its last piece. A piece out
/// of order or of another message drops the unfinished one; the first of a message starts
/// it.
pub(crate) fn join(joiner: &mut Joiner, v: &Value) -> Option<Result<Value, Refusal>> {
    let number = |k: &str| v[k].as_u64();
    let (Some(n), Some(i), Some(of), Some(s)) =
        (number("n"), number("i"), number("of"), v["s"].as_str())
    else {
        *joiner = Joiner::default();
        return Some(Err(Code::BadRequest.why("a piece: n, i, of and s")));
    };
    match joiner.add(n, i, of, s, MAX_ENCODED) {
        Joined::More | Joined::Dropped => None,
        Joined::TooLong => Some(Err(Code::TooLarge.why("a message in pieces: too long"))),
        Joined::Whole(whole) => Some(match serde_json::from_str::<Value>(&whole) {
            Ok(v) if v["t"] == "data" => Ok(v),
            _ => Err(Code::BadRequest.why("pieces make a data message, nothing else")),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(text: &str) -> Item {
        Item {
            text: text.into(),
            piece: 1024,
        }
    }

    /// Nothing a program may print of these has the payload in it.
    #[test]
    fn debug_never_shows_a_payload() {
        let from = DataFrom {
            key: "ann".into(),
            session: 3,
            name: "Ann".into(),
        };
        let r = DataRequest {
            from: from.clone(),
            id: "a1".into(),
            topic: "orders/new".into(),
            payload: "secret-text".into(),
        };
        let a = DataAnswer {
            status: "ok".into(),
            payload: Some("secret-text".into()),
        };
        let reply = DataReply::to(|_| {});
        let what = SessionEvent::Started;
        let all = format!("{from:?} {r:?} {a:?} {reply:?} {what:?}");
        assert!(!all.contains("secret"), "{all}");
        assert!(all.contains("payload_bytes: 11"), "{all}");
    }

    #[test]
    fn topics_and_status_words_have_their_form() {
        for t in ["a", "Orders/new.v2_x-1", &"t".repeat(64)] {
            assert!(topic_ok(t).is_ok(), "{t}");
        }
        for t in ["", "a b", "é", "a#", &"t".repeat(65)] {
            assert_eq!(topic_ok(t).unwrap_err().code, Code::BadRequest, "{t}");
        }
        assert!(status_ok("ok") && status_ok("not_found_2"));
        assert!(!status_ok("") && !status_ok("OK") && !status_ok(&"a".repeat(33)));
    }

    /// Cut at characters' boundaries and joined to the same message; a short one goes
    /// whole.
    #[test]
    fn pieces_are_joined_to_the_message() {
        let payload = "é\"✓\n".repeat(900);
        let m = json!({"t": "data", "id": 1, "topic": "x", "payload": payload});
        let text = m.to_string();
        let parts = pieces(&text, 7, 1024);
        assert!(parts.len() > 3);
        let mut j = Joiner::default();
        let last = parts.len() - 1;
        for (i, p) in parts.iter().enumerate() {
            let v: Value = serde_json::from_str(p).unwrap();
            assert!(v["s"].as_str().unwrap().len() <= 1024);
            assert_eq!((&v["n"], &v["i"]), (&json!(7), &json!(i)));
            match join(&mut j, &v) {
                Some(r) => assert_eq!((i, r.unwrap()), (last, m.clone())),
                None => assert!(i < last),
            }
        }
        assert_eq!(pieces("{}", 0, 1024), [String::from("{}")]);
    }

    /// An unfinished message is dropped by a piece out of order or another message's
    /// first; the next whole one is taken.
    #[test]
    fn an_unfinished_message_is_dropped() {
        let part = |n: u32, i: u32, of: u32, s: &str| json!({"n": n, "i": i, "of": of, "s": s});
        let (a, b) = (r#"{"t":"data","#, r#""id":1}"#);
        let mut j = Joiner::default();
        assert!(join(&mut j, &part(1, 0, 3, a)).is_none());
        assert!(join(&mut j, &part(1, 2, 3, b)).is_none(), "one left out");
        assert!(
            join(&mut j, &part(1, 1, 3, b)).is_none(),
            "nothing to go on with"
        );
        assert!(join(&mut j, &part(2, 0, 2, "junk")).is_none());
        assert!(
            join(&mut j, &part(3, 0, 2, a)).is_none(),
            "in place of the last"
        );
        assert_eq!(join(&mut j, &part(3, 1, 2, b)).unwrap().unwrap()["id"], 1);
        let e = join(&mut j, &part(4, 0, 1, r#"{"t":"sos"}"#))
            .unwrap()
            .unwrap_err();
        assert_eq!(e.code, Code::BadRequest);
        // Endless: refused at the bound, and nothing of it kept.
        let long = "x".repeat(16_384);
        let refused = (0..100).find_map(|i| join(&mut j, &part(5, i, 100, &long)));
        assert_eq!(refused.unwrap().unwrap_err().code, Code::TooLarge);
    }

    /// Past 32 pushes the oldest goes, never an answer; the stream has what waits while it
    /// is open.
    #[test]
    fn the_oldest_push_goes_first_past_the_bound() {
        let q = DataQueue::default();
        assert!(q.answer(item("answer")));
        let lost: u64 = (0..40).map(|i| q.push(item(&i.to_string()))).sum();
        assert_eq!(lost, 8);
        assert_eq!(&*q.take(false).unwrap().text, "answer");
        assert_eq!(&*q.take(false).unwrap().text, "8");
        q.set_stream(true);
        assert!(q.take(false).is_none());
        assert_eq!(&*q.take(true).unwrap().text, "9");
        q.clear();
        assert!(q.take(true).is_none());
        assert_eq!(q.push(item("a")), 0);
        let big = item(&"x".repeat(ANSWERS_WAITING));
        assert!(q.answer(big.clone()) && !q.answer(big));
    }

    /// A kept push goes out with its number in it; one let go of meanwhile doesn't, and
    /// sent again each is there once, in order, behind the answers.
    #[test]
    fn a_kept_push_goes_out_with_its_number() {
        let q = DataQueue::default();
        for seq in 1..=3 {
            q.push_numbered(seq, item(r#"{"t":"data","topic":"x"}"#));
        }
        assert!(q.answer(item("answer")));
        q.forget(&[1]);
        let first = q.take(false).unwrap();
        let v: Value = serde_json::from_str(&first.text).unwrap();
        assert_eq!(v, json!({"t": "data", "topic": "x", "seq": 2}));
        q.resend(vec![(2, item("{}")), (3, item("{\"a\":0}"))]);
        let all: Vec<String> = std::iter::from_fn(|| q.take(false))
            .map(|i| i.text.to_string())
            .collect();
        assert_eq!(all[0], "answer");
        assert_eq!(all[2], r#"{"seq":3,"a":0}"#);
        assert_eq!(all.len(), 3);
    }

    /// The words programs read, one way and the other.
    #[test]
    fn a_state_s_word_is_its_json() {
        use PushState::{Delivered, NoAck, NotInTime, Waiting};
        for s in [Waiting, Delivered, NotInTime, NoAck] {
            assert_eq!(serde_json::to_value(s).unwrap(), s.word());
            assert_eq!(
                serde_json::from_value::<PushState>(json!(s.word())).unwrap(),
                s
            );
        }
    }
}
