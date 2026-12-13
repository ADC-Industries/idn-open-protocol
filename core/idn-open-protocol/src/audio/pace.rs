//! When a block-paced program's blocks are due (roadmap R.26): it
//! follows a reference clock when it has one (the desk: its local sound card; the ASIO
//! driver: the desk's blocks arriving on this machine), else site time (PTP) when this
//! machine's clock is usable, else its own timer. So one clock runs the card, the desk and
//! the programs on the desk, and nothing between them drifts.
//!
//! A program may also be handed a named device to follow ([`Pacer::set_device`]; the desk:
//! an IDN audio transmitter it receives). The automatic choice never picks it: it is
//! followed while it runs when it is the source chosen by hand, else the automatic choice
//! stands in for it, as for the other sources.
//!
//! Each block `k` is due at a monotonic time ([`crate::ptp::mono_ns`]):
//! - **Reference** and **Device**: its frames against time, fitted over the last 30 s
//!   (least squares); the period is the block's length at its measured rate. A device's
//!   readings are its frames as they arrived ([`Arrivals`]), timed when each block arrived
//!   (not when it was handled) and counted by the sender's timecode: a block lost on the
//!   way, dropped from a full queue or not sent during a pause still counts (else it read
//!   as a slow clock), while a timeline that steps (a sender re-syncing its timecode to its
//!   system clock, or starting again) counts only the block that arrived. Each reading
//!   carries the network's jitter, which the 30 s fit averages out: a card's measured rate
//!   is used after 5 s of readings, a device's after 20 s (at its label's rate until then).
//!   A step in a reference's frames against time (a card's lost frames it didn't count, a
//!   sender's step its count didn't catch) would bias the fit for 30 s: three readings in
//!   a row that far from the fit (5 ms of frames for a card, 20 ms for a device; fewer
//!   are set aside as jitter), or a fit beyond ±1000 ppm after a good one, start the
//!   readings again from the step, and the last good rate from before it is held until
//!   they are measured again.
//! - **Site**: block `k` at site time `t₀ + k × block`, counted in frames of site time at
//!   the program's rate (exact integers), `t₀` a multiple of the block: programs on one
//!   site with the same block and rate share their block edges. Site time to monotonic by
//!   the clock's mapping; while none is heard, the last one heard. Site time stepping
//!   (back, or forward by more than 50 ms or 8 blocks) goes on from now ([`Pacer::stepped`]).
//! - **Own**: every block's length of this machine's clock, as before R.26.
//!
//! A change of source starts the new one from the block due now, never a jump.

use crate::ptp::{Mapping, mono_ns};
use idn_common::sync::LockOk as _;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// A reference clock as read: frames passed, when ([`mono_ns`]), and its nominal rate.
/// `None` before it ran.
pub type ClockRef = Arc<dyn Fn() -> Option<(u64, i64, u32)> + Send + Sync>;

/// A reference's readings kept for its rate: one a 100 ms, 30 s.
const CARD_SAMPLES: usize = 300;
/// A reference's rate is used once its readings span this long.
const CARD_SETTLE_NS: i64 = 5_000_000_000;
/// A device's rate is used once its readings span this long: its readings are arrivals
/// over the network, their jitter averaged out only over longer.
const DEVICE_SETTLE_NS: i64 = 20_000_000_000;
/// A card's reading this far from the fit of those before (its frames as time, ns) is a
/// step in its count (frames it lost and didn't count), not its rate.
const CARD_STEP_NS: i64 = 5_000_000;
/// As [`CARD_STEP_NS`] for a device, whose readings carry the network's jitter.
const DEVICE_STEP_NS: i64 = 20_000_000;
/// Readings in a row this far from the fit that make a step (fewer: a reading's jitter).
const STEP_READINGS: usize = 3;
/// A reading is looked at against the fit once the readings before it span this long.
const STEP_FIT_NS: i64 = 1_000_000_000;
/// A sender's timecode further from the one expected than its arrival explains, by more
/// than this (100 ns units): its timeline stepped (it re-synced its timecode to its
/// system clock, which it does past 50 ms, or started again), not a gap in its sound.
const TIMECODE_SLACK: i64 = 150_000;
/// A sender's blocks in a row with the same timecode: its timecodes don't run (fewer: the
/// same block again).
const SAME_TIMECODES: u8 = 3;
/// How far a reference's measured rate may be from its label (a crystal off by more is a
/// fault or a measurement gone wrong).
const MAX_PPM: f64 = 1000.0;
/// A reference runs while its latest reading is this recent, or three of its latest
/// steps (a sender of long blocks), up to [`RUNS_MAX_NS`].
const RUNS_NS: i64 = 500_000_000;
const RUNS_MAX_NS: i64 = 5_000_000_000;

/// Sleeps `d`, in slices that look at `stop` (a clock's sleep must never outlast its
/// stop). False when stopped.
pub fn sleep_unless_stopped(d: std::time::Duration, stop: &std::sync::atomic::AtomicBool) -> bool {
    let end = std::time::Instant::now() + d;
    loop {
        if stop.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(std::time::Duration::from_millis(50)));
    }
}

/// What the clock follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// A sound card's or the desk's clock (the reference handed in).
    Reference,
    /// A named device's clock ([`Pacer::set_device`]): followed only when chosen by hand.
    Device,
    /// The site's time (PTP).
    Site,
    /// This machine's own clock.
    Own,
}

/// The sound arriving from several senders, by name: each one's frames sent and when the
/// latest arrived, read as a [`ClockRef`] ([`Arrivals::clock_of`]). A sender's clock
/// measured from its arrivals: the network's jitter is in every reading, and the pacer's
/// fit averages it out. Its frames are counted by its timecode, so a block that never
/// arrived still counts (a gap read as a slow clock).
#[derive(Default)]
pub struct Arrivals {
    seen: Mutex<HashMap<String, Seen>>,
}

/// A sender's arrivals.
struct Seen {
    /// Frames it sent (those that arrived and the gaps between them).
    frames: u64,
    /// When the latest arrived ([`mono_ns`]).
    at: i64,
    /// Its nominal rate.
    rate: u32,
    /// The timecode its next block should carry: the end of its timeline counted so far
    /// (100 ns units); `None`: its timecodes don't run (not counted by them).
    next_tc: Option<i64>,
    /// The latest block's timecode.
    last_tc: i64,
    /// Where its timeline was last taken up (a step, or its timecodes starting to run):
    /// `frames` then, and the timecode then counted to. Frames since are the timeline's
    /// length since at its rate, in one division (no rounding that adds up block by
    /// block).
    base: (u64, i64),
    /// Blocks in a row that carried the latest block's timecode again.
    same: u8,
    /// A block that stepped back from its timeline, not counted until the next goes on
    /// from it: its end (100 ns units) and frames.
    back: Option<(i64, u64)>,
}

impl Seen {
    /// Its timeline taken up at a block of `frames` stamped `timecode`, `length` long
    /// (100 ns units): the block counted, the expected timecode from its end.
    fn rebase(&mut self, timecode: i64, frames: u64, length: i64) {
        self.frames = self.frames.saturating_add(frames);
        let end = timecode.saturating_add(length);
        self.base = (self.frames, end);
        self.next_tc = Some(end);
    }
}

impl Arrivals {
    /// A block of `frames` at `rate` from `from`, stamped `timecode` by its sender (100 ns
    /// units), arrived here at `received`.
    pub fn note(&self, from: &str, timecode: i64, frames: u64, rate: u32, received: Instant) {
        let at = mono_ns() - received.elapsed().as_nanos().min(i64::MAX as u128) as i64;
        self.note_at(from, timecode, frames, rate, at);
    }

