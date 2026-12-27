//! The site clock as programs see it (spec/extensions/idn-clock.md §C.3): the machine's
//! IDN Node runs PTP ([`crate::ptp`]) and tells its programs how this machine's monotonic
//! clock maps to site time, in a `<clock>` element when they connect and whenever the
//! mapping moves.
//!
//! ```xml
//! <clock state="slave" locked="true" gm="00-1d-…" offset_ns="-120" delay_ns="35000"
//!        domain="0" ports="319/320"><map mono_ns="…" site_ns="…" rate="1.000012"/></clock>
//! ```
//! `state` is also `master`, `listening`, `faulty`, `off` (no clock at all) or `machine`
//! (no PTP: the machine's own clock, its grandmaster `machine-…`; with `error` when PTP's
//! sockets couldn't be opened).

use crate::ptp::{Mapping, Ns, State, Status, identity_str, mono_ns};
use crate::xml::Element;
use idn_common::sync::RwLockOk as _;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering, fence};

/// The clock as a program last heard it from the Node.
#[derive(Debug, Clone, PartialEq)]
pub struct ClockInfo {
    /// `master`, `slave`, `listening`, `faulty`, `off` or `error`.
    pub state: String,
    /// A slave whose offset has been within the limit for 10 s.
    pub locked: bool,
    /// The grandmaster's clock identity, `aa-bb-…`.
    pub grandmaster: String,
    /// The offset from the master the servo sees, ns.
    pub offset_ns: f64,
    /// The path delay to the master, ns.
    pub delay_ns: f64,
    /// Monotonic time to site time.
    pub mapping: Option<Mapping>,
}

/// Whether a clock in `state` (a `<clock>` element's, empty when it says none) runs without the
/// lock it should have: PTP follows another clock, or looks for one. Not one that is off or
/// couldn't start, nor the machine's own or a master, which have nothing to lock to.
pub fn runs_unlocked(state: &str, locked: bool) -> bool {
    !locked && !matches!(state, "" | "off" | "error" | "machine" | "master")
}

impl ClockInfo {
    /// Master, a locked slave, or this machine's own clock (no PTP: programs here share
    /// it), with a mapping: site time can be trusted.
    pub fn usable(&self) -> bool {
        self.mapping.is_some()
            && (self.state == "master"
                || self.state == "machine"
                || (self.state == "slave" && self.locked))
    }

    /// [`usable`](Self::usable), and the site's clock: PTP (master, or a locked slave),
    /// not this machine's own clock given in its place (state `machine`, the Node's clock
    /// off or its PTP unable to run). For what follows the site's time only while there
    /// is one (the switcher's frame clock: its own clock otherwise).
    pub fn site_usable(&self) -> bool {
        self.usable() && self.state != "machine"
    }

    /// How far the mapping's rate (site time per tick of this machine's monotonic clock)
    /// is off 1.0, in parts per million: positive, site time runs faster than the machine's
    /// clock. `None` without a mapping.
    pub fn rate_ppm(&self) -> Option<f64> {
        self.mapping.map(|m| (m.rate - 1.0) * 1e6)
    }

    /// The element for a clock's status (the Node).
    pub fn element(s: &Status, domain: u8, ports: (u16, u16)) -> Element {
        let mut e = Element::new("clock")
            .with_attr("state", s.state.name())
            .with_attr("locked", if s.state.usable() { "true" } else { "false" })
            .with_attr("gm", &identity_str(&s.grandmaster))
            .with_attr("offset_ns", &format!("{:.0}", s.offset_ns))
            .with_attr("delay_ns", &format!("{:.0}", s.delay_ns))
            .with_attr("domain", &domain.to_string())
            .with_attr("ports", &format!("{}/{}", ports.0, ports.1));
        if s.two_domains {
            e = e.with_attr("two_domains", "true");
        }
        if s.state != State::Faulty {
            let m = s.mapping;
            e = e.with_child(
                Element::new("map")
                    .with_attr("mono_ns", &m.mono_ns.to_string())
                    .with_attr("site_ns", &m.site_ns.to_string())
                    .with_attr("rate", &format!("{:.12}", m.rate)),
            );
        }
        e
    }

