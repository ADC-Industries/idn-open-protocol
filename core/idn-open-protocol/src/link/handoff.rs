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

    /// The first line, read within `wait`.
    pub fn read_from(tcp: &mut TcpStream, wait: Duration) -> io::Result<Handoff> {
        let before = tcp.read_timeout()?;
        tcp.set_read_timeout(Some(wait))?;
        let mut line = Vec::new();
        let mut b = [0u8; 1];
        let r = loop {
            match tcp.read(&mut b) {
                Ok(0) => break Err(io::Error::new(io::ErrorKind::UnexpectedEof, "no hand-off")),
                Ok(_) if b[0] == b'\n' => {
                    break serde_json::from_slice(&line).map_err(io::Error::other);
                }
                Ok(_) if line.len() < MAX_LINE => line.push(b[0]),
                Ok(_) => break Err(io::Error::other("hand-off line too long")),
                Err(e) => break Err(e),
            }
        };
        tcp.set_read_timeout(before)?;
        r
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
