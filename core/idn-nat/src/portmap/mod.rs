//! Asking the router to forward a UDP port to this host: PCP (RFC 6887) first, then
//! NAT-PMP (RFC 6886, the same port 5351; a NAT-PMP router answers PCP's version 2 with
//! "unsupported version"), then UPnP IGD (SSDP, the device description, SOAP). What it
//! learns, the router's outside address and the port it forwards, the caller offers to
//! peers as an administrator's forwarded address would be (the Site Manager's link: idn-link.md §L.4.4).
//!
//! Only one UDP port, only to this host's own LAN address, only IPv4 (a forward is a
//! NAT's matter; IPv6 needs a firewall pinhole instead, not asked for). Everything is
//! bounded in time and size, and every answer is checked against what was asked: a router
//! (or another device on the LAN) that answers oddly can at worst make the caller offer
//! an address the port can't be reached at, so a caller keeps a way that works without
//! it.

pub mod natpmp;
pub mod pcp;
pub mod upnp;

mod http;

use serde::Serialize;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

/// The port PCP and NAT-PMP servers listen on.
pub const SERVER_PORT: u16 = 5351;
/// The lease asked for when nothing else is set: 2 hours, renewed at half.
pub const LEASE: Duration = Duration::from_secs(7200);
/// Renewed no sooner than this after a mapping (a router granting a very short lease
/// mustn't be asked every second), unless the lease would run out first.
pub const RENEW_MIN: Duration = Duration::from_secs(5);
/// A renewal comes at least this long before the lease runs out.
pub const RENEW_MARGIN: Duration = Duration::from_secs(5);
/// The soonest a renewal comes, whatever the lease (one shorter than the margin).
const RENEW_FLOOR: Duration = Duration::from_secs(1);

/// What the router granted, by PCP or NAT-PMP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Granted {
    pub external: SocketAddrV4,
    pub lease: Duration,
}

/// How a mapping was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Via {
    #[serde(rename = "pcp")]
    Pcp,
    #[serde(rename = "nat-pmp")]
    NatPmp,
    #[serde(rename = "upnp")]
    Upnp,
}

impl Via {
    pub fn name(self) -> &'static str {
        match self {
            Via::Pcp => "PCP",
            Via::NatPmp => "NAT-PMP",
            Via::Upnp => "UPnP IGD",
        }
    }
}

/// What to map.
#[derive(Debug, Clone)]
pub struct Want {
    /// The socket's own IPv4 address ([`ipv4_to_map`]); `None`: it listens on every
    /// address, and the one the router is reached from is mapped.
    pub local_ip: Option<Ipv4Addr>,
    /// The UDP port (also the outside port asked for). Must be set.
    pub port: u16,
    /// The lease asked for.
    pub lease: Duration,
    /// The router's address, when the caller knows it; else the default route's (found on
    /// Linux only; elsewhere only UPnP IGD, which needs no address, is asked).
    pub gateway: Option<Ipv4Addr>,
    /// The name the mapping goes by in the router's list (UPnP IGD shows it).
    pub description: String,
}

impl Default for Want {
    /// Every address, no port yet, a 2-hour lease, the default route's router.
    fn default() -> Want {
        Want {
            local_ip: None,
            port: 0,
            lease: LEASE,
            gateway: None,
            description: "IDN".to_owned(),
        }
    }
}

/// A mapping the router made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    pub via: Via,
    /// Where peers reach the port: the router's outside address and the port it forwards.
    pub external: SocketAddrV4,
    /// This host's LAN address and the port.
    pub internal: SocketAddrV4,
    /// The lease granted; zero: until deleted (a UPnP router that grants no other).
    pub lease: Duration,
    /// What renewing and deleting it needs.
    detail: Detail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Detail {
    /// The PCP server and the mapping's nonce (a renewal or delete must give the same).
    Pcp {
        server: Ipv4Addr,
        nonce: [u8; 12],
    },
    NatPmp {
        server: Ipv4Addr,
    },
    Upnp(upnp::Service),
}

impl Mapping {
    /// When to renew: [`renew_at`] of the lease; a lease with no end is checked again at
    /// half the usual lease (the router may have restarted, or its outside address
    /// changed).
    pub fn renew_in(&self) -> Duration {
        renew_at(if self.lease.is_zero() {
            LEASE
        } else {
            self.lease
        })
    }

