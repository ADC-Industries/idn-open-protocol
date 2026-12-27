//! The desk's API from the phone (idn-iem.md §I.8.1): one GET (`/api/v1/iem`) and the
//! push channel (`/api/v1/events`, a WebSocket), over plain HTTP on the desk's own
//! machine or HTTPS on its network port, whose certificate is pinned: the desk's own
//! certificate, the site CA that signed it, or its SHA-256 fingerprint. No web
//! authorities: a desk on a church LAN has none.

use super::{Error, Trust};
use idn_pin::{CertFingerprint, KeyFingerprint, Pin};
use rustls::pki_types::ServerName;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// The desk's API port on its own machine (plain HTTP, loopback only).
pub const DESK_PORT: u16 = 29214;
/// The desk's API port on the network (HTTPS; with a site token).
pub const DESK_LAN_PORT: u16 = 29215;

/// The longest answer read (the description is a few KB).
const MAX_ANSWER: usize = 1 << 20;

/// How long a request of the library's own (the description again, the push channel) may
/// take to connect, and to be answered.
pub(crate) const REQUEST_WITHIN: Duration = Duration::from_secs(5);

/// What is left until `end`; past it, [`Error::Timeout`].
fn left(end: Instant) -> Result<Duration, Error> {
    let left = end.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(Error::Timeout)
    } else {
        Ok(left)
    }
}

/// `host`'s addresses, looked up until `end` at most: on a thread of its own, let go when
/// the system's lookup takes longer (it has no limit to give).
fn look_up(host: &str, port: u16, end: Instant) -> Result<Vec<SocketAddr>, Error> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let (tx, rx) = mpsc::channel();
    let name = host.to_owned();
    std::thread::Builder::new()
        .name("idn-iem-lookup".into())
        .spawn(move || {
            let r = (name.as_str(), port)
                .to_socket_addrs()
                .map(Iterator::collect::<Vec<_>>);
            let _ = tx.send(r);
        })
        .map_err(|e| Error::Io(e.to_string()))?;
    match rx.recv_timeout(left(end)?) {
        Ok(r) => r.map_err(|e| Error::Io(format!("{host}: {e}"))),
        Err(_) => Err(Error::Timeout),
    }
}

