//! Machine links open at once from one remote address, counted, with a limit
//! (`IDN_LINK_PER_ADDRESS`, default [`LINKS_PER_ADDRESS`]): one address can't hold
//! thousands of links (each a task, buffers, a place in the handshakes' queue). An IPv4
//! address is counted alone (an IPv4 address in IPv6 form as itself); an IPv6 address
//! with its block (`IDN_LINK_IPV6_BLOCK`, the block's prefix length, default
//! [`IPV6_BLOCK`]; 128: each address alone), since one machine is commonly given a whole
//! /64 and can take a new address in it at will. Loopback is never limited (a Node on
//! this machine, a tunnel's own end on this machine): the exact address is looked at,
//! not its block. A link refused for it is closed and logged at most once a minute per
//! address or block.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Machine links open at once from one address by default ([`super::Config::links_per_address`]).
pub const LINKS_PER_ADDRESS: usize = 128;

/// The prefix length IPv6 addresses are counted by by default
/// ([`super::Config::link_ipv6_block`]): a /64, what one machine or one home is commonly
/// given.
pub const IPV6_BLOCK: u8 = 64;

/// The prefix lengths `IDN_LINK_IPV6_BLOCK` may set: from a /32 (a whole provider's
/// block, about the widest that is still one holder) to 128 (each address alone).
pub(super) const IPV6_BLOCKS: std::ops::RangeInclusive<u8> = 32..=128;

/// `IDN_LINK_IPV6_BLOCK`'s value `v` read: a prefix length in [`IPV6_BLOCKS`], else an
/// error that says so.
pub(super) fn parse_ipv6_block(v: &str) -> std::io::Result<u8> {
    match v.trim().trim_start_matches('/').parse::<u8>() {
        Ok(n) if IPV6_BLOCKS.contains(&n) => Ok(n),
        _ => Err(idn_common::err::invalid_input(format!(
            "IDN_LINK_IPV6_BLOCK: {v}: an IPv6 prefix length, {} to {} (128: each address alone)",
            IPV6_BLOCKS.start(),
            IPV6_BLOCKS.end()
        ))),
    }
}

/// What links are counted by: an IPv4 address, or an IPv6 block (its first address and
/// its prefix length; 128: one address). Said as `192.0.2.7`, `2001:db8:1:2::/64`, or a
/// lone IPv6 address as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Block {
    ip: IpAddr,
    prefix: u8,
}

impl Block {
    /// `ip`'s block: an IPv4 address alone, an IPv6 address within its `/v6_prefix`
    /// (kept within 32 to 128).
    pub(super) fn of(ip: IpAddr, v6_prefix: u8) -> Block {
        match ip {
            IpAddr::V4(_) => Block { ip, prefix: 32 },
            IpAddr::V6(a) => {
                let prefix = v6_prefix.clamp(*IPV6_BLOCKS.start(), *IPV6_BLOCKS.end());
                let mask = u128::MAX << (128 - u32::from(prefix));
                Block {
                    ip: IpAddr::V6(Ipv6Addr::from(u128::from(a) & mask)),
                    prefix,
                }
            }
        }
    }
}

impl std::fmt::Display for Block {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.ip {
            IpAddr::V6(a) if self.prefix < 128 => write!(f, "{a}/{}", self.prefix),
            ip => write!(f, "{ip}"),
        }
    }
}

/// How often at most a refusal is logged for one address.
const LOG_EVERY: Duration = Duration::from_secs(60);

/// Addresses whose last refusal is remembered (for [`LOG_EVERY`]) at most; past it the
/// list is emptied (a few extra lines, not unbounded memory).
const LOGGED_MOST: usize = 4096;

/// The count of links open per address (an IPv6 one's block), and when each one's last
/// refusal was logged.
pub(super) struct PerAddress {
    /// The most links at once from one address; 0: no limit.
    limit: usize,
    /// The prefix length IPv6 addresses are counted by (128: each alone).
    v6_prefix: u8,
    open: Mutex<HashMap<Block, usize>>,
    logged: Mutex<HashMap<Block, Instant>>,
}

/// One link counted for its address, from [`PerAddress::take`] until dropped (whichever
/// way the link's task ends, an error or a panic included).
pub(super) struct Counted<'a> {
    by: &'a PerAddress,
    /// `None`: not counted (loopback, no limit, an address that couldn't be read).
    block: Option<Block>,
}

/// A link refused: its address (an IPv6 one's block), and whether to log it now (the
/// first refusal for it in [`LOG_EVERY`]).
pub(super) struct Refused {
    pub from: Block,
    pub log: bool,
}

/// The address in a link's `remote`: `IP:PORT` (QUIC) or a bare IP (a WebSocket's, as
/// the HTTP side read it), an IPv4 address in IPv6 form as plain IPv4; `None` for
/// anything else (`unknown`).
pub(super) fn remote_ip(remote: &str) -> Option<IpAddr> {
    let r = remote.trim();
    r.parse::<std::net::SocketAddr>()
        .map(|a| a.ip())
        .or_else(|_| r.parse::<IpAddr>())
        .ok()
        .map(|ip| ip.to_canonical())
}

