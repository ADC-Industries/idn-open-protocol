//! Two networks at once (`roads/1`): an output's pictures and sound sent to an input over
//! two networks at the same time, so that losing one of them (a cable out, a switch dead)
//! is neither heard nor seen.
//!
//! Each network's way to the input is called a road here: a whole IDN link session of its
//! own ([`crate::link`]), encrypted as any other, with its own connection from one address
//! of the input's machine to one of the output's. The receiver opens links, so it is the
//! sender that says where it can be reached: an [`Offer`] on the first link names its
//! addresses, and the input connects to a second one over another of its own interfaces.
//! The same pictures and blocks of sound, with the same stamps and sample numbers, then
//! come over both; the input takes whichever copy is there first (`input/roads.rs`).
//!
//! What is asked for is a setting of the output ([`Networks`],
//! [`OutputConfig::networks`](crate::api::OutputConfig::networks)), else the machine's
//! (`IDN_NETWORKS`), else one network as ever. An input takes part unless
//! [`InputConfig::two_networks`](crate::input::InputConfig::two_networks) is off. It costs
//! twice the bytes, on two networks; on one machine nothing is ever sent twice.

use crate::control::Element;
use idn_common::net::Link;
use idn_common::sync::LockOk as _;
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The extension token: a receiver that lists it takes an [`Offer`].
pub const TOKEN: &str = "roads/1";

/// The message an [`Offer`] is.
pub(crate) const OFFER: &str = "x_idn_roads";

/// The attribute of `ndi_enabled_streams` that says which sessions are one receiver's: a
/// word of the receiver's choosing, the same on both roads.
pub(crate) const ROAD: &str = "x_idn_road";

/// The most addresses an offer names, and the longest [`ROAD`] word kept.
const MOST_ADDRESSES: usize = 8;
pub(crate) const MOST_ROAD: usize = 64;

/// How many networks an output sends over ([`Networks`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NetworksMode {
    /// One: the network the receiver reached it on.
    #[default]
    One,
    /// Two at once to every receiver that can be reached so. A receiver that can't, or
    /// while one network is away, runs on one and says so
    /// ([`InputEvent::Networks`](crate::input::InputEvent::Networks)).
    Both,
    /// Two where both machines plainly are on two wired networks together, each interface
    /// of one in the same subnet as one of the other's; else one, with nothing said.
    Auto,
}

impl NetworksMode {
    /// `one`, `both` or `auto`.
    pub fn name(self) -> &'static str {
        match self {
            NetworksMode::One => "one",
            NetworksMode::Both => "both",
            NetworksMode::Auto => "auto",
        }
    }

    /// The mode of a name.
    pub fn from_name(s: &str) -> Option<Self> {
        match s {
            "one" => Some(NetworksMode::One),
            "both" => Some(NetworksMode::Both),
            "auto" => Some(NetworksMode::Auto),
            _ => None,
        }
    }
}

/// The networks an output sends over: how many, and which.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Networks {
    /// One network, both, or as the receiver can take it.
    pub mode: NetworksMode,
    /// The interfaces to use, by name (`eth0`, `Ethernet 2`) or IPv4 address. Empty (the
    /// default): every network card of the machine (for
    /// [`Auto`](NetworksMode::Auto) the wired ones).
    pub interfaces: Vec<String>,
}

impl Networks {
    /// Two networks at once, on the machine's network cards.
    pub fn both() -> Self {
        NetworksMode::Both.into()
    }

    /// From a setting's text: `one`, `both` or `auto`, then, after a colon, the interfaces
    /// with commas between them: `both:eth0,eth1`, `both:10.0.1.5,10.0.2.5`.
    pub fn parse(s: &str) -> Option<Self> {
        let (mode, names) = match s.trim().split_once(':') {
            Some((mode, names)) => (mode, names),
            None => (s.trim(), ""),
        };
        Some(Networks {
            mode: NetworksMode::from_name(mode.trim())?,
            interfaces: names
                .split(',')
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
                .collect(),
        })
    }

