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
use idn_sound::still::{Still, StillSettings};
use idn_sound::time::Ns;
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

/// When a sender that names this machine's site clock (`<x_idn_clock gm>`, idn-clock.md
/// §C.3) is no longer believed for it (§E.14.3).
///
/// Both ends then stamp with one time, so the offset between them is zero, without
/// measuring. The answers to pings carry the clock the sender stamps with all the same: one
/// that is off by more than the measurement can err is not that time (not yet set, set by
/// hand, or following another leader than it says), here or there. The measured offset is
/// used then, as for a sender without a site clock. Every display of the group measures the
/// same sender, so they stay in step, and a display whose own clock is wrong is put right
/// the same way.
///
/// Only where the pictures themselves were stamped by the clock the answers carry: a
/// program that passes on another machine's pictures with their first time stamps answers
/// with its own clock. What says so is how old the pictures were as they left, by the
/// answered clock (their age here, moved by the offset, less half the round trip). Less
/// than nothing can't be: that clock didn't stamp them, and the mark goes on being
/// believed. So it does where the sender's clock is ahead and the pictures' own times are
/// possible as they are.
///
/// The names are those of the sound engine's rule ([`idn_sound::ends::TrustSettings`]),
/// which judges sound by its arrivals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncTrust {
    /// What two machines on one clock may differ by, and no more: an offset counts only
    /// past this and what the measurement can err by (its spread, or half the round trip if
    /// that is more). [`Duration::MAX`]: every mark is believed.
    pub early_most: Duration,
    /// For how long the sender's clock must have been ahead before it is no longer
    /// believed.
    pub early_for: Duration,
    /// The same for a sender's clock that is behind.
    pub late_for: Duration,
    /// For how long it must have been right, within three quarters of
    /// [`early_most`](Self::early_most), before it is believed again. Anything else starts
    /// that time anew, so a clock near the limit is taken one way and stays there.
    pub right_for: Duration,
}

impl Default for SyncTrust {
    fn default() -> Self {
        SyncTrust {
            early_most: Duration::from_millis(20),
            early_for: Duration::from_millis(250),
            late_for: Duration::from_secs(1),
            right_for: Duration::from_secs(10),
        }
    }
}

impl SyncTrust {
    /// As set on this machine: `IDN_SYNC_CLOCK_EARLY_MOST_MS` (default 20, 1 to 10 000),
    /// `IDN_SYNC_CLOCK_EARLY_FOR_MS` (250, 0 to 60 000), `IDN_SYNC_CLOCK_LATE_FOR_MS`
    /// (1000, 0 to 60 000) and `IDN_SYNC_CLOCK_RIGHT_FOR_S` (10, 1 to 600).
    pub fn as_set() -> Self {
        static SET: OnceLock<SyncTrust> = OnceLock::new();
        *SET.get_or_init(|| SyncTrust {
            early_most: Duration::from_millis(whole("IDN_SYNC_CLOCK_EARLY_MOST_MS", 20, 1, 10_000)),
            early_for: Duration::from_millis(whole("IDN_SYNC_CLOCK_EARLY_FOR_MS", 250, 0, 60_000)),
            late_for: Duration::from_millis(whole("IDN_SYNC_CLOCK_LATE_FOR_MS", 1000, 0, 60_000)),
            right_for: Duration::from_secs(whole("IDN_SYNC_CLOCK_RIGHT_FOR_S", 10, 1, 600)),
        })
    }

    /// [`early_most`](Self::early_most) in microseconds, small enough to count with.
    fn most_us(&self) -> i64 {
        self.early_most.as_micros().min(1 << 50) as i64
    }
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
    /// When a sender that names this machine's site clock is no longer believed for it
    /// ([`SyncConfig::new`] gives [`SyncTrust::as_set`]).
    pub trust: SyncTrust,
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
            trust: SyncTrust::as_set(),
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

    /// The same, with this rule for a sender whose site clock is wrong (see
    /// [`trust`](Self::trust)).
    pub fn with_trust(mut self, trust: SyncTrust) -> Self {
        self.trust = trust;
        self
    }
}

/// How a synced input's sound is played by time on a card here ([`Input::set_sync_sound`]).
///
/// [`Input::set_sync_sound`]: crate::input::Input::set_sync_sound
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SyncSound {
    /// How long before its first sample is to be heard a block must be handed over: the
    /// card's block and output delay and what is held on the way. Never anything made from
    /// the group's delay: the delay is made from this.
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
    /// The source names this machine's site clock but isn't believed for it
    /// ([`SyncTrust`]): its clock minus this one as measured, in microseconds (more than 0:
    /// it is ahead). Its pictures and sound are presented by that offset. `None`: believed,
    /// or it names no clock of ours.
    pub source_clock_off_us: Option<i64>,
    /// With `source_clock_off_us`: its clock is within what is believed again, and is
    /// watched for a while ([`SyncTrust::right_for`]) before it is believed.
    pub source_clock_looks_right: bool,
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
/// What a display needs is worked out anew this often at most, and its figures are told as
/// often ([`Receiver::stats_due`]): that window holds thousands of blocks of sound, and this is
/// asked for at each of them.
const NEED_EVERY: Duration = Duration::from_millis(250);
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
    /// [`PICTURES`] or [`SOUND`].
    stream: usize,
    /// It named this machine's site clock.
    marked: bool,
    /// The offset its moment was worked out with. Where that was from its arrival, the one by
    /// which it was stamped just as it arrived.
    offset: Option<i64>,
    /// The delay its moment was worked out with, in microseconds.
    delay_us: i64,
    /// Its moment is right, whatever is found of the source's clock from here on: it was
    /// stamped before that clock was set.
    fixed: bool,
}

impl Held {
    /// Moves it by `by_us`.
    fn shift(&mut self, by_us: i64) {
        let by = Duration::from_micros(by_us.unsigned_abs());
        let moved = |at: Instant| {
            if by_us >= 0 {
                at + by
            } else {
                at.checked_sub(by).unwrap_or(at)
            }
        };
        self.at = moved(self.at);
        if let (Some(at), Some(wall)) = presentation(&self.event) {
            stamp(&mut self.event, moved(at), wall.saturating_add(by_us));
        }
    }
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
    /// Sound: how long the block is, in microseconds. (A picture lasts its frame's period.)
    length_us: i64,
}

