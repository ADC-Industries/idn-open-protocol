//! The site clock (PTP) the Node runs.

use super::*;

impl NodeCore {
    /// Starts the site clock as the settings say (again after a change of them): PTP on
    /// the standard ports, or 10319/10320 where those need privileges this Node doesn't
    /// have (user mode on Linux and macOS); `IDN_CLOCK_PORTS=EVENT,GENERAL` chooses
    /// (tests), `IDN_CLOCK=off` runs none.
    pub fn restart_clock(&self) {
        let s = self.settings();
        let mut c = self.clock.lock_ok();
        c.0 = None; // the old one stops (and frees its ports) first
        c.2 = None;
        // IDN_CLOCK=off: none for this run (tests, which shouldn't join a real site's
        // clock).
        if !s.clock.on || idn_common::switches::off("IDN_CLOCK") {
            return;
        }
        let fp = self.fingerprint();
        let mut identity = [0u8; 8];
        for (i, b) in identity.iter_mut().enumerate() {
            *b = u8::from_str_radix(fp.get(i * 2..i * 2 + 2).unwrap_or("00"), 16).unwrap_or(0);
        }
        let priority1 = s
            .clock
            .priority1
            .unwrap_or(if hosts_server(&s) { 200 } else { 248 });
        let mut cfg = idn_open_protocol::ptp::ClockConfig::standard(identity, priority1);
        // A priority set by hand: told to lead, also under v1 (idn-aoip-device.md §8.4).
        cfg.leads = s.clock.priority1.is_some();
        cfg.domain = s.clock.domain;
        // Automatic (idn-clock.md §C.8): v2, or both where this Node chose to bridge.
        let bridging = {
            let mut a = self.clock_auto.lock_ok();
            if s.clock.protocol != idn_open_protocol::ptp::Protocol::Auto {
                a.0 = false;
            }
            a.1 = std::time::Instant::now();
            a.0
        };
        cfg.protocol = match s.clock.protocol {
            idn_open_protocol::ptp::Protocol::Auto if bridging => {
                idn_open_protocol::ptp::Protocol::Both
            }
            idn_open_protocol::ptp::Protocol::Auto => idn_open_protocol::ptp::Protocol::V2,
            p => p,
        };
        let auto = if s.clock.protocol == idn_open_protocol::ptp::Protocol::Auto {
            " (automatic)"
        } else {
            ""
        };
        if let Some(a) = s.interface.as_deref().and_then(|a| a.parse().ok()) {
            cfg.interface = a;
        }
        let ports: Vec<(u16, u16)> =
            match idn_common::switches::value("IDN_CLOCK_PORTS").and_then(|v| {
                let (a, b) = v.split_once(',')?;
                Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
            }) {
                Some(p) => vec![p],
                None => vec![(319, 320), (10319, 10320)],
            };
        let mut why = String::new();
        for (ev, general) in ports {
            cfg.event_port = ev;
            cfg.general_port = general;
            match idn_open_protocol::ptp::Clock::start(cfg.clone()) {
                Ok(clock) => {
                    self.log(&format!(
                        "site clock: PTP {}{auto} domain {} on ports {ev}/{general}, priority1 {}{}",
                        cfg.protocol.name(),
                        cfg.domain,
                        // A clock speaking v1 ranks itself as statime ranks v1 leaders.
                        if cfg.protocol == idn_open_protocol::ptp::Protocol::V2 || cfg.leads {
                            priority1.to_string()
                        } else {
                            "128, weakest quality (v1: follows the network's leader; set clock-priority to lead)"
                                .to_owned()
                        },
                        if ev == 319 {
                            String::new()
                        } else if why.is_empty() {
                            " (not the standard ports: no AES67 equipment will hear it)".to_owned()
                        } else {
                            // Why the standard ports failed (lab 507-A: as root it fell back
                            // with no word of why).
                            format!(
                                " (not the standard ports, {why}: no AES67 equipment will hear it)"
                            )
                        }
                    ));
                    *c = (Some(clock), (ev, general), None);
                    return;
                }
                Err(e) => why = format!("ports {ev}/{general}: {e}"),
            }
        }
        self.log(&format!("site clock: can't start: {why}"));
        c.2 = Some(why);
    }

