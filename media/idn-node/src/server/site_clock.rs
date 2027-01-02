//! The site clock (PTP) the Node runs.

use super::*;
use idn_open_protocol::discovery::ifaces::{Interface, ipv4_multicast_interfaces};
use idn_open_protocol::ptp::{State, Status};
use std::net::Ipv4Addr;

/// Where the site clock joined its multicast group. The system drops the membership with
/// the interface and doesn't bring it back with it: the clock then heard no leader after
/// a network adapter was pulled and put back, and led on its own time.
#[derive(Debug, Default)]
pub(super) struct JoinedAt {
    /// The interface (`None`: none was found).
    at: Option<Interface>,
    /// It went since.
    gone: bool,
}

impl JoinedAt {
    /// The interface a clock starting now joins on: the one with the address `set`, else
    /// the one the system reaches the group from (`route`).
    fn now(set: Option<Ipv4Addr>, up: &[Interface], route: Option<Ipv4Addr>) -> JoinedAt {
        let at = set
            .or(route)
            .and_then(|a| up.iter().find(|i| i.addr == a))
            .cloned();
        JoinedAt { at, gone: false }
    }

    /// Whether the clock is to start again: its interface went, and it is back or `now`
    /// has another. One back within a second has its name and address but another number of
    /// the system's, and isn't the one joined on. One still there is kept when the system's choice moves (a VPN coming
    /// up would take the clock off its network).
    fn moved(&mut self, up: &[Interface], now: &JoinedAt) -> bool {
        self.gone |= !self
            .at
            .as_ref()
            .is_some_and(|at| up.iter().any(|i| i.name == at.name && i.is_same(at)));
        self.gone && now.at.is_some()
    }
}

/// Lines about the clock's lock are at least this far apart, but one won.
const SAID_EVERY: Duration = Duration::from_secs(30);

/// How often the standard ports are looked at while another program holds them.
const PORTS_LOOK_EVERY: Duration = Duration::from_secs(60);

/// What this Node's log said last of its site clock: each thing is said as it changes. (Of
/// two Nodes in one process, each its own: one's lines silenced the other's.)
#[derive(Debug, Default)]
pub(super) struct ClockSaid {
    /// That `IDN_CLOCK_AUTO_BACK_S` can't be taken.
    bad_back: bool,
    /// That there are two time domains.
    two_domains: bool,
    /// The clock at the last look: usable, and its grandmaster.
    last: Option<(bool, [u8; 8])>,
    /// When the last spaced line went ([`SAID_EVERY`]).
    at: Option<Instant>,
    /// The leader at the last look: whether this machine, and its identity.
    leader: Option<(bool, [u8; 8])>,
    /// A change held back by the spacing: the state it's in is said once that is over (the
    /// log's last word was "locked" while unlocked).
    hidden: bool,
}

impl ClockSaid {
    /// Whether a spaced line may go now; it counts as gone.
    fn spaced(&mut self, now: Instant) -> bool {
        let ok = self
            .at
            .is_none_or(|t| now.saturating_duration_since(t) >= SAID_EVERY);
        if ok {
            self.at = Some(now);
        }
        ok
    }

    /// The leader's change since the last look, the clock being as `st` says: its event's
    /// text and fields. Looked at while there is a leader only (a clock starting again
    /// listens first), the first one being no change. This machine leading is one leader
    /// whatever identity it leads with (a bridge has another).
    fn leader_change(&mut self, st: &Status) -> Option<(String, serde_json::Value)> {
        let own = match st.state {
            State::Master => true,
            State::Slave { .. } => false,
            State::Listening | State::Faulty => return None,
        };
        let now = (own, st.grandmaster);
        let was = self.leader.replace(now)?;
        if was == now || (was.0 && own) {
            return None;
        }
        let id = |l: &(bool, [u8; 8])| idn_open_protocol::ptp::identity_str(&l.1);
        let named = |l: &(bool, [u8; 8])| {
            let this = if l.0 { " (this machine)" } else { "" };
            format!("{}{this}", id(l))
        };
        Some((
            format!(
                "the site clock's leader changed from {} to {}",
                named(&was),
                named(&now)
            ),
            serde_json::json!({"from": id(&was), "to": id(&now), "leads": own}),
        ))
    }

