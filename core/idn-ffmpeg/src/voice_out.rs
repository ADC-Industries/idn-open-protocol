//! An IDN Voice channel as an IDN source (spec/extensions/idn-voice.md §V.10): joined as a
//! listening program (a token of its own), each talker's Opus packets decoded and the
//! talkers mixed here (a client mixing for itself, as every app does), sent every frame
//! (the channel's: 20 ms, or 10 ms in the low latency modes, as its entry in `hello`'s and
//! later `channels` lists says, else the site's) as the sound of an
//! audio-only source ("HOST (NAME)") for a desk input or anything else. Who is talking
//! goes with it as `<idn_talkers>` metadata (idn-extensions.md §E.30). Run by
//! `idn-codec voice-out`, which the Site Manager starts for a channel set so.
//!
//! Each talker is played on the sound engine's parts ([`Desk`], idn_voice_audio::timed) by a
//! live desk's rules: each packet decoded as it comes, each talker at a delay of its own by
//! the time of the block it goes into, what is missing made up at its playing time (from the
//! next packet's FEC where it is there, else by Opus's loss concealment, for up to 60 ms). The
//! delay allows for the network the channel's jitter start (`jitter_start_ms` in `hello`'s and
//! later `channels` lists: in the low-latency modes already the smaller of it and the site's
//! `low_jitter_start_ms`), at most [`OUT_START_MAX_MS`], then as much as packets are found to
//! come late, and is let go of slowly; what waits longer (a burst after a drop) is caught up
//! on. A talker comes in and goes out with a short fade. The talkers are summed at unity, with
//! the engine's last stage behind the sum: never above −1 dBFS, never hard-clipped.
//!
//! While there is a sound clock the blocks are cut by it ([`Places`]): each begins at a sample
//! of its timeline, is sent when that sample's time comes, and says its number.

use idn_open_protocol::api::{
    AudioBlock, AudioOptions, Output, OutputConfig, Publisher, PublisherConfig, timestamp_at,
};
use idn_open_protocol::node::clock::{SoundClock, sound_clock};
use idn_open_protocol::ptp::mono_ns;
use idn_sound::time::{Account, Clock, Ns, SampleNo, length_ns, sample_at, start_of};
use idn_voice_audio::feed::{Event, Feed};
use idn_voice_audio::message::{
    ClientMessage, DEFAULT_LIMITS, Frames, JitterLimits, ServerMessage, TalkerEntry,
};
use idn_voice_audio::timed::out::{Speaker, SpeakerSettings};
use idn_voice_audio::timed::{TalkIn, TalkSettings, talk};
use idn_voice_audio::{AudioFrame, Decoder};
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// What is allowed for the network grows to this at most, ms, whatever the channel allows (a
/// live desk input: late sound is worse than a gap).
pub const OUT_MAX_MS: u32 = 300;
/// A talker idle this long is forgotten (its decoder with it).
const FORGET: Duration = Duration::from_secs(30);

/// How late a wait in the socket ends: it is counted in the system's ticks (1 to 4 ms, the
/// wait rounded up), so it is ended that much before the next block, and the rest slept
/// precisely.
struct Ticks {
    late: Duration,
}

impl Ticks {
    const MOST: Duration = Duration::from_millis(5);

    fn new() -> Ticks {
        Ticks {
            late: Duration::from_millis(2),
        }
    }

    /// How long to wait in the socket with the next block `left` away; `None`: it is too
    /// near for that.
    fn wait(&self, left: Duration) -> Option<Duration> {
        left.checked_sub(self.late)
            .filter(|w| *w >= Duration::from_millis(1))
    }

    /// A wait of `asked` that nothing ended took `took`: followed an eighth at a time.
    fn took(&mut self, asked: Duration, took: Duration) {
        let late = took
            .saturating_sub(asked)
            .clamp(Duration::from_millis(1), Ticks::MOST);
        self.late = (self.late * 7 + late) / 8;
    }
}