impl PerAddress {
    /// A count with `limit` links at most per address (0: no limit), IPv6 addresses
    /// counted by their `/v6_prefix` block (128: each alone).
    pub(super) fn new(limit: usize, v6_prefix: u8) -> PerAddress {
        PerAddress {
            limit,
            v6_prefix,
            open: Mutex::new(HashMap::new()),
            logged: Mutex::new(HashMap::new()),
        }
    }

    /// A link from `remote` counted, or refused when its address (an IPv6 one's block)
    /// has `limit` open already. Loopback (the exact address, not its block), an address
    /// that can't be read and a limit of 0 are never refused (nor counted).
    pub(super) fn take(&self, remote: &str) -> Result<Counted<'_>, Refused> {
        let block = match remote_ip(remote) {
            Some(ip) if self.limit > 0 && !ip.is_loopback() => Block::of(ip, self.v6_prefix),
            _ => {
                return Ok(Counted {
                    by: self,
                    block: None,
                });
            }
        };
        {
            let mut open = self.open.lock().unwrap_or_else(|p| p.into_inner());
            let n = open.entry(block).or_insert(0);
            if *n < self.limit {
                *n += 1;
                return Ok(Counted {
                    by: self,
                    block: Some(block),
                });
            }
        }
        Err(Refused {
            from: block,
            log: self.log_due(block, Instant::now()),
        })
    }

    /// Whether a link from `remote` would be refused now ([`take`](Self::take), nothing
    /// counted): for the HTTP side, to answer before it upgrades to a WebSocket.
    pub(super) fn full(&self, remote: &str) -> Option<Refused> {
        let block = match remote_ip(remote) {
            Some(ip) if self.limit > 0 && !ip.is_loopback() => Block::of(ip, self.v6_prefix),
            _ => return None,
        };
        let full = {
            let open = self.open.lock().unwrap_or_else(|p| p.into_inner());
            open.get(&block).is_some_and(|n| *n >= self.limit)
        };
        full.then(|| Refused {
            from: block,
            log: self.log_due(block, Instant::now()),
        })
    }

    /// Whether a refusal for `block` at `now` is logged: none logged for it in
    /// [`LOG_EVERY`].
    fn log_due(&self, block: Block, now: Instant) -> bool {
        let mut logged = self.logged.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(at) = logged.get(&block)
            && now.saturating_duration_since(*at) < LOG_EVERY
        {
            return false;
        }
        if logged.len() >= LOGGED_MOST {
            logged.retain(|_, at| now.saturating_duration_since(*at) < LOG_EVERY);
            if logged.len() >= LOGGED_MOST {
                logged.clear();
            }
        }
        logged.insert(block, now);
        true
    }

    /// Links open now from `ip`'s address or block (counted ones).
    #[cfg(test)]
    fn open_from(&self, ip: IpAddr) -> usize {
        let open = self.open.lock().unwrap_or_else(|p| p.into_inner());
        open.get(&Block::of(ip, self.v6_prefix))
            .copied()
            .unwrap_or(0)
    }

    /// Addresses with a link counted now.
    #[cfg(test)]
    fn addresses(&self) -> usize {
        self.open.lock().unwrap_or_else(|p| p.into_inner()).len()
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        let Some(block) = self.block else {
            return;
        };
        let mut open = self.by.open.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = open.get_mut(&block) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                open.remove(&block);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_counted_per_address_exactly() {
        let p = PerAddress::new(2, IPV6_BLOCK);
        let a: IpAddr = "192.0.2.7".parse().unwrap();
        let first = p.take("192.0.2.7:5000").ok().unwrap();
        // The same address in IPv6 form, and a bare IP (a WebSocket's): the same count.
        let second = p.take("[::ffff:192.0.2.7]:5001").ok().unwrap();
        assert_eq!(p.open_from(a), 2);
        let refused = p.take("192.0.2.7").err().unwrap();
        assert_eq!(refused.from, Block::of(a, IPV6_BLOCK));
        assert_eq!(refused.from.to_string(), "192.0.2.7");
        assert!(refused.log, "the first refusal is logged");
        assert!(
            !p.take("192.0.2.7:5002").err().unwrap().log,
            "not again within a minute"
        );
        // Another address isn't held back by this one.
        let other = p.take("198.51.100.1:5000").ok().unwrap();
        // One ends (whichever way): a place again, and only one.
        drop(first);
        assert_eq!(p.open_from(a), 1);
        assert!(p.full("192.0.2.7").is_none() && p.full("198.51.100.1").is_none());
        let third = p.take("192.0.2.7:5003").ok().unwrap();
        assert_eq!(
            p.full("192.0.2.7:1").unwrap().from,
            Block::of(a, IPV6_BLOCK)
        );
        assert!(p.full("127.0.0.1").is_none());
        assert!(p.take("192.0.2.7:5004").is_err());
        drop((second, third, other));
        assert_eq!(p.open_from(a), 0);
        assert_eq!(p.addresses(), 0, "nothing left counted");
    }

    #[test]
    fn loopback_unknown_and_no_limit_are_never_refused() {
        let p = PerAddress::new(1, IPV6_BLOCK);
        let held: Vec<_> = (0..5)
            .flat_map(|i| {
                [
                    p.take(&format!("127.0.0.1:{i}")).ok().unwrap(),
                    p.take(&format!("[::1]:{i}")).ok().unwrap(),
                    p.take("unknown").ok().unwrap(),
                ]
            })
            .collect();
        assert_eq!(p.addresses(), 0);
        drop(held);
        let none = PerAddress::new(0, IPV6_BLOCK);
        let held: Vec<_> = (0..100)
            .map(|i| none.take(&format!("192.0.2.9:{i}")).ok().unwrap())
            .collect();
        assert_eq!(none.addresses(), 0);
        drop(held);
    }

    #[test]
    fn a_refusal_is_logged_again_after_a_minute() {
        let p = PerAddress::new(1, IPV6_BLOCK);
        let ip = Block::of("203.0.113.5".parse().unwrap(), IPV6_BLOCK);
        let t = Instant::now();
        assert!(p.log_due(ip, t));
        assert!(!p.log_due(ip, t + Duration::from_secs(30)));
        assert!(p.log_due(ip, t + Duration::from_secs(61)));
    }

    #[test]
    fn ipv6_addresses_are_counted_by_their_block() {
        let p = PerAddress::new(2, IPV6_BLOCK);
        // Two addresses in one /64 share its count, and the refusal names the block.
        let a = p.take("[2001:db8:1:2::10]:5000").ok().unwrap();
        let b = p.take("2001:db8:1:2:ffff:1:2:3").ok().unwrap();
        let refused = p.take("[2001:db8:1:2::99]:5001").err().unwrap();
        assert_eq!(refused.from.to_string(), "2001:db8:1:2::/64");
        assert_eq!(p.open_from("2001:db8:1:2::1".parse().unwrap()), 2);
        // The next /64 is apart.
        let c = p.take("[2001:db8:1:3::10]:5000").ok().unwrap();
        assert_eq!(p.addresses(), 2);
        // The machine itself (loopback) is never counted, block or not.
        let own = p.take("[::1]:5000").ok().unwrap();
        assert_eq!(p.addresses(), 2);
        drop((a, b, c, own));
        assert_eq!(p.addresses(), 0, "nothing left counted");
    }

    #[test]
    fn a_mapped_ipv4_address_counts_as_ipv4_not_in_a_block() {
        let p = PerAddress::new(1, 96);
        // ::ffff:192.0.2.7 and ::ffff:192.0.2.8 share a /96 as IPv6; as IPv4 they are
        // two addresses.
        let a = p.take("[::ffff:192.0.2.7]:5000").ok().unwrap();
        let b = p.take("[::ffff:192.0.2.8]:5000").ok().unwrap();
        let refused = p.take("192.0.2.7:5001").err().unwrap();
        assert_eq!(refused.from.to_string(), "192.0.2.7");
        drop((a, b));
    }

    #[test]
    fn block_128_counts_each_ipv6_address_alone() {
        let p = PerAddress::new(1, 128);
        let a = p.take("[2001:db8::1]:5000").ok().unwrap();
        let b = p.take("[2001:db8::2]:5000").ok().unwrap();
        let refused = p.take("2001:db8::1").err().unwrap();
        assert_eq!(refused.from.to_string(), "2001:db8::1");
        drop((a, b));
        assert_eq!(p.addresses(), 0);
    }

    #[test]
    fn the_ipv6_block_setting_is_a_prefix_length_from_32_to_128() {
        assert_eq!(parse_ipv6_block("64").unwrap(), 64);
        assert_eq!(parse_ipv6_block(" /48 ").unwrap(), 48);
        assert_eq!(parse_ipv6_block("32").unwrap(), 32);
        assert_eq!(parse_ipv6_block("128").unwrap(), 128);
        for bad in ["31", "129", "0", "", "sixty-four", "-64", "300"] {
            let e = parse_ipv6_block(bad).err().unwrap().to_string();
            assert!(
                e.contains("IDN_LINK_IPV6_BLOCK") && e.contains("32 to 128"),
                "{bad}: {e}"
            );
        }
        // A block's first address: the bits past the prefix cleared.
        let ip: IpAddr = "2001:db8:abcd:1234:5678::1".parse().unwrap();
        assert_eq!(Block::of(ip, 48).to_string(), "2001:db8:abcd::/48");
        assert_eq!(Block::of(ip, 32).to_string(), "2001:db8::/32");
    }
}
