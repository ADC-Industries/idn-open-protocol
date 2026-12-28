//! `sync/1` (spec/extensions/idn-extensions.md §E.14): frame-accurate presentation.
//! Displays in the same sync group show each frame at the same moment: at its sender's
//! timestamp, converted to the receiver's clock, plus the group's delay.
//!
//! Turn it on per input with [`InputConfig::sync`](crate::input::InputConfig::sync):
//!
//! ```no_run
//! use idn_open_protocol::input::{Input, InputConfig};
//! use idn_open_protocol::sync::{SyncConfig, SyncDelay};
//! # fn main() -> std::io::Result<()> {
//! let left = Input::open(InputConfig {
//!     sync: Some(SyncConfig::new("stage", SyncDelay::Auto)),
//!     ..InputConfig::new("SERVER (Stage left)")
//! })?;
//! let right = Input::open(InputConfig {
//!     sync: Some(SyncConfig::new("stage", SyncDelay::Auto)),
//!     ..InputConfig::new("SERVER (Stage right)")
//! })?;
//! // Each input hands over every frame at its presentation time: show what arrives.
//! # Ok(())
//! # }
//! ```
//!
//! Each synced picture (and audio block) carries its presentation instant:
//! [`VideoIn::present_at`](crate::input::VideoIn::present_at) on this machine's monotonic
//! clock, and [`present_site_us`](crate::input::VideoIn::present_site_us) on the clock
//! frames are stamped with. A display that renders to vsync itself asks for frames a
//! little early with [`SyncConfig::with_lead`] and queues each for the refresh nearest its
//! instant, rather than waiting for the hand-over and then for the next refresh (up to a
//! refresh of jitter). Late pictures are still dropped by the real instant. The lead is
//! for pictures only: audio blocks are still handed over at their instant (a renderer
//! that plays sound on arrival stays in step with the pictures it shows on time).
//!
//! ```no_run
//! use idn_open_protocol::input::{Input, InputConfig, InputEvent};
//! use idn_open_protocol::sync::{SyncConfig, SyncDelay};
//! use std::time::{Duration, Instant};
//! # fn queue_for_vsync(_: idn_open_protocol::input::VideoIn, _: Instant) {}
//! # fn main() -> std::io::Result<()> {
//! let wall = Input::open(InputConfig {
//!     // Two refreshes at 50 Hz of slack for the renderer.
//!     sync: Some(SyncConfig::new("wall", SyncDelay::Auto).with_lead(Duration::from_millis(40))),
//!     ..InputConfig::new("SERVER (Wall)")
//! })?;
//! while let Some(ev) = wall.recv(Duration::from_millis(100)) {
//!     if let InputEvent::Video(v) = ev {
//!         let at = v.present_at.unwrap_or_else(Instant::now);
//!         queue_for_vsync(v, at); // the first refresh at or after `at`
//!     }
//! }
//! # Ok(())
//! # }
//! ```

use crate::input::InputEvent;
use idn_common::sync::LockOk as _;
use std::collections::{BTreeMap, BinaryHeap, VecDeque};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The extension token (§E.14).
pub const TOKEN: &str = "sync/1";
/// Longest sync group name, in characters.
pub const MAX_GROUP: usize = 64;

/// How long a synced display waits before showing a frame (§E.14.2). Every display of
/// a group should use the same setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncDelay {
    /// A fixed number of frame periods of the source (for example 2, 3 or 5).
    Frames(u32),
    /// A fixed delay in milliseconds.
    Millis(u32),
    /// The smallest delay that lets every display of the group show every frame on
    /// time, agreed through the sender (§E.14.4).
    Auto,
}

/// How the sender's clock is related to this machine's (§E.14.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncClock {
    /// Measured with pings (works anywhere).
    #[default]
    Measured,
    /// The machines' clocks are synchronised already (PTP, or good NTP): no offset.
    System,
}

/// Frame-accurate presentation for one input (§E.14). `None` in
/// [`InputConfig::sync`](crate::input::InputConfig::sync) is off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncConfig {
    /// The group this display belongs to (`stage`, `screens`, …): displays of a group are
    /// shown in step; groups are independent. At most [`MAX_GROUP`] characters.
    pub group: String,
    /// How long to wait before showing a frame.
    pub delay: SyncDelay,
    /// How the sender's clock is known.
    pub clock: SyncClock,
    /// How long before its presentation instant a held picture is handed over (default
    /// zero: at that instant). A display that renders to vsync itself sets about a
    /// refresh or two here and queues each picture for the refresh nearest its
    /// [`VideoIn::present_at`](crate::input::VideoIn::present_at); late pictures are still
    /// judged by the real presentation instant, not the early hand-over. Pictures only:
    /// audio blocks are handed over at their instant (still carrying it), so sound played
    /// on arrival doesn't run the lead ahead of the picture (see
    /// [`audio_lead`](Self::audio_lead)).
    pub lead: Duration,
    /// How long before its instant an audio block is handed over (default zero): for an
    /// output that schedules sound itself against the instant it carries (Android's
    /// AAudio, idn-display.md §D.9.3), at least the output's own latency, else every
    /// block would arrive too late to be heard on time.
    pub audio_lead: Duration,
    /// How long a compressed picture takes from here to the screen (a hardware decoder
    /// fed ahead of the moment, idn-display.md §D.9.2): counted in this display's need
    /// for the group's automatic delay, so the delay leaves it that time.
    pub decode_allowance: Duration,
}

impl SyncConfig {
    /// Sync in `group` with `delay`, measuring the clock offset.
    pub fn new(group: &str, delay: SyncDelay) -> Self {
        SyncConfig {
            group: group.chars().take(MAX_GROUP).collect(),
            delay,
            clock: SyncClock::Measured,
            lead: Duration::ZERO,
            audio_lead: Duration::ZERO,
            decode_allowance: Duration::ZERO,
        }
    }

    /// The same, with held pictures handed over `lead` before their presentation instant
    /// (see [`lead`](Self::lead)).
    pub fn with_lead(mut self, lead: Duration) -> Self {
        self.lead = lead;
        self
    }

    /// The same, with audio blocks handed over `lead` before their instant (see
    /// [`audio_lead`](Self::audio_lead)).
    pub fn with_audio_lead(mut self, lead: Duration) -> Self {
        self.audio_lead = lead;
        self
    }

    /// The same, with compressed pictures' time to the screen counted in the need (see
    /// [`decode_allowance`](Self::decode_allowance)).
    pub fn with_decode_allowance(mut self, d: Duration) -> Self {
        self.decode_allowance = d;
        self
    }
}

