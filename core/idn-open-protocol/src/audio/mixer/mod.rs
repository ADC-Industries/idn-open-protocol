//! Sound from the network played against another clock: a sound card's, OBS's, a
//! mixer's. Each source has its own lane: a small buffer absorbs the network's timing,
//! and a servo holds it at its target by resampling a few parts per million, so the
//! lane's clock and the consumer's never drift apart. A [`Mixer`] sums its lanes into
//! the blocks its consumer pulls (spec/extensions/idn-routing.md §A.7). `idn-audio`
//! plays a mixer on a sound card; the OBS plugin pulls one at OBS's audio rate.

use super::resample::Rate;
use super::servo::Servo;
use crate::ptp::{Mapping, Ns};
use idn_common::sync::LockOk as _;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// A lane's buffer and drift correction.
#[derive(Debug, Clone)]
pub struct LaneConfig {
    /// Sound held before the consumer, in milliseconds: the network's timing jitter must
    /// fit in it. Default 60; 10 in the low-latency mode, on a wired network.
    pub latency_ms: u32,
    /// The largest drift correction, in parts per million (0 switches it off).
    pub max_correction_ppm: f64,
    /// Adapt to the path (roadmap R.30): start at `latency_ms`, then hold what the path's
    /// measured jitter needs (the latest arrival of the last 30 s against the earliest, a
    /// fifth more; the largest among the mixer's adapting lanes, so that sources mixed
    /// together stay in line): grown at once when the path gets worse, brought back 1 ms at a time
    /// (every 5 s, up to four times as often while it is over 10 ms above the need; after 30
    /// calm seconds) when it is better, to the most the path needed in `fall_after_s`, never below what the consumer's own late callbacks
    /// need on top ([`LaneStats::card_late_ms`]). An underrun grows it by up to 2 ms, or by
    /// what was measured short of the need up to 8 ms, and it isn't brought back under that
    /// for 10 minutes. Dry again after 30 calm seconds, before that time has passed twice
    /// over: 4 ms and 20 minutes, then 8 ms and 40 minutes. Off:
    /// `latency_ms` as it is (underruns still widen it). A latency set for the receiver
    /// ([`Lane::follow_site`]) is never adapted.
    pub adaptive: bool,
    /// Adapting, never under this many ms (OBS's 21 ms ticks need 30).
    pub min_ms: u32,
    /// After a fresh start, the level is left to the servo (under 1 ms a second) rather
    /// than set right once by a cut or a pad (at a quiet moment, else at the front after
    /// 5 s): for a consumer that stamps its sound by the buffer's level (the switcher's
    /// program), where that one step showed as a jump in its stamps and a gap ~7 s after
    /// every cut.
    pub keep_start_level: bool,
    /// Adapting: a delay held on top of the level the path needs, ms (a switcher's
    /// program-sound delay on its routed sound). Held at a set latency of its buffer
    /// plus the delay instead, the delay added only the difference to what the lane had
    /// adapted to: 80 ms asked gave 51–60.
    pub extra_ms: u32,
    /// Adapting: how many seconds of the last 30 must have had a block later than the
    /// latency covers before it grows. Default 2: one late second alone (a sender's
    /// sound device stumbling once) is left to the buffer there is; the latency grew
    /// by it at once and came back half a minute later, a pad and a cut on every lane
    /// of the group for nothing. 1: grown at the first. An underrun always grows it
    /// at once.
    pub rise_after: u32,
    /// Adapting: the latency comes down to the most the path needed at any time in this
    /// many seconds, no lower. Default 900: on the last half minute alone it stepped 1 ms
    /// under what a block needs that comes late once every few minutes, and ran dry some
    /// seconds to minutes after the step. A need a stall's step above the rest (20 ms) is
    /// not counted. 0: the last half minute alone.
    pub fall_after_s: u32,
    /// How fast a small step down of the latency (an adapting lane's 1 ms, a margin given
    /// back) moves in, ppm: the correction it takes, and so the change in pitch while it
    /// does. Default 200: 1 ms in the 5 s between two steps; less, and the latency held
    /// comes down slower than `target_ms` says. More than 2 ms behind, up to four times as
    /// fast (at most 80 % of `max_correction_ppm`), so that a latency far above its need is
    /// back in minutes. 0: at once, the correction then up to `max_correction_ppm`. Rises,
    /// the first settling and a latency set lower are always taken at once.
    pub slew_ppm: f64,
    /// Not adapting, by site time: before it first plays, what the consumer's block, the
    /// resampler and the source's blocks need over the latency set is in the margin already,
    /// rather than learnt by running dry once for each 2 ms of it. For a consumer that takes
    /// more at once than the latency set (a video frame of sound) and plays alone: lanes
    /// that are to be in line by one latency would be apart by it. Default off.
    pub cover_start: bool,
}

impl Default for LaneConfig {
    fn default() -> Self {
        LaneConfig {
            latency_ms: 60,
            max_correction_ppm: 1000.0,
            adaptive: false,
            min_ms: 2,
            keep_start_level: false,
            extra_ms: 0,
            rise_after: 2,
            fall_after_s: ADAPT_FALL_S,
            slew_ppm: 200.0,
            cover_start: false,
        }
    }
}

/// A lane's counters and drift correction, from [`Lane::stats`].
#[derive(Debug, Clone, Default)]
pub struct LaneStats {
    /// The consumer (a sound card's name, `OBS`, …).
    pub device: String,
    /// The consumer's rate.
    pub device_rate: u32,
    /// The consumer's channels.
    pub device_channels: u16,
    /// Frames the device takes per callback (its buffer), once known.
    pub device_block: u32,
    /// The source's rate (of the last block).
    pub source_rate: u32,
    /// The source's channels (of the last block).
    pub source_channels: u16,
    /// Blocks pushed.
    pub blocks_in: u64,
    /// Frames played (silence included).
    pub frames_out: u64,
    /// Sound in the buffer, in ms: the mean over the last second of what the device
    /// found after taking its block (the low points of the cycle); the target asked for;
    /// and the level the servo holds that mean at, which is the target plus half a
    /// source block minus half a device block (where the mean sits when the ring never
    /// falls below the target between arrivals).
    pub fill_ms: f64,
    /// The target asked for ([`LaneConfig::latency_ms`]).
    pub target_ms: u32,
    /// What underruns have added to the target (2 ms each; 1 ms given back per ten clean
    /// minutes, never down to where one happened).
    pub margin_ms: f64,
    /// Adapting to the path ([`LaneConfig::adaptive`]): `target_ms` follows the need.
    pub adaptive: bool,
    /// The path's measured jitter: the latest arrival of the last 30 s against the
    /// earliest of the two seconds before it, ms (adapting lanes).
    pub jitter_ms: f64,
    /// How late the consumer's callbacks ran: the latest of the last 30 s against the
    /// earliest of the second or two before it, ms (adapting lanes). Added to what the
    /// arrivals need when the target comes down; it raises no target by itself.
    pub card_late_ms: f64,
    /// Playing by time (a site time on this machine's grandmaster, idn-clock.md §C.4).
    pub by_time: bool,
    /// By time: how late the sound played against its time + the target, ms (the mean
    /// the servo last saw; it holds it at zero).
    pub late_ms: f64,
    /// The level the servo holds the mean fill at.
    pub hold_ms: f64,
    /// The source's block length, in ms (what the ring steps by per arrival).
    pub source_block_ms: f64,
    /// The resampling correction in use, in ppm (positive: the source's clock runs
    /// faster than the device's, so more device samples are made per source sample).
    pub correction_ppm: f64,
    /// Times the buffer ran dry (the rest of that block was silence, and the buffer
    /// refilled to its target before playing on), not counting `pauses`.
    pub underruns: u64,
    /// Times it ran dry because the source paused (nothing for over 300 ms: a sender
    /// stopped or restarted, a file at its end).
    pub pauses: u64,
    /// Times the consumer came for a block while the pushing side held the buffer and the
    /// copy kept for that was used up, also after the moment it looks again for: silence
    /// for that block (or its end), never a wait behind that side.
    /// The sound goes on after it, that much later.
    pub held_silent: u64,
    /// Sound dropped because the buffer grew too far past its target (a clock step or a
    /// burst), in ms.
    pub dropped_ms: f64,
    /// Device errors reported by the audio system.
    pub errors: u64,
    /// Times the source's rate or channel count changed (the resampler and the learned
    /// drift start over).
    pub streams: u64,
    /// The samples pass through unresampled: by time, at the device's rate, and no drift
    /// to correct (`IDN_LANE_THROUGH`).
    pub through: bool,
    /// While passing through: the few samples cut or put in, in a quiet moment, to hold
    /// the lateness (what drift is left), in ms.
    pub through_fixed_ms: f64,
    /// By time, filtering: the drift measured over the last steady stretch, ppm (under
    /// 10 the samples pass through, with `IDN_LANE_THROUGH`).
    pub calm_drift_ppm: f64,
    /// Why passing through last ended: `pause`, `jump`, `drift` (three fixes the same way,
    /// each within 5 minutes of the last), `measure` (site time came or went), `level`
    /// (the latency held changed in sound with no quiet moment: resampled until it has
    /// stood still) or `offset` (a millisecond or more off in sound with no quiet moment:
    /// resampled in, not cut); empty if it never has.
    pub through_ended: &'static str,
    /// No block has come from the source for over 2 s ([`Lane::stats`]): what the lane
    /// last said of its lock is no longer news (a stopped source's
    /// lane still read `locked`).
    pub source_stopped: bool,
    /// By time: steps of more than 5 ms put right at once (a cut, or silence put in).
    pub jumps: u64,
    /// The last of them, ms: + late (cut), − early (silence put in).
    pub last_jump_ms: f64,
    /// What the lane cost: the time it spent taking blocks in (correcting or passing
    /// through) and handing its sound to the consumer ([`LaneCost`]).
    pub cost: LaneCost,
}

