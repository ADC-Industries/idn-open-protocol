//! The receiver's public types: its errors, trust, transport, configuration, events,
//! status and meters.

use super::*;
pub use idn_sound::delay::NetWait;
use idn_sound::safety::Safety;

/// What can go wrong.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Error {
    /// The configuration doesn't hold (a bad address, buffer bounds, …).
    Config(String),
    /// The network (connecting, sending, the desk's port closed).
    Io(String),
    /// TLS: the desk's certificate isn't the one trusted, or the handshake failed.
    Tls(String),
    /// The desk's API answered with this status.
    Http(u16, String),
    /// From the network a token is needed (REPLY TOKEN_NEEDED, HTTP 401/403 without one).
    TokenNeeded(String),
    /// The token was refused: forged, expired, another site's or engine's.
    TokenRefused(String),
    /// The desk sends to as many phones as it may.
    Full(String),
    /// Too many requests: the library tries again by itself.
    Busy(String),
    /// The token's scope doesn't allow it (a bus token, another mix).
    NotAllowed(String),
    /// The desk didn't understand the request.
    Bad(String),
    /// The desk sends no Opus flow (`--no-iem-net`, or no UDP port).
    NoFlow,
    /// Multicast asked for, and the desk sends none.
    NoMulticast,
    /// The mix isn't on the desk (or none was named, with a token not for one mix).
    NoMix(String),
    /// Not a channel of the flow.
    UnknownChannel(u16),
    /// No answer in time.
    Timeout,
    /// The desk refused a change of the mix.
    Desk(String),
    /// The sound output stopped, and why ([`Receiver::set_output_error`]).
    Output(String),
    /// The phone's microphone can't be opened (talkback with the library's own one).
    Microphone(String),
    /// The receiver is closed.
    Closed,
}

impl Error {
    /// A short name for the kind (the C ABI's codes, events' `error`).
    pub fn kind(&self) -> &'static str {
        match self {
            Error::Config(_) => "config",
            Error::Io(_) => "io",
            Error::Tls(_) => "tls",
            Error::Http(..) => "http",
            Error::TokenNeeded(_) => "token_needed",
            Error::TokenRefused(_) => "token_refused",
            Error::Full(_) => "full",
            Error::Busy(_) => "busy",
            Error::NotAllowed(_) => "not_allowed",
            Error::Bad(_) => "bad",
            Error::NoFlow => "no_flow",
            Error::NoMulticast => "no_multicast",
            Error::NoMix(_) => "no_mix",
            Error::UnknownChannel(_) => "unknown_channel",
            Error::Timeout => "timeout",
            Error::Desk(_) => "desk",
            Error::Output(_) => "output",
            Error::Microphone(_) => "microphone",
            Error::Closed => "closed",
        }
    }

    pub(super) fn of_reply(status: Reply, msg: &str) -> Error {
        let m = msg.to_owned();
        match status {
            Reply::TokenNeeded => Error::TokenNeeded(m),
            Reply::TokenRefused => Error::TokenRefused(m),
            Reply::Full => Error::Full(m),
            Reply::Busy => Error::Busy(m),
            Reply::NotAllowed => Error::NotAllowed(m),
            _ => Error::Bad(m),
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Config(m) => write!(f, "configuration: {m}"),
            Error::Io(m) => write!(f, "network: {m}"),
            Error::Tls(m) => write!(f, "TLS: {m}"),
            Error::Http(s, m) => write!(f, "the desk answered {s}: {m}"),
            Error::TokenNeeded(m) => write!(f, "a token is needed: {m}"),
            Error::TokenRefused(m) => write!(f, "the token was refused: {m}"),
            Error::Full(m) => write!(f, "the desk is full: {m}"),
            Error::Busy(m) => write!(f, "the desk is busy: {m}"),
            Error::NotAllowed(m) => write!(f, "not allowed: {m}"),
            Error::Bad(m) => write!(f, "refused: {m}"),
            Error::NoFlow => write!(f, "the desk sends no IEM flow for phones"),
            Error::NoMulticast => write!(f, "the desk sends no multicast"),
            Error::NoMix(m) => write!(f, "no mix: {m}"),
            Error::UnknownChannel(c) => write!(f, "channel {c} is not in the IEM flow"),
            Error::Timeout => write!(f, "no answer in time"),
            Error::Desk(m) => write!(f, "the desk refused the change: {m}"),
            Error::Output(m) => write!(f, "the sound output: {m}"),
            Error::Microphone(m) => write!(f, "the microphone: {m}"),
            Error::Closed => write!(f, "closed"),
        }
    }
}

