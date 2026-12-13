//! UPnP IGD (InternetGatewayDevice:1 and :2): the router found by SSDP (an M-SEARCH to
//! 239.255.255.250:1900), its device description read over HTTP, its WANIPConnection
//! (or WANPPPConnection) service's control URL, then SOAP: `GetExternalIPAddress`,
//! `AddAnyPortMapping` (IGD:2) or `AddPortMapping`, `DeletePortMapping`.
//!
//! Anyone on the LAN can answer an M-SEARCH, so: only an answer whose description is at
//! the answering device's own address (a literal private IPv4 address, `http://`), and
//! when the router's address is known, only the router; the control URL on that same
//! device; no redirect followed (one is an error); every HTTP request connects only to
//! that device's address (`super::http`). Descriptions over 64 KiB and SOAP answers over
//! 16 KiB are refused as they are read, and each exchange ends within 6 s in all; the XML
//! is read by a small scanner that looks only for the few elements needed (no entities
//! beyond the five predefined, no DTDs).

use super::{Detail, Mapping, Via, Want, lan_v4};
use std::fmt;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

/// The SSDP group and port.
const SSDP: (Ipv4Addr, u16) = (Ipv4Addr::new(239, 255, 255, 250), 1900);
/// What is searched for: either version of the gateway device.
const SEARCH: [&str; 2] = [
    "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
    "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
];
/// The services that map ports, most capable first.
const SERVICES: [&str; 3] = [
    "urn:schemas-upnp-org:service:WANIPConnection:2",
    "urn:schemas-upnp-org:service:WANIPConnection:1",
    "urn:schemas-upnp-org:service:WANPPPConnection:1",
];
/// How long answers to the M-SEARCH are waited for (its `MX` is 2 s), and when it is
/// sent again (UDP may lose it).
const SSDP_WAIT: Duration = Duration::from_secs(3);
const SSDP_AGAIN: Duration = Duration::from_secs(1);
/// After a failed receive, the pause before the next; this many in a row end the wait.
const SSDP_ERROR_PAUSE: Duration = Duration::from_millis(50);
const SSDP_ERRORS_MAX: u32 = 10;
/// At most this many devices' descriptions are read, and services asked.
const MAX_DEVICES: usize = 3;
const MAX_SERVICES: usize = 4;
/// Size caps: an SSDP answer, a device description, a SOAP answer.
const SSDP_MAX: usize = 2048;
const DESCRIPTION_MAX: usize = 64 << 10;
const SOAP_MAX: usize = 16 << 10;
/// Each HTTP read waited for; one whole exchange, connecting included.
const HTTP_READ: Duration = Duration::from_secs(2);
const HTTP_WITHIN: Duration = Duration::from_secs(6);
/// The longest lease IGD:2 allows (a week).
const LEASE_MAX: u64 = 604_800;
/// Outside ports tried when the router says the one asked is taken (IGD:1 has no "any
/// port"): random ones in the dynamic range.
const OTHER_PORTS: usize = 3;
/// Elements looked at in one document, at most.
const MAX_ELEMENTS: usize = 64;

/// A gateway's port-mapping service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// The device's address (every request goes to it only).
    pub device: Ipv4Addr,
    /// One of [`SERVICES`].
    pub service_type: &'static str,
    /// The control URL, `http://` on the device.
    pub control: String,
}

/// A SOAP call's failure: the device's fault (UPnP error code and text), or anything else.
#[derive(Debug)]
pub enum Soap {
    Fault(u16, String),
    Io(io::Error),
}

impl fmt::Display for Soap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Soap::Fault(c, d) if d.is_empty() => write!(f, "{} ({c})", fault_text(*c)),
            Soap::Fault(c, d) => write!(f, "{} ({c}: {d})", fault_text(*c)),
            Soap::Io(e) => write!(f, "{e}"),
        }
    }
}

impl From<Soap> for io::Error {
    fn from(s: Soap) -> io::Error {
        match s {
            Soap::Io(e) => e,
            f => io::Error::other(f.to_string()),
        }
    }
}

/// What an IGD error code means.
pub fn fault_text(code: u16) -> &'static str {
    match code {
        401 => "invalid action",
        402 => "invalid arguments",
        501 => "action failed",
        606 => "not authorized (port mapping refused by the router's settings)",
        714 => "no such mapping",
        718 => "the outside port is taken",
        724 => "the router needs the same port outside and inside",
        725 => "the router grants only leases without an end",
        726 => "the remote host must be any",
        727 => "the outside port must be any",
        728 => "no ports left",
        729 => "conflicts with another mechanism",
        _ => "refused",
    }
}

