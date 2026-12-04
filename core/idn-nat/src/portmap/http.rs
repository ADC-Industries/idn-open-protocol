//! The one HTTP/1.1 exchange UPnP IGD needs (a device description, a SOAP call), over a
//! plain std TCP stream to one literal address: no TLS, no redirect, no name lookup. The
//! answer is capped while it is read (not after), and the whole exchange, connecting
//! included, ends by one deadline as well as each read's own wait.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, SocketAddrV4, TcpStream};
use std::time::{Duration, Instant};

/// The most an answer's head (status line and headers) may take.
const HEAD_MAX: usize = 8 << 10;
/// Room for a chunked answer's framing beyond its body.
const FRAMING_MAX: usize = 4 << 10;

/// One request to `to` (`host` its `Host` header, `path` from the root) and its answer:
/// (status, body). The body is at most `cap` bytes, or it is an error, found as soon as
/// more arrives; `read_each` is the longest wait for any one read, `within` the whole
/// exchange's.
#[allow(clippy::too_many_arguments)]
pub(super) fn exchange(
    to: SocketAddrV4,
    host: &str,
    method: &str,
    path: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    cap: usize,
    read_each: Duration,
    within: Duration,
) -> io::Result<(u16, Vec<u8>)> {
    let deadline = Instant::now() + within;
    let wait = || -> io::Result<Duration> {
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no whole answer in {} s", within.as_secs()),
            ));
        }
        Ok((deadline - now).min(read_each))
    };
    let line_ok = |s: &str| !s.chars().any(|c| c.is_control() || c == ' ');
    if !line_ok(path) || !line_ok(host) {
        return Err(io::Error::other("a request line can't hold spaces or control characters"));
    }
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (k, v) in headers {
        if k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
            return Err(io::Error::other("a header can't hold a line break"));
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\n\r\n", body.map_or(0, <[u8]>::len)));

    let mut s = TcpStream::connect_timeout(&SocketAddr::V4(to), wait()?)?;
    s.set_write_timeout(Some(wait()?))?;
    s.write_all(req.as_bytes())?;
    if let Some(b) = body {
        s.set_write_timeout(Some(wait()?))?;
        s.write_all(b)?;
    }
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if let Some(answer) = parse(&raw, false, cap)? {
            return Ok(answer);
        }
        s.set_read_timeout(Some(wait()?))?;
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > HEAD_MAX + cap + FRAMING_MAX {
                    return Err(over(cap));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no answer in time",
                ));
            }
            Err(e) => return Err(e),
        }
    }
    parse(&raw, true, cap)?.ok_or_else(|| io::Error::other("the answer was cut off"))
}

fn over(cap: usize) -> io::Error {
    io::Error::other(format!("the answer is over {} KiB", cap >> 10))
}

