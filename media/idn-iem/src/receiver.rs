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
//! - **Connecting** ([`Receiver::connect`]): the flow's description and the
//!   session's keys (`GET /api/v1/iem`: over a checked certificate, or on the desk's own
//!   machine), a UDP session (SUBSCRIBE, unicast or multicast; KEEPALIVE every second; subscribed
//!   again on UNKNOWN or when the desk stops answering), the push channel
//!   (`GET /api/v1/events`) for the mix. A REPLY's refusal is a typed [`Error`].
//! - **Receiving** (`timed`, on the sound engine, idn-sound): each packet is decoded as it
//!   arrives, one Opus decoder per channel the mix uses, into a ring by sample number; what
//!   doesn't come in time is concealed (Opus PLC, then the engine's own).
//! - **Mixing** ([`mixing`]): levels, pans (a pair's balance), mutes, solos, master; gains
//!   glide over 5 ms. Output: stereo f32, pulled from the app's audio callback by
//!   [`Receiver::render`] or, by an output that knows when each block is heard,
//!   [`Receiver::render_timed`].
//! - **Following the mix:** the desk's `state` (the musician's and the sound person's
//!   changes alike) applied live; this phone's changes ([`Receiver::set_level`] …) heard
//!   at once and sent as partial `iem_mix` commands with per-control sequence numbers.
//!   While a change of this phone's is on its way, the desk's older value for that
//!   control doesn't pull the fader back.
//! - **Meters** ([`Receiver::set_meters`], [`Receiver::meters`]): the desk's level of
//!   each flow channel over the push channel while asked for, and this phone's own mix
//!   as it plays.
//!
//! Threads: three of its own (the UDP session and audio, whose packets are decoded there;
//! the push channel and the description; the one that covers the frames that don't come)
//! and, while multicast, a fourth. [`Receiver::render`] runs on the caller's (audio)
//! thread: it mixes and plays there. It holds the playing side's lock while it runs (taken
//! elsewhere only by [`Receiver::prepare_output`]) and waits for no other.

pub mod http;
pub mod mixing;
mod net;
mod timed;
mod types;

pub use mixing::{Channel, ChannelMix, Mix, Side};
pub use types::*;

use net::*;

