//! App data: small texts between the app and the site's program, on the connection Voice
//! already has. The types of it, and the pieces a long message goes in on the WebSocket
//! (`data_part`), so sound and every other message go between them. No payload is ever in
//! a log, an error or `Debug`.

use crate::LockOk as _;
use crate::framing::MAX_FROM_SERVER;
use idn_voice_audio::data::{Joined, cut};
pub(crate) use idn_voice_audio::data::{Joiner, id_ok, topic_ok};
use serde_json::{Value, json};
use std::collections::{BTreeSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, mpsc};

/// Messages waiting for the connection at most.
pub(crate) const QUEUE: usize = 32;

/// A message on its way to the connection: its JSON, and the longest it goes whole on a
/// WebSocket (the site's `data_piece_bytes` when it was made).
pub(crate) type ToSend = (String, usize);

/// What an app-data message carries: a text only the app and the site's program know the
/// meaning of. Its `Debug` says how long it is, never what it says.
#[derive(Clone, PartialEq, Eq)]
pub struct Payload(String);

impl Payload {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl From<String> for Payload {
    fn from(s: String) -> Payload {
        Payload(s)
    }
}

impl fmt::Debug for Payload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({} bytes)", self.0.len())
    }
}

/// The program's answer to [`Client::request_data`](crate::Client::request_data).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataAnswer {
    /// The program's own word (`ok`, …).
    pub status: String,
    pub payload: Option<Payload>,
}

/// Pushes acknowledged in one message at most.
const ACKS_EACH: usize = 256;

/// The pushes the app has had and the server isn't told of yet, on one connection: those
/// that come together go in one `data_ack`.
#[derive(Default)]
pub(crate) struct Acks {
    seqs: Mutex<Vec<u64>>,
    ready: Notify,
}

impl Acks {
    pub fn add(&self, seq: u64) {
        self.seqs.lock_ok().push(seq);
        self.ready.notify_one();
    }

    /// The next `data_ack` to send.
    pub fn take(&self) -> Option<String> {
        let mut all = self.seqs.lock_ok();
        if all.is_empty() {
            return None;
        }
        let n = all.len().min(ACKS_EACH);
        let seqs: Vec<u64> = all.drain(..n).collect();
        Some(json!({"t": "data_ack", "seq": seqs}).to_string())
    }
}

/// The next message of app data to send, acknowledgements first; `None` once there is
/// nothing more. Dropped while it waits, it loses nothing.
pub(crate) async fn next_of(rx: &mut mpsc::Receiver<ToSend>, acks: &Acks) -> Option<ToSend> {
    loop {
        if let Some(m) = acks.take() {
            return Some((m, usize::MAX));
        }
        tokio::select! {
            m = rx.recv() => return m,
            () = acks.ready.notified() => {}
        }
    }
}

/// How far back pushes are told apart by their numbers; the server keeps fewer, so an older
/// one was had.
const HAD: u64 = 1024;

/// The pushes the app has had of the stream it is on (`hello`'s `data_from`).
#[derive(Default)]
pub(crate) struct Had {
    /// The stream's name, for the next connection.
    token: Option<String>,
    top: u64,
    /// Those within [`HAD`] of the highest. (Each by its number, not the highest alone: on
    /// QUIC two streams carry pushes as app data's own opens or ends.)
    seqs: BTreeSet<u64>,
}

impl Had {
    /// A `hello` names the stream `token`; one that isn't the connection's `first` may leave
    /// it out, which changes nothing.
    pub fn stream(&mut self, token: Option<&str>, first: bool) {
        if (first || token.is_some()) && self.token.as_deref() != token {
            *self = Had {
                token: token.map(str::to_owned),
                ..Had::default()
            };
        }
    }

    pub fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// Whether push `seq` is new to the app; it is had from now on.
    pub fn fresh(&mut self, seq: u64) -> bool {
        if self.top >= HAD && seq <= self.top - HAD || !self.seqs.insert(seq) {
            return false;
        }
        self.top = self.top.max(seq);
        while self.top >= HAD && self.seqs.first().is_some_and(|s| *s <= self.top - HAD) {
            self.seqs.pop_first();
        }
        true
    }
}

