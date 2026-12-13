//! When the DDNS names are due an update: on a new address, and again only after the
//! names' DNS answers stay wrong for a while (§SM.17).

use std::net::{Ipv4Addr, Ipv6Addr};

/// With no address known (no STUN answer): sent again this often.
const NO_ADDRESS_EVERY_MS: i64 = 24 * 3600 * 1000;
/// A name whose DNS answer is wrong while the address is unchanged: sent again at most
/// this often (a split-horizon DNS can answer with something else for good).
const DNS_FORCE_EVERY_MS: i64 = 24 * 3600 * 1000;

/// When an update is due.
#[derive(Debug, Default)]
pub(crate) struct Rules {
    /// The address last sent.
    pub(super) last: Option<Ipv4Addr>,
    /// The IPv6 address last sent.
    pub(super) last_v6: Option<Ipv6Addr>,
    /// When (0: never).
    pub(super) last_ms: i64,
    /// Checks in a row whose DNS answer lacked the address.
    pub(super) stale: u32,
}

impl Rules {
    /// Due now, with the public addresses `ip` and `v6` (if known) and the names' public
    /// DNS answers `dns` and `dns6` (`None`: none could be had, no evidence).
    pub(crate) fn due(
        &mut self,
        now_ms: i64,
        ip: Option<Ipv4Addr>,
        v6: Option<Ipv6Addr>,
        dns: Option<&[Ipv4Addr]>,
        dns6: Option<&[Ipv6Addr]>,
    ) -> bool {
        match ip {
            Some(ip) => {
                if self.last != Some(ip)
                    || self.last_ms == 0
                    || (v6.is_some() && self.last_v6 != v6)
                {
                    return true;
                }
                let wrong4 = dns.map(|d| !d.contains(&ip));
                let wrong6 = match (v6, dns6) {
                    (Some(v6), Some(d)) => Some(!d.contains(&v6)),
                    _ => None,
                };
                match (wrong4, wrong6) {
                    (Some(true), _) | (_, Some(true)) => self.stale += 1,
                    (Some(false), _) | (_, Some(false)) => self.stale = 0,
                    (None, None) => {}
                }
                self.stale >= 2 && now_ms - self.last_ms >= DNS_FORCE_EVERY_MS
            }
            None => self.last_ms == 0 || now_ms - self.last_ms >= NO_ADDRESS_EVERY_MS,
        }
    }

    /// An update went through (IPv6 sent only beside IPv4; none known: its last kept,
    /// the record left as it is).
    pub(crate) fn sent(&mut self, now_ms: i64, ip: Option<Ipv4Addr>, v6: Option<Ipv6Addr>) {
        if ip.is_some() && v6.is_some() {
            self.last_v6 = v6;
        }
        self.last = ip;
        self.last_ms = now_ms;
        self.stale = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_are_due_on_a_change_and_not_over_and_over() {
        let ip1 = Ipv4Addr::new(198, 51, 100, 1);
        let ip2 = Ipv4Addr::new(198, 51, 100, 2);
        let day = DNS_FORCE_EVERY_MS;
        let mut r = Rules::default();
        assert!(r.due(1000, Some(ip1), None, None, None), "the first time");
        r.sent(1000, Some(ip1), None);
        assert!(
            !r.due(2000, Some(ip1), None, Some(&[ip1]), None),
            "unchanged"
        );
        assert!(
            !r.due(3000, None, None, None, None),
            "no address known: not again so soon"
        );
        assert!(
            r.due(4000, Some(ip2), None, Some(&[ip1]), None),
            "a new address"
        );
        r.sent(4000, Some(ip2), None);
        // A stale DNS answer twice, but within a day of the last update: not yet.
        assert!(!r.due(5000, Some(ip2), None, Some(&[ip1]), None));
        assert!(!r.due(6000, Some(ip2), None, Some(&[ip1]), None));
        // A day on, still stale: due.
        assert!(r.due(4000 + day, Some(ip2), None, Some(&[ip1]), None));
        r.sent(4000 + day, Some(ip2), None);
        // Once stale, once right: the count starts again.
        assert!(!r.due(5000 + 2 * day, Some(ip2), None, Some(&[ip1]), None));
        assert!(!r.due(5001 + 2 * day, Some(ip2), None, Some(&[ip2]), None));
        assert!(!r.due(5002 + 2 * day, Some(ip2), None, Some(&[ip1]), None));
        // No DNS evidence: nothing counted.
        assert!(!r.due(5003 + 2 * day, Some(ip2), None, None, None));
        // Without an address: once a day.
        let mut r = Rules::default();
        assert!(r.due(0, None, None, None, None));
        r.sent(10, None, None);
        assert!(!r.due(10 + NO_ADDRESS_EVERY_MS - 1, None, None, None, None));
        assert!(r.due(10 + NO_ADDRESS_EVERY_MS, None, None, None, None));
        // An address learned after sending without one: due.
        assert!(r.due(20, Some(ip1), None, None, None));
    }

    #[test]
    fn an_ipv6_change_is_due_and_a_missing_one_is_not() {
        let ip = Ipv4Addr::new(198, 51, 100, 1);
        let a: Ipv6Addr = "2a01:4f8::1".parse().unwrap();
        let b: Ipv6Addr = "2a01:4f8::2".parse().unwrap();
        let day = DNS_FORCE_EVERY_MS;
        let mut r = Rules::default();
        assert!(r.due(1, Some(ip), Some(a), None, None));
        r.sent(1, Some(ip), Some(a));
        assert!(!r.due(2, Some(ip), Some(a), Some(&[ip]), Some(&[a])));
        // No IPv6 answer this time: nothing due, the last kept.
        assert!(!r.due(3, Some(ip), None, Some(&[ip]), None));
        r.sent(4, Some(ip), None);
        assert_eq!(r.last_v6, Some(a));
        assert!(
            r.due(5, Some(ip), Some(b), Some(&[ip]), Some(&[a])),
            "a new IPv6 address"
        );
        r.sent(5, Some(ip), Some(b));
        // The AAAA answer wrong twice: due once a day has passed.
        assert!(!r.due(6, Some(ip), Some(b), Some(&[ip]), Some(&[a])));
        assert!(r.due(5 + day, Some(ip), Some(b), Some(&[ip]), Some(&[a])));
    }
}