use crate::wire::{self, Packet, Status as Reply};
use mixing::Compiled;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The longest a connect may take, for a [`Config::connect_timeout`] past what the clock
/// can tell.
const LONGEST_CONNECT: Duration = Duration::from_secs(3600);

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
    /// The session's key (this phone's alone) and the multicast copy's (every listener's).
    key: wire::Key,
    flow_key: wire::Key,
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
        let key = |k: &str| {
            v["session"][k]
                .as_str()
                .and_then(wire::Key::from_hex)
                .ok_or_else(|| bad(k))
        };
        Ok(Description {
            key: key("key")?,
            flow_key: key("flow_key")?,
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
    /// What this phone's packets and the desk's to it alone are tagged with, and the
    /// multicast copy (from the desk's API).
    key: wire::Key,
    flow_key: wire::Key,
    /// The packets sent under `key`, and the newest REPLY's count.
    sent: u64,
    heard: u64,
    /// The newest frame's number, as a REPLY or a frame taken said it: frames far from it
    /// are old ones sent again. `None` until the desk's first REPLY under `key`.
    seq: Option<u32>,
    /// When an untagged "no such session" was last followed ([`Core::packet`]).
    hinted: Option<Instant>,
    /// A new token the desk hasn't been shown yet: no SUBSCRIBE until its API has taken
    /// it with the description.
    rejoin: bool,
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

/// `render` not called for this long, with nothing said about it: the sound output takes
/// no sound (longer than any card's buffer, whose callbacks come at least that often).
const OUTPUT_SILENT: Duration = Duration::from_secs(1);

/// Why nothing is heard ([`Receiver::output_stopped`]): `said`, the output's own reason,
/// once `render` isn't being called; without one, only after longer.
fn stopped_why(said: Option<String>, since_render: Duration) -> Option<String> {
    match said {
        Some(why) if since_render > OUTPUT_STALE => Some(why),
        None if since_render > OUTPUT_SILENT => Some(format!(
            "it has taken no sound for {:.0} s",
            since_render.as_secs_f32()
        )),
        _ => None,
    }
}

type Callback = Arc<dyn Fn(&Event) + Send + Sync>;

/// The site's time now, ns since the PTP epoch, while this machine follows the site clock
/// ([`Receiver::set_site_clock`]). Called on the library's network threads, once a packet.
pub type SiteClock = Arc<dyn Fn() -> Option<i128> + Send + Sync>;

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
    /// The mix compiled last.
    compiled: Mutex<Compiled>,
    /// The flow on the sound engine.
    timed: timed::Timed,
    /// How this machine tells the site's time, if it does.
    site_clock: Mutex<Option<SiteClock>>,
    events: Mutex<VecDeque<Event>>,
    events_cv: Condvar,
    callback: Mutex<Sink>,
    callback_cv: Condvar,
    stop: AtomicBool,
    refetch: AtomicBool,
    /// … at once, whatever became of the tries before (a new token).
    refetch_now: AtomicBool,
    push_up: AtomicBool,
    /// The sound output's latency, µs.
    output_us: AtomicU64,
    /// Why the sound output stopped ([`Receiver::set_output_error`]).
    output_error: Mutex<Option<String>>,
    /// See [`Status::output_errors`].
    output_errors: AtomicU64,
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

impl Core {
    /// This receiver's steady clock, ns: what the flow is timed by.
    fn steady_ns(&self) -> idn_sound::time::Ns {
        self.born.elapsed().as_nanos() as idn_sound::time::Ns
    }

    /// The output meter's reading, for `meters` (no lock for it), and that sound was taken.
    fn rendered(&self, level: [(f32, f32); 2]) {
        for (k, (peak, ms)) in level.into_iter().enumerate() {
            self.output_level[2 * k].store(peak.to_bits(), Ordering::Relaxed);
            self.output_level[2 * k + 1].store(ms.to_bits(), Ordering::Relaxed);
        }
        let us = self.born.elapsed().as_micros() as u64;
        self.rendered_us.store(us.max(1), Ordering::Relaxed);
    }

    /// How long ago [`Receiver::render_timed`] last ran (`None`: never).
    fn since_render(&self) -> Option<Duration> {
        match self.rendered_us.load(Ordering::Relaxed) {
            0 => None,
            us => Some(
                self.born
                    .elapsed()
                    .saturating_sub(Duration::from_micros(us)),
            ),
        }
    }
}

/// A lock a panicked holder left is still taken. (`idn_common::sync::LockOk`'s shape: on the
/// phones this library has no idn-common of its own, only with `play`; so too its random id
/// and its push channel's retry wait below.)
pub(crate) trait LockOk<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T>;
    /// `None` only while another thread holds it.
    fn try_lock_ok(&self) -> Option<MutexGuard<'_, T>>;
}

impl<T> LockOk<T> for Mutex<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn try_lock_ok(&self) -> Option<MutexGuard<'_, T>> {
        match self.try_lock() {
            Ok(g) => Some(g),
            Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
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
        // (Taken out first: the lock is free while they are waited for.)
        let threads = std::mem::take(&mut *self.threads.lock_ok());
        for t in threads {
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
        if !cfg.buffer_ms.is_finite() {
            return Err(Error::Config("buffer_ms: a number of ms".into()));
        }
        // One end for the whole call. (Each part had a limit of its own, and the app
        // waited for their sum.)
        let end = Instant::now()
            .checked_add(cfg.connect_timeout)
            .unwrap_or_else(|| Instant::now() + LONGEST_CONNECT);
        let endpoint = http::Endpoint::new(
            &cfg.desk,
            cfg.trust.as_ref(),
            cfg.machine.as_deref(),
            cfg.plain,
            end,
        )?;
        let client = random_client();
        let desc = fetch_description(&endpoint, client, &cfg.token, end)?;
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
        let timed = timed::Timed::new(timed::TimedSettings::of(&cfg))
            .ok_or_else(|| Error::Config("the sound engine at 48 kHz".into()))?;
        let now = Instant::now();
        let core = Arc::new(Core {
            token: Mutex::new(cfg.token.clone()),
            endpoint: endpoint.clone(),
            client,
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
                key: desc.key.clone(),
                flow_key: desc.flow_key.clone(),
                sent: 0,
                heard: 0,
                seq: None,
                hinted: None,
                rejoin: false,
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
            timed,
            site_clock: Mutex::new(None),
            events: Mutex::default(),
            events_cv: Condvar::new(),
            callback: Mutex::default(),
            callback_cv: Condvar::new(),
            stop: AtomicBool::new(false),
            refetch: AtomicBool::new(false),
            refetch_now: AtomicBool::new(false),
            push_up: AtomicBool::new(false),
            output_us: AtomicU64::new(0),
            output_error: Mutex::default(),
            output_errors: AtomicU64::new(0),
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
            ("idn-iem-late", late_loop as fn(Arc<Core>)),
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
        core.answered(Some(end))?;
        // The mix, briefly (the push channel's first state).
        let end = end.min(Instant::now() + Duration::from_secs(1));
        while Instant::now() < end && core.ctl.lock_ok().mix.is_none() {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(rx)
    }

    /// Fills `out` with the mix: stereo, interleaved, 48 kHz (`out.len() / 2` frames), to be
    /// heard [`set_output_latency_ms`](Self::set_output_latency_ms) from now. Call it from
    /// the audio output's callback, at its pace. (An output that knows the latency of each
    /// block calls [`render_timed`](Self::render_timed).)
    pub fn render(&self, out: &mut [f32]) {
        let core = &self.core;
        // (An output prepared for another rate is gone: this one is 48 kHz.)
        let mut playing = core.timed.out.lock_ok();
        if playing.rate() != crate::RATE {
            playing.prepare(crate::RATE);
        }
        drop(playing);
        let us = core.output_us.load(Ordering::Relaxed);
        self.render_timed(out, us.saturating_mul(1000) as i64);
    }

    /// How this machine tells the site's time (`None`: it can't, as at first). Where the
    /// desk's times are the site's too, its frames are placed by them, not by when they
    /// arrive, and the time they take on the network is known: it is in
    /// [`Status::latency_ms`] as it is, not as half a round trip. As long as the desk's times
    /// can be right: [`Status::clock`]. (`play` gives its own, if the program is connected
    /// to the Node.)
    pub fn set_site_clock(&self, clock: Option<SiteClock>) {
        *self.core.site_clock.lock_ok() = clock;
    }

    /// The sound output runs at `rate` frames a second, and
    /// [`render_timed`](Self::render_timed) fills blocks of that rate from now on. Before
    /// the output starts (it takes memory).
    pub fn prepare_output(&self, rate: u32) -> Result<(), Error> {
        if self.core.timed.out.lock_ok().prepare(rate) {
            Ok(())
        } else {
            Err(Error::Config(format!("no sound output at {rate} Hz")))
        }
    }

    /// Fills `out` (stereo, interleaved, at the rate of
    /// [`prepare_output`](Self::prepare_output), 48 kHz without) with what is to be heard
    /// `latency_ns` from now on, as the sound output says of this block.
    pub fn render_timed(&self, out: &mut [f32], latency_ns: i64) {
        let core = &self.core;
        let mut playing = core.timed.out.lock_ok();
        playing.block(out, core.steady_ns(), latency_ns);
        core.rendered(playing.level);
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
        let (figures, loss, counters) = core.timed.figures();
        let clock = core.timed.desk_clock();
        let mix = {
            let c = core.ctl.lock_ok();
            c.mix.as_ref().map(|m| m.id.clone()).or(c.mix_id.clone())
        };
        let channels = core.compiled.lock_ok().chans.len();
        let desc = core.desc.lock_ok().clone();
        // (The coder's part of the engine's sum is in the desk's figure already.)
        let here_ms = (figures.whole_ms - figures.source_ms).max(0.0);
        let output_error = core.output_error.lock_ok().clone();
        let n = core.net.lock_ok();
        let session = n.session == Session::Ok;
        let fresh = n
            .audio_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1));
        let rtt = n.rtt_ms;
        // (On the site clock the way here is in the engine's sum, and as last seen after it.)
        let way_ms = if figures.network_whole {
            0.0
        } else {
            rtt.map_or(1.0, |r| r / 2.0)
        };
        Status {
            connected: session && fresh,
            session,
            push: core.push_up.load(Ordering::Relaxed),
            transport: n.transport,
            asked: n.asked,
            buffer_ms: figures.buffer_ms,
            target_ms: figures.target_ms,
            net_ms: figures.net_ms,
            net_learned_ms: figures.net_learned_ms,
            brief_ms: figures.brief_ms,
            dead_moments: figures.dead_moments,
            longest_dead_ms: figures.longest_dead_ms,
            loss_pct: loss * 100.0,
            rtt_ms: rtt,
            clock: clock.name,
            clock_off_ms: clock.off_ns.map(|ns| ns as f32 / 1e6),
            way_or_clock_ms: clock.way_or_ns.map(|ns| ns as f32 / 1e6),
            desk_ms: desc.desk_ms,
            output_ms: figures.output_ms,
            latency_ms: desc.desk_ms + way_ms + here_ms,
            channels,
            counters,
            subscribes: n.subscribes,
            output_errors: core.output_errors.load(Ordering::Relaxed),
            error: output_error.or_else(|| n.error.clone()),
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
        let output = output_levels([lvl(0), lvl(1), lvl(2), lvl(3)], core.since_render());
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

    /// The sound output's latency (ms), for [`render`](Self::render): how long after a call
    /// what it fills is heard.
    pub fn set_output_latency_ms(&self, ms: f32) {
        let us = if ms.is_finite() {
            (ms.max(0.0) * 1000.0) as u64
        } else {
            0
        };
        self.core.output_us.store(us, Ordering::Relaxed);
    }

    /// The sound output stopped, and why (`None`: it plays again): in [`Status::error`]
    /// until then, and an [`Error::Output`] event when it is news. (`play` says its own.)
    pub fn set_output_error(&self, why: Option<String>) {
        let news = {
            let mut now = self.core.output_error.lock_ok();
            let news = *now != why;
            now.clone_from(&why);
            news
        };
        if let Some(why) = why.filter(|_| news) {
            let e = Error::Output(why);
            self.core.event(Event::Error(e));
        }
    }

    /// Whether the sound output takes no sound now, and why: [`render`](Self::render) isn't
    /// being called, for the reason said with
    /// [`set_output_error`](Self::set_output_error) or, with none said, for a second. The
    /// desk's flow may be there all the same ([`Status::connected`]). An output that hasn't
    /// begun a second after connecting counts too.
    pub fn output_stopped(&self) -> Option<String> {
        let core = &self.core;
        let since = core.since_render().unwrap_or_else(|| core.born.elapsed());
        stopped_why(core.output_error.lock_ok().clone(), since)
    }

    /// Counts an error of the sound output's, one it plays on after too (its buffer ran
    /// empty): [`Status::output_errors`]. (`play` counts its own.)
    pub fn note_output_error(&self) {
        self.core.output_errors.fetch_add(1, Ordering::Relaxed);
        self.core.timed.card_fault();
    }

    /// A new token (the old one expiring): used from now on, the session renewed with it
    /// (shown to the desk over its HTTPS API; the flow's packets carry none).
    pub fn set_token(&self, token: &str) {
        *self.core.token.lock_ok() = token.to_owned();
        self.core.meters_retry.store(true, Ordering::SeqCst);
        let mut n = self.core.net.lock_ok();
        n.next_subscribe = Instant::now();
        n.session = Session::Connecting;
        n.subscribe_sent = false;
        n.rejoin = true;
        drop(n);
        self.core.refetch.store(true, Ordering::SeqCst);
        self.core.refetch_now.store(true, Ordering::SeqCst);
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
}

/// A channel's entry in `m` (a new one at 0 dB, centre, as the desk makes it).
fn entry(m: &mut Mix, id: Option<u16>) -> &mut ChannelMix {
    m.channels.entry(id.unwrap_or_default()).or_default()
}

/// The flow's description and, for session `client`, its keys.
fn fetch_description(
    endpoint: &http::Endpoint,
    client: u64,
    token: &str,
    end: Instant,
) -> Result<Description, Error> {
    let (status, body) = endpoint.get(&format!("/api/v1/iem?client={client:016x}"), token, end)?;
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
mod tests;
