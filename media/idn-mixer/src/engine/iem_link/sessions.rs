//! The phones' sessions and their keys: whose a packet is, how many are answered a second,
//! and where the flow's frames go.

use super::*;

/// Packets without a session's key answered a second at most ("subscribe again"), to one
/// address and to all. Those with their key are not counted: none sent by others keep a
/// phone off.
const SUBSCRIBES_PER_IP: u32 = 5;

const SUBSCRIBES_ALL: u32 = 50;

/// SUBSCRIBEs a second taken from one phone.
const SUBSCRIBES_PER_PHONE: u32 = 5;

/// Keys kept at most, and at most for one user without a session (its oldest goes).
const MAX_GRANTS: usize = 4 * MAX_SESSIONS;

const GRANTS_PER_USER: usize = 32;

/// A key without a session is kept this long: a phone back sooner needs no other.
const GRANT_KEPT: Duration = Duration::from_secs(600);

/// Refused tokens written to the audit a second at most (the rest only refused).
const REFUSED_AUDITS_PER_S: u32 = 5;

/// What a phone's packet is, by its tag and its count.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Proof {
    /// The phone's own, not seen before.
    Held,
    /// Its own, but more SUBSCRIBEs this second than are taken.
    Busy,
    /// Sent before (another sending it again), or overtaken by a newer one: nothing done.
    Again,
    /// No key of the desk's made it (the desk started again, or it is anyone's).
    Unknown,
    /// As that, past what is answered.
    Flood,
}

impl Sessions {
    pub(super) fn unicast(&self) -> usize {
        self.map
            .values()
            .filter(|s| s.flags & wire::WANT_UNICAST != 0)
            .count()
    }
    fn multicast(&self) -> usize {
        self.map
            .values()
            .filter(|s| s.flags & wire::WANT_MULTICAST != 0)
            .count()
    }

    /// Where the flow's frames go now, built from the sessions (see [`Ready`]).
    pub(super) fn ready(&self) -> Ready {
        Ready {
            unicast: self
                .map
                .values()
                .filter(|s| s.flags & wire::WANT_UNICAST != 0)
                .map(|s| (s.addr, s.key.clone()))
                .collect(),
            multicast: self.multicast(),
        }
    }

    /// Whether packet `b` from `from`, naming session `client` and counted `count`, is that
    /// phone's own.
    pub(super) fn proof(
        &mut self,
        b: &[u8],
        (client, count): (u64, u64),
        subscribe: bool,
        from: IpAddr,
        now: Instant,
    ) -> Proof {
        let Some(g) = self.grants.get_mut(&client).filter(|g| g.key.holds(b)) else {
            return if self.admit(from, now) {
                Proof::Unknown
            } else {
                Proof::Flood
            };
        };
        if count <= g.heard {
            return Proof::Again;
        }
        g.heard = count;
        if subscribe {
            if now.duration_since(g.asked.0) >= Duration::from_secs(1) {
                g.asked = (now, 0);
            }
            g.asked.1 += 1;
            if g.asked.1 > SUBSCRIBES_PER_PHONE {
                return Proof::Busy;
            }
        }
        Proof::Held
    }

    /// The key of session `client` for `who`: the one it has, else a new one. Refused when
    /// the session is another user's (the client ids are in the state), or with too many
    /// about.
    pub(super) fn grant(
        &mut self,
        who: &Who,
        client: u64,
        now: Instant,
    ) -> Result<wire::Key, String> {
        if let Some(g) = self.grants.get_mut(&client) {
            if g.who.user != who.user {
                return Err("this client's session is another user's".into());
            }
            g.who = who.clone();
            g.used = now;
            return Ok(g.key.clone());
        }
        let idle: Vec<(Instant, u64)> = self
            .grants
            .iter()
            .filter(|(c, g)| g.who.user == who.user && !self.map.contains_key(c))
            .map(|(c, g)| (g.used, *c))
            .collect();
        if idle.len() >= GRANTS_PER_USER
            && let Some((_, oldest)) = idle.iter().min()
        {
            self.grants.remove(oldest);
        }
        if self.grants.len() >= MAX_GRANTS {
            return Err("too many phones ask for the IEM flow: try again later".into());
        }
        let key = wire::Key::new(idn_open_protocol::random::secure_random());
        self.grants.insert(
            client,
            Grant {
                key: key.clone(),
                who: who.clone(),
                heard: 0,
                told: 0,
                used: now,
                asked: (now, 0),
            },
        );
        Ok(key)
    }