    /// Once a second, with the clock's protocol automatic (idn-clock.md §C.8): starts the
    /// clock again as a bridge, or back on v2, when [`auto_step`] says so.
    pub(super) fn clock_auto_tick(&self) {
        let s = self.settings();
        if s.clock.protocol != idn_open_protocol::ptp::Protocol::Auto || !s.clock.on {
            return;
        }
        let (heard, leads_alone) = match self.clock.lock_ok().0.as_ref() {
            Some(c) => {
                let st = c.status();
                let alone = match st.state {
                    idn_open_protocol::ptp::State::Master => true,
                    idn_open_protocol::ptp::State::Slave { .. } => st.grandmaster_priority1 > 128,
                    _ => false,
                };
                // (On v2: a leader's Sync. Bridging: any v1 message, as equipment that
                // follows this bridge's v1 port sends none but its delay requests.)
                let heard = if self.clock_auto.lock_ok().0 {
                    c.v1_heard()
                } else {
                    c.v1_leader_heard()
                };
                (heard, alone)
            }
            None => return,
        };
        let (bridging, since) = *self.clock_auto.lock_ok();
        let may_bridge = hosts_server(&s) || s.netaudio.on;
        let back_after = match auto_back_after() {
            Ok(d) => d,
            Err(e) => {
                // Said once; the default kept (bug run 2026-12b B8: 0 went back and bridged
                // again every second).
                static SAID: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    self.log(&format!("site clock: {e}; {} s used", AUTO_BACK.as_secs()));
                }
                AUTO_BACK
            }
        };
        let step = auto_step(
            bridging,
            may_bridge,
            heard,
            since.elapsed(),
            leads_alone,
            back_after,
        );
        match step {
            AutoStep::Stay => return,
            AutoStep::Bridge => self.log(
                "site clock: Dante-compatible equipment keeps time here with PTP v1, which the site's clock doesn't follow: bridging (v1 and v2; clock-protocol is automatic)",
            ),
            AutoStep::Back => self.log(
                "site clock: no PTP v1 leader heard any more (or this machine no longer joins the two): back to v2 (clock-protocol is automatic)",
            ),
        }
        self.clock_auto.lock_ok().0 = step == AutoStep::Bridge;
        self.restart_clock();
    }

    /// The clock's jitter (N5, idn-site-manager.md §SM.7.2): the standard deviation of its offset over the last
    /// minute, sampled once a second while it is locked (`offset`); `None` with fewer than
    /// five samples (just locked, or not locked).
    pub(super) fn jitter(&self, offset: Option<f64>) -> Option<f64> {
        let now = std::time::Instant::now();
        let mut o = self.offsets.lock_ok();
        match offset {
            Some(x) if x.is_finite() => {
                if o.back().is_none_or(|(t, _)| {
                    now.duration_since(*t) >= std::time::Duration::from_secs(1)
                }) {
                    o.push_back((now, x));
                }
            }
            // Not locked: what came before says nothing about the next lock.
            _ => o.clear(),
        }
        while o
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > std::time::Duration::from_secs(60))
        {
            o.pop_front();
        }
        if o.len() < 5 {
            return None;
        }
        let n = o.len() as f64;
        let mean = o.iter().map(|(_, x)| x).sum::<f64>() / n;
        Some((o.iter().map(|(_, x)| (x - mean).powi(2)).sum::<f64>() / n).sqrt())
    }

    /// The site clock's `<clock>` element (spec/extensions/idn-clock.md §C.3).
    pub fn clock_element(&self) -> Element {
        let s = self.settings();
        let c = self.clock.lock_ok();
        let e = match (&c.0, &c.2) {
            (Some(clock), _) => {
                let st = clock.status();
                // Said in the log once each way (bug run H: it was a `log` line nothing
                // showed).
                static TWO: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                if TWO.swap(st.two_domains, std::sync::atomic::Ordering::Relaxed) != st.two_domains
                {
                    self.log(if st.two_domains {
                        "site clock: a PTP v1 leader won't follow the v2 grandmaster: the v1 equipment keeps its own time (two time domains); make one of them the leader for both"
                    } else {
                        "site clock: one time domain again"
                    });
                }
                // Lock won and lost, and a new leader, said in the log (lab lt18: the lock
                // went for 50 s with a Dante Via leader and the log said nothing).
                static LAST: std::sync::Mutex<Option<(bool, [u8; 8])>> =
                    std::sync::Mutex::new(None);
                let now = (st.state.usable(), st.grandmaster);
                let before = LAST.lock_ok().replace(now);
                // Lines spaced: a flapping pair said once in 30 s, then the state it's in
                // (bug run K4-4).
                static SAID: std::sync::Mutex<Option<std::time::Instant>> =
                    std::sync::Mutex::new(None);
                let spaced = || {
                    let mut t = SAID.lock_ok();
                    let ok = t.is_none_or(|t| t.elapsed() >= Duration::from_secs(30));
                    if ok {
                        *t = Some(std::time::Instant::now());
                    }
                    ok
                };
                if let Some((was, gm)) = before {
                    let leader = idn_open_protocol::ptp::identity_str(&now.1);
                    let off = format!("{:.0} µs", st.offset_ns / 1000.0);
                    // One line for a takeover (K4-4: "following a new leader" and
                    // "following X now" both).
                    let takeover = was != now.0
                        && !now.0
                        && gm != now.1
                        && matches!(st.state, idn_open_protocol::ptp::State::Slave { .. });
                    if gm != now.1
                        && !takeover
                        && matches!(st.state, idn_open_protocol::ptp::State::Slave { .. })
                        && spaced()
                    {
                        self.log(&format!("site clock: following a new leader, {leader}"));
                    }
                    // A lock won is always said (the line people look for); losses and
                    // takeovers spaced.
                    // A change held back by the spacing: the state it's in said once the
                    // 30 s are up (bug run L1-9: the log's last word was "locked" while
                    // unlocked).
                    static HIDDEN: std::sync::atomic::AtomicBool =
                        std::sync::atomic::AtomicBool::new(false);
                    let changed = was != now.0;
                    if changed && !now.0 && !spaced() {
                        HIDDEN.store(true, std::sync::atomic::Ordering::Relaxed);
                    } else if changed {
                        HIDDEN.store(false, std::sync::atomic::Ordering::Relaxed);
                    }
                    if !changed && HIDDEN.load(std::sync::atomic::Ordering::Relaxed) && spaced() {
                        HIDDEN.store(false, std::sync::atomic::Ordering::Relaxed);
                        self.log(&if now.0 {
                            format!("site clock: locked to {leader} (offset {off})")
                        } else {
                            format!("site clock: not locked ({})", st.state.name())
                        });
                    }
                    if changed && (now.0 || !HIDDEN.load(std::sync::atomic::Ordering::Relaxed)) {
                        self.log(&match (now.0, st.state) {
                            (true, idn_open_protocol::ptp::State::Master) => {
                                "site clock: leading".to_owned()
                            }
                            (true, _) => format!("site clock: locked to {leader} (offset {off})"),
                            // It led, and now another does (not a lost lock; bug run J4-9).
                            (false, idn_open_protocol::ptp::State::Slave { .. })
                                if gm != now.1 =>
                            {
                                format!("site clock: following {leader} now (not locked yet)")
                            }
                            (false, idn_open_protocol::ptp::State::Slave { .. }) => format!(
                                "site clock: lost its lock to {leader} (offset {off}); programs on site time wait for it"
                            ),
                            (false, s) => format!("site clock: not usable ({})", s.name()),
                        });
                    }
                }
                let e =
                    idn_open_protocol::node::clock::ClockInfo::element(&st, s.clock.domain, c.1);
                match self.jitter(st.state.usable().then_some(st.offset_ns)) {
                    Some(j) => e.with_attr("jitter_ns", &format!("{j:.0}")),
                    None => e,
                }
            }
            // No PTP (its ports failed, or the setting is off): this machine's own clock,
            // so its programs still play in line (R.30 step 5). IDN_CLOCK=off: none.
            (None, Some(why)) => self.machine_clock().with_attr("error", why),
            (None, None) if !idn_common::switches::off("IDN_CLOCK") => self.machine_clock(),
            (None, None) => Element::new("clock").with_attr("state", "off"),
        };
        // The settings too, whatever runs (a form filled from a state without them put a
        // v1 Node back on v2, and a clock switched off back on).
        // (Automatic: what it speaks now, for the pages and `idn-node status`.)
        let e = if s.clock.protocol == idn_open_protocol::ptp::Protocol::Auto {
            let bridging = self.clock_auto.lock_ok().0;
            e.with_attr("speaks", if bridging { "both" } else { "v2" })
        } else {
            e
        };
        let e = e
            .with_attr("protocol", s.clock.protocol.name())
            .with_attr("enabled", if s.clock.on { "true" } else { "false" });
        // The domain set, also with no PTP running (a form filled from a state without it
        // put the machine on domain 0: bug run H).
        if e.attr("domain").is_none() {
            e.with_attr("domain", &s.clock.domain.to_string())
        } else {
            e
        }
    }

    /// This machine's own clock as site time (idn-clock.md §C.3, state `machine`): its
    /// monotonic clock mapped to its system time (as TAI), the grandmaster named after the
    /// machine, so programs here stamp their blocks and play each other's by time, and
    /// programs elsewhere (another grandmaster) by their fill. Sent again as the system
    /// time is slewed (the push's 1 µs check).
    fn machine_clock(&self) -> Element {
        let mono = idn_open_protocol::ptp::mono_ns();
        let unix = idn_common::epoch::now().as_nanos() as i128;
        let site = unix + idn_open_protocol::ptp::UTC_OFFSET_S as i128 * 1_000_000_000;
        let fp = self.fingerprint();
        Element::new("clock")
            .with_attr("state", "machine")
            .with_attr("locked", "true")
            .with_attr("gm", &format!("machine-{}", fp.get(..16).unwrap_or(&fp)))
            .with_child(
                Element::new("map")
                    .with_attr("mono_ns", &mono.to_string())
                    .with_attr("site_ns", &site.to_string())
                    .with_attr("rate", "1.000000000000"),
            )
    }
}

