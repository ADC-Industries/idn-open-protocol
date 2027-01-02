//! The order in which the worker takes what came in: sound before the pictures in front of
//! it, so that a block waits for the picture being worked on and not for all that queue.
//!
//! Sound passes pictures, never what decides whose sound it is or which way it comes: a
//! connection made or lost, another source named by a route, the hand-over to the source's
//! shared memory, the keys of an encrypted group. Behind one of these it waits its turn,
//! as the pictures do. Blocks of sound stay in the order they came, whichever way that was.

use super::*;

/// What came in, in two lanes, each in the order of arrival.
pub(super) struct Lanes {
    /// As it arrives, both lanes in one.
    pub(super) came_in: Receiver<(Instant, Incoming)>,
    sound: VecDeque<InLane>,
    rest: VecDeque<InLane>,
    /// The numbers of those in `rest` that sound doesn't pass.
    holds: VecDeque<u64>,
    /// How many came so far.
    count: u64,
}

/// A message with its place in the order of arrival, and when it came.
struct InLane {
    nth: u64,
    at: Instant,
    message: Incoming,
}

impl Lanes {
    pub(super) fn new(came_in: Receiver<(Instant, Incoming)>) -> Self {
        Lanes {
            came_in,
            sound: VecDeque::new(),
            rest: VecDeque::new(),
            holds: VecDeque::new(),
            count: 0,
        }
    }

    /// The next message to handle, with the moment it came, waiting up to `most` for one.
    pub(super) fn recv_timeout(
        &mut self,
        most: Duration,
    ) -> Result<(Instant, Incoming), mpsc::RecvTimeoutError> {
        while let Ok(m) = self.came_in.try_recv() {
            self.sort(m);
        }
        if let Some(m) = self.take() {
            return Ok(m);
        }
        self.came_in.recv_timeout(most)
    }

    /// Puts a message into its lane.
    fn sort(&mut self, (at, message): (Instant, Incoming)) {
        let nth = self.count;
        self.count += 1;
        let sound = message.is_sound();
        if !sound && message.holds_sound() {
            self.holds.push_back(nth);
        }
        let lane = if sound {
            &mut self.sound
        } else {
            &mut self.rest
        };
        lane.push_back(InLane { nth, at, message });
    }

    /// The sound that came first, unless something it doesn't pass came before it; else the
    /// first of the rest.
    fn take(&mut self) -> Option<(Instant, Incoming)> {
        let free = |s: &InLane| self.holds.front().is_none_or(|&h| s.nth < h);
        let next = if self.sound.front().is_some_and(free) {
            self.sound.pop_front()
        } else {
            // (With sound that isn't free there is what holds it, so this lane isn't empty.)
            let next = self.rest.pop_front();
            if let Some(n) = &next
                && self.holds.front() == Some(&n.nth)
            {
                self.holds.pop_front();
            }
            next
        };
        next.map(|n| (n.at, n.message))
    }
}

/// The source's messages that say nothing of its sound: they come all the time, and sound
/// passes them as it passes pictures.
const PASSED: [&str; 4] = [
    "x_idn_ping",
    "x_idn_pong",
    "x_idn_sender_stats",
    "x_idn_color",
];

impl Incoming {
    /// A block of sound, whichever way it came.
    fn is_sound(&self) -> bool {
        matches!(self, Incoming::Machine(_, true, _))
            || matches!(self,
                Incoming::Tcp(_, Ok(Some(f))) | Incoming::Quic(QEvent::Message(_, f)) | Incoming::Media(_, _, Ok(f), _)
                    if f.kind == kind::AUDIO)
            || self.mc_stream() == Some(MC_AUDIO_STREAM)
    }

    /// Whether sound that came after this waits until it is dealt with. All does, but for
    /// pictures and what is known to say nothing of the sound.
    fn holds_sound(&self) -> bool {
        match self {
            Incoming::Decoded
            | Incoming::Media(_, _, Err(_), _)
            | Incoming::Quic(QEvent::StreamError(..)) => false,
            m if m.is_video() => false,
            Incoming::Tcp(_, Ok(Some(f)))
            | Incoming::Quic(QEvent::Message(_, f))
            | Incoming::Media(_, _, Ok(f), _) => !is_passed(f),
            _ => true,
        }
    }
}

