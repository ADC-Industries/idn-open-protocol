//! IPv4 interface enumeration, so mDNS can be sent on every interface explicitly
//! instead of relying on a multicast route.

use idn_common::sync::LockOk as _;
use std::net::Ipv4Addr;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interface {
    pub name: String,
    pub addr: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub loopback: bool,
    /// The system's number for it (0: not known). A card that goes away and comes back gets
    /// another one, and no group joined on it before is joined any more, whatever its address.
    pub index: u32,
}

impl Interface {
    /// Whether `ip` is on this interface's subnet.
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let m = u32::from(self.netmask);
        u32::from(self.addr) & m == u32::from(ip) & m
    }

    /// Whether `other` is this interface as it was: its address, and not a card that came back.
    pub fn is_same(&self, other: &Interface) -> bool {
        self.addr == other.addr && same_index(self.index, other.index)
    }
}

/// Whether two of the system's numbers are of one interface, as far as they are known.
pub(crate) fn same_index(a: u32, b: u32) -> bool {
    a == b || a == 0 || b == 0
}

/// The number of the interface with the address `addr` in `list`; 0: not there, not known.
pub(crate) fn index_of(list: &[Interface], addr: Ipv4Addr) -> u32 {
    list.iter().find(|i| i.addr == addr).map_or(0, |i| i.index)
}

/// Up, multicast-capable IPv4 interfaces. Loopback is included only if nothing else is.
#[cfg(unix)]
pub fn ipv4_multicast_interfaces() -> Vec<Interface> {
    let mut out = Vec::new();
    // SAFETY: getifaddrs/freeifaddrs as documented; the list is only read before freeing.
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return out;
        }
        let mut p = head;
        while !p.is_null() {
            let ifa = &*p;
            p = ifa.ifa_next;
            if ifa.ifa_addr.is_null() || (*ifa.ifa_addr).sa_family as i32 != libc::AF_INET {
                continue;
            }
            let flags = ifa.ifa_flags as i32;
            if flags & libc::IFF_UP == 0 {
                continue;
            }
            let loopback = flags & libc::IFF_LOOPBACK != 0;
            if !loopback && flags & libc::IFF_MULTICAST == 0 {
                continue;
            }
            let v4 = |a: *const libc::sockaddr| {
                Ipv4Addr::from(u32::from_be(
                    (*(a as *const libc::sockaddr_in)).sin_addr.s_addr,
                ))
            };
            let addr = v4(ifa.ifa_addr);
            let netmask = if ifa.ifa_netmask.is_null() {
                Ipv4Addr::BROADCAST
            } else {
                v4(ifa.ifa_netmask)
            };
            // (Also by an address's label, `eth0:1`: its card's.)
            let index = libc::if_nametoindex(ifa.ifa_name);
            let name = std::ffi::CStr::from_ptr(ifa.ifa_name)
                .to_string_lossy()
                .into_owned();
            out.push(Interface {
                name,
                addr,
                netmask,
                loopback,
                index,
            });
        }
        libc::freeifaddrs(head);
    }
    if out.iter().any(|i| !i.loopback) {
        out.retain(|i| !i.loopback);
    }
    out
}

/// Not on Unix (Windows): every adapter that is up and carries multicast, each address
/// with its own subnet (the system's list, `idn_common::net::links`); with none, the
/// interface the default route uses (loopback when that is all there is).
#[cfg(not(unix))]
pub fn ipv4_multicast_interfaces() -> Vec<Interface> {
    let out: Vec<Interface> = idn_common::net::links()
        .into_iter()
        .filter(|l| l.up && l.multicast && !l.addr.is_unspecified())
        .map(|l| Interface {
            name: l.name,
            addr: l.addr,
            netmask: netmask(l.prefix),
            loopback: l.addr.is_loopback(),
            index: 0,
        })
        .collect();
    if !out.is_empty() {
        return out;
    }
    match idn_common::net::local_v4_towards(Ipv4Addr::new(224, 0, 0, 251)) {
        Some(addr) => vec![Interface {
            name: "default".into(),
            addr,
            netmask: Ipv4Addr::new(255, 255, 255, 0),
            loopback: addr.is_loopback(),
            index: 0,
        }],
        None => Vec::new(),
    }
}

/// A prefix length's netmask (24: 255.255.255.0).
#[cfg_attr(unix, allow(dead_code))]
fn netmask(prefix: u8) -> Ipv4Addr {
    match prefix {
        0 => Ipv4Addr::UNSPECIFIED,
        p => Ipv4Addr::from(u32::MAX << (32 - u32::from(p.min(32)))),
    }
}

