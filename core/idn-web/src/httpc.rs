//! A small HTTP/1.1 client (feature `http-client`): TLS through rustls with the web's
//! authorities (or, for a plant device with a self-signed certificate, `insecure`), answers up
//! to 16 MiB, chunked or not, or of any size read as they come ([`open`]). One request per
//! connection, unless its caller keeps them ([`Kept`]). The Node's polling (idn-node.md §N.47,
//! `http`), the switcher's data sources (titles from a sheet, a feed) and the S3 client use
//! it. Its errors name an address by its scheme and host only ([`url_host_only`]): they
//! are shown, logged and sent on (a feed's to every receiver), and the rest of an address
//! may hold a key.

mod kept;
mod wire;

pub use kept::Kept;
pub use wire::{Body, Opened, STEP};

use idn_common::text::url_host_only;
use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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
    let ask = Ask {
        method,
        url,
        headers,
        body,
        tls: None,
        timeout,
        connect_all: None,
        until: None,
        stop: None,
        kept: None,
    };
    let answer = once(&ask, insecure, policy, None)
        .and_then(|a| a.whole(MAX_BODY))
        .map_err(cut_off)?;
    Ok((answer.status, answer.body))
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

pub use idn_common::net::not_this_machine;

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
    let (answer, url) = follow(url, timeout, policy, None)?;
    match answer.status {
        200..=299 => answer.whole(limit).map(|a| a.body).map_err(cut_off),
        s => Err(bad(format!("{s} from {}", url_host_only(&url)))),
    }
}

/// GETs `url`, following its redirects under `policy` (its limit, and its address check on
/// every connection): the first answer that is none, its body still to be read, and the
/// address that gave it. `stop`: as [`connect_stoppable`], and while the answer is read.
fn follow<'s>(
    url: &str,
    timeout: Duration,
    policy: &Policy,
    stop: Option<&'s AtomicBool>,
) -> io::Result<(Opened<'s>, String)> {
    let mut url = url.to_owned();
    let mut left = policy.redirects;
    loop {
        let answer = once(&Ask::get(&url, timeout), false, policy, stop).map_err(cut_off)?;
        let Some(to) = redirected(&answer, &url)? else {
            return Ok((answer, url));
        };
        if left == 0 {
            return Err(bad(if policy.redirects == 0 {
                format!(
                    "{} redirects to {} (redirects not followed)",
                    url_host_only(&url),
                    url_host_only(&to)
                )
            } else {
                format!("too many redirects (last to {})", url_host_only(&to))
            }));
        }
        left -= 1;
        url = to;
    }
}

