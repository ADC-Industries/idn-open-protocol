//! App data's rules that the Voice server and the handset library both keep
//! (docs/VOICE-CLIENT.md): the form of a topic and an id, and the pieces a long message
//! goes in on a WebSocket, cut and joined again. Texts and numbers alone: the messages
//! themselves are each side's.

/// A topic at most, and an id of an app's at most, bytes.
pub const MAX_NAME: usize = 64;

/// 1 to 64 bytes of `[A-Za-z0-9._/-]`.
pub fn topic_ok(t: &str) -> bool {
    (1..=MAX_NAME).contains(&t.len())
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
}

/// 1 to 64 bytes.
pub fn id_ok(id: &str) -> bool {
    (1..=MAX_NAME).contains(&id.len())
}

/// `text` in slices of at most `size` bytes (at least 4: any one character fits), cut
/// between characters.
pub fn cut(text: &str, size: usize) -> Vec<&str> {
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

/// What a piece gave. (No `Debug` outside the tests: it holds what the app sent.)
#[cfg_attr(test, derive(Debug, PartialEq, Eq))]
pub enum Joined {
    /// Taken; more to come.
    More,
    /// The last one: the whole message.
    Whole(String),
    /// Out of order, or of a message not begun: passed over, the unfinished one with it.
    Dropped,
    /// The message would be longer than it may: dropped.
    TooLong,
}

/// Joins one connection's pieces, one message at a time.
#[derive(Default)]
pub struct Joiner {
    n: u64,
    of: u64,
    next: u64,
    text: String,
}

impl Joiner {
    /// Piece `i` (from 0) of the `of` pieces of message `n`, its text `s`; the message
    /// `most` bytes long at most. A piece out of order or of another message drops the
    /// unfinished one; a first piece begins its message, whatever came before.
    pub fn add(&mut self, n: u64, i: u64, of: u64, s: &str, most: usize) -> Joined {
        if i == 0 {
            *self = Joiner {
                n,
                of,
                ..Joiner::default()
            };
        }
        if i >= of || (n, i, of) != (self.n, self.next, self.of) {
            *self = Joiner::default();
            return Joined::Dropped;
        }
        if self.text.len() + s.len() > most {
            *self = Joiner::default();
            return Joined::TooLong;
        }
        self.text.push_str(s);
        self.next += 1;
        if self.next < of {
            return Joined::More;
        }
        Joined::Whole(std::mem::take(self).text)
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
            let mut j = Joiner::default();
            for (i, p) in pieces.iter().enumerate() {
                let got = j.add(7, i as u64, pieces.len() as u64, p, text.len());
                if i + 1 == pieces.len() {
                    assert_eq!(got, Joined::Whole(text.clone()), "{size}");
                } else {
                    assert_eq!(got, Joined::More, "{size}");
                }
            }
        }
        assert!(cut("", 10).is_empty());
    }

    /// Endless: dropped at the bound, and nothing of it kept.
    #[test]
    fn a_message_too_long_is_dropped() {
        let mut j = Joiner::default();
        assert_eq!(j.add(1, 0, 9, "abcd", 6), Joined::More);
        assert_eq!(j.add(1, 1, 9, "efg", 6), Joined::TooLong);
        assert!(j.text.is_empty());
        assert_eq!(j.add(1, 2, 9, "h", 6), Joined::Dropped);
        assert_eq!(j.add(2, 0, 1, "abcdef", 6), Joined::Whole("abcdef".into()));
    }
}
