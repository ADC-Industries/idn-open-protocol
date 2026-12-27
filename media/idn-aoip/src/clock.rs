//! Media time from the Node's site clock (idn-aoip-device.md §8.1: the device needs no
//! PTP of its own; media time = site time × rate). The Node's mapping is followed every
//! 100 ms; the clock unusable for 2 s is "lost": nothing is sent and the heartbeat says
//! no clock until it is back. A Node that says nothing at all for 30 s (it sends its clock
//! every 10 s) leaves the clock not followed: said, the sound goes on by the last mapping,
//! and after ten minutes, when that may be off by a block, the clock is lost.

use idn_aoip_device::engine::MediaClock;
use idn_open_protocol::ptp::Mapping;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

static RATE_HZ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(48_000);

/// The device's sample rate (44.1, 48 or 96 kHz, from IDN: `--rate`, `idn-node.md`
/// §N.40, idn-aoip-device.md §1.5): set once at the start.
pub fn rate() -> u32 {
    RATE_HZ.load(Ordering::Relaxed)
}

/// Sets the device's rate (one of IDN's; others are left as they were).
pub fn set_rate(hz: u32) {
    if idn_open_protocol::node::rate::valid(hz) {
        RATE_HZ.store(hz, Ordering::Relaxed);
    }
}

/// Samples of a millisecond at the device's rate (44, 48 or 96: blocks of about 1 ms).
pub fn ms() -> u64 {
    u64::from(rate()) / 1000
}

/// How long the site clock may be unusable before both ways go silent.
pub const LOST_AFTER: Duration = Duration::from_secs(2);

/// The Node not heard for this long: the clock isn't followed any more.
const UNHEARD: Duration = Duration::from_secs(30);
/// And for this long: the last mapping is given up, both ways silent (a part in a million
/// off is 0.6 ms by then).
const LET_GO: Duration = Duration::from_secs(600);

/// What the clock last heard is still good for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// The Node says it: followed.
    Followed,
    /// The Node says nothing: the last mapping goes on.
    Unheard,
    /// Not usable: none, or the last one too old.
    None,
}

/// What a clock heard `age_ns` ago (`None`: none usable) is good for.
fn hold(age_ns: Option<i64>) -> Hold {
    match age_ns {
        Some(a) if a < UNHEARD.as_nanos() as i64 => Hold::Followed,
        Some(a) if a < LET_GO.as_nanos() as i64 => Hold::Unheard,
        _ => Hold::None,
    }
}

/// The site clock as this program follows it.
#[derive(Default)]
pub struct SiteClock {
    mapping: RwLock<Option<Mapping>>,
    pub lost: AtomicBool,
    /// The Node hasn't been heard for [`UNHEARD`]: the last mapping goes on, unfollowed.
    pub unheard: AtomicBool,
    /// The leader's PTP clock identity (for the clock status a controller asks for).
    pub leader: RwLock<Option<[u8; 8]>>,
}

impl SiteClock {
    /// Site time now (TAI, ns), `None` without a usable clock.
    pub fn site_ns(&self) -> Option<i128> {
        if self.lost.load(Ordering::Relaxed) {
            return None;
        }
        let m = (*self.mapping.read().ok()?)?;
        Some(m.site(idn_open_protocol::ptp::mono_ns()))
    }

    /// The media time now and the moment (monotonic, ns) its sample began: what a block's
    /// own moment is counted from. `None` without a usable clock.
    pub fn sample_now(&self) -> Option<(u64, i64)> {
        if self.lost.load(Ordering::Relaxed) {
            return None;
        }
        let m = (*self.mapping.read().ok()?)?;
        let mono = idn_open_protocol::ptp::mono_ns();
        let site = m.site(mono);
        let at = media_at(site);
        let began = i128::from(at) * 1_000_000_000 / i128::from(rate());
        Some((at, mono - (site - began).clamp(0, 1_000_000) as i64))
    }

    /// The clock as the Node says it now, written only when it changed: the sound threads
    /// read it at every wake.
    fn set(&self, mapping: Mapping, leader: Option<[u8; 8]>) {
        let same = self.mapping.read().is_ok_and(|m| *m == Some(mapping));
        if !same && let Ok(mut w) = self.mapping.write() {
            *w = Some(mapping);
        }
        let same = self.leader.read().is_ok_and(|l| *l == leader);
        if !same && let Ok(mut l) = self.leader.write() {
            *l = leader;
        }
    }

    /// Whether the clock is usable and the Node still says it (what other equipment is
    /// told of this device's clock).
    pub fn followed(&self) -> bool {
        !self.unheard.load(Ordering::Relaxed) && self.site_ns().is_some()
    }