    /// The lines for the log at `now`, the clock being as `st` says: its lock won and lost,
    /// a new leader, two time domains and one again.
    fn lines(&mut self, st: &Status, now: Instant) -> Vec<String> {
        let mut out = Vec::new();
        if std::mem::replace(&mut self.two_domains, st.two_domains) != st.two_domains {
            out.push(if st.two_domains {
                "site clock: a PTP v1 leader won't follow the v2 grandmaster: the v1 equipment keeps its own time (two time domains); make one of them the leader for both".to_owned()
            } else {
                "site clock: one time domain again".to_owned()
            });
        }
        let usable = st.state.usable();
        let Some((was, gm)) = self.last.replace((usable, st.grandmaster)) else {
            return out;
        };
        let leader = idn_open_protocol::ptp::identity_str(&st.grandmaster);
        let off = format!("{:.0} µs", st.offset_ns / 1000.0);
        let follows = matches!(st.state, State::Slave { .. });
        let new_leader = gm != st.grandmaster;
        let changed = was != usable;
        // One line for a takeover (before, "following a new leader" and "following X now"
        // both).
        let takeover = changed && !usable && new_leader && follows;
        if new_leader && !takeover && follows && self.spaced(now) {
            out.push(format!("site clock: following a new leader, {leader}"));
        }
        // A lock won is always said (the line people look for); losses and takeovers
        // spaced: a flapping pair is said once in a while, then the state it's in.
        if changed {
            self.hidden = !usable && !self.spaced(now);
        } else if self.hidden && self.spaced(now) {
            self.hidden = false;
            out.push(if usable {
                format!("site clock: locked to {leader} (offset {off})")
            } else {
                format!("site clock: not locked ({})", st.state.name())
            });
        }
        if changed && !self.hidden {
            out.push(match (usable, st.state) {
                (true, State::Master) => "site clock: leading".to_owned(),
                (true, _) => format!("site clock: locked to {leader} (offset {off})"),
                // It led, and now another does (not a lost lock).
                (false, State::Slave { .. }) if new_leader => {
                    format!("site clock: following {leader} now (not locked yet)")
                }
                (false, State::Slave { .. }) => format!(
                    "site clock: lost its lock to {leader} (offset {off}); programs go on by the last it had until it locks again"
                ),
                (false, s) => format!("site clock: not usable ({})", s.name()),
            });
        }
        out
    }
}

/// The clocks a clock starting now may follow (`None`: any): those of the setting, else as
/// the switch says (`by_switch`); none where the setting can't be read.
fn leaders_of(c: &ClockSettings, by_switch: Option<Vec<[u8; 8]>>) -> Option<Vec<[u8; 8]>> {
    if c.leaders_unread.is_some() {
        Some(Vec::new())
    } else if c.leaders.is_empty() {
        by_switch
    } else {
        Some(c.leaders.clone())
    }
}

/// The interface the settings name for the clock, if any.
fn clock_interface(s: &Settings) -> Option<Ipv4Addr> {
    s.interface
        .as_deref()
        .and_then(|a| a.parse().ok())
        .filter(|a: &Ipv4Addr| !a.is_unspecified())
}

/// Where a clock starting now joins, and the interfaces up.
fn joins_at(s: &Settings) -> (JoinedAt, Vec<Interface>) {
    let up = ipv4_multicast_interfaces();
    let route = idn_common::net::local_v4_towards(idn_open_protocol::ptp::PTP_GROUP);
    (JoinedAt::now(clock_interface(s), &up, route), up)
}

