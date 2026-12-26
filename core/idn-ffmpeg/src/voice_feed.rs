//! An IEM channel's feed for IDN Voice (spec/extensions/idn-voice.md §V.9): an IDN source's
//! sound received (no pictures; an NDI|HX source's AAC decoded; `SOURCE|ch=N` takes
//! channels N and N+1), encoded once as Opus (stereo, 96 kbit/s, in the channel's frames
//! as the server's channel lists give them: 20 ms, or 10 ms in the low latency modes; the
//! site's where not listed) through the
//! one source-to-Opus step ([`crate::opus_feed`]) and sent into the channel over Voice's
//! WebSocket as a program with a feed token. The server forwards it to the channel's
//! members. Run by `idn-codec voice-feed`, which the Site Manager starts next to itself.

use crate::opus_feed::{OpusFeed, source_and_channel};
use idn_open_protocol::input::{Input, InputConfig};
use idn_voice_audio::feed::{Event, Feed};
use idn_voice_audio::message::{ClientMessage, Frames, ServerMessage};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use idn_common::err::other as err;

/// An IEM channel's feed's bitrate, kbit/s (stereo).
const FEED_KBPS: u32 = 96;

/// The loudness (RMS, about −42 dBFS) that opens a talk source's talk.
const VOX_OPENS: f32 = 0.008;
/// How long a talk source's talk is held after its sound falls, or stops coming.
const VOX_HOLD: Duration = Duration::from_millis(600);
/// How long a talk source waits to ask again once the server ended or refused its talk.
const VOX_AGAIN: Duration = Duration::from_secs(1);

/// How often the server is read while it has nothing to say. Each such read waits a socket
/// timeout, a millisecond asked and up to several given (the system's tick).
const SERVER_EVERY: Duration = Duration::from_millis(20);

/// When the server is read next: not before every block of the source's. (It was: where the
/// wait was longer than a block, the feed fell behind for good and lost sound.)
struct Reads(Option<Instant>);

impl Reads {
    fn due(&self, now: Instant) -> bool {
        self.0.is_none_or(|at| now >= at)
    }

    /// Read at `now`: again in a while when it had nothing, at once when it had something
    /// (more may wait, and a read of it doesn't).
    fn read(&mut self, now: Instant, nothing: bool) {
        self.0 = nothing.then_some(now + SERVER_EVERY);
    }
}

/// A talk source's voice switch: when it talks.
struct Vox {
    open_until: Option<Instant>,
    talking: bool,
    /// Not asked for before this (the server ended or refused the talk).
    again_at: Instant,
}

impl Vox {
    fn new(now: Instant) -> Vox {
        Vox {
            open_until: None,
            talking: false,
            again_at: now,
        }
    }

    /// The server ended the talk or refused it (a half-duplex limit, the floor busy or
    /// taken): asked for again in a moment, while the sound goes on.
    fn ended(&mut self, now: Instant) {
        self.talking = false;
        self.again_at = now + VOX_AGAIN;
    }

    /// The sound that came (none: the source sent nothing), at every turn of the feed's
    /// loop: `Some(on)` when the talk starts or ends. A source that stops sending (a desk
    /// switched off or unplugged) ends it like one gone quiet.
    fn turn(&mut self, channels: &[Vec<f32>], now: Instant) -> Option<bool> {
        let n: usize = channels.iter().map(Vec::len).sum();
        let square = channels.iter().flatten().map(|v| v * v).sum::<f32>();
        if (square / n.max(1) as f32).sqrt() > VOX_OPENS {
            self.open_until = Some(now + VOX_HOLD);
        }
        let open = self.open_until.is_some_and(|t| now < t);
        if open == self.talking || (open && now < self.again_at) {
            return None;
        }
        self.talking = open;
        Some(open)
    }
}