    /// The machine's setting (`IDN_NETWORKS`), if it has one. A text that says nothing is
    /// said in the log once and counts as none.
    pub fn of_machine() -> Option<Self> {
        let text = idn_common::switches::value("IDN_NETWORKS")?;
        let set = Self::parse(&text);
        static SAID: AtomicBool = AtomicBool::new(false);
        if set.is_none() && !SAID.swap(true, Ordering::Relaxed) {
            crate::log::log(&format!(
                "IDN_NETWORKS={text:?} isn't one, both or auto (then :interface,interface): one network"
            ));
        }
        set
    }

    /// The addresses to offer receivers, of the machine's `links`: one of each card, those
    /// named in the order they are named. A link that is down is among them (its cable may
    /// be back in a moment), but not for [`Auto`](NetworksMode::Auto).
    fn addresses(&self, links: &[Link]) -> Vec<(Ipv4Addr, u8)> {
        let mut out: Vec<(Ipv4Addr, u8)> = Vec::new();
        let auto = self.mode == NetworksMode::Auto;
        if self.interfaces.is_empty() {
            let mut cards: Vec<&str> = Vec::new();
            for l in links.iter().filter(|l| l.physical) {
                // (A card's second address is no second network.)
                let card = card_of(&l.name);
                if cards.contains(&card) || (auto && (l.wireless || !l.up)) {
                    continue;
                }
                cards.push(card);
                out.push((l.addr, l.prefix));
            }
        } else {
            for name in &self.interfaces {
                let named = links
                    .iter()
                    .find(|l| l.name == *name || l.addr.to_string() == *name);
                if let Some(l) = named
                    && !out.contains(&(l.addr, l.prefix))
                    && (l.up || !auto)
                {
                    out.push((l.addr, l.prefix));
                }
            }
        }
        out.truncate(MOST_ADDRESSES);
        out
    }

    /// What to offer a receiver on a machine with `links`; `None` for one network, and with
    /// [`Auto`](NetworksMode::Auto) where there aren't two.
    pub(crate) fn offer(&self, links: &[Link]) -> Option<Offer> {
        let auto = match self.mode {
            NetworksMode::One => return None,
            NetworksMode::Both => false,
            NetworksMode::Auto => true,
        };
        let addresses = self.addresses(links);
        (!addresses.is_empty() && (!auto || addresses.len() > 1))
            .then_some(Offer { auto, addresses })
    }
}

impl From<NetworksMode> for Networks {
    fn from(mode: NetworksMode) -> Self {
        Networks {
            mode,
            interfaces: Vec::new(),
        }
    }
}

/// The card an address's label or numbered name belongs to (`eth0:1`, `Ethernet (2)`).
fn card_of(name: &str) -> &str {
    let name = name.split(':').next().unwrap_or(name);
    match name.rsplit_once(" (") {
        Some((card, n)) if n.strip_suffix(')').is_some_and(|n| n.parse::<u8>().is_ok()) => card,
        _ => name,
    }
}

/// Where a sender can be reached, for a second road to it: said on a link's control stream
/// to a receiver that listed [`TOKEN`]. The port is the link's own.
///
/// `<x_idn_roads mode="both" addrs="10.0.1.5/24,10.0.2.5/24"/>`
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Offer {
    /// Only where both ends plainly have two networks ([`NetworksMode::Auto`]).
    pub(crate) auto: bool,
    /// The sender's addresses, each with its subnet's prefix length.
    pub(crate) addresses: Vec<(Ipv4Addr, u8)>,
}

/// The way chosen for a second road.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Way {
    /// The sender's address.
    pub(crate) to: Ipv4Addr,
    /// This machine's address it goes out from, and that interface's name.
    pub(crate) from: Ipv4Addr,
    pub(crate) interface: String,
}

impl Offer {
    pub(crate) fn to_xml(&self) -> String {
        let list: Vec<String> = self
            .addresses
            .iter()
            .map(|(a, prefix)| format!("{a}/{prefix}"))
            .collect();
        format!(
            r#"<{OFFER} mode="{}" addrs="{}"/>"#,
            if self.auto { "auto" } else { "both" },
            list.join(",")
        )
    }