    /// Whether `other` is this same forward on the router (the same way, the same server
    /// or service, the same outside address), so deleting one deletes the other.
    fn same_forward(&self, other: &Mapping) -> bool {
        self.external == other.external
            || (self.via == other.via
                && self.external.port() == other.external.port()
                && match (&self.detail, &other.detail) {
                    (Detail::Pcp { server: a, .. }, Detail::Pcp { server: b, .. })
                    | (Detail::NatPmp { server: a }, Detail::NatPmp { server: b }) => a == b,
                    (Detail::Upnp(a), Detail::Upnp(b)) => a.device == b.device,
                    _ => false,
                })
    }

    /// Whether deleting this mapping deletes `other` too: PCP and NAT-PMP delete by this
    /// host's address and inside port on the router (PCP's nonce, kept for a fresh ask,
    /// aside), never by the outside port, and a router keeps one table for both.
    fn unmap_takes(&self, other: &Mapping) -> bool {
        let router = |m: &Mapping| match m.detail {
            Detail::Pcp { server, .. } | Detail::NatPmp { server } => Some(server),
            Detail::Upnp(_) => None,
        };
        self.internal == other.internal && router(self).is_some() && router(self) == router(other)
    }
}

/// When a lease of `left` (granted, or what is left of one) is renewed: at half, no sooner
/// than [`RENEW_MIN`], but always [`RENEW_MARGIN`] before it runs out (a lease too short
/// for that: after [`RENEW_FLOOR`]).
pub fn renew_at(left: Duration) -> Duration {
    (left / 2)
        .max(RENEW_MIN)
        .min(left.saturating_sub(RENEW_MARGIN))
        .max(RENEW_FLOOR)
}

/// Maps the port: renews `held` the way it was made first, then asks afresh, PCP,
/// NAT-PMP, then UPnP IGD. The error says what each said.
pub async fn map(want: &Want, held: Option<&Mapping>) -> io::Result<Mapping> {
    let mut said = Vec::new();
    if let Some(h) = held {
        match renew(want, h).await {
            Ok(m) => return Ok(m),
            Err(e) => said.push(format!("renewing by {}: {e}", h.via.name())),
        }
    }
    let m = map_afresh(want, held, &mut said).await;
    // The held one not renewed but another made (another way, or another device): the
    // held one deleted, best effort, rather than left (a UPnP forward may have no end).
    // Not when that delete would take the new one with it: the same router's PCP or
    // NAT-PMP granting another outside port.
    if let (Ok(m), Some(h)) = (&m, held)
        && !h.same_forward(m)
        && !h.unmap_takes(m)
    {
        let _ = tokio::time::timeout(UNMAP_HELD_WITHIN, unmap(h)).await;
    }
    m
}

/// How long deleting a forward that was replaced is waited for.
const UNMAP_HELD_WITHIN: Duration = Duration::from_secs(2);

/// [`map`]'s fresh ask, each failure's text added to `said`.
async fn map_afresh(
    want: &Want,
    held: Option<&Mapping>,
    said: &mut Vec<String>,
) -> io::Result<Mapping> {
    let gateway = want.gateway.or_else(default_gateway);
    match gateway {
        Some(gw) => match pcp_or_natpmp(want, gw, held).await {
            Ok(m) => return Ok(m),
            Err(e) => said.push(e.to_string()),
        },
        None => said.push(format!("PCP and NAT-PMP: {}", NO_GATEWAY)),
    }
    match upnp::map(want, gateway, held).await {
        Ok(m) => return Ok(m),
        Err(e) => said.push(format!("UPnP IGD: {e}")),
    }
    Err(io::Error::other(format!(
        "the router didn't map UDP port {} ({})",
        want.port,
        said.join("; ")
    )))
}

/// Why PCP and NAT-PMP weren't tried without a router's address.
#[cfg(target_os = "linux")]
const NO_GATEWAY: &str = "no default route";
#[cfg(not(target_os = "linux"))]
const NO_GATEWAY: &str = "the router's address isn't found on this system, and none was given";