/// Samples a second of the source.
const RATE: u32 = 48_000;
/// Talkers played at once; past it the one quiet longest is let go.
const MAX_TALKERS: usize = 64;

/// A talker: where its packets arrive, and when the last did.
struct Arriving {
    into: TalkIn<Decoder>,
    last: Ns,
}

/// The talkers. Its times are this machine's steady clock's ([`mono_ns`]), given with every
/// call.
struct Desk {
    talkers: HashMap<(u8, u32), Arriving>,
    speaker: Speaker<(u8, u32)>,
}

impl Desk {
    fn new() -> Desk {
        let settings = SpeakerSettings {
            talkers: MAX_TALKERS,
            ..SpeakerSettings::default()
        };
        Desk {
            talkers: HashMap::new(),
            speaker: Speaker::new(2, RATE, settings),
        }
    }

    /// A packet of talker `key` came at `now`; a new talker keeps to `limits`.
    fn arrived(
        &mut self,
        key: (u8, u32),
        seq: u32,
        packet: Vec<u8>,
        limits: JitterLimits,
        now: Ns,
    ) -> io::Result<()> {
        if !self.talkers.contains_key(&key) {
            if self.talkers.len() >= MAX_TALKERS {
                let quietest = self.talkers.iter().min_by_key(|(_, t)| t.last);
                if let Some(old) = quietest.map(|(k, _)| *k) {
                    self.forget(old);
                }
            }
            // (Played as stereo: a mono talk on both sides, an IEM channel's stereo.)
            let settings = TalkSettings::desk(limits);
            let (mut into, out) = talk(Decoder::new(true)?, 2, RATE, settings)
                .ok_or_else(|| idn_common::err::other("a talker can't be played"))?;
            into.excused_by(self.speaker.still());
            if self.speaker.add(key, out, 1.0).is_some() {
                return Ok(());
            }
            self.talkers.insert(key, Arriving { into, last: now });
        }
        if let Some(t) = self.talkers.get_mut(&key) {
            t.last = now;
            t.into.arrived(seq, packet, now);
        }
        Ok(())
    }

    fn forget(&mut self, key: (u8, u32)) {
        self.talkers.remove(&key);
        self.speaker.remove(key);
    }

    fn set_limits(&mut self, limits: JitterLimits, now: Ns) {
        for t in self.talkers.values_mut() {
            t.into.set_limits(limits, now);
        }
    }

    /// The block of `n` samples due at `due`, both sides.
    fn block(&mut self, n: usize, due: Ns) -> (Vec<f32>, Vec<f32>) {
        let long = Ns::from(FORGET.as_nanos() as i64);
        let quiet = self.talkers.iter().find(|(_, t)| due - t.last > long);
        if let Some(old) = quiet.map(|(k, _)| *k) {
            self.forget(old);
        }
        // What is missing by now is made up before it is asked for.
        for t in self.talkers.values_mut() {
            if t.into.next_look(due) == Some(0) {
                t.into.tick(due);
            }
        }
        let (mut l, mut r) = (vec![0f32; n], vec![0f32; n]);
        // (Heard as it is sent: what a receiver adds is that receiver's to say.)
        self.speaker.pull(&mut [&mut l[..], &mut r[..]], due, 0);
        (l, r)
    }
}

/// How far the clock may lie from the count of samples before the count is set anew, ns.
const PLACE_OFF_NS: Ns = 1_000_000;

/// Where each block lies on the sound clock's timeline: right after the one before, while
/// the clock agrees.
#[derive(Default)]
struct Places {
    /// The clock counted on, and the next block's first sample.
    next: Option<(Clock, SampleNo)>,
}

