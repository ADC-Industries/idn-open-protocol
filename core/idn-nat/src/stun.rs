//! A minimal STUN client (RFC 8489, the Binding method only): what a UDP socket's address
//! looks like from outside its NAT, for hole punching.
//!
//! Only the address is taken from an answer, and only from an answer to a request this
//! side made (its transaction id), carried in XOR-MAPPED-ADDRESS. Nothing else in it is
//! believed or used: STUN is unauthenticated, so the worst a forged answer can do is make
//! an attempt to connect fail; a caller keeps a way that works without it (the
//! Site Manager's link stays on its WebSocket).

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

/// The magic cookie every RFC 5389/8489 message carries.
pub const MAGIC: u32 = 0x2112_A442;
/// The public STUN servers asked by default, in turn until one answers.
pub const DEFAULT_SERVERS: [&str; 2] = ["stun.cloudflare.com:3478", "stun.l.google.com:19302"];
/// The longest answer read; anything longer isn't a Binding answer from a STUN server.
pub const MAX_MESSAGE: usize = 1280;

const HEADER: usize = 20;
const BINDING_REQUEST: u16 = 0x0001;
const BINDING_SUCCESS: u16 = 0x0101;
const BINDING_ERROR: u16 = 0x0111;
const XOR_MAPPED_ADDRESS: u16 = 0x0020;
/// At most this many attributes are looked at in one answer.
const MAX_ATTRIBUTES: usize = 32;

/// Which STUN servers to ask and how long to wait, for [`crate::punch::prepare`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StunOptions {
    /// `host:port` each (3478 when no port is given), asked in turn.
    pub servers: Vec<String>,
    /// Each server's answer waited for this long.
    pub timeout: Duration,
    /// At most this many servers asked: two that answer differently show a symmetric NAT.
    pub most: usize,
}

impl Default for StunOptions {
    /// The default servers, 3 s, two servers.
    fn default() -> StunOptions {
        StunOptions {
            servers: DEFAULT_SERVERS.map(str::to_owned).to_vec(),
            timeout: Duration::from_secs(3),
            most: 2,
        }
    }
}

/// A request's transaction id (96 bits, random).
pub type TxId = [u8; 12];

/// A fresh transaction id.
pub fn new_txid() -> TxId {
    idn_open_protocol::random::secure_random()
}

/// A Binding request with no attributes.
pub fn request(tx: &TxId) -> [u8; HEADER] {
    let mut b = [0u8; HEADER];
    b[0..2].copy_from_slice(&BINDING_REQUEST.to_be_bytes());
    // Length 0: no attributes.
    b[4..8].copy_from_slice(&MAGIC.to_be_bytes());
    b[8..20].copy_from_slice(tx);
    b
}

/// The transaction id of a datagram shaped like a STUN message (the top two bits clear,
/// the cookie, a length that matches the datagram and is a multiple of 4); `None` for
/// anything else (a QUIC packet, a stray).
pub fn txid_of(b: &[u8]) -> Option<TxId> {
    if b.len() < HEADER || b.len() > MAX_MESSAGE || b[0] & 0xc0 != 0 {
        return None;
    }
    let len = u16::from_be_bytes([b[2], b[3]]) as usize;
    if !len.is_multiple_of(4) || HEADER + len != b.len() {
        return None;
    }
    if u32::from_be_bytes([b[4], b[5], b[6], b[7]]) != MAGIC {
        return None;
    }
    b[8..20].try_into().ok()
}

/// Why an answer wasn't taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bad {
    /// Not a STUN message, or not an answer to `tx`.
    NotOurs,
    /// The server answered with an error (its code).
    Error(u16),
    /// A success without a readable XOR-MAPPED-ADDRESS.
    NoAddress,
}

impl std::fmt::Display for Bad {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Bad::NotOurs => f.write_str("not an answer to this request"),
            Bad::Error(c) => write!(f, "the STUN server answered with error {c}"),
            Bad::NoAddress => f.write_str("the STUN answer has no usable address"),
        }
    }
}