/// PCP, and NAT-PMP when the router says it speaks only that (or PCP fails otherwise:
/// some routers drop a version they don't know rather than answer).
async fn pcp_or_natpmp(want: &Want, gw: Ipv4Addr, held: Option<&Mapping>) -> io::Result<Mapping> {
    let internal_ip = internal_ip(want, gw)?;
    let server = SocketAddr::from((gw, SERVER_PORT));
    let bind = SocketAddr::from((internal_ip, 0));
    let nonce = match held.map(|h| &h.detail) {
        Some(Detail::Pcp { nonce, .. }) => *nonce,
        _ => idn_open_protocol::random::secure_random(),
    };
    let suggest = held.map_or(want.port, |h| h.external.port());
    let pcp_err = match pcp::map_at(
        server,
        bind,
        internal_ip,
        want.port,
        suggest,
        want.lease,
        &nonce,
    )
    .await
    {
        Ok(g) => {
            return Ok(Mapping {
                via: Via::Pcp,
                external: g.external,
                internal: SocketAddrV4::new(internal_ip, want.port),
                lease: g.lease,
                detail: Detail::Pcp { server: gw, nonce },
            });
        }
        Err(pcp::Failure::Refused(e)) => return Err(io::Error::other(format!("PCP: {e}"))),
        // Nothing at 5351 at all (an ICMP "port unreachable"): NAT-PMP isn't there either.
        Err(pcp::Failure::Unreachable(e)) => {
            return Err(io::Error::other(format!("PCP and NAT-PMP: {e}")));
        }
        Err(pcp::Failure::OldVersion) => None,
        Err(e @ pcp::Failure::NoAddress) => {
            // Not left at the router with nobody knowing of it (one held before stays: it
            // may work again before its lease ends).
            if held.is_none() {
                let gone = Duration::ZERO;
                let _ = pcp::map_at(server, bind, internal_ip, want.port, 0, gone, &nonce).await;
            }
            Some(e.to_string())
        }
        Err(pcp::Failure::Other(e)) => Some(e),
    };
    let r = match held {
        None => natpmp::map_first_at(server, bind, want.port, suggest, want.lease).await,
        Some(_) => natpmp::map_at(server, bind, want.port, suggest, want.lease).await,
    };
    match r {
        Ok(g) => Ok(Mapping {
            via: Via::NatPmp,
            external: g.external,
            internal: SocketAddrV4::new(internal_ip, want.port),
            lease: g.lease,
            detail: Detail::NatPmp { server: gw },
        }),
        Err(e) => Err(io::Error::other(match pcp_err {
            Some(p) => format!("PCP: {p}; NAT-PMP: {e}"),
            None => format!("NAT-PMP: {e}"),
        })),
    }
}

/// Renews a mapping the way it was made (the same server, nonce, outside port).
async fn renew(want: &Want, h: &Mapping) -> io::Result<Mapping> {
    let internal_ip = *h.internal.ip();
    let bind = SocketAddr::from((internal_ip, 0));
    match &h.detail {
        Detail::Pcp { server, nonce } => {
            let at = SocketAddr::from((*server, SERVER_PORT));
            let g = pcp::map_at(
                at,
                bind,
                internal_ip,
                want.port,
                h.external.port(),
                want.lease,
                nonce,
            )
            .await
            .map_err(|e| io::Error::other(e.to_string()))?;
            Ok(Mapping {
                external: g.external,
                lease: g.lease,
                ..h.clone()
            })
        }
        Detail::NatPmp { server } => {
            let at = SocketAddr::from((*server, SERVER_PORT));
            let g = natpmp::map_at(at, bind, want.port, h.external.port(), want.lease).await?;
            Ok(Mapping {
                external: g.external,
                lease: g.lease,
                ..h.clone()
            })
        }
        Detail::Upnp(s) => upnp::renew(s, want, h).await,
    }
}

/// Deletes a mapping (on a clean stop, or when port mapping is turned off).
pub async fn unmap(m: &Mapping) -> io::Result<()> {
    let internal_ip = *m.internal.ip();
    let bind = SocketAddr::from((internal_ip, 0));
    match &m.detail {
        Detail::Pcp { server, nonce } => {
            let at = SocketAddr::from((*server, SERVER_PORT));
            pcp::map_at(
                at,
                bind,
                internal_ip,
                m.internal.port(),
                0,
                Duration::ZERO,
                nonce,
            )
            .await
            .map(|_| ())
            .map_err(|e| io::Error::other(format!("PCP: {e}")))
        }
        Detail::NatPmp { server } => {
            let at = SocketAddr::from((*server, SERVER_PORT));
            natpmp::map_at(at, bind, m.internal.port(), 0, Duration::ZERO)
                .await
                .map(|_| ())
                .map_err(|e| io::Error::other(format!("NAT-PMP: {e}")))
        }
        Detail::Upnp(s) => upnp::unmap(s, m.external.port()).await,
    }
}