/// How a synced input's sound is played by time on a card here ([`Input::set_sync_sound`]).
///
/// [`Input::set_sync_sound`]: crate::input::Input::set_sync_sound
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SyncSound {
    /// How long before its first sample is to be heard a block must be handed over: the
    /// card's block and output delay and what is held on the way
    /// ([`Lane::card_need`](crate::audio::Lane::card_need)). Never anything made from the
    /// group's delay: the delay is made from this.
    pub card: Duration,
    /// The sound's need counts in this display's, for the group's automatic delay (§E.14.4):
    /// every picture of the group waits until this display's sound can be on time with its
    /// own. Off, the need is measured and said only.
    pub hold_pictures: bool,
    /// The most the sound adds to what the pictures need.
    pub hold_max: Duration,
}

/// Sync figures for [`InputStats::sync`](crate::input::InputStats::sync) (§E.14.6).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncStats {
    /// `fixed`, `auto`, or `unclocked` (the source doesn't do `sync/1`: frames wait the
    /// fixed delay from their arrival).
    pub mode: &'static str,
    /// The group.
    pub group: String,
    /// The delay in use, in milliseconds.
    pub delay_ms: f64,
    /// The sender's clock minus this one, in microseconds, once measured.
    pub offset_us: Option<i64>,
    /// The spread of the offset samples used, in microseconds: the measurement's
    /// uncertainty.
    pub offset_spread_us: Option<i64>,
    /// The last frame's timestamp was site time from the grandmaster this machine
    /// follows (`<x_idn_clock>`, idn-clock.md §C.3): its offset was taken as zero, not
    /// [`offset_us`](Self::offset_us) (§E.14.3).
    pub site_clock: bool,
    /// What this display needs (auto mode's input), in milliseconds.
    pub need_ms: Option<f64>,
    /// The delay this display's sound needs to be heard at its pictures' moments, in
    /// milliseconds, measured as the pictures' need is and not held to
    /// [`SyncSound::hold_max`]. `None` without [`SyncSound`], or sound on this machine's
    /// site clock.
    pub sound_need_ms: Option<f64>,
    /// What that adds to the pictures' need, held to [`SyncSound::hold_max`]: counted in
    /// `need_ms` with [`SyncSound::hold_pictures`], else what it would add.
    pub sound_adds_ms: Option<f64>,
    /// Frames ready after their presentation time, dropped to stay in step.
    pub late: usize,
}

/// Microseconds since the Unix epoch, now, on the clock frames are stamped with (site
/// time while the machine's site clock is usable, else the system's): the system's clock
/// here measured the offset between two system clocks while frames carried site time, and
/// a sender's system clock off the site's had every frame dropped as late.
fn wall_us() -> i64 {
    crate::api::timestamp_now() / 10
}

/// A clock step (§2.7): a frame more than this far from its expected time.
const STEP_US: i64 = 2_000_000;
/// The need is the 99th percentile of lateness over this window, plus a frame.
const NEED_WINDOW: Duration = Duration::from_secs(10);
/// Delay used in auto mode before anything is known: three frame periods.
const START_FRAMES: f64 = 3.0;
/// The longest group delay, in milliseconds (announced or reported).
const MAX_DELAY_MS: f64 = 10_000.0;
/// The default cap on one receiver's reported need (§E.14.4), in milliseconds.
const DEFAULT_MAX_NEED_MS: f64 = 2_000.0;
/// The configured cap, as f64 bits; `u64::MAX` means "read the environment first".
static MAX_NEED_BITS: AtomicU64 = AtomicU64::new(u64::MAX);

/// The largest need a receiver's report counts for (§E.14.4): one slow or broken display
/// must not hold its whole sync group far behind. Configurable with
/// `IDN_SYNC_MAX_NEED_MS` (or [`set_max_need_ms`]); the default is 2 s, and it is held to
/// the overall [`MAX_DELAY_MS`] ceiling. Set it to `MAX_DELAY_MS` for effectively no cap.
pub fn max_need_ms() -> f64 {
    let bits = MAX_NEED_BITS.load(Ordering::Relaxed);
    if bits != u64::MAX {
        return f64::from_bits(bits);
    }
    let v = idn_common::switches::value("IDN_SYNC_MAX_NEED_MS")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map_or(DEFAULT_MAX_NEED_MS, |v| v.clamp(0.0, MAX_DELAY_MS));
    MAX_NEED_BITS.store(v.to_bits(), Ordering::Relaxed);
    v
}

/// The default of [`max_open_need_ms`], in milliseconds.
const DEFAULT_MAX_OPEN_NEED_MS: f64 = 500.0;

/// The largest need a receiver without credentials counts for (`IDN_SYNC_MAX_OPEN_NEED_MS`,
/// default 500 ms; [`max_need_ms`] holds it too), in a group where none has them: anyone on
/// the network can report one.
pub fn max_open_need_ms() -> f64 {
    static SET: OnceLock<f64> = OnceLock::new();
    *SET.get_or_init(|| {
        idn_common::switches::value("IDN_SYNC_MAX_OPEN_NEED_MS")
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map_or(DEFAULT_MAX_OPEN_NEED_MS, |v| v.clamp(0.0, MAX_DELAY_MS))
    })
}

/// The default of [`settle_time`], in milliseconds.
const DEFAULT_SETTLE_MS: f64 = 1_000.0;

/// How long after a connection's first timed picture its pictures don't count in the
/// receiver's need (`IDN_SYNC_SETTLE_MS`, default 1 s, at most 10 s; 0: all count): the
/// first ones are late by the connection's start, and would raise the whole group's delay.
fn settle_time() -> Duration {
    static SET: OnceLock<Duration> = OnceLock::new();
    *SET.get_or_init(|| {
        let ms = idn_common::switches::value("IDN_SYNC_SETTLE_MS")
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map_or(DEFAULT_SETTLE_MS, |v| v.clamp(0.0, 10_000.0));
        Duration::from_secs_f64(ms / 1000.0)
    })
}

/// A whole number set in the environment, held to `least`–`most`; `default` without one.
fn whole(name: &str, default: u64, least: u64, most: u64) -> u64 {
    idn_common::switches::value(name)
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map_or(default, |v| v.clamp(least, most))
}

/// In how many separate seconds of [`NEED_WINDOW`] pictures must have been as late as a
/// display's need says (`IDN_SYNC_RISE_AFTER`, default 2, 1 to 10; 1: once is enough).
fn rise_after() -> usize {
    static SET: OnceLock<usize> = OnceLock::new();
    *SET.get_or_init(|| whole("IDN_SYNC_RISE_AFTER", 2, 1, 10) as usize)
}