impl LaneStats {
    /// Passing through, as status lines say it (`IDN_LANE_THROUGH`): `through, fixed N
    /// ms` while it does; otherwise the drift last measured, and why it last stopped or that
    /// it hasn't passed through yet. Empty for a lane not by time with neither known (only
    /// a lane by time passes through).
    pub fn through_line(&self) -> String {
        if self.through {
            return format!("through, fixed {:.0} ms", self.through_fixed_ms);
        }
        let mut s = Vec::new();
        if self.calm_drift_ppm != 0.0 {
            s.push(format!("drift {:.1} ppm", self.calm_drift_ppm));
        }
        if !self.through_ended.is_empty() {
            s.push(format!("through ended: {}", self.through_ended));
        } else if self.by_time || !s.is_empty() {
            // (Only the drift was said: it read as if the reason had been lost.)
            s.push("not passed through yet".to_owned());
        }
        if s.is_empty() {
            String::new()
        } else {
            format!("filtering ({})", s.join(", "))
        }
    }

    /// Whether the lane is locked to its source, for a page to show ([`LaneLock`]).
    pub fn lock_state(&self) -> LaneLock {
        LaneLock {
            through: self.through,
            fixed_ms: self.through_fixed_ms,
            ppm: if self.calm_drift_ppm != 0.0 {
                self.calm_drift_ppm
            } else {
                self.correction_ppm
            },
            ended: LaneLock::ended_name(self.through_ended),
            stopped: self.source_stopped,
        }
    }
}

/// Whether a lane is locked to its source, as a page shows it beside the source (the
/// desk's inputs, the Node's routes): its facts and the same plain words everywhere.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LaneLock {
    /// The samples pass through untouched ([`LaneStats::through`]).
    pub through: bool,
    /// While they do: the ms cut or put in to hold the lateness
    /// ([`LaneStats::through_fixed_ms`]).
    pub fixed_ms: f64,
    /// Otherwise: the drift corrected, ppm (the drift measured over the last steady
    /// stretch when known, else the correction in use).
    pub ppm: f64,
    /// Why passing through last ended ([`LaneStats::through_ended`]; "" if it never has).
    pub ended: &'static str,
    /// No sound has come from the source for over 2 s ([`LaneStats::source_stopped`]):
    /// neither locked nor correcting.
    pub stopped: bool,
}

impl LaneLock {
    /// One of the reasons [`LaneStats::through_ended`] names (`pause`, `jump`, `drift`,
    /// `measure`, `level`), as that `'static` name; "" for anything else.
    pub fn ended_name(s: &str) -> &'static str {
        match s {
            "pause" => "pause",
            "jump" => "jump",
            "drift" => "drift",
            "measure" => "measure",
            "level" => "level",
            "offset" => "offset",
            _ => "",
        }
    }

    /// The short state: `no sound` (the source stopped), `locked`, or `correcting N ppm`.
    pub fn state(&self) -> String {
        if self.stopped {
            return "no sound".to_owned();
        }
        if self.through {
            return "locked".to_owned();
        }
        // One decimal under 10 ppm, whole above (and never "-0.0").
        let p = if self.ppm.abs() < 10.0 {
            (self.ppm * 10.0).round() / 10.0
        } else {
            self.ppm.round()
        };
        let p = if p == 0.0 { 0.0 } else { p };
        if p.abs() < 10.0 {
            format!("correcting {p:.1} ppm")
        } else {
            format!("correcting {p:.0} ppm")
        }
    }

    /// The state in a few more words (a tooltip).
    pub fn detail(&self) -> String {
        if self.stopped {
            return "nothing has come from the source for over 2 s".to_owned();
        }
        if self.through {
            format!(
                "passing through untouched; {:.0} ms adjusted",
                self.fixed_ms
            )
        } else {
            "resampled to follow the source's clock".to_owned()
        }
    }

    /// Why passing through last stopped, in words (kept while it is locked again); for a
    /// lane that was never locked, that it wasn't yet; "" while it is locked for the first
    /// time (it never stopped).
    pub fn why_stopped(&self) -> &'static str {
        match self.ended {
            "pause" => "the source paused",
            "jump" => "a jump in time",
            "drift" => "the clocks drifted",
            "measure" => "the site clock came or went",
            "level" => "the latency held changed",
            "offset" => "the sound moved against the clock",
            _ if !self.through => "it has not been locked yet",
            _ => "",
        }
    }

    /// As JSON for a page: `{"state", "detail", "why_stopped"}` (`why_stopped` null while
    /// it is locked and never stopped).
    pub fn json(&self) -> serde_json::Value {
        let why = self.why_stopped();
        serde_json::json!({
            "state": self.state(),
            "detail": self.detail(),
            "why_stopped": (!why.is_empty()).then_some(why),
        })
    }
}

/// Lane identities for their sync group.
static LANE_IDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

/// Sums lanes into the blocks a consumer pulls with [`Mixer::fill`]: a sound card's
/// callback, OBS's audio, a mixing engine. Its rate and channel count are the consumer's.
pub struct Mixer {
    /// The lanes playing on the mixer, and a count of its changes.
    lanes: Mutex<Vec<Arc<Shared>>>,
    lanes_gen: AtomicU64,
    /// Lanes the callback's copy let go of, freed here by the next lane made or dropped,
    /// not on the callback's thread (a lane's ring can be megabytes).
    grave: Mutex<Vec<Arc<Shared>>>,
    /// The consumer's copy of `lanes` and the change it was copied at: the callback
    /// plays its copy and copies again only when the list changed and is free (a lane
    /// being made or let go never holds a sound card's callback up).
    cb_lanes: Mutex<(u64, Vec<Arc<Shared>>)>,
    /// Its adapting lanes' common target.
    sync: Arc<SyncGroup>,
    /// The largest block the device has asked for in the last 10–20 s, in frames (a
    /// device that moves to a smaller period is followed: the largest ever kept the
    /// target too high for good).
    block: Arc<AtomicU32>,
    /// The largest in this 10 s window, and when the window started (ms).
    block_window: AtomicU32,
    window_at: AtomicU64,
    /// How late its callbacks run.
    card: Arc<CardLate>,
    frames_out: AtomicU64,
    errors: Arc<AtomicU64>,
    dev_ch: usize,
    dev_rate: u32,
    name: String,
    /// When the last block was taken ([`crate::ptp::mono_ns`]), and how long after its
    /// callback a block is heard (the device's buffer), ns: when a lane's next sample
    /// plays, for playing by time.
    cb_mono: Arc<AtomicI64>,
    out_delay_ns: Arc<AtomicI64>,
    /// Lanes may pass their samples through unresampled (`IDN_LANE_THROUGH`; on by
    /// default, `off` turns it off).
    through: bool,
    /// Lanes count the sound a source has made between its blocks into the level they
    /// read (`IDN_LANE_BETWEEN`; on by default, `off` reads the ring alone). (Off in this
    /// crate's tests, which push and take blocks as fast as they can, not by a clock; the
    /// tests of the rule turn it on.)
    between: bool,
    /// The consumer takes its blocks on the site clock ([`Mixer::set_site_paced`]).
    site_paced: Arc<AtomicBool>,
}

/// A lane's sound waiting to play: device-rate frames of `cols.len()` samples, column `k`
/// for the device's channel `cols[k]`. A routed lane's columns are the channels its routes
/// have fed (only added to: a route taken away leaves silence in its column), not the whole
/// device's: 16 stereo sources on a 32-channel desk kept, and summed, 32 channels each.
/// Any other lane's are all of the device's, in order.
struct Ring {
    data: VecDeque<f32>,
    /// Frames it has room for whatever its columns: growing copies all it holds, with the
    /// ring locked.
    room: usize,
    cols: Vec<usize>,
    /// Frames the pushing side cut from the front, silence it put in front (frames), and
    /// its other changes of where frames are (a quiet stretch cut or padded, a start's),
    /// all counted up: the callback's copy (see [`Spare`]) knows by them where the frames
    /// it played already are. Changes in place (fades, columns added) move nothing.
    cut: u64,
    padded: u64,
    moved: u64,
}

impl std::ops::Deref for Ring {
    type Target = VecDeque<f32>;
    fn deref(&self) -> &VecDeque<f32> {
        &self.data
    }
}

impl std::ops::DerefMut for Ring {
    fn deref_mut(&mut self) -> &mut VecDeque<f32> {
        &mut self.data
    }
}

impl Ring {
    /// Room for `capacity` samples, and for a tenth as many frames of any width.
    fn new(capacity: usize) -> Ring {
        Ring {
            data: VecDeque::with_capacity(capacity),
            room: capacity / 10,
            cols: Vec::new(),
            cut: 0,
            padded: 0,
            moved: 0,
        }
    }

    /// Samples a frame (at least 1).
    fn width(&self) -> usize {
        self.cols.len().max(1)
    }

    /// Columns for the channels of `chans` it hasn't, silent in what waits already.
    fn add_cols(&mut self, chans: &[usize]) {
        let new: Vec<usize> = chans
            .iter()
            .copied()
            .filter(|c| !self.cols.contains(c))
            .collect();
        if new.is_empty() {
            return;
        }
        // (With no columns yet, what waits is silence a sample a frame: kept as as many
        // silent frames, so the lane's level doesn't drop when its first route comes.)
        let w = self.cols.len();
        let frames = self.data.len() / w.max(1);
        // (Its room kept: made only as large as what waits, it was lost at a lane's first
        // block and grown again step by step, the callback kept out meanwhile.)
        let room = frames.max(self.room) * (w + new.len());
        let mut data = VecDeque::with_capacity(room.max(self.data.capacity()));
        for f in 0..frames {
            data.extend(self.data.range(f * w..(f + 1) * w).copied());
            data.extend(std::iter::repeat_n(0.0, new.len()));
        }
        self.data = data;
        self.cols.extend(new);
    }
}

/// The consumer's own copy of what a lane plays next (taken only by the consumer's
/// callback, so never waited for). The ring's lock is also the pushing side's, held
/// through its level keeping; a callback finding it held plays this copy instead of
/// waiting (a pushing thread preempted with the lock held kept a sound card waiting),
/// and what it played comes off the ring's front the next time. With the copy short of a
/// block it looks again for a moment, no longer ([`Patience`]); then it plays what the
/// copy has, is silent until the ring is free, and goes on where it was.
#[derive(Default)]
struct Spare {
    /// Frames as the ring held them (its columns, `cols`), copied after the last block
    /// taken with the ring locked: the next two blocks'.
    data: Vec<f32>,
    cols: Vec<usize>,
    frames: usize,
    /// Frames of `data` played while the ring was held: still at the ring's front, to
    /// come off it when the callback next has it, less what the pushing side cut from
    /// the front meanwhile (gone already).
    owed: usize,
    /// The ring's `cut`, `padded` and `moved` when copied.
    cut_at: u64,
    padded_at: u64,
    moved_at: u64,
    /// The last frame played, by column: a ring that runs dry just as a block ends has
    /// nothing left to fade, and the next block ramps these down instead of a step.
    played_last: Vec<f32>,
    /// Its sound broke off (the ring held, the copy used up): it fades in when it goes on.
    broke_off: bool,
}

