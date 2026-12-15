//! The phone mixing library (spec/extensions/idn-iem.md §I.8): what an Android or iOS
//! app embeds to take a desk's IEM flow, mix it by the musician's mix and play it.
//!
//! ```no_run
//! use idn_iem::receiver::{Config, Receiver, Transport};
//! let rx = Receiver::connect(Config {
//!     desk: "192.168.1.20".into(),
//!     token: "idn1.…".into(),
//!     trust: Some(idn_iem::receiver::Trust::Certificate(std::fs::read("site-ca.der")?)),
//!     transport: Transport::Auto,
//!     ..Config::default()
//! })?;
//! // In the app's audio callback (stereo, interleaved, 48 kHz):
//! let mut buf = vec![0f32; 2 * 192];
//! rx.render(&mut buf);
//! // From its faders:
//! rx.set_level(3, -6.0)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! - **Connecting** ([`Receiver::connect`]): the flow's description (`GET /api/v1/iem`),
//!   a UDP session (SUBSCRIBE, unicast or multicast; KEEPALIVE every second; subscribed
//!   again on UNKNOWN or when the desk stops answering), the push channel
//!   (`GET /api/v1/events`) for the mix. A REPLY's refusal is a typed [`Error`].
//! - **Receiving:** a jitter buffer by seq ([`jitter`]), one Opus decoder per channel the
//!   mix uses, lost frames concealed (Opus PLC).
//! - **Mixing** ([`mixing`]): levels, pans (a pair's balance), mutes, solos, master; gains
//!   glide over each 5 ms frame. Output: stereo f32, 48 kHz, pulled by
//!   [`Receiver::render`] from the app's audio callback.
//! - **Following the mix:** the desk's `state` (the musician's and the sound person's
//!   changes alike) applied live; this phone's changes ([`Receiver::set_level`] …) heard
//!   at once and sent as partial `iem_mix` commands with per-control sequence numbers.
//!   While a change of this phone's is on its way, the desk's older value for that
//!   control doesn't pull the fader back.
//! - **Meters** ([`Receiver::set_meters`], [`Receiver::meters`]): the desk's level of
//!   each flow channel over the push channel while asked for, and this phone's own mix
//!   as it plays.
//!
//! Threads: two of its own (the UDP session and audio; the push channel and the
//! description) and, while multicast, a third. [`Receiver::render`] runs on the caller's
//! (audio) thread: it decodes there. It holds the mixing engine's lock while it runs
//! (no other thread takes it but `Receiver::last_frame`, for tests), the jitter
//! buffer's only to take the next frame, and the mix's never waits (`try_lock`).

pub mod http;
pub mod jitter;
pub mod mixing;
mod net;
mod types;

pub use jitter::Counters;
pub use mixing::{Channel, ChannelMix, Mix, Side};
pub use types::*;

use net::*;

use crate::wire::{self, Packet, Status as Reply};
use jitter::Jitter;
use mixing::{Compiled, Engine, Handover};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The flow's description (`GET /api/v1/iem`), as far as the phone needs it.
#[derive(Debug, Clone, PartialEq)]
struct Description {
    desk: String,
    flow: u32,
    layout: u16,
    channels: Vec<Channel>,
    multicast: Option<(Ipv4Addr, u16)>,
    unicast: Option<u16>,
    desk_ms: f32,
}

impl Description {
    fn parse(v: &Value) -> Result<Description, Error> {
        let bad = |k: &str| Error::Http(200, format!("the description's {k}"));
        if v["wire_version"].as_u64() != Some(u64::from(wire::VERSION)) {
            return Err(Error::Http(
                200,
                format!(
                    "the desk's IEM wire version {} (this library: {})",
                    v["wire_version"],
                    wire::VERSION
                ),
            ));
        }
        Ok(Description {
            desk: v["desk"].as_str().unwrap_or_default().to_owned(),
            flow: v["flow"]
                .as_u64()
                .and_then(|f| u32::try_from(f).ok())
                .ok_or_else(|| bad("flow"))?,
            layout: v["layout"].as_u64().map_or(0, |l| l as u16),
            channels: mixing::channels_of(&v["channels"]),
            multicast: v["multicast"]["group"]
                .as_str()
                .and_then(|g| g.parse().ok())
                .zip(
                    v["multicast"]["port"]
                        .as_u64()
                        .and_then(|p| u16::try_from(p).ok()),
                ),
            unicast: v["unicast"]["port"]
                .as_u64()
                .and_then(|p| u16::try_from(p).ok()),
            desk_ms: v["latency"]["desk_ms"].as_f64().unwrap_or(10.0) as f32,
        })
    }
}

/// The UDP session's state.
#[derive(Debug, Clone, PartialEq)]
enum Session {
    Connecting,
    Ok,
    /// Refused (said once; tried again every few seconds: a new token, a free place).
    Refused(Error),
}

struct Net {
    session: Session,
    asked: Transport,
    transport: Transport,
    desk_udp: Option<SocketAddr>,
    group: Option<(Ipv4Addr, u16)>,
    flow: u32,
    layout: u16,
    keepalive: Duration,
    timeout: Duration,
    last_reply: Option<Instant>,
    next_subscribe: Instant,
    subscribed_at: Option<Instant>,
    last_keepalive: Instant,
    keepalive_sent: Option<Instant>,
    /// A SUBSCRIBE went since the last change of what it asks (flags, token): only its
    /// OK completes the session being made (a REPLY names no request).
    subscribe_sent: bool,
    rtt_ms: Option<f32>,
    audio_at: Option<Instant>,
    mcast_audio_at: Option<Instant>,
    /// Auto, on unicast because multicast audio didn't come or stopped (not for a group
    /// it couldn't join, or none): a desk with no room for unicast sends it back to the
    /// group.
    mcast_gap: bool,
    mcast: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
    subscribes: u64,
    error: Option<String>,
}

/// A control the phone changed, not yet confirmed by the desk.
#[derive(Debug, Clone, Copy, Default)]
struct Pending {
    /// Changed since last sent.
    dirty: bool,
    /// The command carrying it, awaiting its reply.
    inflight: Option<u64>,
}