/// What an event of [`Receiver::schedule`] is stamped with, and when it arrived.
struct Stamped {
    timestamp: i64,
    frame_rate: Option<(u32, u32)>,
    field_id: u32,
    received: Instant,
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

/// The stretch over which the least of the pictures' ages is kept (told for one to two).
const AGE_OVER: Duration = Duration::from_secs(1);
/// So many of the newest offset samples, all apart from those before, say that a clock was
/// set.
const SET_ANEW: usize = 3;
/// So many pings go out quickly, [`PING_SOON`] apart, once stamps have jumped.
const QUICK_PINGS: u32 = 2 * SET_ANEW as u32;
pub(crate) const PING_SOON: Duration = Duration::from_millis(200);

/// The stretch over which the least age of a [`Stream`] is kept: longer than a network is
/// busy without a break, shorter than two clocks take to drift apart by much.
const FLOOR_OVER: Duration = Duration::from_secs(30);

/// The two that are stamped each in a row of its own ([`Stream`]).
const PICTURES: usize = 0;
const SOUND: usize = 1;

/// The least age of what arrived, by its time stamps as they are, in microseconds.
#[derive(Default)]
struct Ages {
    /// In this stretch and in the one before.
    least: [Option<i64>; 2],
    /// When this one began.
    since: Option<Instant>,
}

impl Ages {
    /// Something was `age_us` old as it arrived; `over`: how long a stretch is.
    fn note(&mut self, age_us: i64, over: Duration, now: Instant) {
        let ran = self.since.map(|t| now.saturating_duration_since(t));
        if ran.is_none_or(|r| r >= over) {
            // (After a pause the stretch before says nothing any more.)
            let last = self.least[0].filter(|_| ran.is_some_and(|r| r < over * 2));
            self.least = [None, last];
            self.since = Some(now);
        }
        self.least[0] = Some(self.least[0].map_or(age_us, |a| a.min(age_us)));
    }

