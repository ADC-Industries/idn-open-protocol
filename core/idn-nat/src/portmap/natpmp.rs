//! NAT-PMP (RFC 6886): the router's outside address (opcode 0) and a UDP mapping
//! (opcode 1), version 0, to the router's port 5351. Answers are taken only from the
//! router (the socket is connected), only of the opcode asked, and only for the internal
//! port asked.

use super::{RESEND, ROUTER_WITHIN, exchange};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

const VERSION: u8 = 0;
const OP_ADDRESS: u8 = 0;
const OP_MAP_UDP: u8 = 1;
/// An answer's opcode is the request's plus this.
const ANSWER: u8 = 128;

/// What the router granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Granted {
    pub external: SocketAddrV4,
    pub lease: Duration,
}

/// A result code's meaning (RFC 6886 §3.5).
pub fn result_text(code: u16) -> String {
    match code {
        1 => "unsupported version".into(),
        2 => "refused (port mapping is turned off on the router)".into(),
        3 => "network failure (the router has no outside address yet)".into(),
        4 => "out of resources (no ports left)".into(),
        5 => "unsupported opcode".into(),
        c => format!("result code {c}"),
    }
}

/// The request for the router's outside address.
pub fn address_request() -> [u8; 2] {
    [VERSION, OP_ADDRESS]
}

/// A UDP mapping request: the internal port, the outside port suggested, the lease
/// (zero, with suggested port zero: delete).
pub fn map_request(internal: u16, suggest: u16, lease: Duration) -> [u8; 12] {
    let mut b = [0u8; 12];
    b[0] = VERSION;
    b[1] = OP_MAP_UDP;
    b[4..6].copy_from_slice(&internal.to_be_bytes());
    b[6..8].copy_from_slice(&suggest.to_be_bytes());
    let secs = u32::try_from(lease.as_secs()).unwrap_or(u32::MAX);
    b[8..12].copy_from_slice(&secs.to_be_bytes());
    b
}

/// An answer that isn't to this request: `None` (read on). One that is: its result.
pub fn parse_address(b: &[u8]) -> Option<Result<Ipv4Addr, String>> {
    if b.len() < 4 || b[0] != VERSION || b[1] != ANSWER + OP_ADDRESS {
        return None;
    }
    let code = u16::from_be_bytes([b[2], b[3]]);
    if code != 0 {
        return Some(Err(result_text(code)));
    }
    if b.len() < 12 {
        return Some(Err("a short answer".into()));
    }
    Some(Ok(Ipv4Addr::new(b[8], b[9], b[10], b[11])))
}

/// The router's answer to a mapping request for `internal`: `None` when it isn't one
/// (read on); else the outside port and lease, or the router's refusal.
pub fn parse_map(b: &[u8], internal: u16) -> Option<Result<(u16, Duration), String>> {
    if b.len() < 4 || b[0] != VERSION || b[1] != ANSWER + OP_MAP_UDP {
        return None;
    }
    let code = u16::from_be_bytes([b[2], b[3]]);
    if code != 0 {
        return Some(Err(result_text(code)));
    }
    if b.len() < 16 || u16::from_be_bytes([b[8], b[9]]) != internal {
        return None;
    }
    let port = u16::from_be_bytes([b[10], b[11]]);
    let lease = u32::from_be_bytes([b[12], b[13], b[14], b[15]]);
    Some(Ok((port, Duration::from_secs(lease.into()))))
}

/// [`map_at`] for a mapping not held yet: the outside address asked first, so that a
/// router without one (no internet yet) is left with no mapping nobody knows of, open
/// until its lease ends.
pub async fn map_first_at(
    server: SocketAddr,
    bind: SocketAddr,
    internal: u16,
    suggest: u16,
    lease: Duration,
) -> io::Result<Granted> {
    let ip = outside_at(server, bind).await?;
    let (port, lease) = grant_at(server, bind, internal, suggest, lease).await?;
    Ok(Granted {
        external: SocketAddrV4::new(ip, port),
        lease,
    })
}