struct Ctl {
    mix_id: Option<String>,
    channels: Vec<Channel>,
    /// The mix as played: the desk's with this phone's changes on their way.
    mix: Option<Mix>,
    desk_mix: Option<Mix>,
    pending: BTreeMap<String, Pending>,
    next_id: u64,
    next_seq: u64,
    no_mix_said: bool,
    /// The mixes it may play, from the last state: its token's, or the whole desk's.
    offered: Vec<Value>,
    /// Whether they are a token's own (its first played when none is named).
    token_mixes: bool,
}

/// The desk's last `iem_meters` message (idn-iem.md §I.7.1).
#[derive(Default)]
struct DeskMeters {
    seq: u64,
    channels: BTreeMap<u16, Level>,
    received: Option<Instant>,
    /// The desk refused them (its subscription's reply): why ([`Meters::refused`]).
    refused: Option<String>,
}

impl DeskMeters {
    /// The desk's reply to this phone's subscription (`{"type": "subscribe", "ok", …}`):
    /// refused, the meters are none and say why; taken, a refusal before is over.
    fn subscribe_reply(&mut self, v: &Value) {
        if let Some(why) = meters_refusal(v) {
            self.channels.clear();
            self.received = None;
            self.refused = Some(why);
        } else if v["ok"] == true {
            self.refused = None;
        }
    }
}

/// Whether a subscription's reply refuses the desk's meters: why, if so. A reply that
/// names what it refused (`"refused": [topics]`) refuses them only when it names
/// `iem_meters`; one that doesn't (an older desk's), all it was asked.
fn meters_refusal(v: &Value) -> Option<String> {
    if v["type"] != "subscribe" || v["ok"] != false {
        return None;
    }
    if let Some(l) = v["refused"].as_array()
        && !l.iter().any(|t| t == "iem_meters")
    {
        return None;
    }
    Some(
        v["error"]
            .as_str()
            .unwrap_or("the desk refused its meters")
            .to_owned(),
    )
}

/// The output meter as read: as the last [`Receiver::render`] left it while it is being
/// called; not called for [`OUTPUT_STALE`] (the sound output stopped), falling as it
/// would in silence from then, and silent after [`OUTPUT_GONE`].
fn output_levels(stored: [f32; 4], since_render: Option<Duration>) -> [Level; 2] {
    let k = match since_render {
        Some(d) if d > OUTPUT_GONE => 0.0,
        Some(d) if d > OUTPUT_STALE => {
            (-(d - OUTPUT_STALE).as_secs_f32() / mixing::OUTPUT_METER_S).exp()
        }
        _ => 1.0,
    };
    [
        Level::of(stored[0] * k, stored[1] * k),
        Level::of(stored[2] * k, stored[3] * k),
    ]
}

/// The output meter falls once `render` hasn't been called for this long.
const OUTPUT_STALE: Duration = Duration::from_millis(300);
/// … and is silent (−144 dB) after this long.
const OUTPUT_GONE: Duration = Duration::from_secs(2);

type Callback = Arc<dyn Fn(&Event) + Send + Sync>;

/// The event callback, and its calls in flight counted by the setting they started under
/// ([`Receiver::set_event_callback`] waits for the older ones).
#[derive(Default)]
struct Sink {
    f: Option<Callback>,
    /// Counts the callbacks set.
    set: u64,
    /// Calls under way, by `set` as they started.
    in_flight: BTreeMap<u64, usize>,
}

std::thread_local! {
    /// Event callbacks of this crate's under way on this thread (of any receiver).
    static IN_CALLBACK: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What [`Receiver::set_event_callback`] takes.
pub type EventCallback = Box<dyn Fn(&Event) + Send + Sync>;

pub(crate) struct Core {
    cfg: Config,
    token: Mutex<String>,
    endpoint: http::Endpoint,
    client: u64,
    socket: Arc<UdpSocket>,
    desc: Mutex<Description>,
    net: Mutex<Net>,
    net_cv: Condvar,
    ctl: Mutex<Ctl>,
    compiled: Mutex<Arc<Compiled>>,
    compiled_version: AtomicU64,
    /// The mix compiled last, with its decoders, for the audio thread.
    handover: Mutex<Handover>,
    jitter: Mutex<Jitter>,
    engine: Mutex<Engine>,
    events: Mutex<VecDeque<Event>>,
    events_cv: Condvar,
    callback: Mutex<Sink>,
    callback_cv: Condvar,
    stop: AtomicBool,
    refetch: AtomicBool,
    push_up: AtomicBool,
    /// The sound output's latency, µs.
    output_us: AtomicU64,
    /// The desk's meters asked for ([`Receiver::set_meters`]), and the last that came.
    meters_on: AtomicBool,
    desk_meters: Mutex<DeskMeters>,
    /// The mix as played (the audio thread's, as `f32` bits): peak and mean square, left
    /// and right.
    output_level: [AtomicU32; 4],
    /// When `render` last ran: µs after `born` (0: never).
    rendered_us: AtomicU64,
    born: Instant,
    /// A new token, or the meters asked for again: a refusal of them is tried again.
    meters_retry: AtomicBool,
}

/// A lock a panicked holder left is still taken. (`idn_common::sync::LockOk`'s shape: this
/// crate depends on nothing of IDN's own but idn-pin, for the phone builds; so too its random id and
/// its push channel's retry wait below.)
pub(crate) trait LockOk<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T>;
}

impl<T> LockOk<T> for Mutex<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A random session id (not 0): the system's generator through ring, as
/// `idn_open_protocol::random` (not a dependency here).
fn random_client() -> u64 {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 8];
    if ring::rand::SystemRandom::new().fill(&mut b).is_err() {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        b = h.finish().to_be_bytes();
    }
    u64::from_be_bytes(b).max(1)
}

/// The phone's side of a desk's IEM flow: connected, receiving, mixing; a clone is the
/// same receiver (it closes when the last goes, or on [`Receiver::close`]).
#[derive(Clone)]
pub struct Receiver {
    core: Arc<Core>,
    _life: Arc<Life>,
}