    /// From a `<clock>` element.
    pub fn from_element(e: &Element) -> ClockInfo {
        // Finite or 0: "NaN" and "inf" parse, and a NaN couldn't go out in JSON and back.
        let num = |k: &str| {
            e.attr(k)
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
        };
        let mapping = e.children_named("map").next().and_then(|m| {
            Some(Mapping {
                mono_ns: m.attr("mono_ns")?.parse().ok()?,
                site_ns: m.attr("site_ns")?.parse().ok()?,
                rate: m
                    .attr("rate")?
                    .parse()
                    .ok()
                    .filter(|r: &f64| (0.99..1.01).contains(r))?,
            })
        });
        ClockInfo {
            state: e.attr("state").unwrap_or("").to_owned(),
            locked: e.attr("locked") == Some("true"),
            grandmaster: e.attr("gm").unwrap_or("").to_owned(),
            offset_ns: num("offset_ns"),
            delay_ns: num("delay_ns"),
            mapping,
        }
    }
}

/// The clock as last heard, and when ([`mono_ns`]): the Node sends it at least every 10 s.
struct Heard {
    info: ClockInfo,
    at: i64,
}

static HEARD: RwLock<Option<Heard>> = RwLock::new(None);

/// [`HEARD`]'s numbers for the sound's threads, which read them several times a block: a
/// read waits for nobody. (A writer waiting for one slow reader of the lock held up every
/// clock and lane behind it.) Written with `HEARD` held for writing.
static QUICK: Quick = Quick::new();

/// Two copies of the numbers, one read while the other is written.
struct Quick {
    /// The copy to read.
    at: AtomicUsize,
    copies: [Copied; 2],
}

struct Copied {
    /// Odd while it is written.
    turn: AtomicU64,
    words: [AtomicU64; WORDS],
}

const WORDS: usize = 7;

/// What [`Quick`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
struct Numbers {
    /// The mapping, when site time is usable ([`ClockInfo::usable`]).
    mapping: Option<Mapping>,
    /// When it was heard.
    at: i64,
    /// [`ClockInfo::site_usable`].
    ptp: bool,
    /// The grandmaster ([`gm_mark`]).
    gm: u64,
}

impl Numbers {
    fn of(h: &Heard) -> Numbers {
        Numbers {
            mapping: h.info.mapping.filter(|_| h.info.usable()),
            at: h.at,
            ptp: h.info.site_usable(),
            gm: gm_mark(&h.info.grandmaster),
        }
    }

    fn words(&self) -> [u64; WORDS] {
        let m = self.mapping.unwrap_or(Mapping {
            mono_ns: 0,
            site_ns: 0,
            rate: 1.0,
        });
        [
            u64::from(self.mapping.is_some()) | (u64::from(self.ptp) << 1),
            m.mono_ns as u64,
            m.site_ns as u64,
            (m.site_ns >> 64) as u64,
            m.rate.to_bits(),
            self.at as u64,
            self.gm,
        ]
    }

    fn from_words(w: [u64; WORDS]) -> Numbers {
        Numbers {
            mapping: (w[0] & 1 != 0).then(|| Mapping {
                mono_ns: w[1] as i64,
                site_ns: ((w[3] as i64 as Ns) << 64) | w[2] as Ns,
                rate: f64::from_bits(w[4]),
            }),
            at: w[5] as i64,
            ptp: w[0] & 2 != 0,
            gm: w[6],
        }
    }
}

impl Quick {
    const fn new() -> Quick {
        Quick {
            at: AtomicUsize::new(0),
            copies: [const {
                Copied {
                    turn: AtomicU64::new(0),
                    words: [const { AtomicU64::new(0) }; WORDS],
                }
            }; 2],
        }
    }

    /// One writer at a time (the caller holds [`HEARD`] for writing).
    fn put(&self, n: Numbers) {
        let next = 1 - self.at.load(Ordering::Relaxed);
        let c = &self.copies[next];
        let turn = c.turn.load(Ordering::Relaxed);
        c.turn.store(turn.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        for (to, w) in c.words.iter().zip(n.words()) {
            to.store(w, Ordering::Relaxed);
        }
        c.turn.store(turn.wrapping_add(2), Ordering::Release);
        self.at.store(next, Ordering::Release);
    }

    /// The numbers last put. (Read again only when one was put meanwhile: a writer
    /// stopped half-way holds up nobody, the other copy is whole.) Never older than what
    /// an earlier call gave: the copy read must still be the one to read afterwards. A
    /// copy written whole but not yet named as the one to read was given once, and the
    /// one before it by the next call.
    fn get(&self) -> Numbers {
        loop {
            let at = self.at.load(Ordering::Acquire);
            let c = &self.copies[at];
            let turn = c.turn.load(Ordering::Acquire);
            let mut w = [0; WORDS];
            for (to, from) in w.iter_mut().zip(&c.words) {
                *to = from.load(Ordering::Relaxed);
            }
            fence(Ordering::Acquire);
            if turn.is_multiple_of(2)
                && self.at.load(Ordering::Acquire) == at
                && c.turn.load(Ordering::Relaxed) == turn
            {
                return Numbers::from_words(w);
            }
            std::hint::spin_loop();
        }
    }
}

/// A grandmaster's identity as a number, to compare without the lock or a copy (FNV-1a;
/// upper and lower case alike: an identity's hexadecimal digits).
pub(crate) fn gm_mark(gm: &str) -> u64 {
    gm.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b.to_ascii_lowercase())).wrapping_mul(0x100_0000_01b3)
    })
}