impl NodeCore {
    /// Once a second: an event when the site clock's leader is another one.
    pub(super) fn clock_leader_tick(&self) {
        let Some(st) = self.clock.lock_ok().0.as_ref().map(|c| c.status()) else {
            return;
        };
        let changed = self.clock_said.lock_ok().leader_change(&st);
        if let Some((text, fields)) = changed {
            self.problem_events
                .emit("clock_leader_changed", "warning", &text, fields);
        }
    }

    /// Once a second: starts the clock again when the interface it joined its group on
    /// went and one is there again ([`JoinedAt`]).
    pub(super) fn clock_interface_tick(&self) {
        // (One that couldn't start is tried again by its own waits.)
        if self.clock.lock_ok().0.is_none() {
            return;
        }
        let (now, up) = joins_at(&self.settings());
        if !self.clock_joined.lock_ok().moved(&up, &now) {
            return;
        }
        if let Some(Interface { name, addr, .. }) = &now.at {
            self.log(&format!(
                "site clock: the network changed: starting again on {name} ({addr})"
            ));
        }
        self.restart_clock();
    }

    /// Once a second: a clock that runs on 10319/10320 because another program held the
    /// standard ports goes back to them once they are free, looked at once a minute since
    /// `looked`. (It stayed off them until a restart, unheard by other equipment.)
    pub(super) fn clock_ports_tick(&self, looked: &mut Instant) {
        if looked.elapsed() < PORTS_LOOK_EVERY {
            return;
        }
        *looked = Instant::now();
        if !self.clock_ports_held.load(Ordering::Relaxed) {
            return;
        }
        let free = |port: u16| std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok();
        if free(319) && free(320) {
            self.log("site clock: the standard ports are free again: starting again on them");
            self.restart_clock();
        }
    }

