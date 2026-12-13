//! A small HTTP/1.1 client (feature `http-client`): one request per connection, TLS
//! through rustls with the web's authorities (or, for a plant device with a self-signed
//! certificate, `insecure`), answers up to 16 MiB, chunked or not. The Node's
//! polling (idn-node.md §N.47, `http`) and the switcher's data sources (titles from a sheet, a feed)
//! use it.

use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

const MAX_BODY: usize = 16 << 20;

fn bad(m: impl std::fmt::Display) -> io::Error {
    idn_common::err::invalid_data(format!("http: {m}"))
}

/// (status, body). Redirects are not followed (a 3xx comes back as its status).
pub fn request(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    insecure: bool,
    timeout: Duration,
) -> io::Result<(u16, Vec<u8>)> {
    request_with(
        method,
        url,
        headers,
        body,
        insecure,
        timeout,
        &Policy::default(),
    )
}

/// As [`request`], under `policy`: its address check applies to the one connection
/// (a request does not follow redirects, so the redirect limit has nothing to limit).
/// A refused address is an error of kind `PermissionDenied`.
pub fn request_with(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    insecure: bool,
    timeout: Duration,
    policy: &Policy,
) -> io::Result<(u16, Vec<u8>)> {
    exchange(
        method, url, headers, body, insecure, timeout, MAX_BODY, policy,
    )
    .map(|(s, _, b)| (s, b))
}

/// GETs `url`, following redirects (up to 5): the body of a 2xx answer, else an error
/// naming the status. Redirects go only to `http://` or `https://` addresses (never a
/// file or another scheme; `https` to `http` is followed), to any host. For an address a
/// person typed, see [`get_with`] and [`Policy`].
pub fn get(url: &str, timeout: Duration) -> io::Result<Vec<u8>> {
    get_up_to(url, timeout, MAX_BODY)
}

/// As [`get`], for answers up to `limit` bytes (a program to download: IDN Data's
/// yt-dlp, about 35 MB). `timeout` is for each read, not the whole answer.
pub fn get_up_to(url: &str, timeout: Duration, limit: usize) -> io::Result<Vec<u8>> {
    get_with_up_to(url, timeout, limit, &Policy::default())
}

/// Checks an address a request may connect to: `true` lets it.
pub type AddressCheck = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

/// What a request may do beyond its first address: how many redirects it follows, and
/// which addresses it (and every redirect) may connect to.
#[derive(Clone)]
pub struct Policy {
    /// Redirects followed, at most (default 5). `0`: a redirect is an error naming where
    /// it pointed, not followed.
    pub redirects: u8,
    /// Called with each address a host name resolves to, for the first request and every
    /// redirect, before any connection: the request connects only to an address it lets
    /// (the first such, in the order the lookup gave), from that same lookup, so a name
    /// that answers differently the second time can't slip past. None let: an error of
    /// kind `PermissionDenied`, nothing sent. `None` (default): any address.
    /// Ready-made: [`not_this_machine`], [`public_only`].
    pub allow: Option<AddressCheck>,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            redirects: 5,
            allow: None,
        }
    }
}

impl std::fmt::Debug for Policy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Policy")
            .field("redirects", &self.redirects)
            .field("allow", &self.allow.as_ref().map(|_| "…"))
            .finish()
    }
}

impl Policy {
    /// Connections only to addresses `check` lets.
    pub fn allowing(mut self, check: impl Fn(IpAddr) -> bool + Send + Sync + 'static) -> Self {
        self.allow = Some(Arc::new(check));
        self
    }

    /// Follows at most `n` redirects (`0`: none).
    pub fn redirects(mut self, n: u8) -> Self {
        self.redirects = n;
        self
    }
}

/// An address that isn't this machine: not loopback (`127.0.0.0/8`, `::1`), not
/// unspecified (`0.0.0.0`, `::`, which reach this machine), not IPv6 link-local
/// (`fe80::/10`: which interface it is on isn't in an `IpAddr`, so the machine's own can't
/// be told from a neighbour's), and not an address one of its interfaces holds (a name
/// for the machine's own LAN address; told by binding to it, so an address the system
/// won't say, e.g. a bind refused for another reason, counts as this machine's). IPv4
/// written in IPv6 (`::ffff:127.0.0.1`) is judged as the IPv4 address. Not covered: an
/// address that comes back to this machine through a router (a site's own public
/// address forwarded to it), or local routes without an interface's address; a local
/// API should still check that its caller is loopback, not just "local".
pub fn not_this_machine(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    if ip.is_loopback() || ip.is_unspecified() {
        return false;
    }
    if let IpAddr::V6(v) = ip
        && (v.segments()[0] & 0xffc0) == 0xfe80
    {
        return false;
    }
    // Held by an interface here: a socket can be bound to it. Only "not available"
    // means it isn't (out of file handles, a sandbox: not proven, refused).
    match std::net::UdpSocket::bind(std::net::SocketAddr::new(ip, 0)) {
        Ok(_) => false,
        Err(e) => e.kind() == io::ErrorKind::AddrNotAvailable,
    }
}