    /// As [`Arrivals::note`], arrived at `at` ([`mono_ns`]).
    fn note_at(&self, from: &str, timecode: i64, frames: u64, rate: u32, at: i64) {
        let length =
            (frames as i128 * 10_000_000 / rate.max(1) as i128).min(i64::MAX as i128) as i64;
        let stamped = timecode != crate::frame::TIMECODE_SYNTHESIZE;
        let mut seen = self.seen.lock_ok();
        let Some(e) = seen.get_mut(from) else {
            let mut e = Seen {
                frames: 0,
                at,
                rate,
                next_tc: None,
                last_tc: timecode,
                base: (0, 0),
                same: 0,
                back: None,
            };
            if stamped {
                e.rebase(timecode, frames, length);
            } else {
                e.frames = frames;
            }
            seen.insert(from.to_owned(), e);
            return;
        };
        // The time since its last block arrived (100 ns units).
        let since = at.saturating_sub(e.at) / 100;
        match e.next_tc {
            // Timecodes that don't run (none, or the same on every block): counted as they
            // arrive.
            _ if !stamped => {
                e.frames = e.frames.saturating_add(frames);
                e.next_tc = None;
            }
            Some(_) if timecode == e.last_tc => {
                // The same timecode again: the same block (not counted again), or two
                // blocks that jittered onto one timecode; on several in a row, its
                // timecodes stopped running.
                e.same = e.same.saturating_add(1);
                if e.same < SAME_TIMECODES {
                    return;
                }
                e.frames = e.frames.saturating_add(frames);
                e.next_tc = None;
            }
            None if timecode == e.last_tc => e.frames = e.frames.saturating_add(frames),
            // Its timecodes run from here, or its rate changed: taken up afresh.
            None => e.rebase(timecode, frames, length),
            Some(_) if rate != e.rate => e.rebase(timecode, frames, length),
            Some(next) => {
                // The block before stepped back, and this one goes on from it: its
                // timeline stepped back (a re-sync to its system clock, a start again),
                // that block counted and the timeline taken up from it.
                let mut next = next;
                if let Some((end, held)) = e.back.take()
                    && timecode.saturating_sub(end).unsigned_abs() <= TIMECODE_SLACK as u64
                {
                    e.frames = e.frames.saturating_add(held);
                    e.base = (e.frames, end);
                    e.next_tc = Some(end);
                    next = end;
                }
                let ahead = timecode.saturating_sub(next);
                if ahead < -(length.saturating_add(TIMECODE_SLACK)) {
                    // Behind by more than a late block would be: a step back when the next
                    // block goes on from it, else an old block again (not counted).
                    e.back = Some((timecode.saturating_add(length), frames));
                    return;
                }
                if ahead > since.saturating_sub(length).saturating_add(TIMECODE_SLACK) {
                    // Further ahead than the time since its last block can hold (blocks
                    // really missing arrive that much later): its timeline stepped forward
                    // (a re-sync, a start again). Taken up from this block, counted,
                    // without the step: a sender's step read as lost blocks stepped its
                    // count, which biased the fit.
                    e.rebase(timecode, frames, length);
                } else {
                    // Counted to the end of the timeline it covers: a block whose end is
                    // already counted (late, repeated) adds nothing; one past it adds its
                    // frames, and those before it that never arrived (lost, dropped, a
                    // pause). Timecodes that jitter so move the count only by the jitter,
                    // never by more over time (a block dropped as "early" slowed it).
                    let end = timecode.saturating_add(length);
                    if end <= next {
                        return;
                    }
                    e.next_tc = Some(end);
                    let (frames0, tc0) = e.base;
                    let span = end as i128 - tc0 as i128;
                    let counted = (span * rate as i128 + 5_000_000).div_euclid(10_000_000);
                    e.frames = frames0.saturating_add(counted.clamp(0, u64::MAX as i128) as u64);
                }
            }
        }
        if timecode != e.last_tc {
            e.same = 0;
        }
        e.at = at;
        e.rate = rate;
        e.last_tc = timecode;
    }

    /// `from` is no longer received: its count starts again from 0 when it comes back (a
    /// pacer following it measures it afresh).
    pub fn forget(&self, from: &str) {
        self.seen.lock_ok().remove(from);
    }

    /// `from`'s clock as read: `None` while nothing of it arrived.
    pub fn clock_of(self: &Arc<Self>, from: &str) -> ClockRef {
        let (arrivals, name) = (self.clone(), from.to_owned());
        Arc::new(move || {
            arrivals
                .seen
                .lock_ok()
                .get(name.as_str())
                .map(|e| (e.frames, e.at, e.rate))
        })
    }
}

/// A reference clock's readings and the rate measured from them.
struct Meter {
    clock: ClockRef,
    /// Its readings: (monotonic ns, frames, nominal rate). (Room for [`CARD_SAMPLES`] made
    /// once: never grown on the clock's thread; bug run 2026-12.)
    readings: VecDeque<(i64, u64, u32)>,
    last_reading: i64,
    /// Its rate is used once its readings span this long (ns).
    settle_ns: i64,
    /// A reading this far from the fit is a step in its count (its frames as time, ns).
    step_limit_ns: i64,
    /// Its rate against its label, ppm: the last good fit, held across a step in its
    /// readings until they are measured again. `None` before it was measured.
    ppm: Option<f64>,
    /// Its latest step: the frames between its last two readings as time (ns).
    step_ns: i64,
    /// Readings off the fit, set aside (fewer than [`STEP_READINGS`]): a step when more
    /// follow, else a reading's jitter. (Room made once: never grown on the clock's
    /// thread.)
    aside: Vec<(i64, u64, u32)>,
}

impl Meter {
    fn new(clock: ClockRef, settle_ns: i64, step_limit_ns: i64) -> Meter {
        Meter {
            clock,
            readings: VecDeque::with_capacity(CARD_SAMPLES),
            last_reading: 0,
            settle_ns,
            step_limit_ns,
            ppm: None,
            step_ns: 0,
            aside: Vec::with_capacity(STEP_READINGS),
        }
    }

    /// Read, at most once a 100 ms.
    fn read(&mut self, now: i64) {
        if now - self.last_reading < 100_000_000 {
            return;
        }
        self.last_reading = now;
        let Some((frames, at, rate)) = (self.clock)() else {
            return;
        };
        let reading = (at, frames, rate);
        let Some(&last) = self.aside.last().or(self.readings.back()) else {
            self.readings.push_back(reading);
            return;
        };
        if last.0 == at {
            return; // nothing since: it stopped
        }
        if frames < last.1 || rate != last.2 {
            // Its count went back or its rate changed (the card started again): measured
            // afresh, not fitted across the restart (up to 30 s of a rate rejected).
            self.readings.clear();
            self.aside.clear();
            self.ppm = None;
        } else {
            self.step_ns = ((frames - last.1) as i128 * 1_000_000_000 / rate.max(1) as i128)
                .min(i64::MAX as i128) as i64;
            // Far from the fit of the readings before, several in a row: a step in its
            // count, not its rate. Fitted across, the step biased the rate for 30 s
            // (towards ±1000 ppm, then rejected with the most biased held): measured
            // afresh from the step, the rate from before held meanwhile. Fewer in a row
            // were a reading's jitter (a callback late, a burst), set aside.
            if self.off_fit(reading) {
                if self.aside.len() + 1 < STEP_READINGS {
                    self.aside.push(reading);
                    return;
                }
                self.readings.clear();
                self.readings.extend(self.aside.drain(..));
            } else {
                self.aside.clear();
            }
        }
        if self.readings.len() >= CARD_SAMPLES {
            self.readings.pop_front();
        }
        self.readings.push_back(reading);
        self.measure();
    }

    /// Whether `reading` is further from the fit of the readings (once they span 1 s)
    /// than a step's limit.
    fn off_fit(&self, (at, frames, rate): (i64, u64, u32)) -> bool {
        let (Some(first), Some(last)) = (self.readings.front(), self.readings.back()) else {
            return false;
        };
        if self.readings.len() < 5 || last.0 - first.0 < STEP_FIT_NS || frames < first.1 {
            return false;
        }
        let Some((slope, f_at)) = self.fit() else {
            return false;
        };
        let t = (at - first.0) as f64 * 1e-9;
        let off = (frames - first.1) as f64 - (f_at + slope * t);
        (off * 1e9 / rate.max(1) as f64).abs() > self.step_limit_ns as f64
    }

