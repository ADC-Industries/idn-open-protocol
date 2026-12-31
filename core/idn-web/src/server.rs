//! Serving: connection limits, deadlines, TLS, reading a request, WebSocket upgrades.

use super::limits::{ConnSlot, ConnSlots, Full};
use super::*;

/// Connections served at once, the long-lived ones apart; more are closed at once.
const MAX_CONNECTIONS: usize = 32;
/// Of those, from one address (one host could hold them all); IPv6 counted per /64 (a host
/// picks any number of addresses in its own).
const MAX_PER_ADDRESS: usize = 8;
/// WebSockets and long polls held at once, in all and from one address, counted apart from
/// the short requests: a few panels open behind one proxy's address took its 8 places, and
/// the next request was refused. Past these, one keeps its place among the short ones.
const MAX_LONG: usize = 96;
const MAX_LONG_PER_ADDRESS: usize = 32;
/// Of those, kept for this machine's own (its tray, its browser): LAN hosts together take
/// at most the rest, so they can't lock this machine out of its own panel.
const LOOPBACK_RESERVED: usize = 4;
/// The longest a request may take to arrive, however slowly its bytes come.
const REQUEST_TIME: Duration = Duration::from_secs(10);

/// The caps a connection from `ip` is held to (in all, from its address), of `total`
/// places and `each` for one address: this machine's own may take every place, any number
/// from its address (its browser's six connections, the tray and tools at once, a proxy in
/// front); any other all but [`LOOPBACK_RESERVED`], `each` from its address.
fn caps(ip: IpAddr, total: usize, each: usize) -> (usize, usize) {
    if ip.to_canonical().is_loopback() {
        (total, usize::MAX)
    } else {
        (total - LOOPBACK_RESERVED, each)
    }
}

/// [`caps`] of the short requests.
fn connection_caps(ip: IpAddr) -> (usize, usize) {
    caps(ip, MAX_CONNECTIONS, MAX_PER_ADDRESS)
}

/// A connection's place, given back when dropped: among the short requests, until it turns
/// out long-lived.
struct Place {
    peer: IpAddr,
    _slot: ConnSlot,
    /// The long-lived connections.
    long: ConnSlots,
}

impl Place {
    /// The connection is a long-lived one: counted with those, while there is room.
    fn long_lived(&mut self) {
        let (total, each) = caps(self.peer, MAX_LONG, MAX_LONG_PER_ADDRESS);
        if let Ok(slot) = self.long.take_with(self.peer, total, each) {
            self._slot = slot;
        }
    }
}

/// Whether `r` may wait for its answer: a long poll, the state asked for `after` a version.
fn long_poll(r: &Request) -> bool {
    r.method == "GET" && r.param("after").is_some()
}

/// A socket whose reads all end by one deadline (each read's timeout is the time left):
/// a TLS handshake read a byte at a time under each read's own timeout held a connection
/// for hours.
struct ByDeadline {
    s: TcpStream,
    end: Instant,
}

impl Read for ByDeadline {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let n = again_if_interrupted(|| {
            let left = self
                .end
                .checked_duration_since(Instant::now())
                .filter(|d| !d.is_zero())
                .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "request too slow"))?;
            self.s.set_read_timeout(Some(left))?;
            self.s.read(b)
        })?;
        // Each 64 KiB that comes earns a second more: an upload of a large body (a media
        // file, a release) was cut off after 10 s however fast it came; one sent a byte at
        // a time still ends by the first deadline.
        self.end += Duration::from_secs_f64(n as f64 / 65_536.0);
        Ok(n)
    }
}

impl Write for ByDeadline {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        again_if_interrupted(|| self.s.write(b))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.s.flush()
    }
}

/// A socket call made again when a signal cut it short (EINTR): on Linux a read or write
/// on a socket with a timeout is never restarted after the process was stopped and
/// continued (a debugger, SIGSTOP/SIGCONT, a paused machine), and failing it ended a
/// healthy request or WebSocket.
fn again_if_interrupted<T>(mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match call() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            done => return done,
        }
    }
}