impl Spare {
    /// Adds the copy's next frames to `mix`, `want` at most, the ring being held; gives how
    /// many it had. Short of `want`, what it has fades out as a ring run dry does (with
    /// nothing left, what played last ramps down), and the rest is silence.
    fn play(&mut self, mix: &mut Mix<'_>, want: usize, dev_ch: usize, dev_rate: u32) -> usize {
        let w = self.cols.len().max(1);
        let at = self.owed;
        let have = self.frames.saturating_sub(at).min(want);
        let short = have < want;
        if have > 0 {
            let part = &self.data[at * w..(at + have) * w];
            let fade = if short { have.min(FADE_FRAMES) } else { 0 };
            add_frames(mix, part, &[], &self.cols, dev_ch, have, fade);
            self.played_last.clear();
            if short {
                self.broke_off = true;
            } else {
                self.played_last.extend_from_slice(&part[(have - 1) * w..]);
            }
            self.owed += have;
        } else if !self.played_last.is_empty() {
            ramp_out(mix, &self.played_last, &self.cols, dev_ch, want, dev_rate);
            self.played_last.clear();
            self.broke_off = true;
        }
        have
    }
}

/// How long one callback looks again, over all its lanes, for rings the pushing side
/// holds while a lane's copy is short of the block: a tenth of the block's length, 0.2 ms
/// at most. The pushing side holds a ring for some tens of microseconds per block, and a
/// lane that holds under two device blocks has less than one left to copy after each
/// callback: with no second look, every such meeting was a millisecond or two of
/// silence in a lane with sound in its ring (a dip every half minute on a lane at a
/// tunnel's smallest latency, more of them while routes changed). A pushing thread put
/// aside with the ring held costs a callback this much and no more.
struct Patience {
    left_ns: i64,
}

impl Patience {
    fn of_block(frames: usize, dev_rate: u32) -> Patience {
        let block_ns = frames as i64 * 1_000_000_000 / i64::from(dev_rate.max(1));
        Patience {
            left_ns: (block_ns / 10).min(200_000),
        }
    }

    /// `ring` once the pushing side lets it go, if that is within what is left to wait.
    fn wait_for<'a>(&mut self, ring: &'a Mutex<Ring>) -> Option<MutexGuard<'a, Ring>> {
        if self.left_ns <= 0 {
            return None;
        }
        let from = crate::ptp::mono_ns();
        loop {
            std::hint::spin_loop();
            let got = ring.try_lock_ok();
            let waited = (crate::ptp::mono_ns() - from).max(0);
            if got.is_some() || waited >= self.left_ns {
                self.left_ns -= waited.min(self.left_ns);
                return got;
            }
        }
    }
}

/// The fade where a lane's sound breaks off, and where it goes on after the ring was held:
/// 2 ms at 48 kHz, in frames.
const FADE_FRAMES: usize = 96;

/// One lane: a source's buffer, played into the device's mix.
struct Shared {
    /// Device-rate samples waiting to play, a frame of the ring's columns at a time.
    ring: Mutex<Ring>,
    /// The consumer's copy of the next two blocks (see [`Spare`]).
    spare: Mutex<Spare>,
    /// Playing (the buffer reached its target); cleared by an underrun to refill first.
    ready: AtomicBool,
    /// Frames per channel left in the ring after each callback took its block (with what
    /// the source has made since its last block: [`between::counted`]), summed, and the
    /// number of callbacks: the mean fill over the servo's interval.
    fill_sum: AtomicU64,
    fill_n: AtomicU64,
    /// The device's (shared by the lanes).
    block: Arc<AtomicU32>,
    card: Arc<CardLate>,
    underruns: AtomicU64,
    /// Of those, once the source came back: the times it had paused (stopped,
    /// restarted), not the path's fault, and the others, the stats' underruns (counted
    /// when the sound resumes, as only then is it known which it was: subtracting the
    /// pauses from all, a restart showed as an underrun until the source was back).
    pauses: AtomicU64,
    jitter_underruns: AtomicU64,
    /// See [`LaneStats::held_silent`].
    held_silent: AtomicU64,
    errors: Arc<AtomicU64>,
    dev_ch: usize,
    dev_rate: u32,
    /// The mixer's (see [`Mixer`]).
    cb_mono: Arc<AtomicI64>,
    out_delay_ns: Arc<AtomicI64>,
    /// `cb_mono` as the callback last came to this lane, playing or not (0: never): older
    /// than `cb_mono`, the callback under way has yet to come to it.
    looked_mono: AtomicI64,
    through: bool,
    /// The mixer's: the sound the source has made between its blocks is counted into the
    /// level ([`between`]). When the sound pushed so far was made
    /// ([`crate::ptp::mono_ns`]) and a source block's length in device frames (0: none
    /// pushed yet, nothing counted).
    between: bool,
    made_mono: AtomicI64,
    made_block: AtomicU32,
    /// The mixer's: its consumer takes blocks on the site clock.
    site_paced: Arc<AtomicBool>,
    /// Its [`Lane`] dropped: what was left of its sound fades out and plays, then the
    /// mixer lets it go.
    ending: AtomicBool,
    /// Adapting: its mixer's lanes' common target, and its identity there.
    sync: Arc<SyncGroup>,
    sync_id: usize,
    /// Before it plays: the level it will start at (ns of sound: the prime level) and when
    /// its last block came ([`crate::ptp::mono_ns`]), so a sample pushed now is said to be
    /// heard when it will be, not as soon as the little it holds yet.
    start_ns: AtomicI64,
    pushed_mono: AtomicI64,
    /// What it cost so far (see [`CostMeter`]).
    cost: CostMeter,
}

/// One source on a [`Mixer`], from [`Mixer::lane`]: its own buffer and drift servo, its
/// channels placed by a map and summed with the other lanes'. Removed when dropped.
pub struct Lane {
    shared: Arc<Shared>,
    device: Arc<Mixer>,
    /// The consumer's name ([`LaneStats::device`]). Not in `stats`, where it is empty: each
    /// push takes that lock, and a status copied the name with it held.
    name: String,
    cfg: Mutex<LaneConfig>,
    /// The configuration it was made with (what it goes back to when no latency is set
    /// for its receiver).
    own: LaneConfig,
    inner: Mutex<Inner>,
    stats: Mutex<LaneStats>,
}