    /// The least-squares line through its readings, frames against seconds from the first
    /// reading (both relative to it): (frames a second, frames at the first).
    fn fit(&self) -> Option<(f64, f64)> {
        let first = self.readings.front()?;
        let n = self.readings.len() as f64;
        let (t0, f0) = (first.0 as f64, first.1 as f64);
        let (mut st, mut sf, mut stt, mut stf) = (0.0, 0.0, 0.0, 0.0);
        for r in &self.readings {
            let (t, f) = ((r.0 as f64 - t0) * 1e-9, r.1 as f64 - f0);
            st += t;
            sf += f;
            stt += t * t;
            stf += t * f;
        }
        let d = n * stt - st * st;
        if d <= 0.0 {
            return None;
        }
        let slope = (n * stf - st * sf) / d;
        Some((slope, (sf - slope * st) / n))
    }

    /// Its rate from its readings once they span long enough: a good one kept; one beyond
    /// the limit after a good one is a step its readings didn't show at once (the
    /// readings start again, the good rate held).
    fn measure(&mut self) {
        let (Some(first), Some(last)) = (self.readings.front(), self.readings.back()) else {
            return;
        };
        if last.0 - first.0 < self.settle_ns || first.2 == 0 {
            return;
        }
        let label = first.2 as f64;
        let ppm = self.fit().map(|(slope, _)| (slope / label - 1.0) * 1e6);
        match ppm {
            Some(p) if p.is_finite() && p.abs() <= MAX_PPM => self.ppm = Some(p),
            _ if self.ppm.is_some() => {
                let last = *last;
                self.readings.clear();
                self.readings.push_back(last);
            }
            _ => {}
        }
    }

    /// It runs: a reading within the last 500 ms, or three of its steps (a sender of long
    /// blocks: one a second arrives once a second), at most 5 s.
    fn runs(&self, now: i64) -> bool {
        let within = RUNS_NS.max(self.step_ns.saturating_mul(3)).min(RUNS_MAX_NS);
        self.readings.back().is_some_and(|r| now - r.0 < within)
    }

    /// A block of `block_ns` at its measured rate, once measured long enough.
    fn period(&self, block_ns: f64) -> Option<f64> {
        self.ppm.map(|ppm| block_ns / (1.0 + ppm * 1e-6))
    }
}

/// A program's block times.
pub struct Pacer {
    /// What its blocks are called in the log ("the desk's"), and its reference's name
    /// ("card", "desk").
    what: &'static str,
    reference_name: &'static str,
    block_ns: f64,
    /// Its block in frames, and its rate (site time counted in them).
    frames: u32,
    rate: u32,
    /// The reference handed in (the card), and the named device ([`Pacer::set_device`]).
    card: Option<Meter>,
    device: Option<(String, Meter)>,
    source: Source,
    /// Block `anchor.0` is due at monotonic `anchor.1` (ns).
    anchor: (u64, f64),
    /// Own, card and device: a block's length here, ns (the block at its label's rate, or
    /// at the followed reference's measured rate).
    period_ns: f64,
    /// Site: the site time block `anchor.0` stands for, in frames at its rate (a multiple
    /// of the block).
    site_anchor: i128,
    /// The site clock's mapping last heard (kept while none is: a mapping lost between
    /// two looks at the source).
    mapping: Option<Mapping>,
    /// It went on from now after site time stepped, since [`Pacer::stepped`] was asked.
    stepped: bool,
    /// The followed reference's measured rate against its label, ppm (for the state).
    ppm: f64,
    /// The device followed now was replaced by another: back to its label's rate until the
    /// new one is measured.
    relabel: bool,
    last_check: i64,
    /// A source chosen by hand (an engineer's override); `None`: automatic. One not
    /// available is passed over for the automatic choice.
    prefer: Option<Source>,
    /// Site time only from the site's PTP clock ([`Pacer::set_site_only`]): this
    /// machine's own clock, given in its place when the Node runs no PTP, is not followed.
    site_only: bool,
}

impl Pacer {
    /// A pacer of blocks of `frames` at `rate`, starting with block 0 due now; `what`
    /// names the program in the log, `reference_name` its reference.
    pub fn new(
        what: &'static str,
        reference_name: &'static str,
        frames: u32,
        rate: u32,
        reference: Option<ClockRef>,
    ) -> Pacer {
        let block_ns = frames as f64 * 1e9 / rate.max(1) as f64;
        Pacer {
            what,
            reference_name,
            block_ns,
            frames: frames.max(1),
            rate: rate.max(1),
            card: reference.map(|r| Meter::new(r, CARD_SETTLE_NS, CARD_STEP_NS)),
            device: None,
            source: Source::Own,
            anchor: (0, mono_ns() as f64),
            period_ns: block_ns,
            site_anchor: 0,
            mapping: None,
            stepped: false,
            ppm: 0.0,
            relabel: false,
            last_check: 0,
            prefer: None,
            site_only: false,
        }
    }

    /// Follows site time only while it is the site's PTP clock (`true`), not this
    /// machine's own clock that the Node gives in its place with its clock off (state
    /// `machine`, idn-clock.md §C.3): on its own clock then, and saying so. Off by default
    /// (the desk and the programs on it follow the machine's clock too, to stay together).
    /// Looked at again within a block.
    pub fn set_site_only(&mut self, on: bool) {
        if on != self.site_only {
            self.site_only = on;
            self.last_check = 0;
        }
    }

    /// Chooses the source by hand (`None`: automatic, R.26): followed while available,
    /// else the automatic choice. Looked at again within a block.
    pub fn set_prefer(&mut self, prefer: Option<Source>) {
        if prefer != self.prefer {
            self.prefer = prefer;
            self.last_check = 0;
        }
    }

    /// The named device it may follow ([`Source::Device`]): its name and clock, or `None`.
    /// The same name again keeps what was measured of it; another is measured afresh.
    pub fn set_device(&mut self, device: Option<(String, ClockRef)>) {
        match device {
            Some((name, clock)) => match &mut self.device {
                Some((n, m)) if *n == name => m.clock = clock,
                _ => {
                    self.device = Some((name, Meter::new(clock, DEVICE_SETTLE_NS, DEVICE_STEP_NS)));
                    self.relabel = self.source == Source::Device;
                    self.last_check = 0;
                }
            },
            None => {
                if self.device.take().is_some() {
                    self.last_check = 0;
                }
            }
        }
    }

    /// The named device's name, when it has one.
    pub fn device(&self) -> Option<&str> {
        self.device.as_ref().map(|(n, _)| n.as_str())
    }

    /// What it follows now.
    pub fn source(&self) -> Source {
        self.source
    }

