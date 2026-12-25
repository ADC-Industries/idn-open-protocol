//! Moving a WebSocket link to QUIC (idn-link.md §L.4.4): what the Site Manager offers a machine over
//! the authenticated link (an address the administrator forwarded, one the router mapped,
//! and its QUIC socket's public address learned by STUN), the timings both sides follow,
//! and when the machine tries again after a failure. STUN, hole punching, the socket the
//! Site Manager's QUIC shares with them, and port mapping on the router are core's
//! (`idn_nat`); this is when and how the link uses them.

use idn_nat::upgrade::{Upgrade, UpgradeTimings};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

/// The item type of the Site Manager's offer (op `OP_LINK`), and of the machine's two
/// requests: its public address to punch towards, and how its last attempt went.
pub const OFFER: &str = "idn.link.offer";
/// The machine's request: its public address for the Site Manager to punch towards.
pub const PUNCH: &str = "idn.link.punch";
/// The machine's request: how its last QUIC attempt went.
pub const RESULT: &str = "idn.link.result";

/// Direct links between two machines of the site (idn-link.md §L.4.6): a machine asks the
/// Site Manager (op `OP_LINK`) for a path to a source's `IP:port` on another machine, with
/// its own public address for it (`{"to", "addr"}`); answered `{"addr"}`, the other
/// machine's public address, once that machine took the offer.
pub const DIRECT_ASK: &str = "idn.direct.ask";
/// The Site Manager's request to the machine with the source (as remote support's, by its
/// link or its trust connection): `{"from", "addr", "port"}`, answered `{"addr"}`.
pub const DIRECT_OFFER: &str = "idn.direct.offer";
/// A machine's request (op `OP_LINK`): the Site Manager's STUN servers, answered
/// `{"stun": [...]}` (on QUIC too, where no offer comes).
pub const DIRECT_STUN: &str = "idn.direct.stun";
/// A machine may ask for direct paths at most this many times a minute.
pub const DIRECT_ASKS_PER_MINUTE: u32 = 30;
/// How long a direct path may take, on either side of it: the Site Manager waits this long
/// for the machine with the source, and a display this long for the path's first keyframe
/// before it stays with the site's copy (idn-link.md §L.4.6).
pub const DIRECT_WAIT: Duration = Duration::from_secs(8);

/// A machine may ask the Site Manager to punch at most this often.
pub const PUNCH_MIN_GAP: Duration = Duration::from_secs(5);
/// The Site Manager answers a punch with the public address it learned this recently
/// without asking STUN again.
pub const PUNCH_FRESH: Duration = Duration::from_secs(10);
/// When it does ask again for a punch: each STUN server's answer waited for this long,
/// and the whole asking (names looked up too) at most `PUNCH_STUN_WITHIN`; past that it
/// answers with the address it had. Well inside [`PUNCH_WAIT`].
pub const PUNCH_STUN_EACH: Duration = Duration::from_secs(1);
/// The whole asking of STUN for a punch, names looked up too, at most this long.
pub const PUNCH_STUN_WITHIN: Duration = Duration::from_secs(3);
/// How long the machine waits for the answer to its punch request: the Site Manager's
/// worst case (`PUNCH_STUN_WITHIN`) and the round trip over a slow WebSocket, with room.
pub const PUNCH_WAIT: Duration = Duration::from_secs(10);

/// The link's timings (idn-link.md §L.4.4): set on the Site Manager, sent to each machine in the
/// offer. Each is read through [`LinkTimings::clamped`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinkTimings {
    /// Pings on the link, seconds: Cloudflare closes a WebSocket idle for about 100 s.
    pub ping_s: u64,
    /// The wait after a failed QUIC attempt, seconds, doubling up to `retry_max_s`.
    pub retry_s: u64,
    /// The longest wait after failed QUIC attempts, seconds.
    pub retry_max_s: u64,
    /// How long one QUIC handshake may take, seconds.
    pub quic_timeout_s: u64,
    /// How long both sides send hole-punching packets, ms.
    pub punch_ms: u64,
    /// How often the Site Manager asks STUN for its QUIC address again, seconds.
    pub stun_every_s: u64,
    /// A QUIC link that lasted this long (seconds) worked: its loss doesn't grow the wait.
    pub stable_s: u64,
    /// The lease the Site Manager asks the router for when it maps the QUIC port,
    /// seconds; renewed at half. Not used by machines.
    pub portmap_lease_s: u64,
}