    /// The least age of both stretches.
    fn known(&self) -> Option<i64> {
        self.least.iter().flatten().min().copied()
    }
}

/// What a jump of a [`Stream`]'s stamps says of the clock they are by.
#[derive(Debug, PartialEq)]
enum Jump {
    /// It was set, by so many microseconds.
    Set(i64),
    /// That isn't sure: the pings are to say.
    Perhaps,
    /// No jump, but it was silent, and what comes now is older than before: its clock was set
    /// back meanwhile, or all of it was held up on the way. The pings are to say.
    Silence,
}

/// A source's pictures, or its sound: stamped in a row, by which a clock that was set is
/// seen at once.
#[derive(Default)]
struct Stream {
    /// How old it was as it arrived, and since when that is known.
    ages: Ages,
    first: Option<Instant>,
    /// The last stamp, how long after it the next one is due, in microseconds, and when it
    /// arrived.
    last: Option<(i64, i64, Instant)>,
    /// When its stamps last jumped.
    told: Option<Instant>,
    /// By how much they have since the offset in use was measured: added to it until it is
    /// measured anew ([`Peer::before`]).
    carried: i64,
}

impl Stream {
    /// Something stamped `stamp` has arrived, `age` old by its stamp, and what follows it is
    /// due `length` later. Says whether the clock it is stamped by was set by more than
    /// `most`: the stamps have jumped, and it came as before. `measured`: the offset in use,
    /// and by how much that can err. (All in microseconds.)
    ///
    /// Ahead, it is younger than anything was for long, and its stamp further on than what
    /// was due. So it is too where all came late for long and then in time, with some lost at
    /// the change. By the offset in use only a set clock has it here before it was sent.
    ///
    /// Back, it is older, and its stamp lies before the last one's; what only comes late does
    /// not do that. But if the offset is of the new clock already, what it was set by, added
    /// again, would have it here before it was sent.
    ///
    /// A source that sends nothing until its clock is again where it was before it was set back
    /// goes on with stamps that don't jump. It only comes later, as after a network that stood
    /// still.
    fn came(
        &mut self,
        stamp: i64,
        length: i64,
        age: i64,
        most: i64,
        measured: Option<(i64, i64)>,
        now: Instant,
    ) -> Option<Jump> {
        // (After a long pause nothing from before it counts: the clocks have drifted apart, or
        // one was set and the pings have found it.)
        let paused = |l: (i64, i64, Instant)| now.saturating_duration_since(l.2) >= FLOOR_OVER;
        if self.last.is_some_and(paused) {
            self.ages = Ages::default();
            self.first = None;
            self.last = None;
        }
        let last = self.last.replace((stamp, length, now));
        let first = *self.first.get_or_insert(now);
        // (The first moments of a connection say little.)
        let long = now.saturating_duration_since(first) >= AGE_OVER;
        let known = self.ages.known().filter(|_| long);
        let jump = known.zip(last).and_then(|(least, (was, length, at))| {
            let most = most.max(length);
            let by_age = least.saturating_sub(age);
            let by_stamp = stamp.saturating_sub(was).saturating_sub(length);
            let ahead = by_age > most && by_stamp > most;
            let back = by_age < -most && by_stamp < -most;
            if !ahead && !back {
                let after = now.saturating_duration_since(at).as_micros() as i64;
                let silent = after.saturating_sub(length) > most;
                return (silent && by_age < -most).then_some(Jump::Silence);
            }
            // (By the stamps alone every display finds the same; not where some are missing.)
            let alike = by_stamp.saturating_sub(by_age).saturating_abs() <= most;
            let by = if alike { by_stamp } else { by_age };
            let sure = measured.is_none_or(|(offset, err)| {
                let on_its_way = age.saturating_add(offset);
                if ahead {
                    on_its_way < -err
                } else {
                    on_its_way.saturating_add(by) >= -err
                }
            });
            Some(if sure { Jump::Set(by) } else { Jump::Perhaps })
        });
        if matches!(jump, Some(Jump::Set(_) | Jump::Perhaps)) {
            self.ages = Ages::default();
        }
        if matches!(jump, Some(Jump::Set(_))) {
            self.first = Some(now);
        }
        self.ages.note(age, FLOOR_OVER, now);
        jump
    }
}

/// Whether a source that names this machine's site clock is believed ([`SyncTrust`]).
#[derive(Default)]
struct Trust {
    /// Not believed: timed by the measured offset.
    doubted: bool,
    /// Since when the measurement has spoken against the way the source is taken now
    /// (wrong while believed, right while doubted), without a break.
    against: Option<Instant>,
    /// How old its pictures were as they arrived.
    age: Ages,
}

impl Trust {
    /// Looks at the measured `offset` (sender minus this clock) with its `spread` and half
    /// the round trip (`way`), all in microseconds. Says whether the source is taken the
    /// other way from here on.
    fn judge(
        &mut self,
        (offset, spread): (i64, i64),
        way: i64,
        set: &SyncTrust,
        now: Instant,
    ) -> bool {
        let Some(age) = self.age.known() else {
            return false;
        };
        let most = set.most_us();
        // How old the pictures were as they left, by the sender's clock and by this one.
        // (The way here is taken off, so every display finds the same.)
        let left = age.saturating_add(offset).saturating_sub(way);
        let left_here = age.saturating_sub(way);
        let against = if self.doubted {
            offset.saturating_abs() <= most / 4 * 3
                || left < -most.saturating_mul(2)
                || (offset > 0 && left_here >= 0)
        } else {
            offset.saturating_abs() > most.saturating_add(spread.max(way))
                // Stamped by the clock that answers: not after they left.
                && left >= -most
                // Ahead: only where the pictures' own times can't be.
                && (offset < 0 || left_here < -most)
        };
        if !against {
            self.against = None;
            return false;
        }
        let since = *self.against.get_or_insert(now);
        let needed = match (self.doubted, offset > 0) {
            (true, _) => set.right_for,
            (false, true) => set.early_for,
            (false, false) => set.late_for,
        };
        if now.saturating_duration_since(since) < needed {
            return false;
        }
        self.doubted = !self.doubted;
        self.against = None;
        true
    }
}

/// An answer to a ping has spoken against the offset in use, or none has said yet whether it
/// is right: how late things are by that offset isn't known until the next answers are in.
#[derive(Default)]
struct Asked {
    /// The source is taken as being on the site clock because it says so, and its clock isn't
    /// measured yet ([`Receiver::unmeasured`]).
    unmeasured: bool,
    /// The answers since, that one among them.
    answers: usize,
    /// When the first picture after it came.
    since: Option<Instant>,
    /// How late the pictures were since, and what the sound would have needed, as
    /// [`Peer::lateness`] and [`Peer::sound`]: counted there if the offset was right.
    late: [VecDeque<(Instant, f64)>; 2],
}

/// How long the answers are waited for ([`Asked`]). Without them it is lateness.
const ASKED_FOR: Duration = Duration::from_secs(2);
/// The same from the first picture on, for the first answer that tells of the source's clock:
/// a display that has just begun may be slow to send its first ping and to read the answer.
const MEASURED_FOR: Duration = Duration::from_secs(5);

/// What a synced input keeps of the session it is in: a new session is a new one of these.
#[derive(Default)]
pub(crate) struct Peer {
    /// The source lists `sync/1`: its timestamps can be related to this clock.
    clocked: bool,
    /// Pings sent: (id, this machine's wall clock then).
    pings: VecDeque<(u64, i64)>,
    /// (round trip µs, offset µs), newest last.
    samples: VecDeque<(i64, i64)>,
    /// The offset as it was measured before the source's stamps jumped: in use, with what
    /// each stream's jumped by ([`Stream::carried`]), until [`SET_ANEW`] answers have come
    /// since. They say whether its clock was set, or only the stamps are others.
    before: Option<i64>,
    /// When stamps last jumped, and how many pings are still to go out quickly for it.
    set_at: Option<Instant>,
    quick: u32,
    /// A clock step was the last thing found, and nothing was timed by its stamp since: the
    /// quick pings for it are asked for. (Once: stamps that are far off for good would have
    /// them go on for ever.)
    stepped: bool,
    /// Its pictures and its sound.
    streams: [Stream; 2],
    /// Whether it was believed for the site clock, and the offsets measured for both
    /// streams, as what is held was last moved by.
    settled: Option<(bool, [Option<i64>; 2])>,
    /// The group's delay as the sender announced it (auto).
    announced_ms: Option<f64>,
    /// The last first field's timestamp, for the second field's half-frame offset.
    field1_ts: Option<i64>,
    /// The last frame named the site clock this machine follows.
    marked: bool,
    /// The last frame was timed on the site clock ([`Receiver::frame_offset`]): it named
    /// it, and is believed.
    site: bool,
    /// Whether the source is believed for the site clock it names.
    trust: Trust,
    /// How late frames were when ready, in ms, with when.
    lateness: VecDeque<(Instant, f64)>,
    /// The delay sound blocks would have needed to be heard on time, in ms, with when.
    sound: VecDeque<(Instant, f64)>,
    /// While it isn't known whether what is late is, or the source's clock was set back.
    asked: Option<Asked>,
    /// When the first picture was timed: those of the [`settle_time`] after it don't count
    /// in the need.
    first_timed: Option<Instant>,
}

impl Peer {
    /// Where the lateness of `stream` is noted: aside, while the answers are waited for.
    fn late(&mut self, stream: usize) -> &mut VecDeque<(Instant, f64)> {
        match &mut self.asked {
            Some(asked) => &mut asked.late[stream],
            None if stream == PICTURES => &mut self.lateness,
            None => &mut self.sound,
        }
    }

    /// The offset was right: what was put aside was late.
    fn late_after_all(&mut self) {
        if let Some(Asked { late, .. }) = self.asked.take() {
            let [pictures, sound] = late;
            self.lateness.extend(pictures);
            self.sound.extend(sound);
        }
    }

    /// How late the pictures and the sound were says nothing any more.
    fn forget_late(&mut self) {
        self.lateness.clear();
        self.sound.clear();
        self.asked = None;
    }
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
    /// The presentation instant of the last picture handed over.
    picture_out: Option<Instant>,
    /// The delay in use as the last moment was worked out, in microseconds: nothing held has
    /// a longer one.
    delay_us: i64,
    /// What it was last said to need was no need: the sender is to hear so at once.
    withdrawn: bool,
    /// What it needs, as last worked out, and when ([`need_at`](Self::need_at)).
    known: Option<(Instant, Need)>,
    /// How it stood as its figures were last told, and when ([`stats_due`](Self::stats_due)).
    told: Option<(Instant, Standing)>,
    /// How often the need was worked out.
    #[cfg(test)]
    worked_out: std::cell::Cell<usize>,
    /// When the thread that times the frames stood still, counted from `began`: what came
    /// meanwhile was not late on its way ([`stood_ms`](Self::stood_ms)).
    still: Still,
    began: Instant,
}

/// What the thread that times the frames does with one thing that came is never taken for
/// standing still up to this long: that is the time it needs.
const AT_WORK: Duration = Duration::from_secs(1);
/// While a source is connected it sleeps no longer than this: that it stood still is seen by
/// a look that comes late.
pub(crate) const LOOK_SOON: Duration = Duration::from_millis(20);

/// What a display needs of its group's delay, in milliseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Need {
    /// With what the sound adds, where that counts.
    all: Option<f64>,
    /// [`SyncStats::sound_need_ms`] and [`SyncStats::sound_adds_ms`].
    sound: Option<f64>,
    sound_adds: Option<f64>,
}