/// Feeds `source` (`SOURCE` or `SOURCE|ch=N`) to the Voice server at `url` (`ws://127.0.0.1:PORT/voice/ws`) with
/// `token` until `stop` or the connection ends. `vox`: a Walkie-Talkie channel's number,
/// talked into only while there is sound (§V.10: the desk's talkback), else an IEM
/// channel's feed, always on.
pub fn run(
    source: &str,
    url: &str,
    token: &str,
    vox: Option<u32>,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut feed = Feed::connect(url, token)?;
    // The frame length the channel's encoders use, from the hello (and later messages): a
    // talk source's channel is `vox`, an IEM feed's the one it was put in.
    let hello = feed.wait_hello()?;
    let mut frames = Frames::default();
    if let Some(h) = &hello {
        frames.learn(h);
    }
    let mut channel = match (vox, &hello) {
        (Some(c), _) => Some(u64::from(c)),
        (None, Some(ServerMessage::Hello { joined, .. })) => *joined,
        _ => None,
    };
    let mut frame = frames.of(channel);
    // A short wait for the server, now and then ([`Reads`]): the source's blocks are the
    // pace.
    feed.set_wait(Duration::from_millis(1))?;
    let (name, first) = source_and_channel(source);
    let input = Input::open(InputConfig {
        receiver_name: "IDN Voice IEM feed".into(),
        receive_video: false,
        queue: 8,
        // (Made Opus for the radios: lossless would only double the network's load.)
        lossless_audio: false,
        // The two channels it plays, not all of a desk's sent and decoded.
        audio_channels: Some(vec![first as u16, first as u16 + 1]),
        ..InputConfig::new(name)
    })?;
    let mut opus = OpusFeed::new(name, first, FEED_KBPS, frame);
    let mut last_sent = Instant::now();
    let mut switch = Vox::new(Instant::now());
    let mut reads = Reads(None);
    while !stop.load(Ordering::Relaxed) {
        // What the server says: its talk ended or refused is heeded; the rest (the hello,
        // pongs) let go; a closed socket ends it.
        // (An always-on feed's recording is rolled over every ten minutes, §V.9: the talk is
        // started again at once, and that is no end.)
        let said = if reads.due(Instant::now()) {
            let said = feed.recv()?;
            reads.read(Instant::now(), matches!(said, Event::Nothing));
            said
        } else {
            Event::Nothing
        };
        match said {
            Event::Closed => return Ok(()),
            Event::Message { message, text } => {
                if let ServerMessage::Joined { channel: c } = &message
                    && channel.is_none()
                {
                    channel = *c;
                }
                // The channel's (or the site's) frame length changed: the same encoder in
                // the new length, from its next packet (one stream: the listeners'
                // decoders run on).
                frames.learn(&message);
                frame = frames.of(channel);
                if message.ends_talk() {
                    if vox.is_none() {
                        // An IEM feed's talk is for good: started again with a new
                        // connection (the Site Manager runs this again).
                        return Err(err(format!("the server ended the feed: {text}")));
                    }
                    switch.ended(Instant::now());
                }
            }
            Event::Sound(_) | Event::Nothing => {}
        }
        opus.set_frame_ms(frame);
        let channels = match input.recv(Duration::from_millis(u64::from(frame))) {
            Some(ev) => opus.sound(&ev)?,
            None => Vec::new(),
        };
        if let Some(c) = vox
            && let Some(on) = switch.turn(&channels, Instant::now())
        {
            feed.send(if on {
                ClientMessage::TalkOn { channel: c }
            } else {
                ClientMessage::TalkOff
            })?;
            last_sent = Instant::now();
        }
        // (Encoded always, so the encoder's state runs on; sent while the VOX is open.)
        let send = vox.is_none() || switch.talking;
        for pkt in opus.encode(&channels)? {
            if !send {
                continue;
            }
            feed.send_sound(&pkt)?;
            last_sent = Instant::now();
        }
        // Silence from the source: still there (the server ends a quiet session at 30 s).
        if last_sent.elapsed() > Duration::from_secs(10) {
            feed.send(ClientMessage::Ping)?;
            last_sent = Instant::now();
        }
    }
    feed.close();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A talk source that stops sending in the middle of its talk ends it once the hold
    /// is over, as one gone quiet does; it talks again with its next sound.
    #[test]
    fn a_source_that_stops_sending_ends_its_talk() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let loud = [vec![0.1; 480], vec![0.1; 480]];
        let mut v = Vox::new(t);
        assert_eq!(v.turn(&[], t), None, "nothing came yet");
        assert_eq!(v.turn(&loud, t), Some(true));
        assert_eq!(v.turn(&loud, t + ms(20)), None);
        // No block at all from here on.
        assert_eq!(v.turn(&[], t + ms(500)), None, "held");
        assert_eq!(v.turn(&[], t + ms(620)), Some(false));
        assert_eq!(v.turn(&[], t + ms(640)), None, "said once");
        assert_eq!(v.turn(&loud, t + ms(5000)), Some(true));
        // Silent blocks the same.
        assert_eq!(v.turn(&[vec![0.0; 480]], t + ms(5600)), Some(false));
    }

    /// The server is read now and then while it is silent, not before every block; what it
    /// has to say is read to its end.
    #[test]
    fn a_silent_server_is_read_now_and_then() {
        let t = Instant::now();
        let mut r = Reads(None);
        assert!(r.due(t));
        // Blocks of 1.33 ms, each read of the silent server taking 4 ms.
        let (mut now, mut waited) = (t, Duration::ZERO);
        while now < t + Duration::from_secs(1) {
            if r.due(now) {
                let wait = Duration::from_millis(4);
                (now, waited) = (now + wait, waited + wait);
                r.read(now, true);
            }
            now += Duration::from_micros(1_333);
        }
        assert!(
            waited < Duration::from_millis(200),
            "{waited:?} of a second"
        );
        r.read(now, false);
        assert!(r.due(now), "more may wait");
    }

    /// A talk the server ended is asked for again a second later, not at once.
    #[test]
    fn an_ended_talk_is_asked_for_again_in_a_moment() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let loud = [vec![0.1; 480]];
        let mut v = Vox::new(t);
        assert_eq!(v.turn(&loud, t), Some(true));
        v.ended(t + ms(100));
        assert_eq!(v.turn(&loud, t + ms(200)), None);
        assert_eq!(v.turn(&loud, t + ms(1100)), Some(true));
    }
}