impl std::error::Error for Error {}

/// How the desk's network port (HTTPS) is trusted.
#[derive(Debug, Clone, PartialEq)]
pub enum Trust {
    /// A certificate (DER): the desk's own, or the site CA's that signed it.
    Certificate(Vec<u8>),
    /// The desk's certificate's SHA-256 fingerprint (hex, colons allowed), as the desk
    /// says it at its start.
    Sha256(String),
}

impl Trust {
    /// A certificate file's contents: DER, or PEM (its first certificate).
    pub fn from_file_bytes(b: &[u8]) -> Result<Trust, Error> {
        use rustls::pki_types::pem::PemObject;
        if b.starts_with(b"-----") || b.iter().take(64).all(|c| c.is_ascii()) {
            let der = rustls::pki_types::CertificateDer::from_pem_slice(b)
                .map_err(|e| Error::Config(format!("certificate: {e}")))?;
            return Ok(Trust::Certificate(der.to_vec()));
        }
        Ok(Trust::Certificate(b.to_vec()))
    }
}

/// How the flow comes: the phone picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Multicast when the desk sends it and audio comes that way within
    /// [`Config::multicast_wait`]; else (and if it stops) unicast.
    Auto,
    /// A stream of its own (counts against the desk's `max_phones`).
    Unicast,
    /// The desk's group (one stream for every phone; needs a Wi-Fi that carries it).
    Multicast,
}

impl Transport {
    pub fn name(self) -> &'static str {
        match self {
            Transport::Auto => "auto",
            Transport::Unicast => "unicast",
            Transport::Multicast => "multicast",
        }
    }

    pub fn parse(s: &str) -> Option<Transport> {
        match s {
            "auto" => Some(Transport::Auto),
            "unicast" => Some(Transport::Unicast),
            "multicast" => Some(Transport::Multicast),
            _ => None,
        }
    }
}

/// What to connect to, and how.
#[derive(Clone)]
pub struct Config {
    /// The desk: `HOST[:PORT]` (no port: 29214 plain, the desk's own machine; 29215 with
    /// `trust`, the network).
    pub desk: String,
    /// A site token for the desk (`iem:<mix>` usually; `control` or `read` too); empty
    /// only on the desk's own machine.
    pub token: String,
    /// The mix to follow: the token's own with an `iem:` token (may be left out); needed
    /// with a `control` or `read` token or none.
    pub mix: Option<String>,
    /// HTTPS to the desk's network port, its certificate pinned; `None`: plain HTTP, to
    /// the desk's own machine only (else refused, but for [`plain`](Self::plain)).
    pub trust: Option<Trust>,
    /// Plain HTTP to another machine too. **Unsafe:** the token and the session's keys
    /// cross the network in clear, so anyone on the way can use the desk's API with the
    /// token and put sound in the ears. For a network of your own under test, or a tunnel
    /// that encrypts; off by default.
    pub plain: bool,
    /// With the site CA pinned: the fingerprint (hex) of the desk's machine, as the site
    /// lists it. Its certificate alone is then taken; `None`: that of any machine of the
    /// site, which could answer in the desk's place and be sent the token.
    pub machine: Option<String>,
    pub transport: Transport,
    /// In [`Transport::Auto`], how long to wait for multicast audio before unicast.
    pub multicast_wait: Duration,
    /// The interface to join the group on (`None`: the system's choice).
    pub multicast_interface: Option<Ipv4Addr>,
    /// What is allowed for the network in a flow's first seconds, ms, a frame of 5 ms
    /// counted in. After them it is learned from how late packets come (a quiet network
    /// needs none). Not used where the wait is a fixed one.
    pub buffer_ms: f32,
    /// How long the network is waited for: as learned; the same with a ceiling (95 ms, if
    /// nothing is said); or a fixed time, never more or less. No frame is counted in, and
    /// more than 1 s counts as 1 s. What comes later is covered and counted late.
    pub net_wait: NetWait,
    /// How much of the wait for the network (the frame itself is not counted) is waited on
    /// top, percent (0 to 50; 5 if nothing is said), and never less than 0.3 ms: a packet a
    /// little later than was learned is still heard. 0: the 0.3 ms alone. With a fixed
    /// [`Config::net_wait`] it is those alone, and a ceiling holds for both together.
    pub net_safety_pct: u32,
    /// The desk's UDP port to use instead of the description's (a port forwarded).
    pub udp_port: Option<u16>,
    /// How long [`Receiver::connect`] may take in all: the name looked up, the flow's
    /// description, the session and the first state of the mix.
    pub connect_timeout: Duration,
}