// ---------------------------------------------------------------------------------------
// Mapping

/// Finds the gateway's service and maps the port on it (the outside port asked: `held`'s,
/// else the port itself).
pub(super) async fn map(
    want: &Want,
    gateway: Option<Ipv4Addr>,
    held: Option<&Mapping>,
) -> io::Result<Mapping> {
    let found = discover(gateway).await?;
    let mut last = io::Error::other("no gateway answered");
    for (device, location) in found.into_iter().take(MAX_DEVICES) {
        match on_device(want, device, &location, held).await {
            Ok(m) => return Ok(m),
            Err(e) => last = io::Error::other(format!("{device}: {e}")),
        }
    }
    Err(last)
}

async fn on_device(
    want: &Want,
    device: Ipv4Addr,
    location: &str,
    held: Option<&Mapping>,
) -> io::Result<Mapping> {
    let (status, xml) = http(device, "GET", location, &[], None, DESCRIPTION_MAX).await?;
    if status != 200 {
        return Err(io::Error::other(format!("its description: HTTP {status}")));
    }
    let candidates = services(&xml, location, device);
    if candidates.is_empty() {
        return Err(io::Error::other("no WANIPConnection or WANPPPConnection service"));
    }
    let internal_ip = super::internal_ip(want, device)?;
    let internal = SocketAddrV4::new(internal_ip, want.port);
    let mut last = io::Error::other("no service answered");
    for s in candidates {
        // A device with several connections (one unused): the one with an outside address.
        let ip = match external_ip(&s).await {
            Ok(ip) => ip,
            Err(e) => {
                last = e;
                continue;
            }
        };
        let first = held.map_or(want.port, |h| h.external.port());
        // A service that refuses: the device's next one may not.
        let (port, lease) = match add_mapping(&s, want, internal, first, true).await {
            Ok(granted) => granted,
            Err(e) => {
                last = io::Error::other(format!("{}: {e}", short_type(s.service_type)));
                continue;
            }
        };
        return Ok(Mapping {
            via: Via::Upnp,
            external: SocketAddrV4::new(ip, port),
            internal,
            lease,
            detail: Detail::Upnp(s),
        });
    }
    Err(last)
}

/// Renews a mapping on the service that made it: the same outside port, the outside
/// address asked again. Not when this host's LAN address changed since: a renewal kept
/// forwarding to the old one (a SOAP request isn't bound to it, so nothing else noticed;
/// bug run 2026-12), and a fresh ask maps the new one.
pub(super) async fn renew(s: &Service, want: &Want, h: &Mapping) -> io::Result<Mapping> {
    let now = super::internal_ip(want, s.device)?;
    if now != *h.internal.ip() {
        return Err(io::Error::other(format!(
            "this host's LAN address is now {now}, not {}",
            h.internal.ip()
        )));
    }
    let (port, lease) = add_mapping(s, want, h.internal, h.external.port(), false).await?;
    let ip = external_ip(s).await?;
    Ok(Mapping {
        external: SocketAddrV4::new(ip, port),
        lease,
        ..h.clone()
    })
}

pub(super) async fn unmap(s: &Service, port: u16) -> io::Result<()> {
    soap(
        s,
        "DeletePortMapping",
        &[
            ("NewRemoteHost", String::new()),
            ("NewExternalPort", port.to_string()),
            ("NewProtocol", "UDP".into()),
        ],
    )
    .await
    .map(|_| ())
    .map_err(|e| io::Error::other(format!("UPnP IGD: {e}")))
}

/// The router's outside address on `s`.
async fn external_ip(s: &Service) -> io::Result<Ipv4Addr> {
    let body = soap(s, "GetExternalIPAddress", &[]).await?;
    let t = text(&body, "NewExternalIPAddress").unwrap_or_default();
    match t.trim().parse::<Ipv4Addr>() {
        Ok(ip) if !ip.is_unspecified() => Ok(ip),
        _ => Err(io::Error::other(
            "the router has no outside address on this connection",
        )),
    }
}

