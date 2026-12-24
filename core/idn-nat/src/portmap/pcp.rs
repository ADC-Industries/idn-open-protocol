//! PCP (RFC 6887): a MAP request for one UDP port, version 2, to the router's port
//! 5351. An answer is taken only from the router (the socket is connected), only a MAP
//! answer with the request's nonce, protocol and internal port, at most 1100 bytes, a
//! multiple of 4. A router that speaks only NAT-PMP answers version 0 "unsupported
//! version": told apart, so NAT-PMP is asked next.

use super::{RESEND, ROUTER_WITHIN, exchange};
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

const VERSION: u8 = 2;
const OP_MAP: u8 = 1;
/// The response bit of the opcode byte.
const RESPONSE: u8 = 0x80;
const UDP: u8 = 17;
const HEADER: usize = 24;
const MAP_DATA: usize = 36;
/// The longest PCP message.
const MAX: usize = 1100;

/// What the router granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Granted {
    pub external: SocketAddrV4,
    pub lease: Duration,
}

/// Why no mapping.
#[derive(Debug)]
pub enum Failure {
    /// The router answered NAT-PMP's "unsupported version": ask NAT-PMP.
    OldVersion,
    /// The router answered PCP and said no.
    Refused(String),
    /// Nothing listens at 5351 (ICMP "port unreachable").
    Unreachable(String),
    /// The router made the mapping but gave no outside address or port for it (no internet
    /// yet): it stays at the router until deleted or its lease ends.
    NoAddress,
    /// No answer, or something else went wrong.
    Other(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::OldVersion => f.write_str("the router speaks only NAT-PMP"),
            Failure::NoAddress => f.write_str("the router mapped no address"),
            Failure::Refused(s) | Failure::Unreachable(s) | Failure::Other(s) => f.write_str(s),
        }
    }
}

/// A result code's meaning (RFC 6887 §7.4).
pub fn result_text(code: u8) -> String {
    match code {
        1 => "unsupported version".into(),
        2 => "not authorized (port mapping is turned off on the router)".into(),
        3 => "malformed request".into(),
        4 => "unsupported opcode".into(),
        5 => "unsupported option".into(),
        6 => "malformed option".into(),
        7 => "network failure (the router has no outside address yet)".into(),
        8 => "no resources".into(),
        9 => "unsupported protocol".into(),
        10 => "over this host's quota of mappings".into(),
        11 => "cannot provide the outside port asked for".into(),
        12 => "address mismatch (a NAT between this host and the router)".into(),
        13 => "excessive remote peers".into(),
        c => format!("result code {c}"),
    }
}

/// A MAP request: this host's address `client` (as the packet's source must be), the
/// nonce, the internal port, the outside port suggested, the lease (zero: delete).
pub fn map_request(
    client: Ipv4Addr,
    nonce: &[u8; 12],
    internal: u16,
    suggest: u16,
    lease: Duration,
) -> [u8; HEADER + MAP_DATA] {
    let mut b = [0u8; HEADER + MAP_DATA];
    b[0] = VERSION;
    b[1] = OP_MAP;
    let secs = u32::try_from(lease.as_secs()).unwrap_or(u32::MAX);
    b[4..8].copy_from_slice(&secs.to_be_bytes());
    b[8..24].copy_from_slice(&client.to_ipv6_mapped().octets());
    let d = &mut b[HEADER..];
    d[0..12].copy_from_slice(nonce);
    d[12] = UDP;
    d[16..18].copy_from_slice(&internal.to_be_bytes());
    d[18..20].copy_from_slice(&suggest.to_be_bytes());
    // No outside address preferred: the IPv4 "any" in its mapped form (§11.1).
    d[20..36].copy_from_slice(&Ipv4Addr::UNSPECIFIED.to_ipv6_mapped().octets());
    b
}