struct Life {
    core: Arc<Core>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for Life {
    fn drop(&mut self) {
        self.core.shut();
        // No callback from here on (one under way waited for): the push channel's thread,
        // let go below, may still have an event before it sees the stop (queued then).
        set_callback(&self.core, None);
        for t in self.threads.lock_ok().drain(..) {
            // The push channel's thread may sit in a blocking connect or request to a desk
            // gone away (5 s and more): let go, not waited for (a phone's UI thread froze
            // that long); it ends by itself at its next look at `stop`.
            if t.thread().name() == Some(PUSH_THREAD) {
                continue;
            }
            join_unless_current(t);
        }
    }
}

/// The push channel's thread's name.
const PUSH_THREAD: &str = "idn-iem-push";

/// The time to `end`; no end (a wait too long to add to now, e.g. `Duration::MAX`) is
/// waiting for good, not a panic.
fn time_left(end: Option<Instant>) -> Duration {
    end.map_or(Duration::MAX, |end| {
        end.saturating_duration_since(Instant::now())
    })
}

/// [`Receiver::set_event_callback`]'s work: `f` from now on, the callback it replaced no
/// longer running once it returns (unless called from a callback).
fn set_callback(core: &Core, f: Option<EventCallback>) {
    let mut sink = core.callback.lock_ok();
    sink.f = f.map(Arc::from);
    sink.set += 1;
    let now = sink.set;
    if IN_CALLBACK.with(std::cell::Cell::get) > 0 {
        return;
    }
    while sink.in_flight.range(..now).next().is_some() {
        sink = core
            .callback_cv
            .wait(sink)
            .unwrap_or_else(|e| e.into_inner());
    }
}

/// A library thread waited for, unless it is this one (the receiver dropped, or
/// `idn_iem_free` called, from an event callback on it: joining itself would fail): that
/// one is let go, and ends by itself once it returns from the callback (stopped).
pub(crate) fn join_unless_current(t: JoinHandle<()>) {
    if t.thread().id() != std::thread::current().id() {
        let _ = t.join();
    }
}

impl Receiver {
    /// Connects to the desk: fetches the flow's description, opens the session (waiting
    /// for the desk's answer: a refusal comes back as its [`Error`]) and the push channel,
    /// and waits briefly for the mix.
    pub fn connect(cfg: Config) -> Result<Receiver, Error> {
        if !(cfg.buffer_ms.is_finite()
            && cfg.min_buffer_ms.is_finite()
            && cfg.max_buffer_ms.is_finite())
            || cfg.max_buffer_ms < cfg.min_buffer_ms
        {
            return Err(Error::Config("buffer: min ≤ max, in ms".into()));
        }
        let endpoint = http::Endpoint::new(&cfg.desk, cfg.trust.as_ref())?;
        let desc = fetch_description(&endpoint, &cfg.token)?;
        let Some(uport) = cfg.udp_port.or(desc.unicast) else {
            return Err(Error::NoFlow);
        };
        let transport = match cfg.transport {
            Transport::Multicast if desc.multicast.is_none() => return Err(Error::NoMulticast),
            Transport::Auto if desc.multicast.is_none() => Transport::Unicast,
            Transport::Auto => Transport::Multicast,
            t => t,
        };
        let bind: SocketAddr = if endpoint.addr.is_ipv4() {
            (Ipv4Addr::UNSPECIFIED, 0).into()
        } else {
            (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
        };
        let socket = UdpSocket::bind(bind).map_err(|e| Error::Io(format!("UDP: {e}")))?;
        let _ = socket.set_read_timeout(Some(Duration::from_millis(20)));
        let frame_ms = crate::FRAME_SAMPLES as f32 * 1000.0 / crate::RATE as f32;
        let now = Instant::now();
        let core = Arc::new(Core {
            token: Mutex::new(cfg.token.clone()),
            endpoint: endpoint.clone(),
            client: random_client(),
            socket: Arc::new(socket),
            net: Mutex::new(Net {
                session: Session::Connecting,
                asked: cfg.transport,
                transport,
                desk_udp: Some(SocketAddr::new(endpoint.addr.ip(), uport)),
                group: desc.multicast,
                flow: desc.flow,
                layout: desc.layout,
                keepalive: Duration::from_millis(u64::from(crate::KEEPALIVE_MS)),
                timeout: Duration::from_millis(u64::from(crate::TIMEOUT_MS)),
                last_reply: None,
                next_subscribe: now,
                subscribed_at: None,
                last_keepalive: now,
                keepalive_sent: None,
                subscribe_sent: false,
                rtt_ms: None,
                audio_at: None,
                mcast_audio_at: None,
                mcast_gap: false,
                mcast: None,
                subscribes: 0,
                error: None,
            }),
            net_cv: Condvar::new(),
            ctl: Mutex::new(Ctl {
                mix_id: cfg.mix.clone(),
                channels: desc.channels.clone(),
                mix: None,
                desk_mix: None,
                pending: BTreeMap::new(),
                next_id: 1,
                next_seq: 1,
                no_mix_said: false,
                offered: Vec::new(),
                token_mixes: false,
            }),
            desc: Mutex::new(desc),
            compiled: Mutex::default(),
            compiled_version: AtomicU64::new(0),
            handover: Mutex::default(),
            jitter: Mutex::new(Jitter::new(
                frame_ms,
                cfg.buffer_ms,
                cfg.min_buffer_ms,
                cfg.max_buffer_ms,
            )),
            engine: Mutex::new(Engine::new()),
            events: Mutex::default(),
            events_cv: Condvar::new(),
            callback: Mutex::default(),
            callback_cv: Condvar::new(),
            stop: AtomicBool::new(false),
            refetch: AtomicBool::new(false),
            push_up: AtomicBool::new(false),
            output_us: AtomicU64::new(0),
            meters_on: AtomicBool::new(false),
            desk_meters: Mutex::default(),
            output_level: Default::default(),
            rendered_us: AtomicU64::new(0),
            born: Instant::now(),
            meters_retry: AtomicBool::new(false),
            cfg,
        });
        let life = Arc::new(Life {
            core: core.clone(),
            threads: Mutex::default(),
        });
        for (name, f) in [
            ("idn-iem-net", net_loop as fn(Arc<Core>)),
            (PUSH_THREAD, push_loop as fn(Arc<Core>)),
        ] {
            let c = core.clone();
            let t = std::thread::Builder::new()
                .name(name.into())
                .spawn(move || f(c))
                .map_err(|e| Error::Io(e.to_string()))?;
            life.threads.lock_ok().push(t);
        }
        let rx = Receiver {
            core: core.clone(),
            _life: life,
        };
        // The session: answered, or refused.
        let end = Instant::now().checked_add(core.cfg.connect_timeout);
        {
            let mut n = core.net.lock_ok();
            loop {
                match &n.session {
                    Session::Ok => break,
                    Session::Refused(Error::Busy(_)) => {}
                    Session::Refused(e) => return Err(e.clone()),
                    Session::Connecting => {}
                }
                let left = time_left(end);
                if left.is_zero() {
                    return Err(Error::Timeout);
                }
                n = core
                    .net_cv
                    .wait_timeout(n, left)
                    .map(|r| r.0)
                    .unwrap_or_else(|e| e.into_inner().0);
            }
        }
        // The mix, briefly (the push channel's first state).
        let end = Instant::now() + Duration::from_secs(1).min(core.cfg.connect_timeout);
        while Instant::now() < end && core.ctl.lock_ok().mix.is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(rx)
    }

    /// Fills `out` with the mix: stereo, interleaved, 48 kHz (`out.len() / 2` frames).
    /// Call it from the audio output's callback, at its pace: the jitter buffer's clock.
    pub fn render(&self, out: &mut [f32]) {
        let core = &self.core;
        let mut eng = core.engine.lock_ok();
        eng.render(out, |e| {
            let v = core.compiled_version.load(Ordering::Acquire);
            if v != e.version
                && let Ok(mut h) = core.handover.try_lock()
            {
                e.take(&mut h);
                e.version = v;
            }
            core.jitter.lock_ok().pop()
        });
        // The output meter's, for `meters` (no lock for it).
        for (k, &(peak, ms)) in eng.level.iter().enumerate() {
            core.output_level[2 * k].store(peak.to_bits(), Ordering::Relaxed);
            core.output_level[2 * k + 1].store(ms.to_bits(), Ordering::Relaxed);
        }
        let us = core.born.elapsed().as_micros() as u64;
        core.rendered_us.store(us.max(1), Ordering::Relaxed);
    }

    /// The mix as played now (`None` until the desk's state came).
    pub fn mix(&self) -> Option<Mix> {
        self.core.ctl.lock_ok().mix.clone()
    }

    /// The mixes it may play, `(id, name)`, as the desk said last: its `iem:` token's, in
    /// the token's order, or for a whole desk's token every mix (empty until the desk's
    /// state came).
    pub fn mixes(&self) -> Vec<(String, String)> {
        let c = self.core.ctl.lock_ok();
        c.offered
            .iter()
            .filter_map(|m| {
                let id = m["id"].as_str()?;
                Some((id.to_owned(), m["name"].as_str().unwrap_or(id).to_owned()))
            })
            .collect()
    }

    /// Plays mix `id` from now on, one of [`mixes`](Self::mixes), without reconnecting:
    /// the flow and the session stay, a `MixChanged` event follows, and the desk is told
    /// (idn-iem.md §I.8.4). Changes to the old mix not sent yet are dropped. Not one of
    /// them: `NoMix`, and the mix played stays.
    pub fn set_mix(&self, id: &str) -> Result<(), Error> {
        let core = &self.core;
        if core.stop.load(Ordering::Relaxed) {
            return Err(Error::Closed);
        }
        let mut c = core.ctl.lock_ok();
        if !c.offered.iter().any(|m| m["id"] == id) {
            return Err(Error::NoMix(format!(
                "{id:?} is not a mix this phone may play"
            )));
        }
        if c.mix_id.as_deref() == Some(id) && c.mix.is_some() {
            return Ok(());
        }
        c.mix_id = Some(id.to_owned());
        c.pending.clear();
        c.mix = None;
        c.desk_mix = None;
        c.no_mix_said = false;
        core.follow(c, None);
        core.event(Event::MixChanged);
        Ok(())
    }

    /// The flow's channels, in order.
    pub fn channels(&self) -> Vec<Channel> {
        self.core.ctl.lock_ok().channels.clone()
    }

    /// A channel's level (dB, −144 off … +10). `ch`: the desk channel's number; a linked
    /// pair by either side.
    pub fn set_level(&self, ch: u16, db: f32) -> Result<(), Error> {
        if !db.is_finite() {
            return Err(Error::Config("level: a number of dB".into()));
        }
        let db = db.clamp(crate::levels::LEVEL_MIN, crate::levels::LEVEL_MAX);
        self.core
            .edit(Some(ch), "level_db", |m, id| entry(m, id).level_db = db)
    }

    /// A channel's pan (−1 left … +1 right; a pair's balance).
    pub fn set_pan(&self, ch: u16, pan: f32) -> Result<(), Error> {
        if !pan.is_finite() {
            return Err(Error::Config("pan: −1 to 1".into()));
        }
        let pan = pan.clamp(-1.0, 1.0);
        self.core
            .edit(Some(ch), "pan", |m, id| entry(m, id).pan = pan)
    }

    pub fn set_mute(&self, ch: u16, on: bool) -> Result<(), Error> {
        self.core
            .edit(Some(ch), "mute", |m, id| entry(m, id).mute = on)
    }

    pub fn set_solo(&self, ch: u16, on: bool) -> Result<(), Error> {
        self.core
            .edit(Some(ch), "solo", |m, id| entry(m, id).solo = on)
    }

    /// The mix's master level (dB, −144 … +10).
    pub fn set_master(&self, db: f32) -> Result<(), Error> {
        if !db.is_finite() {
            return Err(Error::Config("master: a number of dB".into()));
        }
        let db = db.clamp(crate::levels::LEVEL_MIN, crate::levels::LEVEL_MAX);
        self.core.edit(None, "master_db", |m, _| m.master_db = db)
    }

    /// Puts a channel in the mix (at 0 dB, centre) or takes it out.
    pub fn set_in_mix(&self, ch: u16, on: bool) -> Result<(), Error> {
        self.core.edit(Some(ch), "in", |m, id| {
            let id = id.unwrap_or_default();
            if on {
                m.channels.entry(id).or_default();
            } else {
                m.channels.remove(&id);
            }
        })?;
        if !on {
            // (Its other controls' changes on their way go with it.)
            let mut c = self.core.ctl.lock_ok();
            let pre = format!("c{}.", c.lead(ch)?);
            c.pending
                .retain(|k, _| !k.starts_with(&pre) || k.ends_with(".in"));
        }
        Ok(())
    }

    /// How it goes now.
    pub fn status(&self) -> Status {
        // (One lock at a time: the threads take them in their own orders.)
        let core = &self.core;
        let (buffer_ms, target_ms, loss, counters) = {
            let j = core.jitter.lock_ok();
            (j.level_ms(), j.target_ms(), j.loss(), j.counters)
        };
        let mix = {
            let c = core.ctl.lock_ok();
            c.mix.as_ref().map(|m| m.id.clone()).or(c.mix_id.clone())
        };
        let channels = core.compiled.lock_ok().chans.len();
        let desc = core.desc.lock_ok().clone();
        let output_ms = core.output_us.load(Ordering::Relaxed) as f32 / 1000.0;
        let n = core.net.lock_ok();
        let session = n.session == Session::Ok;
        let fresh = n
            .audio_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1));
        let rtt = n.rtt_ms;
        Status {
            connected: session && fresh,
            session,
            push: core.push_up.load(Ordering::Relaxed),
            transport: n.transport,
            asked: n.asked,
            buffer_ms,
            target_ms,
            loss_pct: loss * 100.0,
            rtt_ms: rtt,
            desk_ms: desc.desk_ms,
            output_ms,
            latency_ms: desc.desk_ms + rtt.map_or(1.0, |r| r / 2.0) + buffer_ms + output_ms,
            channels,
            counters,
            subscribes: n.subscribes,
            error: n.error.clone(),
            desk: desc.desk,
            mix,
        }
    }