/// Adds the mapping (outside port `first`; when `may_move`, another if that one is taken),
/// for the lease asked, or one without an end where the router grants no other. The
/// outside port and the lease granted (zero: no end).
async fn add_mapping(
    s: &Service,
    want: &Want,
    internal: SocketAddrV4,
    first: u16,
    may_move: bool,
) -> io::Result<(u16, Duration)> {
    let mut lease = want.lease.as_secs().clamp(1, LEASE_MAX);
    if may_move && s.service_type.ends_with(":2") {
        match soap(s, "AddAnyPortMapping", &mapping_args(first, internal, lease, &want.description)).await {
            Ok(body) => {
                let port = text(&body, "NewReservedPort")
                    .and_then(|p| p.trim().parse::<u16>().ok())
                    .filter(|p| *p != 0);
                if let Some(port) = port {
                    return Ok((port, Duration::from_secs(lease)));
                }
            }
            // A lease with an end refused: none, as below.
            Err(Soap::Fault(725, _)) => lease = 0,
            // Some IGD:2 routers don't do it: the IGD:1 way.
            Err(_) => {}
        }
    }
    let mut port = first;
    let mut moved = 0;
    for _ in 0..(OTHER_PORTS + 2) {
        match soap(s, "AddPortMapping", &mapping_args(port, internal, lease, &want.description)).await {
            Ok(_) => return Ok((port, Duration::from_secs(lease))),
            Err(Soap::Fault(725, _)) if lease != 0 => lease = 0,
            Err(Soap::Fault(718, _)) if may_move && moved < OTHER_PORTS => {
                moved += 1;
                port = 49152 + idn_open_protocol::random::below(16384) as u16;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(io::Error::other("the router refused every outside port tried"))
}

fn mapping_args(
    external: u16,
    internal: SocketAddrV4,
    lease: u64,
    description: &str,
) -> Vec<(&'static str, String)> {
    vec![
        ("NewRemoteHost", String::new()),
        ("NewExternalPort", external.to_string()),
        ("NewProtocol", "UDP".into()),
        ("NewInternalPort", internal.port().to_string()),
        ("NewInternalClient", internal.ip().to_string()),
        ("NewEnabled", "1".into()),
        ("NewPortMappingDescription", description.to_owned()),
        ("NewLeaseDuration", lease.to_string()),
    ]
}

// ---------------------------------------------------------------------------------------
// SSDP

/// The M-SEARCH for `st`.
pub fn msearch(st: &str) -> String {
    format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\nST: {st}\r\n\r\n"
    )
}

/// Gateways that answered: (address, description URL); the router alone when its address
/// is known (answering at once once it has).
async fn discover(gateway: Option<Ipv4Addr>) -> io::Result<Vec<(Ipv4Addr, String)>> {
    let bind = gateway
        .and_then(idn_common::net::local_v4_towards)
        .unwrap_or(Ipv4Addr::UNSPECIFIED);
    let sock = tokio::net::UdpSocket::bind((bind, 0)).await?;
    // Two hops, as UPnP asks: an M-SEARCH has no business beyond the site.
    sock.set_multicast_ttl_v4(2)?;
    send_search(&sock).await?;
    let start = tokio::time::Instant::now();
    let mut again = Some(start + SSDP_AGAIN);
    let deadline = start + SSDP_WAIT;
    let mut found: Vec<(Ipv4Addr, String)> = Vec::new();
    let mut buf = [0u8; SSDP_MAX];
    let mut errors = 0u32;
    loop {
        let until = again.unwrap_or(deadline).min(deadline);
        tokio::select! {
            r = sock.recv_from(&mut buf) => {
                let (n, from) = match r {
                    Ok(got) => got,
                    // An error that lasts (an ICMP error each time, the interface gone)
                    // isn't read in a busy loop: a short pause, and a few in a row end
                    // the wait with what was found.
                    Err(_) => {
                        errors += 1;
                        if errors >= SSDP_ERRORS_MAX {
                            break;
                        }
                        tokio::time::sleep(SSDP_ERROR_PAUSE).await;
                        continue;
                    }
                };
                errors = 0;
                let std::net::IpAddr::V4(from) = from.ip() else { continue };
                if gateway.is_some_and(|g| g != from) {
                    continue;
                }
                let Some(loc) = parse_answer(&buf[..n], from) else { continue };
                if !found.iter().any(|(_, l)| *l == loc) && found.len() < 8 {
                    found.push((from, loc));
                }
                if gateway.is_some() {
                    break;
                }
            }
            _ = tokio::time::sleep_until(until) => {
                if tokio::time::Instant::now() >= deadline {
                    break;
                }
                again = None;
                send_search(&sock).await?;
            }
        }
    }
    if found.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            match gateway {
                Some(g) => format!("the router ({g}) didn't answer SSDP"),
                None => "no gateway answered SSDP".into(),
            },
        ));
    }
    Ok(found)
}