impl std::fmt::Debug for Config {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            desk,
            token: _,
            mix,
            trust,
            plain,
            machine,
            transport,
            multicast_wait,
            multicast_interface,
            buffer_ms,
            net_wait,
            net_safety_pct,
            udp_port,
            connect_timeout,
        } = self;
        f.debug_struct("Config")
            .field("desk", desk)
            .field("token", &format_args!("…"))
            .field("mix", mix)
            .field("trust", trust)
            .field("plain", plain)
            .field("machine", machine)
            .field("transport", transport)
            .field("multicast_wait", multicast_wait)
            .field("multicast_interface", multicast_interface)
            .field("buffer_ms", buffer_ms)
            .field("net_wait", net_wait)
            .field("net_safety_pct", net_safety_pct)
            .field("udp_port", udp_port)
            .field("connect_timeout", connect_timeout)
            .finish()
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            desk: String::new(),
            token: String::new(),
            mix: None,
            trust: None,
            plain: false,
            machine: None,
            transport: Transport::Auto,
            multicast_wait: Duration::from_millis(1500),
            multicast_interface: None,
            buffer_ms: 15.0,
            net_wait: NetWait::Ceiling(95_000_000),
            net_safety_pct: Safety::USUAL_PCT,
            udp_port: None,
            connect_timeout: Duration::from_secs(5),
        }
    }
}

impl Config {
    /// From JSON (the C ABI's): `desk`, `token`, `mix`, `transport` (`auto`, `unicast`,
    /// `multicast`), `ca_sha256`, `machine`, `plain`, `buffer_ms`, `net_wait`
    /// (`auto`, `ceiling`, `fixed`) and `net_wait_ms` (its figure: 0 to 1000),
    /// `net_safety_pct` (0 to 50), `multicast_wait_ms`, `multicast_interface`, `udp_port`, `connect_timeout_ms`. A
    /// certificate to pin comes beside it ([`Trust::Certificate`]).
    pub fn from_json(v: &Value) -> Result<Config, Error> {
        let d = Config::default();
        let bad = |k: &str| Error::Config(format!("{k}: {}", v[k]));
        let f = |k: &str, def: f32| -> Result<f32, Error> {
            match &v[k] {
                Value::Null => Ok(def),
                x => x.as_f64().map(|x| x as f32).ok_or_else(|| bad(k)),
            }
        };
        let ms = |k: &str, def: Duration| -> Result<Duration, Error> {
            match &v[k] {
                Value::Null => Ok(def),
                x => x.as_u64().map(Duration::from_millis).ok_or_else(|| bad(k)),
            }
        };
        Ok(Config {
            desk: v["desk"].as_str().ok_or_else(|| bad("desk"))?.to_owned(),
            token: v["token"].as_str().unwrap_or_default().to_owned(),
            mix: v["mix"]
                .as_str()
                .filter(|m| !m.is_empty())
                .map(str::to_owned),
            trust: v["ca_sha256"].as_str().map(|s| Trust::Sha256(s.to_owned())),
            plain: match &v["plain"] {
                Value::Null => false,
                x => x.as_bool().ok_or_else(|| bad("plain"))?,
            },
            machine: match &v["machine"] {
                Value::Null => None,
                x => Some(x.as_str().ok_or_else(|| bad("machine"))?.to_owned()),
            },
            transport: match &v["transport"] {
                Value::Null => d.transport,
                x => x
                    .as_str()
                    .and_then(Transport::parse)
                    .ok_or_else(|| bad("transport"))?,
            },
            multicast_wait: ms("multicast_wait_ms", d.multicast_wait)?,
            multicast_interface: match &v["multicast_interface"] {
                Value::Null => None,
                x => Some(
                    x.as_str()
                        .and_then(|s| s.parse().ok())
                        .ok_or_else(|| bad("multicast_interface"))?,
                ),
            },
            buffer_ms: f("buffer_ms", d.buffer_ms)?,
            net_wait: {
                let mode = match &v["net_wait"] {
                    Value::Null => d.net_wait.name(),
                    x => x.as_str().ok_or_else(|| bad("net_wait"))?,
                };
                let ms = match &v["net_wait_ms"] {
                    Value::Null => (d.net_wait.most_ns().unwrap_or(0) / 1_000_000) as u32,
                    x => x
                        .as_u64()
                        .and_then(|ms| u32::try_from(ms).ok())
                        .ok_or_else(|| bad("net_wait_ms"))?,
                };
                NetWait::of(mode, ms).map_err(Error::Config)?
            },
            net_safety_pct: match &v["net_safety_pct"] {
                Value::Null => d.net_safety_pct,
                x => x
                    .as_u64()
                    .and_then(|pct| u32::try_from(pct).ok())
                    .filter(|pct| *pct <= Safety::MOST_PCT)
                    .ok_or_else(|| bad("net_safety_pct"))?,
            },
            udp_port: match &v["udp_port"] {
                Value::Null => None,
                x => Some(
                    x.as_u64()
                        .and_then(|p| u16::try_from(p).ok())
                        .ok_or_else(|| bad("udp_port"))?,
                ),
            },
            connect_timeout: ms("connect_timeout_ms", d.connect_timeout)?,
        })
    }
}

