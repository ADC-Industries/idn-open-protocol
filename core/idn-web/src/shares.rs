//! Places for connections nobody has vouched for yet (a handshake, a join, a login), shared
//! out so that a few addresses can't hold them all: on top of [`ConnSlots`]' limits in all
//! and from one address, an address gets only a few once many places are taken, a wider
//! IPv6 block has a limit of its own, and a part is kept for those the server knows.

use crate::limits::{ConnSlot, ConnSlots};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Who a connection is from, as far as its server knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Peer {
    /// Anyone: held to an address's share, and never the last quarter of the places.
    Stranger(IpAddr),
    /// An address that was good before (a machine linked from there): held to an address's
    /// limit, with all of the places open to it.
    Known(IpAddr),
    /// This machine, or a proxy in front of the server (whose address many clients share):
    /// held to the places in all alone.
    Own,
}

/// The places (see the module's documentation). Cheap to clone (one count shared).
#[derive(Clone)]
pub struct Shares {
    addresses: ConnSlots,
    /// IPv6 addresses by their /48: what one customer is commonly given holds 65536 of the
    /// /64s that [`ConnSlots`] counts by.
    blocks: ConnSlots,
    total: usize,
    each: usize,
    refused: Arc<AtomicU64>,
}

/// One place, until dropped.
pub struct Share {
    _address: ConnSlot,
    _block: Option<ConnSlot>,
    /// Whether many places were taken when this one was: whoever holds it should be given
    /// less time.
    pub crowded: bool,
}

impl Shares {
    /// `total` places, at most `each` for one address.
    pub fn new(total: usize, each: usize) -> Shares {
        Shares {
            addresses: ConnSlots::new(total, usize::MAX),
            blocks: ConnSlots::new(usize::MAX, usize::MAX),
            total,
            each: each.max(1),
            refused: Arc::default(),
        }
    }

    /// The places strangers may hold together.
    fn strangers(&self) -> usize {
        self.total - self.total / 4
    }

    /// A place for a connection; `None`: none for it now (counted as refused).
    pub fn take(&self, from: Peer) -> Option<Share> {
        let got = self.try_take(from);
        if got.is_none() {
            self.refused.fetch_add(1, Ordering::Relaxed);
        }
        got
    }

    fn try_take(&self, from: Peer) -> Option<Share> {
        let crowded = self.addresses.held().saturating_mul(2) >= self.strangers();
        let (ip, total, each) = match from {
            Peer::Own => (IpAddr::V6(Ipv6Addr::UNSPECIFIED), self.total, usize::MAX),
            Peer::Known(ip) => (ip, self.total, self.each),
            Peer::Stranger(ip) if crowded => (ip, self.strangers(), (self.each / 4).max(1)),
            Peer::Stranger(ip) => (ip, self.strangers(), self.each),
        };
        let block = match (from, ip.to_canonical()) {
            (Peer::Stranger(_), IpAddr::V6(a)) => {
                let s = a.segments();
                let a = Ipv6Addr::new(s[0], s[1], s[2], 0, 0, 0, 0, 0);
                let most = each.saturating_mul(2);
                Some(self.blocks.take_with(a.into(), usize::MAX, most).ok()?)
            }
            _ => None,
        };
        Some(Share {
            _address: self.addresses.take_with(ip, total, each).ok()?,
            _block: block,
            crowded: crowded && matches!(from, Peer::Stranger(_)),
        })
    }

    /// Whether there is a place for a connection now; none: counted as refused.
    pub fn has_room(&self, from: Peer) -> bool {
        self.take(from).is_some()
    }

    /// Places taken now.
    pub fn held(&self) -> usize {
        self.addresses.held()
    }

    /// Connections refused since the start: there was no place for them.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }
}

/// [`Peer::Own`] for this machine's own addresses, else a stranger.
pub fn from_address(ip: IpAddr) -> Peer {
    match ip.to_canonical().is_loopback() {
        true => Peer::Own,
        false => Peer::Stranger(ip),
    }
}

/// [`from_address`] of a connection's `IP:PORT` (or a bare IP), as its server has it; one
/// that can't be read, [`Peer::Own`] (held to the places in all).
pub fn from_remote(remote: &str) -> Peer {
    let r = remote.trim();
    r.parse::<std::net::SocketAddr>()
        .map(|a| a.ip())
        .or_else(|_| r.parse::<IpAddr>())
        .map_or(Peer::Own, from_address)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// Eight addresses taking all they can leave room for a ninth, for an address known
    /// from before and for this machine; places let go are free again.
    #[test]
    fn a_few_addresses_never_hold_every_place() {
        let s = Shares::new(64, 8);
        let mut held = Vec::new();
        for a in 0..8 {
            for _ in 0..8 {
                held.extend(s.take(Peer::Stranger(ip(&format!("192.0.2.{a}")))));
            }
        }
        assert!(held.len() < 48, "{}", held.len());
        assert_eq!(s.refused(), 64 - held.len() as u64);
        let ninth = s.take(Peer::Stranger(ip("198.51.100.1"))).expect("a ninth");
        assert!(ninth.crowded);
        // Many addresses: strangers never take the last quarter.
        for a in 0..200 {
            held.extend(s.take(Peer::Stranger(ip(&format!("203.0.113.{a}")))));
        }
        assert_eq!(s.held(), 48);
        let known = s.take(Peer::Known(ip("198.51.100.7"))).expect("known");
        assert!(!known.crowded);
        assert!(s.take(from_address(ip("127.0.0.1"))).is_some());
        drop((held, ninth, known));
        assert_eq!(s.held(), 0);
        assert!(s.take(Peer::Stranger(ip("192.0.2.1"))).is_some());
    }

    #[test]
    fn an_address_is_read_with_or_without_its_port() {
        let far = Peer::Stranger(ip("192.0.2.1"));
        assert_eq!(from_remote("192.0.2.1:5000"), far);
        assert_eq!(from_remote("192.0.2.1"), far);
        assert_eq!(from_remote("[::1]:5000"), Peer::Own);
        assert_eq!(from_remote("unknown"), Peer::Own);
    }

    /// The /64s of one /48 share a limit: twice an address's.
    #[test]
    fn an_ipv6_customer_has_one_share() {
        let s = Shares::new(1000, 4);
        let held: Vec<_> = (0..100)
            .filter_map(|n| s.take(Peer::Stranger(ip(&format!("2001:db8:1:{n:x}::1")))))
            .collect();
        assert_eq!(held.len(), 8);
        assert!(s.take(Peer::Stranger(ip("2001:db8:2::1"))).is_some());
        // One /64 alone: an address's.
        let one: Vec<_> = (0..9)
            .filter_map(|n| s.take(Peer::Stranger(ip(&format!("2001:db8:3::{n:x}")))))
            .collect();
        assert_eq!(one.len(), 4);
    }

    /// The smallest sizes still let someone in.
    #[test]
    fn one_place_is_one_place() {
        let s = Shares::new(1, 1);
        let a = s.take(Peer::Stranger(ip("192.0.2.1"))).unwrap();
        assert!(s.take(Peer::Own).is_none());
        drop(a);
        assert!(s.take(Peer::Own).is_some());
    }
}