/// The grandmaster's [`gm_mark`] when site time is usable.
pub(crate) fn usable_gm_mark() -> Option<u64> {
    let n = QUICK.get();
    n.mapping.map(|_| n.gm)
}

/// Whether `gm` is the grandmaster this machine follows, by the site's PTP clock
/// ([`ptp_grandmaster`]): no copy and no wait, for a sound thread.
pub fn is_ptp_grandmaster(gm: &str) -> bool {
    let n = QUICK.get();
    n.ptp && n.gm == gm_mark(gm)
}

/// The clock not heard for this long (ns): the Node is gone (three of its 10 s sends
/// missed), not restarting, for [`site_usable_mapping`].
const GONE_NS: i64 = 30_000_000_000;

/// Takes a `<clock>` from the Node (at connection and at every change).
pub(crate) fn heard(e: &Element) {
    set_here(ClockInfo::from_element(e));
}

/// Takes the clock from the Node running in this very process (`idn_node::host::start`,
/// and the Node itself): its programs' senders and receivers here read site time as
/// those in other processes hear it.
pub fn set_here(info: ClockInfo) {
    let new = Heard {
        info,
        at: mono_ns(),
    };
    // (The one before freed with the lock let go.)
    let _was = {
        let mut h = HEARD.write_ok();
        QUICK.put(Numbers::of(&new));
        h.replace(new)
    };
}

/// The Node running in this process stopped ([`set_here`]): no clock heard, so
/// [`site_now`] says `None` rather than extrapolating from the last mapping.
pub fn clear_here() {
    let _was = {
        let mut h = HEARD.write_ok();
        QUICK.put(Numbers::default());
        h.take()
    };
}

/// The clock as last heard from the Node; `None` when this program doesn't use the Node
/// or the Node has no clock (an older one).
pub fn status() -> Option<ClockInfo> {
    HEARD.read_ok().as_ref().map(|h| h.info.clone())
}

/// `f` of the clock last heard, when site time is usable ([`ClockInfo::usable`]).
fn when_usable<R>(f: impl FnOnce(&Heard) -> R) -> Option<R> {
    HEARD.read_ok().as_ref().filter(|h| h.info.usable()).map(f)
}

/// A usable mapping of the clock with when it was heard ([`heard_mapping`]): each user
/// says how old a one it still takes ([`within`](Self::within)).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HeardMapping {
    /// Monotonic time to site time.
    pub mapping: Mapping,
    /// When the Node last said it ([`mono_ns`]).
    pub heard_at: i64,
    /// It is the site's PTP clock ([`ClockInfo::site_usable`]), not this machine's own
    /// clock given in its place.
    pub ptp: bool,
}

impl HeardMapping {
    /// How long before `now` ([`mono_ns`]) it was heard, ns.
    pub fn age_ns(&self, now: i64) -> i64 {
        now.saturating_sub(self.heard_at)
    }

    /// The mapping while it was heard less than `limit_ns` before `now`.
    pub fn within(&self, limit_ns: i64, now: i64) -> Option<Mapping> {
        (self.age_ns(now) < limit_ns).then_some(self.mapping)
    }
}

/// The mapping of the clock last heard, when site time is usable ([`ClockInfo::usable`]),
/// however long ago that was, and when: the one place every reader of the mapping goes
/// through. No allocation and no lock, for clocks that look at it every block on a real-time
/// thread.
pub fn heard_mapping() -> Option<HeardMapping> {
    let n = QUICK.get();
    n.mapping.map(|mapping| HeardMapping {
        mapping,
        heard_at: n.at,
        ptp: n.ptp,
    })
}