/// What an automatic clock does next ([`auto_step`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AutoStep {
    /// As it is.
    Stay,
    /// Start again as a bridge (v1 and v2).
    Bridge,
    /// Start again on v2.
    Back,
}

/// How recently a v1 leader must have been heard to bridge to it.
const V1_HEARD_NOW: Duration = Duration::from_secs(5);

/// How long a bridge hears no v1 clock before it goes back to v2: the default of
/// `IDN_CLOCK_AUTO_BACK_S`.
const AUTO_BACK: Duration = Duration::from_secs(300);

/// `IDN_CLOCK_AUTO_BACK_S`'s range, in seconds. At least twice a v1 leader's Sync
/// interval of 2 s (IEEE 1588-2002's), so a bridge still hearing its leader, one Sync
/// lost, never goes back to v2 only to bridge again a second later; at most a day.
const AUTO_BACK_RANGE: std::ops::RangeInclusive<u64> = 4..=86_400;

/// `IDN_CLOCK_AUTO_BACK_S`, else [`AUTO_BACK`]; `Err` (why) for a value out of
/// [`AUTO_BACK_RANGE`] or not a number, which isn't taken.
pub(crate) fn auto_back_after() -> Result<Duration, String> {
    auto_back_of(idn_common::switches::value("IDN_CLOCK_AUTO_BACK_S").as_deref())
}

