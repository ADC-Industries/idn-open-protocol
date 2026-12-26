//! The places a server has for connections: how many it holds in all, from one address,
//! and from addresses that haven't proven themselves.

use crate::access::limits::address_key;
use idn_common::sync::LockOk as _;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A handshake not finished by then is given up, and its place freed.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The same for one that came with half the places taken or more.
const CROWDED_TIMEOUT: Duration = Duration::from_secs(3);

/// How many places a server has.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PlaceRules {
    /// In all.
    pub(crate) all: usize,
    /// For one address (an IPv6 one by its /64, [`address_key`]).
    pub(crate) per_address: usize,
    /// Connections one address may have open ([`Place::open`]): one more closes its oldest.
    /// `usize::MAX`: no connection is ever closed for a newer one.
    pub(crate) open_per_address: usize,
    /// Places for connections whose address isn't proven (a first packet's source can be
    /// forged): with so many held, an address must answer a QUIC Retry first. 0: always;
    /// `usize::MAX`: never.
    pub(crate) unproven: usize,
    /// With all places taken, a newcomer gets that of the oldest connection still in its
    /// handshake ([`Place::replaced`]); an open one is never closed for it.
    pub(crate) make_room: bool,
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
    /// The places of connections not open yet, oldest first, where one may lose its place
    /// ([`PlaceRules::make_room`]).
    unfinished: Vec<Unfinished>,
}

struct Unfinished {
    ip: IpAddr,
    number: u64,
    proven: bool,
    replaced: Arc<tokio::sync::Notify>,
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

/// The place of a connection that comes in, before its handshake: with none it was answered
/// here (told to prove its address, or refused).
pub(crate) fn admit<C>(
    incoming: quinn::Incoming,
    places: &Arc<Places<C>>,
) -> Option<(quinn::Incoming, Place<C>)> {
    let ip = incoming.remote_address().ip();
    match places.take(ip, incoming.remote_address_validated()) {
        Taken::Place(p) => return Some((incoming, p)),
        Taken::Prove => {
            let _ = incoming.retry();
        }
        Taken::Full => incoming.refuse(),
    }
    None
}

/// The handshake of an admitted connection, then its place among its address's open ones:
/// at the limit the oldest is closed for it, one that `in_use` names only if there is no
/// other. `None`: it didn't finish.
pub(crate) async fn open(
    incoming: quinn::Incoming,
    place: &mut Place<quinn::Connection>,
    in_use: impl Fn(&quinn::Connection) -> bool,
) -> Option<quinn::Connection> {
    // (A peer without the credentials a carrier asks for fails here.)
    let conn = place.handshake(incoming).await?.ok()?;
    if let Some(oldest) = place.open(conn.clone(), in_use) {
        oldest.close(0u32.into(), b"replaced by a newer connection");
    }
    Some(conn)
}

/// One connection's place, given back when dropped.
pub(crate) struct Place<C = ()> {
    places: Arc<Places<C>>,
    ip: IpAddr,
    number: u64,
    proven: bool,
    opened: bool,
    replaced: Arc<tokio::sync::Notify>,
    /// Half the places or more were taken when it came.
    crowded: bool,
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
                unfinished: Vec::new(),
            }),
        })
    }

    /// A place for a new connection from `ip`; `proven`: the address answered a Retry.
    pub(crate) fn take(self: &Arc<Self>, ip: IpAddr, proven: bool) -> Taken<C> {
        let ip = address_key(ip);
        let mut h = self.held.lock_ok();
        if !proven && h.unproven >= self.rules.unproven {
            return Taken::Prove;
        }
        if h.by_ip.get(&ip).map_or(0, |a| a.places) >= self.rules.per_address {
            // Its places may be held by made-up first packets that claim it: where a server
            // asks for a Retry, whoever really is at the address proves it and gets the
            // place of one that didn't.
            if self.rules.unproven == usize::MAX {
                return Taken::Full;
            }
            if !proven {
                return Taken::Prove;
            }
            let Some(i) = h.unfinished.iter().position(|u| u.ip == ip && !u.proven) else {
                return Taken::Full;
            };
            h.replace(i);
        }
        if h.all >= self.rules.all {
            if h.unfinished.is_empty() {
                return Taken::Full;
            }
            h.replace(0);
        }
        h.all += 1;
        if !proven {
            h.unproven += 1;
        }
        h.given += 1;
        let number = h.given;
        let replaced = Arc::new(tokio::sync::Notify::new());
        if self.rules.make_room {
            h.unfinished.push(Unfinished {
                ip,
                number,
                proven,
                replaced: replaced.clone(),
            });
        }
        let crowded = h.all * 2 >= self.rules.all;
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
            replaced,
            crowded,
        })
    }
}

