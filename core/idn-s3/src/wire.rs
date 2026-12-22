//! One request over a connection of its own (HTTP/1.1) whose body is sent in slices and
//! whose answer's body is read as it comes: a transfer is told of its progress as it goes
//! (a caller that waits there slows it down), and an object of any size passes through a
//! buffer of [`STEP`] bytes.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

/// The size of a slice: a body is sent, and an answer read, this much at a time at most.
pub(crate) const STEP: usize = 64 << 10;

/// The most an answer's status line and headers may be, together.
const HEAD_MAX: usize = 64 << 10;

fn bad(m: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("object store: {m}"))
}

fn cut() -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "object store: the answer was cut off",
    )
}

/// A transport error, said as the store's.
fn ctx(e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("object store: {e}"))
}

/// A connection, in the clear or under TLS.
enum Conn {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(buf),
            Conn::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(buf),
            Conn::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Tls(s) => s.flush(),
        }
    }
}

/// Where a request goes and how.
pub(crate) struct To<'a> {
    /// `host[:port]`, as the `Host` header says it.
    pub authority: &'a str,
    /// The TLS settings for an `https` store; `None`: in the clear.
    pub tls: Option<&'a Arc<rustls::ClientConfig>>,
    /// How long a connection may take, and one read or write may wait.
    pub timeout: Duration,
}

/// A connection to the first of the host's addresses that answers.
fn connect(to: &To<'_>) -> io::Result<Conn> {
    let (host, port) = idn_common::net::split_host(to.authority);
    let port = port.unwrap_or(if to.tls.is_some() { 443 } else { 80 });
    let mut last = None;
    for addr in (host, port).to_socket_addrs().map_err(ctx)? {
        let tcp = match TcpStream::connect_timeout(&addr, to.timeout) {
            Ok(t) => t,
            Err(e) => {
                last = Some(e);
                continue;
            }
        };
        tcp.set_read_timeout(Some(to.timeout)).map_err(ctx)?;
        tcp.set_write_timeout(Some(to.timeout)).map_err(ctx)?;
        let _ = tcp.set_nodelay(true);
        return match to.tls {
            None => Ok(Conn::Plain(tcp)),
            Some(cfg) => {
                let name = rustls::pki_types::ServerName::try_from(host.to_owned())
                    .map_err(|e| bad(format!("{host}: {e}")))?;
                let conn = rustls::ClientConnection::new(cfg.clone(), name).map_err(bad)?;
                Ok(Conn::Tls(Box::new(rustls::StreamOwned::new(conn, tcp))))
            }
        };
    }
    Err(last.map_or_else(|| bad(format!("{host}: no address")), ctx))
}

/// Sends a request and reads its answer's head. `head`: the request line and the headers,
/// each line ended by `\r\n`, without the blank line that ends them (a `Content-Length`
/// is added for a `body`). `sent` is told the bytes of `body` sent, a slice of up to
/// [`STEP`] at a time, as each goes; an error from it ends the request there and is
/// returned as it is.
pub(crate) fn exchange(
    to: &To<'_>,
    head: &str,
    body: Option<&[u8]>,
    sent: &mut dyn FnMut(usize) -> io::Result<()>,
) -> io::Result<Answer> {
    let mut conn = connect(to)?;
    let mut req = String::from(head);
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    conn.write_all(req.as_bytes()).map_err(ctx)?;
    for slice in body.unwrap_or_default().chunks(STEP) {
        conn.write_all(slice).map_err(ctx)?;
        sent(slice.len())?;
    }
    conn.flush().map_err(ctx)?;
    let head_only = head.starts_with("HEAD ");
    read_answer(Box::new(BufReader::with_capacity(STEP, conn)), head_only)
}

