//! The local hand-off between an IDN Node or the Site Manager and `idn link`
//! (idn-node.md §N.14.2): one TCP connection on loopback per site link, its first line a
//! [`Handoff`] (JSON), then the link's bytes ([`SiteConn::over`]). The machine link
//! carries them between the sites, so the link crosses the site's one door.

use super::*;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};

/// The site media service (a [`SiteConn`] follows).
pub const SITE_MEDIA: &str = "site.media";
/// A trust connection relayed to the site's authority (joining and membership of a
/// remote site's machines): the trust hello and its bytes follow.
pub const SITE_TRUST: &str = "site.trust";

/// The longest first line.
const MAX_LINE: usize = 4096;

/// What a hand-off connection is for, and who is at the far end.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Handoff {
    /// The secret the listening side gave the connecting one.
    pub token: String,
    /// [`SITE_MEDIA`] or [`SITE_TRUST`].
    pub service: String,
    /// The far machine's name, key fingerprint and address, as the machine link knows
    /// them (from the Site Manager; empty from a remote end).
    #[serde(default)]
    pub name: String,
    /// Its key fingerprint.
    #[serde(default)]
    pub fingerprint: String,
    /// Its address (`ip:port`).
    #[serde(default)]
    pub addr: String,
}

impl std::fmt::Debug for Handoff {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            token: _,
            service,
            name,
            fingerprint,
            addr,
        } = self;
        f.debug_struct("Handoff")
            .field("token", &idn_common::secret::Hidden)
            .field("service", service)
            .field("name", name)
            .field("fingerprint", fingerprint)
            .field("addr", addr)
            .finish()
    }
}

impl Handoff {
    /// Written as the first line.
    pub fn write_to(&self, w: &mut impl Write) -> io::Result<()> {
        let mut line = serde_json::to_vec(self).map_err(io::Error::other)?;
        line.push(b'\n');
        w.write_all(&line)
    }

    /// The first line, read whole within `wait` (each byte had that long, so a program
    /// sending them slowly held the thread for hours).
    pub fn read_from(tcp: &mut TcpStream, wait: Duration) -> io::Result<Handoff> {
        let before = tcp.read_timeout()?;
        let r = Self::read_line(&mut crate::trust::proto::ReadBy(tcp, Instant::now() + wait));
        tcp.set_read_timeout(before)?;
        let line = r.map_err(|e| match e.kind() {
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                io::Error::new(io::ErrorKind::TimedOut, "no hand-off line")
            }
            _ => e,
        })?;
        serde_json::from_slice(&line).map_err(io::Error::other)
    }

    /// The bytes before the line's end, a byte at a time: what comes after it is left in the
    /// socket, for the link.
    fn read_line(r: &mut impl Read) -> io::Result<Vec<u8>> {
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        loop {
            match r.read(&mut b) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "no hand-off")),
                Ok(_) if b[0] == b'\n' => return Ok(line),
                Ok(_) if line.len() < MAX_LINE => line.push(b[0]),
                Ok(_) => return Err(io::Error::other("hand-off line too long")),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// The first line from `r`, read within `wait` (async): the one reader for every
    /// relay. `r` is buffered: what came after the line stays in its buffer, for the link.
    pub async fn read_async<R: tokio::io::AsyncBufRead + Unpin>(
        r: &mut R,
        wait: Duration,
    ) -> io::Result<Handoff> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt};
        let mut line = Vec::new();
        let mut limited = (&mut *r).take(MAX_LINE as u64 + 1);
        let read = limited.read_until(b'\n', &mut line);
        tokio::time::timeout(wait, read)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no hand-off line"))??;
        if line.last() != Some(&b'\n') {
            return Err(if line.len() > MAX_LINE {
                io::Error::other("hand-off line too long")
            } else {
                io::Error::new(io::ErrorKind::UnexpectedEof, "no hand-off")
            });
        }
        serde_json::from_slice(line.trim_ascii_end()).map_err(io::Error::other)
    }

    /// Its token is `want` (compared in constant time).
    pub fn token_is(&self, want: &str) -> bool {
        !want.is_empty() && crate::trust::proto::same_secret(self.token.as_bytes(), want.as_bytes())
    }

    /// The far end's address, or `fallback` when it gave none.
    pub fn peer(&self, fallback: SocketAddr) -> SocketAddr {
        self.addr.parse().unwrap_or(fallback)
    }
}