/// [`auto_back_after`] for the setting's value `v` (`None`: not set).
fn auto_back_of(v: Option<&str>) -> Result<Duration, String> {
    let Some(v) = v else {
        return Ok(AUTO_BACK);
    };
    match v.trim().parse::<u64>() {
        Ok(n) if AUTO_BACK_RANGE.contains(&n) => Ok(Duration::from_secs(n)),
        _ => Err(format!(
            "IDN_CLOCK_AUTO_BACK_S: {v}: a number of seconds, {} to {}",
            AUTO_BACK_RANGE.start(),
            AUTO_BACK_RANGE.end()
        )),
    }
}

/// The automatic protocol's rule (idn-clock.md §C.8).
///
/// On v2: a bridge when this machine may be one (`may_bridge`: it runs the site's Site
/// Manager, or network audio), a v1 leader was `heard` within [`V1_HEARD_NOW`], and the
/// site's v2 clock doesn't follow that equipment already (`leads_alone`: this machine
/// leads v2, or follows an IDN machine on its own time; equipment speaking both versions,
/// or another bridge, leads v2 with priority1 128 or less and needs no second bridge).
///
/// Bridging: back to v2 when no v1 clock at all has been heard for `back_after` (counted from
/// the clock's start, `running`, while none was heard since), or the machine may no
/// longer be the bridge.
pub(super) fn auto_step(
    bridging: bool,
    may_bridge: bool,
    heard: Option<Duration>,
    running: Duration,
    leads_alone: bool,
    back_after: Duration,
) -> AutoStep {
    if !bridging {
        let now = heard.is_some_and(|h| h < V1_HEARD_NOW);
        return if may_bridge && now && leads_alone {
            AutoStep::Bridge
        } else {
            AutoStep::Stay
        };
    }
    let quiet = heard.map_or(running, |h| h.min(running));
    if !may_bridge || quiet >= back_after {
        AutoStep::Back
    } else {
        AutoStep::Stay
    }
}

