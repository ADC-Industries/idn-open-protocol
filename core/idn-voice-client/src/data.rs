//! App data: small texts between the app and the site's program, on the connection Voice
//! already has. The types of it, and the pieces a long message goes in on the WebSocket
//! (`data_part`), so sound and every other message go between them. No payload is ever in
//! a log, an error or `Debug`.

use crate::framing::MAX_FROM_SERVER;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt;
use tokio::sync::mpsc;

/// A topic at most, and an id of the app's at most, bytes.
const MAX_NAME: usize = 64;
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

/// 1–64 bytes of `[A-Za-z0-9._/-]`.
pub(crate) fn topic_ok(t: &str) -> bool {
    (1..=MAX_NAME).contains(&t.len())
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
}

/// 1–64 bytes.
pub(crate) fn id_ok(id: &str) -> bool {
    (1..=MAX_NAME).contains(&id.len())
}

/// `text` in slices of at most `size` bytes (at least 4: any one character fits), cut
/// between characters.
fn cut(text: &str, size: usize) -> Vec<&str> {
    let size = size.max(4);
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut at = rest.len().min(size);
        while !rest.is_char_boundary(at) {
            at -= 1;
        }
        let (piece, after) = rest.split_at(at);
        out.push(piece);
        rest = after;
    }
    out
}

/// The app-data messages a WebSocket's writer still has to send, one at a time, a long one
/// in pieces.
pub(crate) struct Outgoing {
    rx: mpsc::Receiver<ToSend>,
    /// The next pieced message's number on this connection.
    n: u32,
    /// What is left of the message being sent.
    left: VecDeque<String>,
}

impl Outgoing {
    pub fn new(rx: mpsc::Receiver<ToSend>) -> Outgoing {
        Outgoing {
            rx,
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
            match self.rx.recv().await {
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

/// A message being joined from its pieces.
struct Joining {
    n: u64,
    of: u64,
    next: u64,
    text: String,
}

/// Joins the server's pieces, one message at a time.
#[derive(Default)]
pub(crate) struct Joiner(Option<Joining>);

impl Joiner {
    /// The next `data_part`: the whole message once its last piece came. A piece out of
    /// order, or one of another message before the last was whole, drops the unfinished
    /// one (the first piece of another begins that one).
    pub fn take(&mut self, part: &Value) -> Option<String> {
        let unfinished = self.0.take();
        let n = part["n"].as_u64()?;
        let i = part["i"].as_u64()?;
        let of = part["of"].as_u64()?;
        let s = part["s"].as_str()?;
        let mut j = match unfinished {
            Some(j) if j.n == n => {
                if j.next != i || j.of != of {
                    return None;
                }
                j
            }
            _ if i == 0 && of > 0 => Joining {
                n,
                of,
                next: 0,
                text: String::new(),
            },
            _ => return None,
        };
        // (No longer than a message from the server may be at all.)
        if j.text.len() + s.len() > MAX_FROM_SERVER {
            return None;
        }
        j.text.push_str(s);
        j.next += 1;
        if j.next == j.of {
            return Some(j.text);
        }
        self.0 = Some(j);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_is_cut_between_characters_and_joins_again() {
        // 1, 2, 3 and 4 bytes a character: cuts fall inside some at any size.
        let text = "aé€😀".repeat(50);
        for size in [4, 5, 7, 10, 64, 1000] {
            let pieces = cut(&text, size);
            assert!(pieces.iter().all(|p| !p.is_empty() && p.len() <= size));
            assert_eq!(pieces.concat(), text, "{size}");
        }
        assert!(cut("", 10).is_empty());
    }

    #[tokio::test]
    async fn a_long_message_goes_in_pieces_and_a_short_one_whole() {
        let (tx, rx) = mpsc::channel(QUEUE);
        let mut out = Outgoing::new(rx);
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
                let whole = joiner.take(&p);
                if Some(i) == p["of"].as_u64() {
                    assert_eq!(whole.as_deref(), Some(long.as_str()));
                    break;
                }
                assert!(whole.is_none());
            }
        }
    }

    #[test]
    fn pieces_out_of_order_drop_the_unfinished_message() {
        let p = |n: u32, i: u32, of: u32, s: &str| json!({"n": n, "i": i, "of": of, "s": s});
        let mut j = Joiner::default();
        // One missing: the rest of it is passed over.
        assert_eq!(j.take(&p(1, 0, 3, "a")), None);
        assert_eq!(j.take(&p(1, 2, 3, "c")), None);
        assert_eq!(j.take(&p(1, 1, 3, "b")), None);
        assert_eq!(j.take(&p(1, 2, 3, "c")), None);
        // Another message before the last was whole: that one is joined.
        assert_eq!(j.take(&p(2, 0, 2, "x")), None);
        assert_eq!(j.take(&p(3, 0, 2, "y")), None);
        assert_eq!(j.take(&p(3, 1, 2, "z")).as_deref(), Some("yz"));
        // One that begins in the middle, one of no pieces, one that isn't a piece.
        assert_eq!(j.take(&p(4, 1, 2, "x")), None);
        assert_eq!(j.take(&p(5, 0, 0, "x")), None);
        assert_eq!(j.take(&json!({"n": 6})), None);
        assert_eq!(j.take(&p(7, 0, 1, "one")).as_deref(), Some("one"));
        // Longer than any message from the server: dropped.
        let half = "h".repeat(MAX_FROM_SERVER / 2 + 1);
        assert_eq!(j.take(&p(8, 0, 2, &half)), None);
        assert_eq!(j.take(&p(8, 1, 2, &half)), None);
    }

    #[test]
    fn topics_and_ids_are_checked() {
        for ok in ["a", "orders/new", "A-b_c.9", &"t".repeat(64)] {
            assert!(topic_ok(ok), "{ok}");
        }
        for bad in ["", "a b", "é", "a:b", &"t".repeat(65)] {
            assert!(!topic_ok(bad), "{bad}");
        }
        assert!(id_ok("é 1") && !id_ok("") && !id_ok(&"i".repeat(65)));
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