impl Default for LinkTimings {
    fn default() -> LinkTimings {
        LinkTimings {
            ping_s: 30,
            retry_s: 30,
            retry_max_s: 900,
            quic_timeout_s: 5,
            punch_ms: 3000,
            stun_every_s: 300,
            stable_s: 60,
            portmap_lease_s: 7200,
        }
    }
}

impl LinkTimings {
    /// Within sensible bounds (a peer's or an administrator's odd value can't make the
    /// link ping every millisecond or never try again).
    pub fn clamped(&self) -> LinkTimings {
        let retry_s = self.retry_s.clamp(5, 3600);
        LinkTimings {
            ping_s: self.ping_s.clamp(5, 90),
            retry_s,
            retry_max_s: self.retry_max_s.clamp(retry_s, 86_400),
            quic_timeout_s: self.quic_timeout_s.clamp(1, 30),
            punch_ms: self.punch_ms.clamp(500, 10_000),
            stun_every_s: self.stun_every_s.clamp(30, 86_400),
            stable_s: self.stable_s.clamp(10, 3600),
            portmap_lease_s: self.portmap_lease_s.clamp(120, 86_400),
        }
    }

    /// Pings on the link.
    pub fn ping(&self) -> Duration {
        Duration::from_secs(self.clamped().ping_s)
    }

    /// How long one QUIC handshake may take.
    pub fn quic_timeout(&self) -> Duration {
        Duration::from_secs(self.clamped().quic_timeout_s)
    }

    /// How long both sides send hole-punching packets.
    pub fn punch_window(&self) -> Duration {
        Duration::from_millis(self.clamped().punch_ms)
    }
}

/// The Site Manager's offer to a machine on a WebSocket link: where QUIC may reach it.
/// Sent only over the authenticated link, after the hello; sent again whenever it changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Offer {
    /// `host:port` addresses the administrator forwarded to the QUIC port, as entered.
    pub quic: Vec<String>,
    /// The QUIC socket's public addresses as STUN saw them, at most one per family (an
    /// IPv6 socket that takes IPv4 too has both; IPv4 first): hole punching is offered.
    /// The machine tries them in turn.
    pub punch: Vec<String>,
    /// STUN servers the machine may ask for its own public address.
    pub stun: Vec<String>,
    /// The link's timings, for both sides.
    pub timings: LinkTimings,
}

impl Offer {
    /// Something to try.
    pub fn any(&self) -> bool {
        !self.quic.is_empty() || !self.punch.is_empty()
    }

    /// What in the offer, as one text, means "try at once" when it changes: the forwarded
    /// addresses, and which families hole punching is offered in. Not the punch addresses
    /// themselves: STUN finding the router's mapping moved to another port isn't a new way
    /// to reach QUIC (the machine is answered the address of the moment when it punches),
    /// and counting it would cut every waiting machine's wait short.
    pub fn key(&self) -> String {
        let has = |v6: bool| {
            self.punch
                .iter()
                .any(|p| p.parse::<SocketAddr>().is_ok_and(|a| a.is_ipv6() == v6))
        };
        format!(
            "{}|{}{}",
            self.quic.join(","),
            if has(false) { "4" } else { "" },
            if has(true) { "6" } else { "" }
        )
    }
}

// ---------------------------------------------------------------------------------------
// When the machine tries again

