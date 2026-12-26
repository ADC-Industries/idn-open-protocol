//! The way out a download is given: a proxy on this machine's loopback address, alive as
//! long as the download, that looks each host up itself, checks every address it gives and
//! connects to the address it checked. yt-dlp and the FFmpeg it starts make every request
//! through it, a redirect's among them. (Only the link itself was checked: one that led on
//! to this machine reached the programs that listen here for local ones.)

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Whether a connection may be made to an address.
pub(crate) type Rule = Arc<dyn Fn(SocketAddr) -> bool + Send + Sync>;

/// The most connections through a gate at a time.
const MOST: usize = 128;
/// The longest request head.
const HEAD_MOST: usize = 64 * 1024;
/// How long a request's head, and a connection to an address, may take.
const HEAD_WAIT: Duration = Duration::from_secs(30);
const CONNECT_WAIT: Duration = Duration::from_secs(10);
/// How often a quiet connection looks whether the gate is closed.
const LOOK: Duration = Duration::from_secs(1);

/// What a link that leads to an address not allowed is refused with.
pub(crate) const REFUSED: &str =
    "the link leads to this machine: not allowed (idn-data --local-feeds allows it)";

/// The proxy, closed when dropped, its connections with it.
pub(crate) struct Gate {
    at: SocketAddr,
    stop: Arc<AtomicBool>,
}

impl Gate {
    /// A gate that lets through to the addresses `rule` allows.
    pub(crate) fn open(rule: Rule) -> io::Result<Gate> {
        let door = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let at = door.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let closed = stop.clone();
        std::thread::Builder::new()
            .name("download gate".into())
            .spawn(move || {
                let live = Arc::new(());
                for c in door.incoming() {
                    if closed.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(c) = c else {
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    };
                    if Arc::strong_count(&live) > MOST {
                        continue;
                    }
                    let (one, rule, closed) = (live.clone(), rule.clone(), closed.clone());
                    std::thread::spawn(move || {
                        let _ = serve(&c, &rule, &closed);
                        drop(one);
                    });
                }
            })?;
        Ok(Gate { at, stop })
    }

    /// The program `cmd` (yt-dlp, not started yet) goes out by this gate alone, and what it
    /// starts too.
    pub(crate) fn lead(&self, cmd: &mut Command) {
        let to = format!("http://{}", self.at);
        cmd.args(["--proxy", &to]);
        for k in ["http_proxy", "https_proxy", "all_proxy"] {
            cmd.env(k, &to);
        }
        without_exceptions(cmd);
    }
}

/// The program `cmd` makes no request beside its proxy (`NO_PROXY` names this machine as a
/// rule).
pub(crate) fn without_exceptions(cmd: &mut Command) {
    for k in ["no_proxy", "NO_PROXY"] {
        cmd.env_remove(k);
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // (Wakes the wait for the next connection.)
        let _ = TcpStream::connect_timeout(&self.at, CONNECT_WAIT);
    }
}

/// One connection: its request's head read, its host connected to, then the bytes both ways.
fn serve(client: &TcpStream, rule: &Rule, stop: &AtomicBool) -> io::Result<()> {
    client.set_read_timeout(Some(HEAD_WAIT))?;
    let (head, rest) = head_of(client)?;
    let line_end = find(&head, b"\r\n").unwrap_or(head.len());
    let line = String::from_utf8_lossy(&head[..line_end]).into_owned();
    let mut words = line.split(' ');
    let (method, target, version) = (
        words.next().unwrap_or(""),
        words.next().unwrap_or(""),
        words.next().unwrap_or("HTTP/1.1"),
    );
    let tunnel = method == "CONNECT";
    // (`http://host/path`: the request is made of the host as `/path`.)
    let (host, path) = if tunnel {
        (target, "")
    } else {
        let Some(rest) = target
            .get(..7)
            .filter(|s| s.eq_ignore_ascii_case("http://"))
            .map(|_| &target[7..])
        else {
            return refuse(client, "400 Bad Request", "an http:// address");
        };
        rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()))
    };
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    let up = match reach(host, if tunnel { 443 } else { 80 }, rule) {
        Ok(up) => up,
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            return refuse(client, "403 Forbidden", REFUSED);
        }
        Err(e) => return refuse(client, "502 Bad Gateway", &format!("{host}: {e}")),
    };
    if tunnel {
        (&*client).write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
    } else {
        // (One request a connection: the next may be for another host.)
        let slash = if path.starts_with('/') { "" } else { "/" };
        let mut ask = format!("{method} {slash}{path} {version}\r\n").into_bytes();
        for h in lines(&head[line_end..]) {
            let name = h.split(|&b| b == b':').next().unwrap_or(h);
            let name = String::from_utf8_lossy(name).to_ascii_lowercase();
            if !(name.is_empty() || name.starts_with("proxy-") || name == "connection") {
                ask.extend_from_slice(h);
                ask.extend_from_slice(b"\r\n");
            }
        }
        ask.extend_from_slice(b"Connection: close\r\n\r\n");
        (&up).write_all(&ask)?;
    }
    (&up).write_all(&rest)?;
    std::thread::scope(|s| {
        s.spawn(|| {
            pipe(client, &up, stop);
            let _ = up.shutdown(Shutdown::Write);
        });
        pipe(&up, client, stop);
        let _ = client.shutdown(Shutdown::Both);
        let _ = up.shutdown(Shutdown::Both);
    });
    Ok(())
}

