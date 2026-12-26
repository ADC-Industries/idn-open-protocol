//! The responder's socket and the interfaces it answers and announces on, and a lookup's
//! own socket.

use super::lookup::Ask;
use crate::discovery::ifaces::{self, Interface};
use crate::discovery::{MDNS_GROUP, MDNS_PORT};
use idn_common::sync::LockOk as _;
use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The interfaces a responder answers and announces on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interfaces {
    /// One interface, by its address: the start fails if its group can't be joined.
    One(Ipv4Addr),
    /// Every multicast-capable interface, followed as they come and go, each answered and
    /// announced on with its own address. `main`: the one used where no interface applies
    /// and when none is found (the start fails if not even it can be joined); none: no
    /// interface then, and no error.
    All {
        /// The main interface's address.
        main: Option<Ipv4Addr>,
    },
}

impl Interfaces {
    /// The main interface's address, if there is one.
    pub fn main(&self) -> Option<Ipv4Addr> {
        match *self {
            Interfaces::One(a) => Some(a),
            Interfaces::All { main } => main,
        }
    }

    /// The interfaces these are now: the one (its network unknown: the address alone), or
    /// every multicast-capable interface, else the main one alone, else none. Used by the
    /// responder and by the NDI sources' browser (whose main one is the unspecified
    /// address, as it always asked through while there was no interface).
    pub fn now(&self) -> Vec<Interface> {
        self.of(ifaces::ipv4_multicast_interfaces)
    }

    /// [`now`](Self::now), from the program's shared look ([`ifaces::Watch`]).
    pub fn watched(&self) -> Vec<Interface> {
        self.of(ifaces::watched)
    }

    /// These interfaces, `all` giving every multicast-capable one.
    fn of(&self, all: fn() -> Vec<Interface>) -> Vec<Interface> {
        let fixed = |addr: Ipv4Addr| {
            vec![Interface {
                name: String::new(),
                addr,
                netmask: Ipv4Addr::BROADCAST,
                loopback: addr.is_loopback(),
            }]
        };
        match *self {
            Interfaces::One(a) => fixed(a),
            Interfaces::All { main } => {
                let v = all();
                match main {
                    _ if !v.is_empty() => v,
                    Some(a) => fixed(a),
                    None => Vec::new(),
                }
            }
        }
    }
}

/// A lookup's own socket on the interface `iface` (an ephemeral port, so answers to it
/// come back unicast too), its multicast sent through `iface`, as `ask` says
/// ([`Ask::bind_iface`], [`Ask::tuned`]).
pub fn asking_socket(iface: Ipv4Addr, ask: &Ask) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let at = if ask.bind_iface {
        iface
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    s.bind(&SocketAddr::from((at, 0)).into())?;
    if ask.tuned {
        // Room for a burst of answers (a flood) so that a real one behind it isn't dropped.
        let _ = s.set_recv_buffer_size(1 << 20);
    }
    s.set_multicast_if_v4(&iface)?;
    if ask.tuned {
        s.set_multicast_ttl_v4(255)?;
        s.set_nonblocking(true)?;
    }
    Ok(s.into())
}

/// A socket on the mDNS port (shared with the other programs on it), multicast sent
/// through `iface`, waiting at most 100 ms in a read; no group joined yet. With
/// `own_groups_only` (`Config::own_groups_only`) it hears only the groups it
/// joins, on their interfaces.
pub fn socket(iface: Ipv4Addr, own_groups_only: bool) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    // Only the groups joined on this socket, on its interfaces (on Linux
    // every interface's mDNS came in where any program had joined it, and devices'
    // addresses flipped between networks).
    #[cfg(target_os = "linux")]
    if own_groups_only {
        s.set_multicast_all_v4(false)?;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = own_groups_only;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, MDNS_PORT)).into())?;
    // Room for a burst of queries (a flood), so that a real asker's packet behind it isn't
    // dropped by the kernel before the responder gets to it.
    let _ = s.set_recv_buffer_size(1 << 20);
    s.set_multicast_if_v4(&iface)?;
    s.set_multicast_loop_v4(true)?;
    s.set_multicast_ttl_v4(255)?;
    // A blocking wait with a timeout, the timers looked at in between (a non-blocking
    // socket spun a core: Beta18 lab).
    s.set_read_timeout(Some(Duration::from_millis(100)))?;
    Ok(s.into())
}

/// Where a responder answers: its socket and interfaces.
pub(super) struct Net {
    /// The socket on the mDNS port.
    pub(super) sock: Arc<UdpSocket>,
    /// Which interfaces.
    mode: Interfaces,
    /// The interfaces joined now: each answers with its own address.
    ifaces: Mutex<Vec<Interface>>,
    /// Held from choosing an interface to sending on it.
    send: Mutex<()>,
}