/// The router's answer to a MAP request (`nonce`, `internal`): `None` when it isn't one
/// (read on); else what was granted, or why not.
pub fn parse_map(b: &[u8], nonce: &[u8; 12], internal: u16) -> Option<Result<Granted, Failure>> {
    // NAT-PMP's answer to a version it doesn't know: version 0, result 1 (RFC 6887 §9).
    if b.len() >= 4 && b[0] == 0 && b[1] & RESPONSE != 0 {
        return (u16::from_be_bytes([b[2], b[3]]) == 1).then_some(Err(Failure::OldVersion));
    }
    if b.len() < HEADER || b.len() > MAX || !b.len().is_multiple_of(4) || b[1] != RESPONSE | OP_MAP
    {
        return None;
    }
    let code = b[3];
    if b[0] != VERSION {
        // A PCP server of another version says so, with the result "unsupported version".
        return (code == 1).then(|| Err(Failure::Refused(format!("PCP version {}", b[0]))));
    }
    let lease = Duration::from_secs(u32::from_be_bytes([b[4], b[5], b[6], b[7]]).into());
    if b.len() < HEADER + MAP_DATA {
        // A short error answer has no opcode data to match: taken as it is.
        return (code != 0).then(|| Err(Failure::Refused(result_text(code))));
    }
    let d = &b[HEADER..HEADER + MAP_DATA];
    if d[0..12] != nonce[..] || d[12] != UDP || u16::from_be_bytes([d[16], d[17]]) != internal {
        return None;
    }
    if code != 0 {
        return Some(Err(Failure::Refused(result_text(code))));
    }
    let port = u16::from_be_bytes([d[18], d[19]]);
    let mut ip = [0u8; 16];
    ip.copy_from_slice(&d[20..36]);
    let Some(v4) = Ipv6Addr::from(ip).to_ipv4_mapped() else {
        return Some(Err(Failure::Other(
            "the router gave an IPv6 outside address for an IPv4 mapping".into(),
        )));
    };
    Some(Ok(Granted {
        external: SocketAddrV4::new(v4, port),
        lease,
    }))
}

