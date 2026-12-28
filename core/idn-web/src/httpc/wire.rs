//! One connection's exchange as it goes over the wire: the request's body sent a slice at a
//! time ([`send`]), the answer's head read ([`read_answer`], the one reader of heads here),
//! its body left to be read as it comes ([`Body`]).

use super::{Answer, STOPPED, bad, too_long};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The size of a slice: a request's body is sent, and an answer's read, this much at a time
/// at most.
pub const STEP: usize = 64 << 10;

/// The most an answer's status line and headers may be, together.
const HEAD_MAX: usize = 64 << 10;

/// How long one read waits before a stop is looked at.
pub(super) const STOP_STEP: Duration = Duration::from_millis(100);

/// What ends a request while its answer is waited for: lent to it, or shared with it (a
/// connection that may be kept outlives its caller).
pub(super) enum Stop<'s> {
    Lent(&'s AtomicBool),
    Shared(Arc<AtomicBool>),
}

impl Stop<'_> {
    fn is_set(&self) -> bool {
        match self {
            Stop::Lent(s) => s.load(Ordering::Relaxed),
            Stop::Shared(s) => s.load(Ordering::Relaxed),
        }
    }
}

fn cut() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "http: the answer was cut off")
}

/// A connection whose reads go on through short timeouts until the whole `timeout` has
/// passed with nothing, or `stop` is set; without a `stop`, a connection as it is.
/// (A stop is told as `Other` "stopped" here, made `Interrupted` by
/// [`super::download_with`]: `Interrupted` from a transport means "read again" to TLS, which
/// would go round for good. The time with nothing counts across reads.)
pub(super) struct Patient<'s> {
    pub inner: TcpStream,
    pub stop: Option<Stop<'s>>,
    pub timeout: Duration,
    pub heard: Instant,
    /// When the request under way must be over ([`super::Ask::until`]).
    pub until: Option<Instant>,
}

/// The error of a request that isn't over when it must be ([`super::Ask::until`]).
pub(super) fn too_late() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "http: no whole answer in time")
}

/// The other side said nothing for `timeout`: told as that (the system's own words for it,
/// "resource temporarily unavailable", say nothing to a person).
fn silent(timeout: Duration) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("http: no answer for {} s", timeout.as_secs().max(1)),
    )
}

impl Patient<'_> {
    /// The next read or write waits no longer than what is left; an error once nothing is.
    fn in_time(&self) -> io::Result<()> {
        let Some(until) = self.until else {
            return Ok(());
        };
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(too_late());
        }
        let wait = left.min(self.timeout).max(Duration::from_millis(1));
        // (With a stop: a short step at a time.)
        let read = match self.stop {
            Some(_) => wait.min(STOP_STEP),
            None => wait,
        };
        self.inner.set_read_timeout(Some(read))?;
        self.inner.set_write_timeout(Some(wait))
    }
}

impl Read for Patient<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            self.in_time()?;
            match self.inner.read(buf) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    if self.stop.as_ref().is_some_and(Stop::is_set) {
                        return Err(io::Error::other(STOPPED));
                    }
                    // (Read in steps only with a stop or an end set: otherwise one read
                    // waited the whole time.)
                    let stepped = self.stop.is_some() || self.until.is_some();
                    if !stepped || self.heard.elapsed() >= self.timeout {
                        return Err(silent(self.timeout));
                    }
                }
                Ok(n) => {
                    self.heard = Instant::now();
                    return Ok(n);
                }
                r => return r,
            }
        }
    }
}

impl Write for Patient<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.in_time()?;
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A connection, in the clear or under TLS.
pub(super) enum Conn<'s> {
    Plain(Patient<'s>),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, Patient<'s>>>),
    /// What a server would have said.
    #[cfg(test)]
    Script(io::Cursor<Vec<u8>>),
}

impl Read for Conn<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(buf),
            Conn::Tls(s) => s.read(buf),
            #[cfg(test)]
            Conn::Script(s) => s.read(buf),
        }
    }
}