/// The app-data messages a WebSocket's writer still has to send, one at a time, a long one
/// in pieces.
pub(crate) struct Outgoing {
    rx: mpsc::Receiver<ToSend>,
    acks: Arc<Acks>,
    /// The next pieced message's number on this connection.
    n: u32,
    /// What is left of the message being sent.
    left: VecDeque<String>,
}

impl Outgoing {
    pub fn new(rx: mpsc::Receiver<ToSend>, acks: Arc<Acks>) -> Outgoing {
        Outgoing {
            rx,
            acks,
            n: 0,
            left: VecDeque::new(),
        }
    }

    /// The next to send; never, once there is nothing more. Dropped while it waits, it
    /// loses nothing (the writer turns to other messages between two pieces).
    pub async fn next(&mut self) -> String {
        loop {
            if let Some(p) = self.left.pop_front() {
                return p;
            }
            match next_of(&mut self.rx, &self.acks).await {
                Some((message, size)) => self.put(message, size),
                None => std::future::pending().await,
            }
        }
    }

    fn put(&mut self, message: String, size: usize) {
        if message.len() <= size {
            self.left.push_back(message);
            return;
        }
        let n = self.n;
        self.n = n.wrapping_add(1);
        let pieces = cut(&message, size);
        let of = pieces.len();
        self.left.extend(
            pieces.iter().enumerate().map(|(i, s)| {
                json!({"t": "data_part", "n": n, "i": i, "of": of, "s": s}).to_string()
            }),
        );
    }
}