/// [`heard_mapping`] of any age: once the Node is gone, its last mapping is kept (sound and
/// its stamps go on from it, without a step).
pub fn usable_mapping() -> Option<Mapping> {
    heard_mapping().map(|h| h.mapping)
}

/// [`heard_mapping`] while the clock is the site's PTP clock ([`ClockInfo::site_usable`])
/// and the Node is there: `None` on this machine's own clock (state `machine`), and once
/// the Node hasn't been heard for 30 s (gone: [`usable_mapping`] keeps the last mapping,
/// which then no longer follows the site). A Node restarting within that is not a change.
/// Read as cheaply.
pub fn site_usable_mapping() -> Option<Mapping> {
    heard_mapping()
        .filter(|h| h.ptp)?
        .within(GONE_NS, mono_ns())
}

/// Site time now (TAI ns since the PTP epoch), when the machine's Node is master or a
/// locked slave; else `None`. Cheap: no request to the Node.
pub fn site_now() -> Option<Ns> {
    usable_mapping().map(|m| m.site(mono_ns()))
}

/// The grandmaster's identity when site time is usable: senders put it in their
/// metadata (`<x_idn_clock gm="…"/>`) so receivers know two senders share a clock.
pub fn grandmaster() -> Option<String> {
    with_grandmaster(str::to_owned)
}

/// `f` of the grandmaster's identity when site time is usable: [`grandmaster`] without
/// copying it, for what looks at it every frame.
pub fn with_grandmaster<R>(f: impl FnOnce(&str) -> R) -> Option<R> {
    when_usable(|h| f(h.info.grandmaster.as_str()))
}

/// Whether a block's or frame's metadata says its timestamp is site time from the
/// grandmaster this machine follows, while site time is usable here
/// (`<x_idn_clock gm>`, idn-clock.md §C.3): then its timestamp and this machine's site
/// time are one clock.
pub fn on_our_clock(metadata: Option<&str>) -> bool {
    our_clock_mark(metadata).is_some()
}

/// [`on_our_clock`], and what the mark says of the sender's pacing: `None` when the
/// metadata doesn't name the grandmaster this machine follows (or site time isn't usable
/// here), else whether the sender's blocks were cut by that clock too (`paced="site"`,
/// idn-clock.md §C.3). One look at the metadata.
pub fn our_clock_mark(metadata: Option<&str>) -> Option<bool> {
    let (gm, paced) = crate::ext::parse_clock_mark(metadata)?;
    (usable_gm_mark()? == gm_mark(&gm)).then_some(paced)
}

/// For tests: this machine's site clock usable, master on grandmaster `gm`, in step with
/// the system's clock (site time = system time + the UTC offset), so timestamps on either
/// clock agree.
#[cfg(test)]
pub(crate) fn set_test(gm: &str) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_nanos() as Ns;
    set_here(ClockInfo {
        state: "master".into(),
        locked: true,
        grandmaster: gm.into(),
        offset_ns: 0.0,
        delay_ns: 0.0,
        mapping: Some(Mapping {
            mono_ns: mono_ns(),
            site_ns: now + crate::ptp::UTC_OFFSET_S as Ns * 1_000_000_000,
            rate: 1.0,
        }),
    });
}