/// Where the answer of `url` sends its caller, when it is a redirect.
fn redirected(answer: &Opened<'_>, url: &str) -> io::Result<Option<String>> {
    match answer.status {
        301 | 302 | 303 | 307 | 308 => {
            let to = answer
                .header("location")
                .ok_or_else(|| bad("a redirect without a Location"))?;
            Ok(Some(resolve(url, to)))
        }
        _ => Ok(None),
    }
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
/// would have worked. `stop`: as [`connect_stoppable`]. The last
/// address's error when none answers.
fn connect_any(
    addrs: &[std::net::SocketAddr],
    timeout: Duration,
    stop: Option<&AtomicBool>,
) -> io::Result<TcpStream> {
    let mut last = Err(bad("no address"));
    for addr in addrs {
        last = connect_stoppable(addr, timeout, stop);
        let stopped = stop.is_some_and(|s| s.load(Ordering::Relaxed));
        if last.is_ok() || stopped {
            break;
        }
    }
    last
}

/// [`connect_any`] within `all` for the addresses together.
fn connect_within(
    addrs: &[std::net::SocketAddr],
    all: Duration,
    stop: Option<&AtomicBool>,
) -> io::Result<TcpStream> {
    let since = Instant::now();
    let mut last = Err(bad("no address"));
    for (n, addr) in addrs.iter().enumerate() {
        let share = all.saturating_sub(since.elapsed()) / (addrs.len() - n) as u32;
        // (No time at all is an error of its own for a connection.)
        last = connect_stoppable(addr, share.max(Duration::from_millis(1)), stop);
        let stopped = stop.is_some_and(|s| s.load(Ordering::Relaxed));
        if last.is_ok() || stopped {
            break;
        }
    }
    last
}

/// One address connected; when `stop` may end it, a second at a time, the stop looked at
/// between tries (a host dropping the connection held a stop up to the whole timeout).
fn connect_stoppable(
    addr: &std::net::SocketAddr,
    timeout: Duration,
    stop: Option<&AtomicBool>,
) -> io::Result<TcpStream> {
    let Some(stop) = stop else {
        return TcpStream::connect_timeout(addr, timeout);
    };
    let since = Instant::now();
    loop {
        match TcpStream::connect_timeout(addr, Duration::from_secs(1).min(timeout)) {
            Ok(t) => return Ok(t),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                if stop.load(Ordering::Relaxed) {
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
/// release a project's `releases/latest` is, so its files are all fetched from that one.
pub fn redirect_of(url: &str, timeout: Duration) -> io::Result<Option<String>> {
    let ask = Ask::get(url, timeout);
    let answer = once(&ask, false, &Policy::default(), None).map_err(cut_off)?;
    match redirected(&answer, url)? {
        Some(to) => Ok(Some(to)),
        None if (200..300).contains(&answer.status) => Ok(None),
        None => Err(bad(format!(
            "{} from {}",
            answer.status,
            url_host_only(url)
        ))),
    }
}

/// What a download must be: its exact size and SHA-256. Anything else is refused and
/// never renamed into place.
#[derive(Clone, Copy, Debug)]
pub struct Expected {
    pub size: u64,
    pub sha256: [u8; 32],
}

/// The error text a stop is told by ([`wire::Patient`]).
const STOPPED: &str = "stopped";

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
    stop: Option<&AtomicBool>,
) -> io::Result<u64> {
    let policy = Policy::default();
    download_with(url, to, timeout, expect, progress, stop, &policy)
}

/// As [`download_stoppable`], under `policy`: its redirect limit, and its address check on
/// every connection (the first and each redirect's).
pub fn download_with(
    url: &str,
    to: &std::path::Path,
    timeout: Duration,
    expect: Option<Expected>,
    progress: &mut dyn FnMut(u64, Option<u64>),
    stop: Option<&AtomicBool>,
    policy: &Policy,
) -> io::Result<u64> {
    // Any error once stopped (the reader's "stopped", or what it cut short) is told as
    // `Interrupted`.
    download_inner(url, to, timeout, expect, progress, stop, policy).map_err(|e| {
        if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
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
    stop: Option<&AtomicBool>,
    policy: &Policy,
) -> io::Result<u64> {
    use sha2::Digest;
    let stopped = || stop.is_some_and(|s| s.load(Ordering::Relaxed));
    let (mut answer, url) = follow(url, timeout, policy, stop)?;
    if answer.status != 200 {
        return Err(bad(format!(
            "{} from {}",
            answer.status,
            url_host_only(&url)
        )));
    }
    let length = answer
        .header("content-length")
        .and_then(|n| n.parse::<u64>().ok());
    if wire::is_chunked(&answer.headers) {
        return Err(bad("a chunked answer (not taken for a download)"));
    }
    if let (Some(e), Some(l)) = (expect, length)
        && e.size != l
    {
        return Err(bad(format!(
            "{}: {l} bytes offered, {} expected (not the pinned file)",
            url_host_only(&url),
            e.size
        )));
    }
    let mut hash = sha2::Sha256::new();
    // A part file of this download's own (two programs fetching the same file wrote
    // over each other's, and the one whose own bytes hashed right renamed a mixed
    // file into place), removed on every way out but the rename.
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let mut part = to.as_os_str().to_owned();
    part.push(format!(
        ".{}-{}.part",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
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
        let n = match answer.body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            // A TLS connection that ended without its closing message: the end only
            // when the length says so (without one, a cut-off download passed as
            // whole).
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
            return Err(bad(format!(
                "{}: longer than the pinned file",
                url_host_only(&url)
            )));
        }
        f.write_all(&buf[..n])?;
        hash.update(&buf[..n]);
        got += n as u64;
        progress(got, length);
        if length.is_some_and(|l| got >= l) {
            break;
        }
    }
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
                "{}: {got} bytes, SHA-256 {}: not the pinned file ({} bytes, {}); not kept",
                url_host_only(&url),
                idn_common::hex::hex(&sum),
                e.size,
                idn_common::hex::hex(&e.sha256)
            )));
        }
    }
    idn_common::fsutil::put_in_place(&part, to)?;
    guard.1 = true;
    Ok(got)
}

/// An `http(s)://` address in its parts.
struct At {
    tls: bool,
    host: String,
    port: u16,
    /// The path and the query, as they are sent.
    path: String,
    /// `host[:port]` as given: what the `Host` header says.
    hostport: String,
}

/// `url` in its parts; an error for one that can't be asked.
fn split_url(url: &str) -> io::Result<At> {
    // (No control characters: a redirect's `Location` with bare line feeds put headers
    // of the far server's choosing into the next request, to an inner host.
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
    Ok(At {
        tls,
        host: host.to_owned(),
        port,
        path,
        hostport: hostport.to_owned(),
    })
}

/// A redirect's `Location` against the address it came from.
fn resolve(from: &str, to: &str) -> String {
    if to.starts_with("http://") || to.starts_with("https://") {
        return to.to_owned();
    }
    let scheme_end = from.find("://").map_or(0, |i| i + 3);
    // `//host/path`: another host, same scheme (it was taken as a path here).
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

/// An answer with its headers and its body ([`Opened::whole`], [`Opened::small`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub status: u16,
    /// The answer's headers in the order they came, names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Answer {
    /// The first header `name` (given in lower case).
    pub fn header(&self, name: &str) -> Option<&str> {
        wire::header(&self.headers, name)
    }
}

/// One request, for [`open`].
#[derive(Clone, Copy)]
pub struct Ask<'a> {
    pub method: &'a str,
    pub url: &'a str,
    /// Sent in this order, after `Host` and `User-Agent`.
    pub headers: &'a [(String, String)],
    pub body: Option<&'a [u8]>,
    /// The TLS settings for an `https` address when not the web's own authorities
    /// ([`client_config_with_ca`]).
    pub tls: Option<&'a Arc<rustls::ClientConfig>>,
    /// How long a connection may take, and one read or write may wait.
    pub timeout: Duration,
    /// How long a connection may take over all the addresses of the host's name together, each
    /// given its share of what is left. `None`: `timeout` for each.
    pub connect_all: Option<Duration>,
    /// When the whole request must have its answer, read whole: nothing in it waits past that,
    /// whatever `timeout` still allows (an error of kind `TimedOut`). Only the lookup of the
    /// host's name is the system's to end; what it took counts. `None`: no such end.
    pub until: Option<Instant>,
    /// Ends the request while its answer is waited for or read, within a tenth of a second of
    /// being set: its connection is closed, and it is an error. (The lookup of the host's name
    /// and the connecting go on to their own end.) `None`: nothing does.
    pub stop: Option<&'a Arc<AtomicBool>>,
    /// Where a connection is taken from, and left for the next request. `None`: one of its
    /// own, which the request asks the server to close.
    pub kept: Option<&'a Kept>,
}