/// How long a group's delay is held after a need last asked for it, before it comes down
/// (`IDN_SYNC_FALL_AFTER_S`, default 30 s, 5 to 600).
fn fall_after() -> Duration {
    static SET: OnceLock<Duration> = OnceLock::new();
    *SET.get_or_init(|| Duration::from_secs(whole("IDN_SYNC_FALL_AFTER_S", 30, 5, 600)))
}

/// Sets the per-receiver need cap (§E.14.4), in milliseconds, held to the [`MAX_DELAY_MS`]
/// ceiling. A Node or panel can call this to override `IDN_SYNC_MAX_NEED_MS`.
pub fn set_max_need_ms(ms: f64) {
    let v = if ms.is_finite() {
        ms.clamp(0.0, MAX_DELAY_MS)
    } else {
        MAX_DELAY_MS
    };
    MAX_NEED_BITS.store(v.to_bits(), Ordering::Relaxed);
}
/// A frame period from a source's frame rate, held to 0.5 ms–1 s: a source declaring
/// 1/4,000,000,000 fps made a synced display hold every frame for ages (memory).
fn frame_period_ms(n: u32, d: u32) -> f64 {
    (1000.0 * d as f64 / n as f64).clamp(0.5, 1000.0)
}

struct Held {
    /// When it is handed over: its presentation instant, less the lead for a picture.
    at: Instant,
    seq: u64,
    event: InputEvent,
}

impl PartialEq for Held {
    fn eq(&self, o: &Self) -> bool {
        (self.at, self.seq) == (o.at, o.seq)
    }
}
impl Eq for Held {}
impl PartialOrd for Held {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Held {
    /// Earliest first in a max-heap.
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (o.at, o.seq).cmp(&(self.at, self.seq))
    }
}

/// What [`Receiver::moment`] works a moment out from.
struct Timed<'a> {
    /// The sender's (100 ns).
    timestamp: i64,
    /// The picture's or block's (its site clock's tag, if any).
    metadata: Option<&'a str>,
    frame_rate: Option<(u32, u32)>,
    /// 1 or 2: a field on its own; 0 otherwise.
    field_id: u32,
    received: Instant,
    /// Pictures: how late this one is counts in the need, with this much more (ms). `None`:
    /// it doesn't count (sound).
    lateness: Option<f64>,
}

/// When something is presented.
#[derive(Debug, PartialEq)]
struct Moment {
    /// On this machine's monotonic clock (past, if it is late).
    at: Instant,
    /// The same on the clock frames are stamped with ([`wall_us`]).
    wall: i64,
    due: Due,
}

/// How [`Moment::at`] came about.
#[derive(Debug, PartialEq)]
enum Due {
    /// By its timestamp, this many microseconds from now (0 or less: now or past).
    In(i64),
    /// The sender's clock stepped: now.
    Step,
    /// The delay from its arrival: the sender's clock isn't known.
    FromArrival,
}

/// What a synced input keeps of the session it is in: a new session is a new one of these.
#[derive(Default)]
pub(crate) struct Peer {
    /// The source lists `sync/1`: its timestamps can be related to this clock.
    clocked: bool,
    /// Pings sent: (id, this machine's wall clock then).
    pings: VecDeque<(u64, i64)>,
    /// (round trip µs, offset µs), newest last.
    samples: VecDeque<(i64, i64)>,
    /// The group's delay as the sender announced it (auto).
    announced_ms: Option<f64>,
    /// The last first field's timestamp, for the second field's half-frame offset.
    field1_ts: Option<i64>,
    /// The last frame was timed on the site clock ([`Receiver::frame_offset`]).
    site: bool,
    /// How late frames were when ready, in ms, with when.
    lateness: VecDeque<(Instant, f64)>,
    /// The delay sound blocks would have needed to be heard on time, in ms, with when.
    sound: VecDeque<(Instant, f64)>,
    /// When the first picture was timed: those of the [`settle_time`] after it don't count
    /// in the need.
    first_timed: Option<Instant>,
}

/// One synced input's state: clock offset, delay, held frames.
pub(crate) struct Receiver {
    cfg: SyncConfig,
    peer: Peer,
    /// (From session to session: the delay of sound that comes before the first picture.)
    frame_ms: f64,
    held: BinaryHeap<Held>,
    /// Held events let go ahead of one handed over at once, in order: at a clock step
    /// (they came after it) or already due.
    /// See [`Receiver::take_flushed`].
    flushed: Vec<InputEvent>,
    seq: u64,
    late: usize,
    last_report: Instant,
    /// [`settle_time`].
    settle: Duration,
    /// [`rise_after`].
    rise: usize,
    /// How its sound is played ([`set_sound`](Self::set_sound)).
    sound: Option<SyncSound>,
    /// When the last sound block held was, or is, to be handed over.
    sound_out: Option<Instant>,
}

/// What a display needs of its group's delay, in milliseconds.
#[derive(Default)]
struct Need {
    /// With what the sound adds, where that counts.
    all: Option<f64>,
    /// [`SyncStats::sound_need_ms`] and [`SyncStats::sound_adds_ms`].
    sound: Option<f64>,
    sound_adds: Option<f64>,
}

/// The lateness (`late`: when, ms) that counts: the 99th percentile, but no more than was
/// reached in `rise` separate seconds. (On the percentile alone one stall, or one late
/// picture among a new connection's first fifty, was the need for 10 s, and its whole
/// group's delay for minutes.) Before that many seconds have been seen: what half of them
/// reached, so a display that is always late says so at once. `None` of fewer than five.
fn reached(late: &VecDeque<(Instant, f64)>, rise: usize) -> Option<f64> {
    if late.len() < 5 {
        return None;
    }
    let mut v: Vec<f64> = late.iter().map(|(_, l)| *l).collect();
    v.sort_by(f64::total_cmp);
    let p99 = v[((v.len() - 1) as f64 * 0.99).round() as usize];
    // (Seconds counted from a late one to the next a second or more after it: a stall at
    // the turn of a second is one, not two.)
    let seconds = |level: f64| {
        let (mut n, mut from) = (0usize, None);
        for (at, _) in late.iter().filter(|(_, l)| *l >= level) {
            if from.is_none_or(|f| at.duration_since(f) >= Duration::from_secs(1)) {
                from = Some(*at);
                n += 1;
            }
        }
        n
    };
    let seen = if seconds(f64::NEG_INFINITY) < rise {
        v[v.len() / 2]
    } else {
        // (The higher the level, the fewer seconds reached it.)
        v[v.partition_point(|l| seconds(*l) >= rise).max(1) - 1]
    };
    Some(p99.min(seen).max(0.0))
}