#[cfg(test)]
mod auto_tests {
    use super::*;

    /// The automatic protocol (idn-clock.md §C.8): a bridge only on a machine that may be
    /// one, while a v1 leader is heard that the site's v2 clock doesn't follow; back
    /// after a long quiet, never at the bridge's own start.
    #[test]
    fn an_automatic_clock_bridges_to_a_v1_leader_and_goes_back() {
        let s = Duration::from_secs;
        let back = s(300);
        // On v2, a v1 leader heard, this machine the site's leader: a bridge.
        assert_eq!(
            auto_step(false, true, Some(s(1)), s(60), true, back),
            AutoStep::Bridge
        );
        // Not a machine that joins the two; no v1 leader (or one long gone); equipment
        // (or another bridge) leading v2 already: as it is.
        for (may, heard, alone) in [
            (false, Some(s(1)), true),
            (true, None, true),
            (true, Some(s(30)), true),
            (true, Some(s(1)), false),
        ] {
            assert_eq!(
                auto_step(false, may, heard, s(60), alone, back),
                AutoStep::Stay
            );
        }
        // Bridging: stays while the leader is heard, and through its own start (nothing
        // heard yet by the new clock); following the leader, it no longer "leads alone".
        assert_eq!(
            auto_step(true, true, Some(s(1)), s(900), false, back),
            AutoStep::Stay
        );
        assert_eq!(
            auto_step(true, true, None, s(2), false, back),
            AutoStep::Stay
        );
        // Quiet for the time set, counted from the start when none was heard: back.
        assert_eq!(
            auto_step(true, true, Some(s(301)), s(900), true, back),
            AutoStep::Back
        );
        assert_eq!(
            auto_step(true, true, None, s(300), true, back),
            AutoStep::Back
        );
        assert_eq!(
            auto_step(true, true, Some(s(400)), s(10), true, back),
            AutoStep::Stay
        );
        // No longer the machine that joins the two.
        assert_eq!(
            auto_step(true, false, Some(s(1)), s(900), false, back),
            AutoStep::Back
        );
    }

    /// `IDN_CLOCK_AUTO_BACK_S` within its range only: 0 sent a bridge back to v2 at every
    /// tick, to bridge again the next (bug run 2026-12b B8).
    #[test]
    fn the_time_before_going_back_has_a_range() {
        assert_eq!(auto_back_of(None), Ok(AUTO_BACK));
        assert_eq!(auto_back_of(Some(" 4 ")), Ok(Duration::from_secs(4)));
        assert_eq!(auto_back_of(Some("86400")), Ok(Duration::from_secs(86_400)));
        for v in ["0", "3", "86401", "-1", "x", ""] {
            let e = auto_back_of(Some(v)).unwrap_err();
            assert!(e.starts_with("IDN_CLOCK_AUTO_BACK_S"), "{e}");
        }
        assert!(AUTO_BACK_RANGE.contains(&AUTO_BACK.as_secs()));
        // At the lowest, a bridge hearing its leader every 2 s, one Sync lost, stays.
        let s = Duration::from_secs;
        let lo = s(*AUTO_BACK_RANGE.start());
        assert_eq!(
            auto_step(true, true, Some(s(3)), s(900), false, lo),
            AutoStep::Stay
        );
    }
}