impl Write for Conn<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(buf),
            Conn::Tls(s) => s.write(buf),
            #[cfg(test)]
            Conn::Script(_) => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Tls(s) => s.flush(),
            #[cfg(test)]
            Conn::Script(_) => Ok(()),
        }
    }
}

/// A connection and what was read of it ahead.
pub(super) type Link<'s> = BufReader<Conn<'s>>;

/// The next request on `link` waits up to `timeout` for each read, must be over by `until`, and
/// ends once `stop` is set; `None`: it has no such end (whatever the one before it had).
pub(super) fn end_at<'s>(
    link: &mut Link<'s>,
    timeout: Duration,
    until: Option<Instant>,
    stop: Option<Stop<'s>>,
) {
    let p = match link.get_mut() {
        Conn::Plain(p) => p,
        Conn::Tls(s) => &mut s.sock,
        #[cfg(test)]
        Conn::Script(_) => return,
    };
    p.timeout = timeout;
    p.until = until;
    if stop.is_some() {
        // (Left as it was, the read ends at its timeout all the same.)
        let _ = p.inner.set_read_timeout(Some(STOP_STEP.min(timeout)));
    }
    p.stop = stop;
    p.heard = Instant::now();
}

/// Whether `link`, on which nothing is asked, is still open with nothing come on it, made
/// ready for a request that waits up to `timeout`. (A server that ended it, or said something
/// unasked, is found here, before anything is sent.)
pub(super) fn is_quiet(link: &Link<'_>, timeout: Duration) -> bool {
    let tcp = match link.get_ref() {
        Conn::Plain(p) => &p.inner,
        // (Not when more was read than the answer, or TLS's closing notice.)
        Conn::Tls(s) if s.conn.wants_read() => &s.sock.inner,
        Conn::Tls(_) => return false,
        #[cfg(test)]
        Conn::Script(_) => return false,
    };
    if !link.buffer().is_empty() || tcp.set_nonblocking(true).is_err() {
        return false;
    }
    let nothing =
        matches!(tcp.peek(&mut [0u8; 1]), Err(e) if e.kind() == io::ErrorKind::WouldBlock);
    nothing
        && tcp.set_nonblocking(false).is_ok()
        && tcp.set_read_timeout(Some(timeout)).is_ok()
        && tcp.set_write_timeout(Some(timeout)).is_ok()
}

/// Why a request didn't get an answer.
pub(super) enum Fail {
    /// Its caller ended it, with this error of its own.
    Caller(io::Error),
    /// The connection failed.
    Link(io::Error),
}

impl From<Fail> for io::Error {
    fn from(f: Fail) -> io::Error {
        match f {
            Fail::Caller(e) | Fail::Link(e) => e,
        }
    }
}

/// Sends a request: its `head` (whole, with the blank line that ends it) and its `body`, a
/// slice of up to [`STEP`] at a time. `sent` is told the bytes of each as it goes, its error
/// ending the request there; `told` is how many it was told of: those of a request sent
/// a second time are told as 0.
pub(super) fn send(
    link: &mut Link<'_>,
    head: &str,
    body: Option<&[u8]>,
    told: &mut usize,
    sent: &mut dyn FnMut(usize) -> io::Result<()>,
) -> Result<(), Fail> {
    let conn = link.get_mut();
    conn.write_all(head.as_bytes()).map_err(Fail::Link)?;
    let mut gone = 0;
    for slice in body.unwrap_or_default().chunks(STEP) {
        conn.write_all(slice).map_err(Fail::Link)?;
        gone += slice.len();
        let new = gone.saturating_sub(*told);
        *told += new;
        sent(new).map_err(Fail::Caller)?;
    }
    conn.flush().map_err(Fail::Link)
}

/// Waits for the first byte of an answer, which stays to be read.
pub(super) fn wait_answer(link: &mut Link<'_>) -> Result<(), Fail> {
    loop {
        match link.fill_buf() {
            Ok([]) => return Err(Fail::Link(cut())),
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Fail::Link(e)),
        }
    }
}

/// Takes a connection whose answer was read whole.
pub(super) type Keep<'s> = Box<dyn FnOnce(Link<'s>) + Send + 's>;