/// Lets go of what is older than [`NEED_WINDOW`].
fn drop_old(late: &mut VecDeque<(Instant, f64)>, now: Instant) {
    while late
        .front()
        .is_some_and(|(t, _)| now.duration_since(*t) > NEED_WINDOW)
    {
        late.pop_front();
    }
}

impl Receiver {
    pub(crate) fn new(cfg: SyncConfig) -> Self {
        Receiver {
            cfg,
            peer: Peer::default(),
            frame_ms: 1000.0 / 30.0,
            held: BinaryHeap::new(),
            flushed: Vec::new(),
            seq: 0,
            late: 0,
            last_report: Instant::now(),
            settle: settle_time(),
            rise: rise_after(),
            sound: None,
            sound_out: None,
        }
    }

    /// Another session: the source (and its clock) may have changed, and nothing measured
    /// of the last one says anything of it. `same_source`: it only moved to the link, and
    /// how late its pictures were goes on counting (the new connection's first ones don't,
    /// as any connection's). What is held is still shown, each at its moment.
    pub(crate) fn new_session(&mut self, same_source: bool) {
        let last = std::mem::take(&mut self.peer);
        if same_source {
            self.peer.lateness = last.lateness;
            self.peer.sound = last.sound;
        }
    }

    /// Another source follows, or this one after a break: how late the pictures were until
    /// now says nothing of the ones to come (a poor source's lateness raised the whole
    /// group's delay for the good one after it). What is held is still shown, each at its
    /// moment.
    pub(crate) fn forget_lateness(&mut self) {
        self.peer.lateness.clear();
        self.peer.sound.clear();
        self.peer.first_timed = None;
    }

    /// How its sound is played by time here; `None`: it isn't (any more), and what it needed
    /// is forgotten.
    pub(crate) fn set_sound(&mut self, sound: Option<SyncSound>) {
        self.sound = sound;
        if sound.is_none() {
            self.peer.sound.clear();
        }
    }

    /// A sound block stamped `timestamp` is ready: the delay it would have needed, counted as
    /// the pictures' lateness is, once those of a new connection count. Its age now and what
    /// its card needs, both whatever the group's delay is (what is held for the delay comes
    /// after this), so the delay made from it doesn't grow by itself. Only sound on this
    /// machine's site clock: the card plays that by time, any other by its own level.
    fn note_sound(&mut self, timestamp: i64, now: Instant, now_wall: i64) {
        let Some(s) = self.sound else { return };
        if !self.peer.site {
            self.peer.sound.clear();
            return;
        }
        let first = self.peer.first_timed;
        if first.is_some_and(|t| now.saturating_duration_since(t) >= self.settle) {
            let age = now_wall.saturating_sub(timestamp / 10) as f64 / 1000.0;
            let card = s.card.as_secs_f64() * 1000.0;
            self.peer.sound.push_back((now, age + card));
        }
        drop_old(&mut self.peer.sound, now);
    }

    /// The source's `ndi_version` said whether it does `sync/1`.
    pub(crate) fn set_peer(&mut self, clocked: bool) {
        self.peer.clocked = clocked;
    }

    fn clocked(&self) -> bool {
        self.peer.clocked
    }

    pub(crate) fn ping_sent(&mut self, id: u64) {
        self.peer.pings.push_back((id, wall_us()));
        while self.peer.pings.len() > 32 {
            self.peer.pings.pop_front();
        }
    }

    /// An answer to ping `id` with round trip `rtt_us` and the responder's wall clock
    /// `rt_us` when it answered (§E.14.3).
    pub(crate) fn pong(&mut self, id: u64, rtt_us: i64, rt_us: i64) {
        let Some(&(_, sent)) = self.peer.pings.iter().find(|(i, _)| *i == id) else {
            return;
        };
        // Numbers from the peer: one that overflows, or is hours off, is no sample
        // (i64::MIN panicked a debug build's input).
        let Some(offset) = sent
            .checked_add(rtt_us / 2)
            .and_then(|mid| rt_us.checked_sub(mid))
            .filter(|o| o.unsigned_abs() < 24 * 3600 * 1_000_000 && rtt_us >= 0)
        else {
            return;
        };
        self.peer.samples.push_back((rtt_us, offset));
        while self.peer.samples.len() > 16 {
            self.peer.samples.pop_front();
        }
    }

    /// The offset (sender minus this clock) and its spread: the median of the eight
    /// samples with the shortest round trips, so that a slow one doesn't move it.
    fn offset(&self) -> Option<(i64, i64)> {
        if self.cfg.clock == SyncClock::System {
            return Some((0, 0));
        }
        if self.peer.samples.is_empty() {
            return None;
        }
        let mut best: Vec<(i64, i64)> = self.peer.samples.iter().copied().collect();
        best.sort_by_key(|(rtt, _)| *rtt);
        best.truncate(8);
        let mut offs: Vec<i64> = best.iter().map(|(_, o)| *o).collect();
        offs.sort_unstable();
        Some((offs[offs.len() / 2], offs[offs.len() - 1] - offs[0]))
    }

    /// The offset (sender minus this clock) for a frame with `metadata`: zero when it
    /// says its timestamp is site time from the grandmaster this machine follows, while
    /// site time is usable here (`<x_idn_clock gm>`, idn-clock.md §C.3): both ends stamp
    /// with the same site time, and [`wall_us`] is that time here. Else the measured one
    /// ([`offset`](Self::offset)). `None` while the source isn't clocked or nothing is
    /// measured yet.
    fn frame_offset(&mut self, metadata: Option<&str>) -> Option<i64> {
        if !self.clocked() {
            return None;
        }
        self.peer.site = crate::node::clock::on_our_clock(metadata);
        if self.peer.site {
            return Some(0);
        }
        self.offset().map(|(o, _)| o)
    }

    /// The group's announced delay (auto mode, §E.14.4).
    pub(crate) fn announced(&mut self, group: &str, delay_ms: f64) {
        if group == self.cfg.group && delay_ms.is_finite() && delay_ms >= 0.0 {
            self.peer.announced_ms = Some(delay_ms.min(MAX_DELAY_MS));
        }
    }