/// [`not_this_machine`], and only an address on the internet: not private (`10/8`,
/// `172.16/12`, `192.168/16`, `fc00::/7`), shared (`100.64/10`), link-local
/// (`169.254/16`, `fe80::/10`, `fec0::/10`), benchmarking (`198.18/15`), multicast,
/// broadcast or reserved, nor an IPv6 form that carries or reaches an IPv4 address
/// (`::/96`, NAT64 `64:ff9b::/96` and `64:ff9b:1::/48`, 6to4 `2002::/16`, Teredo
/// `2001::/32`) or discard (`100::/64`). A feed must then be on the web, never on the
/// local network.
pub fn public_only(ip: IpAddr) -> bool {
    let ip = ip.to_canonical();
    let public = match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            !(v.is_private()
                || v.is_link_local()
                || v.is_multicast()
                || v.is_broadcast()
                || v.is_documentation()
                || o[0] == 0
                || (o[0] == 100 && (o[1] & 0xc0) == 64)
                || (o[0] == 198 && (o[1] & 0xfe) == 18)
                || o[0] >= 240
                || (o[0] == 192 && o[1] == 0 && o[2] == 0))
        }
        IpAddr::V6(v) => {
            let s = v.segments();
            !(v.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80
                || (s[0] & 0xffc0) == 0xfec0
                || s[..6] == [0; 6]
                || (s[0] == 0x64 && s[1] == 0xff9b && (s[2..6] == [0; 4] || s[2] == 1))
                || s[0] == 0x2002
                || (s[0] == 0x2001 && s[1] == 0)
                || (s[0] == 0x0100 && s[1..4] == [0; 3])
                || (s[0] == 0x2001 && s[1] == 0x0db8))
        }
    };
    public && not_this_machine(ip)
}

/// As [`get`], under `policy`: its redirect limit, and its address check on every
/// connection (the first and each redirect's).
pub fn get_with(url: &str, timeout: Duration, policy: &Policy) -> io::Result<Vec<u8>> {
    get_with_up_to(url, timeout, MAX_BODY, policy)
}

/// As [`get_with`], for answers up to `limit` bytes: a longer one is refused while it is
/// read (never more than `limit` and 64 KiB of headers held), with an error of kind
/// `InvalidData` naming the limit. For an address a person configured whose answers are
/// small (a weather feed's JSON): `limit` 1 MiB rather than the default 16 MiB.
pub fn get_with_up_to(
    url: &str,
    timeout: Duration,
    limit: usize,
    policy: &Policy,
) -> io::Result<Vec<u8>> {
    let mut url = url.to_owned();
    for hop in 0..=policy.redirects {
        let (status, location, body) =
            exchange("GET", &url, &[], None, false, timeout, limit, policy)?;
        match status {
            200..=299 => return Ok(body),
            301 | 302 | 303 | 307 | 308 => {
                let to = location.ok_or_else(|| bad("a redirect without a Location"))?;
                let to = resolve(&url, &to);
                if hop == policy.redirects {
                    return Err(bad(if policy.redirects == 0 {
                        format!("{url} redirects to {to} (redirects not followed)")
                    } else {
                        format!("too many redirects (last to {to})")
                    }));
                }
                url = to;
            }
            s => return Err(bad(format!("{s} from {url}"))),
        }
    }
    Err(bad("too many redirects"))
}

/// The addresses to connect to for `host`, in the lookup's order: all of them, or under
/// `allow` those `allow` lets (one lookup only). At least one.
fn addresses_for(
    host: &str,
    port: u16,
    allow: Option<&AddressCheck>,
) -> io::Result<Vec<std::net::SocketAddr>> {
    let mut any = false;
    let mut out = Vec::new();
    for a in (host, port).to_socket_addrs()? {
        any = true;
        if allow.is_none_or(|ok| ok(a.ip())) {
            out.push(a);
        }
    }
    if !out.is_empty() {
        return Ok(out);
    }
    Err(if any {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("http: {host}: not an address this may read from"),
        )
    } else {
        bad(format!("{host}: no address"))
    })
}

/// A connection to the first of `addrs` that answers, each tried in turn: an unreachable
/// first one (an IPv6 address with no route) failed the whole request while the next
/// would have worked (bug run 2026-12). `stop`: as [`connect_stoppable`]. The last
/// address's error when none answers.
fn connect_any(
    addrs: &[std::net::SocketAddr],
    timeout: Duration,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> io::Result<TcpStream> {
    let mut last = Err(bad("no address"));
    for addr in addrs {
        last = connect_stoppable(addr, timeout, stop);
        let stopped = stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::Relaxed));
        if last.is_ok() || stopped {
            break;
        }
    }
    last
}