    /// The next event, waiting up to `timeout` for one.
    pub fn next_event(&self, timeout: Duration) -> Option<Event> {
        let core = &self.core;
        let mut q = core.events.lock_ok();
        let end = Instant::now().checked_add(timeout);
        loop {
            if let Some(e) = q.pop_front() {
                return Some(e);
            }
            let left = time_left(end);
            if left.is_zero() || core.stop.load(Ordering::Relaxed) {
                return None;
            }
            q = core
                .events_cv
                .wait_timeout(q, left)
                .map(|r| r.0)
                .unwrap_or_else(|e| e.into_inner().0);
        }
    }

    /// Events to `f` as they happen (on the library's threads; keep it short), instead
    /// of [`next_event`](Self::next_event)'s queue; `None` back to the queue.
    ///
    /// Once it returns, the callback it replaced is no longer running and won't be called
    /// again: calls of it in flight on other threads are waited for. Called from within an
    /// event callback (this receiver's or another's), it doesn't wait (it would wait for
    /// itself): the old one may then still be running on other threads.
    pub fn set_event_callback(&self, f: Option<EventCallback>) {
        set_callback(&self.core, f);
    }

    /// The desk's meters on or off (idn-iem.md §I.7.1): on, the push channel subscribes
    /// to the desk's `iem_meters` (again after it reconnects), which come at the desk's
    /// rate (`iem_meter_hz`, 10 a second by default); off, it unsubscribes and the last
    /// are forgotten. This phone's own output meter ([`Meters::output`]) is there either
    /// way. Refused by the desk ([`Meters::refused`]), they are asked again when the push
    /// channel reconnects, with a new token ([`Receiver::set_token`]), or when turned on
    /// again.
    pub fn set_meters(&self, on: bool) {
        self.core.meters_on.store(on, Ordering::SeqCst);
        if on {
            self.core.meters_retry.store(true, Ordering::SeqCst);
        } else {
            *self.core.desk_meters.lock_ok() = DeskMeters::default();
        }
    }