/// This host's address towards `peer` (the router, or the UPnP device): the socket's own
/// when it has one, else the one the system's routes choose.
fn internal_ip(want: &Want, peer: Ipv4Addr) -> io::Result<Ipv4Addr> {
    if let Some(ip) = want.local_ip {
        return Ok(ip);
    }
    idn_common::net::local_v4_towards(peer)
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
        .ok_or_else(|| io::Error::other(format!("no LAN address of this host reaches {peer}")))
}

/// A socket's IPv4 address to map ([`Want::local_ip`]), from its local address: `None` for
/// one on every address (`0.0.0.0`, or `[::]`, which takes IPv4 too unless it is
/// v6-only); an error for one bound to loopback or to an IPv6 address (nothing outside
/// reaches it over IPv4).
pub fn ipv4_to_map(local: SocketAddr) -> io::Result<Option<Ipv4Addr>> {
    let ip = local.ip().to_canonical();
    if ip.is_unspecified() {
        return Ok(None);
    }
    match ip {
        IpAddr::V4(v4) if !v4.is_loopback() => Ok(Some(v4)),
        _ => Err(io::Error::other(format!(
            "the socket listens on {local}: no IPv4 LAN address for the router to forward to"
        ))),
    }
}

/// An address a router's outside may be offered as: a public IPv4 one. A private or
/// shared (`100.64/10`) one means another NAT beyond the router (the provider's), and the
/// forward reaches nobody from the internet.
pub fn public_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || o[0] == 0
        || o[0] >= 240
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0))
}

/// An address a router or UPnP device on the LAN may have: private, shared
/// (`100.64/10`) or link-local IPv4. Anything else isn't asked.
pub fn lan_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private() || ip.is_link_local() || (o[0] == 100 && (o[1] & 0xc0) == 64)
}

/// The default route's gateway (the router), where the system says: Linux's
/// `/proc/net/route` (the lowest metric of those up). `None` elsewhere.
#[cfg(target_os = "linux")]
pub fn default_gateway() -> Option<Ipv4Addr> {
    let t =
        idn_common::fsutil::read_capped(std::path::Path::new("/proc/net/route"), 1 << 20).ok()?;
    gateway_of(&String::from_utf8_lossy(&t))
}

/// Not found off Linux (the caller gives [`Want::gateway`]).
#[cfg(not(target_os = "linux"))]
pub fn default_gateway() -> Option<Ipv4Addr> {
    None
}

/// The default route's gateway from `/proc/net/route`'s text (each address printed as the
/// kernel holds it, network order read as a native number).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn gateway_of(table: &str) -> Option<Ipv4Addr> {
    const RTF_UP: u32 = 0x1;
    const RTF_GATEWAY: u32 = 0x2;
    let mut best: Option<(u32, Ipv4Addr)> = None;
    for line in table.lines().skip(1).take(4096) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 7 {
            continue;
        }
        let hex = |s: &str| u32::from_str_radix(s, 16).ok();
        let (Some(dest), Some(gw), Some(flags), Ok(metric)) =
            (hex(f[1]), hex(f[2]), hex(f[3]), f[6].parse::<u32>())
        else {
            continue;
        };
        let mask = f.get(7).and_then(|m| hex(m)).unwrap_or(0);
        if dest != 0 || mask != 0 || flags & (RTF_UP | RTF_GATEWAY) != RTF_UP | RTF_GATEWAY {
            continue;
        }
        let ip = Ipv4Addr::from(gw.to_ne_bytes());
        if ip.is_unspecified() {
            continue;
        }
        if best.is_none_or(|(m, _)| metric < m) {
            best = Some((metric, ip));
        }
    }
    best.map(|(_, ip)| ip)
}

/// A request and its answer over UDP to a router: sent at `resend` (from the start),
/// each datagram read handed to `take` until it says it is the answer (`Some`), all within
/// `within`. Datagrams from anyone but `server` never reach `take` (the socket is
/// connected). An ICMP "port unreachable" comes back as `ConnectionRefused`.
pub(crate) async fn exchange<T>(
    bind: SocketAddr,
    server: SocketAddr,
    request: &[u8],
    resend: &[Duration],
    within: Duration,
    mut take: impl FnMut(&[u8]) -> Option<T>,
) -> io::Result<T> {
    let sock = tokio::net::UdpSocket::bind(bind).await?;
    sock.connect(server).await?;
    let sock = &sock;
    let send = || async move { sock.send(request).await.map(drop) };
    let answer = async {
        let mut buf = [0u8; 1100];
        loop {
            let n = sock.recv(&mut buf).await?;
            if let Some(t) = take(&buf[..n]) {
                return io::Result::Ok(t);
            }
        }
    };
    crate::ask::ask(server, resend, within, send, answer)
        .await
        .map_err(refused_when_reset)
}