impl<C> Held<C> {
    /// Takes the place of the unfinished connection listed `i`th, and tells it.
    fn replace(&mut self, i: usize) {
        let old = self.unfinished.remove(i);
        self.all = self.all.saturating_sub(1);
        if !old.proven {
            self.unproven = self.unproven.saturating_sub(1);
        }
        self.leave(old.ip);
        old.replaced.notify_one();
    }

    /// One place fewer for `ip`.
    fn leave(&mut self, ip: IpAddr) {
        if let Some(a) = self.by_ip.get_mut(&ip) {
            a.places = a.places.saturating_sub(1);
            if a.places == 0 {
                self.by_ip.remove(&ip);
            }
        }
    }

    /// The connection numbered `number` is no longer in its handshake: whether it had its
    /// place until now.
    fn finished(&mut self, number: u64, rules: &PlaceRules) -> bool {
        let before = self.unfinished.len();
        self.unfinished.retain(|u| u.number != number);
        !rules.make_room || self.unfinished.len() != before
    }
}

impl<C> Place<C> {
    /// Runs the connection's handshake `h`; `None`: it took too long, or its place went to a
    /// newcomer.
    pub(crate) async fn handshake<F: IntoFuture>(&self, h: F) -> Option<F::Output> {
        let limit = if self.crowded {
            CROWDED_TIMEOUT
        } else {
            HANDSHAKE_TIMEOUT
        };
        tokio::select! {
            r = tokio::time::timeout(limit, h) => r.ok(),
            () = self.replaced.notified() => None,
        }
    }

    /// Told once this place went to a newcomer ([`PlaceRules::make_room`]): the connection
    /// is to be given up.
    pub(crate) fn replaced(&self) -> Arc<tokio::sync::Notify> {
        self.replaced.clone()
    }