    /// What it follows now, by name: the reference's, "device", "site" or "own".
    pub fn source_name(&self) -> &'static str {
        match self.source {
            Source::Reference => self.reference_name,
            Source::Device => "device",
            Source::Site => "site",
            Source::Own => "own",
        }
    }

    /// The followed reference's (the card's or the device's) rate against its label, ppm
    /// (0 when following neither).
    pub fn ppm(&self) -> f64 {
        if matches!(self.source, Source::Reference | Source::Device) {
            self.ppm
        } else {
            0.0
        }
    }

    /// Whether it went on from now after site time stepped since last asked (once: asking
    /// clears it). Blocks it so skipped weren't late: the program's caller doesn't count
    /// them as its own falling behind.
    pub fn stepped(&mut self) -> bool {
        std::mem::take(&mut self.stepped)
    }

    /// When block `k` is due (monotonic ns). Called once a block, in order; it looks at
    /// the references and the site clock as it goes.
    pub fn due(&mut self, k: u64) -> i64 {
        let now = mono_ns();
        // Read once: the choice below is made on the mapping kept here (read again, the
        // clock could lock in between: site time followed with no mapping; bug run
        // 2026-12).
        let site = if self.site_only {
            crate::node::clock::site_usable_mapping()
        } else {
            site_mapping()
        };
        self.due_at(k, now, site)
    }

    /// [`due`](Self::due) at monotonic `now`, the site clock's mapping as heard then
    /// `site` (`None`: no usable site time).
    fn due_at(&mut self, k: u64, now: i64, site: Option<Mapping>) -> i64 {
        self.read_references(now);
        self.heard(site, k, now);
        // Which source, looked at once a second (a card that stopped, a site clock that
        // locked or lost its lock).
        if now - self.last_check >= 1_000_000_000 {
            self.last_check = now;
            let want = self.choose(now, site.is_some());
            if want != self.source {
                let at = self.at(k);
                self.switch(want, k, at);
            }
        }
        // Another device in place of the one followed: at its label's rate from here.
        if std::mem::take(&mut self.relabel) && self.source == Source::Device {
            let at = self.at(k);
            self.anchor = (k, at);
            self.period_ns = self.block_ns;
            self.ppm = 0.0;
        }
        // The followed reference's rate, followed as it is measured (the period
        // re-anchored, not jumped).
        let measured = match self.source {
            Source::Reference => self.card.as_ref().and_then(|m| m.period(self.block_ns)),
            Source::Device => self
                .device
                .as_ref()
                .and_then(|(_, m)| m.period(self.block_ns)),
            Source::Site | Source::Own => None,
        };
        if let Some(period) = measured
            && (period - self.period_ns).abs() > 1e-3
        {
            let at = self.at(k);
            self.anchor = (k, at);
            self.period_ns = period;
            self.ppm = (self.block_ns / period - 1.0) * 1e6;
        }
        let at = self.at(k);
        // Due far ahead of now: what it follows stepped back (site time set back while
        // still usable). Waited out, the program was silent for the step and its stop
        // waited too: on from now.
        if self.source == Source::Site && at - now as f64 > self.step_ns() {
            crate::log::log(&format!(
                "{} clock: its time stepped back {:.0} ms; on from now",
                self.what,
                (at - now as f64) / 1e6
            ));
            self.anchor_at(k, now as f64);
            self.stepped = true;
            return self.at(k).round() as i64;
        }
        at.round() as i64
    }

    /// A step of site time: the mapping moved a block more than this (ns).
    fn step_ns(&self) -> f64 {
        (8.0 * self.block_ns).max(50e6)
    }

    /// The site clock's mapping as heard now, block `k` due next: the latest kept (the
    /// last one kept while none is heard: a fallback to block lengths from an anchor
    /// maybe days old read as a step).
    fn heard(&mut self, mapping: Option<Mapping>, k: u64, now: i64) {
        let Some(m) = mapping else {
            return;
        };
        // Site time followed before any mapping (block lengths from an anchor): anchored
        // where it is due now, not at site time's start (every block then due decades
        // ago).
        if self.source == Source::Site && self.mapping.is_none() {
            let at = self.at(k);
            self.mapping = Some(m);
            self.anchor_at(k, at);
            return;
        }
        let was = self.mapping.replace(m);
        // Site time stepped forward: block `k` due that much sooner, long past. Caught up
        // block by block, the blocks skipped read as the program falling behind: on from
        // now.
        if self.source == Source::Site
            && let Some(was) = was
        {
            let site = self.site_ns(self.site_frames(k));
            let sooner = (was.mono(site) - m.mono(site)) as f64;
            if sooner > self.step_ns() {
                crate::log::log(&format!(
                    "{} clock: its time stepped forward {:.0} ms; on from now",
                    self.what,
                    sooner / 1e6
                ));
                self.anchor_at(k, now as f64);
                self.stepped = true;
            }
        }
    }

    /// Block `k`'s site time, in frames at its rate.
    fn site_frames(&self, k: u64) -> i128 {
        let n = k.saturating_sub(self.anchor.0) as i128;
        self.site_anchor
            .saturating_add(n.saturating_mul(self.frames as i128))
    }

    /// Site time (ns) at a count of `frames` at its rate (to the nearest ns).
    fn site_ns(&self, frames: i128) -> i128 {
        let rate = self.rate as i128;
        frames
            .saturating_mul(1_000_000_000)
            .saturating_add(rate / 2)
            .div_euclid(rate)
    }

    fn at(&self, k: u64) -> f64 {
        match (self.source, self.mapping) {
            (Source::Site, Some(m)) => m.mono(self.site_ns(self.site_frames(k))) as f64,
            (Source::Site, None) => {
                let n = k.saturating_sub(self.anchor.0) as f64;
                self.anchor.1 + n * self.block_ns
            }
            _ => {
                let n = k.saturating_sub(self.anchor.0) as f64;
                self.anchor.1 + n * self.period_ns
            }
        }
    }

    /// What it follows, for the log (a device with its name).
    fn describe(&self) -> String {
        match (self.source, &self.device) {
            (Source::Device, Some((name, _))) => format!("device {name}"),
            _ => self.source_name().to_owned(),
        }
    }

    fn switch(&mut self, to: Source, k: u64, at: f64) {
        let was = self.describe();
        self.source = to;
        self.ppm = 0.0;
        crate::log::log(&format!(
            "{} clock follows {} (was {was})",
            self.what,
            self.describe()
        ));
        self.anchor_at(k, at);
    }

    /// Block `k` due at `at` (on site time: the next block edge from there).
    fn anchor_at(&mut self, k: u64, at: f64) {
        self.period_ns = self.block_ns;
        self.anchor = (k, at);
        if self.source == Source::Site
            && let Some(m) = self.mapping
        {
            // The next block edge of site time at or after the block due now: site time
            // in frames at its rate, a multiple of the block (exact: a block in ns isn't
            // whole, 128 frames at 48 kHz are 2,666,666.67 ns, and edges from a truncated
            // length weren't shared).
            let site = m.site(at.round() as i64);
            let per_block = 1_000_000_000i128 * self.frames as i128;
            let scaled = site.saturating_mul(self.rate as i128);
            let blocks = -(scaled.saturating_neg().div_euclid(per_block));
            self.site_anchor = blocks.saturating_mul(self.frames as i128);
            self.anchor = (k, m.mono(self.site_ns(self.site_anchor)) as f64);
        }
    }

    /// The rule: a card that runs, else usable site time (`site_ok`), else our own. The
    /// device only when chosen by hand and running.
    fn choose(&self, now: i64, site_ok: bool) -> Source {
        // A card that runs is followed at once: at its label's rate until its own is
        // measured (then re-anchored, no jump). Waiting for 5 s of readings first, the
        // desk ran on site time while the card played (its output ran dry once a
        // second against the card's clock, a refill each time: the delay grew), then
        // switched mid-sound (a lab check-A); and a card that restarted its count after
        // such a gap never had 5 s of readings, so the desk never followed it.
        let card_ok = self.card.as_ref().is_some_and(|m| m.runs(now));
        let device_ok = self.device.as_ref().is_some_and(|(_, m)| m.runs(now));
        match self.prefer {
            Some(Source::Reference) if card_ok => return Source::Reference,
            Some(Source::Device) if device_ok => return Source::Device,
            Some(Source::Site) if site_ok => return Source::Site,
            Some(Source::Own) => return Source::Own,
            _ => {}
        }
        if card_ok {
            Source::Reference
        } else if site_ok {
            Source::Site
        } else {
            Source::Own
        }
    }

    /// The card and the device read (each at most once a 100 ms).
    fn read_references(&mut self, now: i64) {
        if let Some(m) = &mut self.card {
            m.read(now);
        }
        if let Some((_, m)) = &mut self.device {
            m.read(now);
        }
    }
}

/// This machine's site clock when usable: monotonic to site time (read without copying
/// the rest of the clock's status: every block, on the real-time thread).
fn site_mapping() -> Option<Mapping> {
    crate::node::clock::usable_mapping()
}

/// Site time moving this much further from this machine's own time between two looks
/// at a [`SiteRate`] (ns), plus [`SITE_RATE_SLACK_PPM`] of the time between them, is a
/// step of site time, not its rate.
const SITE_RATE_STEP_NS: i64 = 50_000_000;
/// How far apart the site's rate and this machine's may be between two looks far apart
/// before the difference reads as a step (ppm; as [`MAX_PPM`]).
const SITE_RATE_SLACK_PPM: i64 = 1000;

/// A stopwatch for programs that pace media by a timer (a file player, an ingest's
/// pacer, a screen share's tick): its time runs at the site clock's rate while this
/// machine's site clock is usable, else at this machine's own rate, so their pictures
/// and sound keep the site's time and not the machine's crystal.
///
/// Its time is added up look by look: between two looks with a usable mapping, by how
/// much site time moved; else by how much this machine's time moved. So it never jumps
/// when site time comes or goes (absolute times are never compared across a change).
/// Site time that stepped between two looks (back, or further from this machine's own
/// time than 50 ms and 1000 ppm of the time between) counts this machine's time for that
/// look: its time never jumps and never goes back. Each look is a read of the monotonic
/// clock and the site clock's mapping, no allocation: cheap a few hundred times a second.
pub struct SiteRate {
    /// This machine's monotonic time ([`mono_ns`]) at the last look.
    mono: i64,
    /// Site time at the last look, when a usable mapping was heard then.
    site: Option<crate::ptp::Ns>,
    /// Its time since it started (ns).
    paced: i64,
    /// Site nanoseconds per monotonic nanosecond as last heard (1 without a mapping): a
    /// wait in its time as a wait on this machine's clock.
    rate: f64,
}