/// A connection to the desk: plain or TLS.
pub(crate) enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Stream {
    pub fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(s) => &s.sock,
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

/// Where the desk's API is, and how it is trusted.
#[derive(Clone)]
pub(crate) struct Endpoint {
    /// As given (a name or an address, without brackets), for TLS and `Host:`.
    pub host: String,
    pub port: u16,
    pub addr: SocketAddr,
    pub tls: Option<Arc<rustls::ClientConfig>>,
}

/// `HOST[:PORT]` (`[v6]:PORT` for IPv6; a bare IPv6 address is all host) as host and
/// port; `None` for no port, or an empty one (`host:`), as `idn_common::net::split_host`
/// reads it (this crate depends on nothing of IDN's own but idn-pin). An empty host is refused
pub(crate) fn split_host(desk: &str) -> Result<(String, Option<u16>), Error> {
    let desk = desk.trim();
    let bad = || Error::Config(format!("desk {desk:?}: HOST[:PORT]"));
    let port = |p: &str| -> Result<Option<u16>, Error> {
        if p.is_empty() {
            return Ok(None);
        }
        p.parse().map(Some).map_err(|_| bad())
    };
    let (host, port) = if let Some(rest) = desk.strip_prefix('[') {
        let (h, after) = rest.split_once(']').ok_or_else(bad)?;
        let port = match after.strip_prefix(':') {
            Some(p) => port(p)?,
            None if after.is_empty() => None,
            None => return Err(bad()),
        };
        (h, port)
    } else {
        match desk.split_once(':') {
            // One colon: a port (several: a bare IPv6 address, no port).
            Some((h, p)) if !p.contains(':') => (h, port(p)?),
            _ => (desk, None),
        }
    };
    if host.is_empty() || host.contains(['[', ']', '/', ' ']) {
        return Err(bad());
    }
    Ok((host.to_owned(), port))
}

/// A SHA-256 as written: 64 hex digits, colons or spaces optional (idn-pin's parse, shared
/// with idn-voice-client).
pub(crate) use idn_pin::parse_fingerprint;

impl Endpoint {
    /// The desk at `desk` (`HOST[:PORT]`; no port: 29214 plain, 29215 with `trust`), its
    /// name looked up until `end` at most. Without `trust` only this machine is reached,
    /// unless `plain` ([`super::Config::plain`]): the token would cross the network in
    /// clear. (It did, to a desk whose certificate was forgotten.)
    pub fn new(
        desk: &str,
        trust: Option<&Trust>,
        machine: Option<&str>,
        plain: bool,
        end: Instant,
    ) -> Result<Endpoint, Error> {
        if machine.is_some() && trust.is_none() {
            return Err(Error::Config(
                "machine: only with the site CA pinned".into(),
            ));
        }
        let (host, port) = split_host(desk)?;
        let port = port.unwrap_or(if trust.is_some() {
            DESK_LAN_PORT
        } else {
            DESK_PORT
        });
        let all = look_up(&host, port, end)?;
        // IPv4 first: the multicast group is IPv4.
        let addr = all
            .iter()
            .find(|a| a.is_ipv4())
            .or(all.first())
            .copied()
            .ok_or_else(|| Error::Io(format!("{host}: no address")))?;
        if trust.is_none() && !plain && !addr.ip().to_canonical().is_loopback() {
            return Err(Error::Config(format!(
                "{host}: a certificate to check the desk by is needed (its own, the site CA's, \
                 or a fingerprint): without one the token would cross the network in clear"
            )));
        }
        let tls = trust.map(|t| client_config(t, machine)).transpose()?;
        Ok(Endpoint {
            host,
            port,
            addr,
            tls,
        })
    }

    fn host_header(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// A connection (TLS done when trusted), made by `end`; its reads and writes wait at
    /// most for what was left then.
    pub fn connect(&self, end: Instant) -> Result<Stream, Error> {
        let tcp = TcpStream::connect_timeout(&self.addr, left(end)?).map_err(|e| {
            if e.kind() == io::ErrorKind::TimedOut {
                Error::Timeout
            } else {
                Error::Io(format!("{}: {e}", self.addr))
            }
        })?;
        let _ = tcp.set_nodelay(true);
        let wait = left(end)?;
        let _ = tcp.set_read_timeout(Some(wait));
        let _ = tcp.set_write_timeout(Some(wait));
        let Some(cfg) = &self.tls else {
            return Ok(Stream::Plain(tcp));
        };
        let name = ServerName::try_from(self.host.clone())
            .map_err(|e| Error::Config(format!("{}: {e}", self.host)))?;
        let conn = rustls::ClientConnection::new(cfg.clone(), name)
            .map_err(|e| Error::Tls(e.to_string()))?;
        let mut s = rustls::StreamOwned::new(conn, tcp);
        // The handshake now, so a certificate refused is said as such.
        while s.conn.is_handshaking() {
            let _ = s.sock.set_read_timeout(Some(left(end)?));
            s.conn.complete_io(&mut s.sock).map_err(|e| {
                match e.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>()) {
                    Some(t) => Error::Tls(t.to_string()),
                    None if e.kind() == io::ErrorKind::InvalidData => Error::Tls(e.to_string()),
                    None if timed_out(&e) => Error::Timeout,
                    None => Error::Io(e.to_string()),
                }
            })?;
        }
        Ok(Stream::Tls(Box::new(s)))
    }

    /// `GET path` with `token`: the status and the body, all of it by `end`.
    pub fn get(&self, path: &str, token: &str, end: Instant) -> Result<(u16, Vec<u8>), Error> {
        let mut s = self.connect(end)?;
        let mut req = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\nConnection: close\r\n",
            self.host_header()
        );
        if !token.is_empty() {
            req.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes())
            .and_then(|_| s.flush())
            .map_err(|e| Error::Io(e.to_string()))?;
        read_answer(&mut s, end)
    }

    /// The push channel at `path` with `token` (`Authorization: Bearer`).
    pub fn websocket(
        &self,
        path: &str,
        token: &str,
    ) -> Result<tungstenite::WebSocket<Stream>, Error> {
        use tungstenite::client::IntoClientRequest;
        let s = self.connect(Instant::now() + REQUEST_WITHIN)?;
        // (The WebSocket's own handshake: its reads as long again.)
        let _ = s.tcp().set_read_timeout(Some(REQUEST_WITHIN));
        let _ = s.tcp().set_write_timeout(Some(REQUEST_WITHIN));
        let scheme = if self.tls.is_some() { "wss" } else { "ws" };
        let mut req = format!("{scheme}://{}{path}", self.host_header())
            .into_client_request()
            .map_err(|e| Error::Config(e.to_string()))?;
        if !token.is_empty() {
            let v = tungstenite::http::HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| Error::Config("the token: not a header's text".into()))?;
            req.headers_mut().insert("Authorization", v);
        }
        match tungstenite::client::client(req, s) {
            Ok((ws, _)) => Ok(ws),
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(r))) => {
                let body = r.body().clone().unwrap_or_default();
                Err(status_error(r.status().as_u16(), &body, token))
            }
            Err(tungstenite::HandshakeError::Failure(e)) => Err(Error::Io(e.to_string())),
            Err(tungstenite::HandshakeError::Interrupted(_)) => Err(Error::Timeout),
        }
    }
}