/// [`grandmaster`] when it is a PTP clock's (not this machine's own clock, state
/// `machine`): what AES67 and other PTP equipment may be told (`ts-refclk:ptp=…`).
pub fn ptp_grandmaster() -> Option<String> {
    HEARD
        .read_ok()
        .as_ref()
        .filter(|h| h.info.site_usable())
        .map(|h| h.info.grandmaster.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_clock_that_has_one_to_follow_is_unlocked() {
        for state in ["slave", "listening", "faulty"] {
            assert!(runs_unlocked(state, false), "{state}");
            assert!(!runs_unlocked(state, true), "{state}");
        }
        for state in ["", "off", "error", "machine", "master"] {
            assert!(!runs_unlocked(state, false), "{state:?}");
        }
    }

    #[test]
    fn the_element_round_trips() {
        let s = Status {
            state: State::Slave { locked: true },
            grandmaster: [0, 0x1d, 0, 0, 0, 0, 0, 7],
            offset_ns: -120.0,
            delay_ns: 35_000.0,
            mapping: Mapping {
                mono_ns: 123_456_789,
                site_ns: 1_761_400_000_000_000_000,
                rate: 1.000_012,
            },
            two_domains: false,
            grandmaster_priority1: 248,
        };
        let e = ClockInfo::element(&s, 0, (319, 320));
        let back = ClockInfo::from_element(&crate::xml::parse(&e.to_xml()).unwrap());
        assert!(back.usable());
        assert_eq!(back.grandmaster, "00-1d-00-00-00-00-00-07");
        assert_eq!(back.mapping.unwrap().site_ns, s.mapping.site_ns);
        assert!((back.mapping.unwrap().rate - 1.000_012).abs() < 1e-12);
        // The rate as `idn-node status` and the panel give it: +12 ppm.
        assert!((back.rate_ppm().unwrap() - 12.0).abs() < 1e-6);
        let slow = ClockInfo {
            mapping: Some(Mapping {
                rate: 0.999_995_5,
                ..s.mapping
            }),
            ..back.clone()
        };
        assert!((slow.rate_ppm().unwrap() + 4.5).abs() < 1e-6);
        assert_eq!(
            ClockInfo {
                mapping: None,
                ..back.clone()
            }
            .rate_ppm(),
            None
        );
        heard(&e);
        let t = site_now().unwrap();
        assert!((t - s.mapping.site(mono_ns())).abs() < 1_000_000);
    }

    /// This machine's own clock (the Node's clock off) is usable for stamping, but isn't
    /// the site's; a locked slave and a master are, a slave not locked is neither.
    #[test]
    fn the_machine_s_own_clock_is_not_the_site_s() {
        let info = |state: &str, locked: bool| ClockInfo {
            state: state.into(),
            locked,
            grandmaster: "machine-0123456789abcdef".into(),
            offset_ns: 0.0,
            delay_ns: 0.0,
            mapping: Some(Mapping {
                mono_ns: 0,
                site_ns: 1_761_400_000_000_000_000,
                rate: 1.0,
            }),
        };
        let machine = info("machine", true);
        assert!(machine.usable());
        assert!(!machine.site_usable());
        assert!(info("master", true).site_usable());
        assert!(info("slave", true).site_usable());
        assert!(!info("slave", false).site_usable());
        assert!(
            !ClockInfo {
                mapping: None,
                ..info("master", true)
            }
            .site_usable()
        );
    }

    /// The numbers the sound's threads read come out as they were put, and a read while they
    /// are written is never half of one and half of another.
    #[test]
    fn the_quick_numbers_are_whole() {
        let n = |k: i64| Numbers {
            mapping: Some(Mapping {
                mono_ns: -k,
                site_ns: (Ns::from(k) << 70) - 1 - Ns::from(k),
                rate: 1.0 + k as f64 * 1e-9,
            }),
            at: k,
            ptp: k % 2 == 0,
            gm: k as u64,
        };
        let q = Quick::new();
        assert_eq!(q.get().mapping, None);
        q.put(n(1));
        assert_eq!(q.get(), n(1));
        q.put(Numbers::default());
        assert_eq!(q.get().mapping, None);
        q.put(n(0));
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    let mut last = 0;
                    while last < 20_000 {
                        let got = q.get();
                        assert_eq!(got, n(got.at));
                        assert!(got.at >= last, "never back");
                        last = got.at;
                    }
                });
            }
            for k in 1..=20_000 {
                q.put(n(k));
            }
        });
        assert_eq!(gm_mark("00-1D-aa"), gm_mark("00-1d-AA"));
        assert_ne!(gm_mark("00-1d-aa"), gm_mark("00-1d-ab"));
    }

    /// The Node sends its clock at least every 10 s: one not heard for 30 s is gone (a
    /// restart within that isn't), and one never heard isn't there.
    #[test]
    fn a_clock_not_heard_for_30_s_is_gone() {
        let now = 1_000_000_000_000;
        let mapping = Mapping {
            mono_ns: 0,
            site_ns: 1_761_400_000_000_000_000,
            rate: 1.0,
        };
        let at = |heard_at| HeardMapping {
            mapping,
            heard_at,
            ptp: true,
        };
        let s = 1_000_000_000;
        assert_eq!(at(now - 10 * s).age_ns(now), 10 * s);
        assert_eq!(at(now - 10 * s).within(GONE_NS, now), Some(mapping));
        assert_eq!(at(now - 29 * s).within(GONE_NS, now), Some(mapping));
        assert_eq!(at(now - 30 * s).within(GONE_NS, now), None);
        assert_eq!(at(i64::MIN).within(GONE_NS, now), None);
        // A user with a limit of its own.
        assert_eq!(at(now - 3 * s).within(2 * s, now), None);
    }
}