    /// Keys no session uses go after [`GRANT_KEPT`].
    pub(super) fn prune_grants(&mut self, now: Instant) {
        let map = &self.map;
        self.grants.retain(|client, g| {
            if map.contains_key(client) {
                g.used = now;
            }
            now.duration_since(g.used) < GRANT_KEPT
        });
    }

    /// Whether a refused token is written to the audit now: [`REFUSED_AUDITS_PER_S`] a
    /// second at most (every one was, up to 50 a second).
    pub(super) fn audit_refused(&mut self, now: Instant) -> bool {
        let r = self.refused_audits.get_or_insert((now, 0));
        if now.duration_since(r.0) >= Duration::from_secs(1) {
            *r = (now, 0);
        }
        r.1 += 1;
        r.1 <= REFUSED_AUDITS_PER_S
    }

    /// Whether a packet without a key from `ip` is answered now: [`SUBSCRIBES_PER_IP`] a second from
    /// one address, [`SUBSCRIBES_ALL`] in all. One address's refused requests don't use
    /// the budget of all (one machine sending 50 a second kept every phone
    /// out); a new address with the table full is refused before the table is touched
    /// (it is pruned by the sweep, not at each packet: a flood from many addresses walked
    /// it under this lock at each one).
    fn admit(&mut self, ip: IpAddr, now: Instant) -> bool {
        let second = Duration::from_secs(1);
        let all = self.all.get_or_insert((now, 0));
        if now.duration_since(all.0) >= second {
            *all = (now, 0);
        }
        if all.1 >= SUBSCRIBES_ALL || (self.per_ip.len() >= 1024 && !self.per_ip.contains_key(&ip))
        {
            return false;
        }
        let mine = self.per_ip.entry(ip).or_insert((now, 0));
        if now.duration_since(mine.0) >= second {
            *mine = (now, 0);
        }
        mine.1 += 1;
        if mine.1 > SUBSCRIBES_PER_IP {
            return false;
        }
        if let Some(all) = &mut self.all {
            all.1 += 1;
        }
        true
    }
}

#[cfg(test)]
mod admit_tests {
    use super::{Instant, IpAddr, SUBSCRIBES_ALL, SUBSCRIBES_PER_IP, Sessions};

    /// One address flooding subscribes is held to its own limit and leaves the budget of
    /// all for the others (it used it up, and no phone could join).
    #[test]
    fn one_address_does_not_use_up_the_budget_of_all() {
        let mut s = Sessions::default();
        let now = Instant::now();
        let flood: IpAddr = "192.0.2.1".parse().unwrap();
        let taken = (0..10 * SUBSCRIBES_ALL)
            .filter(|_| s.admit(flood, now))
            .count();
        assert_eq!(taken, SUBSCRIBES_PER_IP as usize);
        let phone: IpAddr = "192.0.2.2".parse().unwrap();
        assert!(s.admit(phone, now), "a phone still joins");
        // The budget of all still holds across many addresses.
        let taken = (0..2 * SUBSCRIBES_ALL)
            .filter(|i| s.admit(IpAddr::from([10, 0, (i / 256) as u8, (i % 256) as u8]), now))
            .count();
        assert_eq!(taken, (SUBSCRIBES_ALL - SUBSCRIBES_PER_IP - 1) as usize);
    }
}

#[cfg(test)]
mod grant_tests {
    use super::*;

    fn keepalive(key: &wire::Key, client: u64, count: u64) -> Vec<u8> {
        Packet::Keepalive {
            flow: 0,
            client,
            count,
        }
        .sealed(key)
    }