async fn send_search(sock: &tokio::net::UdpSocket) -> io::Result<()> {
    for st in SEARCH {
        sock.send_to(msearch(st).as_bytes(), SSDP).await?;
    }
    Ok(())
}

/// An SSDP answer from `from`: its description URL, if it is a gateway's and on `from`
/// itself (`http://` and the literal address it answered from, a LAN one).
pub fn parse_answer(b: &[u8], from: Ipv4Addr) -> Option<String> {
    if b.len() >= SSDP_MAX || !lan_v4(from) {
        return None;
    }
    let t = std::str::from_utf8(b).ok()?;
    let mut lines = t.split("\r\n");
    let first = lines.next()?;
    if !(first.starts_with("HTTP/1.1 200") || first.starts_with("HTTP/1.0 200")) {
        return None;
    }
    let mut location = None;
    let mut st = None;
    for l in lines.take(32) {
        let Some((k, v)) = l.split_once(':') else { continue };
        let v = v.trim();
        if k.trim().eq_ignore_ascii_case("location") {
            location = Some(v);
        } else if k.trim().eq_ignore_ascii_case("st") {
            st = Some(v);
        }
    }
    let st = st?;
    if !(SEARCH.contains(&st) || SERVICES.contains(&st)) {
        return None;
    }
    let loc = location?;
    if loc.len() > 512 || url_host(loc)?.0 != from {
        return None;
    }
    Some(loc.to_owned())
}

// ---------------------------------------------------------------------------------------
// The description and SOAP

/// The port-mapping services in a device description at `location` on `device`, most
/// capable first: each with its control URL, on the device itself (others dropped).
pub fn services(xml: &str, location: &str, device: Ipv4Addr) -> Vec<Service> {
    let base = text(xml, "URLBase")
        .filter(|b| !b.trim().is_empty())
        .unwrap_or_else(|| location.to_owned());
    let mut out: Vec<Service> = Vec::new();
    for svc in elements(xml, "service") {
        let Some(ty) = text(svc, "serviceType") else { continue };
        let Some(known) = SERVICES.iter().find(|s| **s == ty.trim()) else { continue };
        let Some(control) = text(svc, "controlURL").and_then(|c| join(&base, c.trim())) else {
            continue;
        };
        if url_host(&control).is_none_or(|(h, _)| h != device) {
            continue;
        }
        if !out.iter().any(|s| s.control == control && s.service_type == *known) {
            out.push(Service {
                device,
                service_type: known,
                control,
            });
        }
    }
    out.sort_by_key(|s| SERVICES.iter().position(|t| *t == s.service_type));
    out.truncate(MAX_SERVICES);
    out
}

/// A SOAP request's body.
pub fn envelope(service_type: &str, action: &str, args: &[(&str, String)]) -> String {
    let mut b = format!(
        "<?xml version=\"1.0\"?>\r\n<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{service_type}\">"
    );
    for (k, v) in args {
        b.push_str(&format!("<{k}>{}</{k}>", escape(v)));
    }
    b.push_str(&format!("</u:{action}></s:Body></s:Envelope>\r\n"));
    b
}

/// A SOAP answer: the body of a 200, the fault of a 500 (UPnP's error code), else an
/// error naming the status.
pub fn soap_answer(status: u16, body: String) -> Result<String, Soap> {
    match status {
        200 => Ok(body),
        500 => {
            let code = text(&body, "errorCode").and_then(|c| c.trim().parse::<u16>().ok());
            match code {
                Some(c) => {
                    let d: String = text(&body, "errorDescription")
                        .unwrap_or_default()
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(120)
                        .collect();
                    Err(Soap::Fault(c, d))
                }
                None => Err(Soap::Io(io::Error::other("HTTP 500 without a UPnP error"))),
            }
        }
        s => Err(Soap::Io(io::Error::other(format!("HTTP {s}")))),
    }
}

async fn soap(s: &Service, action: &str, args: &[(&str, String)]) -> Result<String, Soap> {
    let body = envelope(s.service_type, action, args);
    let headers = [
        ("Content-Type".to_owned(), "text/xml; charset=\"utf-8\"".to_owned()),
        (
            "SOAPAction".to_owned(),
            format!("\"{}#{action}\"", s.service_type),
        ),
    ];
    let (status, answer) = http(s.device, "POST", &s.control, &headers, Some(body), SOAP_MAX)
        .await
        .map_err(Soap::Io)?;
    soap_answer(status, answer)
}

