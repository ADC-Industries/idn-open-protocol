//! The places a server has for connections: how many it holds in all, from one address,
//! and from addresses that haven't proven themselves.

use idn_common::sync::LockOk as _;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

/// How many places a server has.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlaceRules {
    /// In all.
    pub(crate) all: usize,
    /// For one address.
    pub(crate) per_address: usize,
    /// Connections one address may have open ([`Place::open`]): one more closes its oldest.
    /// `usize::MAX`: no connection is ever closed for a newer one.
    pub(crate) open_per_address: usize,
    /// Places for connections whose address isn't proven (a first packet's source can be
    /// forged): with so many held, an address must answer a QUIC Retry first. 0: always;
    /// `usize::MAX`: never.
    pub(crate) unproven: usize,
}

/// The places of one server. `C`: what is kept of an open connection, to close it for a
/// newer one.
pub(crate) struct Places<C = ()> {
    rules: PlaceRules,
    held: Mutex<Held<C>>,
}

struct Held<C> {
    all: usize,
    unproven: usize,
    by_ip: HashMap<IpAddr, Address<C>>,
    /// Counts the places given, so each has a number of its own.
    given: u64,
}

struct Address<C> {
    places: usize,
    /// Its open connections by their places' numbers, oldest first.
    open: Vec<(u64, C)>,
}

/// The answer to a new connection.
pub(crate) enum Taken<C = ()> {
    /// It has a place.
    Place(Place<C>),
    /// Its address must be proven first (a QUIC Retry).
    Prove,
    /// No place is free: refuse it.
    Full,
}

/// One connection's place, given back when dropped.
pub(crate) struct Place<C = ()> {
    places: Arc<Places<C>>,
    ip: IpAddr,
    number: u64,
    proven: bool,
    opened: bool,
}

impl<C> Places<C> {
    pub(crate) fn new(rules: PlaceRules) -> Arc<Self> {
        Arc::new(Places {
            rules,
            held: Mutex::new(Held {
                all: 0,
                unproven: 0,
                by_ip: HashMap::new(),
                given: 0,
            }),
        })
    }

    /// A place for a new connection from `ip`; `proven`: the address answered a Retry.
    pub(crate) fn take(self: &Arc<Self>, ip: IpAddr, proven: bool) -> Taken<C> {
        let mut h = self.held.lock_ok();
        if !proven && h.unproven >= self.rules.unproven {
            return Taken::Prove;
        }
        let mine = h.by_ip.get(&ip).map_or(0, |a| a.places);
        if h.all >= self.rules.all || mine >= self.rules.per_address {
            return Taken::Full;
        }
        h.all += 1;
        if !proven {
            h.unproven += 1;
        }
        h.given += 1;
        let number = h.given;
        h.by_ip
            .entry(ip)
            .or_insert_with(|| Address {
                places: 0,
                open: Vec::new(),
            })
            .places += 1;
        Taken::Place(Place {
            places: self.clone(),
            ip,
            number,
            proven,
            opened: false,
        })
    }
}

impl<C> Place<C> {
    /// The connection is open. With its address at the limit of open ones, the oldest is
    /// returned, to be closed; that one no longer counts for the address.
    pub(crate) fn open(&mut self, c: C) -> Option<C> {
        let most = self.places.rules.open_per_address;
        let mut h = self.places.held.lock_ok();
        let a = h.by_ip.get_mut(&self.ip)?;
        let oldest = (a.open.len() >= most && !a.open.is_empty()).then(|| a.open.remove(0).1);
        if oldest.is_some() {
            a.places = a.places.saturating_sub(1);
        }
        a.open.push((self.number, c));
        self.opened = true;
        oldest
    }
}