    /// From the message. `None`: it offers nothing usable. Addresses nobody can be
    /// connected to are left out.
    pub(crate) fn parse(e: &Element) -> Option<Self> {
        let auto = match e.attr("mode") {
            Some("auto") => true,
            Some("both") => false,
            _ => return None,
        };
        let loopback = SIMULATE_ROADS.load(Ordering::Relaxed);
        let addresses: Vec<(Ipv4Addr, u8)> = e
            .attr("addrs")?
            .split(',')
            .filter_map(|a| {
                let (addr, prefix) = a.trim().split_once('/')?;
                let addr: Ipv4Addr = addr.parse().ok()?;
                let prefix: u8 = prefix.parse().ok().filter(|p| *p <= 32)?;
                let usable = !addr.is_unspecified()
                    && !addr.is_multicast()
                    && !addr.is_broadcast()
                    && (loopback || !addr.is_loopback());
                usable.then_some((addr, prefix))
            })
            .take(MOST_ADDRESSES)
            .collect();
        (!addresses.is_empty()).then_some(Offer { auto, addresses })
    }

    /// The second road from this machine, with `links`, to the sender that is reached at
    /// `to` from `from` already: another of its addresses, over another interface of this
    /// machine. First one in the same subnet as one of this machine's interfaces; else,
    /// but not for [`Auto`](NetworksMode::Auto), one that `route` (the address of this
    /// machine an address is reached from) leads to another way. `None`: there is no second
    /// network between the two, or the sender is on this very machine.
    pub(crate) fn way(
        &self,
        to: Ipv4Addr,
        from: Ipv4Addr,
        links: &[Link],
        route: impl Fn(Ipv4Addr) -> Option<Ipv4Addr>,
    ) -> Option<Way> {
        if links.iter().any(|l| l.addr == to) {
            return None;
        }
        // (The card in use, with every address it has.)
        let used = links
            .iter()
            .find(|l| l.addr == from)
            .map(|l| card_of(&l.name));
        let other = |l: &&Link| {
            l.up && l.addr != from
                && Some(card_of(&l.name)) != used
                && (!self.auto || (l.physical && !l.wireless))
        };
        let offered = || self.addresses.iter().filter(move |(a, _)| *a != to);
        let way = |to: Ipv4Addr, l: &Link| Way {
            to,
            from: l.addr,
            interface: l.name.clone(),
        };
        let near = offered().find_map(|&(a, prefix)| {
            links
                .iter()
                .filter(other)
                .find(|l| l.prefix == prefix && same_subnet(l.addr, a, prefix))
                .map(|l| way(a, l))
        });
        if near.is_some() || self.auto {
            return near;
        }
        offered().find_map(|&(a, _)| {
            let from = route(a)?;
            links
                .iter()
                .filter(other)
                .find(|l| l.addr == from)
                .map(|l| way(a, l))
        })
    }
}

fn same_subnet(a: Ipv4Addr, b: Ipv4Addr, prefix: u8) -> bool {
    let mask = u32::MAX
        .checked_shl(32 - u32::from(prefix.min(32)))
        .unwrap_or(0);
    u32::from(a) & mask == u32::from(b) & mask
}

/// Takes two loopback subnets of this machine for two networks between two machines, so
/// that both roads can be tested here.
#[doc(hidden)]
pub static SIMULATE_ROADS: AtomicBool = AtomicBool::new(false);

/// The links a sender offers.
fn links_to_offer() -> Vec<Link> {
    if SIMULATE_ROADS.load(Ordering::Relaxed) {
        return simulated(1);
    }
    idn_common::net::links()
}

/// How old [`links_lately`] may be.
pub(crate) const LINKS_LOOK: Duration = Duration::from_secs(5);