/// Asked with a request's head (its body empty) before a body over 64 KiB is read: false
/// answers 401 (not logged in) without reading it.
pub type Gate = Arc<dyn Fn(&Request) -> bool + Send + Sync>;

/// The most read of a body before a [`Server`]'s gate is asked.
const SMALL_BODY: usize = 64 * 1024;

/// How long a stopped server waits for its connections to end ([`Server::start`]).
const STOP_WAIT: Duration = Duration::from_secs(3);

/// A web server's options, for [`Server::start`]; the default is a plain server (no TLS,
/// bodies of 64 KiB at most). The one way to start one ([`serve`] is the plain one).
#[derive(Clone, Default)]
pub struct Server {
    /// Over TLS with this configuration.
    pub tls: Option<Arc<rustls::ServerConfig>>,
    /// Bodies of up to `n` bytes for paths starting with `prefix`, for each `(prefix, n)`
    /// (the Site Manager's release pieces, idn-site-manager.md §SM.9, and restores); 64
    /// KiB elsewhere.
    pub large: &'static [(&'static str, usize)],
    /// A body over 64 KiB read only when this takes the request's head (a session): 32
    /// connections each sending a 64 MiB restore before any login made ~2 GiB.
    pub gate: Option<Gate>,
}

/// Serves `listener` until `stop` as a plain server, over TLS when `tls` is given:
/// [`Server::start`] with only that set, its thread not kept.
pub fn serve(
    listener: TcpListener,
    tls: Option<Arc<rustls::ServerConfig>>,
    handler: Handler,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    Server {
        tls,
        ..Default::default()
    }
    .start(listener, handler, stop)
    .map(drop)
}

impl Server {
    /// Serves `listener` until `stop`, each connection on a thread of its own. Returns at
    /// once, with the accept thread: once `stop` is set, the listener is closed (its port
    /// free), the WebSockets end (within about a second) and the connections are waited
    /// for (up to 3 s) before the thread ends, so joining it is a whole stop (
    /// a host's stop left the port taken and a client's WebSocket keeping the
    /// state).
    pub fn start(
        self,
        listener: TcpListener,
        handler: Handler,
        stop: Arc<AtomicBool>,
    ) -> io::Result<std::thread::JoinHandle<()>> {
        let Server { tls, large, gate } = self;
        serve_on(listener, tls, handler, stop, large, gate)
    }
}

fn serve_on(
    listener: TcpListener,
    tls: Option<Arc<rustls::ServerConfig>>,
    handler: Handler,
    stop: Arc<AtomicBool>,
    large: &'static [(&'static str, usize)],
    gate: Option<Gate>,
) -> io::Result<std::thread::JoinHandle<()>> {
    listener.set_nonblocking(true)?;
    // A panel on 127.0.0.1 answers only to its own address by name: a web page whose name
    // was made to point at 127.0.0.1 (DNS rebinding) is its own origin to the browser, and
    // got past `may_change`. Panels on the LAN are unaffected.
    let handler = match listener.local_addr() {
        Ok(a) if a.ip().is_loopback() => {
            let port = a.port();
            let inner = handler;
            let own: Handler = Arc::new(move |r: Request| {
                if loopback_host(r.header("host"), port) {
                    inner(r)
                } else {
                    Response::json_err("421 Misdirected Request", "wrong host")
                }
            });
            own
        }
        _ => handler,
    };
    // (Each connection's own caps: `connection_caps`.)
    let slots = ConnSlots::new(MAX_CONNECTIONS, usize::MAX);
    let long = ConnSlots::new(MAX_LONG, usize::MAX);
    std::thread::Builder::new()
        .name("idn-web".into())
        .spawn(move || {
            let listener = listener;
            while !stop.load(Ordering::Relaxed) {
                if let Some((s, peer)) = idn_common::net::accept_or_wait(&listener) {
                        // A thread per connection, but only so many at once: a LAN panel
                        // must not be made to hold threads without end (a few kept for
                        // this machine's own). Over its address's cap, told so (without
                        // TLS: a TLS client can't read it).
                        let (total, each) = connection_caps(peer.ip());
                        let slot = match slots.take_with(peer.ip(), total, each) {
                            Ok(slot) => slot,
                            Err(full) => {
                                if full == Full::Address && tls.is_none() {
                                    let _ = s.set_write_timeout(Some(Duration::from_millis(200)));
                                    let _ = (&s).write_all(
                                        b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                    );
                                }
                                drop(s);
                                continue;
                            }
                        };
                        let mut place = Place {
                            peer: peer.ip(),
                            _slot: slot,
                            long: long.clone(),
                        };
                        let (tls, handler, gate, stop) =
                            (tls.clone(), handler.clone(), gate.clone(), stop.clone());
                        let started = std::thread::Builder::new()
                            .name("idn-web-conn".into())
                            .spawn(move || {
                                // Counted out however it ends, a handler's panic included
                                // (32 of those would have closed the panel for good).
                                let _ = connection(
                                    s,
                                    &mut place,
                                    tls,
                                    &handler,
                                    large,
                                    gate.as_ref(),
                                    &stop,
                                );
                            });
                        // (A thread that didn't start dropped its `place` with it.)
                        drop(started);
                    }
            }
            // Stopped: the port free at once, the connections (their WebSockets told by
            // `stop`) waited for.
            drop(listener);
            let end = Instant::now() + STOP_WAIT;
            while slots.held() + long.held() > 0 && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
        })
}