impl<C> Drop for Place<C> {
    fn drop(&mut self) {
        let mut h = self.places.held.lock_ok();
        h.all = h.all.saturating_sub(1);
        if !self.proven {
            h.unproven = h.unproven.saturating_sub(1);
        }
        let Some(a) = h.by_ip.get_mut(&self.ip) else {
            return;
        };
        let before = a.open.len();
        a.open.retain(|(n, _)| *n != self.number);
        // One closed for a newer one was counted down then, and is no longer listed.
        if !self.opened || a.open.len() != before {
            a.places = a.places.saturating_sub(1);
        }
        if a.places == 0 {
            h.by_ip.remove(&self.ip);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RULES: PlaceRules = PlaceRules {
        all: 16,
        per_address: 4,
        open_per_address: usize::MAX,
        unproven: usize::MAX,
    };

    fn place<C>(t: Taken<C>) -> Option<Place<C>> {
        match t {
            Taken::Place(p) => Some(p),
            _ => None,
        }
    }

    #[test]
    fn connections_are_capped_in_all_and_per_address() {
        let places: Arc<Places> = Places::new(RULES);
        let a: IpAddr = [10, 0, 0, 1].into();
        let mine: Vec<_> = (0..4)
            .map(|_| place(places.take(a, true)).expect("under the limit"))
            .collect();
        assert!(
            matches!(places.take(a, true), Taken::Full),
            "the address's limit"
        );
        let others: Vec<_> = (0..12u8)
            .map(|i| place(places.take([10, 0, 1, i].into(), true)).expect("under the limit"))
            .collect();
        assert!(
            matches!(places.take([10, 0, 2, 1].into(), true), Taken::Full),
            "the total"
        );
        drop(mine);
        drop(others);
        assert_eq!(places.held.lock_ok().all, 0);
        assert!(places.held.lock_ok().by_ip.is_empty());
        assert!(place(places.take(a, true)).is_some());
    }

    #[test]
    fn an_address_is_proven_first_once_enough_unproven_ones_hold_places() {
        let places: Arc<Places> = Places::new(PlaceRules {
            unproven: 2,
            ..RULES
        });
        let ip = |i: u8| IpAddr::from([10, 0, 0, i]);
        let first = place(places.take(ip(1), false)).expect("no pressure yet");
        let _second = place(places.take(ip(2), false)).expect("no pressure yet");
        assert!(matches!(places.take(ip(3), false), Taken::Prove));
        let _proven = place(places.take(ip(3), true)).expect("a proven address has a place");
        drop(first);
        assert!(
            place(places.take(ip(4), false)).is_some(),
            "a place given back"
        );
        // With none for unproven addresses, each is proven first.
        let strict: Arc<Places> = Places::new(PlaceRules {
            unproven: 0,
            ..RULES
        });
        assert!(matches!(strict.take(ip(1), false), Taken::Prove));
        assert!(place(strict.take(ip(1), true)).is_some());
    }

    #[test]
    fn the_newest_open_connection_replaces_the_oldest_of_its_address() {
        let places: Arc<Places<&str>> = Places::new(PlaceRules {
            open_per_address: 2,
            ..RULES
        });
        let a: IpAddr = [10, 0, 0, 1].into();
        let mine = || places.held.lock_ok().by_ip.get(&a).map_or(0, |a| a.places);
        let take = || place(places.take(a, true)).expect("under the limit");
        let (mut one, mut two, mut three) = (take(), take(), take());
        // One that never opened: it closes nothing.
        let four = take();
        assert_eq!(one.open("one"), None);
        assert_eq!(two.open("two"), None);
        assert_eq!(three.open("three"), Some("one"));
        assert_eq!(mine(), 3, "the replaced one no longer counts");
        // Its own end counts nothing down a second time.
        drop(one);
        assert_eq!(mine(), 3);
        drop(four);
        assert_eq!(mine(), 2);
        drop(two);
        drop(three);
        assert_eq!(mine(), 0);
        assert_eq!(places.held.lock_ok().all, 0);
        assert!(places.held.lock_ok().by_ip.is_empty());
    }
}