impl Default for SiteRate {
    fn default() -> Self {
        SiteRate::new()
    }
}

impl SiteRate {
    /// A stopwatch at 0 now.
    pub fn new() -> SiteRate {
        SiteRate::new_at(mono_ns())
    }

    /// A stopwatch at 0 at monotonic time `mono`.
    fn new_at(mono: i64) -> SiteRate {
        SiteRate {
            mono,
            site: None,
            paced: 0,
            rate: 1.0,
        }
    }

    /// Its time since it started.
    pub fn elapsed(&mut self) -> std::time::Duration {
        self.elapsed_at(mono_ns(), site_mapping())
    }

    /// Its time since `from` (one of its own times), 0 when `from` is still ahead.
    pub fn since(&mut self, from: std::time::Duration) -> std::time::Duration {
        self.elapsed().saturating_sub(from)
    }

    /// How long to wait on this machine's clock (a sleep, a timeout) until its time is
    /// `paced`: 0 when it is already.
    pub fn until(&mut self, paced: std::time::Duration) -> std::time::Duration {
        self.until_at(mono_ns(), site_mapping(), paced)
    }

    /// What its time follows as last looked at: "site" or "own".
    pub fn source_name(&self) -> &'static str {
        if self.site.is_some() { "site" } else { "own" }
    }

    /// [`SiteRate::elapsed`] at monotonic time `mono`, the site clock's mapping `mapping`.
    fn elapsed_at(&mut self, mono: i64, mapping: Option<Mapping>) -> std::time::Duration {
        self.look(mono, mapping);
        std::time::Duration::from_nanos(self.paced.max(0) as u64)
    }

    /// [`SiteRate::until`] at monotonic time `mono`, the site clock's mapping `mapping`.
    fn until_at(
        &mut self,
        mono: i64,
        mapping: Option<Mapping>,
        paced: std::time::Duration,
    ) -> std::time::Duration {
        let ahead = paced.saturating_sub(self.elapsed_at(mono, mapping));
        if ahead.is_zero() {
            return ahead;
        }
        // (A float to an integer saturates: a wait beyond u64 ns is u64::MAX ns.)
        std::time::Duration::from_nanos((ahead.as_nanos() as f64 / self.rate).round() as u64)
    }

    /// Its time moved on to monotonic time `mono` (one before the last look counts as
    /// the last), the site clock's mapping heard then `mapping`.
    fn look(&mut self, mono: i64, mapping: Option<Mapping>) {
        let mono = mono.max(self.mono);
        let own = mono - self.mono;
        let site = mapping.map(|m| m.site(mono));
        let moved = match (self.site, site) {
            (Some(was), Some(now)) => {
                let d = now - was;
                let limit = SITE_RATE_STEP_NS
                    .saturating_add(own.saturating_mul(SITE_RATE_SLACK_PPM) / 1_000_000);
                if d < 0 || (d - own as i128).abs() > limit as i128 {
                    own
                } else {
                    d as i64
                }
            }
            _ => own,
        };
        self.paced = self.paced.saturating_add(moved);
        self.mono = mono;
        self.site = site;
        self.rate = mapping
            .map(|m| m.rate)
            .filter(|r| r.is_finite() && *r > 0.5 && *r < 2.0)
            .unwrap_or(1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reference whose reading the test sets: (frames, when).
    fn settable(t0: i64, frames: u64) -> (Arc<Mutex<(u64, i64)>>, ClockRef) {
        let state = Arc::new(Mutex::new((frames, t0)));
        let s2 = state.clone();
        let clock: ClockRef = Arc::new(move || {
            let (f, at) = *s2.lock_ok();
            Some((f, at, 48_000))
        });
        (state, clock)
    }

    /// The card read at `at` (as if 100 ms passed since its last reading).
    fn read_card_at(p: &mut Pacer, at: i64) {
        let m = p.card.as_mut().expect("a card");
        m.last_reading = 0;
        m.read(at);
    }

    fn card_period(p: &Pacer) -> Option<f64> {
        p.card.as_ref().and_then(|m| m.period(p.block_ns))
    }

    /// A card 100 ppm fast: once measured, the desk's blocks come 100 ppm sooner.
    #[test]
    fn the_desk_follows_a_card_s_rate() {
        let t0 = mono_ns();
        let (state, card) = settable(t0, 0);
        let mut p = Pacer::new("test", "card", 96, 48_000, Some(card));
        // Readings over 6 s of the card's time, fed as if 100 ms passed between them.
        for i in 0..=60u64 {
            let at = t0 + (i as i64) * 100_000_000;
            *state.lock_ok() = ((i as f64 * 4800.0 * 1.0001) as u64, at);
            read_card_at(&mut p, at);
        }
        let period = card_period(&p).expect("measured");
        let ppm = (p.block_ns / period - 1.0) * 1e6;
        assert!((ppm - 100.0).abs() < 1.0, "{ppm} ppm");
    }

    #[test]
    fn a_card_that_runs_is_followed_at_once() {
        let (_state, card) = settable(mono_ns(), 960);
        let mut p = Pacer::new("test", "card", 96, 48_000, Some(card));
        read_card_at(&mut p, mono_ns());
        assert_eq!(
            p.choose(mono_ns(), site_mapping().is_some()),
            Source::Reference,
            "followed as it runs, not 5 s later"
        );
        assert!(card_period(&p).is_none(), "at its label's rate until measured");
        let k = 10;
        let at = p.due(k);
        assert_eq!(p.source(), Source::Reference);
        assert!(
            (p.due(k + 1) - at - 2_000_000).abs() <= 1,
            "a block at the label's rate"
        );
    }

    #[test]
    fn a_card_that_starts_again_is_measured_afresh() {
        let t0 = mono_ns();
        let (state, card) = settable(t0, 0);
        let mut p = Pacer::new("test", "card", 96, 48_000, Some(card));
        let feed = |p: &mut Pacer, from: u64, to: u64, base: u64| {
            for i in from..=to {
                let at = t0 + (i as i64) * 100_000_000;
                *state.lock_ok() = (base + (i - from) * 4800, at);
                read_card_at(p, at);
            }
        };
        feed(&mut p, 0, 60, 1_000_000);
        assert!(card_period(&p).is_some());
        // Started again: its count from 0. Only the new readings count.
        feed(&mut p, 61, 61, 0);
        assert_eq!(p.card.as_ref().unwrap().readings.len(), 1);
        feed(&mut p, 62, 125, 4800);
        let period = card_period(&p).expect("measured again");
        assert!((period - p.block_ns).abs() < 1.0, "{period}");
    }

    /// No card and no site clock: its own 2 ms.
    #[test]
    fn without_a_card_or_site_clock_it_keeps_its_own_time() {
        let mut p = Pacer::new("test", "card", 96, 48_000, None);
        let a = p.due(0);
        let b = p.due(500);
        assert_eq!(p.source(), Source::Own);
        assert!(((b - a) as f64 - 500.0 * p.block_ns).abs() < 1e3);
    }

    /// A named device chosen by hand is followed while it runs, measured as a card is;
    /// stopped (or taken away), the automatic choice stands in. Never chosen by itself.
    #[test]
    fn a_preferred_device_is_followed_while_it_runs() {
        let (state, clock) = settable(mono_ns(), 960);
        let mut p = Pacer::new("test", "card", 96, 48_000, None);
        p.set_device(Some(("HOST (Stage)".into(), clock.clone())));
        assert_eq!(p.device(), Some("HOST (Stage)"));
        // Not chosen by hand: the automatic choice passes it over.
        p.due(0);
        assert_ne!(p.source(), Source::Device);
        p.set_prefer(Some(Source::Device));
        *state.lock_ok() = (1920, mono_ns());
        p.device.as_mut().unwrap().1.last_reading = 0;
        p.due(1);
        assert_eq!(p.source(), Source::Device);
        assert_eq!(p.source_name(), "device");

        // Its rate measured from its readings: 200 ppm slow. Used after 20 s of them, not
        // a card's 5 s (its readings carry the network's jitter).
        let t0 = mono_ns();
        {
            let m = &mut p.device.as_mut().unwrap().1;
            m.readings.clear();
            for i in 0..=210u64 {
                let at = t0 + (i as i64) * 100_000_000;
                *state.lock_ok() = ((i as f64 * 4800.0 * 0.9998) as u64 + 10_000, at);
                m.last_reading = 0;
                m.read(at);
                if i == 60 {
                    assert!(m.period(96e9 / 48_000.0).is_none(), "not after 6 s");
                }
            }
        }
        let period = p.device.as_ref().unwrap().1.period(p.block_ns).expect("measured");
        let ppm = (p.block_ns / period - 1.0) * 1e6;
        assert!((ppm + 200.0).abs() < 1.0, "{ppm} ppm");

        // The same name again keeps what was measured.
        p.set_device(Some(("HOST (Stage)".into(), clock)));
        assert!(p.device.as_ref().unwrap().1.period(p.block_ns).is_some());

        // Stopped: its last reading long ago. The automatic choice stands in.
        let old = mono_ns() - 2_000_000_000;
        p.device.as_mut().unwrap().1.readings.back_mut().unwrap().0 = old;
        *state.lock_ok() = (0, old);
        p.last_check = 0;
        p.due(2);
        assert_ne!(p.source(), Source::Device, "a stopped device isn't followed");

        // Running again, then taken away.
        *state.lock_ok() = (0, mono_ns());
        p.device.as_mut().unwrap().1.last_reading = 0;
        p.last_check = 0;
        p.due(3);
        assert_eq!(p.source(), Source::Device);
        p.set_device(None);
        p.due(4);
        assert_ne!(p.source(), Source::Device);
        assert_eq!(p.device(), None);
    }

    /// Frames counted per sender as they arrive; forgotten, counted from 0 again.
    #[test]
    fn arrivals_count_each_sender_s_frames() {
        let a = Arc::new(Arrivals::default());
        let clock = a.clock_of("HOST (Stage)");
        assert!(clock().is_none());
        let received = Instant::now();
        a.note("HOST (Stage)", 0, 96, 48_000, received);
        a.note("HOST (Other)", 0, 64, 48_000, received);
        a.note("HOST (Stage)", 20_000, 96, 48_000, received);
        let (frames, at, rate) = clock().expect("arrived");
        assert_eq!((frames, rate), (192, 48_000));
        assert!(mono_ns() - at < 1_000_000_000);
        a.forget("HOST (Stage)");
        assert!(clock().is_none());
    }

    /// A sender 100 ppm fast, blocks of 128 frames, 25 s of its arrivals as the pacer
    /// reads them (`lost`: its blocks that never arrived; `off`: added to a block's
    /// timecode, 100 ns units), measured: its rate against its label, ppm.
    fn measure_arrivals(lost: impl Fn(u64) -> bool, off: impl Fn(u64) -> i64) -> f64 {
        let a = Arc::new(Arrivals::default());
        let mut m = Meter::new(a.clock_of("HOST (Stage)"), DEVICE_SETTLE_NS, DEVICE_STEP_NS);
        let t0 = mono_ns();
        let mut last_read = t0;
        for k in 0..25 * 375u64 {
            // Sent at its own clock's k × 128 frames; arrives at ours, 100 ppm sooner.
            let tc = (k as f64 * 128.0 * 1e7 / 48_000.0).round() as i64 + off(k);
            let at = t0 + (k as f64 * 128.0 * 1e9 / (48_000.0 * 1.0001)) as i64;
            if !lost(k) {
                a.note_at("HOST (Stage)", tc, 128, 48_000, at);
            }
            if at - last_read >= 100_000_000 {
                last_read = at;
                m.last_reading = 0;
                m.read(at);
            }
        }
        let block_ns = 128e9 / 48_000.0;
        let period = m.period(block_ns).expect("measured");
        (block_ns / period - 1.0) * 1e6
    }

    /// Blocks lost on the way (one, then 50 in a row) still count: its true rate, not a
    /// slow one.
    #[test]
    fn a_device_s_lost_blocks_do_not_slow_its_clock() {
        let ppm = measure_arrivals(|_| false, |_| 0);
        assert!((ppm - 100.0).abs() < 3.0, "{ppm} ppm");
        let ppm = measure_arrivals(|k| k == 4000 || (6000..6050).contains(&k), |_| 0);
        assert!((ppm - 100.0).abs() < 3.0, "{ppm} ppm with lost blocks");
    }

    /// A block that arrives late (or twice) counts once; a sender whose timeline jumps
    /// back (once the next block goes on from there) or far ahead is counted on from
    /// there, the block counted and the jump not.
    #[test]
    fn a_sender_s_timeline_jump_is_not_counted() {
        let a = Arc::new(Arrivals::default());
        let clock = a.clock_of("HOST (Stage)");
        let block = (128.0 * 1e7 / 48_000.0) as i64;
        let t0 = mono_ns();
        for k in 0..100i64 {
            a.note_at("HOST (Stage)", 50_000_000 + k * block, 128, 48_000, t0 + k * 2_666_667);
        }
        assert_eq!(clock().unwrap().0, 100 * 128);
        // Block 50 again: already counted.
        a.note_at("HOST (Stage)", 50_000_000 + 50 * block, 128, 48_000, t0 + 270_000_000);
        assert_eq!(clock().unwrap().0, 100 * 128);
        // Started again: its timeline from 0, counted once the next block goes on from it.
        a.note_at("HOST (Stage)", 0, 128, 48_000, t0 + 280_000_000);
        assert_eq!(clock().unwrap().0, 100 * 128, "not yet");
        a.note_at("HOST (Stage)", block, 128, 48_000, t0 + 282_666_667);
        assert_eq!(clock().unwrap().0, 102 * 128, "both counted");
        // Ahead by an hour 3 ms later: not an hour of lost blocks.
        a.note_at("HOST (Stage)", 36_000_000_000, 128, 48_000, t0 + 285_333_334);
        assert_eq!(clock().unwrap().0, 103 * 128, "the block alone");
    }

    /// A sender re-syncing its automatic timecode to its system clock (past 50 ms) steps
    /// it with its blocks on time: forward isn't lost blocks, back isn't blocks already
    /// counted. Every block counts once, and its rate is its own.
    #[test]
    fn a_sender_re_syncing_its_timecode_counts_every_block_once() {
        let a = Arc::new(Arrivals::default());
        let clock = a.clock_of("HOST (Stage)");
        let t0 = mono_ns();
        // Exact timecodes (as a sender's sample count makes them), 50 ms ahead for blocks
        // 100 to 149.
        let tc = |k: i64| 1_000_000 + k * 128 * 10_000_000 / 48_000;
        for k in 0..160i64 {
            let off = if (100..150).contains(&k) { 500_000 } else { 0 };
            a.note_at("HOST (Stage)", tc(k) + off, 128, 48_000, t0 + k * 128_000_000_000 / 48_000);
            let want = match k {
                // Stepped back: counted once the next goes on from it.
                150 => 150 * 128,
                _ => (k as u64 + 1) * 128,
            };
            assert_eq!(clock().unwrap().0, want, "block {k}");
        }
        // Measured: steps every 5 s, forward and back, or always back.
        let ppm = measure_arrivals(|_| false, |k| ((k / 1875) % 2) as i64 * 500_000);
        assert!((ppm - 100.0).abs() < 3.0, "{ppm} ppm");
        let ppm = measure_arrivals(|_| false, |k| -((k / 1875) as i64) * 500_000);
        assert!((ppm - 100.0).abs() < 3.0, "{ppm} ppm");
    }

    /// Timecodes stamped with ±1.5 ms of jitter on 128-frame blocks (more than half a
    /// block): every block counted once, never dropped as early, the count off by the
    /// jitter alone; its rate measured within the jitter's noise, not biased.
    #[test]
    fn a_device_s_jittered_timecodes_keep_its_rate() {
        fn mix(k: u64) -> u64 {
            let mut x = k
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add(0x0063_2BE5_9BD9_B4E5);
            x ^= x >> 33;
            x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
            x ^ (x >> 33)
        }
        let ppm = measure_arrivals(|_| false, |k| (mix(k) % 30_001) as i64 - 15_000);
        assert!((ppm - 100.0).abs() < 10.0, "{ppm} ppm");
    }

    /// Timecodes at the ends of their range: no overflow (debug builds panicked).
    #[test]
    fn extreme_timecodes_do_not_overflow() {
        let a = Arc::new(Arrivals::default());
        let t0 = mono_ns();
        for (i, tc) in [i64::MAX - 1, i64::MIN + 5, i64::MAX - 2, i64::MIN, 0, i64::MAX - 1]
            .into_iter()
            .enumerate()
        {
            a.note_at("HOST (Stage)", tc, 128, 48_000, t0 + i as i64 * 2_666_667);
        }
        assert!(a.clock_of("HOST (Stage)")().is_some());
    }

    /// A card's count that steps 50 ms (frames it lost and didn't count) halfway: its rate
    /// isn't biased by it (fitted across, it grew towards 1000 ppm), the rate from before
    /// held while it is measured afresh.
    #[test]
    fn a_step_in_a_card_s_count_keeps_its_rate() {
        let t0 = mono_ns();
        let (state, card) = settable(t0, 0);
        let mut p = Pacer::new("test", "card", 96, 48_000, Some(card));
        for i in 0..=400u64 {
            let at = t0 + (i as i64) * 100_000_000;
            let lost = if i > 200 { 2400 } else { 0 };
            *state.lock_ok() = ((i as f64 * 4800.0 * 1.0001) as u64 - lost, at);
            read_card_at(&mut p, at);
            if let Some(period) = card_period(&p) {
                let ppm = (p.block_ns / period - 1.0) * 1e6;
                assert!((ppm - 100.0).abs() < 3.0, "{ppm} ppm at reading {i}");
            }
        }
        assert_eq!(p.card.as_ref().unwrap().readings.len(), 200, "afresh from the step");
    }

    /// A reference's readings never grow their room on the clock's thread: made for all
    /// of them at the start, the same after 40 s of readings and a step.
    #[test]
    fn a_reference_s_readings_never_grow_their_room() {
        let t0 = mono_ns();
        let (state, card) = settable(t0, 0);
        let mut p = Pacer::new("test", "card", 96, 48_000, Some(card));
        let room = p.card.as_ref().unwrap().readings.capacity();
        assert!(room >= CARD_SAMPLES, "{room}");
        for i in 0..=400u64 {
            let at = t0 + (i as i64) * 100_000_000;
            let lost = if i > 200 { 2400 } else { 0 };
            *state.lock_ok() = ((i as f64 * 4800.0 * 1.0001) as u64 - lost, at);
            read_card_at(&mut p, at);
            assert_eq!(p.card.as_ref().unwrap().readings.capacity(), room, "reading {i}");
        }
    }

    /// One reading off the fit (a callback late) is jitter, not a step: set aside, the
    /// readings kept.
    #[test]
    fn a_card_s_late_reading_is_not_a_step() {
        let t0 = mono_ns();
        let (state, card) = settable(t0, 0);
        let mut p = Pacer::new("test", "card", 96, 48_000, Some(card));
        for i in 0..=100u64 {
            let at = t0 + (i as i64) * 100_000_000;
            let late = if i == 50 { 960 } else { 0 };
            *state.lock_ok() = ((i as f64 * 4800.0 * 1.0001) as u64 - late, at);
            read_card_at(&mut p, at);
        }
        assert_eq!(p.card.as_ref().unwrap().readings.len(), 100, "one set aside");
        let ppm = (p.block_ns / card_period(&p).expect("measured") - 1.0) * 1e6;
        assert!((ppm - 100.0).abs() < 3.0, "{ppm} ppm");
    }

    /// A sender of 1 s blocks runs between its blocks (a reading a second, not 500 ms).
    #[test]
    fn a_sender_of_long_blocks_runs_between_them() {
        let t0 = mono_ns();
        let (state, clock) = settable(t0, 48_000);
        let mut m = Meter::new(clock, DEVICE_SETTLE_NS, DEVICE_STEP_NS);
        m.read(t0);
        *state.lock_ok() = (96_000, t0 + 1_000_000_000);
        m.last_reading = 0;
        m.read(t0 + 1_000_000_000);
        assert!(m.runs(t0 + 2_500_000_000));
        assert!(!m.runs(t0 + 4_500_000_000));
    }

    /// On site time, blocks sit on an exact grid of site time in frames: 375 blocks of 128
    /// at 48 kHz are exactly 1 s, and two pacers anchored apart share their edges.
    #[test]
    fn site_block_edges_are_an_exact_grid() {
        let m = Mapping {
            mono_ns: 0,
            site_ns: 1_761_400_000_123_456_789,
            rate: 1.0,
        };
        let on_site = |at: f64| {
            let mut p = Pacer::new("test", "card", 128, 48_000, None);
            p.mapping = Some(m);
            p.source = Source::Site;
            p.anchor_at(0, at);
            p
        };
        let p = on_site(12_345.0);
        assert_eq!(p.site_anchor % 128, 0);
        let edge = p.site_ns(p.site_anchor);
        assert!(edge >= m.site(12_345) && edge < m.site(12_345) + 2_666_667);
        assert_eq!(p.site_ns(p.site_frames(375)) - edge, 1_000_000_000);
        let q = on_site(12_345.0 + 1000.4 * p.block_ns);
        let apart = q.site_anchor - p.site_anchor;
        assert_eq!(apart % 128, 0);
        assert_eq!(p.at((apart / 128) as u64), q.at(0), "the same edge");
    }

    /// A video frame is a block too (the switcher's frame clock): `den` at a rate of `num`.
    /// At 60000/1001 a second, 60,000 frames are exactly 1001 s of site time, and two
    /// clocks started apart make their frames at the same moments.
    #[test]
    fn video_frames_sit_on_the_sites_grid() {
        let m = Mapping {
            mono_ns: 0,
            site_ns: 1_761_400_000_123_456_789,
            rate: 1.0,
        };
        let on_site = |at: f64| {
            let mut p = Pacer::new("test", "card", 1001, 60_000, None);
            p.mapping = Some(m);
            p.source = Source::Site;
            p.anchor_at(0, at);
            p
        };
        let p = on_site(12_345.0);
        assert!((p.block_ns - 16_683_333.33).abs() < 1.0, "{}", p.block_ns);
        let edge = p.site_ns(p.site_anchor);
        assert_eq!(p.site_ns(p.site_frames(60_000)) - edge, 1_001_000_000_000);
        let q = on_site(12_345.0 + 777.3 * p.block_ns);
        let apart = q.site_anchor - p.site_anchor;
        assert_eq!(apart % 1001, 0);
        assert_eq!(p.at((apart / 1001) as u64), q.at(0), "the same frame edge");
    }

    /// Site time stepping forward goes on from now (said once by `stepped`), not a skip of
    /// its blocks read as falling behind; a mapping no longer heard is kept.
    #[test]
    fn a_forward_step_of_site_time_goes_on_from_now() {
        let now = mono_ns();
        let m = Mapping {
            mono_ns: now,
            site_ns: 1_761_400_000_000_000_000,
            rate: 1.0,
        };
        let mut p = Pacer::new("test", "card", 128, 48_000, None);
        p.mapping = Some(m);
        p.source = Source::Site;
        p.anchor_at(0, now as f64);
        // A small move of the mapping: no step.
        let nudged = Mapping {
            site_ns: m.site_ns + 1_000,
            ..m
        };
        p.heard(Some(nudged), 10, now);
        assert!(!p.stepped());
        // 200 ms forward: block 10 would be long past.
        let stepped = Mapping {
            site_ns: m.site_ns + 200_000_000,
            ..m
        };
        p.heard(Some(stepped), 10, now);
        assert!(p.stepped());
        assert!(!p.stepped(), "said once");
        let at = p.at(10);
        assert!(at >= now as f64 - 1.0 && at < now as f64 + p.block_ns + 1.0, "{at}");
        // No mapping heard: the last one kept.
        p.heard(None, 11, now);
        assert_eq!(p.mapping, Some(stepped));
    }

    /// Site time followed before its first mapping was kept: the mapping, once heard,
    /// anchors the blocks near when they were due, not at site time's start (decades ago).
    #[test]
    fn site_time_followed_without_a_mapping_is_anchored_by_the_first_one() {
        let now = mono_ns();
        let mut p = Pacer::new("test", "card", 128, 48_000, None);
        p.switch(Source::Site, 10, now as f64);
        assert_eq!(p.mapping, None);
        let m = Mapping {
            mono_ns: now,
            site_ns: 1_761_400_000_000_000_000,
            rate: 1.0,
        };
        p.heard(Some(m), 11, now);
        let at = p.at(11);
        let near = now as f64 + p.block_ns;
        assert!((at - near).abs() < 2.0 * p.block_ns, "{at} against {near}");
        assert!(!p.stepped());
    }

    /// A frame clock at 30 a second on site time, the site clock taken away (the Node's
    /// clock off, or the Node gone) and brought back: on its own clock within a second of
    /// losing it, on site time within a second of having it again; never a frame early,
    /// and at most one frame's wait at each change; back on site time, every frame on a
    /// whole frame of site time.
    #[test]
    fn site_time_taken_away_and_back_changes_without_a_jump() {
        let t0 = mono_ns() + 2_000_000_000;
        let mut p = Pacer::new("test", "card", 1, 30, None);
        p.set_site_only(true);
        p.anchor = (0, t0 as f64);
        let m = Mapping {
            mono_ns: t0,
            site_ns: 1_761_400_000_123_456_789,
            rate: 1.0,
        };
        let period = 1e9 / 30.0;
        let mut k = 0u64;
        let mut last = p.due_at(k, t0, Some(m));
        assert_eq!(p.source(), Source::Site);
        // Each frame looked at when the one before was due.
        let mut run = |p: &mut Pacer, frames: u64, site: Option<Mapping>| -> Vec<f64> {
            (0..frames)
                .map(|_| {
                    k += 1;
                    let at = p.due_at(k, last, site);
                    let gap = (at - last) as f64;
                    last = at;
                    gap
                })
                .collect()
        };
        let on_site = run(&mut p, 30, Some(m));
        assert!(on_site.iter().all(|g| (g - period).abs() < 2.0), "{on_site:?}");
        // Taken away: its own clock within a second, the frames as they were.
        let away = run(&mut p, 40, None);
        assert_eq!(p.source(), Source::Own);
        assert_eq!(p.source_name(), "own");
        assert!(away.iter().all(|g| (g - period).abs() < 2.0), "{away:?}");
        // Back: site time within a second; at most a frame's wait at the change.
        let back = run(&mut p, 40, Some(m));
        assert_eq!(p.source(), Source::Site);
        assert!(
            back.iter().all(|g| *g > period - 2.0 && *g < 2.0 * period + 2.0),
            "{back:?}"
        );
        assert!(back.iter().filter(|g| (*g - period).abs() >= 2.0).count() <= 1);
        // On the site's grid again: a whole frame of site time.
        let site = m.site(last) * 30;
        let off = site.rem_euclid(1_000_000_000);
        assert!(off.min(1_000_000_000 - off) <= 60, "{off}");
    }

    use crate::ptp::Ns;

    /// A site clock's mapping running `ppm` fast from site time `site_ns` at monotonic 0.
    fn mapping_at(site_ns: Ns, ppm: f64) -> Mapping {
        Mapping {
            mono_ns: 0,
            site_ns,
            rate: 1.0 + ppm * 1e-6,
        }
    }

    const TEN_MS: i64 = 10_000_000;

    /// A stopwatch looked at every 10 ms from `from` for `looks` looks, with the mapping
    /// `mapping(i)` heard at look `i`: each look's step of its time (ns).
    fn run_site_rate(
        s: &mut SiteRate,
        from: i64,
        looks: i64,
        mapping: impl Fn(i64) -> Option<Mapping>,
    ) -> Vec<i64> {
        let mut steps = Vec::new();
        let mut was = s.paced;
        for i in 1..=looks {
            s.elapsed_at(from + i * TEN_MS, mapping(i));
            steps.push(s.paced - was);
            was = s.paced;
        }
        steps
    }

    /// No site clock: its time is this machine's, and a wait is the same on both.
    #[test]
    fn site_rate_without_a_site_clock_runs_at_its_own_rate() {
        let mut s = SiteRate::new_at(5_000);
        assert_eq!(
            s.elapsed_at(5_000 + 1_000_000_000, None),
            std::time::Duration::from_secs(1)
        );
        assert_eq!(
            s.elapsed_at(5_000 + 3_000_000_000, None),
            std::time::Duration::from_secs(3)
        );
        assert_eq!(s.source_name(), "own");
        let wait = s.until_at(
            5_000 + 3_000_000_000,
            None,
            std::time::Duration::from_millis(3_020),
        );
        assert_eq!(wait, std::time::Duration::from_millis(20));
        let past = s.until_at(5_000 + 3_000_000_000, None, std::time::Duration::from_secs(2));
        assert!(past.is_zero());
    }

    /// A site clock 100 ppm fast: its time runs 100 ppm fast, and a wait in its time is
    /// 100 ppm shorter on this machine's clock.
    #[test]
    fn site_rate_follows_the_site_clock_s_rate() {
        let m = mapping_at(1_761_400_000_000_000_000, 100.0);
        let mut s = SiteRate::new_at(0);
        s.elapsed_at(0, Some(m));
        run_site_rate(&mut s, 0, 1000, |_| Some(m));
        assert_eq!(s.source_name(), "site");
        let want = 10_000_000_000.0 * 1.0001;
        assert!((s.paced as f64 - want).abs() < 2.0, "{}", s.paced);
        let now = std::time::Duration::from_nanos(s.paced as u64);
        let wait = s.until_at(
            1000 * TEN_MS,
            Some(m),
            now + std::time::Duration::from_nanos(100_010_000),
        );
        assert!(
            (wait.as_nanos() as i64 - 100_000_000).abs() < 2,
            "{wait:?}"
        );
    }

    /// The site clock lost (its own rate meanwhile) and heard again, from another mapping:
    /// its time goes on without a jump.
    #[test]
    fn site_rate_lost_and_regained_does_not_jump() {
        let m = mapping_at(1_761_400_000_000_000_000, 100.0);
        // Heard again 3 s off the first (a new grandmaster).
        let again = mapping_at(1_761_400_003_000_000_000, 100.0);
        let mut s = SiteRate::new_at(0);
        let steps = run_site_rate(&mut s, 0, 300, |i| match i {
            1..=100 => Some(m),
            101..=200 => None,
            _ => Some(again),
        });
        for (i, step) in steps.iter().enumerate() {
            assert!(
                (*step - TEN_MS).abs() <= 1_001,
                "look {}: {step} ns",
                i + 1
            );
        }
        // 100 looks lost and the first of each run on its own rate: 102 at its own rate,
        // 198 at the site's.
        let want = 102.0 * TEN_MS as f64 + 198.0 * TEN_MS as f64 * 1.0001;
        assert!((s.paced as f64 - want).abs() < 200.0, "{} vs {want}", s.paced);
    }

    /// Site time stepping a second forward, then back: neither counted, its time never
    /// jumps nor goes back.
    #[test]
    fn site_rate_ignores_a_step_of_site_time() {
        let m = mapping_at(1_761_400_000_000_000_000, 0.0);
        let ahead = mapping_at(1_761_400_001_000_000_000, 0.0);
        let mut s = SiteRate::new_at(0);
        s.elapsed_at(0, Some(m));
        let steps = run_site_rate(&mut s, 0, 300, |i| match i {
            1..=100 => Some(m),
            101..=200 => Some(ahead),
            _ => Some(m),
        });
        assert!(steps.iter().all(|&d| d == TEN_MS), "{steps:?}");
        assert_eq!(s.source_name(), "site");
        assert_eq!(s.paced, 300 * TEN_MS);
    }
}