impl Places {
    /// The number of the first of `n` samples due at `due` (steady time), and when the
    /// block after them is due.
    fn take(&mut self, due: i64, n: usize, c: &SoundClock) -> (SampleNo, i64) {
        let site = c.mapping.site(due);
        let place = self
            .next
            .filter(|(clock, next)| {
                clock.same_as(&c.clock) && (start_of(*next, RATE) - site).abs() <= PLACE_OFF_NS
            })
            .map_or_else(
                // (The nearest.)
                || sample_at(site + Ns::from(length_ns(1, RATE) / 2), RATE),
                |(_, next)| next,
            );
        let next = place + n as i64;
        self.next = Some((c.clock, next));
        (place, c.mapping.mono(start_of(next, RATE)))
    }
}

/// The jitter settings a Voice message gives: the site's (its `link` block: `hello`,
/// `settings`, `link`) and each channel's (`hello`'s and `channels`' lists, by id).
fn jitter_settings(
    m: &ServerMessage,
    site: &mut JitterLimits,
    each: &mut HashMap<u64, JitterLimits>,
) {
    if let ServerMessage::Hello { jitter, .. }
    | ServerMessage::Settings { jitter, .. }
    | ServerMessage::Link { jitter } = m
        && let Some(l) = jitter
    {
        *site = *l;
    }
    if let ServerMessage::Hello { channels, .. } | ServerMessage::Channels { channels } = m
        && let Some(list) = channels
    {
        *each = list
            .iter()
            .filter_map(|c| Some((c.id, c.jitter?)))
            .collect();
    }
}

/// The most a talker is held before it plays, ms: a channel's or site's start (sized for
/// handsets on mobile networks, 200 by default) no more than this for the desk's feed.
pub const OUT_START_MAX_MS: u32 = 40;

/// What a talker keeps to: the channel's settings (else the site's), the maximum no more than
/// [`OUT_MAX_MS`] and not below the start.
fn effective(
    channel: Option<u64>,
    site: JitterLimits,
    each: &HashMap<u64, JitterLimits>,
) -> JitterLimits {
    let (start, max) = channel.and_then(|c| each.get(&c).copied()).unwrap_or(site);
    // (The desk is on the site's network: started at most `OUT_START_MAX_MS`, grown by
    // itself when the network needs it, not at a handset's start.)
    let start = start.clamp(1, OUT_START_MAX_MS);
    (start, max.min(OUT_MAX_MS).max(start))
}

/// How often the talkers are sent again unchanged, for receivers that connected since.
const TALKERS_AGAIN: Duration = Duration::from_secs(2);

/// How long the last `<idn_talkers/>` (nobody) is given to go out before the source
/// closes.
const FAREWELL: Duration = Duration::from_millis(150);

/// The longest `<idn_talkers>` element sent: receivers drop longer ones (§E.30), so the
/// names that would pass it are left out.
const TALKERS_MOST: usize = 4096;

/// The `<idn_talkers>` element for `talkers` (§E.30), each (name, lasting id): a
/// `<talker name="…" id="…"/>`, both escaped as XML attributes, `id` left out where the
/// talker has none; `<idn_talkers/>` for nobody. Talkers that would take it past
/// [`TALKERS_MOST`] bytes are left out.
pub(crate) fn talkers_xml(talkers: &[(String, Option<String>)]) -> String {
    const END: &str = "</idn_talkers>";
    let mut x = String::from("<idn_talkers>");
    let mut any = false;
    for (n, id) in talkers {
        let t = match id {
            Some(id) => format!(
                "<talker name=\"{}\" id=\"{}\"/>",
                attr_escape(n),
                attr_escape(id)
            ),
            None => format!("<talker name=\"{}\"/>", attr_escape(n)),
        };
        if x.len() + t.len() + END.len() > TALKERS_MOST {
            break;
        }
        x.push_str(&t);
        any = true;
    }
    if !any {
        return "<idn_talkers/>".to_owned();
    }
    x.push_str(END);
    x
}