    /// The meters now: the desk's last per channel (while asked for and not refused) and
    /// this phone's mix as it plays (falling to silence when [`Receiver::render`] is no
    /// longer called).
    pub fn meters(&self) -> Meters {
        let core = &self.core;
        let lvl = |k: usize| f32::from_bits(core.output_level[k].load(Ordering::Relaxed));
        let since = match core.rendered_us.load(Ordering::Relaxed) {
            0 => None,
            us => Some(
                core.born
                    .elapsed()
                    .saturating_sub(Duration::from_micros(us)),
            ),
        };
        let output = output_levels([lvl(0), lvl(1), lvl(2), lvl(3)], since);
        let on = core.meters_on.load(Ordering::Relaxed);
        let d = core.desk_meters.lock_ok();
        Meters {
            on: on && d.refused.is_none(),
            channels: d.channels.clone(),
            seq: d.seq,
            received: d.received,
            output,
            refused: d.refused.clone(),
        }
    }

    /// The sound output's latency (ms), for [`Status::latency_ms`].
    pub fn set_output_latency_ms(&self, ms: f32) {
        let us = if ms.is_finite() {
            (ms.max(0.0) * 1000.0) as u64
        } else {
            0
        };
        self.core.output_us.store(us, Ordering::Relaxed);
    }

    /// A new token (the old one expiring): used from now on, the session renewed with it.
    pub fn set_token(&self, token: &str) {
        *self.core.token.lock_ok() = token.to_owned();
        self.core.meters_retry.store(true, Ordering::SeqCst);
        let mut n = self.core.net.lock_ok();
        n.next_subscribe = Instant::now();
        n.session = Session::Connecting;
        n.subscribe_sent = false;
    }

    /// Unicast, multicast, or auto, from now on.
    pub fn set_transport(&self, t: Transport) -> Result<(), Error> {
        let core = &self.core;
        let group = core.desc.lock_ok().multicast;
        let now = match t {
            Transport::Multicast if group.is_none() => return Err(Error::NoMulticast),
            Transport::Unicast => Transport::Unicast,
            _ if group.is_none() => Transport::Unicast,
            _ => Transport::Multicast,
        };
        let mut n = core.net.lock_ok();
        n.asked = t;
        n.mcast_gap = false;
        if n.transport != now {
            n.transport = now;
            n.mcast_audio_at = None;
            n.next_subscribe = Instant::now();
            n.session = Session::Connecting;
            n.subscribe_sent = false;
        }
        Ok(())
    }

    /// Ends the session (BYE) and stops; [`render`](Self::render) plays silence after.
    pub fn close(&self) {
        self.core.shut();
    }

    /// The last frame played: its desk time (ns), its AUDIO flags and when it was
    /// played (tests measure the latency with it).
    #[doc(hidden)]
    pub fn last_frame(&self) -> Option<(u64, u8, Instant)> {
        self.core.engine.lock_ok().last
    }
}

/// A channel's entry in `m` (a new one at 0 dB, centre, as the desk makes it).
fn entry(m: &mut Mix, id: Option<u16>) -> &mut ChannelMix {
    m.channels.entry(id.unwrap_or_default()).or_default()
}