/// An HTTP answer's error status as an error: 401/403 the token's, others as they are.
pub(crate) fn status_error(status: u16, body: &[u8], token: &str) -> Error {
    let why = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_owned))
        .unwrap_or_else(|| {
            String::from_utf8_lossy(body)
                .trim()
                .chars()
                .take(200)
                .collect()
        });
    match status {
        401 | 403 if token.is_empty() => Error::TokenNeeded(why),
        401 => Error::TokenRefused(why),
        403 => Error::NotAllowed(why),
        s => Error::Http(s, why),
    }
}

/// A read or write that waited as long as it might (Unix says `WouldBlock`).
fn timed_out(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
    )
}

/// An answer: its status and its body (by `Content-Length`, chunked, or to the end), read
/// by `end`.
fn read_answer(s: &mut Stream, end: Instant) -> Result<(u16, Vec<u8>), Error> {
    let mut buf = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    let bad = |m: &str| Error::Http(0, format!("a bad answer: {m}"));
    let mut head_end = None;
    let mut want: Option<usize> = None;
    let mut chunked = false;
    let mut status = 0u16;
    loop {
        if let Some(h) = head_end {
            let body = &buf[h..];
            if want.is_some_and(|n| body.len() >= n) || (chunked && dechunk(body).is_some()) {
                break;
            }
        }
        // (Each read gets what is left: a desk that sends a little at a time doesn't
        // stretch the whole.)
        let _ = s.tcp().set_read_timeout(Some(left(end)?));
        let n = match s.read(&mut chunk) {
            Ok(n) => n,
            // (A TLS peer that closes without close_notify: the end.)
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => 0,
            Err(e) if timed_out(&e) => return Err(Error::Timeout),
            Err(e) => return Err(Error::Io(e.to_string())),
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_ANSWER {
            return Err(bad("too long"));
        }
        if head_end.is_none()
            && let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            head_end = Some(p + 4);
            let head = String::from_utf8_lossy(&buf[..p]).into_owned();
            let mut lines = head.split("\r\n");
            status = lines
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|c| c.parse().ok())
                .ok_or_else(|| bad("no status"))?;
            for l in lines {
                let Some((k, v)) = l.split_once(':') else {
                    continue;
                };
                let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
                if k == "content-length" {
                    want = v.parse().ok();
                } else if k == "transfer-encoding" && v.eq_ignore_ascii_case("chunked") {
                    chunked = true;
                }
            }
        }
    }
    let h = head_end.ok_or_else(|| bad("no header"))?;
    let body = &buf[h..];
    let body = if chunked {
        dechunk(body).ok_or_else(|| bad("chunks cut short"))?
    } else if let Some(n) = want {
        body.get(..n).ok_or_else(|| bad("body cut short"))?.to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, body))
}