/// Text as an XML attribute value (in double quotes): the five markup characters as
/// entities, and control characters (which XML 1.0 can't carry) as spaces.
fn attr_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&apos;"),
            c if (c as u32) < 0x20 => o.push(' '),
            c => o.push(c),
        }
    }
    o
}

/// Runs until `stop` or the connection ends: `url` the Voice WebSocket, `token` this
/// program's, `name` the source's name. However it ends (stopped, the server's Close,
/// the connection lost), `<idn_talkers/>` goes last: receivers don't keep showing who
/// talked (§E.30.3; a receiver also forgets talkers not repeated for a while, for a
/// program that dies without it).
pub fn run(url: &str, token: &str, name: &str, stop: &AtomicBool) -> io::Result<()> {
    let mut feed = Feed::connect(url, token)?;
    let publisher = Publisher::new(PublisherConfig::default())?;
    let out = Output::new(&publisher, OutputConfig::new(name))?;
    // (Little work a block, and it always sleeps: real-time where that is allowed at once.)
    let real_time = idn_common::rt::audio_this_thread_quick();
    let r = serve(&mut feed, &out, stop);
    if real_time {
        idn_common::rt::normal_this_thread();
    }
    if out.send_metadata(&talkers_xml(&[])).is_ok() {
        std::thread::sleep(FAREWELL);
    }
    if r.is_ok() {
        feed.close();
    }
    r
}