impl<'a> Ask<'a> {
    /// A plain `GET` of `url`.
    pub fn get(url: &'a str, timeout: Duration) -> Ask<'a> {
        Ask {
            method: "GET",
            url,
            headers: &[],
            body: None,
            tls: None,
            timeout,
            connect_all: None,
            until: None,
            stop: None,
            kept: None,
        }
    }
}

/// One request whose body goes a slice at a time (up to [`STEP`]) and whose answer's body is
/// left to be read as it comes (a store's objects, of any size). `sent` is told the bytes of
/// each slice as it goes; an error from it ends the request there and is returned as it is.
/// (A request sent again, [`Kept`], tells it 0 for each slice it was told of already.)
/// Redirects are not followed.
pub fn open(
    ask: &Ask<'_>,
    sent: &mut dyn FnMut(usize) -> io::Result<()>,
) -> io::Result<Opened<'static>> {
    let policy = Policy::default();
    let Some(kept) = ask.kept else {
        return exchange(ask, false, &policy, None, sent);
    };
    let at = split_url(ask.url)?;
    let head = request_head(ask, &at)?;
    let head_only = ask.method.eq_ignore_ascii_case("HEAD");
    let door = kept::Door {
        secure: at.tls,
        tls: ask.tls.cloned(),
        host: at.host.clone(),
        port: at.port,
    };
    let mut told = 0;
    // (Only what may be asked twice: a kept connection may end as the request goes.)
    if matches!(ask.method, "GET" | "HEAD" | "PUT" | "DELETE")
        && let Some(mut link) = kept.take(&door, ask.timeout)
    {
        wire::end_at(&mut link, ask.timeout, ask.until, shared_stop(ask));
        let asked = wire::send(&mut link, &head, ask.body, &mut told, sent)
            .and_then(|()| wire::wait_answer(&mut link));
        match asked {
            Ok(()) => return wire::read_answer(link, head_only, Some(kept.keep(door))),
            Err(wire::Fail::Caller(e)) => return Err(e),
            // (Stopped, it isn't asked again.)
            Err(wire::Fail::Link(e)) if ask.stop.is_some_and(|s| s.load(Ordering::Relaxed)) => {
                return Err(e);
            }
            Err(wire::Fail::Link(_)) => {}
        }
    }
    let mut link = dial(&at, ask, false, &policy, None)?;
    wire::send(&mut link, &head, ask.body, &mut told, sent)?;
    wire::read_answer(link, head_only, Some(kept.keep(door)))
}