/// What happened (in order; [`Receiver::next_event`], or a callback).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// The desk took the session (again).
    Connected {
        transport: Transport,
    },
    /// The desk stopped answering, or ended the session: trying again.
    Disconnected {
        reason: String,
    },
    /// Unicast after multicast (or back), and why.
    TransportChanged {
        transport: Transport,
        reason: String,
    },
    /// The push channel is up (the mix followed live) or down (trying again).
    PushConnected,
    PushDisconnected {
        reason: String,
    },
    /// The mix changed on the desk (the sound person, or the musician elsewhere).
    MixChanged,
    /// The flow's channels changed (marked, unmarked, renamed, paired).
    ChannelsChanged,
    Error(Error),
}

impl Event {
    pub fn to_json(&self) -> Value {
        match self {
            Event::Connected { transport } => {
                json!({"type": "connected", "transport": transport.name()})
            }
            Event::Disconnected { reason } => json!({"type": "disconnected", "reason": reason}),
            Event::TransportChanged { transport, reason } => {
                json!({"type": "transport", "transport": transport.name(), "reason": reason})
            }
            Event::PushConnected => json!({"type": "push_connected"}),
            Event::PushDisconnected { reason } => {
                json!({"type": "push_disconnected", "reason": reason})
            }
            Event::MixChanged => json!({"type": "mix_changed"}),
            Event::ChannelsChanged => json!({"type": "channels_changed"}),
            Event::Error(e) => {
                json!({"type": "error", "error": e.kind(), "message": e.to_string()})
            }
        }
    }
}

/// Counters since the start.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// AUDIO packets taken.
    pub packets: u64,
    /// Packets dropped as seen before.
    pub duplicates: u64,
    /// Packets not played because their frame was covered by then: they came after its time, or
    /// after the frame behind it.
    pub late: u64,
    /// Frames that the desk says it sent late itself: it was short of processor.
    pub desk_late: u64,
    /// Frames that never came, by the numbers of later ones.
    pub lost: u64,
    /// Frames the codec covered (lost, late, or not to be decoded). Also those that were heard
    /// after their cover, since more was waited from then on.
    pub concealed: u64,
    /// Times sound was missing where the codec had not covered it: the engine's own cover,
    /// which fades to silence, took over.
    pub underruns: u64,
    /// Times the delay moved at once, not by a slow change of pace.
    pub skips: u64,
    /// Fresh starts (the desk's count jumped far).
    pub restarts: u64,
}

