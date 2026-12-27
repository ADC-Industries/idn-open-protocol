//! Output clocks: timestamps now, and timecodes for pictures and for sound sent on its
//! own.

use super::*;
use crate::audio::pace::SiteRate;

/// Now as a frame's timestamp (100 ns since 1970, UTC), on the clock the outputs stamp
/// with by default: for a program that stamps frames with the moment they were made rather
/// than sent ([`PlanarFrame::timestamp`]).
pub fn timestamp_now() -> i64 {
    now_100ns()
}

/// A moment on this machine's monotonic clock ([`crate::ptp::mono_ns`]) as a frame's
/// timestamp, on the clock [`timestamp_now`] gives: for a picture or sound stamped with
/// the moment it was captured rather than the moment it is sent (a device's or the
/// desktop's capture time, a picture that arrived before it was decoded). Site time at
/// that moment while the machine's site clock is usable, else the system's clock less
/// the time since. A moment still to come is taken as now: a stamp is never in the
/// future. `timestamp_at(mono_ns())` is [`timestamp_now`].
pub fn timestamp_at(mono_ns: i64) -> i64 {
    let now = crate::ptp::mono_ns();
    stamp_at(
        mono_ns,
        now,
        crate::node::clock::usable_mapping(),
        system_100ns,
    )
}

/// [`timestamp_at`] for the moment `age` ago (a picture that waited `age` since it was
/// captured).
pub fn timestamp_ago(age: std::time::Duration) -> i64 {
    let age = age.as_nanos().min(i64::MAX as u128) as i64;
    timestamp_at(crate::ptp::mono_ns().saturating_sub(age))
}

/// [`timestamp_at`] given the monotonic time now, the site clock's mapping when it is
/// usable, and the system's clock now (100 ns since 1970; asked only without a
/// mapping).
pub(super) fn stamp_at(
    mono: i64,
    now: i64,
    mapping: Option<crate::ptp::Mapping>,
    system_now: impl FnOnce() -> i64,
) -> i64 {
    let mono = mono.min(now);
    match mapping {
        Some(m) => site_100ns(m.site(mono)),
        None => system_now() + left_over(now) - (now - mono) / 100,
    }
}

/// Now as a frame's timestamp (100 ns since 1970, UTC): site time while the machine's
/// site clock is usable (spec/extensions/idn-clock.md §C.3), so timestamps from every
/// machine of the site compare; else the system's clock.
pub(super) fn now_100ns() -> i64 {
    let mono = crate::ptp::mono_ns();
    if let Some(m) = crate::node::clock::usable_mapping() {
        let site = site_100ns(m.site(mono));
        note_site(site, mono);
        return site;
    }
    system_100ns() + left_over(mono)
}

/// How far site time was from the system's clock when it was last usable (100 ns), and
/// when that was noted (monotonic ns; 0: never).
static APART: Mutex<(i64, i64)> = Mutex::new((0, 0));

/// Site time `site` (as a timestamp) at monotonic `mono`: how far it is from the
/// system's clock, noted once a second.
fn note_site(site: i64, mono: i64) {
    let mut a = APART.lock_ok();
    if a.1 == 0 || mono - a.1 >= 1_000_000_000 {
        *a = (site - system_100ns(), mono);
    }
}

/// Without a usable site clock: what is left of the distance between site time and the
/// system's clock, added to the system's so that timestamps don't step when the site
/// clock goes (a machine whose system clock was 200 ms off the site's stepped every
/// timestamp by that; receivers showed late or held pictures until they measured
/// again). It runs out at 500 ppm: 200 ms of it in under 7 minutes.
fn left_over(mono: i64) -> i64 {
    let (apart, at) = *APART.lock_ok();
    // More than 2 s apart (a site whose leader keeps a time of its own, as network
    // audio equipment does): the step, as before. Receivers take one that large as a
    // clock step and measure again (§E.14.3); held, it would take hours to run out.
    if at == 0 || apart.abs() > 20_000_000 {
        return 0;
    }
    slewed(apart, mono.saturating_sub(at))
}

/// `apart` (100 ns) after `age` ns, run down towards zero at 500 ppm.
pub(super) fn slewed(apart: i64, age: i64) -> i64 {
    let gone = age.max(0) / 100 / 2000;
    apart.signum() * (apart.abs() - gone).max(0)
}

/// Site time (TAI ns since the PTP epoch) as a frame's timestamp: UTC, 100 ns units.
fn site_100ns(site: crate::ptp::Ns) -> i64 {
    ((site - crate::ptp::UTC_OFFSET_S as i128 * 1_000_000_000) / 100) as i64
}

/// The system's clock now, 100 ns since 1970.
fn system_100ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64 / 100)
}