/// The address in a Binding success answering `tx`: XOR-MAPPED-ADDRESS only (the plain
/// MAPPED-ADDRESS is rewritten by some routers and isn't read). The address must be one
/// a peer can send to (not unspecified, multicast or port 0).
pub fn parse_response(b: &[u8], tx: &TxId) -> Result<SocketAddr, Bad> {
    if txid_of(b).as_ref() != Some(tx) {
        return Err(Bad::NotOurs);
    }
    let kind = u16::from_be_bytes([b[0], b[1]]);
    let mut at = HEADER;
    let mut error = None;
    let mut found = None;
    for _ in 0..MAX_ATTRIBUTES {
        if at + 4 > b.len() {
            break;
        }
        let t = u16::from_be_bytes([b[at], b[at + 1]]);
        let l = u16::from_be_bytes([b[at + 2], b[at + 3]]) as usize;
        let v = b.get(at + 4..at + 4 + l).ok_or(Bad::NoAddress)?;
        match t {
            XOR_MAPPED_ADDRESS if found.is_none() => found = xor_address(v, tx),
            // ERROR-CODE: class (hundreds) and number.
            0x0009 if v.len() >= 4 => error = Some(u16::from(v[2] & 7) * 100 + u16::from(v[3])),
            _ => {}
        }
        // Values are padded to 4 bytes.
        at += 4 + l.div_ceil(4) * 4;
    }
    match kind {
        BINDING_SUCCESS => found.ok_or(Bad::NoAddress),
        BINDING_ERROR => Err(Bad::Error(error.unwrap_or(0))),
        _ => Err(Bad::NotOurs),
    }
}

/// An XOR-MAPPED-ADDRESS value: reserved, family, port ^ the cookie's top 16 bits, the
/// address ^ the cookie (IPv4) or ^ the cookie and the transaction id (IPv6).
fn xor_address(v: &[u8], tx: &TxId) -> Option<SocketAddr> {
    if v.len() < 4 {
        return None;
    }
    let port = u16::from_be_bytes([v[2], v[3]]) ^ (MAGIC >> 16) as u16;
    let mut key = [0u8; 16];
    key[..4].copy_from_slice(&MAGIC.to_be_bytes());
    key[4..].copy_from_slice(tx);
    let ip = match (v[1], v.len()) {
        (0x01, 8) => {
            let mut a = [0u8; 4];
            for ((o, x), k) in a.iter_mut().zip(&v[4..]).zip(key) {
                *o = x ^ k;
            }
            IpAddr::V4(Ipv4Addr::from(a))
        }
        (0x02, 20) => {
            let mut a = [0u8; 16];
            for ((o, x), k) in a.iter_mut().zip(&v[4..]).zip(key) {
                *o = x ^ k;
            }
            IpAddr::V6(Ipv6Addr::from(a))
        }
        _ => return None,
    };
    let addr = SocketAddr::new(ip, port);
    usable(&addr).then_some(addr)
}

/// An address a peer can be sent packets at: a port, an address that is one host's and
/// not link-local (169.254/16, fe80::/10: meaningless beyond one network segment, and no
/// STUN server or NAT hands one out). An IPv4 address in its v4-mapped IPv6 form is judged
/// as IPv4. Private ranges are allowed (a site's machines may well be on one); loopback is
/// too (a STUN server on the same host, tests): [`outside`] refuses it where only another
/// host makes sense.
pub fn usable(a: &SocketAddr) -> bool {
    let ip = a.ip().to_canonical();
    a.port() != 0
        && !ip.is_unspecified()
        && !ip.is_multicast()
        && match ip {
            IpAddr::V4(v4) => !v4.is_broadcast() && !v4.is_link_local(),
            IpAddr::V6(v6) => !v6.is_unicast_link_local(),
        }
}

/// [`usable`], and not loopback: an address that is another host's, as a peer's public
/// address must be (a loopback one would have a socket punch at its own host).
pub fn outside(a: &SocketAddr) -> bool {
    usable(a) && !a.ip().to_canonical().is_loopback()
}

/// A Binding success telling `mapped`: what a STUN server answers (for stand-in servers
/// in tests).
pub fn success(tx: &TxId, mapped: SocketAddr) -> Vec<u8> {
    let mut key = [0u8; 16];
    key[..4].copy_from_slice(&MAGIC.to_be_bytes());
    key[4..].copy_from_slice(tx);
    let mut v = vec![0u8, 0];
    match mapped.ip() {
        IpAddr::V4(a) => {
            v[1] = 1;
            v.extend_from_slice(&(mapped.port() ^ (MAGIC >> 16) as u16).to_be_bytes());
            v.extend(a.octets().iter().zip(key).map(|(a, k)| a ^ k));
        }
        IpAddr::V6(a) => {
            v[1] = 2;
            v.extend_from_slice(&(mapped.port() ^ (MAGIC >> 16) as u16).to_be_bytes());
            v.extend(a.octets().iter().zip(key).map(|(a, k)| a ^ k));
        }
    }
    let mut b = Vec::new();
    b.extend_from_slice(&BINDING_SUCCESS.to_be_bytes());
    b.extend_from_slice(&((4 + v.len()) as u16).to_be_bytes());
    b.extend_from_slice(&MAGIC.to_be_bytes());
    b.extend_from_slice(tx);
    b.extend_from_slice(&XOR_MAPPED_ADDRESS.to_be_bytes());
    b.extend_from_slice(&(v.len() as u16).to_be_bytes());
    b.extend_from_slice(&v);
    b
}