/// Whether sound passes the text message `f`: an application's metadata, and [`PASSED`].
/// (By its first element's name alone, not parsed: this is looked at for each message.)
fn is_passed(f: &Frame) -> bool {
    if !matches!(f.kind, kind::CONTROL | kind::METADATA) {
        return false;
    }
    let Some(rest) = f.payload.strip_prefix(b"<") else {
        return false;
    };
    let ends = |b: &u8| matches!(b, b' ' | b'/' | b'>' | b'\t' | b'\r' | b'\n' | 0);
    let name = &rest[..rest.iter().position(ends).unwrap_or(rest.len())];
    if PASSED.iter().any(|p| p.as_bytes() == name) {
        return true;
    }
    name.first().is_some_and(u8::is_ascii_alphabetic)
        && !name.starts_with(b"x_idn")
        && !name.starts_with(b"ndi")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lanes() -> (Sender<(Instant, Incoming)>, Lanes) {
        let (tx, rx) = mpsc::channel();
        (tx, Lanes::new(rx))
    }

    fn picture(n: u64) -> Incoming {
        Incoming::Machine(1, false, n)
    }

    fn sound(n: u64) -> Incoming {
        Incoming::Machine(1, true, n)
    }

    fn said(xml: &str) -> Incoming {
        Incoming::Tcp(1, Ok(Some(Frame::text(kind::CONTROL, 0, xml))))
    }

    /// The messages in the order they are taken: `p` a picture, `s` sound, each with its
    /// number, and `-` for any other.
    fn order(messages: Vec<Incoming>) -> Vec<String> {
        let (tx, mut lanes) = lanes();
        for m in messages {
            tx.send((Instant::now(), m)).unwrap();
        }
        std::iter::from_fn(|| lanes.recv_timeout(Duration::ZERO).ok())
            .map(|(_, m)| match m {
                Incoming::Machine(_, false, n) => format!("p{n}"),
                Incoming::Machine(_, true, n) => format!("s{n}"),
                _ => "-".to_owned(),
            })
            .collect()
    }

    /// Pictures that take 30 ms each, in a queue, with sound behind and between them: every
    /// block is taken within one picture's time, and all in order.
    #[test]
    fn sound_waits_for_one_picture_at_most() {
        const PICTURE: u64 = 30;
        let (tx, mut lanes) = lanes();
        // When each came, in ms: six pictures at once, a block every 5 ms from then on.
        let mut coming: VecDeque<(u64, Incoming)> = (0..6).map(|n| (0, picture(n))).collect();
        coming.extend((0..30).map(|n| (1 + n * 5, sound(n))));
        let (mut now, mut heard, mut seen) = (0u64, Vec::new(), Vec::new());
        while heard.len() < 30 || seen.len() < 6 {
            while coming.front().is_some_and(|(at, _)| *at <= now) {
                let (_, m) = coming.pop_front().unwrap();
                tx.send((Instant::now(), m)).unwrap();
            }
            match lanes.recv_timeout(Duration::ZERO) {
                Ok((_, Incoming::Machine(_, true, n))) => {
                    let waited = now - (1 + n * 5);
                    assert!(waited < PICTURE, "block {n} waited {waited} ms");
                    heard.push(n);
                }
                Ok((_, Incoming::Machine(_, false, n))) => {
                    seen.push(n);
                    now += PICTURE;
                }
                _ => now += 1,
            }
        }
        assert!(heard.is_sorted() && seen.is_sorted());
    }

    /// Sound stays in its order whichever way each block came, and so do the pictures.
    #[test]
    fn each_lane_keeps_its_order() {
        let block = || Frame {
            kind: kind::AUDIO,
            scrambled: false,
            version: 0,
            ext: Vec::new(),
            payload: Vec::new(),
        };
        let sealed = Frame {
            kind: crate::mcast::MESSAGE_KIND,
            payload: vec![MC_AUDIO_STREAM, 0, 0],
            ..block()
        };
        let ways = vec![
            picture(1),
            sound(1),
            Incoming::Tcp(1, Ok(Some(block()))),
            picture(2),
            sound(2),
            Incoming::Media(MediaKind::Audio, "udp", Ok(block()), 0),
            Incoming::Media(MediaKind::Audio, "multicast", Ok(sealed), 0),
            sound(3),
        ];
        assert_eq!(
            order(ways),
            ["s1", "-", "s2", "-", "-", "s3", "p1", "p2"],
            "all sound first, in its order"
        );
    }

    /// The hand-over to the source's shared memory, a new session and another source named by
    /// a route: sound that came after stays after, with the pictures before it, and sound
    /// that came before stays before.
    #[test]
    fn sound_does_not_pass_what_decides_whose_it_is() {
        let holds = [
            || said(r#"<x_idn_machine_from gen="1" pic="9" sound="2" sound_after="100"/>"#),
            || said(r#"<x_idn_machine gen="1" control="c"/>"#),
            || said(r#"<x_idn_mc_key stream="2"/>"#),
            || said(r#"<ndi_version video="5"/>"#),
            || said(r#"<ndi_routing name="B" ip="10.0.0.2:5961"/>"#),
            || said("no element"),
            || Incoming::Tcp(1, Ok(None)),
            || Incoming::Resolved(Err("not found".into())),
            || Incoming::RouterLook(None),
        ];
        for hold in holds {
            assert_eq!(
                order(vec![
                    picture(1),
                    sound(1),
                    picture(2),
                    hold(),
                    picture(3),
                    sound(2)
                ]),
                ["s1", "p1", "p2", "-", "s2", "p3"]
            );
        }
    }

    /// What comes all the time and says nothing of the sound doesn't hold it up.
    #[test]
    fn sound_passes_what_says_nothing_of_it() {
        let passed = [
            || said(r#"<x_idn_pong t="1" id="2" rt="3"/>"#),
            || said("<x_idn_sender_stats/>"),
            || said(r#"<score home="1" away="2"/>"#),
            || Incoming::Decoded,
        ];
        for m in passed {
            assert_eq!(order(vec![picture(1), m(), sound(1)]), ["s1", "p1", "-"]);
        }
    }
}