    /// Its state in a word or two, for the status line.
    pub fn state(&self) -> &'static str {
        match (self.site_ns().is_some(), self.followed()) {
            (_, true) => "usable",
            (true, false) => "not followed",
            (false, false) => "not usable",
        }
    }

    /// Follows the Node's clock until `stop` (the thread returned).
    pub fn follow(
        self: &Arc<SiteClock>,
        stop: Arc<AtomicBool>,
    ) -> std::io::Result<std::thread::JoinHandle<()>> {
        let me = self.clone();
        std::thread::Builder::new()
            .name("idn-aoip-clock".into())
            .spawn(move || {
                let mut last_usable = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    let heard = idn_open_protocol::node::clock::heard_mapping();
                    let now = idn_open_protocol::ptp::mono_ns();
                    let held = hold(heard.map(|h| h.age_ns(now)));
                    let unheard = held == Hold::Unheard;
                    if held != Hold::None && me.unheard.swap(unheard, Ordering::Relaxed) != unheard
                    {
                        if unheard {
                            eprintln!(
                                "idn-aoip: the Node hasn't said its site clock for {} s: not followed; the sound goes on by the last one, silent after {} min of it",
                                UNHEARD.as_secs(),
                                LET_GO.as_secs() / 60
                            );
                        } else {
                            println!("site clock: the Node says it again; followed");
                        }
                    }
                    if let Some(h) = heard.filter(|_| held != Hold::None) {
                        last_usable = Instant::now();
                        me.set(
                            h.mapping,
                            idn_open_protocol::node::clock::ptp_grandmaster()
                                .and_then(|gm| clock_identity(&gm)),
                        );
                        if me.lost.swap(false, Ordering::Relaxed) {
                            println!("site clock: back; sound on again");
                        }
                    } else if last_usable.elapsed() >= LOST_AFTER
                        && !me.lost.swap(true, Ordering::Relaxed)
                    {
                        eprintln!(
                            "idn-aoip: the Node's site clock isn't usable (the Node stopped, or it has no leader): silent both ways until it is back"
                        );
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
    }

    /// Waits up to 30 s for a usable clock (at start).
    pub fn wait_usable(&self) -> Result<(), String> {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(m) = idn_open_protocol::node::clock::usable_mapping() {
                if let Ok(mut w) = self.mapping.write() {
                    *w = Some(m);
                }
                return Ok(());
            }
            if Instant::now() > until {
                return Err(
                    "the Node's site clock isn't usable (not locked to a leader within 30 s)"
                        .into(),
                );
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

impl MediaClock for SiteClock {
    fn now(&self) -> Option<u64> {
        self.site_ns().map(media_at)
    }
}

/// Media time (samples) at site time `site_ns`.
pub fn media_at(site_ns: i128) -> u64 {
    ((site_ns.max(0) as u128) * u128::from(rate()) / 1_000_000_000) as u64
}

/// An IDN timestamp (100 ns since 1970, UTC) for media time `t`.
pub fn idn_timestamp(t: u64) -> i64 {
    let site = (u128::from(t) * 1_000_000_000 / u128::from(rate())) as i64;
    (site - idn_open_protocol::ptp::UTC_OFFSET_S as i64 * 1_000_000_000) / 100
}

/// A PTP clock identity ("aa-bb-…" or hex) as its 8 bytes.
pub fn clock_identity(text: &str) -> Option<[u8; 8]> {
    let hex: String = text.chars().filter(char::is_ascii_hexdigit).collect();
    idn_common::hex::unhex(&hex)?.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Node that says nothing: the last clock goes on unfollowed, then is given up. The
    /// Node says it every 10 s, whatever clock it is.
    #[test]
    fn a_clock_unheard_is_not_followed_and_later_let_go() {
        let s = 1_000_000_000;
        assert_eq!(hold(None), Hold::None);
        assert_eq!(hold(Some(0)), Hold::Followed);
        assert_eq!(hold(Some(29 * s)), Hold::Followed);
        assert_eq!(hold(Some(30 * s)), Hold::Unheard);
        assert_eq!(hold(Some(599 * s)), Hold::Unheard);
        assert_eq!(hold(Some(600 * s)), Hold::None);
    }

    /// The sample playing now began at most a sample ago, whatever the clock's rate and
    /// place; none without a clock.
    #[test]
    fn the_sample_now_and_when_it_began() {
        let c = SiteClock::default();
        assert_eq!(c.sample_now(), None);
        let mapping = Mapping {
            mono_ns: idn_open_protocol::ptp::mono_ns(),
            site_ns: 1_700_000_000_123_456_789,
            rate: 1.000_05,
        };
        c.set(mapping, None);
        let before = idn_open_protocol::ptp::mono_ns();
        let (at, began) = c.sample_now().unwrap();
        let after = idn_open_protocol::ptp::mono_ns();
        assert!(began >= before - 22_700 && began <= after);
        // A nanosecond's rounding aside, that sample is the one of the moment it began.
        assert_eq!(media_at(mapping.site(began + 10)), at);
        c.lost.store(true, Ordering::Relaxed);
        assert_eq!(c.sample_now(), None);
    }

    #[test]
    fn media_time_and_timestamps() {
        let now: i128 = 1_700_000_000_123_456_789;
        let t = media_at(now);
        assert_eq!(t, (now as u128 * 48_000 / 1_000_000_000) as u64);
        // The timestamp is the media time's site time as UTC.
        let back =
            idn_timestamp(t) * 100 + idn_open_protocol::ptp::UTC_OFFSET_S as i64 * 1_000_000_000;
        assert!((now as i64 - back).abs() < 20_834);
        assert_eq!(
            clock_identity("00-1d-c1-ff-fe-0a-0b-0c"),
            Some([0, 0x1d, 0xc1, 0xff, 0xfe, 0x0a, 0x0b, 0x0c])
        );
        assert_eq!(clock_identity("nope"), None);
    }
}