/// How long one STUN server's name may take to look up.
const LOOKUP: Duration = Duration::from_secs(5);

/// The STUN servers' addresses, `host:port` each (3478 when no port is given), at most
/// `n` of them, of `family`'s kind (v4 or v6) only, distinct.
pub async fn resolve(servers: &[String], v6: bool, n: usize) -> Vec<SocketAddr> {
    let all = LOOKUP * u32::try_from(servers.len().max(1)).unwrap_or(u32::MAX);
    resolve_within(servers, v6, n, all).await
}

/// [`resolve`], all the lookups together taking at most `within` (what the names found
/// by then give): for a caller someone is waiting on.
pub async fn resolve_within(
    servers: &[String],
    v6: bool,
    n: usize,
    within: Duration,
) -> Vec<SocketAddr> {
    let deadline = tokio::time::Instant::now() + within;
    let mut out: Vec<SocketAddr> = Vec::new();
    for s in servers {
        let s = idn_common::net::with_default_port(s.trim(), 3478);
        let until = (tokio::time::Instant::now() + LOOKUP).min(deadline);
        let Ok(found) = tokio::time::timeout_at(until, tokio::net::lookup_host(s)).await else {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            continue;
        };
        for a in found.into_iter().flatten() {
            if a.is_ipv6() == v6 && !out.contains(&a) {
                out.push(a);
            }
            if out.len() >= n {
                return out;
            }
        }
    }
    out
}

/// When a request is sent again while no answer has come: 0, 0.5, 1.5 s (RFC 8489's
/// doubling from 500 ms), then nothing more within `timeout`.
pub const RESEND_MS: [u64; 3] = [0, 500, 1500];