/// One address connected; when `stop` may end it, a second at a time, the stop looked at
/// between tries (a host dropping the connection held a stop up to the whole timeout; bug
/// run B).
fn connect_stoppable(
    addr: &std::net::SocketAddr,
    timeout: Duration,
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> io::Result<TcpStream> {
    let Some(stop) = stop else {
        return TcpStream::connect_timeout(addr, timeout);
    };
    let since = std::time::Instant::now();
    loop {
        match TcpStream::connect_timeout(addr, Duration::from_secs(1).min(timeout)) {
            Ok(t) => return Ok(t),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(io::Error::other(STOPPED));
                }
                if since.elapsed() >= timeout {
                    return Err(e);
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Where `url` redirects to (one step), or `None` when it answers itself: e.g. which
/// release a project's `releases/latest` is, so its files are all fetched from that one
/// (bug round F, F2-2).
pub fn redirect_of(url: &str, timeout: Duration) -> io::Result<Option<String>> {
    let (status, location, _) = exchange(
        "GET",
        url,
        &[],
        None,
        false,
        timeout,
        MAX_BODY,
        &Policy::default(),
    )?;
    match status {
        301 | 302 | 303 | 307 | 308 => {
            let to = location.ok_or_else(|| bad("a redirect without a Location"))?;
            Ok(Some(resolve(url, &to)))
        }
        200..=299 => Ok(None),
        s => Err(bad(format!("{s} from {url}"))),
    }
}

/// What a download must be: its exact size and SHA-256. Anything else is refused and
/// never renamed into place.
#[derive(Clone, Copy, Debug)]
pub struct Expected {
    pub size: u64,
    pub sha256: [u8; 32],
}

/// A connection whose reads go on through short timeouts until the whole `timeout` has
/// passed with nothing, or `stop` is set (then `Interrupted`).
/// (A stop is told as `Other` "stopped" here, made `Interrupted` by
/// [`download_stoppable`]: `Interrupted` from a transport means "read again" to TLS, which
/// would go round for good; bug run B. The time with nothing counts across reads.)
struct Patient<'a> {
    inner: TcpStream,
    stop: Option<&'a std::sync::atomic::AtomicBool>,
    timeout: Duration,
    heard: std::time::Instant,
}

/// The error text a stop is told by ([`Patient`]).
const STOPPED: &str = "stopped";

impl Read for Patient<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.inner.read(buf) {
                Err(e)
                    if self.stop.is_some()
                        && matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                        ) =>
                {
                    if self
                        .stop
                        .is_some_and(|s| s.load(std::sync::atomic::Ordering::Relaxed))
                    {
                        return Err(io::Error::other(STOPPED));
                    }
                    if self.heard.elapsed() >= self.timeout {
                        return Err(e);
                    }
                }
                Ok(n) => {
                    self.heard = std::time::Instant::now();
                    return Ok(n);
                }
                r => return r,
            }
        }
    }
}

impl Write for Patient<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// GETs `url` (following redirects, up to 5) into the file `to`, without holding it in
/// memory (a speech model of a gigabyte or more): written to a part file of its own beside `to` and renamed when
/// whole (and, with `expect`, only when its size and SHA-256 match: hashed as it is
/// written). `progress` gets (bytes so far, the size when known). The bytes written.
pub fn download(
    url: &str,
    to: &std::path::Path,
    timeout: Duration,
    expect: Option<Expected>,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> io::Result<u64> {
    download_stoppable(url, to, timeout, expect, progress, None)
}

/// [`download`], ended when `stop` is set: within about a second, with
/// `ErrorKind::Interrupted`, its part file removed (nothing under `to`). Two downloads to
/// the same `to` at once are safe: each writes a part file of its own, and only a whole,
/// checked file is renamed into place.
pub fn download_stoppable(
    url: &str,
    to: &std::path::Path,
    timeout: Duration,
    expect: Option<Expected>,
    progress: &mut dyn FnMut(u64, Option<u64>),
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> io::Result<u64> {
    // Any error once stopped (the reader's "stopped", or what it cut short) is told as
    // `Interrupted`.
    download_inner(url, to, timeout, expect, progress, stop).map_err(|e| {
        if stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::Relaxed)) {
            io::Error::new(io::ErrorKind::Interrupted, STOPPED)
        } else {
            e
        }
    })
}