/// How it goes, now.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Status {
    /// The desk answers the session and audio came within the last second.
    pub connected: bool,
    /// The desk answers the session.
    pub session: bool,
    /// The push channel is up (the mix followed live).
    pub push: bool,
    /// How the audio comes now (`Unicast` or `Multicast`), and what was asked.
    pub transport: Transport,
    pub asked: Transport,
    /// How long sound waits here before the output, for the network and to be mixed and
    /// converted: as played, and as wanted (ms).
    pub buffer_ms: f32,
    pub target_ms: f32,
    /// What of that is waited for the network, and what would be by itself
    /// ([`Config::net_wait`] set to learn, with no ceiling), ms.
    pub net_ms: f32,
    pub net_learned_ms: f32,
    /// What is waited at least just now because sound was held up a moment ago (a desk short of
    /// processor, a radio link that hangs), ms: it is let go of some seconds after the last
    /// time. 0: nothing.
    pub brief_ms: f32,
    /// How often the network brought nothing for longer than a fifth of a second and then all
    /// of it at once, and for how long at the most, ms: no delay is made for that.
    pub dead_moments: u64,
    pub longest_dead_ms: f64,
    /// Packets lost lately (%, about the last second).
    pub loss_pct: f32,
    /// The session's round trip (KEEPALIVE to REPLY), ms.
    pub rtt_ms: Option<f32>,
    /// How the desk's clock is taken: `"measured"`: its frames are placed by its own times;
    /// `"estimated"`: by when they arrive (the two machines aren't on one clock, or it isn't
    /// known yet); `"not_believed"`: by when they arrive too, since its times can't be right;
    /// `""` before the first.
    pub clock: &'static str,
    /// While its times are not believed: how old they are as a frame arrives, ms (less than
    /// 0: they lie ahead).
    pub clock_off_ms: Option<f32>,
    /// Set as well where that may be the way here and not the clock: the lateness that was
    /// allowed for, ms. The way takes longer than that, or than [`Config::net_wait`] waits.
    pub way_or_clock_ms: Option<f32>,
    /// The desk's part of the latency (its block, its channels' noise suppression and
    /// plugins, conversion, frame, Opus look-ahead).
    pub desk_ms: f32,
    /// The sound output's: its block, and its latency as the app (or `play`) said it.
    pub output_ms: f32,
    /// Desk to ear: the desk's part, half the round trip, the buffer and the output. (Where
    /// the desk's times are on this machine's clock, the time on the network as it is in
    /// place of half the round trip: [`super::Receiver::set_site_clock`].)
    pub latency_ms: f32,
    /// Channels decoded (those in the mix).
    pub channels: usize,
    pub counters: Counters,
    /// SUBSCRIBEs sent (the first, renewals, after UNKNOWN).
    pub subscribes: u64,
    /// Errors the sound output reported since connecting: its buffer run empty (a glitch
    /// heard), a device changed or lost ([`super::Receiver::note_output_error`]).
    pub output_errors: u64,
    /// The last error, if any since connecting; the sound output's while it is stopped.
    pub error: Option<String>,
    pub desk: String,
    pub mix: Option<String>,
}

impl Status {
    pub fn to_json(&self) -> Value {
        let c = &self.counters;
        let r1 = |v: f32| (f64::from(v) * 10.0).round() / 10.0;
        json!({
            "connected": self.connected, "session": self.session, "push": self.push,
            "transport": self.transport.name(), "asked": self.asked.name(),
            "buffer_ms": r1(self.buffer_ms), "target_ms": r1(self.target_ms),
            "net_ms": r1(self.net_ms), "net_learned_ms": r1(self.net_learned_ms),
            "brief_ms": r1(self.brief_ms),
            "dead_moments": self.dead_moments, "longest_dead_ms": self.longest_dead_ms,
            "loss_pct": r1(self.loss_pct), "rtt_ms": self.rtt_ms.map(r1),
            "clock": self.clock, "clock_off_ms": self.clock_off_ms.map(r1),
            "way_or_clock_ms": self.way_or_clock_ms.map(r1),
            "desk_ms": r1(self.desk_ms), "output_ms": r1(self.output_ms),
            "latency_ms": r1(self.latency_ms),
            "channels": self.channels,
            "counters": {"packets": c.packets, "duplicates": c.duplicates, "late": c.late,
                         "desk_late": c.desk_late,
                         "lost": c.lost, "concealed": c.concealed, "underruns": c.underruns,
                         "skips": c.skips, "restarts": c.restarts},
            "subscribes": self.subscribes, "output_errors": self.output_errors,
            "error": self.error, "desk": self.desk, "mix": self.mix,
        })
    }
}