/// Asks `server` from `sock` what `sock`'s address looks like there; waits at most
/// `timeout`. Datagrams that aren't the answer (from another address, another
/// transaction) are skipped.
pub async fn query(
    sock: &tokio::net::UdpSocket,
    server: SocketAddr,
    timeout: Duration,
) -> io::Result<SocketAddr> {
    let tx = new_txid();
    let req = request(&tx);
    let start = tokio::time::Instant::now();
    let mut buf = vec![0u8; MAX_MESSAGE + 1];
    let mut resend = RESEND_MS.iter();
    let mut next = resend.next().map(|ms| start + Duration::from_millis(*ms));
    let deadline = start + timeout;
    let mut last_bad = None;
    loop {
        if let Some(at) = next
            && tokio::time::Instant::now() >= at
        {
            let _ = sock.send_to(&req, server).await;
            next = resend.next().map(|ms| start + Duration::from_millis(*ms));
        }
        let until = next.map_or(deadline, |n| n.min(deadline));
        match tokio::time::timeout_at(until, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, from))) if from == server => match parse_response(&buf[..n], &tx) {
                Ok(a) => return Ok(a),
                Err(Bad::NotOurs) => {}
                Err(e) => last_bad = Some(e),
            },
            Ok(Ok(_)) => {}
            Ok(Err(e)) if idn_common::backoff::retry_at_once(&e) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(match last_bad {
                Some(b) => io::Error::other(format!("STUN {server}: {b}")),
                None => {
                    io::Error::new(io::ErrorKind::TimedOut, format!("STUN {server}: no answer"))
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_a_bare_binding() {
        let tx = [7u8; 12];
        let r = request(&tx);
        assert_eq!(&r[0..4], &[0, 1, 0, 0]);
        assert_eq!(&r[4..8], &[0x21, 0x12, 0xa4, 0x42]);
        assert_eq!(&r[8..], &tx);
        assert_eq!(txid_of(&r), Some(tx));
    }

    #[test]
    fn xor_mapped_addresses_decode_both_families() {
        let tx = new_txid();
        for a in ["203.0.113.7:40211", "[2001:db8::42]:3478"] {
            let a: SocketAddr = a.parse().unwrap();
            assert_eq!(parse_response(&success(&tx, a), &tx), Ok(a));
        }
    }

    /// The worked example of RFC 5769 §2.2 (IPv4 response), its attributes in full:
    /// SOFTWARE, XOR-MAPPED-ADDRESS, MESSAGE-INTEGRITY, FINGERPRINT.
    #[test]
    fn the_rfc_5769_answer_reads() {
        let hex = "0101003c2112a442b7e7a701bc34d686fa87dfae8022000b\
                   7465737420766563746f7220002000080001a147e112a643\
                   000800142b91f599fd9e90c38c7489f92af9ba53f06be7d7\
                   80280004c07d4c96";
        let b: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let tx: TxId = b[8..20].try_into().unwrap();
        assert_eq!(
            parse_response(&b, &tx),
            Ok("192.0.2.1:32853".parse().unwrap())
        );
    }

    #[test]
    fn answers_not_ours_or_odd_are_refused() {
        let tx = new_txid();
        let ok = success(&tx, "198.51.100.1:5000".parse().unwrap());
        // Another transaction.
        assert_eq!(parse_response(&ok, &new_txid()), Err(Bad::NotOurs));
        // A length that doesn't match, cut short, a wrong cookie, a QUIC-looking byte.
        let mut b = ok.clone();
        b.push(0);
        assert_eq!(parse_response(&b, &tx), Err(Bad::NotOurs));
        assert_eq!(parse_response(&ok[..ok.len() - 4], &tx), Err(Bad::NotOurs));
        let mut b = ok.clone();
        b[4] ^= 1;
        assert_eq!(parse_response(&b, &tx), Err(Bad::NotOurs));
        let mut b = ok.clone();
        b[0] |= 0x40;
        assert_eq!(parse_response(&b, &tx), Err(Bad::NotOurs));
        // An attribute running past the end.
        let mut b = ok.clone();
        b[22..24].copy_from_slice(&200u16.to_be_bytes());
        assert_eq!(parse_response(&b, &tx), Err(Bad::NoAddress));
        // No address, port 0, unspecified.
        let mut bare = request(&tx).to_vec();
        bare[0..2].copy_from_slice(&BINDING_SUCCESS.to_be_bytes());
        assert_eq!(parse_response(&bare, &tx), Err(Bad::NoAddress));
        for a in [
            "198.51.100.1:0",
            "0.0.0.0:5000",
            "224.0.0.1:5000",
            "169.254.3.4:5000",
        ] {
            let b = success(&tx, a.parse().unwrap());
            assert_eq!(parse_response(&b, &tx), Err(Bad::NoAddress), "{a}");
        }
        // An error answer says its code.
        let mut e = vec![0x01, 0x11, 0, 8];
        e.extend_from_slice(&MAGIC.to_be_bytes());
        e.extend_from_slice(&tx);
        e.extend_from_slice(&[0, 9, 0, 4, 0, 0, 4, 20]);
        assert_eq!(parse_response(&e, &tx), Err(Bad::Error(420)));
        // Too long for an answer.
        assert_eq!(txid_of(&[0u8; MAX_MESSAGE + 4]), None);
    }

    #[test]
    fn only_one_hosts_addresses_are_usable() {
        let ok = |a: &str| usable(&a.parse().unwrap());
        let out = |a: &str| outside(&a.parse().unwrap());
        for a in [
            "203.0.113.7:1",
            "10.1.2.3:1",
            "192.168.1.9:1",
            "[2001:db8::1]:1",
            "[fd00::1]:1",
        ] {
            assert!(ok(a) && out(a), "{a}");
        }
        for a in [
            "169.254.1.1:1",
            "[fe80::1]:1",
            "[febf::1]:1",
            "[::ffff:169.254.1.1]:1",
            "255.255.255.255:1",
            "[ff02::1]:1",
            "[::]:1",
            "[::ffff:0.0.0.0]:1",
        ] {
            assert!(!ok(a) && !out(a), "{a}");
        }
        // Loopback: usable (a STUN server on the same host), but not another host.
        for a in ["127.0.0.1:1", "[::1]:1", "[::ffff:127.0.0.1]:1"] {
            assert!(ok(a) && !out(a), "{a}");
        }
    }

    /// A query against a stand-in server on loopback: resent when the first is lost,
    /// strays skipped.
    #[tokio::test]
    async fn a_query_gets_its_answer() {
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = server.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let mut first = true;
            loop {
                let (n, from) = server.recv_from(&mut buf).await.unwrap();
                let Some(tx) = txid_of(&buf[..n]) else {
                    continue;
                };
                if first {
                    first = false; // lost
                    continue;
                }
                // A stray first (another transaction), then the answer.
                let _ = server.send_to(&success(&new_txid(), from), from).await;
                let _ = server.send_to(&success(&tx, from), from).await;
            }
        });
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let me = sock.local_addr().unwrap();
        let got = query(&sock, at, Duration::from_secs(3)).await.unwrap();
        assert_eq!(got, me);
        // Nobody there: a timeout, said.
        let dead = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let to = dead.local_addr().unwrap();
        drop(dead);
        let e = query(&sock, to, Duration::from_millis(300)).await;
        assert!(e.is_err());
    }
}