    /// The connection is open. With its address at the limit of open ones, the oldest is
    /// returned, to be closed (the oldest that `in_use` doesn't name, if there is one); that
    /// one no longer counts for the address. One that lost its place just before is itself
    /// returned.
    pub(crate) fn open(&mut self, c: C, in_use: impl Fn(&C) -> bool) -> Option<C> {
        let most = self.places.rules.open_per_address;
        let mut h = self.places.held.lock_ok();
        if !h.finished(self.number, &self.places.rules) {
            return Some(c);
        }
        let a = h.by_ip.get_mut(&self.ip)?;
        let oldest = (a.open.len() >= most && !a.open.is_empty()).then(|| {
            let i = a.open.iter().position(|(_, c)| !in_use(c)).unwrap_or(0);
            a.open.remove(i).1
        });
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
        // (One that lost its place was counted down then.)
        if !self.opened && !h.finished(self.number, &self.places.rules) {
            return;
        }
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
        make_room: false,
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

    /// The addresses of one IPv6 /64 share its places: one host has them all.
    #[test]
    fn an_ipv6_network_counts_as_one_address() {
        let places: Arc<Places> = Places::new(RULES);
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let _held: Vec<_> = (1..=4)
            .map(|i| place(places.take(ip(&format!("2001:db8::{i}")), true)).expect("room"))
            .collect();
        assert!(matches!(
            places.take(ip("2001:db8::ffff:5"), true),
            Taken::Full
        ));
        assert!(place(places.take(ip("2001:db8:0:1::1"), true)).is_some());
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

    /// With every place held by handshakes that never finish, a newcomer gets the oldest
    /// one's; open connections keep theirs.
    #[test]
    fn a_newcomer_replaces_the_oldest_unfinished_handshake() {
        use std::future::Future as _;
        let places: Arc<Places<u8>> = Places::new(PlaceRules {
            make_room: true,
            ..RULES
        });
        let ip = |i: u8| IpAddr::from([10, 0, 0, i]);
        let mut open = place(places.take(ip(0), false)).expect("room");
        assert_eq!(open.open(0, |_| false), None);
        let mut forged: Vec<_> = (1..16)
            .map(|i| place(places.take(ip(i), false)).expect("room"))
            .collect();
        assert!(!forged[0].crowded && forged[14].crowded);
        let mut real = place(places.take(ip(99), false)).expect("the oldest one's place");
        let told = |p: &Place<u8>| {
            let n = p.replaced();
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            std::pin::pin!(n.notified()).poll(&mut cx).is_ready()
        };
        assert!(told(&forged[0]) && !told(&forged[1]) && !told(&open));
        assert_eq!(places.held.lock_ok().all, 16);
        // It finished all the same, a moment late: it is the one to close.
        assert_eq!(forged[0].open(7, |_| false), Some(7));
        assert_eq!(real.open(1, |_| false), None);
        drop(forged);
        assert_eq!(places.held.lock_ok().all, 2);
        let mut more: Vec<_> = (100..114)
            .map(|i| place(places.take(ip(i), false)).expect("room"))
            .collect();
        for p in &mut more {
            assert_eq!(p.open(2, |_| false), None);
        }
        assert!(matches!(places.take(ip(200), false), Taken::Full));
        drop((open, real, more));
        assert_eq!(places.held.lock_ok().all, 0);
        assert!(places.held.lock_ok().by_ip.is_empty());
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
        assert_eq!(one.open("one", |_| false), None);
        assert_eq!(two.open("two", |_| false), None);
        assert_eq!(three.open("three", |_| false), Some("one"));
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

    /// A connection in use is spared while its address has another to close.
    #[test]
    fn a_connection_in_use_is_closed_last() {
        let places: Arc<Places<u8>> = Places::new(PlaceRules {
            open_per_address: 2,
            ..RULES
        });
        let a: IpAddr = [10, 0, 0, 1].into();
        let mut p: Vec<_> = (0..4)
            .map(|_| place(places.take(a, true)).expect("under the limit"))
            .collect();
        assert_eq!(p[0].open(0, |_| false), None);
        assert_eq!(p[1].open(1, |_| false), None);
        assert_eq!(p[2].open(2, |c| *c == 0), Some(1), "the oldest not in use");
        assert_eq!(p[3].open(3, |_| true), Some(0), "all in use: the oldest");
    }

    /// One IPv6 host takes addresses of its /64 at will: they share one count.
    #[test]
    fn addresses_of_one_ipv6_network_share_a_count() {
        let places: Arc<Places> = Places::new(RULES);
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let mine: Vec<_> = (1..=4)
            .map(|i| place(places.take(ip(&format!("2001:db8:1:2::{i}")), true)).expect("room"))
            .collect();
        let more = ip("2001:db8:1:2:a:b:c:d");
        assert!(matches!(places.take(more, true), Taken::Full));
        assert!(place(places.take(ip("2001:db8:1:3::1"), true)).is_some());
        drop(mine);
        assert!(places.held.lock_ok().by_ip.is_empty());
    }

    /// Made-up first packets that claim an address up to its limit keep nobody there out: a
    /// newcomer that proves the address gets the place of one that didn't. Proven ones are
    /// held to the limit.
    #[test]
    fn a_proven_address_gets_the_place_of_an_unproven_one() {
        let places: Arc<Places> = Places::new(PlaceRules {
            unproven: 8,
            make_room: true,
            ..RULES
        });
        let a: IpAddr = [10, 0, 0, 1].into();
        let forged: Vec<_> = (0..4)
            .map(|_| place(places.take(a, false)).expect("no pressure yet"))
            .collect();
        assert!(matches!(places.take(a, false), Taken::Prove));
        let real: Vec<_> = (0..4)
            .map(|_| place(places.take(a, true)).expect("a forged one's place"))
            .collect();
        assert!(matches!(places.take(a, true), Taken::Full));
        assert_eq!(places.held.lock_ok().all, 4);
        drop((forged, real));
        assert_eq!(places.held.lock_ok().all, 0);
        assert_eq!(places.held.lock_ok().unproven, 0);
        assert!(places.held.lock_ok().by_ip.is_empty());
    }
}