/// The interfaces are looked at again this often (a cable plugged in, a late DHCP address,
/// a VPN).
const LOOK_EVERY: Duration = Duration::from_secs(5);

/// The interfaces as last looked at, and how many times they were.
#[derive(Default)]
struct Looked {
    list: Vec<Interface>,
    at: Option<Instant>,
    looks: u64,
}

impl Looked {
    /// Looked at again with `read`: when the last look is [`LOOK_EVERY`] old, or `at_once`.
    fn look(&mut self, now: Instant, at_once: bool, read: impl FnOnce() -> Vec<Interface>) {
        let old = |t| now.saturating_duration_since(t) >= LOOK_EVERY;
        if at_once || self.at.is_none_or(old) {
            self.list = read();
            self.at = Some(now);
            self.looks += 1;
        }
    }
}

/// The program's one look at the interfaces, made by whoever asks when it is due.
fn looked(at_once: bool) -> MutexGuard<'static, Looked> {
    static LOOKED: Mutex<Looked> = Mutex::new(Looked {
        list: Vec::new(),
        at: None,
        looks: 0,
    });
    let mut g = LOOKED.lock_ok();
    g.look(Instant::now(), at_once, ipv4_multicast_interfaces);
    g
}

/// [`ipv4_multicast_interfaces`] as the program last looked at them, at most 5 s ago: for
/// those that follow them with a [`Watch`].
pub fn watched() -> Vec<Interface> {
    looked(false).list.clone()
}

/// Follows the interfaces for one thread of the program. All of them share one look, every
/// 5 s, so each hears of a new interface at the same time. (Each looked by itself: a
/// service was announced on a new interface up to a minute after the sources were.)
#[derive(Debug)]
pub struct Watch {
    seen: u64,
}

impl Watch {
    /// Looks at the interfaces at once, and follows them from here.
    pub fn start() -> Watch {
        Watch {
            seen: looked(true).looks,
        }
    }

    /// Whether they were looked at again since the last time this was asked: [`watched`] is
    /// then to be compared with what is in use. (Not only when they changed: an interface
    /// that couldn't be joined is tried again.) Cheap: asked at every turn of a loop.
    pub fn due(&mut self) -> bool {
        let looks = looked(false).looks;
        std::mem::replace(&mut self.seen, looks) != looks
    }
}

/// Notices that a network card went away and came back with its address (a cable adapter
/// pulled, a driver restarted): a group joined on it has to be joined again. Where the system
/// gives no numbers for its interfaces (not Unix), by its being away at a look: one back
/// before the next look, 5 s later, isn't noticed there.
#[derive(Debug)]
pub struct Returns {
    watch: Watch,
    cards: Vec<Card>,
}

/// A network card as [`Returns`] last saw it.
#[derive(Debug)]
struct Card {
    addr: Ipv4Addr,
    /// The number it has, or had (0: not known).
    index: u32,
    /// Not there at the last look.
    away: bool,
}

impl Card {
    /// The one with the address `addr`, with the interfaces as they are `now`.
    fn of(addr: Ipv4Addr, now: &[Interface]) -> Card {
        Card {
            addr,
            index: index_of(now, addr),
            away: now.iter().all(|i| i.addr != addr),
        }
    }
}

impl Returns {
    /// Of the cards with the addresses `of`, as they are now.
    pub fn watch(of: &[Ipv4Addr]) -> Returns {
        let watch = Watch::start();
        let now = watched();
        Returns {
            watch,
            cards: of.iter().map(|a| Card::of(*a, &now)).collect(),
        }
    }

    /// Whether one of them came back since this was last asked. Cheap: asked at every turn
    /// of a loop.
    pub fn came_back(&mut self) -> bool {
        self.watch.due() && self.look(&watched())
    }

    /// [`came_back`](Self::came_back), with the interfaces as they are `now`. (One that is
    /// away keeps the number it had.)
    fn look(&mut self, now: &[Interface]) -> bool {
        let mut back = false;
        for c in &mut self.cards {
            let Some(i) = now.iter().find(|i| i.addr == c.addr) else {
                c.away = true;
                continue;
            };
            let was_away = std::mem::replace(&mut c.away, false);
            back |= match (c.index, i.index) {
                (0, _) | (_, 0) => was_away,
                (had, index) => had != index,
            };
            if i.index != 0 {
                c.index = i.index;
            }
        }
        back
    }
}