/// One HTTP exchange with `device` only (no redirect followed), its answer at most `cap`
/// bytes (refused while it is read), as text; all within [`HTTP_WITHIN`], connecting
/// included (the deadline is kept inside the blocking thread, so none is left behind).
async fn http(
    device: Ipv4Addr,
    method: &'static str,
    url: &str,
    headers: &[(String, String)],
    body: Option<String>,
    cap: usize,
) -> io::Result<(u16, String)> {
    let Some((ip, port)) = url_host(url).filter(|(h, _)| *h == device) else {
        return Err(io::Error::other(format!("{url} isn't on {device}")));
    };
    let (host, path) = host_and_path(url)
        .ok_or_else(|| io::Error::other(format!("{url}: not a URL to ask")))?;
    let headers = headers.to_vec();
    let job = tokio::task::spawn_blocking(move || {
        super::http::exchange(
            SocketAddrV4::new(ip, port),
            &host,
            method,
            &path,
            &headers,
            body.as_deref().map(str::as_bytes),
            cap,
            HTTP_READ,
            HTTP_WITHIN,
        )
    });
    // The thread ends by its own deadline; this one only guards against it not starting.
    let (status, b) = tokio::time::timeout(HTTP_WITHIN + Duration::from_secs(1), job)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("{device}: no answer in time")))?
        .map_err(io::Error::other)??;
    Ok((status, String::from_utf8_lossy(&b).into_owned()))
}