/// Maps `internal` (the outside port `suggest` asked for) for `lease` at `server`, from a
/// socket bound to `bind` (whose address is `client`); a zero lease deletes it.
pub async fn map_at(
    server: SocketAddr,
    bind: SocketAddr,
    client: Ipv4Addr,
    internal: u16,
    suggest: u16,
    lease: Duration,
    nonce: &[u8; 12],
) -> Result<Granted, Failure> {
    let req = map_request(client, nonce, internal, suggest, lease);
    let r = exchange(bind, server, &req, &RESEND, ROUTER_WITHIN, |b| {
        parse_map(b, nonce, internal)
    })
    .await;
    let g = match r {
        Ok(r) => r?,
        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            return Err(Failure::Unreachable(
                "the router doesn't answer on port 5351".into(),
            ));
        }
        Err(e) => return Err(Failure::Other(e.to_string())),
    };
    if !lease.is_zero() && (g.external.port() == 0 || g.external.ip().is_unspecified()) {
        return Err(Failure::NoAddress);
    }
    Ok(g)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: [u8; 12] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];

    /// A MAP answer as a router builds it.
    fn answer(code: u8, nonce: &[u8; 12], internal: u16, ext: SocketAddrV4, lease: u32) -> Vec<u8> {
        let mut b = vec![0u8; HEADER + MAP_DATA];
        b[0] = VERSION;
        b[1] = RESPONSE | OP_MAP;
        b[3] = code;
        b[4..8].copy_from_slice(&lease.to_be_bytes());
        b[8..12].copy_from_slice(&1234u32.to_be_bytes());
        let d = &mut b[HEADER..];
        d[0..12].copy_from_slice(nonce);
        d[12] = UDP;
        d[16..18].copy_from_slice(&internal.to_be_bytes());
        d[18..20].copy_from_slice(&ext.port().to_be_bytes());
        d[20..36].copy_from_slice(&ext.ip().to_ipv6_mapped().octets());
        b
    }

    #[test]
    fn the_request_is_as_the_rfc_draws_it() {
        let r = map_request(
            Ipv4Addr::new(192, 168, 1, 10),
            &NONCE,
            29206,
            29206,
            Duration::from_secs(7200),
        );
        assert_eq!(r.len(), 60);
        assert_eq!(&r[0..4], &[2, 1, 0, 0]);
        assert_eq!(&r[4..8], &7200u32.to_be_bytes());
        assert_eq!(
            &r[8..24],
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 192, 168, 1, 10]
        );
        assert_eq!(&r[24..36], &NONCE);
        assert_eq!(&r[36..40], &[17, 0, 0, 0]);
        assert_eq!(&r[40..44], &[0x72, 0x16, 0x72, 0x16]);
        assert_eq!(
            &r[44..60],
            &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0, 0, 0]
        );
    }

    #[test]
    fn answers_are_checked() {
        let ext: SocketAddrV4 = "203.0.113.7:40000".parse().unwrap();
        let ok = answer(0, &NONCE, 29206, ext, 3600);
        let g = parse_map(&ok, &NONCE, 29206).unwrap().unwrap();
        assert_eq!(g.external, ext);
        assert_eq!(g.lease, Duration::from_secs(3600));
        // Another nonce, port or protocol; a request echoed; odd lengths: not ours.
        assert!(parse_map(&ok, &[0; 12], 29206).is_none());
        assert!(parse_map(&ok, &NONCE, 29207).is_none());
        let mut tcp = ok.clone();
        tcp[HEADER + 12] = 6;
        assert!(parse_map(&tcp, &NONCE, 29206).is_none());
        let req = map_request(
            Ipv4Addr::new(192, 168, 1, 10),
            &NONCE,
            29206,
            29206,
            LEASE_1H,
        );
        assert!(parse_map(&req, &NONCE, 29206).is_none());
        assert!(parse_map(&ok[..58], &NONCE, 29206).is_none());
        assert!(parse_map(&[0u8; 1104], &NONCE, 29206).is_none());
        assert!(parse_map(&[], &NONCE, 29206).is_none());
        // Refusals named.
        let no = answer(2, &NONCE, 29206, ext, 0);
        match parse_map(&no, &NONCE, 29206) {
            Some(Err(Failure::Refused(e))) => assert!(e.contains("not authorized"), "{e}"),
            other => panic!("{other:?}"),
        }
        // A short error answer (header only).
        let mut short = vec![0u8; HEADER];
        short[0] = 2;
        short[1] = RESPONSE | OP_MAP;
        short[3] = 3;
        assert!(matches!(
            parse_map(&short, &NONCE, 29206),
            Some(Err(Failure::Refused(_)))
        ));
        // NAT-PMP's "unsupported version" to PCP's request.
        let natpmp = [0u8, 129, 0, 1, 0, 0, 0, 0];
        assert!(matches!(
            parse_map(&natpmp, &NONCE, 29206),
            Some(Err(Failure::OldVersion))
        ));
        // An IPv6 outside address on an IPv4 mapping.
        let mut v6 = ok.clone();
        v6[HEADER + 20..HEADER + 36]
            .copy_from_slice(&"2001:db8::7".parse::<Ipv6Addr>().unwrap().octets());
        assert!(matches!(
            parse_map(&v6, &NONCE, 29206),
            Some(Err(Failure::Other(_)))
        ));
    }

    const LEASE_1H: Duration = Duration::from_secs(3600);

    /// A stand-in PCP router on loopback, then one that speaks only NAT-PMP.
    #[tokio::test]
    async fn a_mapping_from_a_stand_in_router() {
        let router = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = router.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 1100];
            loop {
                let Ok((n, from)) = router.recv_from(&mut buf).await else {
                    return;
                };
                if n != 60 {
                    continue;
                }
                let mut nonce = [0u8; 12];
                nonce.copy_from_slice(&buf[24..36]);
                let internal = u16::from_be_bytes([buf[40], buf[41]]);
                let lease = u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
                let a = answer(
                    0,
                    &nonce,
                    internal,
                    "203.0.113.7:40001".parse().unwrap(),
                    lease,
                );
                let _ = router.send_to(&a, from).await;
            }
        });
        let lo = Ipv4Addr::LOCALHOST;
        let g = map_at(
            at,
            "127.0.0.1:0".parse().unwrap(),
            lo,
            29206,
            29206,
            LEASE_1H,
            &NONCE,
        )
        .await
        .unwrap();
        assert_eq!(g.external, "203.0.113.7:40001".parse().unwrap());
        assert_eq!(g.lease, LEASE_1H);

        let old = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let old_at = old.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 1100];
            loop {
                let Ok((_, from)) = old.recv_from(&mut buf).await else {
                    return;
                };
                let _ = old.send_to(&[0, 129, 0, 1, 0, 0, 0, 0], from).await;
            }
        });
        let r = map_at(
            old_at,
            "127.0.0.1:0".parse().unwrap(),
            lo,
            29206,
            29206,
            LEASE_1H,
            &NONCE,
        )
        .await;
        assert!(matches!(r, Err(Failure::OldVersion)), "{r:?}");
    }
}