/// The channel's sound and talkers on `out` until `stop` or the connection ends.
fn serve(feed: &mut Feed, out: &Output, stop: &AtomicBool) -> io::Result<()> {
    // The frame lengths from the hello; this program's channel from it, or from the
    // `joined` the server sends when it puts the program in its channel (after the hello).
    let hello = feed.wait_hello()?;
    let mut frames = Frames::default();
    if let Some(h) = &hello {
        frames.learn(h);
    }
    let mut channel: Option<u64> = match &hello {
        Some(ServerMessage::Hello { joined, .. }) => *joined,
        _ => None,
    };
    let mut frame = frames.of(channel);
    // The jitter settings: the site's, each channel's, and those the talkers keep to now.
    let mut site_limits = DEFAULT_LIMITS;
    let mut each_limits: HashMap<u64, JitterLimits> = HashMap::new();
    if let Some(h) = &hello {
        jitter_settings(h, &mut site_limits, &mut each_limits);
    }
    let mut limits = effective(channel, site_limits, &each_limits);
    let mut desk = Desk::new();
    let mut places = Places::default();
    // One moment on both of the steady clocks used here.
    let (zero, zero_ns) = (Instant::now(), mono_ns());
    // Who talks (sid, name, key) as the server last said; the element for them, and the
    // one last sent and when.
    let mut talking: Vec<TalkerEntry> = Vec::new();
    let mut talkers_now = talkers_xml(&[]);
    let mut sent_talkers: Option<(String, Instant)> = None;
    // When the next block is due: one frame after the last, by the clock.
    let mut due = Instant::now();
    let mut pinged = Instant::now();
    let mut ticks = Ticks::new();
    // Whether the socket was read since the last block: it is once a block at least.
    let mut read = false;
    while !stop.load(Ordering::Relaxed) {
        let period = Duration::from_millis(u64::from(frame));
        // Plain WebSocket: woken by a packet, or shortly before the next block is due (at
        // least 1 ms: a zero timeout is refused); not every few ms in between. Then slept
        // until it is due, to well under a millisecond.
        let left = due.saturating_duration_since(Instant::now());
        let wait = match ticks.wait(left) {
            Some(w) => Some(w.min(period)),
            None if !read => Some(Duration::from_millis(1)),
            None => None,
        };
        let event = if let Some(w) = wait {
            read = true;
            feed.set_wait(w)?;
            let from = Instant::now();
            let e = feed.recv()?;
            if e == Event::Nothing {
                ticks.took(w, from.elapsed());
            }
            e
        } else {
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
            Event::Nothing
        };
        match event {
            // Sound, either packet length (the browser's 20 ms beside 10 ms clients): each
            // packet says its own.
            Event::Sound(b) => {
                if let Some(f) = AudioFrame::parse(&b)
                    && !f.packet.is_empty()
                    && (f.kind == 1 || f.kind == 3)
                {
                    // (A talk is kind 1, an IEM channel's sound 3 with talker 0.)
                    let key = (f.kind, f.talker);
                    desk.arrived(key, f.seq, f.packet.to_vec(), limits, Ns::from(mono_ns()))?;
                }
            }
            Event::Message { message, .. } => {
                if let ServerMessage::Joined { channel: c } = &message
                    && channel.is_none()
                {
                    channel = *c;
                }
                // The channel's (or the site's) frame length changed: the blocks follow
                // from the next one.
                frames.learn(&message);
                frame = frames.of(channel);
                // The jitter settings changed (the latency mode, the channel's own): the
                // talkers keep to the new ones.
                jitter_settings(&message, &mut site_limits, &mut each_limits);
                let now = effective(channel, site_limits, &each_limits);
                if now != limits {
                    limits = now;
                    desk.set_limits(limits, Ns::from(mono_ns()));
                }
                if let Some(t) = message.talkers_in(channel)
                    && t != talking
                {
                    talking = t.to_vec();
                    let who: Vec<(String, Option<String>)> = talking
                        .iter()
                        .map(|t| (t.name.clone(), t.key.clone()))
                        .collect();
                    talkers_now = talkers_xml(&who);
                }
            }
            Event::Closed => return Ok(()),
            Event::Nothing => {}
        }
        // Who talks, on its Output: when it changes, and again every 2 s.
        let send = match &sent_talkers {
            Some((last, at)) => *last != talkers_now || at.elapsed() >= TALKERS_AGAIN,
            None => true,
        };
        if send {
            let _ = out.send_metadata(&talkers_now);
            sent_talkers = Some((talkers_now.clone(), Instant::now()));
        }
        // Held up (a stall, the machine suspended): carried on from now, not a burst of
        // every block missed sent at once.
        if Instant::now().saturating_duration_since(due) > Duration::from_millis(200) {
            due = Instant::now();
        }
        // Every frame by the clock: each talker's part of it summed, sent.
        if Instant::now() >= due {
            let at = due;
            due += period;
            read = false;
            let n = 48 * frame as usize;
            // (`due` was set to a later moment than `zero`.)
            let at_ns = zero_ns + at.saturating_duration_since(zero).as_nanos() as i64;
            let mut options = AudioOptions {
                timestamp: Some(timestamp_at(at_ns)),
                ..AudioOptions::default()
            };
            if let Some(c) = sound_clock() {
                let (first, next) = places.take(at_ns, n, &c);
                options.account = Some(Account::taken(first, RATE, c.clock));
                options.paced_by_site = matches!(c.clock, Clock::Site(_));
                due = zero + Duration::from_nanos((next - zero_ns).max(0) as u64);
            }
            let (l, r) = desk.block(n, Ns::from(at_ns));
            let _ = out.send_audio(AudioBlock::new(RATE, vec![l, r]), options);
        }
        if pinged.elapsed() > Duration::from_secs(10) {
            feed.send(ClientMessage::Ping)?;
            pinged = Instant::now();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The wait in the socket ends before the block by as much as such waits end late, a
    /// millisecond to five, and isn't begun with less than a millisecond of it left.
    #[test]
    fn the_socket_s_wait_ends_before_the_block() {
        let ms = Duration::from_millis;
        let mut t = Ticks::new();
        assert_eq!(t.wait(ms(10)), Some(ms(8)));
        assert_eq!(t.wait(ms(2)), None);
        assert_eq!(t.wait(Duration::ZERO), None);
        for _ in 0..100 {
            t.took(ms(8), ms(12));
        }
        let w = t.wait(ms(10)).unwrap();
        assert!(w >= ms(6) && w < ms(7), "{w:?}");
        for _ in 0..100 {
            t.took(ms(8), ms(500));
        }
        assert!(t.wait(ms(10)).unwrap() >= ms(5), "five at most");
        for _ in 0..100 {
            t.took(ms(8), ms(8));
        }
        assert!(t.wait(ms(10)).unwrap() <= ms(9), "one at least");
    }

    /// Blocks follow each other on the clock's timeline without a sample between them, also
    /// while the clock is steered; after a stall, or on another clock, the place is found
    /// anew.
    #[test]
    fn blocks_are_numbered_by_the_clock() {
        let clock = |ahead: Ns, rate: f64, id: u64| SoundClock {
            mapping: idn_open_protocol::ptp::Mapping {
                mono_ns: 0,
                site_ns: 1_000_000_000_000 + ahead,
                rate,
            },
            clock: Clock::Site(id),
        };
        let mut p = Places::default();
        let (first, mut due) = p.take(0, 480, &clock(0, 1.0, 7));
        assert_eq!(first, 48_000_000);
        assert_eq!(due, 10_000_000);
        // A clock 100 parts in a million fast: a second of its samples in a little less.
        let c = clock(0, 1.0001, 7);
        for k in 1..100 {
            let (n, next) = p.take(due, 480, &c);
            assert_eq!(n, first + k * 480);
            due = next;
        }
        assert!((due - 999_900_010).abs() < 1_000, "{due}");
        // Steered by a tenth of a millisecond: no number is left out.
        let (n, _) = p.take(due, 480, &clock(100_000, 1.0001, 7));
        assert_eq!(n, first + 48_000);
        // Half a second later than it should be, and on another clock.
        let (n, _) = p.take(due + 510_000_000, 480, &c);
        assert!((n - (first + 72_480)).abs() <= 3, "{n}");
        let (n, _) = p.take(due, 480, &clock(5_000_000_000, 1.0001, 8));
        assert!((n - (first + 288_000)).abs() <= 1, "{n}");
    }

    /// A talker is heard on both sides by the time of the blocks, a lost packet is covered by
    /// the codec before the playing end asks for it, and a talker quiet for long is let go.
    /// (No time passes.)
    #[test]
    fn a_talker_is_heard_and_a_lost_packet_covered() {
        use idn_voice_audio::{Encoder, EncoderConfig};
        const MS: Ns = 1_000_000;
        let mut coder = Encoder::new(EncoderConfig::handset(RATE, 10)).unwrap();
        let mut desk = Desk::new();
        let mut heard = Vec::new();
        // What the playing end found missing: it would cover that by itself.
        let missing = |desk: &Desk| {
            let talker = desk.speaker.talker((1, 9)).unwrap();
            talker.player().missing(0).unwrap().missing_samples
        };
        let mut before = 0;
        for k in 0..100u32 {
            if k == 50 {
                before = missing(&desk);
            }
            let pcm: Vec<f32> = (0..960)
                .map(|i| (k * 960 + i) as f32 / 48_000.0 * 500.0)
                .map(|turns| 0.3 * (std::f32::consts::TAU * turns.fract()).sin())
                .collect();
            let packet = coder.encode(&pcm).unwrap().to_vec();
            let now = Ns::from(k) * 20 * MS;
            if k != 60 {
                desk.arrived((1, 9), k, packet, (20, 300), now).unwrap();
            }
            for half in 0..2 {
                let (l, r) = desk.block(480, now + half * 10 * MS);
                let apart = l
                    .iter()
                    .zip(&r)
                    .fold(0f32, |m, (l, r)| m.max((l - r).abs()));
                assert!(apart < 1e-4, "a mono talk on both sides: {apart}");
                heard.push((l.iter().map(|x| x * x).sum::<f32>() / 480.0).sqrt());
            }
        }
        assert_eq!(missing(&desk), before);
        // From half a second on, every 10 ms of it. The tone's level is 0.21. A tone that
        // never changes is noise to the coder: it sends nothing to rebuild a packet from, and
        // what the decoder makes up falls to between 0.028 and 0.038 within its 20 ms. (Speech
        // keeps most of its level.) With no cover at all 10 ms would be silent.
        let quietest = heard[50..].iter().fold(f32::MAX, |a, b| a.min(*b));
        assert!(quietest > 0.02, "a hole: {quietest}");
        assert_eq!(desk.talkers[&(1, 9)].into.counters().lost, 1);
        desk.block(480, 40_000 * MS);
        assert!(desk.talkers.is_empty());
        assert_eq!(desk.speaker.delays().count(), 0);
    }

    /// The element: names and ids escaped, no `id` where a talker has none, nobody as an
    /// empty one, and never past the limit.
    #[test]
    fn talkers_are_an_element() {
        assert_eq!(talkers_xml(&[]), "<idn_talkers/>");
        assert_eq!(
            talkers_xml(&[
                ("Alice".into(), Some("alice".into())),
                ("Bob \"B\" <&>'\n".into(), None),
                ("Phone".into(), Some("handset:7<&\"".into())),
            ]),
            "<idn_talkers><talker name=\"Alice\" id=\"alice\"/>\
             <talker name=\"Bob &quot;B&quot; &lt;&amp;&gt;&apos; \"/>\
             <talker name=\"Phone\" id=\"handset:7&lt;&amp;&quot;\"/></idn_talkers>"
        );
        // A receiver that reads the name alone still finds it, the id beside it.
        let x = talkers_xml(&[("Phone".into(), Some("handset:7".into()))]);
        let e = idn_open_protocol::xml::parse(&x).unwrap();
        let t = e.children_named("talker").next().unwrap();
        assert_eq!(
            (t.attr("name"), t.attr("id")),
            (Some("Phone"), Some("handset:7"))
        );
        let many: Vec<(String, Option<String>)> = (0..500)
            .map(|i| (format!("Talker number {i}"), Some(format!("handset:{i}"))))
            .collect();
        let x = talkers_xml(&many);
        assert!(x.len() <= TALKERS_MOST, "{} bytes", x.len());
        assert!(x.ends_with("</idn_talkers>"));
        assert!(idn_open_protocol::xml::parse(&x).is_some());
    }

    /// The jitter settings: the channel's own where the channel list gives it, else the
    /// site's; the maximum within OUT_MAX_MS.
    #[test]
    fn jitter_settings_from_messages() {
        let mut site = DEFAULT_LIMITS;
        let mut each = HashMap::new();
        let read = |v: serde_json::Value| ServerMessage::from_json(&v);
        let hello = read(
            json!({"t": "hello", "link": {"jitter_start_ms": 20, "jitter_max_ms": 2000},
            "channels": [{"id": 4, "jitter_start_ms": 60, "jitter_max_ms": 250},
                         {"id": 5, "jitter_start_ms": 20, "jitter_max_ms": 2000}]}),
        );
        jitter_settings(&hello, &mut site, &mut each);
        assert_eq!(site, (20, 2000));
        // (Started at most OUT_START_MAX_MS: the desk's feed.)
        assert_eq!(effective(Some(4), site, &each), (OUT_START_MAX_MS, 250));
        assert_eq!(effective(Some(5), site, &each), (20, OUT_MAX_MS));
        assert_eq!(effective(None, site, &each), (20, OUT_MAX_MS));
        let settings =
            read(json!({"t": "settings", "link": {"jitter_start_ms": 200, "jitter_max_ms": 2000}}));
        jitter_settings(&settings, &mut site, &mut each);
        assert_eq!(
            effective(Some(9), site, &each),
            (OUT_START_MAX_MS, OUT_MAX_MS)
        );
        assert_eq!(each.len(), 2, "channels kept until a list comes");
    }
}