fn download_inner(
    url: &str,
    to: &std::path::Path,
    timeout: Duration,
    expect: Option<Expected>,
    progress: &mut dyn FnMut(u64, Option<u64>),
    stop: Option<&std::sync::atomic::AtomicBool>,
) -> io::Result<u64> {
    use sha2::Digest;
    let stopped = || stop.is_some_and(|s| s.load(std::sync::atomic::Ordering::Relaxed));
    let mut url = url.to_owned();
    for _ in 0..6 {
        let (tls, host, port, path, hostport) = split_url(&url)?;
        let addrs = addresses_for(&host, port, None)?;
        if stopped() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        // Stoppable, each of the lookup's addresses in turn ([`connect_any`]).
        let tcp = connect_any(&addrs, timeout, stop)?;
        // Stoppable: reads of a second at a time, the stop looked at between them
        // ([`Patient`]), the timeout counted across them.
        tcp.set_read_timeout(Some(if stop.is_some() {
            Duration::from_secs(1).min(timeout)
        } else {
            timeout
        }))?;
        tcp.set_write_timeout(Some(timeout))?;
        let tcp = Patient {
            inner: tcp,
            stop,
            timeout,
            heard: std::time::Instant::now(),
        };
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {hostport}\r\nUser-Agent: idn-open-protocol\r\nConnection: close\r\n\r\n"
        );
        let mut s: Box<dyn Read + '_> = if tls {
            let name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(bad)?;
            let conn = rustls::ClientConnection::new(Arc::new(client_config(false)?), name)
                .map_err(bad)?;
            let mut st = rustls::StreamOwned::new(conn, tcp);
            st.write_all(req.as_bytes())?;
            Box::new(st)
        } else {
            let mut st = tcp;
            st.write_all(req.as_bytes())?;
            Box::new(st)
        };
        // The head, a byte at a time up to its end (it is small).
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if s.read(&mut b)? == 0 || head.len() > 65536 {
                return Err(bad("no answer"));
            }
            head.push(b[0]);
        }
        let head = String::from_utf8_lossy(&head);
        let mut lines = head.split("\r\n");
        let status: u16 = lines
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| bad("no status"))?;
        let (mut length, mut location, mut chunked) = (None::<u64>, None::<String>, false);
        for l in lines {
            if let Some((k, v)) = l.split_once(':') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "content-length" => length = v.trim().parse().ok(),
                    "location" => location = Some(v.trim().to_owned()),
                    "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
                    _ => {}
                }
            }
        }
        match status {
            301 | 302 | 303 | 307 | 308 => {
                let to = location.ok_or_else(|| bad("a redirect without a Location"))?;
                url = resolve(&url, &to);
                continue;
            }
            200 => {}
            s => return Err(bad(format!("{s} from {url}"))),
        }
        if chunked {
            return Err(bad("a chunked answer (not taken for a download)"));
        }
        if let (Some(e), Some(l)) = (expect, length)
            && e.size != l
        {
            return Err(bad(format!(
                "{url}: {l} bytes offered, {} expected (not the pinned file)",
                e.size
            )));
        }
        let mut hash = sha2::Sha256::new();
        // A part file of this download's own (two programs fetching the same file wrote
        // over each other's, and the one whose own bytes hashed right renamed a mixed
        // file into place), removed on every way out but the rename (F2-5).
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let mut part = to.as_os_str().to_owned();
        part.push(format!(
            ".{}-{}.part",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let part = std::path::PathBuf::from(part);
        if let Some(d) = to.parent() {
            std::fs::create_dir_all(d)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part)?;
        struct Gone<'a>(&'a std::path::Path, bool);
        impl Drop for Gone<'_> {
            fn drop(&mut self) {
                if !self.1 {
                    let _ = std::fs::remove_file(self.0);
                }
            }
        }
        let mut guard = Gone(&part, false);
        let mut buf = vec![0u8; 1 << 16];
        let mut got = 0u64;
        loop {
            if stopped() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
            }
            let n = match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                // A TLS connection that ended without its closing message: the end only
                // when the length says so (without one, a cut-off download passed as
                // whole; bug round E, E4-11).
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && length.is_some() => break,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    let _ = std::fs::remove_file(&part);
                    return Err(bad(format!("cut off at {got} bytes (no length given)")));
                }
                Err(e) => return Err(e),
            };
            if expect.is_some_and(|e| got + n as u64 > e.size) {
                drop(f);
                let _ = std::fs::remove_file(&part);
                return Err(bad(format!("{url}: longer than the pinned file")));
            }
            f.write_all(&buf[..n])?;
            hash.update(&buf[..n]);
            got += n as u64;
            progress(got, length);
            if length.is_some_and(|l| got >= l) {
                break;
            }
        }
        f.sync_all()?;
        drop(f);
        if length.is_some_and(|l| got != l) {
            let _ = std::fs::remove_file(&part);
            return Err(bad(format!(
                "cut off at {got} of {} bytes",
                length.unwrap_or(0)
            )));
        }
        if let Some(e) = expect {
            let sum: [u8; 32] = hash.finalize().into();
            if got != e.size || sum != e.sha256 {
                let _ = std::fs::remove_file(&part);
                return Err(bad(format!(
                    "{url}: {got} bytes, SHA-256 {}: not the pinned file ({} bytes, {}); not kept",
                    idn_common::hex::hex(&sum),
                    e.size,
                    idn_common::hex::hex(&e.sha256)
                )));
            }
        }
        std::fs::rename(&part, to)?;
        guard.1 = true;
        return Ok(got);
    }
    Err(bad("too many redirects"))
}

/// (TLS, host, port, path, host:port as given) of an `http(s)://` address.
fn split_url(url: &str) -> io::Result<(bool, String, u16, String, String)> {
    // (No control characters: a redirect's `Location` with bare line feeds put headers
    // of the far server's choosing into the next request, to an inner host; bug run 4.
    // A space, as typed in an address, is sent as `%20`.)
    if url.chars().any(char::is_control) {
        return Err(bad("the address has control characters"));
    }
    let (tls, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(bad("the address must start with http:// or https://"));
    };
    // The host ends at the first `/`, `?` or `#` (`https://a.org?x=1` is host `a.org`);
    // a `#` and what follows are the client's own, never sent.
    let rest = rest.split('#').next().unwrap_or("");
    let cut = rest.find(['/', '?']).unwrap_or(rest.len());
    let (hostport, path) = (&rest[..cut], &rest[cut..]);
    let path = match path.strip_prefix('?') {
        Some(q) => format!("/?{q}"),
        None if path.is_empty() => "/".to_owned(),
        None => path.to_owned(),
    };
    if hostport.contains(' ') {
        return Err(bad("the address's host has a space"));
    }
    let path = path.replace(' ', "%20");
    let (host, port) = super::split_host(hostport);
    let port = port.unwrap_or(if tls { 443 } else { 80 });
    Ok((tls, host.to_owned(), port, path, hostport.to_owned()))
}