/// Whether `ip` is on one of this host's IPv4 subnets (or is loopback): a sender on the
/// local link, as mDNS requires before answering by unicast (RFC 6762 §11).
#[cfg(unix)]
pub fn is_on_link(ip: Ipv4Addr) -> bool {
    if ip.is_loopback() {
        return true;
    }
    let mut on = false;
    // SAFETY: getifaddrs/freeifaddrs as documented; the list is only read before freeing, and an
    // address is read as a sockaddr_in only after its family is checked.
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 {
            return false;
        }
        let mut p = head;
        while !p.is_null() && !on {
            let ifa = &*p;
            p = ifa.ifa_next;
            if ifa.ifa_addr.is_null()
                || ifa.ifa_netmask.is_null()
                || (*ifa.ifa_addr).sa_family as i32 != libc::AF_INET
                || ifa.ifa_flags as i32 & libc::IFF_UP == 0
            {
                continue;
            }
            let v4 = |a: *const libc::sockaddr| {
                u32::from_be((*(a as *const libc::sockaddr_in)).sin_addr.s_addr)
            };
            let (addr, mask) = (v4(ifa.ifa_addr), v4(ifa.ifa_netmask));
            on = addr & mask == u32::from(ip) & mask;
        }
        libc::freeifaddrs(head);
    }
    on
}

/// As on Unix: on one of this host's subnets (its adapters' list), or loopback.
#[cfg(not(unix))]
pub fn is_on_link(ip: Ipv4Addr) -> bool {
    ip.is_loopback()
        || idn_common::net::links().into_iter().any(|l| {
            let m = u32::from(netmask(l.prefix));
            u32::from(l.addr) & m == u32::from(ip) & m
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interfaces_are_looked_at_when_due() {
        let one = |a: u8| {
            vec![Interface {
                name: "eth0".into(),
                addr: Ipv4Addr::new(192, 0, 2, a),
                netmask: Ipv4Addr::new(255, 255, 255, 0),
                loopback: false,
                index: 2,
            }]
        };
        let t = Instant::now();
        let mut l = Looked::default();
        l.look(t, false, || one(1));
        assert_eq!((l.looks, &l.list), (1, &one(1)));
        l.look(t + LOOK_EVERY / 2, false, || unreachable!("not due yet"));
        l.look(t + LOOK_EVERY / 2, true, || one(2));
        assert_eq!((l.looks, &l.list), (2, &one(2)));
        // Counted from the last look, whoever made it.
        l.look(t + LOOK_EVERY, false, || unreachable!("not due yet"));
        l.look(t + LOOK_EVERY * 3 / 2, false, || one(3));
        assert_eq!((l.looks, &l.list), (3, &one(3)));
    }

    /// A card that is away for a moment and back with its address is another one to the
    /// system: said once. One that only went, or never left, isn't.
    #[test]
    fn a_card_that_comes_back_is_noticed() {
        let addr = Ipv4Addr::new(192, 0, 2, 1);
        let card = |index| {
            vec![Interface {
                name: "eth0".into(),
                addr,
                netmask: Ipv4Addr::new(255, 255, 255, 0),
                loopback: false,
                index,
            }]
        };
        let of = |now: &[Interface]| Returns {
            watch: Watch { seen: 0 },
            cards: vec![Card::of(addr, now)],
        };
        let mut r = of(&card(2));
        assert!(!r.look(&card(2)));
        assert!(!r.look(&[]), "away");
        assert!(!r.look(&card(2)), "its address only");
        assert!(r.look(&card(7)));
        assert!(!r.look(&card(7)));
        assert!(!r.look(&card(0)), "not known");
        // No numbers on this system: away at one look and there at a later one.
        let mut r = of(&card(0));
        assert!(!r.look(&card(0)));
        assert!(!r.look(&[]) && !r.look(&[]), "away");
        assert!(r.look(&card(0)));
        assert!(!r.look(&card(0)), "said once");
        // Not there at first: joined on once it is.
        for index in [0, 2] {
            let mut r = of(&[]);
            assert!(r.look(&card(index)) && !r.look(&card(index)));
        }
    }

    #[test]
    fn one_look_is_heard_by_every_watch() {
        let (mut a, mut b) = (Watch::start(), Watch::start());
        assert!(a.due(), "b looked");
        let _c = Watch::start();
        assert!(a.due() && b.due());
    }

    #[test]
    fn own_addresses_are_on_link_and_public_ones_are_not() {
        assert!(is_on_link(Ipv4Addr::LOCALHOST));
        for i in ipv4_multicast_interfaces() {
            assert!(is_on_link(i.addr), "{i:?}");
        }
        assert!(!is_on_link(Ipv4Addr::new(192, 0, 2, 77))); // TEST-NET-1, never local
    }
}