/// The pushing side's state.
struct Inner {
    rate: Option<(u32, u16, Rate)>,
    servo: Servo,
    last: Option<Instant>,
    /// The servo waits until then after a refill, an underrun or a drop; in that time
    /// the buffer is trimmed to its target rather than bled by the servo.
    hold_until: Option<Instant>,
    underruns_seen: u64,
    /// When the servo last ran: it runs once a second on the mean fill.
    servo_at: Option<Instant>,
    /// When the ring was last trimmed (recovery trims are spaced out).
    last_trim: Option<Instant>,
    /// While recovering: recent (time, fill) readings, to tell a burst still arriving
    /// (the fill keeps growing) from one that is over (steady, and cut once).
    growth: Vec<(Instant, f64)>,
    /// The channel count of the last block.
    channels_seen: usize,
    /// Added to the target after underruns (the path's jitter is more than the target
    /// covers), and when it last changed.
    margin_ms: f64,
    margin_at: Option<Instant>,
    /// 1 ms above the margin the last underrun happened at: the give-back stops there.
    margin_floor: f64,
    /// Playing by time: the last block came with a site time on our grandmaster.
    timed: bool,
    /// And its sender said its blocks were cut by that clock (`paced="site"`).
    paced: bool,
    /// By time, not started: since when every block has come older than the target can
    /// play (the source's sound is that old when it gets here), and the least of those
    /// ages past the target, ms.
    too_old: Option<(Instant, f64, Instant)>,
    /// Adapting, by time: the target the source's age needs (`too_old`); adapting never
    /// goes back under it (it would run dry and start over, every time it settled).
    age_floor: f64,
    /// By time: the least age of a block's first sample when it came (its site time),
    /// ms, in these 10 s and the 10 s before, when these began, and the age counted in
    /// the target (not a number: none yet).
    block_age: Option<(Instant, f64, f64, f64)>,
    /// Not playing yet: the least age of a block's first sample so far, ms
    /// ([`LaneConfig::cover_start`]).
    start_age_ms: Option<f64>,
    /// Adapting, by time: the device's output delay as counted in the target, ms (held
    /// while what the device says moves by less than 1 ms).
    out_delay_ms: f64,
    /// By time: how late the next sample plays against its time + latency, ns, summed
    /// since the servo last ran, and the count.
    late_sum: f64,
    late_n: u32,
    /// By time: the drift learned from the lateness's slope, the correction applied, and
    /// the last second's mean lateness and when, ms (less what the target's gradual move
    /// made of it, [`Ramp::slid`]), with the correction in force in that second.
    drift_ppm: f64,
    applied_ppm: f64,
    prev_late: Option<(Instant, f64, f64)>,
    /// By time: the mapping the last block was timed by, which tells that it has stepped.
    map: Option<Mapping>,
    /// A fresh start (the first sound, or after the source paused): its level is
    /// measured once the start has settled and set right once, at a quiet moment.
    starting: bool,
    /// That correction while it waits for a quiet moment: ms to cut (positive) or to
    /// add as silence (negative), and since when.
    relevel: Option<(f64, Instant)>,
    /// The re-level (by its `since`) whose look for a quiet moment found none on the last
    /// push: this one need only look at what came since.
    quiet_looked: Option<Instant>,
    /// The resampled block's buffer, kept between pushes.
    fresh_buf: Vec<f32>,
    /// The block's channels mapped onto the device's, kept between pushes (no buffers
    /// allocated per block).
    mapped: Vec<Vec<f32>>,
    /// The push's lists of channels and columns, kept between pushes.
    scratch: PushScratch,
    /// A lower latency was asked for: its surplus is cut at once.
    cut_asked: bool,
    /// Whether the samples may pass through, and holding them while they do.
    watch: Watch,
    /// A fade-in longer than the ring held when it began: (frames faded, its length),
    /// the rest for the frames that come next.
    fade_left: Option<(usize, usize)>,
    /// Ms of its source heard before it first played, and whether it has: a new lane
    /// hears [`NEW_LANE_MS`] before its first start.
    heard_ms: f64,
    ever_ready: bool,
    /// Before it first plays: when its first block came (and its length, ms), and how many
    /// have come. A source whose sound comes as fast as it plays (evenly, in real time)
    /// starts at once, not [`NEW_LANE_MS`] later.
    heard_from: Option<(Instant, f64)>,
    /// It played before and its source paused and came back (its level is then set right
    /// at the usual 2 ms, not with a first start's allowance).
    restarted: bool,
    heard_n: u32,
    /// Adapting (R.30): the arrivals' lateness, the target it holds, when that last
    /// changed and when the last underrun was.
    jitter: super::jitter::Jitter,
    auto_ms: f64,
    auto_at: Option<Instant>,
    underrun_at: Option<Instant>,
    /// The target the last underrun raised it to: not brought back below it for
    /// [`ADAPT_MEMORY`], doubled for each time in `underran_n`. From the path's underruns
    /// only, not a stall's ([`ADAPT_SHORT_MAX_MS`]): `kept_at` is when the last of those
    /// was.
    raised_ms: f64,
    kept_at: Option<Instant>,
    /// Where it last ran dry after a calm time, when, and how many times running it has
    /// run dry there again: for [`ADAPT_FLOOR`] (doubled for each of those times) it
    /// comes down to 1 ms above it at the lowest.
    dry: Option<(f64, Instant, u32)>,
    /// What the path needed over [`LaneConfig::fall_after_s`]: the way down's floor.
    needed: needed::Needed,
    /// When the sound pushed so far was made, for the level the callbacks read.
    made: between::Made,
    /// When it last ran dry short by more than [`ADAPT_SHORT_MAX_MS`] but no more than
    /// [`ADAPT_STALL_MS`]: once is a stall, again within [`ADAPT_MEMORY`] is the path.
    spike_at: Option<Instant>,
    /// How many times running it ran dry again soon after the last (0 to
    /// [`ADAPT_REPEATS`]): each doubles the raise and the time it is held for.
    underran_n: u32,
    /// When the source last started or came back after a pause: its first seconds come
    /// in a rush (a backlog), not as the path's jitter.
    resumed_at: Option<Instant>,
    /// Whether the target has come from the path (a rise to what was measured, an
    /// underrun, a fall to the measured need): until then the target is the start guess,
    /// the lane's own, not published to its sync group.
    measured: bool,
    /// The first settling's start guess and when: an underrun soon after it goes back
    /// there at once (the path needed more than its first seconds showed; growing a
    /// little at a time from the settled level was a burst of underruns, a lab check).
    settled_from: Option<(f64, Instant)>,
    /// When this lane last published to its sync group, and what.
    published: (Option<Instant>, f64),
    /// What the group's other lanes need by their measured paths, as last heard
    /// ([`sync_group::Said::others_ms`]): what this lane's start guess, a first late
    /// moment or an early underrun doesn't raise them above.
    others_ms: Option<f64>,
    /// The target the mixer's adapting lanes hold together (at least `auto_ms`).
    group_ms: f64,
    /// The target as played, a small step down moved in gradually.
    ramp: Ramp,
    /// The cost's smoothed figures ([`LaneCost::push_us_per_s`]).
    cost_window: CostWindow,
    /// By time, at a delay others move: what its card needs of it.
    card_need: card_need::CardNeed,
}

/// Adapting: the need is the latest arrival of this many seconds (against the earliest
/// before it), with a fifth more and half a millisecond; a rise is taken from the last
/// `ADAPT_RISE_S` already. (Shorter in tests.)
#[cfg(not(test))]
const ADAPT_WINDOW_S: u64 = 30;
#[cfg(test)]
const ADAPT_WINDOW_S: u64 = 3;
#[cfg(not(test))]
const ADAPT_RISE_S: u64 = 3;
#[cfg(test)]
const ADAPT_RISE_S: u64 = 1;
/// Adapting: [`LaneConfig::fall_after_s`]'s default. (Off in this crate's tests, which
/// watch a latency come down in seconds; the tests of the rule set it.)
#[cfg(not(test))]
const ADAPT_FALL_S: u32 = 900;
#[cfg(test)]
const ADAPT_FALL_S: u32 = 0;
/// Adapting: the target comes down 1 ms at a time, at most this often, after this long
/// without an underrun or a rise.
#[cfg(not(test))]
const ADAPT_STEP: Duration = Duration::from_secs(5);
#[cfg(test)]
const ADAPT_STEP: Duration = Duration::from_millis(300);
#[cfg(not(test))]
const ADAPT_CALM: Duration = Duration::from_secs(30);
#[cfg(test)]
const ADAPT_CALM: Duration = Duration::from_secs(2);
/// Adapting, further than this above the need, ms: it comes down up to [`RAMP_FAST`] times
/// as often, as fast as the ramp then follows. (One stall raised a target by 130 ms, and
/// at 1 ms every 5 s it took 12 minutes to come back.)
const ADAPT_FAR_MS: f64 = 10.0;
/// Adapting: how long the target an underrun raised is held (a path calm but for a spike a
/// minute otherwise came back down and underran again each minute; a spike larger than
/// [`ADAPT_SHORT_MAX_MS`] is held from its second time within this long).
#[cfg(not(test))]
const ADAPT_MEMORY: Duration = Duration::from_secs(600);
#[cfg(test)]
const ADAPT_MEMORY: Duration = Duration::from_secs(4);
/// Adapting: underruns in a row grow the target at most this often (inside the hold that
/// follows each, too: underruns under 2 s apart otherwise never grew it).
const ADAPT_UNDERRUN_STEP: Duration = Duration::from_millis(500);
/// Adapting: the most times an underrun's raise and its hold are doubled (2: 8 ms and 40
/// minutes).
const ADAPT_REPEATS: u32 = 2;
/// Adapting: the largest shortfall an underrun makes good at once, ms. A larger one is a
/// stall: a little more latency wouldn't have covered it, and it grows by its step alone.
/// It says nothing of what the path needs either, so it is not remembered: neither the
/// level nor the count. (Remembered, a lane stalled while it still came down from its
/// start guess held that guess for 40 minutes.)
const ADAPT_SHORT_MAX_MS: f64 = 8.0;
/// Adapting: a shortfall up to this, ms, that comes again within [`ADAPT_MEMORY`] is the
/// path's after all (a block 15 ms late once a minute): made good in full and remembered
/// from its second time. (Taken for a stall each time, such a lane ran dry every minute
/// for good.) A larger one is a stall however often it comes: the size of a step in the
/// arrivals.
const ADAPT_STALL_MS: f64 = 20.0;
/// Adapting: how long the level it ran dry at is kept as too low, after the hold of
/// [`ADAPT_MEMORY`]. (Forgotten with the hold, a lane whose measured need was 1 ms under
/// what its machine holds came back down to it and ran dry there every quarter of an
/// hour.)
const ADAPT_FLOOR: Duration = Duration::from_secs(ADAPT_MEMORY.as_secs() * 6);

/// How much of its source a new lane hears before it first plays (what is older than its
/// start needs goes unheard): a route's first blocks come unevenly (a few, then a gap of
/// a few ms), and a lane started on them ran dry at once and started again (3 ms
/// of sound, 5 ms of silence, a click). Not for a source whose first blocks come evenly
/// (an application pushing in real time): it starts at once, every sample heard.
const NEW_LANE_MS: f64 = 40.0;

/// A level to set right in a quiet moment: ms to cut (positive) or to add as silence
/// (negative), and since when.
type Relevel = Option<(f64, Instant)>;

