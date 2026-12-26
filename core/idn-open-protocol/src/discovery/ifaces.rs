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
}

impl Interface {
    /// Whether `ip` is on this interface's subnet.
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        let m = u32::from(self.netmask);
        u32::from(self.addr) & m == u32::from(ip) & m
    }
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
            let name = std::ffi::CStr::from_ptr(ifa.ifa_name)
                .to_string_lossy()
                .into_owned();
            out.push(Interface {
                name,
                addr,
                netmask,
                loopback,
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