/// An answer whose body is still to be read ([`super::open`]).
pub struct Opened<'s> {
    pub status: u16,
    /// The headers in the order they came, names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Body<'s>,
}

/// (Its status only: a header may hold a key.)
impl std::fmt::Debug for Opened<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opened")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl Opened<'_> {
    /// The first header `name` (given in lower case).
    pub fn header(&self, name: &str) -> Option<&str> {
        header(&self.headers, name)
    }

    /// The answer with its whole body, of up to `limit` bytes: a longer one is refused while
    /// it is read, one cut short is an error of kind `UnexpectedEof`.
    pub fn whole(mut self, limit: usize) -> io::Result<Answer> {
        let mut body = Vec::new();
        Read::take(&mut self.body, (limit as u64).saturating_add(1)).read_to_end(&mut body)?;
        if body.len() > limit {
            return Err(too_long(limit));
        }
        Ok(Answer {
            status: self.status,
            headers: self.headers,
            body,
        })
    }

    /// The answer with up to `limit` bytes of its body read (the rest is left): a small
    /// result's text, or a refusal's (of which what could be read is kept, even when the
    /// connection then failed).
    pub fn small(mut self, limit: usize) -> io::Result<Answer> {
        let mut body = Vec::new();
        let read = Read::take(&mut self.body, limit as u64).read_to_end(&mut body);
        if (200..300).contains(&self.status) {
            read?;
        }
        Ok(Answer {
            status: self.status,
            headers: self.headers,
            body,
        })
    }
}

/// The first of `headers` called `name` (in lower case, as they are).
pub(super) fn header<'h>(headers: &'h [(String, String)], name: &str) -> Option<&'h str> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// One line of an answer's head, without its line end; `budget` is what the head may
/// still take.
fn line(r: &mut Link<'_>, budget: &mut usize) -> io::Result<String> {
    let mut raw = Vec::new();
    Read::take(&mut *r, *budget as u64 + 1).read_until(b'\n', &mut raw)?;
    if raw.len() > *budget {
        return Err(bad("the answer's head is too long"));
    }
    if !raw.ends_with(b"\n") {
        return Err(cut());
    }
    *budget -= raw.len();
    raw.pop();
    if raw.ends_with(b"\r") {
        raw.pop();
    }
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

/// Reads an answer's head from `link`, leaving its body to be read. `head_only`: the answer
/// to a `HEAD`, which carries no body whatever its length says. `keep` gets the connection
/// once the body was read to its end, when another request may go over it.
pub(super) fn read_answer<'s>(
    mut link: Link<'s>,
    head_only: bool,
    keep: Option<Keep<'s>>,
) -> io::Result<Opened<'s>> {
    let mut budget = HEAD_MAX;
    loop {
        let status_line = line(&mut link, &mut budget)?;
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .filter(|_| status_line.starts_with("HTTP/"))
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| bad("the answer has no status"))?;
        let mut headers: Vec<(String, String)> = Vec::new();
        loop {
            let l = line(&mut link, &mut budget)?;
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                headers.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
            }
        }
        // (An interim answer, `100 Continue`, comes before the real one.)
        if (100..200).contains(&status) {
            continue;
        }
        let chunked = is_chunked(&headers);
        let length = match header(&headers, "content-length") {
            Some(n) => Some(
                n.parse::<u64>()
                    .map_err(|_| bad("the answer's length isn't a number"))?,
            ),
            None => None,
        };
        let framing = if head_only || status == 204 || status == 304 {
            Framing::Length(0)
        } else if chunked {
            Framing::Chunked { left: 0 }
        } else if let Some(n) = length {
            Framing::Length(n)
        } else {
            Framing::ToEnd
        };
        // (HTTP/1.0 ends a connection with its answer.)
        let goes_on = status_line.starts_with("HTTP/1.1")
            && !headers
                .iter()
                .any(|(k, v)| k == "connection" && v.to_ascii_lowercase().contains("close"));
        let empty = matches!(framing, Framing::Length(0));
        let mut body = Body {
            link: Some(link),
            framing,
            keep: keep.filter(|_| goes_on),
        };
        if empty {
            body.end();
        }
        return Ok(Opened {
            status,
            headers,
            body,
        });
    }
}