    /// What this display needs: its pictures' lateness that counts ([`reached`]) and a frame
    /// period, and with [`SyncSound::hold_pictures`] what its sound needs over that, up to
    /// its limit. `None` while a new connection settles ([`settle_time`]).
    fn need(&self) -> Need {
        let Some(pictures) = reached(&self.peer.lateness, self.rise).map(|l| l + self.frame_ms)
        else {
            return Need::default();
        };
        let sound = self
            .sound
            .and_then(|_| reached(&self.peer.sound, self.rise));
        let sound_adds = self.sound.zip(sound).map(|(s, need)| {
            (need - pictures)
                .max(0.0)
                .min(s.hold_max.as_secs_f64() * 1000.0)
        });
        let counted = sound_adds.filter(|_| self.sound.is_some_and(|s| s.hold_pictures));
        Need {
            all: Some(pictures + counted.unwrap_or(0.0)),
            sound,
            sound_adds,
        }
    }

    fn need_ms(&self) -> Option<f64> {
        self.need().all
    }

    /// The delay in use, in milliseconds.
    fn delay_ms(&self) -> f64 {
        match self.cfg.delay {
            SyncDelay::Frames(n) => n as f64 * self.frame_ms,
            SyncDelay::Millis(m) => m as f64,
            SyncDelay::Auto if !self.clocked() => START_FRAMES * self.frame_ms,
            // An announced delay is held to the most any member's need counts for (plus a
            // frame of slack): every decoded picture waits that long, so a sender
            // announcing the 10 s ceiling would otherwise have this display hold seconds
            // of pictures in memory.
            SyncDelay::Auto => self
                .peer
                .announced_ms
                .map(|a| a.min(max_need_ms() + self.frame_ms))
                .or_else(|| self.need_ms())
                .unwrap_or(START_FRAMES * self.frame_ms),
        }
    }

    /// When a compressed picture should be on screen (§E.14.5 for hardware decoders):
    /// the instant on this machine's monotonic clock and on the frames' clock, worked out
    /// as [`schedule`](Self::schedule) does, but nothing is held or dropped. A moment
    /// already past is the decoder's to skip; it counts as late here. `metadata`: the
    /// picture's (its site clock's tag, if any).
    pub(crate) fn when(
        &mut self,
        timestamp: i64,
        metadata: Option<&str>,
        frame_rate: Option<(u32, u32)>,
        received: Instant,
    ) -> (Instant, i64) {
        // (Plus the time it takes to the screen: the need is the delay that leaves it that.)
        let allowance = self.cfg.decode_allowance.as_secs_f64() * 1000.0;
        let timed = Timed {
            timestamp,
            metadata,
            frame_rate,
            field_id: 0,
            received,
            lateness: Some(allowance),
        };
        let m = self.moment(&timed, Instant::now(), wall_us());
        if matches!(m.due, Due::In(wait) if wait < 0) {
            self.late += 1;
        }
        (m.at, m.wall)
    }

    /// The moment something is presented (§E.14.5): its timestamp on this machine's clock
    /// (with the offset of the sender's) plus the group's delay; without an offset, the
    /// delay from its arrival. The one place these rules are; what becomes of it (held,
    /// handed over, dropped as late) is the caller's. `now` and `now_wall` (as
    /// [`wall_us`]) are the same instant. At a clock step (§2.7) the measurements start
    /// again.
    fn moment(&mut self, t: &Timed, now: Instant, now_wall: i64) -> Moment {
        if let Some((n, d)) = t.frame_rate.filter(|(n, d)| *n > 0 && *d > 0) {
            self.frame_ms = frame_period_ms(n, d);
        }
        let delay_us = (self.delay_ms() * 1000.0) as i64;
        // Unclocked, or no offset measured yet: the delay from arrival.
        let Some(offset) = self.frame_offset(t.metadata) else {
            let at = t.received + Duration::from_micros(delay_us.max(0) as u64);
            let wall = match at.checked_duration_since(now) {
                Some(ahead) => now_wall.saturating_add(ahead.as_micros() as i64),
                None => now_wall.saturating_sub(now.duration_since(at).as_micros() as i64),
            };
            return Moment {
                at,
                wall,
                due: Due::FromArrival,
            };
        };
        let mut local_ts = (t.timestamp / 10).saturating_sub(offset);
        // The second field of a pair with one timestamp: half a frame later.
        if t.field_id == 1 {
            self.peer.field1_ts = Some(t.timestamp);
        } else if t.field_id == 2 && self.peer.field1_ts == Some(t.timestamp) {
            local_ts += (self.frame_ms * 500.0) as i64;
        }
        if let Some(more) = t.lateness {
            let first = *self.peer.first_timed.get_or_insert(now);
            if now.saturating_duration_since(first) >= self.settle {
                self.peer.lateness.push_back((
                    now,
                    now_wall.saturating_sub(local_ts) as f64 / 1000.0 + more,
                ));
            }
            drop_old(&mut self.peer.lateness, now);
            drop_old(&mut self.peer.sound, now);
        }
        let wall = local_ts.saturating_add(delay_us);
        let wait = wall.saturating_sub(now_wall);
        if wait.unsigned_abs() > (STEP_US + delay_us).unsigned_abs() {
            // A clock step: at once, and measure again.
            self.peer.samples.clear();
            self.peer.lateness.clear();
            self.peer.sound.clear();
            return Moment {
                at: now,
                wall: now_wall,
                due: Due::Step,
            };
        }
        let away = Duration::from_micros(wait.unsigned_abs());
        let at = if wait >= 0 {
            now + away
        } else {
            now.checked_sub(away).unwrap_or(now)
        };
        Moment {
            at,
            wall,
            due: Due::In(wait),
        }
    }