/// A redirect's `Location` against the address it came from.
fn resolve(from: &str, to: &str) -> String {
    if to.starts_with("http://") || to.starts_with("https://") {
        return to.to_owned();
    }
    let scheme_end = from.find("://").map_or(0, |i| i + 3);
    // `//host/path`: another host, same scheme (it was taken as a path here; bug run
    // 2026-12).
    if to.starts_with("//") {
        return format!("{}{}", &from[..scheme_end.saturating_sub(2)], to);
    }
    let host_end = from[scheme_end..]
        .find(['/', '?', '#'])
        .map_or(from.len(), |i| scheme_end + i);
    if to.starts_with('/') {
        format!("{}{to}", &from[..host_end])
    } else {
        let dir = from
            .rfind('/')
            .filter(|&i| i >= host_end)
            .unwrap_or(host_end);
        format!("{}/{to}", &from[..dir])
    }
}

/// (status, Location, body).
#[allow(clippy::too_many_arguments)]
fn exchange(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    insecure: bool,
    timeout: Duration,
    limit: usize,
    policy: &Policy,
) -> io::Result<(u16, Option<String>, Vec<u8>)> {
    // The method starts the request line: a token (RFC 9110), never a space or a line
    // break that would add lines of the caller's choosing, as a header's are refused (the
    // address's path is checked by `split_url`; bug run 2026-12).
    let tchar = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
    if method.is_empty() || !method.bytes().all(tchar) {
        return Err(bad("the method isn't a single word"));
    }
    let (tls, host, port, path, hostport) = split_url(url)?;
    let addrs = addresses_for(&host, port, policy.allow.as_ref())?;
    let tcp = connect_any(&addrs, timeout, None)?;
    tcp.set_read_timeout(Some(timeout))?;
    tcp.set_write_timeout(Some(timeout))?;
    // The caller's own `User-Agent` in place of ours (two would be malformed: a DDNS
    // provider can answer `badagent`).
    let agent = if headers
        .iter()
        .any(|(k, _)| k.trim().eq_ignore_ascii_case("user-agent"))
    {
        ""
    } else {
        "User-Agent: idn-open-protocol\r\n"
    };
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: {hostport}\r\n{agent}Connection: close\r\n");
    for (k, v) in headers {
        if k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
            return Err(bad("a header can't hold a line break"));
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    let mut raw = Vec::new();
    let cut = if tls {
        let cfg = client_config(insecure)?;
        let name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(bad)?;
        let conn = rustls::ClientConnection::new(Arc::new(cfg), name).map_err(bad)?;
        let mut s = rustls::StreamOwned::new(conn, tcp);
        s.write_all(req.as_bytes())?;
        if let Some(b) = body {
            s.write_all(b)?;
        }
        read_all(&mut s, &mut raw, limit)?
    } else {
        let mut s = tcp;
        s.write_all(req.as_bytes())?;
        if let Some(b) = body {
            s.write_all(b)?;
        }
        read_all(&mut s, &mut raw, limit)?
    };
    let (status, location, b) = parse_full(&raw, cut)?;
    if b.len() > limit {
        return Err(too_long(limit));
    }
    Ok((status, location, b))
}

/// An answer over `limit` bytes.
fn too_long(limit: usize) -> io::Error {
    bad(if limit >= 1 << 20 && limit.is_multiple_of(1 << 20) {
        format!("the answer is over the limit of {} MiB", limit >> 20)
    } else {
        format!("the answer is over the limit of {limit} bytes")
    })
}

/// Reads to the end: whether it ended without TLS's closing notice (then only an answer
/// whose length or chunks say it is whole is taken; F2-6).
fn read_all(s: &mut impl Read, out: &mut Vec<u8>, limit: usize) -> io::Result<bool> {
    let mut buf = [0u8; 16384];
    loop {
        match s.read(&mut buf) {
            Ok(0) => return Ok(false),
            Ok(n) => {
                out.extend_from_slice(&buf[..n]);
                // (Headers and chunk lines on top of the body: the body itself is checked
                // exactly once read.)
                if out.len() > limit.saturating_add(65536) {
                    return Err(too_long(limit));
                }
            }
            // A server closing TLS without its notice: the bytes so far are the answer, if
            // they say they are all of it.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(true),
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
fn parse(raw: &[u8]) -> io::Result<(u16, Vec<u8>)> {
    parse_full(raw, false).map(|(s, _, b)| (s, b))
}

/// `cut`: the connection ended without TLS's closing notice.
fn parse_full(raw: &[u8], cut: bool) -> io::Result<(u16, Option<String>, Vec<u8>)> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| bad("no answer"))?;
    let head = std::str::from_utf8(&raw[..end]).map_err(|_| bad("the headers aren't text"))?;
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| bad("no status"))?;
    let mut chunked = false;
    let mut length = None;
    let mut location = None;
    for l in lines {
        let Some((k, v)) = l.split_once(':') else {
            continue;
        };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
            chunked = true;
        } else if k == "content-length" {
            length = v.parse::<usize>().ok();
        } else if k == "location" {
            location = Some(v.to_owned());
        }
    }
    let rest = &raw[end + 4..];
    let body = if chunked {
        let mut out = Vec::new();
        let mut p = rest;
        loop {
            let nl = p
                .windows(2)
                .position(|w| w == b"\r\n")
                .ok_or_else(|| bad("bad chunk"))?;
            let size_s = std::str::from_utf8(&p[..nl]).map_err(|_| bad("bad chunk"))?;
            let size = usize::from_str_radix(size_s.split(';').next().unwrap_or("").trim(), 16)
                .map_err(|_| bad("bad chunk size"))?;
            p = &p[nl + 2..];
            if size == 0 {
                break;
            }
            if p.len() < size {
                return Err(bad("the answer was cut off"));
            }
            out.extend_from_slice(&p[..size]);
            p = p.get(size + 2..).unwrap_or(&[]);
        }
        out
    } else {
        match length {
            Some(n) if n <= rest.len() => rest[..n].to_vec(),
            Some(_) => return Err(bad("the answer was cut off")),
            // No body by definition.
            None if status == 204 || status == 304 => Vec::new(),
            None if cut => return Err(bad("the answer was cut off (no length given)")),
            None => rest.to_vec(),
        }
    };
    Ok((status, location, body))
}