impl Net {
    /// On `sock`, no interface joined yet.
    pub(super) fn new(sock: UdpSocket, mode: Interfaces) -> Net {
        Net {
            sock: Arc::new(sock),
            mode,
            ifaces: Mutex::new(Vec::new()),
            send: Mutex::new(()),
        }
    }

    /// The main interface's address, if there is one.
    pub(super) fn main(&self) -> Option<Ipv4Addr> {
        self.mode.main()
    }

    /// The interfaces wanted now.
    fn wanted(&self) -> Vec<Interface> {
        self.mode.watched()
    }

    /// Joins the interfaces that came up and leaves those gone; returns the new ones.
    pub(super) fn rescan(&self) -> Vec<Ipv4Addr> {
        let now = self.wanted();
        let mut cur = self.ifaces.lock_ok();
        // The ones gone first: an interface's new address can't join the group while its old
        // one is still in.
        for c in cur.iter().filter(|c| !now.iter().any(|n| n.addr == c.addr)) {
            let _ = self.sock.leave_multicast_v4(&MDNS_GROUP, &c.addr);
        }
        let added: Vec<Ipv4Addr> = now
            .iter()
            .map(|i| i.addr)
            .filter(|a| !cur.iter().any(|c| c.addr == *a))
            .filter(|a| self.sock.join_multicast_v4(&MDNS_GROUP, a).is_ok())
            .collect();
        *cur = now
            .into_iter()
            .filter(|n| added.contains(&n.addr) || cur.iter().any(|c| c.addr == n.addr))
            .collect();
        added
    }

    /// The addresses of the interfaces joined now.
    pub(super) fn addrs(&self) -> Vec<Ipv4Addr> {
        self.ifaces.lock_ok().iter().map(|i| i.addr).collect()
    }

    /// The interface an asker at `ip` is on: the one whose network holds it, else the main
    /// one, else the first; none while there is no interface at all.
    pub(super) fn iface_for(&self, ip: Ipv4Addr) -> Option<Ipv4Addr> {
        let main = self.main();
        let cur = self.ifaces.lock_ok();
        cur.iter()
            .find(|i| i.contains(ip))
            .or_else(|| cur.iter().find(|i| Some(i.addr) == main))
            .or_else(|| cur.first())
            .map(|i| i.addr)
            .or(main)
    }

    /// Whether `a` is on one of this host's networks (or loopback): an interface joined
    /// holds it, else the system's list says so, looked at once a second at most per
    /// address (`memo`; a query flood used to cost an interface walk each).
    pub(super) fn on_link(
        &self,
        a: Ipv4Addr,
        memo: &mut HashMap<Ipv4Addr, (Instant, bool)>,
        now: Instant,
    ) -> bool {
        if a.is_loopback() || self.ifaces.lock_ok().iter().any(|i| i.contains(a)) {
            return true;
        }
        if memo.len() > 256 {
            memo.clear();
        }
        let e = memo
            .entry(a)
            .or_insert_with(|| (now, ifaces::is_on_link(a)));
        if now.duration_since(e.0) >= Duration::from_secs(1) {
            *e = (now, ifaces::is_on_link(a));
        }
        e.1
    }

    /// Sends each datagram to where it goes (none: the mDNS group, out on `iface`).
    pub(super) fn send_each(&self, iface: Ipv4Addr, out: &[(Vec<u8>, Option<SocketAddr>)]) {
        let _g = self.send.lock_ok();
        let group = SocketAddr::V4(SocketAddrV4::new(MDNS_GROUP, MDNS_PORT));
        if out.iter().any(|(_, to)| to.is_none()) {
            let _ = socket2::SockRef::from(&*self.sock).set_multicast_if_v4(&iface);
        }
        for (d, to) in out {
            let _ = self.sock.send_to(d, to.unwrap_or(group));
        }
    }

    /// Multicasts `pkts` out on `iface`.
    pub(super) fn multicast(&self, iface: Ipv4Addr, pkts: Vec<Vec<u8>>) {
        let out: Vec<(Vec<u8>, Option<SocketAddr>)> = pkts.into_iter().map(|p| (p, None)).collect();
        self.send_each(iface, &out);
    }

    /// Multicasts `d` out on every interface joined.
    pub(super) fn multicast_all(&self, d: &[u8]) {
        for i in self.addrs() {
            self.multicast(i, vec![d.to_vec()]);
        }
    }
}