    /// Starts the site clock as the settings say (again after a change of them): PTP on
    /// the standard ports, or 10319/10320 where those need privileges this Node doesn't
    /// have (user mode on Linux and macOS); `IDN_CLOCK_PORTS=EVENT,GENERAL` chooses
    /// (tests), `IDN_CLOCK=off` runs none.
    pub fn restart_clock(&self) {
        let s = self.settings();
        let mut c = self.clock.lock_ok();
        c.0 = None; // the old one stops (and frees its ports) first
        c.2 = None;
        self.clock_ports_held.store(false, Ordering::Relaxed);
        // (Looked at under the clock's lock, which the end takes after it says so: none is
        // started once the Node has ended.)
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        // IDN_CLOCK=off: none for this run (tests, which shouldn't join a real site's
        // clock).
        if !s.clock.on || idn_common::switches::off("IDN_CLOCK") {
            return;
        }
        let fp = self.fingerprint();
        let mut identity = [0u8; 8];
        if let Some(b) = fp.get(..16).and_then(idn_common::hex::unhex) {
            identity.copy_from_slice(&b);
        }
        let priority1 = s
            .clock
            .priority1
            .unwrap_or(if hosts_server(&s) { 200 } else { 248 });
        let mut cfg = idn_open_protocol::ptp::ClockConfig::standard(identity, priority1);
        // A priority set by hand: told to lead, also under v1 (idn-aoip-device.md §8.4).
        cfg.leads = s.clock.priority1.is_some();
        cfg.domain = s.clock.domain;
        cfg.leaders = leaders_of(&s.clock, cfg.leaders.take());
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
        if let Some(a) = clock_interface(&s) {
            cfg.interface = a;
        }
        *self.clock_joined.lock_ok() = joins_at(&s).0;
        let ports: Vec<(u16, u16)> =
            match idn_common::switches::value("IDN_CLOCK_PORTS").and_then(|v| {
                let (a, b) = v.split_once(',')?;
                Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
            }) {
                Some(p) => vec![p],
                None => vec![(319, 320), (10319, 10320)],
            };
        let mut why = String::new();
        // Whether the ports tried first are another program's now.
        let mut held = false;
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
                            // Why the standard ports failed (as root it fell back
                            // with no word of why).
                            format!(
                                " (not the standard ports, {why}: no AES67 equipment will hear it)"
                            )
                        }
                    ));
                    self.clock_ports_held.store(held, Ordering::Relaxed);
                    *c = (Some(clock), (ev, general), None);
                    return;
                }
                Err(e) => {
                    held = e.kind() == io::ErrorKind::AddrInUse;
                    why = format!("ports {ev}/{general}: {e}");
                }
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
                // Said once; the default kept (0 went back and bridged
                // again every second).
                let said = std::mem::replace(&mut self.clock_said.lock_ok().bad_back, true);
                if !said {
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
                let said = self.clock_said.lock_ok().lines(&st, Instant::now());
                for line in said {
                    self.log(&line);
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
            .with_attr("leader", &s.clock.leaders_text())
            .with_attr("enabled", if s.clock.on { "true" } else { "false" });
        // The domain set, also with no PTP running (a form filled from a state without it
        // put the machine on domain 0).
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
mod said_tests {
    use super::*;

    fn status(state: State, leader: u8) -> Status {
        Status {
            state,
            grandmaster: [leader; 8],
            offset_ns: 0.0,
            delay_ns: 0.0,
            mapping: idn_open_protocol::ptp::Mapping {
                mono_ns: 0,
                site_ns: 0,
                rate: 1.0,
            },
            two_domains: false,
            grandmaster_priority1: 128,
        }
    }

    /// Each Node says its own clock's changes: what one said doesn't silence another in the
    /// same process.
    #[test]
    fn two_nodes_each_say_their_clocks_lock() {
        let t = Instant::now();
        let on = status(State::Slave { locked: true }, 1);
        let off = status(State::Slave { locked: false }, 1);
        let (mut a, mut b) = (ClockSaid::default(), ClockSaid::default());
        for node in [&mut a, &mut b] {
            assert!(node.lines(&off, t).is_empty(), "as it was found");
            let won = node.lines(&on, t);
            assert_eq!(won.len(), 1);
            assert!(won[0].contains("locked to 01-01"), "{won:?}");
            assert!(node.lines(&on, t).is_empty(), "said once");
            let split = Status {
                two_domains: true,
                ..on.clone()
            };
            assert!(node.lines(&split, t)[0].contains("two time domains"));
            assert!(node.lines(&split, t).is_empty());
            assert!(node.lines(&on, t)[0].contains("one time domain again"));
        }
    }

    /// Each change of the leader is told once, with both identities: another clock's, this
    /// machine's own; not the first, nor a clock that listens or leads again.
    #[test]
    fn a_new_leader_is_told_with_the_old_one() {
        let follows = |n| status(State::Slave { locked: true }, n);
        let mut c = ClockSaid::default();
        assert_eq!(c.leader_change(&status(State::Listening, 9)), None);
        assert_eq!(c.leader_change(&follows(1)), None, "the first");
        assert_eq!(c.leader_change(&follows(1)), None);
        let (text, f) = c.leader_change(&follows(2)).unwrap();
        assert!(text.contains("from 01-01-01-01-01-01-01-01 to 02-02"));
        assert_eq!(f["from"], "01-01-01-01-01-01-01-01");
        assert_eq!(f["to"], "02-02-02-02-02-02-02-02");
        assert_eq!(f["leads"], false);
        assert_eq!(c.leader_change(&follows(2)), None, "told once");
        // Started again: it listens, and finds the same one.
        assert_eq!(c.leader_change(&status(State::Listening, 9)), None);
        assert_eq!(c.leader_change(&follows(2)), None);
        let (text, f) = c.leader_change(&status(State::Master, 9)).unwrap();
        assert!(text.ends_with("(this machine)"), "{text}");
        assert_eq!(f["leads"], true);
        assert_eq!(c.leader_change(&status(State::Master, 8)), None);
    }

    /// The leaders of the setting are followed only; none set: as the switch says.
    #[test]
    fn the_setting_names_the_leaders() {
        let mut s = ClockSettings::default();
        assert_eq!(leaders_of(&s, None), None);
        assert_eq!(leaders_of(&s, Some(vec![[1; 8]])), Some(vec![[1; 8]]));
        s.leaders = vec![[2; 8]];
        assert_eq!(leaders_of(&s, None), Some(vec![[2; 8]]));
        assert_eq!(leaders_of(&s, Some(vec![[1; 8]])), Some(vec![[2; 8]]));
        s.leaders_unread = Some("desk".into());
        assert_eq!(leaders_of(&s, None), Some(vec![]), "none, rather than any");
    }

    /// Losses are spaced; one held back is said, as the state it is in, once the time is
    /// over. A new leader taken over from is one line.
    #[test]
    fn a_flapping_lock_is_said_now_and_then() {
        let t = Instant::now();
        let on = status(State::Slave { locked: true }, 1);
        let off = status(State::Slave { locked: false }, 1);
        let mut c = ClockSaid::default();
        c.lines(&on, t);
        assert!(c.lines(&off, t)[0].contains("lost its lock"));
        assert!(c.lines(&on, t)[0].contains("locked to"));
        assert!(c.lines(&off, t).is_empty(), "held back");
        assert!(c.lines(&off, t + SAID_EVERY / 2).is_empty());
        let later = c.lines(&off, t + SAID_EVERY);
        assert_eq!(later, ["site clock: not locked (slave)"]);
        let mut c = ClockSaid::default();
        c.lines(&status(State::Master, 1), t);
        let taken = c.lines(&status(State::Slave { locked: false }, 2), t);
        assert_eq!(taken.len(), 1);
        assert!(taken[0].contains("following 02-02"), "{taken:?}");
    }
}

#[cfg(test)]
mod joined_tests {
    use super::*;

    /// The clock starts again when its interface went and came back, or another took its
    /// place; not while its own is there, nor while there is none.
    #[test]
    fn the_clock_follows_its_interface() {
        let nic = |name: &str, last: u8| Interface {
            name: name.into(),
            addr: Ipv4Addr::new(192, 168, 1, last),
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            loopback: false,
            index: 0,
        };
        let (lan, wifi) = (nic("lan", 10), nic("wifi", 20));
        let (both, only_wifi) = ([lan.clone(), wifi.clone()], [wifi.clone()]);
        let now = |up: &[Interface], route: Option<&Interface>| {
            JoinedAt::now(None, up, route.map(|i| i.addr))
        };

        let mut j = now(&both, Some(&lan));
        assert_eq!(j.at, Some(lan.clone()));
        // Its own still there: kept, also as the system chooses another.
        assert!(!j.moved(&both, &now(&both, Some(&lan))));
        assert!(!j.moved(&both, &now(&both, Some(&wifi))));
        // Gone with nothing else up: waits. Back at the same address: again.
        assert!(!j.moved(&[], &now(&[], None)));
        assert!(j.moved(&both, &now(&both, Some(&lan))));

        // Away and back between two looks: another number, where the system gives them.
        let numbered = |index| {
            [Interface {
                index,
                ..lan.clone()
            }]
        };
        let mut j = now(&numbered(2), Some(&lan));
        assert!(!j.moved(&numbered(2), &now(&numbered(2), Some(&lan))));
        assert!(j.moved(&numbered(7), &now(&numbered(7), Some(&lan))));

        // Another in its place.
        let mut j = now(&both, Some(&lan));
        assert!(j.moved(&only_wifi, &now(&only_wifi, Some(&wifi))));
        // Started with none: as soon as there is one.
        let mut j = now(&[], None);
        assert!(!j.moved(&[], &now(&[], None)));
        assert!(j.moved(&only_wifi, &now(&only_wifi, Some(&wifi))));

        // One set by hand: only that one, whatever else is up.
        let set = |up: &[Interface]| JoinedAt::now(Some(lan.addr), up, Some(wifi.addr));
        let mut j = set(&both);
        assert!(!j.moved(&only_wifi, &set(&only_wifi)));
        assert!(j.moved(&both, &set(&both)));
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
    /// tick, to bridge again the next.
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