    /// Decides when a decoded frame or audio block is shown: `Some(event)` to hand over
    /// now, `None` if it is held (released by [`Receiver::due`]) or dropped as late.
    /// `video`: a picture (late ones are dropped); otherwise audio (late is shown).
    /// Pictures and audio blocks handed over carry their presentation instant
    /// ([`VideoIn::present_at`](crate::input::VideoIn::present_at)); held pictures are let
    /// go the configured lead before it, audio at it. An event handed over at once comes
    /// after the held ones already due ([`take_flushed`](Self::take_flushed)), so the
    /// order holds even when the worker hasn't let those go yet.
    pub(crate) fn schedule(
        &mut self,
        mut event: InputEvent,
        video: bool,
        timestamp: i64,
        frame_rate: Option<(u32, u32)>,
        field_id: u32,
        received: Instant,
    ) -> Option<InputEvent> {
        let now = Instant::now();
        let now_wall = wall_us();
        let metadata = match &event {
            InputEvent::Video(v) => v.header.metadata.as_deref(),
            InputEvent::Audio(a) => a.header.metadata.as_deref(),
            _ => None,
        };
        let timed = Timed {
            timestamp,
            metadata,
            frame_rate,
            field_id,
            received,
            lateness: video.then_some(0.0),
        };
        let Moment { at, wall, due } = self.moment(&timed, now, now_wall);
        if !video && due != Due::Step {
            self.note_sound(timestamp, now, now_wall);
        }
        match due {
            // What was held goes first, in order. All of it is due now: the instants worked
            // out with the old offset mean nothing any more.
            Due::Step => {
                while let Some(mut h) = self.held.pop() {
                    stamp(&mut h.event, at, wall);
                    self.flushed.push(h.event);
                }
                stamp(&mut event, at, wall);
                return Some(event);
            }
            // Late: dropped so this display stays in step (§E.14.5). Judged by the
            // presentation instant, not the earlier hand-over with a lead.
            Due::In(wait) if wait <= 0 && video => {
                self.late += 1;
                return None;
            }
            // Audio is never dropped (a gap is worse): handed over at once, with the instant
            // it was due.
            Due::In(wait) if wait <= 0 => {
                stamp(&mut event, at, wall);
                self.flush_due(now);
                return Some(event);
            }
            Due::In(_) | Due::FromArrival => stamp(&mut event, at, wall),
        }
        // A picture is handed over the lead before its presentation instant (a renderer
        // queues it for the right refresh), audio at it; at once if that is now or past,
        // after the held ones already due (with a lead, a picture
        // whose hand-over passed while it was decoded overtook them).
        let lead = if video {
            self.cfg.lead
        } else {
            self.sound_lead()
        };
        let mut hand_over = at.checked_sub(lead).unwrap_or(now);
        if !video {
            // (A lead grown since: not before the blocks still held, sound keeps its order.)
            if lead > self.cfg.audio_lead
                && let Some(last) = self.sound_out
            {
                hand_over = hand_over.max(last.min(at));
            }
            self.sound_out = Some(hand_over);
        }
        if hand_over <= now {
            self.flush_due(now);
            return Some(event);
        }
        self.seq += 1;
        self.held.push(Held {
            at: hand_over,
            seq: self.seq,
            event,
        });
        None
    }

    /// How early a sound block is handed over: the lead set, and where the pictures wait for
    /// the sound, at least what its card needs (handed over later, it could not be on time
    /// however long they wait).
    fn sound_lead(&self) -> Duration {
        let card = self
            .sound
            .filter(|s| s.hold_pictures && self.peer.site)
            .map_or(Duration::ZERO, |s| s.card);
        self.cfg.audio_lead.max(card)
    }

    /// Moves the held events due by `now` to [`flushed`](Self::take_flushed), in order.
    fn flush_due(&mut self, now: Instant) {
        while self.held.peek().is_some_and(|h| h.at <= now) {
            self.flushed.push(self.held.pop().expect("peeked").event);
        }
    }

    /// The held events let go ahead of the event [`schedule`](Self::schedule) returned (at
    /// a clock step, or already due), in order: hand them over before it.
    pub(crate) fn take_flushed(&mut self) -> Vec<InputEvent> {
        std::mem::take(&mut self.flushed)
    }

    /// When the next held event is due.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.held.peek().map(|h| h.at)
    }

    /// The held events whose time has come, in order.
    pub(crate) fn due(&mut self) -> Vec<InputEvent> {
        let now = Instant::now();
        let mut out = Vec::new();
        while self.held.peek().is_some_and(|h| h.at <= now) {
            out.push(self.held.pop().expect("peeked").event);
        }
        out
    }

    /// The report to the sender (§E.14.4), about once a second, while it does `sync/1`.
    pub(crate) fn report(&mut self) -> Option<String> {
        if !self.clocked() || self.last_report.elapsed() < Duration::from_secs(1) {
            return None;
        }
        self.last_report = Instant::now();
        let mut e = crate::xml::Element::new("x_idn_sync")
            .with_attr("group", &self.cfg.group)
            .with_attr("delay_ms", &format!("{:.1}", self.delay_ms()))
            .with_attr("frame_ms", &format!("{:.3}", self.frame_ms));
        if self.cfg.delay == SyncDelay::Auto
            && let Some(n) = self.need_ms()
        {
            e = e.with_attr("need_ms", &format!("{n:.1}"));
        }
        Some(e.to_xml())
    }

    pub(crate) fn stats(&self) -> SyncStats {
        let offset = self.offset().filter(|_| self.clocked());
        let need = self.need();
        SyncStats {
            mode: match (self.clocked(), self.cfg.delay) {
                (false, _) => "unclocked",
                (true, SyncDelay::Auto) => "auto",
                (true, _) => "fixed",
            },
            group: self.cfg.group.clone(),
            delay_ms: self.delay_ms(),
            offset_us: offset.map(|o| o.0),
            offset_spread_us: offset.map(|o| o.1),
            site_clock: self.clocked() && self.peer.site,
            need_ms: need.all,
            sound_need_ms: need.sound,
            sound_adds_ms: need.sound_adds,
            late: self.late,
        }
    }
}