/// What `raw` holds so far: `None` while more is needed (`closed`: nothing more comes, so
/// never `None`), else (status, body). An interim (1xx) answer is skipped.
fn parse(raw: &[u8], closed: bool, cap: usize) -> io::Result<Option<(u16, Vec<u8>)>> {
    let mut raw = raw;
    loop {
        let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            if raw.len() > HEAD_MAX {
                return Err(io::Error::other("the answer's head is too long"));
            }
            return if closed {
                Err(io::Error::other("no answer"))
            } else {
                Ok(None)
            };
        };
        if end > HEAD_MAX {
            return Err(io::Error::other("the answer's head is too long"));
        }
        let head = std::str::from_utf8(&raw[..end])
            .map_err(|_| io::Error::other("the answer's head isn't text"))?;
        let mut lines = head.split("\r\n");
        let status: u16 = lines
            .next()
            .filter(|l| l.starts_with("HTTP/1."))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| io::Error::other("no HTTP status"))?;
        let rest = &raw[end + 4..];
        if (100..200).contains(&status) {
            raw = rest;
            continue;
        }
        let mut chunked = false;
        let mut length = None;
        for l in lines {
            let Some((k, v)) = l.split_once(':') else { continue };
            let k = k.trim();
            if k.eq_ignore_ascii_case("transfer-encoding") {
                chunked = v.to_ascii_lowercase().contains("chunked");
            } else if k.eq_ignore_ascii_case("content-length") {
                length = Some(
                    v.trim()
                        .parse::<usize>()
                        .map_err(|_| io::Error::other("a bad Content-Length"))?,
                );
            }
        }
        if chunked {
            return match dechunk(rest, cap)? {
                Some(b) => Ok(Some((status, b))),
                None if closed => Err(io::Error::other("the answer was cut off")),
                None => Ok(None),
            };
        }
        if let Some(n) = length {
            if n > cap {
                return Err(over(cap));
            }
            return if rest.len() >= n {
                Ok(Some((status, rest[..n].to_vec())))
            } else if closed {
                Err(io::Error::other("the answer was cut off"))
            } else {
                Ok(None)
            };
        }
        if status == 204 || status == 304 {
            return Ok(Some((status, Vec::new())));
        }
        // No length given: the body is what comes until the connection closes.
        if rest.len() > cap {
            return Err(over(cap));
        }
        return Ok(closed.then(|| (status, rest.to_vec())));
    }
}

/// A chunked body: `None` while its last chunk hasn't come; over `cap` an error.
fn dechunk(mut p: &[u8], cap: usize) -> io::Result<Option<Vec<u8>>> {
    let bad = || io::Error::other("a bad chunk");
    let mut out = Vec::new();
    loop {
        let Some(nl) = p.windows(2).position(|w| w == b"\r\n") else {
            return if p.len() > 64 { Err(bad()) } else { Ok(None) };
        };
        let size_s = std::str::from_utf8(&p[..nl]).map_err(|_| bad())?;
        let size = usize::from_str_radix(size_s.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| bad())?;
        if size > cap || out.len() + size > cap {
            return Err(over(cap));
        }
        p = &p[nl + 2..];
        if size == 0 {
            // Trailers, if any, aren't waited for: the body is whole.
            return Ok(Some(out));
        }
        if p.len() < size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&p[..size]);
        p = &p[size + 2..];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_are_taken_once_whole_and_capped() {
        let a = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(parse(a, false, 16).unwrap(), Some((200, b"hello".to_vec())));
        // Not all there yet: more is waited for; closed short: cut off.
        assert_eq!(parse(&a[..a.len() - 1], false, 16).unwrap(), None);
        assert!(parse(&a[..a.len() - 1], true, 16).is_err());
        // A length over the cap is refused before the body comes.
        assert!(parse(b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\n\r\n", false, 16).is_err());
        // No length: until closed, capped meanwhile.
        let open = b"HTTP/1.0 500 Internal\r\n\r\n<x/>";
        assert_eq!(parse(open, false, 16).unwrap(), None);
        assert_eq!(parse(open, true, 16).unwrap(), Some((500, b"<x/>".to_vec())));
        assert!(parse(b"HTTP/1.0 200 OK\r\n\r\n0123456789abcdefg", false, 16).is_err());
        // An interim answer skipped.
        let c = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        assert_eq!(parse(c, false, 16).unwrap(), Some((200, b"ok".to_vec())));
        assert!(parse(b"garbage\r\n\r\n", true, 16).is_err());
    }

    #[test]
    fn chunked_answers() {
        let a = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n";
        assert_eq!(parse(a, false, 16).unwrap(), Some((200, b"abcde".to_vec())));
        assert_eq!(parse(&a[..a.len() - 7], false, 16).unwrap(), None);
        assert!(parse(&a[..a.len() - 7], true, 16).is_err());
        assert!(parse(a, false, 4).is_err());
        assert!(
            parse(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffff\r\n", false, 16)
                .is_err()
        );
    }
}