/// When the machine next tries QUIC (idn-link.md §L.4.4): core's policy ([`idn_nat::upgrade`]) with
/// the offer's timings, [`Offer::key`] saying what in an offer is new. At once for a new
/// offer; after a failure, `retry_s` doubling up to `retry_max_s` (a quarter shorter at
/// random, so machines that failed together don't all come back together); after a QUIC
/// link that worked `stable_s` ends, at once with the wait started over; after one that
/// ended soon, the next wait. A door with no room is tried again soon, a few times in a
/// row, without growing the wait ([`crate::busy`]).
#[derive(Debug, Clone)]
pub struct Retry {
    upgrade: Upgrade,
    busy: crate::busy::Busy,
}

impl LinkTimings {
    /// The timings of core's upgrade policy, from these (clamped).
    pub fn upgrade(&self) -> UpgradeTimings {
        let t = self.clamped();
        UpgradeTimings {
            retry: Duration::from_secs(t.retry_s),
            retry_max: Duration::from_secs(t.retry_max_s),
            stable: Duration::from_secs(t.stable_s),
            jitter: 0.25,
        }
    }
}

impl Retry {
    /// Nothing due until an offer.
    pub fn new(t: &LinkTimings) -> Retry {
        Retry {
            upgrade: Upgrade::new(t.upgrade()),
            busy: crate::busy::Busy::default(),
        }
    }

    /// An offer came: new addresses are tried at once; the same ones keep the wait.
    pub fn offered(&mut self, offer: &Offer, now: Instant) {
        self.upgrade.set_timings(offer.timings.upgrade());
        let key = offer.any().then(|| offer.key());
        self.upgrade.offered(key.as_deref(), now);
    }

    /// The attempt failed: the next after a growing wait.
    pub fn failed(&mut self, now: Instant) {
        self.busy.reset();
        self.upgrade.failed(now);
    }

    /// The attempt found the door with no room: tried again soon (true), the wait not
    /// grown; past the tries in a row, a failure (false, the next after a growing wait).
    pub fn busy(&mut self, now: Instant) -> bool {
        match self.busy.busy() {
            Some(wait) => {
                self.upgrade.try_at(now + wait);
                true
            }
            None => {
                self.upgrade.failed(now);
                false
            }
        }
    }

    /// The link moved to QUIC: nothing to try while it lasts.
    pub fn succeeded(&mut self) {
        self.busy.reset();
        self.upgrade.succeeded();
    }

    /// The QUIC link ended after `lasted`: a short one counts as a failure.
    pub fn ended(&mut self, lasted: Duration, now: Instant) {
        self.upgrade.ended(lasted, now);
    }