/// Whether an answer with these headers comes in chunks.
pub(super) fn is_chunked(headers: &[(String, String)]) -> bool {
    header(headers, "transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
}

/// How an answer's body is told to have ended.
enum Framing {
    /// By its length: the bytes still to come.
    Length(u64),
    /// In chunks: the bytes left of the current one.
    Chunked { left: u64 },
    /// By the connection's end (a TLS connection's only with its closing notice).
    ToEnd,
}

/// An answer's body, read as it comes. A body cut short is an error of kind
/// `UnexpectedEof`, never an early end.
pub struct Body<'s> {
    /// `None` once the body has ended.
    link: Option<Link<'s>>,
    framing: Framing,
    keep: Option<Keep<'s>>,
}

impl Body<'_> {
    /// The body has ended: its connection is kept or closed.
    fn end(&mut self) {
        if let (Some(link), Some(keep)) = (self.link.take(), self.keep.take()) {
            keep(link);
        }
    }
}

impl Read for Body<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(link) = self.link.as_mut().filter(|_| !buf.is_empty()) else {
            return Ok(0);
        };
        let (n, ended) = match &mut self.framing {
            Framing::Length(left) => {
                let n = some_of(link, buf, *left)?;
                *left -= n as u64;
                (n, *left == 0)
            }
            Framing::Chunked { left } => {
                if *left == 0 {
                    let mut budget = HEAD_MAX;
                    let size_line = line(link, &mut budget)?;
                    *left =
                        u64::from_str_radix(size_line.split(';').next().unwrap_or("").trim(), 16)
                            .map_err(|_| bad("a chunk's size isn't a number"))?;
                    if *left == 0 {
                        // (Trailers, if any, up to the blank line that ends them. A
                        // connection that ends before it has given the whole body.)
                        loop {
                            match line(link, &mut budget) {
                                Ok(l) if l.is_empty() => break,
                                Ok(_) => {}
                                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                                    self.keep = None;
                                    break;
                                }
                                Err(e) => return Err(e),
                            }
                        }
                        self.end();
                        return Ok(0);
                    }
                }
                let n = some_of(link, buf, *left)?;
                *left -= n as u64;
                if *left == 0 {
                    let mut crlf = [0u8; 2];
                    link.read_exact(&mut crlf)?;
                    if crlf != *b"\r\n" {
                        return Err(bad("a chunk isn't ended as it should be"));
                    }
                }
                (n, false)
            }
            Framing::ToEnd => return link.read(buf),
        };
        if ended {
            self.end();
        }
        Ok(n)
    }
}