/// A connection to `host` (`name[:port]`): every address the name gives must pass `rule`,
/// and one of those checked is connected to.
fn reach(host: &str, port: u16, rule: &Rule) -> io::Result<TcpStream> {
    let to = idn_common::net::resolve_with_default(host, port)?;
    if !to.iter().all(|a| rule(*a)) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut last = io::Error::from(io::ErrorKind::HostUnreachable);
    for a in to {
        match TcpStream::connect_timeout(&a, CONNECT_WAIT) {
            Ok(c) => {
                let _ = c.set_nodelay(true);
                return Ok(c);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// A request's head as it came (its end left off), and the bytes after it.
fn head_of(mut from: &TcpStream) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let (mut got, mut chunk) = (Vec::new(), [0u8; 4096]);
    loop {
        if let Some(end) = find(&got, b"\r\n\r\n") {
            let rest = got.split_off(end + 4);
            got.truncate(end);
            return Ok((got, rest));
        }
        let n = from.read(&mut chunk)?;
        if n == 0 || got.len() > HEAD_MOST {
            return Err(io::ErrorKind::InvalidData.into());
        }
        got.extend_from_slice(&chunk[..n]);
    }
}

fn find(b: &[u8], what: &[u8]) -> Option<usize> {
    b.windows(what.len()).position(|w| w == what)
}

fn lines(b: &[u8]) -> impl Iterator<Item = &[u8]> {
    b.split(|&c| c == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
}

fn refuse(mut client: &TcpStream, status: &str, why: &str) -> io::Result<()> {
    write!(
        client,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{why}",
        why.len()
    )
}

/// The bytes of `from` given to `to` until either ends, or the gate is closed.
fn pipe(mut from: &TcpStream, mut to: &TcpStream, stop: &AtomicBool) {
    let _ = from.set_read_timeout(Some(LOOK));
    let _ = to.set_write_timeout(Some(HEAD_WAIT));
    let mut b = vec![0u8; 64 * 1024];
    loop {
        match from.read(&mut b) {
            Ok(0) => return,
            Ok(n) => {
                if to.write_all(&b[..n]).is_err() {
                    return;
                }
            }
            Err(e) => match e.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    if !stop.load(Ordering::Relaxed) => {}
                _ => return,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `gate` answers to `request`.
    fn ask(gate: &Gate, request: &str) -> String {
        let mut c = TcpStream::connect(gate.at).unwrap();
        c.write_all(request.as_bytes()).unwrap();
        let mut s = String::new();
        let _ = c.read_to_string(&mut s);
        s
    }

    /// A server that answers with a redirect to another address of this machine: the redirect
    /// is refused there, whichever way it is asked for, and no connection is made to it.
    #[test]
    fn a_redirect_to_an_address_not_allowed_reaches_nothing() {
        let (web, inner) = (
            TcpListener::bind("127.0.0.1:0").unwrap(),
            TcpListener::bind("127.0.0.1:0").unwrap(),
        );
        let (first, second) = (
            web.local_addr().unwrap().port(),
            inner.local_addr().unwrap().port(),
        );
        let server = std::thread::spawn(move || {
            let (c, _) = web.accept().unwrap();
            let (head, _) = head_of(&c).unwrap();
            write!(
                &c,
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{second}/x\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            String::from_utf8(head).unwrap()
        });
        let gate = Gate::open(Arc::new(move |a: SocketAddr| a.port() == first)).unwrap();
        let r = ask(
            &gate,
            &format!(
                "GET http://u:p@127.0.0.1:{first}/v?a=1 HTTP/1.1\r\nHost: h\r\n\
                 Proxy-Connection: keep-alive\r\n\r\n"
            ),
        );
        assert!(r.starts_with("HTTP/1.1 302"), "{r}");
        let head = server.join().unwrap();
        assert!(head.starts_with("GET /v?a=1 HTTP/1.1\r\nHost: h"), "{head}");
        assert!(!head.contains("Proxy-"), "{head}");
        for q in [
            format!("GET http://127.0.0.1:{second}/x HTTP/1.1\r\n\r\n"),
            format!("CONNECT 127.0.0.1:{second} HTTP/1.1\r\n\r\n"),
        ] {
            let r = ask(&gate, &q);
            assert!(r.starts_with("HTTP/1.1 403") && r.ends_with(REFUSED), "{r}");
        }
        inner.set_nonblocking(true).unwrap();
        assert_eq!(
            inner.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    /// A tunnel takes the bytes both ways; the gate closed, it ends.
    #[test]
    fn a_tunnel_goes_both_ways() {
        let web = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = web.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut c, _) = web.accept().unwrap();
            let mut b = [0u8; 4];
            c.read_exact(&mut b).unwrap();
            c.write_all(&b).unwrap();
            // (Held open: the gate ends it.)
            let _ = c.read(&mut b);
        });
        let gate = Gate::open(Arc::new(|_| true)).unwrap();
        let mut c = TcpStream::connect(gate.at).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        write!(c, "CONNECT 127.0.0.1:{port} HTTP/1.1\r\n\r\nping").unwrap();
        let want = b"HTTP/1.1 200 Connection established\r\n\r\nping";
        let mut b = vec![0u8; want.len()];
        c.read_exact(&mut b).unwrap();
        assert_eq!(b, want);
        drop(gate);
        assert_eq!(c.read(&mut b).unwrap_or(0), 0);
    }
}