/// An `http://` URL's `host[:port]` (as written) and its path from the root, without a
/// fragment.
fn host_and_path(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("http://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..end];
    let path = rest[end..].split('#').next().unwrap_or("");
    let path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    Some((host.to_owned(), path))
}

/// A service type's short name (`WANIPConnection:2`), for messages.
fn short_type(t: &str) -> &str {
    t.rsplit_once(":service:").map_or(t, |(_, s)| s)
}

// ---------------------------------------------------------------------------------------
// URLs

/// An `http://` URL's host, a literal IPv4 address, and port.
pub fn url_host(url: &str) -> Option<(Ipv4Addr, u16)> {
    let rest = url.strip_prefix("http://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let hostport = &rest[..end];
    if hostport.contains('@') {
        return None;
    }
    let (host, port) = idn_common::net::split_host(hostport);
    let ip = host.parse::<Ipv4Addr>().ok()?;
    Some((ip, port.unwrap_or(80)))
}

/// `rel` against `base` (both `http://`): absolute `http://` as is; a path from the root;
/// else beside the base's last `/`. Anything with another scheme, or `//host`, is refused.
pub fn join(base: &str, rel: &str) -> Option<String> {
    if rel.is_empty() || rel.len() > 512 || rel.chars().any(char::is_control) {
        return None;
    }
    if rel.starts_with("http://") {
        return Some(rel.to_owned());
    }
    if rel.contains("://") || rel.starts_with("//") {
        return None;
    }
    let rest = base.strip_prefix("http://")?;
    let host_end = rest.find(['/', '?', '#']).map_or(base.len(), |i| "http://".len() + i);
    let origin = &base[..host_end];
    if rel.starts_with('/') {
        return Some(format!("{origin}{rel}"));
    }
    let path = &base[host_end..];
    let path = path.split(['?', '#']).next().unwrap_or("");
    let dir = path.rfind('/').map_or("/", |i| &path[..=i]);
    Some(format!("{origin}{dir}{rel}"))
}

// ---------------------------------------------------------------------------------------
// A small XML scanner

/// The first element named `name`'s text (any namespace prefix), trimmed and unescaped.
fn text(xml: &str, name: &str) -> Option<String> {
    elements(xml, name).first().map(|t| unescape(t.trim()))
}

/// The contents of each element named `name` (any namespace prefix), in order; at most
/// [`MAX_ELEMENTS`]. An element inside one of the same name isn't told apart.
fn elements<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut at = 0;
    while out.len() < MAX_ELEMENTS {
        let Some((open_end, empty)) = find_open(xml, name, at) else { break };
        if empty {
            out.push("");
            at = open_end;
            continue;
        }
        let Some((close_start, close_end)) = find_close(xml, name, open_end) else { break };
        out.push(&xml[open_end..close_start]);
        at = close_end;
    }
    out
}

/// The local part of a tag's name (`u:AddPortMappingResponse` → `AddPortMappingResponse`).
fn local(n: &str) -> &str {
    n.rsplit(':').next().unwrap_or(n)
}

/// The next opening tag named `name` from `from`: where it ends, and whether it is empty
/// (`<a/>`).
fn find_open(xml: &str, name: &str, from: usize) -> Option<(usize, bool)> {
    let mut i = from;
    loop {
        let lt = i + xml.get(i..)?.find('<')?;
        let gt = lt + xml[lt..].find('>')?;
        let tag = &xml[lt + 1..gt];
        i = gt + 1;
        if tag.starts_with(['/', '?', '!']) {
            continue;
        }
        let tname = tag
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("");
        if local(tname) == name {
            return Some((gt + 1, tag.ends_with('/')));
        }
    }
}

/// The next closing tag named `name` from `from`: where it starts and ends.
fn find_close(xml: &str, name: &str, from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    loop {
        let lt = i + xml.get(i..)?.find("</")?;
        let gt = lt + xml[lt..].find('>')?;
        let tname = xml[lt + 2..gt].trim();
        i = gt + 1;
        if local(tname) == name {
            return Some((lt, gt + 1));
        }
    }
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROUTER: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 1);

    /// A description as an IGD:1 router serves it (shortened): the WAN device nested
    /// twice, an unrelated service first, a PPP connection beside the IP one.
    const DESCRIPTION: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
<specVersion><major>1</major><minor>0</minor></specVersion>
<device>
<deviceType>urn:schemas-upnp-org:device:InternetGatewayDevice:1</deviceType>
<friendlyName>Router</friendlyName>
<serviceList><service>
<serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType>
<serviceId>urn:upnp-org:serviceId:L3Forwarding1</serviceId>
<controlURL>/ctl/L3F</controlURL>
</service></serviceList>
<deviceList><device>
<deviceType>urn:schemas-upnp-org:device:WANDevice:1</deviceType>
<deviceList><device>
<deviceType>urn:schemas-upnp-org:device:WANConnectionDevice:1</deviceType>
<serviceList>
<service>
<serviceType>urn:schemas-upnp-org:service:WANPPPConnection:1</serviceType>
<controlURL>http://192.168.1.1:5000/ctl/PPP</controlURL>
</service>
<service>
<serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
<serviceId>urn:upnp-org:serviceId:WANIPConn1</serviceId>
<controlURL>/ctl/IPConn?a=1&amp;b=2</controlURL>
<eventSubURL>/evt/IPConn</eventSubURL>
<SCPDURL>/WANIPCn.xml</SCPDURL>
</service>
<service>
<serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
<controlURL>http://10.9.9.9/ctl/elsewhere</controlURL>
</service>
</serviceList>
</device></deviceList>
</device></deviceList>
</device>
</root>"#;

    #[test]
    fn services_come_from_the_description() {
        let s = services(DESCRIPTION, "http://192.168.1.1:5000/rootDesc.xml", ROUTER);
        assert_eq!(s.len(), 2, "{s:?}");
        assert_eq!(s[0].service_type, "urn:schemas-upnp-org:service:WANIPConnection:1");
        assert_eq!(s[0].control, "http://192.168.1.1:5000/ctl/IPConn?a=1&b=2");
        assert_eq!(s[1].service_type, "urn:schemas-upnp-org:service:WANPPPConnection:1");
        assert_eq!(s[1].control, "http://192.168.1.1:5000/ctl/PPP");
        // A URLBase on another host takes the relative ones with it: dropped.
        let elsewhere = DESCRIPTION.replace(
            "<specVersion>",
            "<URLBase>http://10.0.0.99:80/</URLBase><specVersion>",
        );
        let s = services(&elsewhere, "http://192.168.1.1:5000/rootDesc.xml", ROUTER);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].control, "http://192.168.1.1:5000/ctl/PPP");
        // An IGD:2 description: its service first; prefixed names read too.
        let v2 = r#"<r:root xmlns:r="urn:schemas-upnp-org:device-1-0"><r:service>
