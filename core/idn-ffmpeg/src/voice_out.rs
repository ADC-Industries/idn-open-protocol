//! An IDN Voice channel as an IDN source (spec/extensions/idn-voice.md §V.10): joined as a
//! listening program (a token of its own), each talker's Opus packets decoded and the
//! talkers mixed here (a client mixing for itself, as every app does), sent every frame
//! (the channel's: 20 ms, or 10 ms in the low latency modes, as its entry in `hello`'s and
//! later `channels` lists says, else the site's) as the sound of an
//! audio-only source ("HOST (NAME)") for a desk input or anything else. Who is talking
//! goes with it as `<idn_talkers>` metadata (idn-extensions.md §E.30). Run by
//! `idn-codec voice-out`, which the Site Manager starts for a channel set so.
//!
//! Each talker is an idn-voice-audio [`Talker`] played by a live desk's rules
//! ([`TalkerPolicy::DESK`]; its jitter buffer by the frame header's `seq`): it starts at
//! the channel's jitter start (`jitter_start_ms` in `hello`'s and later `channels` lists:
//! in the low-latency modes already the smaller of it and the site's
//! `low_jitter_start_ms`), at most [`OUT_START_MAX_MS`]; conceals a lost or late frame
//! with Opus's loss concealment (FEC from the next packet where it is there) for up to
//! 60 ms, grows after an underrun and shrinks back slowly, and catches up when more waits
//! than its target (a burst after a drop, a phone whose clock runs fast). A talker comes
//! in and goes out with a short fade. The talkers are summed at unity and the sum goes
//! through idn-voice-audio's soft [`Limiter`]: never above −1 dBFS, never hard-clipped.

use idn_open_protocol::api::{
    AudioBlock, AudioOptions, Output, OutputConfig, Publisher, PublisherConfig,
};
use idn_voice_audio::{AudioFrame, Limiter, Talker, TalkerPolicy};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tungstenite::Message;
use tungstenite::stream::MaybeTlsStream;

use idn_common::err::other as err;

/// The Voice WebSocket as the programs hold it.
pub(crate) type Socket = tungstenite::WebSocket<MaybeTlsStream<TcpStream>>;

/// A talker's jitter buffer grows to this at most, ms, whatever the channel allows (a live
/// desk input: late sound is worse than a gap).
pub const OUT_MAX_MS: u32 = 300;
/// The jitter settings when the server gave none, ms (the site's defaults, §V.13.8).
const DEFAULT_LIMITS: (u32, u32) = (200, 2_000);
/// A talker idle this long is forgotten (its decoder with it).
const FORGET: Duration = Duration::from_secs(30);

/// A talker and when it last sent.
struct Heard {
    talker: Talker,
    last: Instant,
}

impl Heard {
    fn new(limits: (u32, u32)) -> io::Result<Heard> {
        Ok(Heard {
            // (Played as stereo: a mono talk on both sides, an IEM channel's stereo.)
            talker: Talker::new(false, true, limits, TalkerPolicy::DESK)?,
            last: Instant::now(),
        })
    }
}

/// The jitter settings (start, max), ms, in a channel list entry; `None` without a start.
fn limits_in(c: &serde_json::Value) -> Option<(u32, u32)> {
    let start = c["jitter_start_ms"].as_u64()?.min(u64::from(u32::MAX)) as u32;
    let max = c["jitter_max_ms"]
        .as_u64()
        .map_or(DEFAULT_LIMITS.1, |m| m.min(u64::from(u32::MAX)) as u32);
    Some((start, max))
}

/// The jitter settings a Voice message gives: the site's (its `link` block: `hello`,
/// `settings`, `link`) and each channel's (`hello`'s and `channels`' lists, by id).
fn jitter_settings(
    v: &serde_json::Value,
    site: &mut (u32, u32),
    each: &mut HashMap<u64, (u32, u32)>,
) {
    if let Some(l) = limits_in(&v["link"]) {
        *site = l;
    }
    if (v["t"] == "hello" || v["t"] == "channels")
        && let Some(list) = v["channels"].as_array()
    {
        each.clear();
        for c in list {
            if let (Some(id), Some(l)) = (c["id"].as_u64(), limits_in(c)) {
                each.insert(id, l);
            }
        }
    }
}

/// The most a talker is held before it plays, ms: a channel's or site's start (sized for
/// handsets on mobile networks, 200 by default) no more than this for the desk's feed.
pub const OUT_START_MAX_MS: u32 = 40;