/// A chunked body joined, once its last chunk is there.
fn dechunk(mut b: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let p = b.windows(2).position(|w| w == b"\r\n")?;
        let size = std::str::from_utf8(&b[..p]).ok()?;
        let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
        b = &b[p + 2..];
        if size == 0 {
            return Some(out);
        }
        // (A size past any answer: refused, not overflowed into a panic.)
        if size > MAX_ANSWER || b.len() < size + 2 {
            return None;
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size + 2..];
    }
}

/// The TLS setup for `trust`, and for the machine `machine` alone when there is one.
fn client_config(trust: &Trust, machine: Option<&str>) -> Result<Arc<rustls::ClientConfig>, Error> {
    // (ring's own, as `idn_open_protocol::secure::crypto_provider` is: this crate depends
    // on nothing of IDN's but idn-pin, for the phone builds.)
    let provider = idn_pin::crypto_provider();
    let verifier = pinned(trust, machine, provider.clone())?;
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// A server certificate is trusted when it is the pinned one (or has the pinned
/// fingerprint), or when the pinned certificate (the site CA) signed it as one of the
/// site's LAN certificates (`urn:idn:lan:`; a device certificate it signed is refused).
/// The name isn't checked against a CA's certificate: phones reach desks by address
/// (idn-pin's check, shared with idn-voice-client). With `machine` (its fingerprint), of
/// those it signed only that machine's.
fn pinned(
    trust: &Trust,
    machine: Option<&str>,
    provider: Arc<rustls::crypto::CryptoProvider>,
) -> Result<Pin, Error> {
    if let Some(m) = machine {
        let fp = parse_fingerprint(m).ok_or_else(|| {
            Error::Config("machine: its fingerprint, 64 hex digits (colons allowed)".into())
        })?;
        // (Taken without a certificate to pin, it would promise a check nobody makes.)
        let Trust::Certificate(der) = trust else {
            return Err(Error::Config(
                "machine: only with the site CA pinned".into(),
            ));
        };
        return Ok(Pin::new(provider)
            .certificate(der.clone())
            .machine(KeyFingerprint::from_bytes(fp)));
    }
    Ok(match trust {
        Trust::Certificate(der) => Pin::new(provider).certificate(der.clone()),
        Trust::Sha256(fp) => {
            let fp = parse_fingerprint(fp).ok_or_else(|| {
                Error::Config("fingerprint: SHA-256, 64 hex digits (colons allowed)".into())
            })?;
            Pin::new(provider).sha256(CertFingerprint::from_bytes(fp))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The desk's ports are the ones of the list every program takes its own from (this
    /// crate doesn't depend on it, to stay small in a phone's app).
    #[test]
    fn the_desks_ports_are_the_lists() {
        assert_eq!(DESK_PORT, idn_common::ports::DESK);
        assert_eq!(DESK_LAN_PORT, idn_common::ports::DESK_LAN);
    }

    #[test]
    fn hosts_and_ports() {
        assert_eq!(
            split_host("desk.local").unwrap(),
            ("desk.local".into(), None)
        );
        assert_eq!(
            split_host("10.0.0.5:29215").unwrap(),
            ("10.0.0.5".into(), Some(29215))
        );
        assert_eq!(
            split_host("[fe80::1]:80").unwrap(),
            ("fe80::1".into(), Some(80))
        );
        assert_eq!(split_host("fe80::1").unwrap(), ("fe80::1".into(), None));
        assert!(split_host("a:b").is_err());
        assert!(split_host("").is_err());
        // An empty port is none; an empty host is refused.
        assert_eq!(split_host("desk:").unwrap(), ("desk".into(), None));
        assert_eq!(split_host("[::1]").unwrap(), ("::1".into(), None));
        assert!(split_host(":29215").is_err());
        assert!(split_host("[]:80").is_err());
        assert!(split_host("[::1]x").is_err());
    }

    #[test]
    fn fingerprints_are_strict() {
        let hex = "ab".repeat(32);
        assert_eq!(parse_fingerprint(&hex), Some([0xab; 32]));
        assert_eq!(parse_fingerprint(&hex.to_uppercase()), Some([0xab; 32]));
        let colons = vec!["AB"; 32].join(":");
        assert_eq!(parse_fingerprint(&colons), Some([0xab; 32]));
        let spaced = vec!["ab"; 32].join(" ");
        assert_eq!(parse_fingerprint(&format!(" {spaced} ")), Some([0xab; 32]));
        // A 65th digit, a missing one, other characters: refused, not dropped.
        assert_eq!(parse_fingerprint(&format!("{hex}a")), None);
        assert_eq!(parse_fingerprint(&hex[1..]), None);
        assert_eq!(parse_fingerprint(&format!("{}zz", &hex[2..])), None);
        assert_eq!(
            parse_fingerprint(&format!("{}-{}", &hex[..32], &hex[32..])),
            None
        );
        assert_eq!(parse_fingerprint(""), None);
    }

    /// A desk that takes the connection and then sends a little at a time: the request
    /// still ends when its time is over.
    #[test]
    fn a_slow_answer_ends_in_time() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().unwrap();
            // (Until the client is gone.)
            while s.write_all(b"H").is_ok() {
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let t = Instant::now();
        let end = t + Duration::from_millis(400);
        let e = Endpoint::new(&at.to_string(), None, None, false, end).unwrap();
        assert_eq!(e.get("/api/v1/iem", "", end), Err(Error::Timeout));
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    }

    /// Without a certificate only the desk's own machine is reached (the token would cross
    /// the network in clear), unless plain was asked for.
    #[test]
    fn a_desk_on_the_network_needs_a_certificate() {
        let end = Instant::now() + Duration::from_secs(5);
        let new = |desk: &str, trust: Option<&Trust>, plain| {
            Endpoint::new(desk, trust, None, plain, end).map(|e| e.tls.is_some())
        };
        for desk in ["10.0.0.5:29215", "10.0.0.5", "[fe80::1]:29215"] {
            assert!(matches!(new(desk, None, false), Err(Error::Config(_))));
        }
        assert_eq!(new("10.0.0.5:29215", None, true), Ok(false));
        for desk in ["127.0.0.1", "[::1]", "[::ffff:127.0.0.1]:29214"] {
            assert_eq!(new(desk, None, false), Ok(false), "{desk}");
        }
        let trust = Trust::Sha256("ab".repeat(32));
        assert_eq!(new("10.0.0.5", Some(&trust), false), Ok(true));
    }

    #[test]
    fn chunked_bodies() {
        assert_eq!(
            dechunk(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").unwrap(),
            b"abcde"
        );
        assert!(dechunk(b"3\r\nabc\r\n").is_none());
    }

    #[test]
    fn statuses_name_the_token() {
        assert!(matches!(
            status_error(401, b"{}", ""),
            Error::TokenNeeded(_)
        ));
        assert!(matches!(
            status_error(401, br#"{"error":"expired"}"#, "t"),
            Error::TokenRefused(m) if m == "expired"
        ));
        assert!(matches!(status_error(403, b"", "t"), Error::NotAllowed(_)));
        assert!(matches!(status_error(404, b"", "t"), Error::Http(404, _)));
    }
}