fn connection(
    s: TcpStream,
    place: &mut Place,
    tls: Option<Arc<rustls::ServerConfig>>,
    handler: &Handler,
    large: &'static [(&'static str, usize)],
    gate: Option<&Gate>,
    stop: &Arc<AtomicBool>,
) -> io::Result<()> {
    s.set_nonblocking(false)?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    // The handshake and the request, all within REQUEST_TIME.
    let s = ByDeadline {
        s,
        end: Instant::now() + REQUEST_TIME,
    };
    match tls {
        Some(cfg) => {
            let conn = rustls::ServerConnection::new(cfg).map_err(io::Error::other)?;
            let mut stream = rustls::StreamOwned::new(conn, s);
            match read_request(&mut stream, place.peer, true, large, gate) {
                Ok(r) => {
                    if long_poll(&r) {
                        place.long_lived();
                    }
                    let resp = handler(r);
                    if let Some((run, still)) = taken(&resp) {
                        place.long_lived();
                        resp.write_upgrade(&mut stream)?;
                        let rustls::StreamOwned { conn, sock } = stream;
                        let plain = sock.s;
                        plain.set_read_timeout(Some(events::TICK))?;
                        let io = Box::new(rustls::StreamOwned::new(conn, plain));
                        run(socket(io, until_stopped(still, stop)));
                        return Ok(());
                    }
                    resp.write(&mut stream)?
                }
                Err(e) if refused(&e).is_some() => refuse(&mut stream, &e)?,
                Err(e) => return Err(e),
            }
            stream.conn.send_close_notify();
            let _ = stream.flush();
            Ok(())
        }
        None => {
            let mut stream = s;
            match read_request(&mut stream, place.peer, false, large, gate) {
                Ok(r) => {
                    if long_poll(&r) {
                        place.long_lived();
                    }
                    let resp = handler(r);
                    if let Some((run, still)) = taken(&resp) {
                        place.long_lived();
                        resp.write_upgrade(&mut stream)?;
                        let plain = stream.s;
                        plain.set_read_timeout(Some(events::TICK))?;
                        run(socket(Box::new(plain), until_stopped(still, stop)));
                        return Ok(());
                    }
                    resp.write(&mut stream)
                }
                Err(e) if refused(&e).is_some() => refuse(&mut stream, &e),
                Err(e) => Err(e),
            }
        }
    }
}

/// What keeps a WebSocket going: `still` (when given), and its server not stopped.
fn until_stopped(still: Option<StillAllowed>, stop: &Arc<AtomicBool>) -> Option<StillAllowed> {
    let stop = stop.clone();
    Some(match still {
        Some(still) => Arc::new(move || !stop.load(Ordering::Relaxed) && still()),
        None => Arc::new(move || !stop.load(Ordering::Relaxed)),
    })
}