impl Mixer {
    /// A mixer for a consumer taking `channels` channels at `rate`; `name` names the
    /// consumer in the lanes' stats.
    pub fn new(rate: u32, channels: u16, name: &str) -> Arc<Mixer> {
        Arc::new(Mixer {
            lanes: Mutex::new(Vec::new()),
            lanes_gen: AtomicU64::new(0),
            grave: Mutex::new(Vec::with_capacity(16)),
            cb_lanes: Mutex::new((u64::MAX, Vec::with_capacity(64))),
            sync: Arc::default(),
            block: Arc::new(AtomicU32::new(0)),
            block_window: AtomicU32::new(0),
            window_at: AtomicU64::new(0),
            card: Arc::default(),
            frames_out: AtomicU64::new(0),
            errors: Arc::new(AtomicU64::new(0)),
            dev_ch: channels.max(1) as usize,
            dev_rate: rate,
            name: name.to_owned(),
            cb_mono: Arc::new(AtomicI64::new(0)),
            out_delay_ns: Arc::new(AtomicI64::new(0)),
            through: idn_common::switches::on("IDN_LANE_THROUGH"),
            between: !cfg!(test) && idn_common::switches::on("IDN_LANE_BETWEEN"),
            site_paced: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Whether the consumer takes its blocks on the site clock (its pacer follows site
    /// time; a network device's media clock): a lane by time whose source says it was
    /// paced by it too (`paced="site"`, [`Lane::push_timed_paced`]) may then pass its
    /// samples through at once, still proving it (spec/extensions/idn-clock.md §C.4).
    /// Cheap: call it with every block.
    pub fn set_site_paced(&self, on: bool) {
        self.site_paced.store(on, Ordering::Relaxed);
    }

    /// What its adapting lanes need together (the largest of their needs, ms; the
    /// site's floor left out): `None` while none adapts. A receiver reports it to the
    /// site, which keeps receivers of the same transmitters in line (idn-routing.md
    /// §A.14).
    pub fn need_ms(&self) -> Option<f64> {
        self.sync.need(Instant::now())
    }

    /// The least its adapting lanes hold, ms, as the site sets it for the receiver's sync
    /// group (other receivers of the same transmitters, on other machines); `None`:
    /// none.
    pub fn set_floor_ms(&self, floor: Option<f64>) {
        let v = floor.filter(|f| *f > 0.0).unwrap_or(0.0);
        self.sync.floor.store(v.to_bits(), Ordering::Relaxed);
    }

    /// How long after its callback a block is heard (the device's buffer and output
    /// latency), when the consumer knows (a sound card's callback timestamps): lanes
    /// playing by time count it in.
    pub fn set_output_delay(&self, delay: Duration) {
        self.out_delay_ns
            .store(delay.as_nanos() as i64, Ordering::Relaxed);
    }

    /// How long after its callback a block is heard, as the consumer last said
    /// ([`set_output_delay`](Self::set_output_delay)); zero until it does.
    pub fn output_delay(&self) -> Duration {
        Duration::from_nanos(self.out_delay_ns.load(Ordering::Relaxed).max(0) as u64)
    }

    /// How long until the consumer takes its next block: a block's length after the last
    /// was taken, less the time since (zero before the first, or when it is late).
    fn until_next_take(&self) -> Duration {
        let at = self.cb_mono.load(Ordering::Relaxed);
        if at == 0 {
            return Duration::ZERO;
        }
        let block_ns =
            self.block.load(Ordering::Relaxed) as i64 * 1_000_000_000 / self.dev_rate.max(1) as i64;
        let since = crate::ptp::mono_ns() - at;
        Duration::from_nanos((block_ns - since).clamp(0, block_ns) as u64)
    }

    /// A new lane on this mixer.
    pub fn lane(self: &Arc<Self>, cfg: &LaneConfig) -> Lane {
        Lane::new(self, cfg, self.name.clone())
    }

    /// The consumer's channel count.
    pub fn channels(&self) -> u16 {
        self.dev_ch as u16
    }

    /// The consumer's clock as its pulls show it: frames taken before the last pull, when
    /// that pull came ([`crate::ptp::mono_ns`]), and the consumer's nominal rate. A sound
    /// card's crystal, for a desk that follows its card (roadmap R.26). `None` before the
    /// first pull.
    pub fn clock(&self) -> Option<(u64, i64, u32)> {
        // The time is stored before the count grows: read the time on both sides, so a
        // pull in between is seen and read again.
        for _ in 0..4 {
            let at = self.cb_mono.load(Ordering::Acquire);
            let frames = self.frames_out.load(Ordering::Acquire);
            if at != 0 && self.cb_mono.load(Ordering::Acquire) == at {
                return Some((frames, at, self.dev_rate));
            }
        }
        None
    }

    /// The consumer's rate.
    pub fn rate(&self) -> u32 {
        self.dev_rate
    }

    /// The consumer's errors counted so far ([`note_error`](Self::note_error)).
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    /// Counts an error of the consumer's (a device error), shown in the lanes' stats.
    pub fn note_error(&self) {
        self.errors.fetch_add(1, Ordering::Relaxed);
    }
}

impl Lane {
    fn new(device: &Arc<Mixer>, cfg: &LaneConfig, name: String) -> Lane {
        let shared = Arc::new(Shared {
            // A quarter of a second to start with (it grows if it must): a second of 64
            // channels was 12 MB per lane, committed memory on Windows. (Of any width,
            // 50 ms.)
            ring: Mutex::new(Ring::new(device.dev_rate as usize / 4 * 2)),
            // Room for two blocks of up to 512 frames of every channel (a routed lane has
            // fewer: more) made here, not on the callback.
            spare: Mutex::new(Spare {
                data: Vec::with_capacity(1024 * device.dev_ch),
                cols: Vec::with_capacity(device.dev_ch),
                played_last: Vec::with_capacity(device.dev_ch),
                ..Spare::default()
            }),
            ready: AtomicBool::new(false),
            fill_sum: AtomicU64::new(0),
            fill_n: AtomicU64::new(0),
            block: device.block.clone(),
            card: device.card.clone(),
            underruns: AtomicU64::new(0),
            pauses: AtomicU64::new(0),
            jitter_underruns: AtomicU64::new(0),
            held_silent: AtomicU64::new(0),
            errors: device.errors.clone(),
            dev_ch: device.dev_ch,
            dev_rate: device.dev_rate,
            cb_mono: device.cb_mono.clone(),
            out_delay_ns: device.out_delay_ns.clone(),
            looked_mono: AtomicI64::new(0),
            through: device.through,
            between: device.between,
            made_mono: AtomicI64::new(0),
            made_block: AtomicU32::new(0),
            site_paced: device.site_paced.clone(),
            ending: AtomicBool::new(false),
            sync: device.sync.clone(),
            sync_id: LANE_IDS.fetch_add(1, Ordering::Relaxed),
            start_ns: AtomicI64::new(0),
            pushed_mono: AtomicI64::new(0),
            cost: CostMeter::default(),
        });
        {
            let mut lanes = device.lanes.lock_ok();
            lanes.push(shared.clone());
            device.lanes_gen.fetch_add(1, Ordering::Release);
            let mut grave = device.grave.lock_ok();
            grave.clear();
            grave.reserve(lanes.len());
        }
        Lane {
            shared,
            device: device.clone(),
            name,
            cfg: Mutex::new(cfg.clone()),
            own: cfg.clone(),
            inner: Mutex::new(Inner {
                rate: None,
                // Fed once a second with a mean: slower gains than the capture servo's.
                servo: Servo::with_gains(10.0, 0.08, 0.0, cfg.max_correction_ppm),
                last: None,
                hold_until: None,
                underruns_seen: 0,
                servo_at: None,
                last_trim: None,
                growth: Vec::new(),
                channels_seen: 0,
                margin_ms: 0.0,
                margin_at: None,
                margin_floor: 0.0,
                timed: false,
                paced: false,
                too_old: None,
                age_floor: 0.0,
                block_age: None,
                start_age_ms: None,
                out_delay_ms: 0.0,
                late_sum: 0.0,
                late_n: 0,
                drift_ppm: 0.0,
                applied_ppm: 0.0,
                prev_late: None,
                map: None,
                starting: false,
                relevel: None,
                quiet_looked: None,
                fresh_buf: Vec::new(),
                mapped: Vec::new(),
                scratch: PushScratch::default(),
                cut_asked: false,
                watch: Watch::new(),
                fade_left: None,
                heard_ms: 0.0,
                ever_ready: false,
                heard_from: None,
                restarted: false,
                heard_n: 0,
                jitter: Default::default(),
                auto_ms: cfg.latency_ms as f64,
                auto_at: None,
                underrun_at: None,
                raised_ms: 0.0,
                kept_at: None,
                dry: None,
                needed: Default::default(),
                made: Default::default(),
                spike_at: None,
                underran_n: 0,
                resumed_at: None,
                measured: false,
                settled_from: None,
                published: (None, 0.0),
                others_ms: None,
                group_ms: cfg.latency_ms as f64,
                ramp: Ramp::default(),
                cost_window: CostWindow::default(),
                card_need: Default::default(),
            }),
            stats: Mutex::new(LaneStats {
                device_rate: device.dev_rate,
                device_channels: device.dev_ch as u16,
                target_ms: cfg.latency_ms,
                adaptive: cfg.adaptive,
                ..Default::default()
            }),
        }
    }

    /// Queues a block of planar f32 sound: `map` says which device channel each of its
    /// channels plays on, as (index into `channels`, device channel); a channel may play
    /// on several, channels not in the map aren't played, and device channels beyond the
    /// device's are ignored. Never blocks for long.
    pub fn push<C: AsRef<[f32]>>(&self, sample_rate: u32, channels: &[C], map: &[(usize, u16)]) {
        self.push_inner(sample_rate, channels, Some(map));
    }

    /// Queues a block whose channels play one to one on the consumer's (a mono block on
    /// the first two): the one-source form.
    pub fn push_all<C: AsRef<[f32]>>(&self, sample_rate: u32, channels: &[C]) {
        self.push_inner(sample_rate, channels, None);
    }

    /// [`push`](Self::push) or [`push_all`](Self::push_all) (`map` `None`) for a block
    /// with a site time: `site_ns`, when its first sample was taken on this machine's
    /// grandmaster ([`site_time`]). While this machine's site clock is usable the lane
    /// plays it by time (spec/extensions/idn-clock.md §C.4): each sample at its time plus
    /// the latency, so receivers with the same latency play together and sources line up;
    /// otherwise by buffer level, as without one.
    pub fn push_timed<C: AsRef<[f32]>>(
        &self,
        sample_rate: u32,
        channels: &[C],
        map: Option<&[(usize, u16)]>,
        site_ns: Option<Ns>,
    ) {
        self.push_timed_paced(sample_rate, channels, map, site_ns, false);
    }

    /// [`push_timed`](Self::push_timed), `paced` saying the block's sender cut its blocks
    /// by the site clock (`paced="site"` in its clock mark: [`site_stamp`]). On a consumer
    /// paced by the site clock too ([`Mixer::set_site_paced`]), at the same rate, the
    /// lane then passes its samples through as soon as it plays steadily within a
    /// millisecond of its time, rather than after a measured calm; passing through is
    /// still proven as ever, and once it ended for drift only the calm decides again.
    pub fn push_timed_paced<C: AsRef<[f32]>>(
        &self,
        sample_rate: u32,
        channels: &[C],
        map: Option<&[(usize, u16)]>,
        site_ns: Option<Ns>,
        paced: bool,
    ) {
        // (The mapping alone: the whole status, strings and all, was copied for every
        // block.)
        let mapping = crate::node::clock::usable_mapping();
        let mut inner = self.inner.lock_ok();
        let at = site_ns.zip(mapping);
        inner.paced = paced && at.is_some();
        let cfg = PushCfg::within(&self.cfg.lock_ok(), &self.own);
        push_inner(
            &self.shared,
            &mut inner,
            &cfg,
            &self.stats,
            sample_rate,
            channels,
            map,
            at,
        );
    }

    fn push_inner<C: AsRef<[f32]>>(
        &self,
        sample_rate: u32,
        channels: &[C],
        map: Option<&[(usize, u16)]>,
    ) {
        let mut inner = self.inner.lock_ok();
        inner.paced = false;
        let cfg = PushCfg::within(&self.cfg.lock_ok(), &self.own);
        push_inner(
            &self.shared,
            &mut inner,
            &cfg,
            &self.stats,
            sample_rate,
            channels,
            map,
            None,
        );
    }

    /// The latency asked for now, in ms ([`LaneConfig::latency_ms`]).
    pub fn latency_ms(&self) -> u32 {
        self.cfg.lock_ok().latency_ms
    }

    /// [`stats`](Self::stats)' `target_ms` alone, nothing copied: a router's callback asks
    /// it of every lane each block.
    pub fn target_ms(&self) -> u32 {
        self.stats.lock_ok().target_ms
    }

    /// Follows the latency set for its receiver by the site (§A.12): `Some`, held at that
    /// (not adapted); `None`, the lane's own configuration again (adapting if it was
    /// made so, from where it is). Cheap when nothing changes: call it with every block.
    pub fn follow_site(&self, site_ms: Option<u32>) {
        match site_ms {
            Some(ms) => {
                let c = self.cfg.lock_ok();
                let same = !c.adaptive && c.latency_ms == ms;
                drop(c);
                if !same {
                    self.set_latency(ms);
                }
            }
            None => {
                let c = self.cfg.lock_ok().clone();
                if c.adaptive == self.own.adaptive
                    && (c.adaptive || c.latency_ms == self.own.latency_ms)
                {
                    return;
                }
                if self.own.adaptive {
                    // Adapting again from the latency it holds now (no jump), its
                    // measurements started afresh.
                    let now_ms = if c.adaptive { None } else { Some(c.latency_ms) };
                    {
                        let mut cfg = self.cfg.lock_ok();
                        *cfg = self.own.clone();
                    }
                    let mut inner = self.inner.lock_ok();
                    if let Some(ms) = now_ms {
                        inner.auto_ms = ms as f64;
                    }
                    inner.jitter.reset();
                    inner.auto_at = Some(Instant::now());
                    // (What it learnt of its underruns before is of another time too.)
                    inner.raised_ms = 0.0;
                    inner.kept_at = None;
                    inner.dry = None;
                    inner.needed.clear();
                    inner.spike_at = None;
                    inner.underran_n = 0;
                    self.stats.lock_ok().adaptive = true;
                } else {
                    self.set_latency(self.own.latency_ms);
                }
            }
        }
    }

    /// Holds `latency_ms`, changing to it ([`set_latency`](Self::set_latency)) only when it
    /// differs: for each block of a routed receiver whose latency the site may set
    /// (idn-routing.md §A.12).
    pub fn follow_latency(&self, latency_ms: u32) {
        if self.latency_ms() != latency_ms {
            self.set_latency(latency_ms);
        }
    }

    /// As [`follow_latency`](Self::follow_latency), for a latency that is a delay others
    /// move (a synced display's group): what underruns and the sound's age taught the lane
    /// stays, as its card is the same. (Cleared at each move, it dropped out again and again.)
    /// Where the delay is made to hold what the card needs, it takes the margin's place:
    /// [`cover_margin`](Self::cover_margin).
    pub fn follow_delay(&self, latency_ms: u32) {
        if self.latency_ms() != latency_ms {
            self.change_latency(latency_ms, true);
        }
    }

    /// Changes the latency while playing (an OBS source's low-latency box), without
    /// starting the source over: lower, the surplus is cut once (crossfaded); higher,
    /// silence goes in where the sound is quiet (by its fill), or the drift correction
    /// takes it up (by time). (Stopped to refill, the sound broke off mid-wave: a desk's
    /// target for a source on this machine grows with its blocks.)
    pub fn set_latency(&self, latency_ms: u32) {
        self.change_latency(latency_ms, false);
    }

    /// [`set_latency`](Self::set_latency), or with `keep`
    /// [`follow_delay`](Self::follow_delay).
    fn change_latency(&self, latency_ms: u32, keep: bool) {
        let (old, was_adaptive) = {
            let mut c = self.cfg.lock_ok();
            // Asked for: held as it is, not adapted.
            let was = (c.latency_ms, c.adaptive);
            c.adaptive = false;
            c.latency_ms = latency_ms;
            was
        };
        // An adapting lane held its group's target (with the site's floor), not only its
        // own: that is the level it leaves. (Read with `cfg` let go: the pushes take
        // `inner`, then `cfg`.)
        let old = if was_adaptive {
            let i = self.inner.lock_ok();
            i.group_ms.max(i.auto_ms).round() as u32 + self.own.extra_ms
        } else {
            old
        };
        {
            let mut st = self.stats.lock_ok();
            st.target_ms = latency_ms;
            st.adaptive = false;
        }
        let mut inner = self.inner.lock_ok();
        // A latency asked for starts without what underruns added to the old one (16 ms
        // of start-up margin made a site's 2 ms play at 18): it grows again
        // if this one can't be met.
        if !keep {
            inner.margin_ms = 0.0;
            inner.margin_floor = 0.0;
            inner.margin_at = None;
            // And without the age a source's sound had before (it was once kept for the
            // lane's life).
            inner.age_floor = 0.0;
            card_need::forget_margin(&mut inner);
        } else {
            card_need::delay_moved(&mut inner, old, latency_ms);
        }
        inner.too_old = None;
        if latency_ms > old {
            if !self.shared.ready.load(Ordering::Relaxed) {
                // Not playing yet: it starts at the new level.
            } else if inner.timed {
                // By time: the lateness check sees it early and the servo slews it in
                // (a step over 5 ms is put in at once, faded in, as a jump is).
                inner.prev_late = None;
            } else {
                // By its fill: the difference in silence, where the sound is quiet
                // (within 5 s, else at the front, faded).
                inner.relevel = Some((-f64::from(latency_ms - old), Instant::now()));
                inner.quiet_looked = None;
            }
        } else if latency_ms < old {
            inner.growth.clear();
            inner.cut_asked = true;
            if inner.timed {
                // By time: the lateness check cuts the surplus at its next look (within a
                // second), crossfaded; held off 2 s, it slewed at the servo's 1000 ppm
                // instead, a minute from 60 ms to 2.
                inner.hold_until = None;
                inner.prev_late = None;
            } else {
                // The surplus is cut once, crossfaded, as after a burst (recovering).
                inner.hold_until = Some(Instant::now() + Duration::from_secs(2));
            }
        }
    }

    /// Whether it plays: its buffer has filled to its level and hasn't run dry since. (Made
    /// just now it is silent until then, as while it refills; no lock is taken to look.)
    pub fn is_playing(&self) -> bool {
        self.shared.ready.load(Ordering::Relaxed)
    }

    /// The sound waiting in this lane (its buffer and what the resampler still holds),
    /// as time: the next sample taken is this much older than the end of the last block
    /// pushed. A consumer that knows that block's time knows its next sample's.
    pub fn queued(&self) -> Duration {
        let inner = self.inner.lock_ok();
        let ns_dev = 1e9 / self.shared.dev_rate.max(1) as f64;
        let mut ring = {
            let r = self.shared.ring.lock_ok();
            (r.len() / r.width()) as f64 * ns_dev
        };
        if !self.shared.ready.load(Ordering::Relaxed) {
            // Not playing yet: it starts at its prime level after its last block (silence
            // put before the sound makes up what it lacks), so that is when a sample pushed
            // now plays.
            let start = self.shared.start_ns.load(Ordering::Relaxed);
            let since = crate::ptp::mono_ns() - self.shared.pushed_mono.load(Ordering::Relaxed);
            if start > 0 {
                ring = ring.max((start - since.max(0)) as f64);
            }
        }
        let held = inner.rate.as_ref().map_or(0.0, |(sr, _, r)| {
            r.pending() as f64 * 1e9 / (*sr).max(1) as f64 + r.output_delay() as f64 * ns_dev
        });
        Duration::from_nanos((ring + held) as u64)
    }

    /// How long until a sample pushed now is heard: what the lane still holds
    /// ([`queued`](Self::queued)), the time until the device takes its next block (the
    /// block it took last is still playing out of its period), and the device's output
    /// delay (its buffer and latency, as its callback timestamps say:
    /// [`Mixer::output_delay`]). For lip-sync: picture `p` shows when the sound pushed
    /// with it is heard. (Without the time to the next block it read up to a device block
    /// low, by when in the device's period it was asked.)
    pub fn latency(&self) -> Duration {
        self.queued() + self.device.until_next_take() + self.device.output_delay()
    }

    /// When a sample pushed now will be heard ([`latency`](Self::latency) from now).
    pub fn heard_at(&self) -> Instant {
        Instant::now() + self.latency()
    }

    /// This lane's counters and drift correction. The lock each push takes is held for a
    /// copy of the numbers only.
    pub fn stats(&self) -> LaneStats {
        let mut s = self.stats.lock_ok().clone();
        s.device = self.name.clone();
        s.frames_out = self.device.frames_out.load(Ordering::Relaxed);
        s.pauses = self.shared.pauses.load(Ordering::Relaxed);
        s.underruns = self.shared.jitter_underruns.load(Ordering::Relaxed);
        s.held_silent = self.shared.held_silent.load(Ordering::Relaxed);
        s.errors = self.device.errors.load(Ordering::Relaxed);
        s.device_block = self.device.block.load(Ordering::Relaxed);
        let pushed = self.shared.pushed_mono.load(Ordering::Relaxed);
        s.source_stopped = pushed != 0 && crate::ptp::mono_ns() - pushed > 2_000_000_000;
        // (The totals from the lane's counters; the smoothed figures as the pushing side
        // last wrote them.)
        self.shared
            .cost
            .totals_into(&mut s.cost, self.shared.dev_rate);
        s
    }
}

impl Drop for Lane {
    /// Playing, what it holds fades out over up to 5 ms and plays (the rest goes): taken
    /// away at once, a desk's route removed stopped its sound dead. Up to a device block
    /// before the fade stays as it is: a callback that finds the ring held just now plays
    /// that much from its copy, whole (faded here, the sound went on from the middle of
    /// the fade: a step). The mixer lets it go once that has played.
    fn drop(&mut self) {
        let s = &self.shared;
        if s.ready.load(Ordering::Relaxed) {
            let mut ring = s.ring.lock_ok();
            let w = ring.width().max(1);
            let have = ring.len() / w;
            let n = have.min((s.dev_rate / 200) as usize);
            if n > 0 {
                let whole = (have - n).min(s.block.load(Ordering::Relaxed) as usize);
                ring.truncate((whole + n) * w);
                for j in 0..n {
                    let g = 1.0 - (j + 1) as f32 / n as f32;
                    let at = (whole + j) * w;
                    for v in ring.range_mut(at..at + w) {
                        *v *= g;
                    }
                }
                s.ending.store(true, Ordering::Relaxed);
                return;
            }
            // Playing with nothing left just now (a busy machine): the next callback
            // ramps down what played last, then the mixer lets it go. (Taken away at
            // once, its sound stopped dead.)
            s.ending.store(true, Ordering::Relaxed);
            return;
        }
        let mut lanes = self.device.lanes.lock_ok();
        lanes.retain(|l| !Arc::ptr_eq(l, &self.shared));
        self.device.lanes_gen.fetch_add(1, Ordering::Release);
        self.device.grave.lock_ok().clear();
    }
}

/// A received block's site time for [`Lane::push_timed`]: its timestamp (100 ns since
/// 1970, UTC) as site time, when its metadata says it was taken on the grandmaster this
/// machine follows (`<x_idn_clock gm>`, idn-clock.md §C.3); else `None`.
pub fn site_time(timestamp: i64, metadata: Option<&str>) -> Option<Ns> {
    site_stamp(timestamp, metadata).0
}

/// Whether a received block's sender cut its blocks by the site clock this machine
/// follows: its clock mark names our grandmaster and says `paced="site"`
/// (idn-clock.md §C.3). For [`Lane::push_timed_paced`].
pub fn site_paced(metadata: Option<&str>) -> bool {
    crate::node::clock::our_clock_mark(metadata) == Some(true)
}

/// [`site_time`] and [`site_paced`] in one look at the metadata (it may take an XML
/// parse, once a block): for [`Lane::push_timed_paced`].
pub fn site_stamp(timestamp: i64, metadata: Option<&str>) -> (Option<Ns>, bool) {
    match crate::node::clock::our_clock_mark(metadata) {
        Some(paced) => (
            Some(timestamp as Ns * 100 + crate::ptp::UTC_OFFSET_S as Ns * 1_000_000_000),
            paced,
        ),
        None => (None, false),
    }
}

/// Where the lanes' sound is summed: interleaved frames of the mixer's channels (a sound
/// card's buffer, AES67), or one buffer per channel (a consumer that works per channel:
/// the desk, idn-aoip), so it isn't interleaved here only to be split there.
enum Mix<'a> {
    Interleaved(&'a mut [f32]),
    Planar(&'a mut [Vec<f32>]),
}

impl Mix<'_> {
    fn frames(&self, dev_ch: usize) -> usize {
        match self {
            Mix::Interleaved(m) => m.len() / dev_ch.max(1),
            Mix::Planar(p) => p.iter().map(Vec::len).min().unwrap_or(0),
        }
    }

    fn silence(&mut self) {
        match self {
            Mix::Interleaved(m) => m.fill(0.0),
            Mix::Planar(p) => p.iter_mut().for_each(|c| c.fill(0.0)),
        }
    }

    /// Adds `v` to channel `c` of frame `f` (a channel the consumer hasn't: nothing).
    fn add(&mut self, f: usize, c: usize, dev_ch: usize, v: f32) {
        match self {
            Mix::Interleaved(m) => {
                if c < dev_ch
                    && let Some(d) = m.get_mut(f * dev_ch + c)
                {
                    *d += v;
                }
            }
            Mix::Planar(p) => {
                if let Some(d) = p.get_mut(c).and_then(|ch| ch.get_mut(f)) {
                    *d += v;
                }
            }
        }
    }
}

thread_local! {
    /// The moment the block this thread is making was due ([`block_due`]; 0: not said).
    static BLOCK_DUE: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// For a consumer that takes blocks from several mixers by a clock of its own (a
/// switcher's frame clock): the moment the block this thread is now making was due
/// ([`crate::ptp::mono_ns`]), counted by every [`Mixer::fill`] on this thread from here
/// on as the moment it was taken, until said again (`None`: the call's own moment, as a
/// card's callback). See [`Mixer::fill_planar_at`].
pub fn block_due(due: Option<i64>) {
    BLOCK_DUE.with(|d| d.set(due.unwrap_or(0)));
}

/// The moment this thread's block was due as [`block_due`] said it (`None`: not said).
pub fn block_due_said() -> Option<i64> {
    Some(BLOCK_DUE.with(std::cell::Cell::get)).filter(|&d| d > 0)
}

impl Mixer {
    /// The consumer's next block: `out` (interleaved, the mixer's channels) is filled with
    /// the lanes' sound, summed; silence where none plays. Call it at the consumer's pace
    /// (a sound card's callback, a timer at the consumer's rate).
    pub fn fill(&self, out: &mut [f32]) {
        self.fill_mix(Mix::Interleaved(out), None);
    }

    /// As [`fill`](Self::fill), into one buffer per channel (`out[c]`, each the block's
    /// length): for a consumer that works per channel, summed straight into its buffers.
    pub fn fill_planar(&self, out: &mut [Vec<f32>]) {
        self.fill_mix(Mix::Planar(out), None);
    }

    /// As [`fill_planar`](Self::fill_planar), for a consumer that takes its blocks by a
    /// clock of its own (a desk's block clock, not a card's callback): `due` is the
    /// moment this block was due ([`crate::ptp::mono_ns`]), not the moment the call came.
    /// The lanes by site time measure their lateness against it: measured against the
    /// call, every late start of the consumer's thread read as the sound's lateness
    /// moving (two desks on one machine and one site clock never
    /// stayed locked; a millisecond of scheduling read as a millisecond of drift).
    pub fn fill_planar_at(&self, out: &mut [Vec<f32>], due: i64) {
        self.fill_mix(Mix::Planar(out), Some(due));
    }

    fn fill_mix(&self, mut out: Mix<'_>, due: Option<i64>) {
        let frames = out.frames(self.dev_ch);
        let taken_at = due
            .filter(|&d| d > 0)
            .or_else(block_due_said)
            .unwrap_or_else(crate::ptp::mono_ns);
        self.cb_mono.store(taken_at, Ordering::Relaxed);
        // (By the moment it was due where the consumer says it: a late start of its thread
        // is not the sound's lateness there.)
        if frames > 0 {
            self.card.note(taken_at, frames, self.dev_rate);
        }
        self.frames_out.fetch_add(frames as u64, Ordering::Relaxed);
        let now_ms = (crate::ptp::mono_ns() / 1_000_000).max(0) as u64;
        let at = self.window_at.load(Ordering::Relaxed);
        if now_ms.saturating_sub(at) >= 10_000 {
            // A new window: the last one's largest and this block, the window before
            // that forgotten.
            let last = self.block_window.swap(frames as u32, Ordering::Relaxed);
            self.block.store(last.max(frames as u32), Ordering::Relaxed);
            self.window_at.store(now_ms, Ordering::Relaxed);
        } else {
            self.block_window
                .fetch_max(frames as u32, Ordering::Relaxed);
            self.block.fetch_max(frames as u32, Ordering::Relaxed);
        }
        out.silence();
        // (The consumer's alone: a second consumer would be a caller's mistake.)
        let mut cb = self.cb_lanes.lock_ok();
        if cb.0 != self.lanes_gen.load(Ordering::Acquire) {
            self.copy_lanes(&mut cb);
        }
        // Each lane's time ([`LaneCost`]): the clock read once before the lanes and once
        // after each that played, so one read more than the lanes, not two each. (A lane
        // not playing only looks at a flag; that look is counted to the next that plays.)
        let mut t = crate::ptp::mono_ns();
        let mut patience = Patience::of_block(frames, self.dev_rate);
        for lane in cb.1.iter() {
            if lane.take_into(&mut out, &mut patience) {
                let t1 = crate::ptp::mono_ns();
                lane.cost.pulled((t1 - t).max(0) as u64, frames as u64);
                t = t1;
            }
        }
        // Lanes dropped while playing, once what was left of them has played (when the
        // list and their rings are free: else at a later block).
        if cb.1.iter().any(|l| l.ending.load(Ordering::Relaxed))
            && let Some(mut lanes) = self.lanes.try_lock_ok()
        {
            let before = lanes.len();
            // (Run dry first: one whose last frames filled a block exactly, or that had
            // none left when it was dropped, ramps down in the block after.)
            lanes.retain(|l| {
                !l.ending.load(Ordering::Relaxed)
                    || l.ready.load(Ordering::Relaxed)
                    || l.ring.try_lock_ok().is_none_or(|r| !r.is_empty())
            });
            if lanes.len() != before {
                self.lanes_gen.fetch_add(1, Ordering::Release);
                drop(lanes);
                self.copy_lanes(&mut cb);
            }
        }
    }

    /// The callback's copy of the lane list made again, when the list is free (else at a
    /// later block): the lanes no longer on it handed to `grave`, to be freed elsewhere.
    fn copy_lanes(&self, cb: &mut (u64, Vec<Arc<Shared>>)) {
        let (Some(lanes), Some(mut grave)) = (self.lanes.try_lock_ok(), self.grave.try_lock_ok())
        else {
            return;
        };
        for l in cb.1.drain(..) {
            if !lanes.iter().any(|n| Arc::ptr_eq(n, &l)) {
                grave.push(l);
            }
        }
        cb.1.extend(lanes.iter().cloned());
        cb.0 = self.lanes_gen.load(Ordering::Acquire);
    }
}

impl Shared {
    /// Adds this lane's next block to `mix`: nothing when it isn't ready, and when it
    /// runs dry, what is left faded out. Never held up by the pushing side: with the ring
    /// held there, the blocks copied last time play (see [`Spare`]); without a whole one
    /// (the first block, the copy used up or short of the block) it looks again for as
    /// long as the callback's `patience` lasts, and is then silent for this block or its
    /// end and counts it, its sound kept for the next. (It waited without end then: a
    /// card's callback stood still for as long as a pushing thread put aside held the
    /// ring.) Gives whether it played (false when it isn't ready, or for an empty block):
    /// what its cost counts.
    fn take_into(&self, mix: &mut Mix<'_>, patience: &mut Patience) -> bool {
        // (Before `ready` is read: a lane started from here on plays in the next callback.)
        self.looked_mono
            .store(self.cb_mono.load(Ordering::Relaxed), Ordering::Relaxed);
        if !self.ready.load(Ordering::Relaxed) {
            return false;
        }
        let dev_ch = self.dev_ch.max(1);
        let want = mix.frames(dev_ch);
        if want == 0 {
            return false;
        }
        // (The consumer's alone.)
        let mut spare = self.spare.lock_ok();
        let ring = self.ring.try_lock_ok().or_else(|| {
            let short = spare.frames.saturating_sub(spare.owed) < want;
            if short {
                patience.wait_for(&self.ring)
            } else {
                None
            }
        });
        let Some(mut ring) = ring else {
            let played = spare.play(mix, want, dev_ch, self.dev_rate);
            if played < want {
                self.held_silent.fetch_add(1, Ordering::Relaxed);
            }
            return played > 0;
        };
        // What the last blocks played from the copy comes off the front: those frames,
        // less what the pushing side cut from the front meanwhile (gone already). Fades
        // and columns added meanwhile changed samples, not where frames are. After other
        // moves (rare: one landing in the very block the ring was held), only if the
        // front is still the copy, bit for bit.
        // Silence put in front since the last block (a latency raised, a clock's step): what
        // played last ramps down into it. (It stopped dead: a click, then the silence.)
        let padded = ring.padded != spare.padded_at;
        if spare.owed > 0 {
            let w = ring.width();
            let (cut, pad) = (ring.cut - spare.cut_at, ring.padded - spare.padded_at);
            let (from, frames) = if ring.moved != spare.moved_at || (cut > 0 && pad > 0) {
                (0, None)
            } else if pad > 0 {
                // Silence put in front of them: they come out from behind it (the silence
                // then plays after what was heard, as a delay should).
                (pad as usize, Some(spare.owed))
            } else {
                (0, Some(spare.owed.saturating_sub(cut as usize)))
            };
            let frames = frames.unwrap_or_else(|| {
                let n = spare.owed * spare.cols.len().max(1);
                let same = ring.cols == spare.cols
                    && ring.len() >= n
                    && ring
                        .iter()
                        .zip(&spare.data[..n])
                        .all(|(a, b)| a.to_bits() == b.to_bits());
                if same { spare.owed } else { 0 }
            });
            let have = ring.len() / w;
            let (a, b) = (from.min(have), (from + frames).min(have));
            ring.drain(a * w..b * w);
            spare.owed = 0;
        }
        let w = ring.width();
        let have = (ring.len() / w).min(want);
        let dry = have < want;
        // Dry: what is left fades out over its last 2 ms, the rest is silence, and the
        // buffer refills to its level before playing on.
        let fade = if dry { have.min(FADE_FRAMES) } else { 0 };
        // Going on after it broke off: faded in, not a step.
        if have > 0 && std::mem::take(&mut spare.broke_off) {
            let n = have.min(FADE_FRAMES);
            for f in 0..n {
                let g = (f + 1) as f32 / n as f32;
                for v in ring.range_mut(f * w..(f + 1) * w) {
                    *v *= g;
                }
            }
        }
        {
            let (a, b) = ring.as_slices();
            add_frames(mix, a, b, &ring.cols, dev_ch, have, fade);
        }
        // Run dry with nothing left: what played last ramps down over 1 ms (a sender
        // stopped just as a block ended stopped dead). Else the last frame kept.
        if (dry && have == 0 || padded) && spare.played_last.len() == w {
            let last = &spare.played_last;
            ramp_out(mix, last, &ring.cols, dev_ch, want, self.dev_rate);
        }
        if dry {
            spare.played_last.clear();
        } else if have > 0 {
            let at = (have - 1) * w;
            spare.played_last.clear();
            spare.played_last.extend(ring.range(at..at + w));
        }
        ring.drain(..have * w);
        if dry {
            self.ready.store(false, Ordering::Relaxed);
            self.underruns.fetch_add(1, Ordering::Relaxed);
        }
        // (With what the source has made of its next block by now: the level then moves
        // as the sound does, not by a block at each arrival.)
        let block = self.made_block.load(Ordering::Relaxed);
        let made = if block > 0 {
            let cb = self.cb_mono.load(Ordering::Relaxed);
            let at = self.made_mono.load(Ordering::Relaxed);
            between::counted(cb, at, block, self.dev_rate)
        } else {
            0
        };
        self.fill_sum
            .fetch_add((ring.len() / w) as u64 + made, Ordering::Relaxed);
        self.fill_n.fetch_add(1, Ordering::Relaxed);
        // The next two blocks (of the largest lately), copied for a callback that finds the
        // ring held (reused room: no allocation once it has grown to them).
        let sp = &mut *spare;
        let two = 2 * want.max(self.block.load(Ordering::Relaxed) as usize);
        sp.frames = if dry { 0 } else { (ring.len() / w).min(two) };
        (sp.cut_at, sp.padded_at, sp.moved_at) = (ring.cut, ring.padded, ring.moved);
        sp.cols.clone_from(&ring.cols);
        sp.data.clear();
        let (a, b) = ring.as_slices();
        let n = sp.frames * w;
        let na = a.len().min(n);
        sp.data.extend_from_slice(&a[..na]);
        sp.data.extend_from_slice(&b[..n - na]);
        true
    }

    /// The callback as a lone lane sees it (tests), its cost counted as the mixer's is.
    #[cfg(test)]
    fn fill(&self, data: &mut [f32]) {
        let frames = data.len() / self.dev_ch.max(1);
        self.block.fetch_max(frames as u32, Ordering::Relaxed);
        self.cb_mono.store(crate::ptp::mono_ns(), Ordering::Relaxed);
        data.fill(0.0);
        let t = crate::ptp::mono_ns();
        let mut patience = Patience::of_block(frames, self.dev_rate);
        if self.take_into(&mut Mix::Interleaved(data), &mut patience) {
            self.cost
                .pulled((crate::ptp::mono_ns() - t).max(0) as u64, frames as u64);
        }
    }
}

/// Ramps `last`, the last frame played (column `k` for the device's channel `cols[k]`),
/// down to silence over 1 ms, within a block of `want` frames.
fn ramp_out(
    mix: &mut Mix<'_>,
    last: &[f32],
    cols: &[usize],
    dev_ch: usize,
    want: usize,
    dev_rate: u32,
) {
    let n = want.min((dev_rate / 1000) as usize).max(1);
    for f in 0..n {
        let g = 1.0 - (f + 1) as f32 / n as f32;
        for (&v, &c) in last.iter().zip(cols) {
            mix.add(f, c, dev_ch, v * g);
        }
    }
}

/// Adds `have` frames of a lane (`a` then `b`, frames of `cols.len()` samples, column
/// `k` for the device's channel `cols[k]`) into `mix` (frames of `dev_ch`), the last
/// `fade` of them faded out.
fn add_frames(
    mix: &mut Mix<'_>,
    a: &[f32],
    b: &[f32],
    cols: &[usize],
    dev_ch: usize,
    have: usize,
    fade: usize,
) {
    let whole = cols.len() == dev_ch && cols.iter().enumerate().all(|(k, &c)| k == c);
    if let Mix::Interleaved(mix) = mix
        && fade == 0
        && whole
    {
        // The usual case for a lane of all the device's channels: added a slice at a
        // time (the ring's two halves), not a sample at a time.
        let n = have * dev_ch;
        let na = a.len().min(n);
        let (ma, mb) = mix[..n].split_at_mut(na);
        for (d, s) in ma.iter_mut().zip(&a[..na]) {
            *d += *s;
        }
        for (d, s) in mb.iter_mut().zip(&b[..n - na]) {
            *d += *s;
        }
        return;
    }
    let w = cols.len().max(1);
    // Per channel for a planar consumer, the split done as the sound is summed: each
    // column's run of samples into its channel, those faded out in a loop of their own.
    if let Mix::Planar(p) = mix {
        let still = have - fade.min(have);
        let add = |to: &mut [f32], from: &[f32], at: usize| {
            let whole = still.saturating_sub(at).min(to.len());
            let (plain, faded) = to.split_at_mut(whole);
            for (d, v) in plain.iter_mut().zip(from.iter().step_by(w)) {
                *d += *v;
            }
            let rest = from.iter().skip(whole * w).step_by(w);
            for (j, (d, v)) in faded.iter_mut().zip(rest).enumerate() {
                *d += *v * ((have - (at + whole + j)) as f32 / fade as f32);
            }
        };
        for (k, &c) in cols.iter().enumerate() {
            // (A channel the consumer hasn't: nothing.)
            let Some(ch) = p.get_mut(c) else {
                continue;
            };
            let n = have.min(ch.len());
            // The frames whose sample of this column is in `a`; `b` has the others' (a
            // frame may lie across both).
            let first = a.len().saturating_sub(k).div_ceil(w).min(n);
            let skip = (first * w + k).saturating_sub(a.len());
            let (in_a, in_b) = ch[..n].split_at_mut(first);
            add(in_a, a.get(k..).unwrap_or(&[]), 0);
            add(in_b, b.get(skip..).unwrap_or(&[]), first);
        }
        return;
    }
    // Each column into its channel (a routed lane's few).
    for f in 0..have {
        let g = if have - f <= fade {
            (have - f) as f32 / fade as f32
        } else {
            1.0
        };
        for (k, &c) in cols.iter().enumerate() {
            let i = f * w + k;
            let s = if i < a.len() {
                a[i]
            } else {
                b.get(i - a.len()).copied().unwrap_or(0.0)
            };
            mix.add(f, c, dev_ch, s * g);
        }
    }
}

mod between;
mod card_late;
mod card_need;
mod cost;
mod needed;
mod ramp;
mod sync_group;
mod watch;
use card_late::CardLate;
pub use cost::LaneCost;
use cost::{CostMeter, CostWindow};
use ramp::{RAMP_FAST, Ramp};
pub(crate) use sync_group::*;
use watch::*;

mod edits;
mod push;
mod routed;
mod servo;
use edits::*;
use push::*;
pub use routed::{Follow, RoutedLanes};
use servo::*;

#[cfg(test)]
mod tests;