/// The machine's links to offer as last looked at. Where that is [`LINKS_LOOK`] ago they are
/// looked at again on a thread of its own, once for all outputs: the system may take its
/// time, and who asks here has media to send. `None`: not looked at yet.
pub(crate) fn links_lately(now: Instant) -> Option<Arc<Vec<Link>>> {
    struct Lately {
        links: Option<Arc<Vec<Link>>>,
        asked: Option<Instant>,
    }
    static LATELY: Mutex<Lately> = Mutex::new(Lately {
        links: None,
        asked: None,
    });
    let mut lately = LATELY.lock_ok();
    if lately
        .asked
        .is_none_or(|t| now.saturating_duration_since(t) >= LINKS_LOOK)
    {
        lately.asked = Some(now);
        // (Not to be had now: at the next look.)
        let _ = std::thread::Builder::new()
            .name("idn-links".into())
            .spawn(|| {
                let links = Arc::new(links_to_offer());
                LATELY.lock_ok().links = Some(links);
            });
    }
    lately.links.clone()
}

/// The links a receiver goes out over.
pub(crate) fn links_to_go_by() -> Vec<Link> {
    if SIMULATE_ROADS.load(Ordering::Relaxed) {
        return simulated(2);
    }
    idn_common::net::links()
}

/// 127.0.0.`host`/24 on one card and 127.0.1.`host`/24 on another.
fn simulated(host: u8) -> Vec<Link> {
    [("road-a", 0), ("road-b", 1)]
        .into_iter()
        .map(|(name, net)| Link {
            name: name.into(),
            addr: Ipv4Addr::new(127, 0, net, host),
            prefix: 24,
            multicast: false,
            up: true,
            speed_mbps: None,
            physical: true,
            wireless: false,
            mac: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::parse_element;

    fn link(name: &str, addr: [u8; 4]) -> Link {
        Link {
            name: name.into(),
            addr: addr.into(),
            prefix: 24,
            multicast: true,
            up: true,
            speed_mbps: Some(1000),
            physical: true,
            wireless: false,
            mac: None,
        }
    }

    fn no_route(_: Ipv4Addr) -> Option<Ipv4Addr> {
        None
    }

    /// The setting's text: the mode, and the interfaces by name or address; anything else
    /// is no setting.
    #[test]
    fn a_setting_is_read_from_its_text() {
        assert_eq!(Networks::default().mode, NetworksMode::One);
        assert_eq!(
            Networks::parse("one"),
            Some(Networks::from(NetworksMode::One))
        );
        assert_eq!(Networks::parse(" both "), Some(Networks::both()));
        let named = Networks::parse("auto: Ethernet 2, 10.0.2.5,").unwrap();
        assert_eq!(named.mode, NetworksMode::Auto);
        assert_eq!(named.interfaces, ["Ethernet 2", "10.0.2.5"]);
        assert_eq!(Networks::parse("two"), None);
        assert_eq!(Networks::parse(""), None);
    }

    /// One address of each network card is offered, or those named, in their order; one
    /// network offers nothing, and `auto` nothing where there aren't two wired ones up.
    #[test]
    fn the_cards_or_the_named_interfaces_are_offered() {
        let mut links = vec![
            link("eth0", [10, 0, 1, 5]),
            link("eth0:1", [10, 0, 9, 5]),
            link("eth1", [10, 0, 2, 5]),
        ];
        links.push(Link {
            physical: false,
            ..link("docker0", [172, 17, 0, 1])
        });
        let offered = |n: &Networks, links: &[Link]| {
            n.offer(links).map(|o| {
                o.addresses
                    .iter()
                    .map(|(a, _)| a.to_string())
                    .collect::<Vec<_>>()
            })
        };
        let auto = Networks::from(NetworksMode::Auto);
        let two = Some(vec!["10.0.1.5".to_owned(), "10.0.2.5".to_owned()]);
        assert_eq!(offered(&Networks::default(), &links), None);
        assert_eq!(offered(&Networks::both(), &links), two);
        assert_eq!(offered(&auto, &links), two);
        let named = Networks::parse("both:eth1,172.17.0.1,eth7").unwrap();
        assert_eq!(
            offered(&named, &links),
            Some(vec!["10.0.2.5".to_owned(), "172.17.0.1".to_owned()])
        );
        // A cable out: still offered by `both`, which wants it back.
        links[2].up = false;
        assert_eq!(offered(&Networks::both(), &links), two);
        assert_eq!(offered(&auto, &links), None);
    }

    /// The offer reads back as it was written; addresses that lead nowhere are left out, and
    /// one of an unknown mode is none.
    #[test]
    fn an_offer_reads_back() {
        let o = Offer {
            auto: false,
            addresses: vec![([10, 0, 1, 5].into(), 24), ([10, 0, 2, 5].into(), 16)],
        };
        assert_eq!(Offer::parse(&parse_element(&o.to_xml()).unwrap()), Some(o));
        let read = |xml: &str| Offer::parse(&parse_element(xml).unwrap());
        let some = read(
            r#"<x_idn_roads mode="auto" addrs="0.0.0.0/0,224.0.0.1/4,x,10.0.2.5/40,10.0.3.5/24"/>"#,
        )
        .unwrap();
        assert!(some.auto);
        assert_eq!(some.addresses, vec![(Ipv4Addr::new(10, 0, 3, 5), 24)]);
        assert_eq!(
            read(r#"<x_idn_roads mode="three" addrs="10.0.3.5/24"/>"#),
            None
        );
        assert_eq!(read(r#"<x_idn_roads mode="both"/>"#), None);
    }

    /// The second road goes to another address of the sender over another card of this
    /// machine: never the card in use, a card that is down, or on the sender's own machine.
    #[test]
    fn the_second_road_takes_another_card() {
        let offer = |auto| Offer {
            auto,
            addresses: vec![([10, 0, 1, 5].into(), 24), ([10, 0, 2, 5].into(), 24)],
        };
        let mut mine = vec![link("eth0", [10, 0, 1, 9]), link("eth1", [10, 0, 2, 9])];
        let (first, second) = (Ipv4Addr::new(10, 0, 1, 5), Ipv4Addr::new(10, 0, 2, 5));
        let from = mine[0].addr;
        let want = Some(Way {
            to: second,
            from: mine[1].addr,
            interface: "eth1".into(),
        });
        for auto in [true, false] {
            assert_eq!(offer(auto).way(first, from, &mine, no_route), want);
        }
        // Back over the first, from the second.
        let back = offer(true).way(second, mine[1].addr, &mine, no_route);
        assert_eq!(back.map(|w| (w.to, w.from)), Some((first, from)));
        // The sender on this machine.
        let here = [link("eth0", [10, 0, 1, 5]), link("eth1", [10, 0, 2, 5])];
        assert_eq!(offer(false).way(first, first, &here, no_route), None);
        // Another subnet there: only by the routes, and only for `both`.
        mine[1].addr = [10, 0, 7, 9].into();
        let route = |_| Some(Ipv4Addr::new(10, 0, 7, 9));
        assert_eq!(offer(true).way(first, from, &mine, route), None);
        let way = offer(false).way(first, from, &mine, route).unwrap();
        assert_eq!((way.to, way.from), (second, mine[1].addr));
        // The routes lead there over the card in use: no second network.
        assert_eq!(offer(false).way(first, from, &mine, |_| Some(from)), None);
        mine[1].addr = [10, 0, 2, 9].into();
        mine[1].up = false;
        assert_eq!(offer(false).way(first, from, &mine, no_route), None);
        // One card with an address in both subnets is one network.
        let one_card = [link("eth0", [10, 0, 1, 9]), link("eth0:1", [10, 0, 2, 9])];
        assert_eq!(offer(false).way(first, from, &one_card, no_route), None);
    }

    /// Subnets of every length, the whole and the single address among them.
    #[test]
    fn a_subnet_is_told_by_its_prefix() {
        let (a, b) = (Ipv4Addr::new(10, 0, 1, 5), Ipv4Addr::new(10, 0, 2, 5));
        assert!(!same_subnet(a, b, 24) && same_subnet(a, b, 16));
        assert!(same_subnet(a, b, 0) && same_subnet(a, a, 32) && !same_subnet(a, b, 32));
    }
}