/// Puts the presentation instant on a picture or audio block: `at` on this machine's
/// monotonic clock, `wall` the same moment in microseconds on the clock frames are stamped
/// with ([`wall_us`]).
fn stamp(event: &mut InputEvent, at: Instant, wall: i64) {
    match event {
        InputEvent::Video(v) => {
            v.present_at = Some(at);
            v.present_site_us = Some(wall);
        }
        InputEvent::Audio(a) => {
            a.present_at = Some(at);
            a.present_site_us = Some(wall);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------
// Sender side: one delay per group over all receivers of this process (§E.14.4).

struct Member {
    group: String,
    /// Its session was made with credentials.
    proven: bool,
    need_ms: Option<f64>,
    delay_ms: f64,
    frame_ms: f64,
    seen: Instant,
    outbox: Arc<Outbox>,
}

/// The announcement a receiver is still to be told, written on a thread of its own: one that
/// doesn't read blocks a write for up to its 5 s timeout, and held up the rest of its group.
struct Outbox {
    writer: Arc<Mutex<TcpStream>>,
    next: Mutex<Next>,
}

#[derive(Default)]
struct Next {
    /// The group and its delay in ms, the newest only (older ones mean nothing by then).
    say: Option<(String, f64)>,
    /// A thread is writing: it takes `say` when done.
    writing: bool,
}

impl Outbox {
    fn new(writer: Arc<Mutex<TcpStream>>) -> Arc<Self> {
        Arc::new(Outbox {
            writer,
            next: Mutex::default(),
        })
    }

    /// Leaves `group`'s delay to be written by [`send`](Self::send). Called with the
    /// registry held, so that a receiver's last announcement is always the newest delay.
    fn put(&self, group: &str, delay_ms: f64) {
        self.next.lock_ok().say = Some((group.to_owned(), delay_ms));
    }

    /// Writes what was [`put`](Self::put), if anything, without waiting for it.
    fn send(self: &Arc<Self>) {
        let mut next = self.next.lock_ok();
        if next.writing || next.say.is_none() {
            return;
        }
        let me = self.clone();
        // (Without a thread it stays, for the next tick.)
        next.writing = std::thread::Builder::new()
            .name("idn-sync-say".into())
            .spawn(move || me.write())
            .is_ok();
    }

    fn write(&self) {
        loop {
            let (group, delay_ms) = {
                let mut next = self.next.lock_ok();
                match next.say.take() {
                    Some(s) => s,
                    None => {
                        next.writing = false;
                        return;
                    }
                }
            };
            announce(&self.writer, &group, delay_ms);
        }
    }
}

#[derive(Default)]
struct Group {
    /// The delay announced: [`Group::own_ms`] or the group's floor, the larger.
    delay_ms: Option<f64>,
    /// The delay this process's receivers need by themselves: up at once, down slowly
    /// (§E.14.4). What the Node is told ([`needs_now`]), so that every program and machine
    /// of the group comes down by the same steps at the same moments.
    own_ms: Option<f64>,
    /// When a need last asked for all of `own_ms`: held for [`fall_after`] from then.
    asked: Option<Instant>,
    /// When it last came down by a step.
    fell: Option<Instant>,
    /// The member with the largest need at the last tick: when it leaves (or stops
    /// reporting), `own_ms` falls to the largest need left at once (§E.14.4).
    setter: Option<u64>,
}

impl Group {
    /// Follows the largest need now, `need` ms of member `top`: up at once; down once no
    /// need has asked for the delay for `hold`, every [`FALL_EVERY`] by a quarter of what
    /// it is above the need, at least a frame (`step`, ms), never below the need. At once
    /// when the member that led is gone (`here`). (A frame per half minute only, a delay
    /// that an outage raised to 2 s took half an hour to come back.)
    fn follow(
        &mut self,
        (top, need): (u64, f64),
        step: f64,
        here: impl Fn(u64) -> bool,
        now: Instant,
        hold: Duration,
    ) {
        // The member whose need set the delay is gone: no reason to wait for it.
        let setter_gone = self.setter.replace(top).is_some_and(|s| !here(s));
        let past = |t: Option<Instant>, d: Duration| t.is_none_or(|t| now.duration_since(t) >= d);
        match self.own_ms {
            Some(d) if need < d - 0.5 && !setter_gone => {
                if past(self.asked, hold) && past(self.fell, FALL_EVERY) {
                    self.own_ms = Some((d - step.max((d - need) / 4.0)).max(need));
                    self.fell = Some(now);
                }
            }
            own => {
                // (Within half a millisecond under it: left as it is.)
                self.own_ms = Some(match own {
                    Some(d) if need < d && !setter_gone => d,
                    _ => need,
                });
                self.asked = Some(now);
            }
        }
    }
}

#[derive(Default)]
struct Registry {
    members: BTreeMap<u64, Member>,
    groups: BTreeMap<String, Group>,
    /// The least delay of each group, from the machine and its site ([`set_site_floors`]).
    floors: BTreeMap<String, f64>,
}

static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);
static NEXT_MEMBER: AtomicU64 = AtomicU64::new(1);

/// A fresh id for a receiver session in the registry.
pub(crate) fn member_id() -> u64 {
    NEXT_MEMBER.fetch_add(1, Ordering::Relaxed)
}

/// Coming down, a group's delay takes a step this often (§E.14.4).
const FALL_EVERY: Duration = Duration::from_secs(3);
/// Reports older than this are ignored (the receiver stopped reporting).
const STALE: Duration = Duration::from_secs(15);
/// The most groups whose needs a program tells its Node, the first by name.
pub const MAX_GROUPS: usize = 64;

/// A receiver's `x_idn_sync` report (`proven`: over a session with credentials; without
/// them its need counts for less, [`max_open_need_ms`]). Starts the announcing thread on
/// first use.
pub(crate) fn report(
    id: u64,
    proven: bool,
    group: &str,
    need_ms: Option<f64>,
    delay_ms: f64,
    frame_ms: f64,
    writer: Arc<Mutex<TcpStream>>,
) {
    static TICKER: OnceLock<()> = OnceLock::new();
    TICKER.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("idn-sync".into())
            .spawn(|| {
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    tick();
                }
            });
        crate::node::sync_groups::start();
    });
    let group: String = group.chars().take(MAX_GROUP).collect();
    // A receiver's figures, held to what a display can mean ("inf" parses as a number,
    // and a delay of infinity panicked under the registry's lock: every session's sync
    // then failed).
    let ms = |v: f64| v.is_finite().then(|| v.clamp(0.0, MAX_DELAY_MS));
    let (need_ms, delay_ms) = (
        need_ms.and_then(ms).map(|n| {
            let most = max_need_ms();
            n.min(if proven {
                most
            } else {
                most.min(max_open_need_ms())
            })
        }),
        ms(delay_ms).unwrap_or(0.0),
    );
    let mut held = REGISTRY.lock_ok();
    let reg = held.get_or_insert_with(Registry::default);
    let known = reg.members.get(&id).map(|m| m.outbox.clone());
    let fresh = known.is_none();
    let outbox = known.unwrap_or_else(|| Outbox::new(writer));
    reg.members.insert(
        id,
        Member {
            group: group.clone(),
            proven,
            need_ms,
            delay_ms,
            frame_ms: if frame_ms.is_finite() && frame_ms > 0.0 {
                frame_ms.min(1000.0)
            } else {
                33.4
            },
            seen: Instant::now(),
            outbox: outbox.clone(),
        },
    );
    // A new member hears the group's delay at once (written apart, never with the registry
    // held: a receiver not reading held every output's frames, which ask the registry each
    // frame, for up to the write's 5 s).
    if fresh && let Some(d) = reg.groups.get(&group).and_then(|g| g.delay_ms) {
        outbox.put(&group, d);
    }
    drop(held);
    outbox.send();
}