/// The server's next `data_part`: the whole message once its last piece came. One that
/// isn't a piece drops the unfinished message, as a piece out of order does.
pub(crate) fn join(joiner: &mut Joiner, part: &Value) -> Option<String> {
    let number = |k: &str| part[k].as_u64();
    let (Some(n), Some(i), Some(of), Some(s)) =
        (number("n"), number("i"), number("of"), part["s"].as_str())
    else {
        *joiner = Joiner::default();
        return None;
    };
    // (No longer than a message from the server may be at all.)
    match joiner.add(n, i, of, s, MAX_FROM_SERVER) {
        Joined::Whole(text) => Some(text),
        Joined::More | Joined::Dropped | Joined::TooLong => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_long_message_goes_in_pieces_and_a_short_one_whole() {
        let (tx, rx) = mpsc::channel(QUEUE);
        let mut out = Outgoing::new(rx, Arc::default());
        let short = json!({"t": "data", "id": 1, "payload": "x"}).to_string();
        let exact = "e".repeat(1024);
        let long = json!({"t": "data", "payload": "€\"\\\n".repeat(700)}).to_string();
        for m in [&short, &exact, &long, &long] {
            tx.send((m.clone(), 1024)).await.unwrap();
        }
        assert_eq!(out.next().await, short);
        assert_eq!(out.next().await, exact, "of the size itself: whole");
        let mut joiner = Joiner::default();
        for n in 0..2u64 {
            let mut i = 0;
            loop {
                let p: Value = serde_json::from_str(&out.next().await).unwrap();
                assert_eq!(p["t"], "data_part");
                assert_eq!((p["n"].as_u64(), p["i"].as_u64()), (Some(n), Some(i)));
                assert!(p["s"].as_str().unwrap().len() <= 1024);
                i += 1;
                let whole = join(&mut joiner, &p);
                if Some(i) == p["of"].as_u64() {
                    assert_eq!(whole.as_deref(), Some(long.as_str()));
                    break;
                }
                assert!(whole.is_none());
            }
        }
    }

    /// Acknowledgements that wait together go in one message, before a request; those made
    /// while the writer waits wake it.
    #[tokio::test]
    async fn acknowledgements_go_together() {
        let told = |m: &str| -> Vec<u64> {
            let v: Value = serde_json::from_str(m).unwrap();
            assert_eq!(v["t"], "data_ack");
            let seqs = v["seq"].as_array().unwrap();
            seqs.iter().map(|n| n.as_u64().unwrap()).collect()
        };
        let (tx, rx) = mpsc::channel(QUEUE);
        let acks = Arc::new(Acks::default());
        let mut out = Outgoing::new(rx, acks.clone());
        tx.send(("request".into(), 1024)).await.unwrap();
        (1..=3).for_each(|n| acks.add(n));
        assert_eq!(told(&out.next().await), [1, 2, 3]);
        assert_eq!(out.next().await, "request");
        let later = acks.clone();
        let (next, ()) = tokio::join!(out.next(), async move { later.add(4) });
        assert_eq!(told(&next), [4]);
        (0..ACKS_EACH as u64 + 1).for_each(|n| acks.add(n));
        assert_eq!(told(&acks.take().unwrap()).len(), ACKS_EACH);
        assert_eq!(told(&acks.take().unwrap()), [256]);
        assert!(acks.take().is_none());
    }

    /// Each number once, whatever the order; another stream counts from its start.
    #[test]
    fn a_push_had_is_known_by_its_number() {
        let mut had = Had::default();
        had.stream(Some("a"), true);
        assert!(had.fresh(1) && had.fresh(3) && had.fresh(2));
        assert!(!had.fresh(1) && !had.fresh(3));
        had.stream(None, false);
        had.stream(Some("a"), true);
        assert!(!had.fresh(2), "the same stream on the next connection");
        assert!(had.fresh(5000));
        assert!(!had.fresh(5000 - HAD), "too old: had");
        assert!(had.fresh(5001 - HAD));
        assert_eq!(had.seqs.len(), 2);
        had.stream(Some("b"), true);
        assert!(had.fresh(1));
        assert_eq!(had.token(), Some("b"));
        had.stream(None, true);
        assert_eq!(had.token(), None);
    }

    /// The cases the browser library's tests read too: what may be a topic and an id, how a
    /// text is cut, what the pieces join to.
    #[test]
    fn app_data_of_the_shared_cases() {
        let text = |v: &Value| v.as_str().unwrap().to_owned();
        let list = |v: &Value| v.as_array().unwrap().clone();
        let rules = crate::rules::part("data");
        for (kind, ok) in [
            ("topics", topic_ok as fn(&str) -> bool),
            ("ids", id_ok as fn(&str) -> bool),
        ] {
            for (which, want) in [("good", true), ("bad", false)] {
                for t in list(&rules[kind][which]) {
                    assert_eq!(ok(&text(&t)), want, "{kind}: {t}");
                }
            }
        }
        for c in list(&rules["cuts"]) {
            let size = c["size"].as_u64().unwrap() as usize;
            assert_eq!(json!(cut(&text(&c["text"]), size)), c["pieces"], "{c}");
        }
        for c in list(&rules["joins"]) {
            let mut j = Joiner::default();
            let got: Vec<Option<String>> = list(&c["pieces"])
                .iter()
                .map(|p| {
                    let part = json!({"n": p[0], "i": p[1], "of": p[2], "s": p[3]});
                    join(&mut j, &part)
                })
                .collect();
            assert_eq!(json!(got), c["whole"], "{}", c["name"]);
        }
    }

    #[test]
    fn what_is_no_piece_or_too_long_drops_the_unfinished_message() {
        let p = |n: u32, i: u32, of: u32, s: &str| json!({"n": n, "i": i, "of": of, "s": s});
        let mut j = Joiner::default();
        assert_eq!(join(&mut j, &p(6, 0, 2, "a")), None);
        assert_eq!(join(&mut j, &json!({"n": 6})), None);
        assert_eq!(join(&mut j, &p(6, 1, 2, "b")), None);
        // Longer than any message from the server: dropped.
        let half = "h".repeat(MAX_FROM_SERVER / 2 + 1);
        assert_eq!(join(&mut j, &p(8, 0, 2, &half)), None);
        assert_eq!(join(&mut j, &p(8, 1, 2, &half)), None);
    }

    #[test]
    fn debug_says_how_long_a_payload_is_not_what_it_says() {
        let payload = Payload::from("pin 4711".to_owned());
        let event = crate::Event::Data {
            topic: "door".into(),
            payload: payload.clone(),
        };
        let answer = DataAnswer {
            status: "ok".into(),
            payload: Some(payload),
        };
        for text in [format!("{event:?}"), format!("{answer:?}")] {
            assert!(!text.contains("4711"), "{text}");
            assert!(text.contains("8 bytes"), "{text}");
        }
    }
}
