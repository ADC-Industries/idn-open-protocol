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
use std::sync::atomic::{AtomicI64, Ordering};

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

static HEARD: RwLock<Option<ClockInfo>> = RwLock::new(None);

/// When the clock was last heard ([`mono_ns`]): the Node sends it at least every 10 s.
static HEARD_AT: AtomicI64 = AtomicI64::new(i64::MIN);

/// The clock not heard for this long (ns): the Node is gone (three of its 10 s sends
/// missed), not restarting, for [`site_usable_mapping`].
const GONE_NS: i64 = 30_000_000_000;

/// Takes a `<clock>` from the Node (at connection and at every change).
pub(crate) fn heard(e: &Element) {
    *HEARD.write_ok() = Some(ClockInfo::from_element(e));
    HEARD_AT.store(mono_ns(), Ordering::Relaxed);
}

/// Takes the clock from the Node running in this very process (`idn_node::host::start`,
/// and the Node itself): its programs' senders and receivers here read site time as
/// those in other processes hear it.
pub fn set_here(info: ClockInfo) {
    *HEARD.write_ok() = Some(info);
    HEARD_AT.store(mono_ns(), Ordering::Relaxed);
}

/// Whether a clock last heard at `at` ([`mono_ns`]) is still the Node's at `now`: heard
/// within [`GONE_NS`].
fn heard_lately(at: i64, now: i64) -> bool {
    now.saturating_sub(at) < GONE_NS
}

/// The Node running in this process stopped ([`set_here`]): no clock heard, so
/// [`site_now`] says `None` rather than extrapolating from the last mapping.
pub fn clear_here() {
    *HEARD.write_ok() = None;
}

/// The clock as last heard from the Node; `None` when this program doesn't use the Node
/// or the Node has no clock (an older one).
pub fn status() -> Option<ClockInfo> {
    HEARD.read_ok().clone()
}

/// The mapping of the clock last heard, when site time is usable ([`ClockInfo::usable`]):
/// read without copying the rest (no allocation, for clocks that look at it every block
/// on a real-time thread).
pub fn usable_mapping() -> Option<Mapping> {
    HEARD
        .read_ok()
        .as_ref()
        .filter(|c| c.usable())
        .and_then(|c| c.mapping)
}

/// [`usable_mapping`] while the clock is the site's PTP clock ([`ClockInfo::site_usable`])
/// and the Node is there: `None` on this machine's own clock (state `machine`), and once
/// the Node hasn't been heard for 30 s (gone: [`usable_mapping`] keeps the last mapping,
/// which then no longer follows the site). A Node restarting within that is not a change.
/// Read as cheaply.
pub fn site_usable_mapping() -> Option<Mapping> {
    if !heard_lately(HEARD_AT.load(Ordering::Relaxed), mono_ns()) {
        return None;
    }
    HEARD
        .read_ok()
        .as_ref()
        .filter(|c| c.site_usable())
        .and_then(|c| c.mapping)
}

/// Site time now (TAI ns since the PTP epoch), when the machine's Node is master or a
/// locked slave; else `None`. Cheap: no request to the Node.
pub fn site_now() -> Option<Ns> {
    let c = HEARD.read_ok();
    let c = c.as_ref().filter(|c| c.usable())?;
    Some(c.mapping?.site(mono_ns()))
}

/// The grandmaster's identity when site time is usable: senders put it in their
/// metadata (`<x_idn_clock gm="…"/>`) so receivers know two senders share a clock.
pub fn grandmaster() -> Option<String> {
    let c = HEARD.read_ok();
    c.as_ref()
        .filter(|c| c.usable())
        .map(|c| c.grandmaster.clone())
}

/// `f` of the grandmaster's identity when site time is usable: [`grandmaster`] without
/// copying it, for what looks at it every frame.
pub fn with_grandmaster<R>(f: impl FnOnce(&str) -> R) -> Option<R> {
    let c = HEARD.read_ok();
    c.as_ref()
        .filter(|c| c.usable())
        .map(|c| f(c.grandmaster.as_str()))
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
    with_grandmaster(|g| g == gm)
        .unwrap_or(false)
        .then_some(paced)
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
    let c = HEARD.read_ok();
    c.as_ref()
        .filter(|c| c.site_usable())
        .map(|c| c.grandmaster.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The Node sends its clock at least every 10 s: one not heard for 30 s is gone (a
    /// restart within that isn't), and one never heard isn't there.
    #[test]
    fn a_clock_not_heard_for_30_s_is_gone() {
        let now = 1_000_000_000_000;
        assert!(heard_lately(now - 10_000_000_000, now));
        assert!(heard_lately(now - 29_000_000_000, now));
        assert!(!heard_lately(now - 30_000_000_000, now));
        assert!(!heard_lately(i64::MIN, now));
    }
}