/// What a display's figures are told at once for, when any of it changes.
#[derive(Clone, Copy, PartialEq)]
struct Standing {
    clocked: bool,
    /// The sender's clock is measured.
    measured: bool,
    /// [`SyncStats::site_clock`].
    site: bool,
    /// It names this machine's site clock and isn't believed, and whether it looks right.
    doubted: bool,
    looks_right: bool,
    announced_ms: Option<f64>,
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
    let at = ((v.len() - 1) as f64 * 0.99).round() as usize;
    let p99 = *v.select_nth_unstable_by(at, f64::total_cmp).1;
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
        let half = v.len() / 2;
        *v.select_nth_unstable_by(half, f64::total_cmp).1
    } else if seconds(p99) >= rise {
        // (So was any level below it: nothing is to be put in order, as there are thousands.)
        p99
    } else {
        // (The higher the level, the fewer seconds reached it.)
        v.sort_unstable_by(f64::total_cmp);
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
            picture_out: None,
            delay_us: 0,
            withdrawn: false,
            known: None,
            told: None,
            #[cfg(test)]
            worked_out: Default::default(),
            still: Still::new(StillSettings::of_a_thread()),
            began: Instant::now(),
        }
    }

    /// The moment `now` as the time it stood still is counted.
    fn since_began(&self, now: Instant) -> Ns {
        now.saturating_duration_since(self.began).as_nanos() as Ns
    }

    /// The thread that calls this has nothing to do for `most` at the longest, and sleeps.
    /// It says when it is [`awake`](Self::awake).
    pub(crate) fn sleeps(&self, now: Instant, most: Duration) {
        let most = most.min(AT_WORK).as_nanos() as i64;
        self.still.called(self.since_began(now), most);
    }

    /// That thread is awake again, whatever for: what it does until it sleeps is its work.
    pub(crate) fn awake(&self, now: Instant) {
        self.sleeps(now, AT_WORK);
    }

    /// How much of the last `late_ms` before `now` this program stood still, in
    /// milliseconds. It says nothing of the way here, and no delay helps against it.
    fn stood_ms(&self, late_ms: f64, now: Instant) -> f64 {
        let to = self.since_began(now);
        let late = (late_ms.max(0.0) * 1e6) as Ns;
        self.still.within(to - late, to) as f64 / 1e6
    }

    /// Another session: the source (and its clock) may have changed, and nothing measured
    /// of the last one says anything of it. `same_source`: it only moved to the link, and
    /// how late its pictures were goes on counting (the new connection's first ones don't,
    /// as any connection's). What is held is still shown, each at its moment.
    pub(crate) fn new_session(&mut self, same_source: bool) {
        let last = std::mem::take(&mut self.peer);
        self.withdrawn = false;
        self.look_anew();
        self.change_held(|h| h.fixed = true);
        if same_source {
            self.peer.lateness = last.lateness;
            self.peer.sound = last.sound;
            // (Its clock is as wrong as it was.)
            self.peer.trust.doubted = last.trust.doubted;
        }
    }

    /// Another source follows, or this one after a break: how late the pictures were until
    /// now says nothing of the ones to come (a poor source's lateness raised the whole
    /// group's delay for the good one after it). What is held is still shown, each at its
    /// moment.
    pub(crate) fn forget_lateness(&mut self) {
        self.forget_late();
        self.peer.first_timed = None;
    }

    /// How late the pictures and the sound were says nothing any more, and what was needed for
    /// it was no need: it is taken back ([`report`](Self::report)), so that the group's delay
    /// isn't held for it.
    fn forget_late(&mut self) {
        self.withdrawn |= self.cfg.delay == SyncDelay::Auto && self.need().all.is_some();
        self.peer.forget_late();
        self.look_anew();
    }

    /// What it needed is no longer so: worked out anew, and its figures told, at the next look.
    fn look_anew(&mut self) {
        self.known = None;
        self.told = None;
    }

    /// How its sound is played by time here; `None`: it isn't (any more), and what it needed
    /// is forgotten.
    pub(crate) fn set_sound(&mut self, sound: Option<SyncSound>) {
        if std::mem::replace(&mut self.sound, sound) != sound {
            self.look_anew();
        }
        if sound.is_none() {
            self.peer.sound.clear();
            self.peer.late(SOUND).clear();
        }
    }

    /// A sound block stamped `timestamp` is ready: the delay it would have needed, counted as
    /// the pictures' lateness is, once those of a new connection count. Its age now and what
    /// its card needs, both whatever the group's delay is (what is held for the delay comes
    /// after this), so the delay made from it doesn't grow by itself. Only sound that names
    /// this machine's site clock: the card plays that by time, any other by its own level.
    /// From a source not believed for it, the age is by the measured offset, as its
    /// pictures' is.
    fn note_sound(&mut self, timestamp: i64, now: Instant, now_wall: i64) {
        let Some(s) = self.sound else { return };
        let offset = if self.peer.site {
            Some(0)
        } else if self.peer.marked {
            self.offset_of(SOUND)
        } else {
            self.peer.sound.clear();
            return;
        };
        let Some(offset) = offset.filter(|_| !self.in_question()) else {
            return;
        };
        let first = self.peer.first_timed;
        if first.is_some_and(|t| now.saturating_duration_since(t) >= self.settle) {
            let taken = (timestamp / 10).saturating_sub(offset);
            let age = now_wall.saturating_sub(taken) as f64 / 1000.0;
            let age = age - self.stood_ms(age, now);
            let card = s.card.as_secs_f64() * 1000.0;
            self.peer.late(SOUND).push_back((now, age + card));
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

    /// Whether the next ping is to go out [`PING_SOON`] after the last: the source's stamps
    /// have jumped, and what its clock is now isn't measured yet.
    pub(crate) fn ping_soon(&self) -> bool {
        self.peer.quick > 0
    }

    pub(crate) fn ping_sent(&mut self, id: u64) {
        self.ping_sent_at(id, wall_us());
    }

    /// The same at the time `wall` on this machine's clock.
    fn ping_sent_at(&mut self, id: u64, wall: i64) {
        self.peer.quick = self.peer.quick.saturating_sub(1);
        self.peer.pings.push_back((id, wall));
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
        self.doubt_lateness(rtt_us, offset);
        self.peer.samples.push_back((rtt_us, offset));
        while self.peer.samples.len() > 16 {
            self.peer.samples.pop_front();
        }
        let set = self.forget_old_clock();
        if let Some(asked) = &self.peer.asked {
            if set {
                // By the offset until now all was late by what the clock was set back.
                self.forget_late();
            } else if asked.answers >= SET_ANEW && !asked.unmeasured {
                self.peer.late_after_all();
            }
        }
        self.measured();
    }

    /// An answer that says `offset`, after a round trip of `rtt_us`: once one lies apart from
    /// the offset in use by more than the two can err by, what is late isn't counted as late
    /// until enough answers have come to say which of them is right. (A source set back that
    /// was silent for as long shows no jump. What its clock had been ahead by was taken for
    /// lateness, and the whole group waited that much longer, for most of a minute.)
    ///
    /// Not while it is measured anew, what the stamps jumped by being added; nor for a source
    /// taken as being on the site clock, whose offset isn't used ([`Trust`]).
    fn doubt_lateness(&mut self, rtt_us: i64, offset: i64) {
        if let Some(asked) = &mut self.peer.asked {
            asked.answers += 1;
            return;
        }
        if self.peer.site || self.peer.before.is_some() {
            return;
        }
        let Some((used, _)) = self.offset() else {
            return;
        };
        let err = self
            .cfg
            .trust
            .most_us()
            .saturating_add(rtt_us / 2)
            .saturating_add(self.half_trip());
        if offset.saturating_sub(used).saturating_abs() > err {
            self.peer.quick = QUICK_PINGS;
            self.peer.asked = Some(Asked {
                answers: 1,
                ..Asked::default()
            });
        }
    }

    /// Once enough answers have come since the stamps jumped, the offset is what they say.
    fn measured(&mut self) {
        if self.peer.before.is_some() && self.peer.samples.len() >= SET_ANEW {
            self.forget_jump();
        }
    }

    fn forget_jump(&mut self) {
        self.peer.before = None;
        for s in &mut self.peer.streams {
            s.carried = 0;
        }
    }

    /// Something of `stream` stamped `stamp` has arrived ([`Stream::came`]). A clock that was
    /// set is followed from the first stamp that says so: by the old offset, what comes until
    /// new answers are in would be shown too late by what the clock was off, or not at all.
    /// Says whether it was set so far that it is a clock step, for [`moment`](Self::moment).
    fn look_for_a_jump(
        &mut self,
        stream: usize,
        stamp: i64,
        length: i64,
        age: i64,
        now: Instant,
    ) -> bool {
        if !self.clocked() || self.cfg.clock == SyncClock::System {
            return false;
        }
        let most = self.cfg.trust.most_us();
        let err = most.saturating_add(self.half_trip());
        let measured = self.offset_of(stream).map(|o| (o, err));
        let seen = self.peer.streams[stream].last.map(|l| l.2);
        let jump = self.peer.streams[stream].came(stamp, length, age, most, measured, now);
        let by = match jump {
            None => return false,
            Some(Jump::Perhaps | Jump::Silence) => {
                self.peer.quick = QUICK_PINGS;
                return false;
            }
            Some(Jump::Set(by)) => by,
        };
        // The other stream may have told of the same: just now, or while this one was silent.
        let told = self.peer.streams[stream].told.replace(now);
        let same = self.peer.set_at.is_some_and(|t| {
            let near = now.saturating_duration_since(t) < AGE_OVER;
            told.is_none_or(|told| told < t) && (near || seen.is_some_and(|seen| seen < t))
        });
        // (By what it was set by, which all displays find alike. `moment` itself finds a clock
        // set back only once a picture is more than 2 s late, the delay counted twice: anything
        // less is followed here.)
        let delay_us = (self.delay_at(now) * 1000.0) as i64;
        if !same {
            self.peer.set_at = Some(now);
            if by.saturating_abs() > STEP_US.saturating_add(delay_us.saturating_mul(2)) {
                return true;
            }
            self.measure_anew(by);
        }
        self.change_held(|h| h.fixed |= h.stream == stream);
        if self.peer.before.is_some() {
            let s = &mut self.peer.streams[stream];
            s.carried = s.carried.saturating_add(by);
        }
        false
    }

    /// Half of the longest round trip the offset was taken from ([`offset`](Self::offset)): it
    /// errs by so much where all of that was on one of the two ways. (0 while it is measured
    /// anew.)
    fn half_trip(&self) -> i64 {
        let mut trips: Vec<i64> = self.peer.samples.iter().map(|s| s.0).collect();
        trips.sort_unstable();
        trips.truncate(8);
        trips.last().map_or(0, |t| t / 2)
    }

    /// The source's clock is to be measured anew: its stamps have jumped by `by`. Believed for
    /// the site clock, it is taken as it is until the answers speak against it ([`Trust`]).
    fn measure_anew(&mut self, by: i64) {
        self.peer.quick = QUICK_PINGS;
        if self.peer.site {
            return;
        }
        let Some((old, _)) = self.offset() else {
            return;
        };
        // (The jump explains the answer that spoke against the offset: followed from here on.)
        self.peer.late_after_all();
        // (Asked before, answered who knows when.)
        self.peer.pings.clear();
        let new = old.saturating_add(by);
        let again = self.peer.before.is_some();
        // What was answered by the new clock already counts.
        let far = |o: i64, from: i64| o.saturating_sub(from).saturating_abs();
        self.peer
            .samples
            .retain(|&(_, o)| !again && far(o, new) < far(o, old));
        self.peer.before = Some(old);
    }

    /// Lets go of the samples from before one of the two clocks was set: the newest
    /// [`SET_ANEW`] all lie apart from them, by more than their round trips explain. (The
    /// median followed a set clock only once most samples were new, after 8 s or more.) Says
    /// whether they did.
    fn forget_old_clock(&mut self) -> bool {
        let most = self.cfg.trust.most_us();
        let Some(old) = self.peer.samples.len().checked_sub(SET_ANEW) else {
            return false;
        };
        let mut before: Vec<i64> = self.peer.samples.iter().take(old).map(|s| s.1).collect();
        before.sort_unstable();
        let Some(&was) = before.get(old / 2) else {
            return false;
        };
        let new = || self.peer.samples.iter().skip(old);
        let set = new().all(|(rtt, o)| o.saturating_sub(rtt / 2) > was.saturating_add(most))
            || new().all(|(rtt, o)| o.saturating_add(rtt / 2) < was.saturating_sub(most));
        if set {
            self.peer.samples.drain(..old);
        }
        set
    }

    /// The offset (sender minus this clock) and its spread: the median of the eight
    /// samples with the shortest round trips, so that a slow one doesn't move it.
    fn offset(&self) -> Option<(i64, i64)> {
        if self.cfg.clock == SyncClock::System {
            return Some((0, 0));
        }
        if let Some(before) = self.peer.before {
            return Some((before, 0));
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

    /// The measured offset for `stream`, with what its stamps have jumped by since.
    fn offset_of(&self, stream: usize) -> Option<i64> {
        let carried = self.peer.streams[stream].carried;
        self.offset().map(|(o, _)| o.saturating_add(carried))
    }

    /// The offset (sender minus this clock) for a frame of `stream` with `metadata`: zero when it
    /// says its timestamp is site time from the grandmaster this machine follows, while
    /// site time is usable here (`<x_idn_clock gm>`, idn-clock.md §C.3): both ends stamp
    /// with the same site time, and [`wall_us`] is that time here. Else the measured one
    /// ([`offset`](Self::offset)), as for a source that says so but isn't believed
    /// ([`SyncTrust`]). `None` while the source isn't clocked or nothing is measured yet.
    /// `age_us`: how old the frame was as it arrived, by its time stamp as it is, where that
    /// is to be judged by.
    fn frame_offset(
        &mut self,
        stream: usize,
        metadata: Option<&str>,
        age_us: Option<i64>,
        now: Instant,
    ) -> Option<i64> {
        if !self.clocked() {
            return None;
        }
        self.peer.marked = crate::node::clock::on_our_clock(metadata);
        if self.peer.marked {
            self.judge(age_us, now);
        }
        self.peer.site = self.peer.marked && !self.peer.trust.doubted;
        self.settle_held();
        if self.peer.site {
            return Some(0);
        }
        self.offset_of(stream)
    }

    /// Whether the source goes on being taken as it is. Taken the other way, how late its
    /// pictures and sound were says nothing any more. (What is held moves with those that
    /// follow: [`settle_held`](Self::settle_held).)
    fn judge(&mut self, age_us: Option<i64>, now: Instant) {
        if let Some(age) = age_us {
            self.peer.trust.age.note(age, AGE_OVER, now);
        }
        let Some(measured) = self.offset() else {
            return;
        };
        let way = self.way();
        if self.peer.trust.judge(measured, way, &self.cfg.trust, now) {
            self.forget_late();
        }
    }

    /// Half of the shortest round trip measured.
    fn way(&self) -> i64 {
        self.peer.samples.iter().map(|s| s.0).min().unwrap_or(0) / 2
    }

    /// The source is taken as being on the site clock, as it says, and no answer has told yet
    /// whether it is: there is none, or its clock seems wrong by no more than the answers can
    /// err by. (What the clock is off by was counted as lateness until the first answer was
    /// there: the group's delay went up by all of it, and was held there.)
    fn unmeasured(&self) -> bool {
        if !self.peer.site {
            return false;
        }
        let Some((offset, spread)) = self.offset() else {
            return true;
        };
        let (off, most) = (offset.saturating_abs(), self.cfg.trust.most_us());
        off > most && off <= most.saturating_add(spread.max(self.way()))
    }

    /// The source is believed, but its measured clock speaks against it: how late its
    /// pictures are isn't known until that is settled. (Counted, the error of its clock
    /// raised the whole group's delay.)
    fn in_question(&self) -> bool {
        let t = &self.peer.trust;
        self.peer.marked && !t.doubted && t.against.is_some()
    }

    /// Changes everything held, and keeps it in order.
    fn change_held(&mut self, change: impl FnMut(&mut Held)) {
        let mut held = std::mem::take(&mut self.held).into_vec();
        held.iter_mut().for_each(change);
        self.held = held.into();
    }

    /// Moves what is held with the offset in use, whatever changed it (the source is taken
    /// the other way, or its clock was measured anew, or for the first time): timed by the old
    /// one, or from its arrival, what follows would overtake it, or come on top of it.
    fn settle_held(&mut self) {
        let doubted = self.peer.trust.doubted;
        let offsets = [self.offset_of(PICTURES), self.offset_of(SOUND)];
        let is = Some((doubted, offsets));
        if std::mem::replace(&mut self.peer.settled, is) == is || self.held.is_empty() {
            return;
        }
        let mut sound_moved = false;
        self.change_held(|h| {
            let to = if h.marked && !doubted {
                Some(0)
            } else {
                offsets[h.stream]
            };
            if h.fixed {
                return;
            }
            if let (Some(from), Some(to)) = (h.offset, to) {
                let by = from.saturating_sub(to);
                h.shift(by);
                h.offset = Some(to);
                sound_moved |= h.stream == SOUND;
            }
        });
        if sound_moved {
            self.sound_out = self.last_sound();
        }
    }

    /// When the last of the sound held is to be handed over.
    fn last_sound(&self) -> Option<Instant> {
        let sound = self.held.iter().filter(|h| h.stream == SOUND);
        sound.map(|h| h.at).max()
    }

    /// The delay in use is `delay_us` at `now`. Where it fell, everything held moves with it,
    /// whatever its moment came from: by the longer one, what follows would overtake it, and
    /// the picture would jump back and forth until the last of it was out. Of the pictures
    /// whose moment is past then only the newest is shown, the others are late; the sound goes
    /// out in order, all of it. (After a rise what follows comes later still: nothing to do.)
    fn settle_delay(&mut self, delay_us: i64, now: Instant) {
        let was = std::mem::replace(&mut self.delay_us, delay_us);
        if delay_us >= was || self.held.is_empty() {
            return;
        }
        self.change_held(|h| {
            let by = (h.delay_us - delay_us).max(0);
            h.shift(-by);
            h.delay_us -= by;
        });
        self.sound_out = self.last_sound().or(self.sound_out);
        let lead = self.cfg.lead;
        let past = |h: &Held| h.stream == PICTURES && h.at + lead <= now;
        let pictures = self.held.iter().filter(|h| past(h));
        let newest = pictures.map(|h| (h.at, h.seq)).max();
        let all = self.held.len();
        self.held
            .retain(|h| !past(h) || Some((h.at, h.seq)) == newest);
        self.late += all - self.held.len();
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
        #[cfg(test)]
        self.worked_out.set(self.worked_out.get() + 1);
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

    /// [`need`](Self::need) at `now`, as worked out within the last [`NEED_EVERY`].
    fn need_at(&mut self, now: Instant) -> Need {
        if let Some((at, need)) = self.known
            && now.saturating_duration_since(at) < NEED_EVERY
        {
            return need;
        }
        let need = self.need();
        self.known = Some((now, need));
        need
    }

    /// The delay in use at `now`, in milliseconds.
    fn delay_at(&mut self, now: Instant) -> f64 {
        let by_need =
            self.cfg.delay == SyncDelay::Auto && self.clocked() && self.peer.announced_ms.is_none();
        let need = by_need.then(|| self.need_at(now).all).flatten();
        self.delay_by(need)
    }

    /// The delay in use, in milliseconds, where this display needs `need`.
    fn delay_by(&self, need: Option<f64>) -> f64 {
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
                .or(need)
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
            length_us: 0,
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
        let delay_us = (self.delay_at(now) * 1000.0) as i64;
        self.settle_delay(delay_us, now);
        // Unclocked, or no offset measured yet: the delay from arrival.
        let since = now.saturating_duration_since(t.received).as_micros() as i64;
        let age = now_wall
            .saturating_sub(since)
            .saturating_sub(t.timestamp / 10);
        let (stream, length) = match t.lateness {
            Some(_) => (PICTURES, (self.frame_ms * 1000.0) as i64),
            None => (SOUND, t.length_us),
        };
        let far = self.look_for_a_jump(stream, t.timestamp / 10, length, age, now);
        // (Pictures say how old they are; sound only while there are none.)
        let age = (stream == PICTURES || self.peer.first_timed.is_none()).then_some(age);
        let Some(offset) = self.frame_offset(stream, t.metadata, age, now) else {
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
            let unmeasured =
                self.unmeasured() && now.saturating_duration_since(first) < MEASURED_FOR;
            if unmeasured {
                self.peer.asked.get_or_insert_with(|| Asked {
                    unmeasured: true,
                    ..Asked::default()
                });
            }
            // (Measured and found wrong, it is settled by whether it goes on being believed.)
            let open = unmeasured || self.in_question();
            if let Some(asked) = &mut self.peer.asked {
                let since = *asked.since.get_or_insert(now);
                let known = if asked.unmeasured {
                    !open
                } else {
                    now.saturating_duration_since(since) >= ASKED_FOR
                };
                if known {
                    self.peer.late_after_all();
                }
            }
            if now.saturating_duration_since(first) >= self.settle && !self.in_question() {
                let late = now_wall.saturating_sub(local_ts) as f64 / 1000.0;
                let late = late - self.stood_ms(late, now);
                self.peer.late(PICTURES).push_back((now, late + more));
            }
            drop_old(&mut self.peer.lateness, now);
            drop_old(&mut self.peer.sound, now);
        }
        let wall = local_ts.saturating_add(delay_us);
        let wait = wall.saturating_sub(now_wall);
        if far || wait.unsigned_abs() > (STEP_US + delay_us).unsigned_abs() {
            // A clock step: at once, and measure again. (Not where the offset was taken as
            // zero: what is measured then says whose clock it is, and cleared at every
            // picture it never could.) At once, too: until then each display goes by arrival.
            if !std::mem::replace(&mut self.peer.stepped, true)
                && self.cfg.clock != SyncClock::System
            {
                self.peer.quick = QUICK_PINGS;
            }
            if !self.peer.site {
                self.peer.samples.clear();
                // (Asked before, answered who knows when.)
                self.peer.pings.clear();
                self.forget_jump();
            }
            self.forget_late();
            return Moment {
                at: now,
                wall: now_wall,
                due: Due::Step,
            };
        }
        self.peer.stepped = false;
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
        event: InputEvent,
        video: bool,
        timestamp: i64,
        frame_rate: Option<(u32, u32)>,
        field_id: u32,
        received: Instant,
    ) -> Option<InputEvent> {
        let stamped = Stamped {
            timestamp,
            frame_rate,
            field_id,
            received,
        };
        self.schedule_at(event, video, &stamped, Instant::now(), wall_us())
    }

    /// The same at the moment `now`, which is `now_wall` on the clock frames are stamped with.
    fn schedule_at(
        &mut self,
        mut event: InputEvent,
        video: bool,
        stamped: &Stamped,
        now: Instant,
        now_wall: i64,
    ) -> Option<InputEvent> {
        let length_us = match &event {
            InputEvent::Audio(a) => {
                let samples = a.channels.first().map_or(0, Vec::len) as i64;
                samples * 1_000_000 / i64::from(a.header.sample_rate.max(1))
            }
            _ => 0,
        };
        let metadata = match &event {
            InputEvent::Video(v) => v.header.metadata.as_deref(),
            InputEvent::Audio(a) => a.header.metadata.as_deref(),
            _ => None,
        };
        let timed = Timed {
            timestamp: stamped.timestamp,
            metadata,
            frame_rate: stamped.frame_rate,
            field_id: stamped.field_id,
            received: stamped.received,
            lateness: video.then_some(0.0),
            length_us,
        };
        let stream = if video { PICTURES } else { SOUND };
        let Moment { at, wall, due } = self.moment(&timed, now, now_wall);
        if !video && due != Due::Step {
            self.note_sound(stamped.timestamp, now, now_wall);
        }
        let timed_by_arrival = due == Due::FromArrival;
        match due {
            // What was held goes first, in order. All of it is due now: the instants worked
            // out with the old offset mean nothing any more.
            Due::Step => {
                while let Some(mut h) = self.held.pop() {
                    stamp(&mut h.event, at, wall);
                    let event = self.handed_over(h.event, h.stream);
                    self.flushed.push(event);
                }
                stamp(&mut event, at, wall);
                return Some(self.handed_over(event, stream));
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
                return Some(self.handed_over(event, stream));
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
            return Some(self.handed_over(event, stream));
        }
        self.seq += 1;
        let offset = match self.peer.site {
            _ if timed_by_arrival => {
                let since = now.saturating_duration_since(stamped.received).as_micros() as i64;
                Some((stamped.timestamp / 10).saturating_sub(now_wall.saturating_sub(since)))
            }
            true => Some(0),
            false => self.offset_of(stream),
        };
        self.held.push(Held {
            at: hand_over,
            seq: self.seq,
            event,
            stream,
            marked: self.peer.marked,
            offset,
            delay_us: self.delay_us,
            fixed: false,
        });
        None
    }

    /// How early a sound block is handed over: the lead set, and where the pictures wait for
    /// the sound, at least what its card needs (handed over later, it could not be on time
    /// however long they wait).
    fn sound_lead(&self) -> Duration {
        let card = self
            .sound
            .filter(|s| s.hold_pictures && self.peer.marked)
            .map_or(Duration::ZERO, |s| s.card);
        self.cfg.audio_lead.max(card)
    }

    /// Moves the held events due by `now` to [`flushed`](Self::take_flushed), in order.
    fn flush_due(&mut self, now: Instant) {
        let due = self.due_at(now);
        self.flushed.extend(due);
    }

    /// `event` of `stream` as it is handed over. A picture is shown no earlier than the one
    /// before it: with a lead that one may still wait for its refresh, by a moment from before
    /// the delay fell or the sender's clock was measured anew, and would be shown after this.
    fn handed_over(&mut self, mut event: InputEvent, stream: usize) -> InputEvent {
        if stream == PICTURES
            && let (Some(at), Some(wall)) = presentation(&event)
        {
            let last = self.picture_out.map_or(at, |last| last.max(at));
            self.picture_out = Some(last);
            let by = last.duration_since(at).as_micros() as i64;
            stamp(&mut event, last, wall.saturating_add(by));
        }
        event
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
        self.due_at(Instant::now())
    }

    fn due_at(&mut self, now: Instant) -> Vec<InputEvent> {
        let mut out = Vec::new();
        while self.held.peek().is_some_and(|h| h.at <= now) {
            let h = self.held.pop().expect("peeked");
            out.push(self.handed_over(h.event, h.stream));
        }
        out
    }

    /// The report to the sender (§E.14.4), about once a second, while it does `sync/1`. A need
    /// that was none is taken back at once: by a report without one.
    pub(crate) fn report(&mut self, now: Instant) -> Option<String> {
        let waited = now.saturating_duration_since(self.last_report);
        if !self.clocked() || (!self.withdrawn && waited < Duration::from_secs(1)) {
            return None;
        }
        let withdrawn = std::mem::take(&mut self.withdrawn);
        self.last_report = now;
        let delay_ms = self.delay_at(now);
        let mut e = crate::xml::Element::new("x_idn_sync")
            .with_attr("group", &self.cfg.group)
            .with_attr("delay_ms", &format!("{delay_ms:.1}"))
            .with_attr("frame_ms", &format!("{:.3}", self.frame_ms));
        if self.cfg.delay == SyncDelay::Auto
            && !withdrawn
            && let Some(n) = self.need_at(now).all
        {
            e = e.with_attr("need_ms", &format!("{n:.1}"));
        }
        Some(e.to_xml())
    }

    /// The figures at `now`, where they are to be told: [`NEED_EVERY`] after the last ones, or
    /// at once when something changed that isn't a number measured all the time.
    pub(crate) fn stats_due(&mut self, now: Instant) -> Option<SyncStats> {
        let doubted = self.peer.marked && self.peer.trust.doubted;
        let standing = Standing {
            clocked: self.clocked(),
            measured: !self.peer.samples.is_empty(),
            site: self.peer.site,
            doubted,
            looks_right: doubted && self.peer.trust.against.is_some(),
            announced_ms: self.peer.announced_ms,
        };
        let told = |(at, was): (Instant, Standing)| {
            was == standing && now.saturating_duration_since(at) < NEED_EVERY
        };
        if self.told.is_some_and(told) {
            return None;
        }
        self.told = Some((now, standing));
        let need = self.need_at(now);
        Some(self.stats_by(need))
    }

    /// The figures, where this display needs `need`.
    fn stats_by(&self, need: Need) -> SyncStats {
        let offset = self.offset().filter(|_| self.clocked());
        let doubted = self.peer.marked && self.peer.trust.doubted;
        SyncStats {
            mode: match (self.clocked(), self.cfg.delay) {
                (false, _) => "unclocked",
                (true, SyncDelay::Auto) => "auto",
                (true, _) => "fixed",
            },
            group: self.cfg.group.clone(),
            delay_ms: self.delay_by(need.all),
            offset_us: offset.map(|o| o.0),
            offset_spread_us: offset.map(|o| o.1),
            site_clock: self.clocked() && self.peer.site,
            source_clock_off_us: offset.filter(|_| doubted).map(|o| o.0),
            // (What speaks against a source that isn't believed is that it is right.)
            source_clock_looks_right: doubted
                && offset.is_some()
                && self.peer.trust.against.is_some(),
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

/// What [`stamp`] put on it.
fn presentation(event: &InputEvent) -> (Option<Instant>, Option<i64>) {
    match event {
        InputEvent::Video(v) => (v.present_at, v.present_site_us),
        InputEvent::Audio(a) => (a.present_at, a.present_site_us),
        _ => (None, None),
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
    /// That member has taken its need back (it reports, and without one): it was no need, and
    /// `own_ms` falls as if the member had left.
    withdrawn: bool,
}

impl Group {
    /// Follows the largest need now, `need` ms of member `top`: up at once; down once no
    /// need has asked for the delay for `hold`, every [`FALL_EVERY`] by a quarter of what
    /// it is above the need, at least a frame (`step`, ms), never below the need. At once
    /// when the member that led is gone (`here`) or has taken its need back. (A frame per half
    /// minute only, a delay that an outage raised to 2 s took half an hour to come back.)
    fn follow(
        &mut self,
        (top, need): (u64, f64),
        step: f64,
        here: impl Fn(u64) -> bool,
        now: Instant,
        hold: Duration,
    ) {
        // The member whose need set the delay is gone: no reason to wait for it.
        let withdrawn = std::mem::take(&mut self.withdrawn);
        let setter_gone = self.setter.replace(top).is_some_and(|s| !here(s)) || withdrawn;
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
    let needed = |m: &Member| m.group == group && m.need_ms.is_some();
    if need_ms.is_none()
        && reg.members.get(&id).is_some_and(needed)
        && let Some(g) = reg.groups.get_mut(&group)
    {
        g.withdrawn |= g.setter == Some(id);
    }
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