/// Maps `internal` (the outside port `suggest` asked for) for `lease` at `server`, from a
/// socket bound to `bind`, and asks the outside address; a zero lease deletes the mapping
/// (the outside address not asked then). A renewal: the lease is renewed even when the
/// outside address can't be had now.
pub async fn map_at(
    server: SocketAddr,
    bind: SocketAddr,
    internal: u16,
    suggest: u16,
    lease: Duration,
) -> io::Result<Granted> {
    let (port, granted) = grant_at(server, bind, internal, suggest, lease).await?;
    if lease.is_zero() {
        return Ok(Granted {
            external: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
            lease: Duration::ZERO,
        });
    }
    let ip = outside_at(server, bind).await?;
    Ok(Granted {
        external: SocketAddrV4::new(ip, port),
        lease: granted,
    })
}

/// The mapping asked: the outside port and the lease granted.
async fn grant_at(
    server: SocketAddr,
    bind: SocketAddr,
    internal: u16,
    suggest: u16,
    lease: Duration,
) -> io::Result<(u16, Duration)> {
    let req = map_request(internal, suggest, lease);
    let (port, granted) = exchange(bind, server, &req, &RESEND, ROUTER_WITHIN, |b| {
        parse_map(b, internal)
    })
    .await
    .map_err(no_router)?
    .map_err(io::Error::other)?;
    if port == 0 && !lease.is_zero() {
        return Err(io::Error::other("the router mapped no port"));
    }
    Ok((port, granted))
}

/// The router's outside address asked.
async fn outside_at(server: SocketAddr, bind: SocketAddr) -> io::Result<Ipv4Addr> {
    exchange(
        bind,
        server,
        &address_request(),
        &RESEND,
        ROUTER_WITHIN,
        parse_address,
    )
    .await
    .map_err(no_router)?
    .map_err(|e| io::Error::other(format!("the outside address: {e}")))
}