/// A meter's reading: peak and RMS, dB (−144: nothing).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Level {
    pub peak_db: f32,
    pub rms_db: f32,
}

impl Default for Level {
    fn default() -> Self {
        Level {
            peak_db: crate::levels::LEVEL_MIN,
            rms_db: crate::levels::LEVEL_MIN,
        }
    }
}

impl Level {
    /// From linear values (a peak, a mean square), one decimal.
    pub(crate) fn of(peak: f32, mean_square: f32) -> Level {
        let db = |v: f32| crate::levels::level_db(v) as f32;
        Level {
            peak_db: db(peak),
            rms_db: db(mean_square.max(0.0).sqrt()),
        }
    }

    fn to_json(self) -> Value {
        // (Rounded as f64: one decimal in the JSON.)
        let r1 = |v: f32| (f64::from(v) * 10.0).round() / 10.0;
        json!([r1(self.peak_db), r1(self.rms_db)])
    }
}

/// The meters ([`Receiver::meters`], idn-iem.md §I.7.1): the desk's, of each flow
/// channel (after its processing, before its fader: what the flow carries), while asked
/// for ([`Receiver::set_meters`]); and this phone's own mix as it plays.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Meters {
    /// Asked for (the desk sends them).
    pub on: bool,
    /// By channel id (the desk channel's number): the desk's last `iem_meters`.
    pub channels: BTreeMap<u16, Level>,
    /// That message's `seq`: the desk's count of the blocks it measured (it stands still
    /// while no audio flows).
    pub seq: u64,
    /// When it came (`None`: none yet, or not asked for).
    pub received: Option<Instant>,
    /// This phone's mix as [`Receiver::render`] plays it: left, right (peak falling, RMS
    /// over about 300 ms); falling to silence (−144 dB) when `render` isn't called for
    /// more than 300 ms (the sound output stopped).
    pub output: [Level; 2],
    /// The desk refused them (its reply to the subscription): why; `on` is false
    /// meanwhile. Asked again after the push channel reconnects, a new token
    /// ([`Receiver::set_token`]) or [`Receiver::set_meters`]`(true)`.
    pub refused: Option<String>,
}

impl Meters {
    /// The desk's `iem_meters` message (`{"type": "iem_meters", "seq", "ch": {"<id>":
    /// [peak dB, RMS dB]}}`): its seq and channels; `None`: not one.
    pub fn parse_desk(v: &Value) -> Option<(u64, BTreeMap<u16, Level>)> {
        if v["type"] != "iem_meters" {
            return None;
        }
        let seq = v["seq"].as_u64()?;
        let mut out = BTreeMap::new();
        for (id, l) in v["ch"].as_object()? {
            let (Ok(id), Some(p), Some(r)) = (id.parse::<u16>(), l[0].as_f64(), l[1].as_f64())
            else {
                continue;
            };
            let level = |x: f64| {
                let x = x as f32;
                if x.is_finite() {
                    x.max(crate::levels::LEVEL_MIN)
                } else {
                    crate::levels::LEVEL_MIN
                }
            };
            out.insert(
                id,
                Level {
                    peak_db: level(p),
                    rms_db: level(r),
                },
            );
        }
        Some((seq, out))
    }

    /// As JSON (the C ABI's): `{"on", "seq", "age_ms", "channels": {"<id>": [peak dB, RMS
    /// dB]}, "output": [[peak dB, RMS dB] left, right], "refused": why or null}`.
    pub fn to_json(&self) -> Value {
        let ch: serde_json::Map<String, Value> = self
            .channels
            .iter()
            .map(|(id, l)| (id.to_string(), l.to_json()))
            .collect();
        json!({
            "on": self.on,
            "seq": self.seq,
            "age_ms": self.received.map(|t| t.elapsed().as_millis() as u64),
            "channels": ch,
            "output": [self.output[0].to_json(), self.output[1].to_json()],
            "refused": self.refused,
        })
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn a_debug_line_has_no_secret() {
        let config = Config {
            token: "hunter2".into(),
            ..Default::default()
        };
        let line = format!("{:?}", config);
        assert!(!line.contains("hunter2"), "{line}");
    }
}