/// The metadata for a frame or audio block stamped with [`now_100ns`] (or the caller's
/// [`timestamp_now`]): the site clock's tag (`<x_idn_clock gm="…"/>`,
/// spec/extensions/idn-clock.md §C.3) while the machine's site clock is usable, so
/// receivers on the same grandmaster take its timestamp as their own site time (§C.4,
/// §E.14.3); else `None`. The tag's text is built once per grandmaster, the clock's lock
/// taken only then: each frame gets a copy of it.
pub(super) fn clock_tag() -> Option<String> {
    use crate::node::clock::{gm_mark, grandmaster, usable_gm_mark};
    static TAG: Mutex<Option<(u64, String)>> = Mutex::new(None);
    let mark = usable_gm_mark()?;
    if let Some((of, tag)) = &*TAG.lock_ok()
        && *of == mark
    {
        return Some(tag.clone());
    }
    let gm = grandmaster()?;
    let tag = crate::ext::clock_metadata(&gm);
    *TAG.lock_ok() = Some((gm_mark(&gm), tag.clone()));
    Some(tag)
}

/// An output's clock: what the timecodes the library makes for its pictures and sound
/// (when the caller gives none) are read from, video and audio alike, for the output's
/// whole life (100 ns units, as timestamps).
///
/// It starts at the output's timestamp then ([`now_100ns`]): site time when the
/// machine's site clock is usable at that moment, else the system's clock. From there it
/// runs as a [`SiteRate`] stopwatch: at the site clock's rate while it is usable, else at
/// this machine's own, never jumping and never going back: not when the site clock
/// becomes usable later, not when it is lost, not when site time steps (each counts this
/// machine's time for the moment it happens).
///
/// So two outputs, on one machine or on two machines of the site, whose clocks started
/// while their machine's site clock was usable read the same time at the same moment (to
/// the site clock's precision), however far apart they started, for as long as
/// both machines' site clocks stay usable without a step: a picture or block made at the
/// same moment gets the same timecode on both (within the smoothing [`clock_tc`] does:
/// about an eighth of a frame for pictures; sound counted by its samples follows the
/// clock within 50 ms). It does not hold for an output started without a usable site
/// clock (it reads the system's clock at its start plus the time since: as far from site
/// time as the system's clock was then, for its life), nor once a machine lost its site
/// clock or saw site time step (its outputs keep counting from where they were, as far
/// from site time as that leaves them, until they start again). A restarted output
/// starts afresh.
pub(super) struct OutputClock {
    /// The timecode it started at.
    start: i64,
    /// Its time since it started.
    run: Mutex<SiteRate>,
}

impl OutputClock {
    /// A clock started now.
    pub(super) fn new() -> OutputClock {
        let mut run = SiteRate::new();
        // Looked at once now, so that its first stretch already runs at the site's rate
        // (the first look counts this machine's time: it has no site time to compare).
        run.elapsed();
        OutputClock {
            start: now_100ns(),
            run: Mutex::new(run),
        }
    }

    /// Its time at `at` (a moment now or before; one before its start reads its start).
    pub(super) fn at(&self, at: Instant) -> i64 {
        let mut run = self.run.lock_ok();
        let age = Instant::now().saturating_duration_since(at);
        tc_at(self.start, run.elapsed(), age)
    }

    /// Its time now.
    pub(super) fn now(&self) -> i64 {
        let run = self.run.lock_ok().elapsed();
        tc_at(self.start, run, std::time::Duration::ZERO)
    }
}

/// The time on a clock started at `start` that reads `run` now, `age` ago: never before
/// `start`.
pub(super) fn tc_at(start: i64, run: std::time::Duration, age: std::time::Duration) -> i64 {
    let since = run.saturating_sub(age).as_nanos() / 100;
    start.saturating_add(since.min(i64::MAX as u128) as i64)
}

/// A timecode on an output's clock: its reading `t` (100 ns units, [`OutputClock`]), or
/// `expected` (the previous one plus its duration) when that is within `tolerance` of it.
/// Steady streams so get evenly spaced timecodes despite jitter in when frames are handed
/// over, while a pause in sending shows as a gap instead of shifting everything after it
/// (frame counting lost 0.1–0.35 s per pause, lab L2).
///
/// Beyond `band` of the clock (but within `tolerance`), the timecode moves a quarter of
/// the excess towards it: a stream sent at another rate than its label says (30 fps
/// labelled 29.97) then follows the clock within about `band`, instead of drifting half a
/// frame and jumping back. `band` = `tolerance` keeps exact spacing (audio sample
/// counts). Only differences are taken: a clock reading site time (about 1.7 × 10¹⁷)
/// is as safe as one counting from 0.
pub(super) fn clock_tc(t: i64, expected: Option<i64>, tolerance: i64, band: i64) -> i64 {
    match expected {
        Some(e) if (t - e).abs() <= tolerance => {
            let off = t - e;
            e + (off - off.clamp(-band, band)) / 4
        }
        _ => t,
    }
}

impl AudioClock {
    /// The timecode right after the samples so far, exact (100 ns units).
    pub(super) fn next(&self) -> i64 {
        self.base + (self.samples as i128 * 10_000_000 / self.rate.max(1) as i128) as i64
    }
}