/// A receiver's session ended.
pub(crate) fn leave(id: u64) {
    if let Some(reg) = REGISTRY.lock_ok().as_mut() {
        reg.members.remove(&id);
    }
}

/// The least delay of each sync group, by name, from the machine's IDN Node: the largest
/// any program or machine feeding the group needs, this one among them. A group's delay
/// follows its floor up and down at once (the one whose need leads comes down slowly, and
/// the others with it). Replaces the whole set (a group not named has none any more). Held to the limits of a need: not a number or negative is
/// left out, and [`max_need_ms`] caps it. The library sets it from its Node connection.
pub fn set_site_floors(floors: &BTreeMap<String, f64>) {
    let floors = floors
        .iter()
        .filter(|(_, ms)| ms.is_finite() && **ms >= 0.0)
        .map(|(g, ms)| (g.chars().take(MAX_GROUP).collect(), ms.min(MAX_DELAY_MS)))
        .collect();
    REGISTRY
        .lock_ok()
        .get_or_insert_with(Registry::default)
        .floors = floors;
}

/// What this process's receivers need in each group where one reports a need (auto mode),
/// in milliseconds: the delay the group had by them alone, so up at once and down slowly.
/// Never the floor of [`set_site_floors`]: two machines would hold each other up for good.
/// At most [`MAX_GROUPS`], by name.
pub fn needs_now() -> Vec<(String, f64)> {
    let held = REGISTRY.lock_ok();
    let Some(reg) = held.as_ref() else {
        return Vec::new();
    };
    let now = Instant::now();
    let names: std::collections::BTreeSet<&String> =
        reg.members.values().map(|m| &m.group).collect();
    names
        .into_iter()
        .filter_map(|name| {
            let (_, need) = largest(&counting(&live_in(&reg.members, name, now)))?;
            // (Before the first tick: the need itself.)
            let own = reg.groups.get(name).and_then(|g| g.own_ms);
            Some((name.clone(), own.unwrap_or(need)))
        })
        .take(MAX_GROUPS)
        .collect()
}

/// The receivers of `group` that still report.
fn live_in<'a>(
    members: &'a BTreeMap<u64, Member>,
    group: &str,
    now: Instant,
) -> Vec<(u64, &'a Member)> {
    members
        .iter()
        .filter(|(_, m)| m.group == group && now.duration_since(m.seen) < STALE)
        .map(|(id, m)| (*id, m))
        .collect()
}

/// Those of a group's receivers whose need counts. Where receivers with credentials say what
/// they need, theirs is the group's: one anybody can start held every display of it back.
fn counting<'a>(live: &[(u64, &'a Member)]) -> Vec<(u64, &'a Member)> {
    let by_proven = live.iter().any(|(_, m)| m.proven && m.need_ms.is_some());
    live.iter()
        .filter(|(_, m)| m.proven || !by_proven)
        .copied()
        .collect()
}

/// The largest need, and whose; `None` when nobody is in auto mode.
fn largest(counting: &[(u64, &Member)]) -> Option<(u64, f64)> {
    counting
        .iter()
        .filter_map(|(id, m)| m.need_ms.map(|n| (*id, n)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
}

/// The delay a receiver last said it uses (for `frames/1` deadlines, §E.13.2).
pub(crate) fn member_delay(id: u64) -> Option<Duration> {
    let reg = REGISTRY.lock_ok();
    let m = reg.as_ref()?.members.get(&id)?;
    Duration::try_from_secs_f64(m.delay_ms / 1000.0).ok()
}

fn announce(w: &Arc<Mutex<TcpStream>>, group: &str, delay_ms: f64) {
    use std::io::Write;
    let xml = crate::xml::Element::new("x_idn_sync")
        .with_attr("group", group)
        .with_attr("delay_ms", &format!("{delay_ms:.1}"))
        .to_xml();
    let f = crate::frame::Frame::text(crate::frame::kind::CONTROL, 0, &xml).encode();
    // (Half written, the stream would be out of step mid-message: closed then, as
    // `send_text` does.)
    let mut s = w.lock_ok();
    if s.write_all(&f).is_err() {
        let _ = s.shutdown(std::net::Shutdown::Both);
    }
}

/// Recomputes each group's delay from its members' needs and its floor, and announces changes.
/// By the needs: increases at once, decreases after a hold and by steps ([`Group::follow`]).
/// A floor is followed as it is.
fn tick() {
    let outboxes: Vec<Arc<Outbox>> = {
        let mut reg = REGISTRY.lock_ok();
        let Some(reg) = reg.as_mut() else { return };
        let now = Instant::now();
        reg.members
            .retain(|_, m| now.duration_since(m.seen) < STALE * 4);
        // Each group once; groups no member is in any more go (kept for
        // the process's life, a new name each second grew them without end).
        let names: std::collections::BTreeSet<String> =
            reg.members.values().map(|m| m.group.clone()).collect();
        reg.groups.retain(|n, _| names.contains(n));
        for name in names {
            let live = live_in(&reg.members, &name, now);
            let setting = counting(&live);
            let floor = reg.floors.get(&name).map(|f| f.min(max_need_ms()));
            let g = reg.groups.entry(name.clone()).or_default();
            // (Nobody in auto mode: what they needed stays as it was.)
            if let Some((top, need)) = largest(&setting) {
                let step = setting.iter().map(|(_, m)| m.frame_ms).fold(0.0, f64::max);
                let here = |s| setting.iter().any(|(id, _)| *id == s);
                g.follow((top, need), step, here, now, fall_after());
            }
            // The floor has this process's own delay in it, once the Node heard of it: while
            // it is the larger one the group follows it, down too (who leads there comes
            // down slowly, and every program of the group with it).
            let Some(new) = g.own_ms.into_iter().chain(floor).reduce(f64::max) else {
                continue; // nobody in auto mode, and no floor
            };
            if g.delay_ms != Some(new) {
                g.delay_ms = Some(new);
                for (_, m) in &live {
                    m.outbox.put(&name, new);
                }
            }
        }
        reg.members.values().map(|m| m.outbox.clone()).collect()
    };
    // Each written apart: one slow receiver must not hold up the others.
    for o in outboxes {
        o.send();
    }
}

/// Held by the tests that set floors: the set is the whole process's.
#[cfg(test)]
pub(crate) static FLOOR_TESTS: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) fn site_floor(group: &str) -> Option<f64> {
    REGISTRY.lock_ok().as_ref()?.floors.get(group).copied()
}

#[cfg(test)]
mod tests;