fn fetch_description(endpoint: &http::Endpoint, token: &str) -> Result<Description, Error> {
    let (status, body) = endpoint.get("/api/v1/iem", token)?;
    if status != 200 {
        return Err(http::status_error(status, &body, token));
    }
    let v: Value = serde_json::from_slice(&body)
        .map_err(|e| Error::Http(status, format!("the description: {e}")))?;
    Description::parse(&v)
}

impl Ctl {
    /// `ch`'s mix entry's channel (a pair's left side).
    fn lead(&self, ch: u16) -> Result<u16, Error> {
        self.channels
            .iter()
            .find(|c| c.id == ch)
            .map(Channel::lead)
            .ok_or(Error::UnknownChannel(ch))
    }

    /// The desk's mix with this phone's changes on their way laid over it.
    fn merged(&self) -> Option<Mix> {
        let mut m = self.desk_mix.clone()?;
        let Some(local) = &self.mix else {
            return Some(m);
        };
        if local.id != m.id {
            return Some(m);
        }
        for key in self.pending.keys() {
            if key == "master_db" {
                m.master_db = local.master_db;
                continue;
            }
            let Some((id, field)) = key
                .strip_prefix('c')
                .and_then(|k| k.split_once('.'))
                .and_then(|(i, f)| Some((i.parse::<u16>().ok()?, f)))
            else {
                continue;
            };
            let Some(le) = local.channels.get(&id) else {
                m.channels.remove(&id);
                continue;
            };
            let e = m.channels.entry(id).or_default();
            match field {
                "level_db" => e.level_db = le.level_db,
                "pan" => e.pan = le.pan,
                "mute" => e.mute = le.mute,
                "solo" => e.solo = le.solo,
                _ => {}
            }
        }
        Some(m)
    }

