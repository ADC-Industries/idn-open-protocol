//! A site link on one byte stream that something else authenticated (a machine link
//! stream through the Site Manager, idn-node.md §N.14.2), with yamux inside: each
//! stream's first byte says whether it goes both ways (0) or one way (1).

use super::*;
use crate::mux::{Class, ClassHandle, Mux, Stream};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadHalf, WriteHalf};
use tokio::sync::mpsc;

/// A stream's sending half: the stream, its class (held: the class lasts as long as
/// the handle), the link's count of bytes sent.
pub(super) struct SendWay(
    WriteHalf<Stream>,
    #[allow(dead_code)] Option<ClassHandle>,
    Arc<AtomicU64>,
);

/// A stream's receiving half.
pub(super) struct RecvWay(ReadHalf<Stream>);

/// A site link on a byte stream.
pub(super) struct Bytes {
    mux: Mux,
    bi: tokio::sync::Mutex<mpsc::Receiver<Stream>>,
    uni: tokio::sync::Mutex<mpsc::Receiver<Stream>>,
    /// Bytes sent on its streams.
    sent: Arc<AtomicU64>,
    why: Mutex<Option<String>>,
}

/// Ends the link when the last [`SiteConn`] handle goes (a session only
/// dropped, its streams' task holding it, stayed up with the byte stream under it for as
/// long as the peer kept it).
pub(super) struct LastHandle(Arc<Bytes>);

impl Drop for LastHandle {
    fn drop(&mut self) {
        self.0.mux.close();
    }
}

const BOTH_WAYS: u8 = 0;
const ONE_WAY: u8 = 1;
/// Streams the peer opened that nobody took yet, of each kind.
const WAITING: usize = 64;

impl SiteConn {
    /// A site link on `io`, a byte stream whose carrier already knows the peer (named
    /// here): no TLS of its own, and never [`revoked`](Self::revoked) (the carrier
    /// ends it when the peer is). `client`: this end opened the byte stream.
    pub fn over<T>(
        io: T,
        client: bool,
        peer_name: String,
        peer_fingerprint: String,
        peer: SocketAddr,
    ) -> SiteConn
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let _g = crate::quic::runtime().enter();
        let mode = if client {
            yamux::Mode::Client
        } else {
            yamux::Mode::Server
        };
        let (bi_tx, bi) = mpsc::channel(WAITING);
        let (uni_tx, uni) = mpsc::channel(WAITING);
        let b = Arc::new(Bytes {
            mux: Mux::start(io, mode),
            bi: tokio::sync::Mutex::new(bi),
            uni: tokio::sync::Mutex::new(uni),
            sent: Arc::default(),
            why: Mutex::new(None),
        });
        // The peer's streams, sorted by their first byte.
        let me = b.clone();
        tokio::spawn(async move {
            while let Ok(s) = me.mux.accept().await {
                let (bi_tx, uni_tx) = (bi_tx.clone(), uni_tx.clone());
                tokio::spawn(async move {
                    let mut stream = s.stream;
                    let mut kind = [0u8; 1];
                    let read =
                        tokio::time::timeout(Duration::from_secs(10), stream.read_exact(&mut kind));
                    if !matches!(read.await, Ok(Ok(_))) {
                        return;
                    }
                    let _ = match kind[0] {
                        BOTH_WAYS => bi_tx.send(stream).await,
                        ONE_WAY => uni_tx.send(stream).await,
                        _ => Ok(()),
                    };
                });
            }
        });
        SiteConn {
            _last: Arc::new(LastHandle(b.clone())),
            way: b,
            peer_name,
            peer_fingerprint,
            peer,
        }
    }

    /// Opens a stream both ways.
    pub fn open_bi(&self) -> io::Result<(SiteSend, SiteRecv)> {
        let b = &self.way;
        let (s, class) = b.open(BOTH_WAYS, Class::Realtime)?;
        let (r, w) = tokio::io::split(s);
        Ok((
            SiteSend(SendWay(w, Some(class), b.sent.clone())),
            SiteRecv(RecvWay(r)),
        ))
    }

    /// The next stream the peer opened both ways.
    pub fn accept_bi(&self) -> io::Result<(SiteSend, SiteRecv)> {
        let b = &self.way;
        let (r, w) = tokio::io::split(b.accept(&b.bi)?);
        Ok((
            SiteSend(SendWay(w, None, b.sent.clone())),
            SiteRecv(RecvWay(r)),
        ))
    }

    /// Opens a stream one way (to the peer).
    pub fn open_uni(&self) -> io::Result<SiteSend> {
        let b = &self.way;
        let (s, class) = b.open(ONE_WAY, Class::Normal)?;
        // Nothing comes back on it.
        let (_, w) = tokio::io::split(s);
        Ok(SiteSend(SendWay(w, Some(class), b.sent.clone())))
    }

    /// The next stream the peer opened one way.
    pub fn accept_uni(&self) -> io::Result<SiteRecv> {
        let b = &self.way;
        let (r, _) = tokio::io::split(b.accept(&b.uni)?);
        Ok(SiteRecv(RecvWay(r)))
    }

    /// The round trip now (zero: the carrier's, not known here).
    pub fn rtt(&self) -> Duration {
        Duration::ZERO
    }

    /// Bytes sent and lost so far (nothing is lost on a byte stream: a full one holds the
    /// sender back instead).
    pub fn stats(&self) -> (u64, u64) {
        (self.way.sent.load(Ordering::Relaxed), 0)
    }

    /// Why it closed, once it has.
    pub fn closed(&self) -> Option<String> {
        let b = &self.way;
        if b.mux.is_open() {
            return None;
        }
        Some(
            b.why
                .lock_ok()
                .clone()
                .unwrap_or_else(|| "the link ended".into()),
        )
    }

    /// The peer is no longer good: never, here (its carrier, the machine link, ends when
    /// the machine is revoked, and the link with it).
    pub fn revoked(&self) -> bool {
        false
    }

    /// Closes the link, telling the peer why.
    pub fn close(&self, reason: &str) {
        self.way
            .why
            .lock_ok()
            .get_or_insert_with(|| reason.to_owned());
        self.way.mux.close();
    }
}