/// What a talker's jitter buffer keeps to: the channel's settings (else the site's), the
/// maximum no more than [`OUT_MAX_MS`] and not below the start.
fn effective(
    channel: Option<u64>,
    site: (u32, u32),
    each: &HashMap<u64, (u32, u32)>,
) -> (u32, u32) {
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

/// The frame length `frame_ms` in a Voice message or a channel list entry, ms: 10 or 20;
/// `None` without one.
fn frame_ms(v: &serde_json::Value) -> Option<u32> {
    match v["frame_ms"].as_u64() {
        Some(10) => Some(10),
        Some(20) => Some(20),
        _ => None,
    }
}

/// The frame lengths sound is coded in (§V.8): the site's (`frame_ms` at the top of
/// `hello` and `settings`) and each channel's (its own mode's, else the site's: `frame_ms`
/// in `hello`'s and `channels`' lists, by id). Packets of either length are decoded by
/// their own; this is the length to code (an IEM feed) and to send blocks in (voice-out).
pub(crate) struct Frames {
    site: u32,
    each: HashMap<u64, u32>,
}

impl Frames {
    /// 20 ms (the standard mode) until a message says otherwise.
    pub(crate) fn new() -> Frames {
        Frames {
            site: 20,
            each: HashMap::new(),
        }
    }

    /// What a server message says of them.
    pub(crate) fn learn(&mut self, v: &serde_json::Value) {
        if (v["t"] == "hello" || v["t"] == "settings")
            && let Some(f) = frame_ms(v)
        {
            self.site = f;
        }
        if (v["t"] == "hello" || v["t"] == "channels")
            && let Some(list) = v["channels"].as_array()
        {
            self.each = list
                .iter()
                .filter_map(|c| Some((c["id"].as_u64()?, frame_ms(c)?)))
                .collect();
        }
    }

    /// Channel `channel`'s frame length (not known or not listed: the site's), ms.
    pub(crate) fn of(&self, channel: Option<u64>) -> u32 {
        channel
            .and_then(|c| self.each.get(&c).copied())
            .unwrap_or(self.site)
    }
}

/// This program's channel from its `hello` (the first it joined), if there.
pub(crate) fn hello_channel(hello: &serde_json::Value) -> Option<u64> {
    hello["joined"].as_array()?.first()?["channel"].as_u64()
}

/// Waits up to 3 s for the server's `hello` (the messages before it are only looked at
/// for their frame length) and returns it; `None` if it didn't come in time.
pub(crate) fn wait_hello(ws: &mut Socket) -> io::Result<Option<serde_json::Value>> {
    let until = Instant::now() + Duration::from_secs(3);
    if let MaybeTlsStream::Plain(s) = ws.get_ref() {
        s.set_read_timeout(Some(Duration::from_millis(100)))?;
    }
    while Instant::now() < until {
        match ws.read() {
            Ok(Message::Text(t)) => {
                let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
                if v["t"] == "hello" {
                    return Ok(Some(v));
                }
            }
            Ok(Message::Close(_)) => return Err(err("the server closed the connection")),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(err(e)),
        }
    }
    Ok(None)
}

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

/// A talker as a `talkers` message gives it: (sid, name, lasting key).
type Talking = (u64, String, Option<String>);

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

/// Who talks, from a `talkers` message (`{"t":"talkers","channel":c,"talkers":
/// [{"sid","name","key"}]}`) for channel `ours` (any channel while it isn't known yet), in
/// the server's order: (sid, name, lasting key; `None` where null, empty or not given);
/// `None` for another channel's or a message that isn't one.
fn talkers_of(v: &serde_json::Value, ours: Option<u64>) -> Option<Vec<Talking>> {
    if v["t"] != "talkers" {
        return None;
    }
    if let Some(c) = ours
        && v["channel"].as_u64() != Some(c)
    {
        return None;
    }
    Some(
        v["talkers"]
            .as_array()?
            .iter()
            .map(|t| {
                (
                    t["sid"].as_u64().unwrap_or(0),
                    t["name"].as_str().unwrap_or("").to_owned(),
                    t["key"]
                        .as_str()
                        .filter(|k| !k.is_empty())
                        .map(str::to_owned),
                )
            })
            .collect(),
    )
}

/// Runs until `stop` or the connection ends: `url` the Voice WebSocket, `token` this
/// program's, `name` the source's name. However it ends (stopped, the server's Close,
/// the connection lost), `<idn_talkers/>` goes last: receivers don't keep showing who
/// talked (§E.30.3; a receiver also forgets talkers not repeated for a while, for a
/// program that dies without it).
pub fn run(url: &str, token: &str, name: &str, stop: &AtomicBool) -> io::Result<()> {
    let (mut ws, _) = tungstenite::connect(format!("{url}?feed={token}")).map_err(err)?;
    let publisher = Publisher::new(PublisherConfig::default())?;
    let out = Output::new(&publisher, OutputConfig::new(name))?;
    let r = serve(&mut ws, &out, stop);
    if out.send_metadata(&talkers_xml(&[])).is_ok() {
        std::thread::sleep(FAREWELL);
    }
    if r.is_ok() {
        let _ = ws.close(None);
    }
    r
}

/// The channel's sound and talkers on `out` until `stop` or the connection ends.
fn serve(ws: &mut Socket, out: &Output, stop: &AtomicBool) -> io::Result<()> {
    // The frame lengths from the hello; this program's channel from it, or from the
    // `joined` the server sends when it puts the program in its channel (after the hello).
    let hello = wait_hello(ws)?;
    let mut frames = Frames::new();
    if let Some(h) = &hello {
        frames.learn(h);
    }
    let mut channel: Option<u64> = hello.as_ref().and_then(hello_channel);
    let mut frame = frames.of(channel);
    // Each talker by (kind, talker): a talk (1) and an IEM channel's sound (3, talker 0).
    let mut talkers: HashMap<(u8, u32), Heard> = HashMap::new();
    // The jitter settings: the site's, each channel's, and those the talkers keep to now.
    let mut site_limits = DEFAULT_LIMITS;
    let mut each_limits: HashMap<u64, (u32, u32)> = HashMap::new();
    if let Some(h) = &hello {
        jitter_settings(h, &mut site_limits, &mut each_limits);
    }
    let mut limits = effective(channel, site_limits, &each_limits);
    let mut limiter = Limiter::default();
    // Who talks (sid, name, key) as the server last said; the element for them, and the
    // one last sent and when.
    let mut talking: Vec<Talking> = Vec::new();
    let mut talkers_now = talkers_xml(&[]);
    let mut sent_talkers: Option<(String, Instant)> = None;
    // When the next block is due: one frame after the last, by the clock.
    let mut due = Instant::now();
    let mut pinged = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let period = Duration::from_millis(u64::from(frame));
        // Plain WebSocket: woken by a packet, or when the next block is due (at least
        // 1 ms: a zero timeout is refused); not every few ms in between.
        if let MaybeTlsStream::Plain(s) = ws.get_ref() {
            let wait = due
                .saturating_duration_since(Instant::now())
                .clamp(Duration::from_millis(1), period);
            s.set_read_timeout(Some(wait))?;
        }
        match ws.read() {
            // Sound, either packet length (the browser's 20 ms beside 10 ms clients): each
            // packet says its own.
            Ok(Message::Binary(b)) => {
                if let Some(f) = AudioFrame::parse(&b)
                    && !f.packet.is_empty()
                    && (f.kind == 1 || f.kind == 3)
                {
                    let t = match talkers.entry((f.kind, f.talker)) {
                        Entry::Occupied(o) => o.into_mut(),
                        Entry::Vacant(v) => v.insert(Heard::new(limits)?),
                    };
                    t.talker.push(f.seq, f.packet.to_vec());
                    t.last = Instant::now();
                }
            }
            Ok(Message::Text(t)) => {
                let v: serde_json::Value = serde_json::from_str(&t).unwrap_or_default();
                if v["t"] == "joined" && channel.is_none() {
                    channel = v["channel"].as_u64();
                }
                // The channel's (or the site's) frame length changed: the blocks follow
                // from the next one.
                frames.learn(&v);
                frame = frames.of(channel);
                // The jitter settings changed (the latency mode, the channel's own): the
                // talkers' buffers keep to the new ones.
                jitter_settings(&v, &mut site_limits, &mut each_limits);
                let now = effective(channel, site_limits, &each_limits);
                if now != limits {
                    limits = now;
                    for t in talkers.values_mut() {
                        t.talker.set_limits(limits.0, limits.1);
                    }
                }
                if let Some(t) = talkers_of(&v, channel)
                    && t != talking
                {
                    talking = t;
                    let who: Vec<(String, Option<String>)> = talking
                        .iter()
                        .map(|(_, n, k)| (n.clone(), k.clone()))
                        .collect();
                    talkers_now = talkers_xml(&who);
                }
            }
            Ok(Message::Close(_)) => return Ok(()),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(err(e)),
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
        // Every frame by the clock: a frame of each talker (from its jitter buffer:
        // concealed or silent when it has none) summed at unity, through the limiter, sent.
        if Instant::now() >= due {
            due += period;
            let n = 48 * frame as usize;
            let (mut l, mut r) = (vec![0f32; n], vec![0f32; n]);
            for t in talkers.values_mut() {
                t.talker.mix_into(&mut [&mut l[..], &mut r[..]], 1.0);
            }
            limiter.run(&mut l, &mut r);
            let _ = out.send_audio(AudioBlock::new(48_000, vec![l, r]), AudioOptions::default());
            // Talkers gone quiet for a while: forgotten (their decoders with them).
            talkers.retain(|_, t| t.last.elapsed() < FORGET || !t.talker.idle());
        }
        if pinged.elapsed() > Duration::from_secs(10) {
            ws.send(Message::Text(r#"{"t":"ping"}"#.into()))
                .map_err(err)?;
            pinged = Instant::now();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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

    /// The talkers of this program's channel are taken, another channel's not; a message
    /// of another kind is none; the frame length is 10 or 20 ms only.
    #[test]
    fn talkers_and_frames_from_messages() {
        let m = json!({"t": "talkers", "channel": 4,
            "talkers": [{"sid": 7, "name": "Alice", "key": "alice"},
                        {"sid": 9, "name": "Bob", "key": "handset:3"},
                        {"sid": 11, "name": "Visitor (guest)", "key": null}]});
        assert_eq!(
            talkers_of(&m, Some(4)),
            Some(vec![
                (7, "Alice".to_owned(), Some("alice".to_owned())),
                (9, "Bob".to_owned(), Some("handset:3".to_owned())),
                (11, "Visitor (guest)".to_owned(), None),
            ])
        );
        // A server that gives no key: the names alone.
        let old = json!({"t": "talkers", "channel": 4,
            "talkers": [{"sid": 7, "name": "Alice"}]});
        assert_eq!(
            talkers_of(&old, Some(4)),
            Some(vec![(7, "Alice".to_owned(), None)])
        );
        assert_eq!(talkers_of(&m, None).map(|t| t.len()), Some(3));
        assert_eq!(talkers_of(&m, Some(5)), None);
        assert_eq!(talkers_of(&json!({"t": "hello"}), Some(4)), None);
        let empty = json!({"t": "talkers", "channel": 4, "talkers": []});
        assert_eq!(talkers_of(&empty, Some(4)), Some(Vec::new()));
        assert_eq!(frame_ms(&json!({"t": "hello", "frame_ms": 10})), Some(10));
        assert_eq!(frame_ms(&json!({"t": "hello", "frame_ms": 20})), Some(20));
        assert_eq!(frame_ms(&json!({"t": "hello", "frame_ms": 15})), None);
        assert_eq!(frame_ms(&json!({"t": "hello"})), None);
    }

    /// The frame length: the channel's own where its list entry gives one, else the
    /// site's; a talk's `talking` or another message's `frame_ms` changes nothing.
    #[test]
    fn frames_per_channel() {
        let mut f = Frames::new();
        assert_eq!(f.of(None), 20);
        let hello = json!({"t": "hello", "frame_ms": 20, "joined": [{"channel": 4}],
            "channels": [{"id": 4, "frame_ms": 10}, {"id": 5}]});
        f.learn(&hello);
        assert_eq!(hello_channel(&hello), Some(4));
        assert_eq!((f.of(Some(4)), f.of(Some(5)), f.of(None)), (10, 20, 20));
        f.learn(&json!({"t": "talking", "on": true, "frame_ms": 20}));
        assert_eq!(f.of(Some(4)), 10);
        f.learn(&json!({"t": "settings", "frame_ms": 10}));
        // (5 listed without a length of its own: the site's.)
        assert_eq!((f.of(Some(4)), f.of(Some(5)), f.of(None)), (10, 10, 10));
        f.learn(&json!({"t": "channels", "channels": [{"id": 4, "frame_ms": 20}]}));
        assert_eq!((f.of(Some(4)), f.of(Some(5))), (20, 10));
    }

    /// The jitter settings: the channel's own where the channel list gives it, else the
    /// site's; the maximum within OUT_MAX_MS.
    #[test]
    fn jitter_settings_from_messages() {
        let mut site = DEFAULT_LIMITS;
        let mut each = HashMap::new();
        let hello = json!({"t": "hello", "link": {"jitter_start_ms": 20, "jitter_max_ms": 2000},
            "channels": [{"id": 4, "jitter_start_ms": 60, "jitter_max_ms": 250},
                         {"id": 5, "jitter_start_ms": 20, "jitter_max_ms": 2000}]});
        jitter_settings(&hello, &mut site, &mut each);
        assert_eq!(site, (20, 2000));
        // (Started at most OUT_START_MAX_MS: the desk's feed.)
        assert_eq!(effective(Some(4), site, &each), (OUT_START_MAX_MS, 250));
        assert_eq!(effective(Some(5), site, &each), (20, OUT_MAX_MS));
        assert_eq!(effective(None, site, &each), (20, OUT_MAX_MS));
        let settings =
            json!({"t": "settings", "link": {"jitter_start_ms": 200, "jitter_max_ms": 2000}});
        jitter_settings(&settings, &mut site, &mut each);
        assert_eq!(
            effective(Some(9), site, &each),
            (OUT_START_MAX_MS, OUT_MAX_MS)
        );
        assert_eq!(each.len(), 2, "channels kept until a list comes");
    }
}