/// [`Ask::stop`] as a connection holds it.
fn shared_stop(ask: &Ask<'_>) -> Option<wire::Stop<'static>> {
    ask.stop.cloned().map(wire::Stop::Shared)
}

/// One request over a connection of its own, under `policy` ([`Policy::allow`]). `stop`: as
/// [`connect_stoppable`], and while the answer is read.
fn once<'s>(
    ask: &Ask<'_>,
    insecure: bool,
    policy: &Policy,
    stop: Option<&'s AtomicBool>,
) -> io::Result<Opened<'s>> {
    exchange(ask, insecure, policy, stop, &mut |_| Ok(()))
}

/// [`once`], `sent` told of its body as it goes ([`open`]).
fn exchange<'s>(
    ask: &Ask<'_>,
    insecure: bool,
    policy: &Policy,
    stop: Option<&'s AtomicBool>,
    sent: &mut dyn FnMut(usize) -> io::Result<()>,
) -> io::Result<Opened<'s>> {
    let at = split_url(ask.url)?;
    let head = request_head(ask, &at)?;
    let mut link = dial(&at, ask, insecure, policy, stop)?;
    wire::send(&mut link, &head, ask.body, &mut 0, sent)?;
    wire::read_answer(link, ask.method.eq_ignore_ascii_case("HEAD"), None)
}

/// The request line and the headers, with the blank line that ends them.
fn request_head(ask: &Ask<'_>, at: &At) -> io::Result<String> {
    // The method starts the request line: a token (RFC 9110), never a space or a line
    // break that would add lines of the caller's choosing, as a header's are refused (the
    // address's path is checked by `split_url`).
    let tchar = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
    if ask.method.is_empty() || !ask.method.bytes().all(tchar) {
        return Err(bad("the method isn't a single word"));
    }
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\n",
        ask.method, at.path, at.hostport
    );
    // The caller's own `User-Agent` in place of ours (two would be malformed: a DDNS
    // provider can answer `badagent`).
    let named = |(k, _): &(String, String)| k.trim().eq_ignore_ascii_case("user-agent");
    if !ask.headers.iter().any(named) {
        head.push_str("User-Agent: idn-open-protocol\r\n");
    }
    if ask.kept.is_none() {
        head.push_str("Connection: close\r\n");
    }
    for (k, v) in ask.headers {
        if k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
            return Err(bad("a header can't hold a line break"));
        }
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = ask.body {
        head.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    head.push_str("\r\n");
    Ok(head)
}