/// An answer whose body is still to be read.
pub(crate) struct Answer {
    pub status: u16,
    /// The headers in the order they came, names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

impl Answer {
    /// The first header `name` (given in lower case).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// The answer with up to `limit` bytes of its body read (the rest is left): a small
    /// result's text, or a refusal's (of which what could be read is kept, even when the
    /// connection then failed).
    pub fn small(mut self, limit: usize) -> io::Result<idn_web::httpc::Answer> {
        let mut body = Vec::new();
        let read = Read::take(&mut self.body, limit as u64).read_to_end(&mut body);
        if read.is_err() && (200..300).contains(&self.status) {
            read?;
        }
        Ok(idn_web::httpc::Answer {
            status: self.status,
            headers: self.headers,
            body,
        })
    }
}

/// One line of an answer's head, without its line end; `budget` is what the head may
/// still take.
fn line(r: &mut dyn BufRead, budget: &mut usize) -> io::Result<String> {
    let mut raw = Vec::new();
    Read::take(&mut *r, *budget as u64 + 1)
        .read_until(b'\n', &mut raw)
        .map_err(ctx)?;
    if raw.is_empty() {
        return Err(cut());
    }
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

/// Reads an answer's head from `r`, leaving its body to be read. `head_only`: the answer
/// to a `HEAD`, which carries no body whatever its length says.
pub(crate) fn read_answer(mut r: Box<dyn BufRead>, head_only: bool) -> io::Result<Answer> {
    let mut budget = HEAD_MAX;
    loop {
        let status_line = line(&mut *r, &mut budget)?;
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .filter(|_| status_line.starts_with("HTTP/"))
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| bad("the answer has no status"))?;
        let mut headers = Vec::new();
        loop {
            let l = line(&mut *r, &mut budget)?;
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
        let find = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        let chunked =
            find("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        let length = match find("content-length") {
            Some(n) => Some(
                n.parse::<u64>()
                    .map_err(|_| bad("the answer's length isn't a number"))?,
            ),
            None => None,
        };
        let framing = if head_only || status == 204 || status == 304 {
            Framing::Length(0)
        } else if chunked {
            Framing::Chunked {
                left: 0,
                end: false,
            }
        } else if let Some(n) = length {
            Framing::Length(n)
        } else {
            Framing::ToEnd
        };
        return Ok(Answer {
            status,
            headers,
            body: Body { r, framing },
        });
    }
}

/// How an answer's body is told to have ended.
enum Framing {
    /// By its length: the bytes still to come.
    Length(u64),
    /// In chunks: the bytes left of the current one, and whether the last has come.
    Chunked { left: u64, end: bool },
    /// By the connection's end (a TLS connection's only with its closing notice).
    ToEnd,
}

/// An answer's body, read as it comes. A body cut short is an error of kind
/// `UnexpectedEof`, never an early end.
pub(crate) struct Body {
    r: Box<dyn BufRead>,
    framing: Framing,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match &mut self.framing {
            Framing::Length(left) => {
                if *left == 0 {
                    return Ok(0);
                }
                let want = buf.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
                let n = self.r.read(&mut buf[..want]).map_err(ctx)?;
                if n == 0 {
                    return Err(cut());
                }
                *left -= n as u64;
                Ok(n)
            }
            Framing::Chunked { left, end } => {
                if *end {
                    return Ok(0);
                }
                if *left == 0 {
                    let mut budget = HEAD_MAX;
                    let size_line = line(&mut *self.r, &mut budget)?;
                    let size =
                        u64::from_str_radix(size_line.split(';').next().unwrap_or("").trim(), 16)
                            .map_err(|_| bad("a chunk's size isn't a number"))?;
                    if size == 0 {
                        // (Trailers, if any, up to the blank line that ends them.)
                        while !line(&mut *self.r, &mut budget)?.is_empty() {}
                        *end = true;
                        return Ok(0);
                    }
                    *left = size;
                }
                let want = buf.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
                let n = self.r.read(&mut buf[..want]).map_err(ctx)?;
                if n == 0 {
                    return Err(cut());
                }
                *left -= n as u64;
                if *left == 0 {
                    let mut crlf = [0u8; 2];
                    self.r.read_exact(&mut crlf).map_err(|e| {
                        if e.kind() == io::ErrorKind::UnexpectedEof {
                            cut()
                        } else {
                            ctx(e)
                        }
                    })?;
                    if crlf != *b"\r\n" {
                        return Err(bad("a chunk isn't ended as it should be"));
                    }
                }
                Ok(n)
            }
            Framing::ToEnd => match self.r.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Err(cut()),
                r => r.map_err(ctx),
            },
        }
    }
}