/// A response's WebSocket to run, once, and what keeps it allowed.
fn taken(resp: &Response) -> Option<(RunSocket, Option<StillAllowed>)> {
    let u = resp.upgrade.as_ref()?;
    Some((u.0.lock_ok().take()?, u.1.clone()))
}

/// An upgraded connection as a server's WebSocket: messages and frames of 1 MiB at most
/// (tungstenite's 64 MiB passed by the bodies' 64 KiB), ended as soon as
/// `still` says it may no longer go on (looked at about once a second).
fn socket(io: Box<dyn Duplex>, still: Option<StillAllowed>) -> WebSocket {
    let io: Box<dyn Duplex> = match still {
        Some(still) => Box::new(Checked {
            io,
            still,
            looked: Instant::now(),
        }),
        None => io,
    };
    let cfg = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(1 << 20))
        .max_frame_size(Some(1 << 20));
    tungstenite::WebSocket::from_raw_socket(io, tungstenite::protocol::Role::Server, Some(cfg))
}

/// A connection that fails once `still` says no (looked at about once a second).
struct Checked {
    io: Box<dyn Duplex>,
    still: StillAllowed,
    looked: Instant,
}

impl Checked {
    fn allowed(&mut self) -> io::Result<()> {
        if self.looked.elapsed() >= Duration::from_secs(1) {
            self.looked = Instant::now();
            if !(self.still)() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the session ended",
                ));
            }
        }
        Ok(())
    }
}

impl Duplex for Checked {
    fn set_waiting(&mut self, on: bool) -> io::Result<()> {
        self.io.set_waiting(on)
    }
}

impl Read for Checked {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        self.allowed()?;
        again_if_interrupted(|| self.io.read(b))
    }
}

impl Write for Checked {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.allowed()?;
        again_if_interrupted(|| self.io.write(b))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.io.flush()
    }
}

/// A request answered without being handled (its body not read): its status and why.
#[derive(Debug)]
struct Refusal(&'static str, String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.1)
    }
}

impl std::error::Error for Refusal {}

fn refusal(status: &'static str, why: impl Into<String>) -> io::Error {
    io::Error::other(Refusal(status, why.into()))
}

/// A request not read whole (a body too large, the gate said no, a length missing or
/// unreadable): answered with its status and why.
fn refused(e: &io::Error) -> Option<&Refusal> {
    e.get_ref()?.downcast_ref::<Refusal>()
}