/// A new connection to `at`, to an address `policy` lets, under TLS for `https`
/// (`insecure`: any certificate, when `ask` brings no TLS settings of its own).
fn dial<'s>(
    at: &At,
    ask: &Ask<'_>,
    insecure: bool,
    policy: &Policy,
    stop: Option<&'s AtomicBool>,
) -> io::Result<wire::Link<'s>> {
    let timeout = ask.timeout;
    let addrs = addresses_for(&at.host, at.port, policy.allow.as_ref())?;
    if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
        return Err(io::Error::other(STOPPED));
    }
    let connect_all = match ask.until {
        Some(until) => {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(wire::too_late());
            }
            Some(ask.connect_all.unwrap_or(timeout).min(left))
        }
        None => ask.connect_all,
    };
    // Stoppable, each of the lookup's addresses in turn.
    let tcp = match connect_all {
        Some(all) => connect_within(&addrs, all, stop)?,
        None => connect_any(&addrs, timeout, stop)?,
    };
    // Stoppable: reads of a short step at a time, the stop looked at between them
    // ([`wire::Patient`]), the timeout counted across them.
    let stop = stop.map(wire::Stop::Lent).or_else(|| shared_stop(ask));
    tcp.set_read_timeout(Some(if stop.is_some() {
        wire::STOP_STEP.min(timeout)
    } else {
        timeout
    }))?;
    tcp.set_write_timeout(Some(timeout))?;
    // (The head and a short body are two writes: the second doesn't wait for the first's
    // receipt.)
    let _ = tcp.set_nodelay(true);
    let tcp = wire::Patient {
        inner: tcp,
        stop,
        timeout,
        heard: Instant::now(),
        until: ask.until,
    };
    let conn = if at.tls {
        let config = match ask.tls {
            Some(c) => c.clone(),
            None => Arc::new(client_config(insecure)?),
        };
        let name = rustls::pki_types::ServerName::try_from(at.host.clone()).map_err(bad)?;
        let conn = rustls::ClientConnection::new(config, name).map_err(bad)?;
        wire::Conn::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)))
    } else {
        wire::Conn::Plain(tcp)
    };
    Ok(wire::Link::with_capacity(STEP, conn))
}

/// An answer cut short, told as one that can't be read ([`request`], [`get`]).
fn cut_off(e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::UnexpectedEof {
        bad("the answer was cut off")
    } else {
        e
    }
}

/// An answer over `limit` bytes.
fn too_long(limit: usize) -> io::Error {
    bad(if limit >= 1 << 20 && limit.is_multiple_of(1 << 20) {
        format!("the answer is over the limit of {} MiB", limit >> 20)
    } else {
        format!("the answer is over the limit of {limit} bytes")
    })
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

/// A TLS client's settings that trust the web's authorities and those in `pem` as well (a
/// private store behind an authority of its owner's).
pub fn client_config_with_ca(pem: &[u8]) -> io::Result<rustls::ClientConfig> {
    use rustls::pki_types::pem::PemObject as _;
    let mut roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut any = false;
    for cert in rustls::pki_types::CertificateDer::pem_slice_iter(pem) {
        roots
            .add(cert.map_err(|e| bad(format_args!("the authority's file: {e}")))?)
            .map_err(|e| bad(format_args!("the authority's file: {e}")))?;
        any = true;
    }
    if !any {
        return Err(bad("the authority's file holds no certificate"));
    }
    let p = idn_open_protocol::secure::crypto_provider();
    Ok(rustls::ClientConfig::builder_with_provider(p)
        .with_safe_default_protocol_versions()
        .map_err(bad)?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

#[cfg(test)]
mod tests;