    /// A few addresses sending requests without a key use up what is answered to such, and
    /// a phone with its key is taken all the same, in the same second.
    #[test]
    fn a_flood_does_not_keep_a_phone_off() {
        let mut s = Sessions::default();
        let now = Instant::now();
        let who = Who::host("alice");
        let key = s.grant(&who, 7, now).unwrap();
        let forged = keepalive(&wire::Key::new([1; 32]), 7, 1);
        let mut answered = 0;
        for i in 0..200u32 {
            let ip = IpAddr::from([192, 0, 2, (i % 10) as u8]);
            match s.proof(&forged, (7, 1), true, ip, now) {
                Proof::Unknown => answered += 1,
                p => assert_eq!(p, Proof::Flood),
            }
        }
        assert_eq!(answered, SUBSCRIBES_ALL);
        // (One of the flooding addresses: its own.)
        let ip = IpAddr::from([192, 0, 2, 1]);
        let own = keepalive(&key, 7, 1);
        assert_eq!(s.proof(&own, (7, 1), true, ip, now), Proof::Held);
        assert_eq!(s.proof(&own, (7, 1), true, ip, now), Proof::Again);
        // Its own too many: told so.
        for n in 2..=u64::from(SUBSCRIBES_PER_PHONE) {
            let b = keepalive(&key, 7, n);
            assert_eq!(s.proof(&b, (7, n), true, ip, now), Proof::Held);
        }
        let b = keepalive(&key, 7, 99);
        assert_eq!(s.proof(&b, (7, 99), true, ip, now), Proof::Busy);
    }

    /// A session's key is its user's alone and good for that session alone; the keys a
    /// user may have without a session are bounded, and go with time.
    #[test]
    fn keys_are_one_sessions_and_bounded() {
        let mut s = Sessions::default();
        let now = Instant::now();
        let (alice, bob) = (Who::host("alice"), Who::host("bob"));
        let key = s.grant(&alice, 1, now).unwrap();
        assert_eq!(s.grant(&alice, 1, now), Ok(key.clone()), "asked again");
        assert!(s.grant(&bob, 1, now).is_err());
        let bobs = s.grant(&bob, 2, now).unwrap();
        assert_ne!(key, bobs);
        let ip = IpAddr::from([192, 0, 2, 1]);
        let b = keepalive(&bobs, 1, 5);
        assert_eq!(s.proof(&b, (1, 5), false, ip, now), Proof::Unknown);
        for c in 10..200 {
            s.grant(&bob, c, now).unwrap();
        }
        assert_eq!(s.grants.len(), GRANTS_PER_USER + 1);
        assert!(s.grants.contains_key(&1), "another user's stays");
        s.prune_grants(now + GRANT_KEPT);
        assert!(s.grants.is_empty());
    }
}

#[cfg(test)]
mod ready_tests {
    use super::{Instant, Session, Sessions, SocketAddr, Who, wire};

    fn session(addr: &str, flags: u8) -> Session {
        Session {
            addr: addr.parse().unwrap(),
            key: wire::Key::new([1; 32]),
            flags,
            who: Who::host("t"),
            playing: None,
            claims: None,
            last: Instant::now(),
            checked: Instant::now(),
        }
    }

    /// The ready list holds the unicast phones' addresses and counts the multicast ones,
    /// as the frames went out before (one list built per frame from the sessions).
    #[test]
    fn ready_list_is_what_the_frames_went_to() {
        let mut s = Sessions::default();
        let r = s.ready();
        assert!(r.unicast.is_empty() && r.multicast == 0);
        s.map
            .insert(1, session("192.0.2.1:5000", wire::WANT_UNICAST));
        s.map
            .insert(2, session("192.0.2.2:5000", wire::WANT_MULTICAST));
        let both = wire::WANT_UNICAST | wire::WANT_MULTICAST;
        s.map.insert(3, session("192.0.2.3:5000", both));
        let r = s.ready();
        let mut uni: Vec<SocketAddr> = r.unicast.iter().map(|(a, _)| *a).collect();
        uni.sort();
        let want: Vec<SocketAddr> = ["192.0.2.1:5000", "192.0.2.3:5000"]
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        assert_eq!(uni, want);
        assert_eq!(r.unicast.len(), s.unicast());
        assert_eq!(r.multicast, s.multicast());
        assert_eq!(r.multicast, 2);
    }
}