/// A refused request's answer, its error as the API's errors are (the connection was
/// closed with no answer: an upload in 20 MB pieces got an empty reply).
fn refuse(s: &mut impl Write, e: &io::Error) -> io::Result<()> {
    let Some(Refusal(status, why)) = refused(e) else {
        return Err(io::Error::new(e.kind(), e.to_string()));
    };
    let code = Code::of_status(super::status_number(status));
    let body = serde_json::json!({"ok": false, "error": why, "code": code}).to_string();
    write!(
        s,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    s.flush()
}

pub(super) fn read_request(
    s: &mut impl Read,
    peer: IpAddr,
    tls: bool,
    large: &'static [(&'static str, usize)],
    gate: Option<&Gate>,
) -> io::Result<Request> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    // Each read has its own timeout; this bounds them all (a byte every few seconds
    // kept a connection, and its thread, for hours).
    let deadline = Instant::now() + REQUEST_TIME;
    let late = || {
        (Instant::now() > deadline)
            .then(|| io::Error::new(io::ErrorKind::TimedOut, "request too slow"))
    };
    let head_end = loop {
        if let Some(e) = late() {
            return Err(e);
        }
        let n = s.read(&mut tmp)?;
        if n == 0 {
            return Err(io::Error::other("closed"));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > 16 * 1024 {
            return Err(io::Error::other("request head too large"));
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_owned();
    let target = first.next().unwrap_or("/").to_owned();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (target, String::new()),
    };
    let mut headers: HashMap<String, String> = HashMap::new();
    for (k, v) in lines.filter_map(|l| l.split_once(':')) {
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        // Cookies in several headers (as HTTP/2 splits them, passed on by a proxy) all
        // kept, joined as one; any other header given twice: the last.
        if k == "cookie"
            && let Some(c) = headers.get_mut(&k)
        {
            c.push_str("; ");
            c.push_str(v);
            continue;
        }
        headers.insert(k, v.to_owned());
    }
    // A body's length only by Content-Length: a chunked one was read as empty and handed
    // on as such (nothing here sends one: the clients' bodies all carry their length).
    if headers.contains_key("transfer-encoding") {
        return Err(refusal(
            "411 Length Required",
            "a body only with a Content-Length (not chunked)",
        ));
    }
    let len: usize = match headers.get("content-length") {
        None => 0,
        Some(v) => v
            .parse()
            .map_err(|_| refusal("400 Bad Request", "the Content-Length isn't a number"))?,
    };
    let most = large
        .iter()
        // A whole path segment (`/upload` is not `/uploads`), or below it.
        .find(|(prefix, _)| {
            path.strip_prefix(prefix).is_some_and(|rest| {
                rest.is_empty() || prefix.ends_with('/') || rest.starts_with(['/', '?'])
            })
        })
        .map_or(64 * 1024, |l| l.1);
    if len > most {
        return Err(refusal(
            "413 Payload Too Large",
            format!("a body of {len} bytes: at most {most} here (send it in smaller pieces)"),
        ));
    }
    if len > SMALL_BODY
        && let Some(g) = gate
    {
        let head = Request {
            method: method.clone(),
            path: path.clone(),
            query: query.clone(),
            headers: headers.clone(),
            body: Vec::new(),
            peer,
            tls,
        };
        // Not in a session: 401, the one "not logged in" status.
        if !g(&head) {
            return Err(refusal(
                "401 Unauthorized",
                "log in first (a body this large only in a session)",
            ));
        }
    }
    // The body (one that passed the size and the gate): the request's time plus a second
    // a megabyte, so a large one (a 64 MiB restore) arrives over a slow link too.
    let body_deadline = Instant::now() + REQUEST_TIME + Duration::from_secs(len as u64 / 1_000_000);
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        if Instant::now() > body_deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "request too slow"));
        }
        let n = s.read(&mut tmp)?;
        // Ended before its length: not handed on as if whole (the connection is closed).
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the body ended before its length",
            ));
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(len);
    Ok(Request {
        method,
        path,
        query,
        headers,
        body,
        peer,
        tls,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(raw: &[u8]) -> io::Result<Request> {
        read_request(
            &mut &raw[..],
            "127.0.0.1".parse().unwrap(),
            false,
            &[],
            None,
        )
    }

    #[test]
    fn a_body_whole_or_refused() {
        let r = read(b"POST /a HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc").unwrap();
        assert_eq!(r.body, b"abc");
        // Cut short: an error, not a shorter body.
        let e = read(b"POST /a HTTP/1.1\r\nContent-Length: 10\r\n\r\nabc").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
        assert!(refused(&e).is_none(), "closed, not answered");
        // Chunked: 411, not an empty body.
        let chunked = b"POST /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        let e = read(chunked).unwrap_err();
        assert_eq!(refused(&e).unwrap().0, "411 Length Required");
        // A length that isn't one: 400, not 0.
        let e = read(b"POST /a HTTP/1.1\r\nContent-Length: 3x\r\n\r\nabc").unwrap_err();
        assert_eq!(refused(&e).unwrap().0, "400 Bad Request");
        let e = read(b"POST /a HTTP/1.1\r\nContent-Length: 70000\r\n\r\n").unwrap_err();
        assert_eq!(refused(&e).unwrap().0, "413 Payload Too Large");
        // Answered as JSON.
        let mut out = Vec::new();
        refuse(&mut out, &e).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("HTTP/1.1 413 "), "{out}");
        assert!(out.contains(r#""ok":false"#), "{out}");
    }

    #[test]
    fn peers_are_counted_by_host() {
        use super::super::limits::address_key;
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        // IPv6 by its /64: two addresses of one host, one count.
        let one = address_key(ip("2001:db8:1:2::5"));
        assert_eq!(one, address_key(ip("2001:db8:1:2:a:b:c:d")));
        assert_ne!(one, address_key(ip("2001:db8:1:3::5")));
        // IPv4, mapped or not, as it is.
        assert_eq!(address_key(ip("::ffff:192.0.2.7")), ip("192.0.2.7"));
        assert_eq!(address_key(ip("192.0.2.7")), ip("192.0.2.7"));
        // This machine's own may take the slots kept for it, any number from its
        // address; others may not.
        for own in ["127.0.0.1", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(connection_caps(ip(own)), (MAX_CONNECTIONS, usize::MAX));
        }
        assert_eq!(
            connection_caps(ip("192.0.2.7")),
            (MAX_CONNECTIONS - LOOPBACK_RESERVED, MAX_PER_ADDRESS)
        );
        // Counted together, one address held to its cap, the rest to theirs.
        let slots = ConnSlots::new(MAX_CONNECTIONS, usize::MAX);
        let lan = ip("192.0.2.7");
        let (t, e) = connection_caps(lan);
        let held: Vec<_> = (0..MAX_PER_ADDRESS)
            .map(|_| slots.take_with(lan, t, e).unwrap())
            .collect();
        assert_eq!(slots.take_with(lan, t, e).err(), Some(Full::Address));
        let lo = ip("127.0.0.1");
        let (t, e) = connection_caps(lo);
        let own: Vec<_> = (0..MAX_CONNECTIONS - MAX_PER_ADDRESS)
            .map(|_| slots.take_with(lo, t, e).unwrap())
            .collect();
        assert_eq!(slots.take_with(lo, t, e).err(), Some(Full::All));
        assert_eq!(slots.held(), MAX_CONNECTIONS);
        drop((held, own));
        assert_eq!(slots.held(), 0);
    }

    #[test]
    fn long_lived_connections_leave_the_short_ones_their_places() {
        let peer: IpAddr = "192.0.2.7".parse().unwrap();
        let slots = ConnSlots::new(MAX_CONNECTIONS, usize::MAX);
        let long = ConnSlots::new(MAX_LONG, usize::MAX);
        let place = || {
            let (t, e) = connection_caps(peer);
            let slot = slots.take_with(peer, t, e).ok()?;
            Some(Place {
                peer,
                _slot: slot,
                long: long.clone(),
            })
        };
        // More panels than an address has short places: none is refused.
        let open: Vec<_> = (0..MAX_LONG_PER_ADDRESS)
            .map(|_| {
                let mut p = place().expect("a short place");
                p.long_lived();
                p
            })
            .collect();
        assert_eq!((slots.held(), long.held()), (0, MAX_LONG_PER_ADDRESS));
        // One more keeps its short place.
        let mut more = place().unwrap();
        more.long_lived();
        assert_eq!((slots.held(), long.held()), (1, MAX_LONG_PER_ADDRESS));
        drop((open, more));
        assert_eq!((slots.held(), long.held()), (0, 0));
        // What is a long poll.
        let get = |t: &str| read(format!("GET {t} HTTP/1.1\r\n\r\n").as_bytes()).unwrap();
        assert!(long_poll(&get("/api/v1/state?after=12")));
        assert!(!long_poll(&get("/api/v1/state")));
    }

    /// A server on loopback with `handler`: its address, and what stops it.
    fn on_loopback(handler: Handler) -> (std::net::SocketAddr, Arc<AtomicBool>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        serve(l, None, handler, stop.clone()).unwrap();
        (at, stop)
    }

    /// The answer to a request of these lines (the first, then the headers) and `body`.
    fn ask(at: std::net::SocketAddr, lines: &[&str], body: &str) -> String {
        let mut s = TcpStream::connect(at).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let head = lines.join("\r\n");
        write!(s, "{head}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    /// A panel on 127.0.0.1 handles nothing that names another host (a web page whose name
    /// was made to point there), nor what names none.
    #[test]
    fn a_loopback_server_refuses_another_host() {
        let handled = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = handled.clone();
        let (at, stop) = on_loopback(Arc::new(move |_| {
            n.fetch_add(1, Ordering::SeqCst);
            Response::json("{}")
        }));
        let get = "GET / HTTP/1.1";
        let evil = format!("Host: evil.example:{}", at.port());
        let r = ask(at, &[get, &evil], "");
        assert!(r.starts_with("HTTP/1.1 421 "), "{r}");
        let r = ask(at, &[get], "");
        assert!(r.starts_with("HTTP/1.1 421 "), "{r}");
        assert_eq!(handled.load(Ordering::SeqCst), 0);
        let r = ask(at, &[get, &format!("Host: {at}")], "");
        assert!(r.starts_with("HTTP/1.1 200 "), "{r}");
        assert_eq!(handled.load(Ordering::SeqCst), 1);
        stop.store(true, Ordering::Relaxed);
    }

    /// A push channel opened with a login ends soon after its logout, by itself; one of
    /// another login goes on.
    #[test]
    fn an_open_channel_ends_with_its_session() {
        let gate =
            crate::PasswordGate::new("open sesame", Duration::from_secs(60), "t_cookie", "X-Test")
                .unwrap();
        let commands = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = commands.clone();
        let (at, stop) = on_loopback(Arc::new(move |r| {
            crate::lan::front(Some(&gate), r, &|_| {}, |r, _| {
                let n = n.clone();
                Response::websocket(&r, move |ws| {
                    events::run(
                        ws,
                        || Vec::<String>::new().into(),
                        |_| {
                            n.fetch_add(1, Ordering::SeqCst);
                            None
                        },
                    )
                })
            })
        }));
        let host = format!("Host: {at}");
        let login = || {
            let lines = ["POST /api/v1/login HTTP/1.1", &host, "X-Test: 1"];
            let r = ask(at, &lines, r#"{"password":"open sesame"}"#);
            let set = r.lines().find_map(|l| l.strip_prefix("Set-Cookie: "));
            let cookie = set.unwrap_or_else(|| panic!("{r}")).split(';').next();
            format!("Cookie: {}", cookie.unwrap())
        };
        let open = |cookie: &str| {
            let mut s = TcpStream::connect(at).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            write!(
                s,
                "GET /api/v1/events HTTP/1.1\r\n{host}\r\n{cookie}\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n\
                 Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
            )
            .unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                let mut b = [0u8; 1];
                s.read_exact(&mut b).unwrap();
                head.push(b[0]);
            }
            assert!(head.starts_with(b"HTTP/1.1 101 "));
            s
        };
        // A text message `{}` (masked with zeros, as a client must mask).
        let command = |s: &mut TcpStream| {
            let _ = s.write_all(&[0x81, 0x82, 0, 0, 0, 0, b'{', b'}']);
        };
        let ran = |n: usize| {
            idn_common::testing::wait_for("the command", Duration::from_secs(5), || {
                commands.load(Ordering::SeqCst) == n
            });
        };
        let (cookie, other) = (login(), login());
        let (mut s, mut kept) = (open(&cookie), open(&other));
        command(&mut s);
        ran(1);
        let lines = ["POST /api/v1/logout HTTP/1.1", &host, "X-Test: 1", &cookie];
        let r = ask(at, &lines, "");
        assert!(r.starts_with("HTTP/1.1 200 "), "{r}");
        // (Looked at about once a second; long before the channel's quiet limit.)
        let since = Instant::now();
        let end = s.read_to_end(&mut Vec::new());
        let waited = matches!(&end, Err(e) if matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
        assert!(
            !waited && since.elapsed() < Duration::from_secs(8),
            "still open after {:?}: {end:?}",
            since.elapsed()
        );
        command(&mut s);
        command(&mut kept);
        ran(2);
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(commands.load(Ordering::SeqCst), 2, "one of a login ended");
        stop.store(true, Ordering::Relaxed);
    }
}