<r:serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</r:serviceType><r:controlURL>a</r:controlURL></r:service>
<r:service><r:serviceType>urn:schemas-upnp-org:service:WANIPConnection:2</r:serviceType>
<r:controlURL>/b</r:controlURL></r:service></r:root>"#;
        let s = services(v2, "http://192.168.1.1/desc/root.xml", ROUTER);
        assert_eq!(s[0].service_type, "urn:schemas-upnp-org:service:WANIPConnection:2");
        assert_eq!(s[0].control, "http://192.168.1.1/b");
        assert_eq!(s[1].control, "http://192.168.1.1/desc/a");
        // Nonsense, truncated or empty: nothing, no panic.
        for bad in ["", "<", "<service>", "<service><serviceType>x", "</service><<>>", "<a/><service/>"] {
            assert!(services(bad, "http://192.168.1.1/", ROUTER).is_empty(), "{bad}");
        }
    }

    #[test]
    fn ssdp_answers_are_checked() {
        let ok = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\n\
                  ST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\
                  USN: uuid:x::urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\
                  EXT:\r\nSERVER: Linux UPnP/1.1 MiniUPnPd/2.3\r\n\
                  Location: http://192.168.1.1:5000/rootDesc.xml\r\n\r\n";
        assert_eq!(
            parse_answer(ok.as_bytes(), ROUTER).as_deref(),
            Some("http://192.168.1.1:5000/rootDesc.xml")
        );
        // From another device than the description's; a public responder; https; a name;
        // another device type; not a 200.
        assert_eq!(parse_answer(ok.as_bytes(), Ipv4Addr::new(192, 168, 1, 7)), None);
        let public = ok.replace("192.168.1.1", "8.8.8.8");
        assert_eq!(parse_answer(public.as_bytes(), Ipv4Addr::new(8, 8, 8, 8)), None);
        let https = ok.replace("http://", "https://");
        assert_eq!(parse_answer(https.as_bytes(), ROUTER), None);
        let named = ok.replace("192.168.1.1:5000", "router.lan:5000");
        assert_eq!(parse_answer(named.as_bytes(), ROUTER), None);
        let printer = ok.replace(
            "ST: urn:schemas-upnp-org:device:InternetGatewayDevice:1",
            "ST: urn:schemas-upnp-org:device:Printer:1",
        );
        assert_eq!(parse_answer(printer.as_bytes(), ROUTER), None);
        let notify = ok.replace("HTTP/1.1 200 OK", "NOTIFY * HTTP/1.1");
        assert_eq!(parse_answer(notify.as_bytes(), ROUTER), None);
        let userinfo = ok.replace("http://192.168.1.1", "http://8.8.8.8@192.168.1.1");
        assert_eq!(parse_answer(userinfo.as_bytes(), ROUTER), None);
        assert_eq!(parse_answer(&[0xff, 0xfe], ROUTER), None);
        assert!(msearch(SEARCH[0]).contains("ST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n"));
    }

    #[test]
    fn soap_answers_and_faults() {
        let ip = r#"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:GetExternalIPAddressResponse xmlns:u="urn:schemas-upnp-org:service:WANIPConnection:1"><NewExternalIPAddress>203.0.113.7</NewExternalIPAddress></u:GetExternalIPAddressResponse></s:Body></s:Envelope>"#;
        let b = soap_answer(200, ip.into()).unwrap();
        assert_eq!(text(&b, "NewExternalIPAddress").as_deref(), Some("203.0.113.7"));
        let any = r#"<s:Envelope><s:Body><u:AddAnyPortMappingResponse xmlns:u="urn:schemas-upnp-org:service:WANIPConnection:2"><NewReservedPort>40002</NewReservedPort></u:AddAnyPortMappingResponse></s:Body></s:Envelope>"#;
        assert_eq!(text(any, "NewReservedPort").as_deref(), Some("40002"));
        let fault = r#"<?xml version="1.0"?>
<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns="urn:schemas-upnp-org:control-1-0"><errorCode>718</errorCode><errorDescription>ConflictInMappingEntry</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"#;
        match soap_answer(500, fault.into()) {
            Err(Soap::Fault(718, d)) => assert_eq!(d, "ConflictInMappingEntry"),
            other => panic!("{other:?}"),
        }
        let e = soap_answer(500, fault.replace("718", "725")).unwrap_err().to_string();
        assert!(e.contains("without an end") && e.contains("725"), "{e}");
        assert!(matches!(soap_answer(500, "oops".into()), Err(Soap::Io(_))));
        assert!(matches!(soap_answer(302, String::new()), Err(Soap::Io(_))));
        assert!(fault_text(606).contains("not authorized"));
    }

    #[test]
    fn the_request_is_well_formed() {
        let internal: SocketAddrV4 = "192.168.1.10:29206".parse().unwrap();
        let e = envelope(SERVICES[1], "AddPortMapping", &mapping_args(29206, internal, 7200, "IDN"));
        assert!(e.contains("<u:AddPortMapping xmlns:u=\"urn:schemas-upnp-org:service:WANIPConnection:1\">"));
        for part in [
            "<NewRemoteHost></NewRemoteHost>",
            "<NewExternalPort>29206</NewExternalPort>",
            "<NewProtocol>UDP</NewProtocol>",
            "<NewInternalPort>29206</NewInternalPort>",
            "<NewInternalClient>192.168.1.10</NewInternalClient>",
            "<NewEnabled>1</NewEnabled>",
            "<NewLeaseDuration>7200</NewLeaseDuration>",
            "</u:AddPortMapping></s:Body></s:Envelope>",
        ] {
            assert!(e.contains(part), "{part} in {e}");
        }
        assert_eq!(escape("a<b>&\"c"), "a&lt;b&gt;&amp;&quot;c");
        assert_eq!(unescape(&escape("a<b>&\"c")), "a<b>&\"c");
    }

    #[test]
    fn urls_stay_on_the_device() {
        assert_eq!(url_host("http://192.168.1.1:5000/x"), Some((ROUTER, 5000)));
        assert_eq!(url_host("http://192.168.1.1"), Some((ROUTER, 80)));
        assert_eq!(url_host("https://192.168.1.1/"), None);
        assert_eq!(url_host("http://router/x"), None);
        assert_eq!(url_host("http://a@192.168.1.1/x"), None);
        let base = "http://192.168.1.1:5000/desc/root.xml?x=1";
        assert_eq!(join(base, "/ctl").as_deref(), Some("http://192.168.1.1:5000/ctl"));
        assert_eq!(join(base, "ctl").as_deref(), Some("http://192.168.1.1:5000/desc/ctl"));
        assert_eq!(join("http://192.168.1.1:5000", "ctl").as_deref(), Some("http://192.168.1.1:5000/ctl"));
        assert_eq!(join(base, "http://192.168.1.1/c").as_deref(), Some("http://192.168.1.1/c"));
        for bad in ["", "//8.8.8.8/x", "https://192.168.1.1/x", "file:///etc/passwd", "a\r\nb"] {
            assert_eq!(join(base, bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_request_line_from_a_url() {
        let hp = |u: &str| host_and_path(u).unwrap();
        assert_eq!(
            hp("http://192.168.1.1:5000/ctl/IPConn?a=1#x"),
            ("192.168.1.1:5000".to_owned(), "/ctl/IPConn?a=1".to_owned())
        );
        assert_eq!(hp("http://192.168.1.1"), ("192.168.1.1".to_owned(), "/".to_owned()));
        assert_eq!(hp("http://192.168.1.1?q"), ("192.168.1.1".to_owned(), "/?q".to_owned()));
        assert!(host_and_path("https://192.168.1.1/").is_none());
        assert_eq!(short_type(SERVICES[0]), "WANIPConnection:2");
    }

    /// A renewal after this host's LAN address changed fails (so a fresh ask maps the new
    /// address) instead of renewing the forward to the old one, which a router that
    /// doesn't check the caller accepts (a stand-in that accepts everything, on loopback).
    #[tokio::test]
    async fn a_renewal_after_the_lan_address_changed_fails() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let asked = Arc::new(AtomicUsize::new(0));
        let seen = asked.clone();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !req.ends_with(b"</s:Envelope>\r\n") {
                    if s.readable().await.is_err() {
                        break;
                    }
                    match s.try_read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                        Err(_) => break,
                    }
                }
                let body = "<s:Envelope><s:Body><NewExternalIPAddress>203.0.113.7\
                            </NewExternalIPAddress></s:Body></s:Envelope>";
                let a = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.writable().await;
                let _ = s.try_write(a.as_bytes());
            }
        });
        let s = Service {
            device: Ipv4Addr::LOCALHOST,
            service_type: SERVICES[1],
            control: format!("http://127.0.0.1:{port}/ctl"),
        };
        let held = Mapping {
            via: Via::Upnp,
            external: "203.0.113.7:29206".parse().unwrap(),
            internal: "192.168.1.10:29206".parse().unwrap(),
            lease: Duration::from_secs(7200),
            detail: Detail::Upnp(s.clone()),
        };
        // The stand-in renews a forward to the address the mapping was made for.
        let same = Want {
            local_ip: Some(Ipv4Addr::new(192, 168, 1, 10)),
            port: 29206,
            ..Want::default()
        };
        let m = renew(&s, &same, &held).await.unwrap();
        assert_eq!(m.internal, held.internal);
        let before = asked.load(Ordering::SeqCst);
        assert!(before > 0);
        // The host is now at another address: refused before the router is asked.
        let moved = Want {
            local_ip: Some(Ipv4Addr::new(192, 168, 1, 23)),
            ..same
        };
        let e = renew(&s, &moved, &held).await.unwrap_err().to_string();
        assert!(e.contains("192.168.1.23"), "{e}");
        assert_eq!(asked.load(Ordering::SeqCst), before);
    }
}
