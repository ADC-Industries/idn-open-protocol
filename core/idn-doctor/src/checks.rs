//! The checks themselves (the order `idn doctor` prints them in).

mod off_site;

use super::*;
use idn_common::net::Link;
use idn_open_protocol::discovery::{self, BrowseOptions, Source};
use idn_open_protocol::frame::{Limits, read_frame};
use idn_open_protocol::input::{
    ConnectionState, Input, InputConfig, InputEvent, InputStats, Transport,
};
use std::net::TcpStream;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Service types typical of phones, TVs and speakers: their presence suggests the AV
/// network is shared with guests or office devices.
const CONSUMER: &[(&str, &str)] = &[
    ("_airplay._tcp", "AirPlay (Apple TV, Macs, iPhones)"),
    ("_raop._tcp", "AirPlay audio"),
    ("_googlecast._tcp", "Chromecast / Google TV"),
    ("_spotify-connect._tcp", "Spotify Connect speakers"),
    ("_companion-link._tcp", "iPhones / iPads"),
    ("_apple-mobdev2._tcp", "iPhones / iPads"),
    ("_amzn-wplay._tcp", "Amazon Fire TV"),
    ("_androidtvremote2._tcp", "Android TV"),
    ("_sonos._tcp", "Sonos speakers"),
    ("_hap._tcp", "HomeKit devices"),
];

/// What to do when the discovery server doesn't answer.
const FIX_SERVER: &str = "Check its address, that it runs, and that TCP to it isn't blocked.";
/// What to do when mDNS can't be sent.
const FIX_INTERFACE: &str =
    "Choose the interface by this machine's address (the interface option).";
/// The machine has no network ([`off_network`]), nor an address.
const NO_NETWORK: &str =
    "this machine is not on a network: no interface other than loopback has an IPv4 address";
/// What to do then.
const FIX_NO_NETWORK: &str =
    "Connect it to the AV network (a cable to the switch) and check it gets an address.";
/// What to do about a card that has its address but no link.
const FIX_LINK_DOWN: &str = "Connect it to the AV network: a cable to a switch port that is on, or the Wi-Fi. The address is already set.";

/// Whether `links` (the machine's, loopback aside) leave it without a network: none is up
/// and carrying. Queries sent then reach nobody, though the system takes them without an
/// error (on loopback, or on a card with no cable).
pub(crate) fn off_network(links: &[Link]) -> bool {
    !links.iter().any(|l| l.up && !l.addr.is_loopback())
}

/// Why `links` leave the machine without a network, and what to do about it; `None` when
/// it has one. A card with an address but no link is named (it read that no interface had
/// an address).
pub(crate) fn why_off(links: &[Link]) -> Option<(String, &'static str)> {
    if !off_network(links) {
        return None;
    }
    let named = |physical: bool| -> Vec<String> {
        links
            .iter()
            .filter(|l| !l.addr.is_loopback() && l.physical == physical)
            .map(|l| format!("{} ({})", l.name, l.addr))
            .collect()
    };
    let (cards, others) = (named(true), named(false));
    Some(match (cards.as_slice(), others.is_empty()) {
        ([], true) => (NO_NETWORK.to_owned(), FIX_NO_NETWORK),
        ([], false) => (
            format!(
                "this machine is not on a network: no network card has an IPv4 address, only virtual interfaces that are down: {}",
                others.join(", ")
            ),
            FIX_NO_NETWORK,
        ),
        ([card], _) => (
            format!(
                "this machine is not on a network: {card} has an IPv4 address, but its link is down"
            ),
            FIX_LINK_DOWN,
        ),
        (cards, _) => (
            format!(
                "this machine is not on a network: {} have IPv4 addresses, but their links are down",
                cards.join(", ")
            ),
            FIX_LINK_DOWN,
        ),
    })
}

/// What an mDNS search gave: a machine without a network (`off`: why, [`why_off`]) that
/// heard nothing had nobody to ask, which is said as that. What it did find (its own
/// sources) counts.
pub(crate) fn heard<T>(
    found: std::io::Result<Vec<T>>,
    off: Option<&str>,
) -> Result<Vec<T>, String> {
    match (found, off) {
        (Ok(v), Some(why)) if v.is_empty() => Err(format!("could not send mDNS queries: {why}")),
        (Err(_), Some(why)) => Err(format!("could not send mDNS queries: {why}")),
        (Ok(v), _) => Ok(v),
        (Err(e), None) => Err(format!("could not send mDNS queries: {e}")),
    }
}

/// Runs the checks [`Options`] asks for.
pub fn run(opts: &Options) -> Report {
    run_with(opts, |_| {})
}