/// A new random token for hand-offs (hex, 128 bits).
pub fn handoff_token() -> String {
    crate::random::token_hex(16)
}

impl SiteConn {
    /// [`over`](Self::over) on a hand-off TCP connection.
    pub fn over_tcp(
        tcp: TcpStream,
        client: bool,
        peer_name: String,
        peer_fingerprint: String,
        peer: SocketAddr,
    ) -> io::Result<SiteConn> {
        tcp.set_nonblocking(true)?;
        let _ = tcp.set_nodelay(true);
        let t = {
            let _g = crate::quic::runtime().enter();
            tokio::net::TcpStream::from_std(tcp)?
        };
        Ok(Self::over(t, client, peer_name, peer_fingerprint, peer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (TcpStream, TcpStream) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        (a, l.accept().unwrap().0)
    }

    fn handoff(token: &str) -> Handoff {
        Handoff {
            token: token.into(),
            service: SITE_MEDIA.into(),
            ..Default::default()
        }
    }

    /// Only the whole secret opens the hand-off, and a listener whose secret is empty takes
    /// nobody, not even one that sends an empty one.
    #[test]
    fn a_handoff_token_is_the_whole_secret_or_nothing() {
        assert!(handoff("s3cret").token_is("s3cret"));
        for wrong in ["", "s3cre", "s3cret0", "S3cret"] {
            assert!(!handoff(wrong).token_is("s3cret"), "{wrong:?}");
        }
        assert!(!handoff("").token_is(""));
        assert!(!handoff("s3cret").token_is(""));
    }

    /// Both readers take the line and leave what follows it for the link.
    #[test]
    fn a_handoff_line_is_read_and_the_rest_left() {
        let (mut a, mut b) = pair();
        handoff("t").write_to(&mut a).unwrap();
        a.write_all(b"link").unwrap();
        b.set_read_timeout(Some(Duration::from_secs(7))).unwrap();
        let h = Handoff::read_from(&mut b, Duration::from_secs(5)).unwrap();
        assert_eq!((h.token.as_str(), h.service.as_str()), ("t", "site.media"));
        assert_eq!(b.read_timeout().unwrap(), Some(Duration::from_secs(7)));
        let mut rest = [0u8; 4];
        b.read_exact(&mut rest).unwrap();
        assert_eq!(&rest, b"link");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let mut bytes: &[u8] = b"{\"token\":\"t\",\"service\":\"site.media\"}\nlink";
        let h = rt
            .block_on(Handoff::read_async(&mut bytes, Duration::from_secs(5)))
            .unwrap();
        assert_eq!(h.token, "t");
        assert_eq!(bytes, b"link");
    }

    /// A line that never ends is refused at its limit, by both readers.
    #[test]
    fn a_handoff_line_too_long_is_refused() {
        let long = vec![b'x'; MAX_LINE + 1];
        let (mut a, mut b) = pair();
        a.write_all(&long).unwrap();
        let e = Handoff::read_from(&mut b, Duration::from_secs(5)).unwrap_err();
        assert_eq!(e.to_string(), "hand-off line too long");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let e = rt
            .block_on(Handoff::read_async(
                &mut long.as_slice(),
                Duration::from_secs(5),
            ))
            .unwrap_err();
        assert_eq!(e.to_string(), "hand-off line too long");
    }

    /// The time is for the whole line: one sent a byte at a time, each well within it, is
    /// given up on.
    #[test]
    fn a_handoff_line_sent_slowly_is_given_up_on() {
        let (mut a, mut b) = pair();
        let slow = std::thread::spawn(move || {
            // (Until the reader closes; ended after 10 s whatever it does.)
            for _ in 0..200 {
                if a.write_all(b" ").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let t = Instant::now();
        let e = Handoff::read_from(&mut b, Duration::from_millis(200)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        drop(b);
        slow.join().unwrap();
    }
}