    /// How long until the next try; `None`: nothing to try.
    pub fn due_in(&self, now: Instant) -> Option<Duration> {
        self.upgrade.due_in(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(quic: &[&str], punch: &[&str]) -> Offer {
        Offer {
            quic: quic.iter().map(|s| s.to_string()).collect(),
            punch: punch.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn timings_stay_sensible() {
        let t = LinkTimings {
            ping_s: 0,
            retry_s: 1,
            retry_max_s: 2,
            quic_timeout_s: 1000,
            punch_ms: 1,
            stun_every_s: 1,
            stable_s: 0,
            portmap_lease_s: 1,
        }
        .clamped();
        assert_eq!((t.ping_s, t.retry_s, t.retry_max_s), (5, 5, 5));
        assert_eq!(t.portmap_lease_s, 120);
        assert_eq!(
            (t.quic_timeout_s, t.punch_ms, t.stun_every_s),
            (30, 500, 30)
        );
        // Missing fields take the defaults.
        let o: Offer = serde_json::from_str(r#"{"quic":["a:1"],"timings":{"ping_s":20}}"#).unwrap();
        assert_eq!(o.timings.ping_s, 20);
        assert_eq!(o.timings.retry_s, LinkTimings::default().retry_s);
    }

    #[test]
    fn retries_follow_offers_failures_and_losses() {
        let now = Instant::now();
        let mut r = Retry::new(&LinkTimings::default());
        assert_eq!(r.due_in(now), None, "nothing before an offer");
        // An empty offer: nothing to try.
        r.offered(&Offer::default(), now);
        assert_eq!(r.due_in(now), None);
        // An address: at once.
        let a = offer(&["sm.example.com:29206"], &[]);
        r.offered(&a, now);
        assert_eq!(r.due_in(now), Some(Duration::ZERO));
        // A failure: 30 s (up to a quarter less), then growing.
        r.failed(now);
        let w1 = r.due_in(now).unwrap();
        assert!(
            w1 >= Duration::from_millis(22_500) && w1 <= Duration::from_secs(30),
            "{w1:?}"
        );
        r.failed(now);
        let w2 = r.due_in(now).unwrap();
        assert!(w2 >= Duration::from_secs(45), "{w2:?}");
        // The same offer again keeps the wait; a new address is tried at once.
        r.offered(&a, now);
        assert_eq!(r.due_in(now), Some(w2));
        let b = offer(&["sm.example.com:29206"], &["198.51.100.7:29206"]);
        r.offered(&b, now);
        assert_eq!(r.due_in(now), Some(Duration::ZERO));
        // STUN seeing the mapping at another port keeps the wait; another family offered
        // is tried at once.
        r.failed(now);
        let w3 = r.due_in(now).unwrap();
        let moved = offer(&["sm.example.com:29206"], &["198.51.100.7:40123"]);
        r.offered(&moved, now);
        assert_eq!(r.due_in(now), Some(w3));
        let both = offer(
            &["sm.example.com:29206"],
            &["198.51.100.7:40123", "[2001:db8::7]:29206"],
        );
        r.offered(&both, now);
        assert_eq!(r.due_in(now), Some(Duration::ZERO));
        // On QUIC: nothing due; lost soon after: a wait; lost after a good while: at once.
        r.succeeded();
        assert_eq!(r.due_in(now), None);
        r.ended(Duration::from_secs(5), now);
        assert!(r.due_in(now).unwrap() > Duration::ZERO);
        r.succeeded();
        r.ended(Duration::from_secs(3600), now);
        assert_eq!(r.due_in(now), Some(Duration::ZERO));
        // Never more than the most (15 min).
        for _ in 0..20 {
            r.failed(now);
        }
        assert!(r.due_in(now).unwrap() <= Duration::from_secs(900));
        // An offer withdrawn: nothing to try.
        r.offered(&Offer::default(), now);
        assert_eq!(r.due_in(now), None);
    }

    /// A busy door: soon again, five times in a row, the wait not grown; the sixth is a
    /// failure; a failure or a success between starts the row over.
    #[test]
    fn a_busy_door_is_tried_again_soon_and_isnt_a_failure() {
        let now = Instant::now();
        let mut r = Retry::new(&LinkTimings::default());
        r.offered(&offer(&["sm.example.com:29206"], &[]), now);
        for n in 0..5 {
            assert!(r.busy(now), "try {n}");
            let w = r.due_in(now).unwrap();
            assert!(
                w >= Duration::from_secs(1) && w < Duration::from_secs(10),
                "{w:?}"
            );
        }
        // Past the tries: an ordinary failure, the first of the growing waits (30 s).
        assert!(!r.busy(now));
        let w = r.due_in(now).unwrap();
        assert!(
            w >= Duration::from_millis(22_500) && w <= Duration::from_secs(30),
            "{w:?}"
        );
        // Then busy again: soon, the row started over.
        assert!(r.busy(now));
        assert!(r.due_in(now).unwrap() < Duration::from_secs(5));
        // Busy answers between failures don't grow the wait: the next failure waits
        // what the second would have.
        r.failed(now);
        let w2 = r.due_in(now).unwrap();
        assert!(
            w2 >= Duration::from_secs(45) && w2 <= Duration::from_secs(60),
            "{w2:?}"
        );
        for _ in 0..4 {
            assert!(r.busy(now));
        }
        r.succeeded();
        assert_eq!(r.due_in(now), None);
        // (The row started over with the success: five more soon.)
        r.ended(Duration::from_secs(3600), now);
        for _ in 0..5 {
            assert!(r.busy(now));
        }
    }
}