    /// The command carrying pending `key`'s value now.
    fn command(&mut self, key: &str) -> Option<(u64, Value)> {
        let m = self.mix.as_ref()?;
        let body = if key == "master_db" {
            json!({"id": m.id, "master_db": m.master_db})
        } else {
            let (id, field) = key.strip_prefix('c')?.split_once('.')?;
            let ch: u16 = id.parse().ok()?;
            let e = m.channels.get(&ch);
            let v = match (field, e) {
                ("in", None) => Value::Null,
                ("in", Some(e)) => {
                    json!({"level_db": e.level_db, "pan": e.pan, "mute": e.mute, "solo": e.solo})
                }
                (_, None) => return None,
                ("level_db", Some(e)) => json!({"level_db": e.level_db}),
                ("pan", Some(e)) => json!({"pan": e.pan}),
                ("mute", Some(e)) => json!({"mute": e.mute}),
                ("solo", Some(e)) => json!({"solo": e.solo}),
                _ => return None,
            };
            json!({"id": m.id, "channels": {id: v}})
        };
        let id = self.next_id;
        self.next_id += 1;
        let seq = self.next_seq;
        self.next_seq += 1;
        let msg = json!({"id": id, "cmd": "iem_mix", "body": body,
                         "control": format!("iem.{}.{key}", m.id), "seq": seq});
        Some((id, msg))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configs_from_json() {
        let c = Config::from_json(
            &json!({"desk": "10.0.0.2", "token": "t", "transport": "multicast",
            "ca_sha256": "AB:CD", "buffer_ms": 20, "udp_port": 29224}),
        )
        .unwrap();
        assert_eq!(c.transport, Transport::Multicast);
        assert_eq!(c.trust, Some(Trust::Sha256("AB:CD".into())));
        assert_eq!((c.buffer_ms, c.udp_port), (20.0, Some(29224)));
        assert!(Config::from_json(&json!({"desk": "x", "transport": "radio"})).is_err());
        assert!(Config::from_json(&json!({})).is_err());
    }

    /// The desk's `iem_meters` (idn-iem.md §I.7.1): its channels by id, a bad entry
    /// skipped; another message is not one.
    #[test]
    fn the_desks_meters_are_read() {
        let v = json!({"type": "iem_meters", "seq": 42,
            "ch": {"1": [-12.0, -15.1], "3": [-144.0, -144.0], "x": [0, 0], "4": "loud"}});
        let (seq, ch) = Meters::parse_desk(&v).unwrap();
        assert_eq!(seq, 42);
        assert_eq!(ch.keys().copied().collect::<Vec<_>>(), [1, 3]);
        assert_eq!(
            ch[&1],
            Level {
                peak_db: -12.0,
                rms_db: -15.1
            }
        );
        assert_eq!(ch[&3].peak_db, -144.0);
        assert!(Meters::parse_desk(&json!({"type": "meters", "seq": 1, "ch": {}})).is_none());
        assert!(Meters::parse_desk(&json!({"type": "iem_meters", "ch": {}})).is_none());
        // Linear to dB, one decimal; nothing is −144.
        let l = Level::of(0.25, 0.25 * 0.25 / 2.0);
        assert_eq!((l.peak_db, l.rms_db), (-12.0, -15.1));
        assert_eq!(Level::of(0.0, 0.0), Level::default());
        let m = Meters {
            on: true,
            channels: ch,
            seq,
            ..Default::default()
        };
        let j = m.to_json();
        assert_eq!(j["channels"]["1"], json!([-12.0, -15.1]));
        assert_eq!((j["seq"].as_u64(), j["age_ms"].is_null()), (Some(42), true));
        assert_eq!(j["output"][0], json!([-144.0, -144.0]));
        assert!(j["refused"].is_null());
    }

    /// The desk's reply to the meters' subscription: one refusing them (named, or an
    /// older desk's naming none) leaves them off, saying why; one refusing another topic
    /// only, or taking them, doesn't; taken again, the refusal is over.
    #[test]
    fn a_refusal_of_the_meters_is_kept() {
        let no = json!({"type": "subscribe", "ok": false, "refused": ["iem_meters"],
            "error": "no meters for you"});
        assert_eq!(meters_refusal(&no).as_deref(), Some("no meters for you"));
        let old = json!({"type": "subscribe", "ok": false, "error": "outside"});
        assert_eq!(meters_refusal(&old).as_deref(), Some("outside"));
        let other = json!({"type": "subscribe", "ok": false, "refused": ["audit"], "error": "x"});
        assert_eq!(meters_refusal(&other), None);
        assert_eq!(
            meters_refusal(&json!({"type": "subscribe", "ok": true})),
            None
        );
        assert_eq!(meters_refusal(&json!({"type": "reply", "ok": false})), None);
        let mut d = DeskMeters {
            seq: 3,
            channels: BTreeMap::from([(1, Level::default())]),
            received: Some(Instant::now()),
            refused: None,
        };
        d.subscribe_reply(&no);
        assert!(d.channels.is_empty() && d.received.is_none());
        assert_eq!(d.refused.as_deref(), Some("no meters for you"));
        d.subscribe_reply(&other);
        assert!(d.refused.is_some());
        d.subscribe_reply(&json!({"type": "subscribe", "ok": true}));
        assert!(d.refused.is_none());
        let m = Meters {
            refused: Some("no".into()),
            ..Default::default()
        };
        assert_eq!(m.to_json()["refused"], "no");
    }

    /// The output meter as `render` left it while it is called; not called for a while,
    /// it falls, and is silent after 2 s.
    #[test]
    fn the_output_meter_falls_without_render() {
        let loud = [0.5, 0.125, 0.25, 0.03125];
        let ms = Duration::from_millis;
        let now = output_levels(loud, Some(ms(10)));
        assert_eq!(now[0], Level::of(0.5, 0.125));
        assert_eq!(
            output_levels(loud, Some(ms(300)))[1],
            Level::of(0.25, 0.03125)
        );
        assert_eq!(output_levels(loud, None)[0], Level::of(0.5, 0.125));
        let later = output_levels(loud, Some(ms(900)));
        assert!(later[0].peak_db < now[0].peak_db - 10.0, "{later:?}");
        assert!(later[0].peak_db > -144.0, "{later:?}");
        let gone = output_levels(loud, Some(ms(2100)));
        assert_eq!(gone, [Level::default(), Level::default()]);
    }

    #[test]
    fn the_merge_keeps_changes_on_their_way() {
        let mut desk = Mix {
            id: "d".into(),
            master_db: -3.0,
            ..Default::default()
        };
        desk.channels.insert(1, ChannelMix::default());
        desk.channels.insert(2, ChannelMix::default());
        let mut local = desk.clone();
        local.master_db = -10.0;
        local.channels.get_mut(&1).unwrap().level_db = -6.0;
        local.channels.insert(
            5,
            ChannelMix {
                pan: 0.5,
                ..Default::default()
            },
        );
        let mut c = Ctl {
            mix_id: Some("d".into()),
            channels: Vec::new(),
            mix: Some(local),
            desk_mix: Some(desk.clone()),
            pending: BTreeMap::new(),
            next_id: 1,
            next_seq: 1,
            no_mix_said: false,
            offered: Vec::new(),
            token_mixes: false,
        };
        for k in ["master_db", "c1.level_db", "c5.pan"] {
            c.pending.insert(
                k.into(),
                Pending {
                    dirty: true,
                    inflight: None,
                },
            );
        }
        // The sound person moved channel 2 meanwhile, and channel 1's pan.
        let mut d = desk;
        d.channels.get_mut(&2).unwrap().level_db = -20.0;
        d.channels.get_mut(&1).unwrap().pan = -1.0;
        c.desk_mix = Some(d);
        let m = c.merged().unwrap();
        assert_eq!(m.master_db, -10.0);
        assert_eq!((m.channels[&1].level_db, m.channels[&1].pan), (-6.0, -1.0));
        assert_eq!(m.channels[&2].level_db, -20.0);
        assert_eq!(m.channels[&5].pan, 0.5);
        let (id, msg) = c.command("c1.level_db").unwrap();
        assert_eq!(id, 1);
        assert_eq!(
            msg["body"],
            json!({"id": "d", "channels": {"1": {"level_db": -6.0}}})
        );
        assert_eq!(
            (msg["control"].as_str(), msg["seq"].as_u64()),
            (Some("iem.d.c1.level_db"), Some(1))
        );
        assert_eq!(c.command("master_db").unwrap().1["seq"], 2);
    }

    /// A receiver whose UDP session goes to `desk`, without its threads: the test drives
    /// `tick` and `reply`. A KEEPALIVE goes at each tick while subscribed.
    fn bare(desk: &UdpSocket) -> Receiver {
        let addr = desk.local_addr().unwrap();
        let now = Instant::now();
        let cfg = Config::default();
        let core = Arc::new(Core {
            token: Mutex::new("old".into()),
            endpoint: http::Endpoint {
                host: "127.0.0.1".into(),
                port: addr.port(),
                addr,
                tls: None,
            },
            client: 42,
            socket: Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
            net: Mutex::new(Net {
                session: Session::Connecting,
                asked: Transport::Unicast,
                transport: Transport::Unicast,
                desk_udp: Some(addr),
                group: None,
                flow: 7,
                layout: 1,
                keepalive: Duration::ZERO,
                timeout: Duration::from_secs(5),
                last_reply: None,
                next_subscribe: now,
                subscribed_at: None,
                last_keepalive: now,
                keepalive_sent: None,
                subscribe_sent: false,
                rtt_ms: None,
                audio_at: None,
                mcast_audio_at: None,
                mcast_gap: false,
                mcast: None,
                subscribes: 0,
                error: None,
            }),
            net_cv: Condvar::new(),
            ctl: Mutex::new(Ctl {
                mix_id: None,
                channels: Vec::new(),
                mix: None,
                desk_mix: None,
                pending: BTreeMap::new(),
                next_id: 1,
                next_seq: 1,
                no_mix_said: false,
                offered: Vec::new(),
                token_mixes: false,
            }),
            desc: Mutex::new(Description {
                desk: "test".into(),
                flow: 7,
                layout: 1,
                channels: Vec::new(),
                multicast: None,
                unicast: Some(addr.port()),
                desk_ms: 10.0,
            }),
            compiled: Mutex::default(),
            compiled_version: AtomicU64::new(0),
            handover: Mutex::default(),
            jitter: Mutex::new(Jitter::new(
                5.0,
                cfg.buffer_ms,
                cfg.min_buffer_ms,
                cfg.max_buffer_ms,
            )),
            engine: Mutex::new(Engine::new()),
            events: Mutex::default(),
            events_cv: Condvar::new(),
            callback: Mutex::default(),
            callback_cv: Condvar::new(),
            stop: AtomicBool::new(false),
            refetch: AtomicBool::new(false),
            push_up: AtomicBool::new(false),
            output_us: AtomicU64::new(0),
            meters_on: AtomicBool::new(false),
            desk_meters: Mutex::default(),
            output_level: Default::default(),
            rendered_us: AtomicU64::new(0),
            born: now,
            meters_retry: AtomicBool::new(false),
            cfg,
        });
        Receiver {
            core: core.clone(),
            _life: Arc::new(Life {
                core,
                threads: Mutex::default(),
            }),
        }
    }

    /// A wait too long to add to now waits for good, not a panic.
    #[test]
    fn a_wait_without_end_does_not_panic() {
        let desk = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx = bare(&desk);
        rx.core.event(Event::MixChanged);
        assert!(matches!(
            rx.next_event(Duration::MAX),
            Some(Event::MixChanged)
        ));
        assert_eq!(time_left(None), Duration::MAX);
        rx.core.stop.store(true, Ordering::SeqCst);
        assert!(rx.next_event(Duration::MAX).is_none(), "stopped: none");
    }

    /// A REPLY names no request: the OK of a KEEPALIVE sent before a change (a new
    /// token, new flags) doesn't stand for the SUBSCRIBE the change needs, whether it
    /// comes before that SUBSCRIBE went or after (that one lost, it goes again).
    #[test]
    fn a_late_keepalive_ok_does_not_stand_for_the_new_subscribe() {
        let desk = UdpSocket::bind("127.0.0.1:0").unwrap();
        desk.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let rx = bare(&desk);
        let core = &rx.core;
        let next = || {
            let mut b = vec![0u8; wire::MAX_PACKET + 1];
            let (len, _) = desk.recv_from(&mut b).unwrap();
            wire::parse(&b[..len]).unwrap()
        };
        let ok = || wire::Reply {
            flow: 7,
            client: 42,
            status: Reply::Ok,
            layout: 1,
            keepalive_ms: 0,
            timeout_ms: 0,
            message: String::new(),
        };
        let session = || core.net.lock_ok().session.clone();
        let subscribed = |token: &str| match next() {
            Packet::Subscribe(s) => s.token == token,
            _ => false,
        };
        core.tick();
        assert!(subscribed("old"));
        core.reply(ok());
        assert_eq!(session(), Session::Ok);
        // A KEEPALIVE goes; the token changes before its OK comes back.
        core.tick();
        assert!(matches!(next(), Packet::Keepalive { .. }));
        rx.set_token("new");
        core.reply(ok());
        assert_eq!(session(), Session::Connecting, "the KEEPALIVE's OK");
        core.tick();
        assert!(subscribed("new"), "the new token sent");
        core.reply(ok());
        assert_eq!(session(), Session::Ok);
        // The KEEPALIVE's OK after the SUBSCRIBE went: still not that one's.
        core.tick();
        assert!(matches!(next(), Packet::Keepalive { .. }));
        rx.set_token("newer");
        core.tick();
        assert!(subscribed("newer"));
        core.reply(ok());
        assert_eq!(session(), Session::Connecting, "the KEEPALIVE's OK");
        core.net.lock_ok().next_subscribe = Instant::now();
        core.tick();
        assert!(subscribed("newer"), "sent again");
        core.reply(ok());
        assert_eq!(session(), Session::Ok);
    }

    /// A KEEPALIVE whose OK was lost before a change (a new token): the next SUBSCRIBE's
    /// OK, taken as that KEEPALIVE's, makes no round trip from the KEEPALIVE's time (one
    /// sample far too long).
    #[test]
    fn a_lost_keepalive_ok_makes_no_round_trip() {
        let desk = UdpSocket::bind("127.0.0.1:0").unwrap();
        desk.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let rx = bare(&desk);
        let core = &rx.core;
        let next = || {
            let mut b = vec![0u8; wire::MAX_PACKET + 1];
            let (len, _) = desk.recv_from(&mut b).unwrap();
            wire::parse(&b[..len]).unwrap()
        };
        let ok = || wire::Reply {
            flow: 7,
            client: 42,
            status: Reply::Ok,
            layout: 1,
            keepalive_ms: 0,
            timeout_ms: 0,
            message: String::new(),
        };
        core.tick();
        assert!(matches!(next(), Packet::Subscribe(_)));
        core.reply(ok());
        // A KEEPALIVE goes; the token changes, and its OK never comes.
        core.tick();
        assert!(matches!(next(), Packet::Keepalive { .. }));
        std::thread::sleep(Duration::from_millis(300));
        rx.set_token("new");
        core.tick();
        assert!(matches!(next(), Packet::Subscribe(_)));
        core.reply(ok());
        assert_eq!(core.net.lock_ok().rtt_ms, None);
    }

    /// Auto, fallen back to unicast when multicast audio stopped, and the desk has no room
    /// for another unicast phone: back to the group, not refused for good.
    #[test]
    fn auto_goes_back_to_multicast_when_unicast_is_full() {
        let desk = UdpSocket::bind("127.0.0.1:0").unwrap();
        desk.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let rx = bare(&desk);
        let core = &rx.core;
        let flags = || {
            let mut b = vec![0u8; wire::MAX_PACKET + 1];
            let (len, _) = desk.recv_from(&mut b).unwrap();
            match wire::parse(&b[..len]).unwrap() {
                Packet::Subscribe(s) => s.flags,
                p => panic!("not a SUBSCRIBE: {p:?}"),
            }
        };
        {
            let now = Instant::now();
            let mut n = core.net.lock_ok();
            n.asked = Transport::Auto;
            n.transport = Transport::Multicast;
            n.group = Some((Ipv4Addr::new(239, 1, 2, 3), 29_400));
            n.session = Session::Ok;
            n.last_reply = Some(now);
            n.subscribed_at = Some(now - Duration::from_secs(10));
            n.mcast_audio_at = Some(now - Duration::from_secs(5));
        }
        // Multicast audio stopped: unicast asked for.
        core.tick();
        assert_eq!(core.net.lock_ok().transport, Transport::Unicast);
        assert_eq!(flags(), wire::WANT_UNICAST);
        // The desk is full for unicast: back to the group, asked for again later.
        core.reply(wire::Reply {
            flow: 7,
            client: 42,
            status: Reply::Full,
            layout: 1,
            keepalive_ms: 0,
            timeout_ms: 0,
            message: "the desk sends to 1 phones already".into(),
        });
        assert_eq!(core.net.lock_ok().transport, Transport::Multicast);
        core.net.lock_ok().next_subscribe = Instant::now();
        core.tick();
        assert_eq!(flags(), wire::WANT_MULTICAST);
    }
}