impl Bytes {
    fn open(&self, kind: u8, class: Class) -> io::Result<(Stream, ClassHandle)> {
        crate::quic::runtime().block_on(async {
            let s = self.mux.open().await?;
            s.class.set(class);
            let mut stream = s.stream;
            tokio::io::AsyncWriteExt::write_all(&mut stream, &[kind]).await?;
            Ok((stream, s.class))
        })
    }

    fn accept(&self, from: &tokio::sync::Mutex<mpsc::Receiver<Stream>>) -> io::Result<Stream> {
        crate::quic::runtime().block_on(async {
            from.lock()
                .await
                .recv()
                .await
                .ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionAborted, "the link ended"))
        })
    }
}

impl SiteSend {
    /// Sends one message (blocks while the link is full: the stream's back pressure).
    pub fn send(&mut self, msg: &[u8]) -> io::Result<()> {
        let len = (msg.len() as u32).to_le_bytes();
        let SendWay(w, _, sent) = &mut self.0;
        crate::quic::runtime().block_on(async {
            w.write_all(&len).await?;
            w.write_all(msg).await?;
            w.flush().await
        })?;
        sent.fetch_add(4 + msg.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    /// Ends the stream (the peer reads its end).
    pub fn finish(&mut self) {
        let _ = crate::quic::runtime().block_on(self.0.0.shutdown());
    }
}

impl SiteRecv {
    /// The next message; `None` at the stream's end.
    pub fn recv(&mut self) -> io::Result<Option<Vec<u8>>> {
        let r = &mut self.0.0;
        crate::quic::runtime().block_on(async move {
            let mut len = [0u8; 4];
            // The stream's end between messages: its first byte missing.
            match r.read(&mut len[..1]).await? {
                0 => return Ok(None),
                _ => r.read_exact(&mut len[1..]).await?,
            };
            let n = message_len(len)?;
            Ok(Some(idn_common::body::read_async(r, n).await?))
        })
    }
}

fn message_len(len: [u8; 4]) -> io::Result<usize> {
    let n = u32::from_le_bytes(len) as usize;
    if n > SITE_MAX_MESSAGE {
        return Err(io::Error::other(format!("site link: message of {n} bytes")));
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// idn-node.md §N.14.2, idn-link.md §L.4.7: a stream's first byte, 0 both ways and 1 one
    /// way, then each message after its length (u32, little-endian).
    #[test]
    fn a_stream_has_the_spec_s_bytes() {
        let (a, b) = {
            let _g = crate::quic::runtime().enter();
            tokio::io::duplex(1 << 16)
        };
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let near = SiteConn::over(a, true, "far".into(), "f".into(), addr);
        let far = {
            let _g = crate::quic::runtime().enter();
            Mux::start(b, yamux::Mode::Server)
        };
        let heard = |n: usize| -> Vec<u8> {
            crate::quic::runtime().block_on(async {
                let wait = Duration::from_secs(5);
                let mut s = tokio::time::timeout(wait, far.accept())
                    .await
                    .expect("a stream")
                    .unwrap()
                    .stream;
                let mut got = vec![0u8; n];
                tokio::time::timeout(wait, s.read_exact(&mut got))
                    .await
                    .expect("its bytes")
                    .unwrap();
                got
            })
        };
        let (mut s, _r) = near.open_bi().unwrap();
        s.send(b"abc").unwrap();
        assert_eq!(heard(8), *b"\x00\x03\x00\x00\x00abc");
        let mut u = near.open_uni().unwrap();
        u.send(&[9; 258]).unwrap();
        let got = heard(5 + 258);
        assert_eq!(got[..5], [1, 2, 1, 0, 0]);
        assert_eq!(got[5..], [9; 258]);
    }

    /// Both kinds of stream cross a byte stream, messages whole, ends seen.
    #[test]
    fn a_site_link_runs_on_a_byte_stream() {
        let (a, b) = {
            let _g = crate::quic::runtime().enter();
            tokio::io::duplex(1 << 16)
        };
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let near = SiteConn::over(a, true, "far".into(), "f".into(), addr);
        let far = SiteConn::over(b, false, "near".into(), "n".into(), addr);
        let (mut s, mut r) = near.open_bi().unwrap();
        s.send(b"hello").unwrap();
        let (mut fs, mut fr) = far.accept_bi().unwrap();
        assert_eq!(fr.recv().unwrap().as_deref(), Some(&b"hello"[..]));
        fs.send(&vec![7u8; 200_000]).unwrap();
        assert_eq!(r.recv().unwrap().map(|m| m.len()), Some(200_000));
        let mut u = far.open_uni().unwrap();
        u.send(b"one way").unwrap();
        u.finish();
        let mut ur = near.accept_uni().unwrap();
        assert_eq!(ur.recv().unwrap().as_deref(), Some(&b"one way"[..]));
        assert_eq!(ur.recv().unwrap(), None);
        assert!(near.stats().0 >= 9);
        near.close("done");
        assert_eq!(near.closed().as_deref(), Some("done"));
    }

    /// Dropping the last handle ends the link: the session and the
    /// byte stream under it stayed up for as long as the peer kept them.
    #[test]
    fn dropping_a_site_link_ends_it() {
        let (a, b) = {
            let _g = crate::quic::runtime().enter();
            tokio::io::duplex(1 << 16)
        };
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let near = SiteConn::over(a, true, "far".into(), "f".into(), addr);
        let far = SiteConn::over(b, false, "near".into(), "n".into(), addr);
        let copy = near.clone();
        drop(near);
        std::thread::sleep(Duration::from_millis(200));
        assert!(far.closed().is_none(), "a copy still holds it");
        drop(copy);
        let t = Instant::now();
        while far.closed().is_none() && t.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(far.closed().is_some(), "the peer sees it end");
    }
}