fn no_router(e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::ConnectionRefused {
        io::Error::new(e.kind(), "the router doesn't answer on port 5351")
    } else {
        e
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_as_the_rfc_draws_them() {
        assert_eq!(address_request(), [0, 0]);
        assert_eq!(
            map_request(29206, 29206, Duration::from_secs(7200)),
            [0, 1, 0, 0, 0x72, 0x16, 0x72, 0x16, 0, 0, 0x1c, 0x20]
        );
        // Delete: lease and suggested port zero.
        assert_eq!(
            map_request(29206, 0, Duration::ZERO),
            [0, 1, 0, 0, 0x72, 0x16, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn answers_are_checked() {
        // The outside address: 203.0.113.7, epoch 1000.
        let a = [0, 128, 0, 0, 0, 0, 0x03, 0xe8, 203, 0, 113, 7];
        assert_eq!(parse_address(&a), Some(Ok(Ipv4Addr::new(203, 0, 113, 7))));
        // A mapping: internal 29206 to outside 40000 for 3600 s.
        let m = [
            0, 129, 0, 0, 0, 0, 0x03, 0xe8, 0x72, 0x16, 0x9c, 0x40, 0, 0, 0x0e, 0x10,
        ];
        assert_eq!(
            parse_map(&m, 29206),
            Some(Ok((40000, Duration::from_secs(3600))))
        );
        // Another port's answer, a short one, the wrong opcode or version: not ours.
        assert_eq!(parse_map(&m, 29207), None);
        assert_eq!(parse_map(&m[..12], 29206), None);
        assert_eq!(parse_map(&a, 29206), None);
        let mut v1 = m;
        v1[0] = 1;
        assert_eq!(parse_map(&v1, 29206), None);
        assert_eq!(parse_map(&[], 29206), None);
        // Refusals named.
        let refused = [0, 129, 0, 2, 0, 0, 0, 0];
        let e = parse_map(&refused, 29206).unwrap().unwrap_err();
        assert!(e.contains("refused"), "{e}");
        let no_wan = [0, 128, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(
            parse_address(&no_wan)
                .unwrap()
                .unwrap_err()
                .contains("network")
        );
        assert!(result_text(77).contains("77"));
    }

    /// A router that would map the port but has no outside address: the first mapping
    /// fails and leaves nothing mapped there; a renewal is renewed all the same.
    #[tokio::test]
    async fn no_outside_address_leaves_no_mapping() {
        let router = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = router.local_addr().unwrap();
        let maps = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let asked = maps.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 64];
            loop {
                let Ok((n, from)) = router.recv_from(&mut buf).await else {
                    return;
                };
                let r = &buf[..n];
                let answer: Vec<u8> = if n == 12 {
                    asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let mut a = vec![0, 129, 0, 0, 0, 0, 0, 1];
                    a.extend_from_slice(&r[4..12]);
                    a
                } else {
                    vec![0, 128, 0, 3, 0, 0, 0, 1, 0, 0, 0, 0]
                };
                let _ = router.send_to(&answer, from).await;
            }
        });
        let bind = "127.0.0.1:0".parse().unwrap();
        let lease = Duration::from_secs(7200);
        let e = map_first_at(at, bind, 29206, 29206, lease)
            .await
            .unwrap_err();
        assert!(e.to_string().contains("the outside address"), "{e}");
        assert_eq!(maps.load(std::sync::atomic::Ordering::Relaxed), 0);
        assert!(map_at(at, bind, 29206, 29206, lease).await.is_err());
        assert!(maps.load(std::sync::atomic::Ordering::Relaxed) > 0);
    }

    /// A stand-in NAT-PMP router on loopback: a mapping and the outside address asked,
    /// the first request dropped (the client sends again).
    #[tokio::test]
    async fn a_mapping_from_a_stand_in_router() {
        let router = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = router.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 64];
            let mut dropped = false;
            loop {
                let Ok((n, from)) = router.recv_from(&mut buf).await else {
                    return;
                };
                let r = &buf[..n];
                if !dropped {
                    dropped = true;
                    continue;
                }
                let answer: Vec<u8> = match (r.first(), r.get(1)) {
                    (Some(0), Some(0)) => vec![0, 128, 0, 0, 0, 0, 0, 1, 203, 0, 113, 7],
                    (Some(0), Some(1)) if n == 12 => {
                        let mut a = vec![0, 129, 0, 0, 0, 0, 0, 1];
                        a.extend_from_slice(&r[4..6]);
                        a.extend_from_slice(&40000u16.to_be_bytes());
                        a.extend_from_slice(&r[8..12]);
                        a
                    }
                    _ => continue,
                };
                let _ = router.send_to(&answer, from).await;
            }
        });
        let g = map_at(
            at,
            "127.0.0.1:0".parse().unwrap(),
            29206,
            29206,
            Duration::from_secs(7200),
        )
        .await
        .unwrap();
        assert_eq!(g.external, "203.0.113.7:40000".parse().unwrap());
        assert_eq!(g.lease, Duration::from_secs(7200));
        let first = map_first_at(
            at,
            "127.0.0.1:0".parse().unwrap(),
            29206,
            29206,
            Duration::from_secs(7200),
        );
        assert_eq!(first.await.unwrap(), g);
        // Nothing listening: refused or timed out, within the bound.
        let gone = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let silent = gone.local_addr().unwrap();
        drop(gone);
        let t = std::time::Instant::now();
        let e = map_at(
            silent,
            "127.0.0.1:0".parse().unwrap(),
            29206,
            29206,
            Duration::from_secs(7200),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                e.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::TimedOut
            ),
            "{e}"
        );
        assert!(t.elapsed() < Duration::from_secs(4));
    }
}