/// Windows tells an ICMP "port unreachable" as a connection reset: the same refusal as
/// elsewhere, so a router without PCP and NAT-PMP is told apart there too.
fn refused_when_reset(e: io::Error) -> io::Error {
    match e.kind() {
        io::ErrorKind::ConnectionReset => io::Error::new(io::ErrorKind::ConnectionRefused, e),
        _ => e,
    }
}

/// When a request to a PCP or NAT-PMP server goes out: at once, then doubling (RFC 6886's
/// 250 ms start), within [`ROUTER_WITHIN`] rather than the RFCs' minute: a router on the
/// LAN that hasn't answered in two seconds isn't going to.
pub(crate) const RESEND: [Duration; 4] = [
    Duration::ZERO,
    Duration::from_millis(250),
    Duration::from_millis(750),
    Duration::from_millis(1750),
];
pub(crate) const ROUTER_WITHIN: Duration = Duration::from_millis(2500);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reset_is_a_refusal() {
        let kind = |k: io::ErrorKind| refused_when_reset(k.into()).kind();
        let refused = io::ErrorKind::ConnectionRefused;
        assert_eq!(kind(io::ErrorKind::ConnectionReset), refused);
        assert_eq!(kind(refused), refused);
        assert_eq!(kind(io::ErrorKind::TimedOut), io::ErrorKind::TimedOut);
    }

    #[test]
    fn the_default_route_is_found() {
        // Two default routes (the lower metric wins), a LAN route, one down.
        let t = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                 eth0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
                 wlan0\t00000000\t0102A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
                 eth0\t0001A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
                 tun0\t00000000\t0103A8C0\t0002\t0\t0\t1\t00000000\t0\t0\t0\n";
        let gw = gateway_of(t).unwrap();
        let want = Ipv4Addr::from(0x0102A8C0u32.to_ne_bytes());
        assert_eq!(gw, want);
        if cfg!(target_endian = "little") {
            assert_eq!(gw, Ipv4Addr::new(192, 168, 2, 1));
        }
        assert_eq!(gateway_of("Iface\tDestination\n"), None);
        assert_eq!(gateway_of(""), None);
        assert_eq!(gateway_of("h\nbad line\n\u{0}\u{0}\n"), None);
    }

    #[test]
    fn only_a_public_outside_address_is_offered() {
        for ok in ["203.0.113.7", "8.8.8.8", "81.2.69.160"] {
            assert!(public_v4(ok.parse().unwrap()), "{ok}");
        }
        for bad in [
            "10.0.0.1",
            "192.168.1.1",
            "172.16.0.1",
            "100.64.0.1",
            "100.127.255.1",
            "127.0.0.1",
            "169.254.1.1",
            "0.0.0.0",
            "255.255.255.255",
            "224.0.0.1",
            "240.0.0.1",
            "192.0.0.9",
        ] {
            assert!(!public_v4(bad.parse().unwrap()), "{bad}");
        }
        assert!(lan_v4("192.168.1.1".parse().unwrap()));
        assert!(lan_v4("100.64.0.1".parse().unwrap()));
        assert!(!lan_v4("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn the_address_to_map() {
        let p = |s: &str| ipv4_to_map(s.parse().unwrap());
        assert_eq!(p("0.0.0.0:29206").unwrap(), None);
        assert_eq!(p("[::]:29206").unwrap(), None);
        assert_eq!(
            p("192.168.1.10:29206").unwrap(),
            Some(Ipv4Addr::new(192, 168, 1, 10))
        );
        assert_eq!(
            p("[::ffff:192.168.1.10]:29206").unwrap(),
            Some(Ipv4Addr::new(192, 168, 1, 10))
        );
        assert!(p("127.0.0.1:29206").is_err());
        assert!(p("[2001:db8::1]:29206").is_err());
    }

    #[test]
    fn renewal_comes_at_half_the_lease() {
        let m = Mapping {
            via: Via::NatPmp,
            external: "203.0.113.7:29206".parse().unwrap(),
            internal: "192.168.1.10:29206".parse().unwrap(),
            lease: Duration::from_secs(7200),
            detail: Detail::NatPmp {
                server: Ipv4Addr::new(192, 168, 1, 1),
            },
        };
        assert_eq!(m.renew_in(), Duration::from_secs(3600));
        let short = Mapping {
            lease: Duration::from_secs(10),
            ..m.clone()
        };
        assert_eq!(short.renew_in(), Duration::from_secs(5));
        let forever = Mapping {
            lease: Duration::ZERO,
            ..m.clone()
        };
        assert_eq!(forever.renew_in(), LEASE / 2);
        // Another way to the same outside address is the same forward; another port isn't.
        let other_way = Mapping {
            via: Via::Pcp,
            detail: Detail::Pcp {
                server: Ipv4Addr::new(192, 168, 1, 1),
                nonce: [0; 12],
            },
            ..m.clone()
        };
        assert!(m.same_forward(&other_way));
        let moved = Mapping {
            external: "203.0.113.7:50000".parse().unwrap(),
            ..other_way
        };
        assert!(!m.same_forward(&moved));
    }

    #[test]
    fn renewal_never_comes_after_the_lease() {
        let s = Duration::from_secs;
        let ms = Duration::from_millis;
        // Long leases: at half.
        assert_eq!(renew_at(s(7200)), s(3600));
        assert_eq!(renew_at(s(60)), s(30));
        assert_eq!(renew_at(s(20)), s(10));
        // Short ones: no sooner than RENEW_MIN, yet RENEW_MARGIN before the end.
        assert_eq!(renew_at(s(10)), s(5));
        assert_eq!(renew_at(s(8)), s(3));
        // Tiny ones: the floor.
        assert_eq!(renew_at(s(4)), s(1));
        assert_eq!(renew_at(ms(500)), s(1));
        assert_eq!(renew_at(Duration::ZERO), s(1));
        for secs in 11..=7200 {
            let r = renew_at(s(secs));
            assert!(
                r >= RENEW_MIN && r + RENEW_MARGIN <= s(secs),
                "{secs}: {r:?}"
            );
        }
    }

    /// A renewal the router refuses, then a fresh ask on the same router granting another
    /// outside port: the held mapping isn't deleted, since PCP deletes by the inside port
    /// and nonce, and that delete would take the new mapping with it. (A stand-in PCP
    /// router on a loopback address of its own, as the protocol's port is fixed: Linux
    /// answers on all of 127/8.)
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_fresh_mapping_on_the_same_router_is_not_deleted_with_the_held_one() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let gw = Ipv4Addr::new(127, 83, 51, 1);
        let router = tokio::net::UdpSocket::bind((gw, SERVER_PORT))
            .await
            .unwrap();
        let deletes = Arc::new(AtomicUsize::new(0));
        let seen = deletes.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 1100];
            let mut asks = 0;
            loop {
                let Ok((n, from)) = router.recv_from(&mut buf).await else {
                    return;
                };
                if n != 60 {
                    continue;
                }
                // The answer: the request with the response bit, a result, what is granted.
                let mut a = buf[..60].to_vec();
                a[1] |= 0x80;
                if a[4..8] == [0; 4] {
                    seen.fetch_add(1, Ordering::SeqCst);
                } else {
                    asks += 1;
                    // The renewal: "no resources"; the fresh ask: another outside port.
                    a[3] = if asks == 1 { 8 } else { 0 };
                    a[42..44].copy_from_slice(&40002u16.to_be_bytes());
                    let ext = Ipv4Addr::new(203, 0, 113, 7).to_ipv6_mapped().octets();
                    a[44..60].copy_from_slice(&ext);
                }
                let _ = router.send_to(&a, from).await;
            }
        });
        let want = Want {
            local_ip: Some(Ipv4Addr::LOCALHOST),
            port: 29206,
            gateway: Some(gw),
            ..Want::default()
        };
        let held = Mapping {
            via: Via::Pcp,
            external: "203.0.113.7:40001".parse().unwrap(),
            internal: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 29206),
            lease: LEASE,
            detail: Detail::Pcp {
                server: gw,
                nonce: [7; 12],
            },
        };
        let m = map(&want, Some(&held)).await.unwrap();
        assert_eq!(m.via, Via::Pcp);
        assert_eq!(m.external, "203.0.113.7:40002".parse().unwrap());
        assert_eq!(
            deletes.load(Ordering::SeqCst),
            0,
            "the new mapping was deleted"
        );
    }
}