/// A TLS client's settings: the system's roots, or (`insecure`) any certificate (a
/// self-signed one, as the Site Manager's and a plant device's are; tests).
pub fn client_config(insecure: bool) -> io::Result<rustls::ClientConfig> {
    let p = idn_open_protocol::secure::crypto_provider();
    let b = rustls::ClientConfig::builder_with_provider(p.clone())
        .with_safe_default_protocol_versions()
        .map_err(bad)?;
    Ok(if insecure {
        b.dangerous()
            .with_custom_certificate_verifier(Arc::new(idn_pin::AnyCert(p)))
            .with_no_client_auth()
    } else {
        b.with_root_certificates(rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
        .with_no_client_auth()
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn answers_plain_and_chunked() {
        assert_eq!(
            super::parse(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello").unwrap(),
            (200, b"hello".to_vec())
        );
        assert_eq!(
            super::parse(b"HTTP/1.1 201 Created\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n").unwrap(),
            (201, b"abcde".to_vec())
        );
        assert!(super::parse(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nshort").is_err());
        // No length, and TLS ended without its notice: not taken as whole (F2-6).
        let open = b"HTTP/1.1 200 OK\r\n\r\nabc";
        assert_eq!(super::parse_full(open, false).unwrap().2, b"abc");
        assert!(super::parse_full(open, true).is_err());
        assert!(
            super::parse_full(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabc", true).is_ok()
        );
        let (s, loc, _) = super::parse_full(
            b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /b?x=1\r\nContent-Length: 0\r\n\r\n",
            false,
        )
        .unwrap();
        assert_eq!((s, loc.as_deref()), (307, Some("/b?x=1")));
    }

    /// A download checked against its pin: the right file kept, a changed one refused and
    /// nothing left behind (bug round E, E4-11).
    #[test]
    fn a_pinned_download_keeps_only_the_right_file() {
        use sha2::Digest;
        use std::io::{Read, Write};
        let body = b"the model's bytes".to_vec();
        let serve = |body: Vec<u8>| {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            std::thread::spawn(move || {
                let (mut c, _) = l.accept().unwrap();
                let mut b = [0u8; 1024];
                let _ = c.read(&mut b);
                let _ = write!(
                    c,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                let _ = c.write_all(&body);
            });
            format!("http://127.0.0.1:{port}/m.bin")
        };
        let dir = idn_common::testing::TempDir::new("httpc-pin");
        let to = dir.join("m.bin");
        let pin = super::Expected {
            size: body.len() as u64,
            sha256: sha2::Sha256::digest(&body).into(),
        };
        let t = std::time::Duration::from_secs(5);
        // The right bytes: kept.
        let n = super::download(&serve(body.clone()), &to, t, Some(pin), &mut |_, _| {}).unwrap();
        assert_eq!(n, body.len() as u64);
        assert_eq!(std::fs::read(&to).unwrap(), body);
        std::fs::remove_file(&to).unwrap();
        // The same size, one byte changed: refused, nothing kept.
        let mut changed = body.clone();
        changed[0] ^= 1;
        let e = super::download(&serve(changed), &to, t, Some(pin), &mut |_, _| {}).unwrap_err();
        assert!(e.to_string().contains("not the pinned file"), "{e}");
        assert!(!to.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "no .part left");
        // Another size: refused before anything is written.
        let e = super::download(&serve(b"short".to_vec()), &to, t, Some(pin), &mut |_, _| {})
            .unwrap_err();
        assert!(e.to_string().contains("expected"), "{e}");
        assert!(!to.exists());
    }

    /// A download stopped: ended within about a second,
    /// even while the server sends nothing, `Interrupted`, nothing left behind.
    #[test]
    fn a_stopped_download_ends_soon_and_leaves_nothing() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut b = [0u8; 1024];
            let _ = c.read(&mut b);
            let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n");
            let _ = c.write_all(&[7u8; 1000]);
            // Then nothing, for longer than the test waits.
            std::thread::sleep(std::time::Duration::from_secs(20));
        });
        let dir = idn_common::testing::TempDir::new("httpc-stop");
        let to = dir.join("m.bin");
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(500));
            s2.store(true, Ordering::Relaxed);
        });
        let t0 = std::time::Instant::now();
        let e = super::download_stoppable(
            &format!("http://127.0.0.1:{port}/m.bin"),
            &to,
            std::time::Duration::from_secs(15),
            None,
            &mut |_, _| {},
            Some(&stop),
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::Interrupted, "{e}");
        assert!(
            t0.elapsed() < std::time::Duration::from_secs(3),
            "{:?}",
            t0.elapsed()
        );
        assert!(!to.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "no .part left");
    }

    /// A policy's address check covers the first connection and every redirect's, and
    /// `redirects(0)` doesn't follow one (an integrator's feed request, 2026-12-02).
    #[test]
    fn a_policy_checks_every_connection_and_redirect() {
        use std::io::{Read, Write};
        use std::net::{IpAddr, Ipv4Addr};
        // Answers each connection with a redirect to 127.0.0.2.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { break };
                let mut b = [0u8; 1024];
                let _ = c.read(&mut b);
                let _ = write!(
                    c,
                    "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.2:{port}/inner\r\nContent-Length: 0\r\n\r\n"
                );
            }
        });
        let url = format!("http://127.0.0.1:{port}/feed.csv");
        let t = std::time::Duration::from_secs(5);
        // This machine refused at the first connection.
        let e = super::get_with(
            &url,
            t,
            &super::Policy::default().allowing(super::not_this_machine),
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        // The first address let, the redirect's not: refused before connecting.
        let first = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1));
        let e = super::get_with(
            &url,
            t,
            &super::Policy::default().allowing(move |a| a == first),
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        assert!(e.to_string().contains("127.0.0.2"), "{e}");
        // Redirects not followed: an error naming where it pointed.
        let e = super::get_with(&url, t, &super::Policy::default().redirects(0)).unwrap_err();
        assert!(e.to_string().contains("redirects not followed"), "{e}");
        assert!(e.to_string().contains("/inner"), "{e}");
    }

    /// `get_with_up_to`: an answer over the limit refused (with a length or chunked, the
    /// limit named), one at the limit taken.
    #[test]
    fn a_limit_with_a_policy_refuses_a_longer_answer() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { break };
                let mut b = [0u8; 1024];
                let n = c.read(&mut b).unwrap_or(0);
                let req = String::from_utf8_lossy(&b[..n]).into_owned();
                let _ = if req.starts_with("GET /chunked") {
                    write!(
                        c,
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3e9\r\n{}\r\n0\r\n\r\n",
                        "x".repeat(1001)
                    )
                } else {
                    write!(
                        c,
                        "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n{}",
                        "x".repeat(1000)
                    )
                };
            }
        });
        let t = std::time::Duration::from_secs(5);
        let p = super::Policy::default().allowing(|_| true);
        let at = |path: &str| format!("http://127.0.0.1:{port}{path}");
        assert_eq!(
            super::get_with_up_to(&at("/ok"), t, 1000, &p)
                .unwrap()
                .len(),
            1000
        );
        let e = super::get_with_up_to(&at("/ok"), t, 999, &p).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData, "{e}");
        assert!(e.to_string().contains("999 bytes"), "{e}");
        let e = super::get_with_up_to(&at("/chunked"), t, 1000, &p).unwrap_err();
        assert!(e.to_string().contains("1000 bytes"), "{e}");
        // Far over: refused while it is read.
        let big = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let bport = big.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut c, _) = big.accept().unwrap();
            let mut b = [0u8; 1024];
            let _ = c.read(&mut b);
            let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: 100000000\r\n\r\n");
            let chunk = vec![b'x'; 65536];
            for _ in 0..1600 {
                if c.write_all(&chunk).is_err() {
                    return;
                }
            }
        });
        let e = super::get_with_up_to(&format!("http://127.0.0.1:{bport}/big"), t, 1 << 20, &p)
            .unwrap_err();
        assert!(e.to_string().contains("1 MiB"), "{e}");
    }

    /// A caller's `User-Agent` replaces the default one: one header, never two (a DDNS
    /// provider answers `badagent` to a malformed request).
    #[test]
    fn a_callers_user_agent_is_the_only_one() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let mut got = Vec::new();
            for _ in 0..2 {
                let (mut c, _) = l.accept().unwrap();
                let mut b = [0u8; 4096];
                let n = c.read(&mut b).unwrap_or(0);
                got.push(String::from_utf8_lossy(&b[..n]).to_ascii_lowercase());
                let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
            got
        });
        let url = format!("http://127.0.0.1:{port}/x");
        let t = std::time::Duration::from_secs(5);
        let mine = vec![("user-agent".to_owned(), "Mine/1".to_owned())];
        super::request("GET", &url, &mine, None, false, t).unwrap();
        super::request("GET", &url, &[], None, false, t).unwrap();
        let got = h.join().unwrap();
        assert_eq!(got[0].matches("user-agent:").count(), 1, "{}", got[0]);
        assert!(got[0].contains("user-agent: mine/1"), "{}", got[0]);
        assert!(
            got[1].contains("user-agent: idn-open-protocol"),
            "{}",
            got[1]
        );
    }

    /// A method that isn't one word is refused before anything is sent: it would put lines
    /// of the caller's choosing into the request (bug run 2026-12).
    #[test]
    fn a_method_with_a_space_or_a_line_break_is_refused() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut b = [0u8; 4096];
            let n = c.read(&mut b).unwrap_or(0);
            let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            String::from_utf8_lossy(&b[..n]).into_owned()
        });
        let url = format!("http://127.0.0.1:{port}/x");
        let t = std::time::Duration::from_secs(5);
        for m in ["", "GET /y HTTP/1.1\r\nX-Evil: 1\r\n", "GET\n", "GET X"] {
            let e = super::request(m, &url, &[], None, false, t).unwrap_err();
            assert!(e.to_string().contains("method"), "{m:?}: {e}");
        }
        // A token is sent as it is.
        super::request("M-SEARCH", &url, &[], None, false, t).unwrap();
        assert!(h.join().unwrap().starts_with("M-SEARCH /x HTTP/1.1\r\n"));
    }

    /// `request_with` checks its one connection's address (bug run 2026-12-02).
    #[test]
    fn a_request_with_a_policy_checks_its_address() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let e = super::request_with(
            "POST",
            &format!("http://127.0.0.1:{port}/cue"),
            &[],
            Some(b"go"),
            false,
            std::time::Duration::from_secs(5),
            &super::Policy::default().allowing(super::not_this_machine),
        )
        .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
        drop(l);
    }

    #[test]
    fn address_checks() {
        use super::{not_this_machine, public_only};
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        for own in [
            "127.0.0.1",
            "127.8.9.10",
            "::1",
            "0.0.0.0",
            "::",
            "::ffff:127.0.0.1",
            "fe80::1",
        ] {
            assert!(!not_this_machine(ip(own)), "{own}");
            assert!(!public_only(ip(own)), "{own}");
        }
        for lan in [
            "64:ff9b::a00:1",
            "2002:a00:1::1",
            "2001:0:1::1",
            "::10.0.0.1",
            "198.18.0.1",
            "fec0::1",
            "192.168.1.20",
            "10.0.0.5",
            "172.20.1.1",
            "169.254.169.254",
            "fe80::1",
            "fd00::1",
            "100.64.0.1",
            "::ffff:10.0.0.1",
        ] {
            assert!(!public_only(ip(lan)), "{lan}");
        }
        for web in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(public_only(ip(web)), "{web}");
            assert!(not_this_machine(ip(web)), "{web}");
        }
        // An address an interface here holds (whatever the machine routes out with).
        if let Some(own) = std::net::UdpSocket::bind("0.0.0.0:0")
            .and_then(|s| s.connect("192.0.2.1:9").map(|_| s))
            .and_then(|s| s.local_addr())
            .ok()
            .map(|a| a.ip())
            .filter(|a| !a.is_unspecified())
        {
            assert!(!not_this_machine(own), "{own}");
        }
    }

    #[test]
    fn addresses_split() {
        let s = |u: &str| {
            let (tls, host, port, path, _) = super::split_url(u).unwrap();
            (tls, host, port, path)
        };
        assert_eq!(
            s("https://[::1]:8443/a b"),
            (true, "::1".into(), 8443, "/a%20b".into())
        );
        assert_eq!(
            s("http://[fe80::1]"),
            (false, "fe80::1".into(), 80, "/".into())
        );
        assert_eq!(s("https://host"), (true, "host".into(), 443, "/".into()));
        assert_eq!(
            s("https://a.org?format=csv#top"),
            (true, "a.org".into(), 443, "/?format=csv".into())
        );
        assert_eq!(
            s("http://a.org/x?y#z"),
            (false, "a.org".into(), 80, "/x?y".into())
        );
        assert!(super::split_url("ftp://x").is_err());
    }

    #[test]
    fn redirects_resolve() {
        use super::resolve;
        assert_eq!(resolve("https://a.com/x/y?z", "/b"), "https://a.com/b");
        assert_eq!(resolve("https://a.com/x/y", "c"), "https://a.com/x/c");
        assert_eq!(resolve("https://a.com", "c"), "https://a.com/c");
        assert_eq!(resolve("https://a.com?q=1", "/b"), "https://a.com/b");
        assert_eq!(
            resolve("https://a.com/x", "https://b.org/q"),
            "https://b.org/q"
        );
        // Another host, the same scheme.
        assert_eq!(
            resolve("https://a.com/x", "//cdn.example.com/f"),
            "https://cdn.example.com/f"
        );
        assert_eq!(resolve("http://a.com", "//b.org"), "http://b.org");
    }

    #[test]
    fn a_connection_tries_the_next_address_when_one_fails() {
        use std::net::TcpListener;
        // An address nothing listens on (refused at once), then one that answers.
        let dead = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let live = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = live.local_addr().unwrap();
        let t = super::connect_any(&[dead, to], std::time::Duration::from_secs(2), None)
            .unwrap();
        assert_eq!(t.peer_addr().unwrap(), to);
        assert!(super::connect_any(&[dead], std::time::Duration::from_secs(2), None).is_err());
    }
}