/// Reads into `buf` some of the `left` bytes still to come (more than 0); none is a body cut
/// short.
fn some_of(link: &mut Link<'_>, buf: &mut [u8], left: u64) -> io::Result<usize> {
    let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
    match link.read(&mut buf[..want])? {
        0 => Err(cut()),
        n => Ok(n),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(raw: &[u8], head_only: bool) -> io::Result<Opened<'static>> {
        let link = BufReader::new(Conn::Script(io::Cursor::new(raw.to_vec())));
        read_answer(link, head_only, None)
    }

    fn body_of(mut a: Opened<'_>) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        a.body.read_to_end(&mut out)?;
        Ok(out)
    }

    #[test]
    fn an_answer_is_read_as_it_comes() {
        // By its length; header names in lower case.
        let a = answer(
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nETag: \"x\"\r\n\r\nhello and more",
            false,
        )
        .unwrap();
        assert_eq!(a.status, 200);
        assert_eq!(a.header("etag"), Some("\"x\""));
        assert_eq!(body_of(a).unwrap(), b"hello");
        // In chunks, after an interim answer, with trailers.
        let a = answer(
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 206 Partial Content\r\n\
              Transfer-Encoding: chunked\r\n\r\n3;x=y\r\nabc\r\n2\r\nde\r\n0\r\nT: 1\r\n\r\n",
            false,
        )
        .unwrap();
        assert_eq!(a.status, 206);
        assert_eq!(body_of(a).unwrap(), b"abcde");
        // A HEAD's answer has no body, whatever its length says; nor has a 204's.
        let a = answer(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n", true).unwrap();
        assert_eq!(body_of(a).unwrap(), b"");
        let a = answer(b"HTTP/1.1 204 No Content\r\n\r\n", false).unwrap();
        assert_eq!(body_of(a).unwrap(), b"");
        // To the connection's end when no length is given.
        let a = answer(b"HTTP/1.1 200 OK\r\n\r\nall of it", false).unwrap();
        assert_eq!(body_of(a).unwrap(), b"all of it");
        // Cut short: an error, never an early end.
        let a = answer(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort", false).unwrap();
        assert_eq!(body_of(a).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        let a = answer(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab",
            false,
        )
        .unwrap();
        assert_eq!(body_of(a).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert!(answer(b"HTTP/1.1 200 OK\r\nContent-Le", false).is_err());
        assert!(answer(b"garbage\r\n\r\n", false).is_err());
        assert!(answer(b"HTTP/1.1 200 OK\r\nContent-Length: x\r\n\r\n", false).is_err());
        // A head without an end.
        let endless = [b"HTTP/1.1 200 OK\r\nA: ".to_vec(), vec![b'x'; HEAD_MAX]].concat();
        let e = answer(&endless, false).unwrap_err();
        assert!(e.to_string().contains("too long"), "{e}");
    }

    #[test]
    fn a_body_is_taken_whole_or_a_little_of_it() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(answer(raw, false).unwrap().whole(5).unwrap().body, b"hello");
        let e = answer(raw, false).unwrap().whole(4).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert_eq!(answer(raw, false).unwrap().small(4).unwrap().body, b"hell");
        // Cut short: what came of a refusal is kept, a success is none.
        let refused = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 50\r\n\r\n<Code>No</Code>";
        assert!(answer(refused, false).unwrap().whole(99).is_err());
        let a = answer(refused, false).unwrap().small(99).unwrap();
        assert_eq!(
            (a.status, a.body.as_slice()),
            (403, &b"<Code>No</Code>"[..])
        );
        let short = b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nhello";
        assert!(answer(short, false).unwrap().small(99).is_err());
    }

    /// A connection is given back once its answer was read to the end, when the answer says
    /// nothing against it.
    #[test]
    fn a_connection_is_given_back_at_the_bodys_end() {
        use std::sync::Arc;
        let given = |raw: &[u8], read: usize| {
            let got = Arc::new(AtomicBool::new(false));
            let g = got.clone();
            let keep: Keep<'static> = Box::new(move |_| g.store(true, Ordering::Relaxed));
            let link = BufReader::new(Conn::Script(io::Cursor::new(raw.to_vec())));
            let mut a = read_answer(link, false, Some(keep)).unwrap();
            let mut buf = vec![0u8; read];
            let _ = a.body.read_exact(&mut buf);
            // (In chunks, the end is a read of its own.)
            if read > 5 {
                let _ = a.body.read(&mut buf);
            }
            got.load(Ordering::Relaxed)
        };
        let five = "Content-Length: 5\r\n\r\nhello";
        assert!(given(format!("HTTP/1.1 200 OK\r\n{five}").as_bytes(), 5));
        assert!(!given(format!("HTTP/1.1 200 OK\r\n{five}").as_bytes(), 4));
        assert!(!given(format!("HTTP/1.0 200 OK\r\n{five}").as_bytes(), 5));
        assert!(!given(
            format!("HTTP/1.1 200 OK\r\nConnection: Close\r\n{five}").as_bytes(),
            5
        ));
        assert!(given(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n", 0));
        let chunks = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nhello!\r\n0\r\n";
        assert!(given(format!("{chunks}\r\n").as_bytes(), 6));
        assert!(
            !given(chunks.as_bytes(), 6),
            "ended by the connection's end"
        );
        assert!(!given(b"HTTP/1.1 200 OK\r\n\r\nhello!", 6));
    }
}