/// As [`run`], telling `progress` as each group starts and each check ends (on this
/// thread). Takes a few seconds per group that listens on the network
/// ([`Options::discovery_time`], [`Options::service_types_time`]) and each media test.
pub fn run_with(opts: &Options, progress: impl FnMut(Progress<'_>)) -> Report {
    run_on(opts, progress, idn_common::net::links())
}

/// [`run_with`] on a machine with these `links`.
pub(crate) fn run_on(
    opts: &Options,
    progress: impl FnMut(Progress<'_>),
    links: Vec<Link>,
) -> Report {
    let started = Instant::now();
    let started_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let mut r = Run {
        report: Report {
            schema: SCHEMA,
            started_unix_ms,
            duration_ms: 0,
            checks: Vec::new(),
            facts: Facts {
                host: discovery::hostname(),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
                ..Facts::default()
            },
        },
        progress,
        opts,
        groups: Group::ALL.into_iter().filter(|g| opts.runs(*g)).collect(),
        index: 0,
        node: None,
        server: opts.discovery_server.clone(),
        links,
        mdns_deaf: false,
        fastest_mbps: 0,
        sources: None,
    };
    // The machine's Discovery Server, as the IDN Node has it (as `idn find` does): an
    // enrolled site lists its sources there, not on mDNS. The Node also has the clock.
    if opts.use_node {
        // Probed, not connected: dropping it at the end must not take the LAN-certificate
        // membership from a program the doctor runs in.
        let node = match &opts.node {
            Some(n) => Ok(n.clone()),
            None => idn_open_protocol::node::Node::probe(&opts.app_name).map(Arc::new),
        };
        let fact = match node {
            Ok(n) => {
                let m = n.enrollment().node_machine();
                let fact = NodeFact {
                    running: true,
                    error: None,
                    device_name: m.as_ref().and_then(|m| m.name.clone()),
                    discovery_server: m.and_then(|m| m.discovery_server),
                };
                r.node = Some(n);
                fact
            }
            Err(e) => NodeFact {
                running: false,
                error: Some(if e.kind() == std::io::ErrorKind::NotFound {
                    "none runs here".to_owned()
                } else {
                    e.to_string()
                }),
                device_name: None,
                discovery_server: None,
            },
        };
        if r.server.is_none() {
            r.server = fact.discovery_server.clone();
        }
        r.report.facts.node = Some(fact);
    }
    for g in r.groups.clone() {
        r.start(g);
        match g {
            Group::Network => r.network(),
            Group::Node => r.node_check(),
            Group::Clock => r.clock(),
            Group::Firewall => r.firewall(),
            Group::SharedNetwork => r.shared_network(),
            Group::Discovery => r.discovery(),
            Group::OffSite => r.off_site(),
            Group::Media => r.media(),
            Group::Gpu => {}
        }
    }
    r.report.duration_ms = started.elapsed().as_millis() as u64;
    r.report
}

struct Run<'a, F> {
    report: Report,
    progress: F,
    opts: &'a Options,
    groups: Vec<Group>,
    index: usize,
    /// Kept for the run: the clock comes from it.
    node: Option<Arc<idn_open_protocol::node::Node>>,
    server: Option<String>,
    /// The machine's links as the run began.
    links: Vec<Link>,
    /// No mDNS answers at all (the shared-network check).
    mdns_deaf: bool,
    fastest_mbps: u64,
    sources: Option<Vec<Source>>,
}

impl<F: FnMut(Progress<'_>)> Run<'_, F> {
    fn start(&mut self, group: Group) {
        (self.progress)(Progress::Group {
            group,
            index: self.index,
            total: self.groups.len(),
        });
        self.index += 1;
    }

    fn add(&mut self, c: Check) {
        (self.progress)(Progress::Check(&c));
        self.report.checks.push(c);
    }

    fn browse_opts(&self) -> BrowseOptions {
        BrowseOptions {
            interface: self.opts.interface,
        }
    }

    /// What to do when mDNS gave nothing to go on.
    fn fix_mdns(&self) -> &'static str {
        why_off(&self.links).map_or(FIX_INTERFACE, |(_, fix)| fix)
    }

    fn network(&mut self) {
        use ids::*;
        let g = Group::Network;
        let links: Vec<_> = self
            .links
            .iter()
            .filter(|l| !l.addr.is_loopback())
            .cloned()
            .collect();
        self.report.facts.interfaces = links
            .iter()
            .map(|l| InterfaceFact {
                name: l.name.clone(),
                addr: l.addr,
                up: l.up,
                physical: l.physical,
                wireless: l.wireless,
                speed_mbps: l.speed_mbps,
            })
            .collect();
        let up: Vec<_> = links.iter().filter(|l| l.up).collect();
        if let Some((why, fix)) = why_off(&links) {
            self.add(Check::new(g, NETWORK_UP, "Network connection", Status::Failed, why).fix(fix));
        }
        let physical: Vec<_> = up.iter().filter(|l| l.physical).collect();
        if physical.is_empty() && !up.is_empty() {
            self.add(
                Check::new(
                    g,
                    NETWORK_VIRTUAL_ONLY,
                    "Virtual interfaces only",
                    Status::Warning,
                    format!(
                        "only virtual interfaces are up ({}): results may not reflect the real network",
                        up.iter().map(|l| l.name.as_str()).collect::<Vec<_>>().join(", ")
                    ),
                )
                .fix("Run the check on the machine itself, not in a container or VM, or give the VM a bridged network card."),
            );
        }
        for l in physical {
            let desc = format!(
                "{} {}{}",
                l.name,
                l.addr,
                l.speed_mbps
                    .map_or(String::new(), |s| format!(" ({s} Mbit/s)"))
            );
            let c = if l.wireless {
                Check::new(
                    g,
                    NETWORK_INTERFACE,
                    "Network interface",
                    Status::Warning,
                    format!("{desc}: Wi-Fi. Video over Wi-Fi drops frames and adds delay."),
                )
                .fix("Use a wired connection for cameras and the presentation server.")
            } else {
                match l.speed_mbps {
                    Some(s) if s < 1000 => Check::new(
                        g,
                        NETWORK_INTERFACE,
                        "Network interface",
                        Status::Warning,
                        format!(
                            "{desc}: slower than gigabit. One 1080p stream needs roughly 20–150 Mbit/s."
                        ),
                    )
                    .fix("Use a gigabit switch port and cable (Cat 5e or better)."),
                    _ => Check::new(
                        g,
                        NETWORK_INTERFACE,
                        "Network interface",
                        Status::Ok,
                        format!("{desc}: wired"),
                    ),
                }
            };
            self.fastest_mbps = self.fastest_mbps.max(l.speed_mbps.unwrap_or(0));
            self.add(c.subject(&l.name));
        }
        if let Some(routed) = multicast_routed() {
            self.report.facts.multicast_route = Some(routed);
            self.add(Check::new(
                g,
                NETWORK_MULTICAST_ROUTE,
                "Multicast route",
                Status::Ok,
                if routed {
                    "the routing table has a default or multicast route"
                } else {
                    "no default or multicast route (fine: IDN tools query every interface directly)"
                },
            ));
        }
        if std::path::Path::new("/run/avahi-daemon/pid").exists() {
            self.report.facts.mdns_responder = Some("avahi".into());
            self.add(Check::new(
                g,
                NETWORK_MDNS_RESPONDER,
                "System mDNS responder",
                Status::Ok,
                "the system mDNS responder (Avahi) is running; IDN shares the mDNS port with it",
            ));
        }
    }

    fn node_check(&mut self) {
        let fact = self.report.facts.node.clone();
        let c = match fact {
            None => Check::new(
                Group::Node,
                ids::NODE_RUNNING,
                "IDN Node",
                Status::Skipped,
                "not asked (the IDN Node is not used)",
            ),
            Some(n) if n.running => {
                let mut s = "the IDN Node is running on this machine".to_owned();
                if let Some(sv) = &n.discovery_server {
                    s += &format!("; it uses the Discovery Server {sv}");
                }
                Check::new(Group::Node, ids::NODE_RUNNING, "IDN Node", Status::Ok, s)
            }
            Some(n) => Check::new(
                Group::Node,
                ids::NODE_RUNNING,
                "IDN Node",
                Status::Skipped,
                format!(
                    "no IDN Node answered on this machine ({}); sources are found by mDNS and there is no site clock",
                    n.error.unwrap_or_default()
                ),
            ),
        };
        self.add(c);
    }

    fn clock(&mut self) {
        let g = Group::Clock;
        let title = "Site clock";
        if self.node.is_none() {
            self.add(Check::new(
                g,
                ids::CLOCK_SITE,
                title,
                Status::Skipped,
                "no IDN Node on this machine, so no site clock to check",
            ));
            return;
        }
        let Some(c) = idn_open_protocol::node::clock::status() else {
            self.add(Check::new(
                g,
                ids::CLOCK_SITE,
                title,
                Status::Skipped,
                "the IDN Node keeps no site clock",
            ));
            return;
        };
        let usable = c.usable();
        // Finite, so the JSON report reads back (NaN would be written as null).
        let finite = |x: f64| if x.is_finite() { x } else { 0.0 };
        let (offset_ns, delay_ns) = (finite(c.offset_ns), finite(c.delay_ns));
        self.report.facts.clock = Some(ClockFact {
            state: c.state.clone(),
            locked: c.locked,
            usable,
            grandmaster: c.grandmaster.clone(),
            offset_ns,
            delay_ns,
        });
        let ptp_fix = "Check that UDP ports 319 and 320 (PTP) reach this machine and that the site's clock leader is on; it locks within a few seconds.";
        let check = match c.state.as_str() {
            "machine" => Check::new(
                g,
                ids::CLOCK_SITE,
                title,
                Status::Ok,
                "no PTP on this site: programs here share this machine's own clock",
            ),
            "master" => Check::new(
                g,
                ids::CLOCK_SITE,
                title,
                Status::Ok,
                format!(
                    "this machine leads the site clock (grandmaster {})",
                    c.grandmaster
                ),
            ),
            "slave" if usable => Check::new(
                g,
                ids::CLOCK_SITE,
                title,
                Status::Ok,
                format!(
                    "locked to the site clock (grandmaster {}, offset {:.1} µs, path delay {:.1} µs)",
                    c.grandmaster,
                    offset_ns / 1000.0,
                    delay_ns / 1000.0
                ),
            ),
            "off" => Check::new(
                g,
                ids::CLOCK_SITE,
                title,
                Status::Skipped,
                "the site clock is off on this machine",
            ),
            "faulty" | "error" => Check::new(
                g,
                ids::CLOCK_SITE,
                title,
                Status::Failed,
                format!("the site clock has a fault ({})", c.state),
            )
            .fix(ptp_fix),
            s => Check::new(
                g,
                ids::CLOCK_SITE,
                title,
                Status::Warning,
                format!("the site clock is not locked yet ({s})"),
            )
            .fix(ptp_fix),
        };
        self.add(check);
    }

    fn firewall(&mut self) {
        let g = Group::Firewall;
        let title = "Firewall";
        let Some(fact) = firewall() else {
            self.add(Check::new(
                g,
                ids::FIREWALL_STATUS,
                title,
                Status::Skipped,
                "not checked on this system",
            ));
            return;
        };
        let c = if fact.active == Some(true) {
            let windows: Vec<&str> = fact
                .names
                .iter()
                .filter_map(|n| n.strip_prefix("windows:"))
                .collect();
            let what = if windows.is_empty() {
                format!("a firewall is on ({})", fact.names.join(", "))
            } else {
                format!(
                    "Windows Firewall is on for these profiles: {}",
                    windows.join(", ")
                )
            };
            Check::new(
                g,
                ids::FIREWALL_STATUS,
                title,
                Status::Ok,
                format!("{what}; the checks below show whether it blocks discovery or media"),
            )
        } else if fact.active.is_none() {
            Check::new(
                g,
                ids::FIREWALL_STATUS,
                title,
                Status::Skipped,
                "could not tell whether a firewall is on",
            )
        } else if cfg!(windows) {
            Check::new(
                g,
                ids::FIREWALL_STATUS,
                title,
                Status::Ok,
                "Windows Firewall is off for every profile",
            )
        } else {
            Check::new(
                g,
                ids::FIREWALL_STATUS,
                title,
                Status::Ok,
                "no ufw or firewalld running (other nftables/iptables rules are not looked at)",
            )
        };
        self.report.facts.firewall = Some(fact);
        self.add(c);
    }

    fn firewall_on(&self) -> bool {
        self.report
            .facts
            .firewall
            .as_ref()
            .is_some_and(|f| f.active == Some(true))
    }

    fn shared_network(&mut self) {
        let g = Group::SharedNetwork;
        let title = "Phones and TVs on the AV network";
        let id = ids::SHARED_NETWORK_DEVICES;
        let types = discovery::service_types(self.opts.service_types_time, &self.browse_opts());
        let off = why_off(&self.links).map(|(why, _)| why);
        let c = match heard(types, off.as_deref()) {
            Ok(types) => {
                self.mdns_deaf = types.is_empty();
                self.report.facts.mdns_service_types = Some(types.len());
                let mut found: Vec<&str> = CONSUMER
                    .iter()
                    .filter(|(t, _)| types.iter().any(|x| x.starts_with(t)))
                    .map(|(_, d)| *d)
                    .collect();
                found.dedup();
                self.report.facts.consumer_devices = found.iter().map(|s| s.to_string()).collect();
                if types.is_empty() {
                    // A working mDNS network always shows at least one service type (this
                    // machine's own responder, the video sources…): no answers means the
                    // check could not run, e.g. a firewall that drops mDNS replies.
                    Check::new(
                        g,
                        id,
                        title,
                        Status::Warning,
                        "could not check for phones and TVs: no mDNS answers arrived",
                    )
                    .fix("A firewall may block UDP port 5353 (mDNS); allow it.")
                } else if found.is_empty() {
                    Check::new(
                        g,
                        id,
                        title,
                        Status::Ok,
                        format!(
                            "no phones, TVs or speakers announce themselves here ({} service types seen)",
                            types.len()
                        ),
                    )
                } else {
                    Check::new(
                        g,
                        id,
                        title,
                        Status::Warning,
                        format!(
                            "consumer devices are on this network: {}. If guest or office Wi-Fi shares it, anyone can see and watch your video feeds, and phones can slow it down.",
                            found.join(", ")
                        ),
                    )
                    .fix("Put AV equipment on its own network or VLAN.")
                }
            }
            Err(e) => Check::new(g, id, title, Status::Failed, e).fix(self.fix_mdns()),
        };
        self.add(c);
    }

    /// The sources, found once (the discovery group, or a media test of all of them).
    fn find_sources(&mut self) -> Result<Vec<Source>, String> {
        if let Some(s) = &self.sources {
            return Ok(s.clone());
        }
        let found = match &self.server {
            Some(sv) => discovery::ds::server_addr(sv)
                .and_then(|a| discovery::ds::query_sources(a, self.opts.discovery_time))
                .map_err(|e| e.to_string()),
            None => heard(
                discovery::browse(self.opts.discovery_time, &self.browse_opts()),
                why_off(&self.links).map(|(why, _)| why).as_deref(),
            ),
        };
        if let Ok(s) = &found {
            self.sources = Some(s.clone());
        }
        found
    }

    fn discovery(&mut self) {
        let g = Group::Discovery;
        let found = self.find_sources();
        let server = self.server.clone();
        let title = "Sources found";
        let sources = match (found, &server) {
            (Ok(v), Some(sv)) => {
                self.add(Check::new(
                    g,
                    ids::DISCOVERY_SERVER,
                    "Discovery Server",
                    Status::Ok,
                    format!("discovery server {sv} answered with {} source(s)", v.len()),
                ));
                v
            }
            (Err(e), Some(sv)) => {
                self.add(
                    Check::new(
                        g,
                        ids::DISCOVERY_SERVER,
                        "Discovery Server",
                        Status::Failed,
                        format!("discovery server {sv}: {e}"),
                    )
                    .fix(FIX_SERVER),
                );
                Vec::new()
            }
            // Nothing could be asked: said as that, not as "no sources found" (whose
            // advice is about the cameras).
            (Err(e), None) => {
                self.add(
                    Check::new(g, ids::DISCOVERY_SOURCES, title, Status::Failed, e)
                        .fix(self.fix_mdns()),
                );
                self.report.facts.discovery = Some(DiscoveryFact {
                    server: None,
                    sources: Vec::new(),
                });
                return;
            }
            (Ok(v), None) => v,
        };
        let c = if !sources.is_empty() {
            Check::new(
                g,
                ids::DISCOVERY_SOURCES,
                title,
                Status::Ok,
                format!(
                    "{} source(s) found{}",
                    sources.len(),
                    if server.is_some() { "" } else { " by mDNS" }
                ),
            )
        } else if self.mdns_deaf && server.is_none() {
            // Nothing found and nothing answered: one cause explains both.
            Check::new(
                g,
                ids::DISCOVERY_SOURCES,
                title,
                Status::Failed,
                "no sources found, and this machine receives no mDNS answers at all: a firewall on this machine probably blocks UDP port 5353",
            )
            .fix("Allow UDP port 5353 in (and UDP in general for video).")
        } else {
            Check::new(
                g,
                ids::DISCOVERY_SOURCES,
                title,
                Status::Warning,
                "no sources found",
            )
            .fix("Check that cameras and senders are powered, on this network, and in the same groups (default \"public\").")
        };
        self.add(c);
        let mut facts = Vec::new();
        for s in &sources {
            let mut fact = SourceFact {
                name: s.name.clone(),
                addr: None,
                groups: s.groups.clone(),
                reachable: false,
                greeted: false,
                connect_ms: None,
            };
            let Some(addr) = s.socket_addr() else {
                self.add(
                    Check::new(
                        g,
                        ids::DISCOVERY_SOURCE,
                        "Source",
                        Status::Warning,
                        format!("{}: announced, but its address did not resolve", s.name),
                    )
                    .subject(&s.name),
                );
                facts.push(fact);
                continue;
            };
            fact.addr = Some(addr.to_string());
            let t = Instant::now();
            let c = match TcpStream::connect_timeout(&addr, self.opts.connect_timeout) {
                Ok(mut c) => {
                    let ms = t.elapsed().as_secs_f64() * 1000.0;
                    fact.reachable = true;
                    fact.connect_ms = Some(ms.round() as u64);
                    let _ = c.set_read_timeout(Some(self.opts.connect_timeout));
                    fact.greeted = read_frame(&mut c, &Limits::default())
                        .ok()
                        .flatten()
                        .and_then(|f| f.text_payload().ok().map(|x| x.starts_with("<ndi_version")))
                        .unwrap_or(false);
                    if fact.greeted {
                        Check::new(
                            g,
                            ids::DISCOVERY_SOURCE,
                            "Source",
                            Status::Ok,
                            format!(
                                "{} at {addr}: reachable ({ms:.1} ms), groups {}",
                                s.name,
                                s.groups.join(",")
                            ),
                        )
                    } else {
                        Check::new(
                            g,
                            ids::DISCOVERY_SOURCE,
                            "Source",
                            Status::Warning,
                            format!(
                                "{} at {addr}: port open but it did not greet like a video source",
                                s.name
                            ),
                        )
                    }
                }
                Err(e) => Check::new(
                    g,
                    ids::DISCOVERY_SOURCE,
                    "Source",
                    Status::Failed,
                    format!("{} at {addr}: cannot connect ({e})", s.name),
                )
                .fix(format!(
                    "A firewall may be blocking TCP {}; allow it on the sender and this machine.",
                    addr.port()
                )),
            };
            self.add(c.subject(&s.name));
            facts.push(fact);
        }
        self.report.facts.discovery = Some(DiscoveryFact {
            server,
            sources: facts,
        });
    }

    fn media(&mut self) {
        let g = Group::Media;
        let names: Vec<String> = if self.opts.test_all {
            match self.find_sources() {
                Ok(v) => v.into_iter().map(|s| s.name).collect(),
                // Said, not taken for "none found": the discovery group (which says it
                // too) may not run.
                Err(e) => {
                    let (why, fix) = match &self.server {
                        Some(sv) => (format!("discovery server {sv}: {e}"), FIX_SERVER),
                        None => (e, self.fix_mdns()),
                    };
                    self.add(
                        Check::new(
                            g,
                            ids::MEDIA_RECEIVE,
                            "Receiving",
                            Status::Failed,
                            format!("could not list the sources: {why}"),
                        )
                        .fix(fix),
                    );
                    return;
                }
            }
        } else {
            self.opts.test.clone()
        };
        if names.is_empty() {
            self.add(Check::new(
                g,
                ids::MEDIA_RECEIVE,
                "Receiving",
                Status::Skipped,
                if self.opts.test_all {
                    "no sources found to receive"
                } else {
                    "no source named to receive"
                },
            ));
            return;
        }
        let udp_fix = if self.firewall_on() {
            "The firewall on this machine (or one on the network) blocks UDP: allow UDP in, or use TCP transports."
        } else {
            "A firewall on this machine or the network blocks UDP: allow UDP in, or use TCP transports."
        };
        let mut total_mbps = 0.0;
        for name in &names {
            let mut fact = MediaFact {
                name: name.clone(),
                connected: false,
                error: None,
                frames_per_s: 0.0,
                video_mbps: 0.0,
                audio_mbps: 0.0,
                decode_errors: 0,
                via: Vec::new(),
                rtt_ms: None,
                encrypted: None,
            };
            let m = self.receive(name, vec![Transport::Quic]);
            if !m.connected {
                self.add(
                    Check::new(
                        g,
                        ids::MEDIA_RECEIVE,
                        "Receiving",
                        Status::Failed,
                        format!("{name}: could not connect ({})", m.error),
                    )
                    .subject(name),
                );
                fact.error = Some(m.error);
                self.report.facts.media.push(fact);
                continue;
            }
            fact.connected = true;
            let st = m.stats;
            if st.video == 0 {
                // Control works but no media over QUIC: UDP is probably filtered. Retry
                // with media on the control connection to tell the two apart.
                let m2 = self.receive(name, Vec::new());
                let c = if m2.stats.video > 0 {
                    Check::new(
                        g,
                        ids::MEDIA_RECEIVE,
                        "Receiving",
                        Status::Failed,
                        format!("{name}: connects, but no video over QUIC/UDP"),
                    )
                    .fix(udp_fix)
                } else {
                    Check::new(
                        g,
                        ids::MEDIA_RECEIVE,
                        "Receiving",
                        Status::Failed,
                        format!("{name}: connects, but sends no video at all"),
                    )
                    .fix("Check that the source is producing pictures.")
                };
                fact.error = Some(c.explanation.clone());
                self.add(c.subject(name));
                self.report.facts.media.push(fact);
                continue;
            }
            let dur = m.secs;
            let fps = if dur > 0.0 {
                st.video as f64 / dur
            } else {
                0.0
            };
            let vmbps = st.video_bytes as f64 * 8.0 / dur.max(0.001) / 1e6;
            let ambps = st.audio_bytes as f64 * 8.0 / dur.max(0.001) / 1e6;
            let mbps = vmbps + ambps;
            total_mbps += mbps;
            let via: Vec<String> = st
                .via
                .keys()
                .filter(|k| k.starts_with("video via"))
                .cloned()
                .collect();
            let mut msg = format!(
                "{name}: {fps:.1} frames/s, {mbps:.1} Mbit/s ({vmbps:.1} video + {ambps:.1} audio), {} decode errors ({})",
                st.video_errors,
                via.join(", ")
            );
            // IDN sources also report their side (stats/1).
            if let Some(rtt) = st.rtt_ms {
                msg += &format!(", round trip {rtt:.1} ms");
            }
            if let Some(s) = &st.sender_report {
                msg += &format!(
                    ", sender: quality {} / encode {:.1} ms / {} frames skipped",
                    s.q, s.enc_ms, s.v_skipped
                );
                if s.v_skipped > 0 {
                    self.add(
                        Check::new(
                            g,
                            ids::MEDIA_SENDER_SKIPPED,
                            "Frames skipped by the sender",
                            Status::Warning,
                            format!(
                                "{name}: the sender skipped {} frames for this receiver",
                                s.v_skipped
                            ),
                        )
                        .fix("The network or this receiver is too slow: use a wired gigabit link, or lower the quality.")
                        .subject(name),
                    );
                }
            }
            // secure/1 (§E.8.4): encrypted, and on which path.
            if self.opts.secure.is_some() {
                fact.encrypted = Some(st.encrypted);
                let c = if !st.encrypted {
                    Check::new(
                        g,
                        ids::MEDIA_ENCRYPTION,
                        "Encryption",
                        Status::Warning,
                        format!("{name}: NOT encrypted — the source has no passphrase, a different one, or is an NDI device"),
                    )
                    .fix("Give the source the site's passphrase, or enrol both in the site.")
                } else if st.secure_fallback {
                    // Encrypted all the same: the blocked UDP is the receive check's to say
                    // (the fix sat here while receiving read ok).
                    Check::new(
                        g,
                        ids::MEDIA_ENCRYPTION,
                        "Encryption",
                        Status::Ok,
                        format!("{name}: encrypted (on the control connection)"),
                    )
                } else {
                    Check::new(
                        g,
                        ids::MEDIA_ENCRYPTION,
                        "Encryption",
                        Status::Ok,
                        format!("{name}: encrypted (secure QUIC)"),
                    )
                };
                self.add(c.subject(name));
            }
            fact.frames_per_s = fps;
            fact.video_mbps = vmbps;
            fact.audio_mbps = ambps;
            fact.decode_errors = st.video_errors as u64;
            fact.via = via;
            fact.rtt_ms = st.rtt_ms.filter(|r| r.is_finite());
            let c = if st.video_errors > 0 || st.hx_discarded > 0 {
                // Say what actually went wrong.
                let mut why = Vec::new();
                if st.video_errors > 0 {
                    why.push(format!(
                        "{} pictures did not decode (an incompatible or damaged stream)",
                        st.video_errors
                    ));
                }
                if st.hx_discarded > 0 {
                    why.push(format!("{} HX frames lost", st.hx_discarded));
                }
                let mut c = Check::new(
                    g,
                    ids::MEDIA_RECEIVE,
                    "Receiving",
                    Status::Warning,
                    format!("{msg}; {}", why.join("; ")),
                );
                if st.hx_discarded > 0 {
                    c = c.fix("Check cabling and switch ports.");
                }
                c
            } else if st.secure_fallback {
                // Pictures come, but on the control connection: UDP (secure QUIC) is blocked,
                // which costs the link's speed and its own recovery from loss.
                Check::new(
                    g,
                    ids::MEDIA_RECEIVE,
                    "Receiving",
                    Status::Warning,
                    format!(
                        "{msg}; on the control connection because UDP (secure QUIC) is blocked"
                    ),
                )
                .fix(udp_fix)
            } else {
                Check::new(g, ids::MEDIA_RECEIVE, "Receiving", Status::Ok, msg)
            };
            self.add(c.subject(name));
            self.report.facts.media.push(fact);
        }
        if total_mbps > 0.0 && self.fastest_mbps > 0 {
            let share = total_mbps / self.fastest_mbps as f64;
            let c = if share > 0.7 {
                Check::new(
                    g,
                    ids::MEDIA_BANDWIDTH,
                    "Bandwidth",
                    Status::Warning,
                    format!(
                        "the tested streams use {total_mbps:.0} Mbit/s, {:.0}% of this link",
                        share * 100.0
                    ),
                )
                .fix("Lower the quality or bitrate, or use a faster link.")
            } else {
                Check::new(
                    g,
                    ids::MEDIA_BANDWIDTH,
                    "Bandwidth",
                    Status::Ok,
                    format!(
                        "bandwidth: {total_mbps:.0} Mbit/s of {} Mbit/s ({:.0}%)",
                        self.fastest_mbps,
                        share * 100.0
                    ),
                )
            };
            self.add(c);
        }
    }

    /// Receives `name` on these transports: connects, then measures from a second after
    /// the first frame (so start-up effects — a transport being chosen, a queued frame or
    /// two — don't distort the rate).
    fn receive(&self, name: &str, transports: Vec<Transport>) -> Measured {
        let cfg = InputConfig {
            transports,
            reconnect: false,
            discovery_server: self.server.clone(),
            // (What the list doesn't have is the finding.)
            mdns_fallback: false.into(),
            interface: self.opts.interface,
            queue: 256,
            secure: self.opts.secure.clone(),
            ..InputConfig::new(name)
        };
        let Ok(input) = Input::open(cfg) else {
            return Measured {
                connected: false,
                stats: InputStats::default(),
                secs: 0.0,
                error: "could not start a receiver".into(),
            };
        };
        let (mut connected, mut first, mut err) = (false, None::<Instant>, String::new());
        let connect_by = Instant::now() + self.opts.media_connect_timeout;
        while !connected && err.is_empty() && Instant::now() < connect_by {
            match input.recv(Duration::from_millis(200)) {
                Some(InputEvent::State(ConnectionState::Connected(_))) => connected = true,
                Some(InputEvent::State(ConnectionState::Lost(e))) => err = e,
                _ => {}
            }
        }
        if !connected {
            if err.is_empty() {
                err = format!(
                    "no answer within {} s",
                    self.opts.media_connect_timeout.as_secs()
                );
            }
            return Measured {
                connected: false,
                stats: input.stats(),
                secs: 0.0,
                error: err,
            };
        }
        let end = Instant::now()
            + self.opts.media_time.max(Duration::from_secs(3))
            + Duration::from_secs(1);
        let mut base: Option<(Instant, InputStats)> = None;
        while Instant::now() < end {
            if let Some(InputEvent::Video(_) | InputEvent::Compressed(_)) =
                input.recv(Duration::from_millis(200))
            {
                first.get_or_insert_with(Instant::now);
            }
            if base.is_none() && first.is_some_and(|t| t.elapsed() >= Duration::from_secs(1)) {
                base = Some((Instant::now(), input.stats()));
            }
        }
        let mut st = input.stats();
        let secs = match &base {
            Some((t, b)) => {
                st.video -= b.video;
                st.video_bytes -= b.video_bytes;
                st.audio_bytes -= b.audio_bytes;
                t.elapsed().as_secs_f64()
            }
            None => first.map_or(0.0, |t| t.elapsed().as_secs_f64()),
        };
        Measured {
            connected,
            stats: st,
            secs,
            error: err,
        }
    }
}

struct Measured {
    connected: bool,
    stats: InputStats,
    secs: f64,
    error: String,
}

/// Whether the routing table has a default route or a route for 224.0.0.0/4 (Linux;
/// `None` elsewhere).
fn multicast_routed() -> Option<bool> {
    let t = std::fs::read_to_string("/proc/net/route").ok()?;
    Some(t.lines().skip(1).any(|l| {
        let f: Vec<&str> = l.split_whitespace().collect();
        f.len() > 7 && (f[1] == "00000000" || f[1] == "000000E0")
    }))
}

/// The firewall on this machine: ufw (enabled in its settings) and firewalld (running) on
/// Linux; each Windows Firewall profile that is on (Group Policy's setting, else the
/// machine's own).
fn firewall() -> Option<FirewallFact> {
    #[cfg(target_os = "linux")]
    {
        let mut names = Vec::new();
        if std::fs::read_to_string("/etc/ufw/ufw.conf").is_ok_and(|t| {
            t.lines()
                .any(|l| l.trim().eq_ignore_ascii_case("ENABLED=yes"))
        }) {
            names.push("ufw".to_owned());
        }
        let firewalld = std::fs::read_dir("/proc").is_ok_and(|d| {
            d.flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .bytes()
                    .all(|b| b.is_ascii_digit())
                    && std::fs::read_to_string(e.path().join("comm"))
                        .is_ok_and(|c| c.trim() == "firewalld")
            })
        });
        if firewalld {
            names.push("firewalld".to_owned());
        }
        Some(FirewallFact {
            active: Some(!names.is_empty()),
            names,
        })
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
        // Group Policy's setting overrides the machine's own (only the
        // local one was read).
        const POLICY: &str = r"SOFTWARE\Policies\Microsoft\WindowsFirewall";
        const LOCAL: &str =
            r"SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy";
        let mut names = Vec::new();
        let mut known = false;
        for (policy_key, local_key, name) in [
            ("DomainProfile", "DomainProfile", "windows:domain"),
            ("PrivateProfile", "StandardProfile", "windows:private"),
            ("PublicProfile", "PublicProfile", "windows:public"),
        ] {
            let on = |base: &str, key: &str| {
                idn_common::win::reg_dword(
                    HKEY_LOCAL_MACHINE,
                    &format!(r"{base}\{key}"),
                    "EnableFirewall",
                )
            };
            if let Some(v) = on(POLICY, policy_key).or_else(|| on(LOCAL, local_key)) {
                known = true;
                if v != 0 {
                    names.push(name.to_owned());
                }
            }
        }
        Some(FirewallFact {
            active: known.then_some(!names.is_empty()),
            names,
        })
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        None
    }
}
