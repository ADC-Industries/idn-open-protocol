//! A channel connection over QUIC or, where UDP is blocked, over TCP: TLS 1.3 with the
//! same certificates, checks and ALPN, and streams multiplexed by yamux (§E.12.8). Above
//! this module both are the same: streams both ways, the peer's certificate, a close.

use super::*;
use std::net::SocketAddr;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

/// How long QUIC gets to complete its handshake before TCP is tried (§E.12.8).
pub(super) const QUIC_FIRST: Duration = Duration::from_secs(3);
/// How long a peer reached over TCP is reached that way before QUIC is tried again
/// (`IDN_CHANNEL_TCP_RETRY_S`).
pub(super) const TCP_RETRY: Duration = Duration::from_secs(60);
/// A TCP connection QUIC replaced is closed once its streams are done, or after this.
const RETIRE_MAX: Duration = Duration::from_secs(3600);
/// A connection retired stays open at least this long: the peer may not know yet and
/// open a stream on it meanwhile (it is served).
const RETIRE_GRACE: Duration = Duration::from_secs(2);
/// Once a retired connection has no stream in use, it is looked at again after this: a
/// stream the peer opened just then may still be on its way to being served (queued in
/// yamux, not yet a holder of the connection's life).
const RETIRE_SETTLE: Duration = Duration::from_millis(500);
/// A stream's end seen while its session is ending is told from a real end by waiting
/// this long for the session's end (yamux ends a session's streams a moment before the
/// session counts as ended).
const END_CHECK: Duration = Duration::from_millis(25);

/// The TCP connection `old`, replaced (by a QUIC one, §E.12.8, or as the duplicate of
/// another, E.12.3): no new streams go on it from this side; closed once the streams on it
/// are done, so nothing in flight is cut.
pub(super) fn retire(old: Wire) {
    crate::quic::runtime().spawn(async move {
        let started = Instant::now();
        tokio::time::sleep(RETIRE_GRACE).await;
        loop {
            while old.is_open() && old.busy() && started.elapsed() < RETIRE_MAX {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            if !old.is_open() || started.elapsed() >= RETIRE_MAX {
                break;
            }
            // (Not busy: once more after a moment, for a stream the peer just opened.)
            tokio::time::sleep(RETIRE_SETTLE).await;
            if !old.busy() {
                break;
            }
        }
        old.close(0, b"retired");
    });
}
type MuxStream = crate::mux::Stream;

/// The connection (or the stream) went away: another endpoint may still answer
/// ([`is_closed`]).
#[derive(Debug)]
pub(super) struct Gone(pub(super) String);

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Gone {}

pub(super) fn gone(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, Gone(e.to_string()))
}

/// A TCP connection's life, shared by its streams' halves (each holds it: their count is
/// the connection's live streams).
pub(super) struct Life {
    /// The session ended (its streams with it).
    ended: AtomicBool,
    /// Ends whatever its streams wait for once the session ended: a stream of a yamux
    /// session no longer driven (closed here) would otherwise wait for ever.
    dead: tokio_util::sync::CancellationToken,
    /// Bytes its streams have read (whether the connection is moving data).
    rx: AtomicU64,
}

impl Life {
    /// `f`, or "the connection ended" once it has (what `f` can have at once first).
    async fn guard<T>(&self, f: impl std::future::Future<Output = io::Result<T>>) -> io::Result<T> {
        tokio::select! {
            biased;
            r = f => r,
            _ = self.dead.cancelled() => Err(gone("the connection ended")),
        }
    }
}

/// A stream's sending half.
pub(super) enum Tx {
    Quic(quinn::SendStream),
    Tcp(
        tokio::io::WriteHalf<MuxStream>,
        Arc<Life>,
        crate::mux::ClassHandle,
    ),
}

/// A stream's receiving half.
pub(super) enum Rx {
    Quic(quinn::RecvStream),
    Tcp(tokio::io::ReadHalf<MuxStream>, Arc<Life>),
}

impl Tx {
    pub(super) async fn write_all(&mut self, b: &[u8]) -> io::Result<()> {
        match self {
            Tx::Quic(s) => Ok(s.write_all(b).await?),
            Tx::Tcp(s, life, _) => {
                life.guard(async { s.write_all(b).await.map_err(gone) })
                    .await
            }
        }
    }

    /// Ends the stream: everything written.
    pub(super) async fn finish(&mut self) -> io::Result<()> {
        match self {
            Tx::Quic(s) => s.finish().map_err(io::Error::other),
            Tx::Tcp(s, life, _) => life.guard(async { s.shutdown().await.map_err(gone) }).await,
        }
    }

    /// File streams go last on their connection (§E.12.5): QUIC's priority, or over TCP
    /// the bulk class of the session's priority writer ([`crate::mux`]); the cap and the
    /// slow-down for video trouble apply as over QUIC (§E.12.8).
    pub(super) fn files_last(&mut self) {
        match self {
            Tx::Quic(s) => {
                let _ = s.set_priority(crate::mux::priority::FILES);
            }
            Tx::Tcp(_, _, class) => class.set(crate::mux::Class::Bulk),
        }
    }

    /// Lets go of the stream at once, told from its end (QUIC). Over TCP nothing: a yamux
    /// stream dropped only ends.
    pub(super) fn reset(&mut self) {
        if let Tx::Quic(s) = self {
            let _ = s.reset(0u32.into());
        }
    }

    /// Waits until the peer has all that was written, the end included, or wants no more of
    /// it (QUIC; over TCP nothing says so).
    pub(super) async fn delivered(&mut self) {
        if let Tx::Quic(s) = self {
            let _ = s.stopped().await;
        }
    }
}

impl Rx {
    pub(super) async fn read_exact(&mut self, b: &mut [u8]) -> io::Result<()> {
        match self {
            Rx::Quic(s) => s.read_exact(b).await.map_err(io::Error::other),
            Rx::Tcp(s, life) => {
                life.guard(async { s.read_exact(b).await.map(drop).map_err(gone) })
                    .await?;
                life.rx.fetch_add(b.len() as u64, Ordering::Relaxed);
                Ok(())
            }
        }
    }

    /// Exactly `len` bytes; `None` when the stream ends first.
    pub(super) async fn read_len(&mut self, len: usize) -> Option<Vec<u8>> {
        match self {
            Rx::Quic(s) => crate::carrier::read_len(s, len).await,
            Rx::Tcp(s, life) => {
                let mut out = Vec::with_capacity(len.min(256 << 10));
                life.guard(async {
                    (&mut *s)
                        .take(len as u64)
                        .read_to_end(&mut out)
                        .await
                        .map_err(gone)
                })
                .await
                .ok()?;
                life.rx.fetch_add(out.len() as u64, Ordering::Relaxed);
                (out.len() == len).then_some(out)
            }
        }
    }

    /// Some bytes; `None` at the stream's end.
    pub(super) async fn read(&mut self, b: &mut [u8]) -> io::Result<Option<usize>> {
        match self {
            Rx::Quic(s) => s.read(b).await.map_err(io::Error::other),
            Rx::Tcp(s, life) => {
                let n = life.guard(async { s.read(b).await.map_err(gone) }).await?;
                if n > 0 {
                    life.rx.fetch_add(n as u64, Ordering::Relaxed);
                    return Ok(Some(n));
                }
                // A connection that ended ends its streams: a cut, not their end. Its
                // streams may see their end a moment before it counts as ended (a fetch
                // cut so must go on over another connection, §E.12.8).
                let ended = life.ended.load(Ordering::Acquire)
                    || tokio::time::timeout(END_CHECK, life.dead.cancelled())
                        .await
                        .is_ok();
                if ended {
                    Err(gone("the connection ended"))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// Asks the peer to stop sending (QUIC); a yamux stream is reset when dropped.
    pub(super) fn stop(&mut self, code: u32) {
        if let Rx::Quic(s) = self {
            let _ = s.stop(code.into());
        }
    }
}

/// After a served file's last byte and the stream's end: whether peer `who` took the
/// whole file (§E.12.5). It did once it says so, the file checked and kept: one byte, then
/// the end of its side. A reset (QUIC), or a stream dropped without the byte (TCP: yamux
/// ends it just the same), says that it didn't.
///
/// Over QUIC a fetcher of an earlier version ended its side as it asked: such an end
/// without the byte leaves the transport's word, every byte and the end acknowledged
/// (within `stall`).
pub(super) async fn taken(tx: &mut Tx, rx: &mut Rx, who: &str, stall: Duration) -> io::Result<()> {
    let not_taken = || io::Error::other(format!("{who} stopped the transfer"));
    match rx.read(&mut [0u8; 1]).await {
        // (Enough: a connection closed right after it takes nothing back.)
        Ok(Some(_)) => return Ok(()),
        Ok(None) => {}
        Err(e) => {
            let lost = e
                .get_ref()
                .and_then(|i| i.downcast_ref::<quinn::ReadError>())
                .is_some_and(|r| matches!(r, quinn::ReadError::ConnectionLost(_)));
            return Err(if lost { e } else { not_taken() });
        }
    }
    let Tx::Quic(s) = tx else {
        return Err(not_taken());
    };
    let stopped = async { s.stopped().await.map_err(io::Error::other) };
    match within(stall, "the file's end acknowledged", stopped).await? {
        None => Ok(()),
        Some(code) => Err(io::Error::other(format!(
            "{who} stopped the transfer (code {})",
            u64::from(code)
        ))),
    }
}

/// A channel connection, either transport.
#[derive(Clone)]
pub(super) enum Wire {
    Quic(quinn::Connection),
    Tcp(Arc<TcpConn>),
}

/// A connection over TCP: TLS 1.3 and yamux.
pub(super) struct TcpConn {
    mux: Mux,
    /// The peer endpoint's (UDP) port: the one connected to, or for a connection
    /// accepted, the one its TLS server name gives (over QUIC, the connection's own).
    port: u16,
    /// The peer's certificate.
    cert: Vec<u8>,
}

impl Wire {
    /// Tells connections apart while they live.
    pub(super) fn id(&self) -> usize {
        match self {
            Wire::Quic(c) => c.stable_id(),
            Wire::Tcp(t) => Arc::as_ptr(t) as usize,
        }
    }

    pub(super) fn is_open(&self) -> bool {
        match self {
            Wire::Quic(c) => c.close_reason().is_none(),
            Wire::Tcp(t) => t.mux.is_open(),
        }
    }

    pub(super) fn close(&self, code: u32, why: &[u8]) {
        match self {
            Wire::Quic(c) => c.close(code.into(), why),
            Wire::Tcp(t) => t.mux.close(),
        }
    }

    /// Whether a stream on it is still in use (over QUIC: the connection's own count).
    pub(super) fn busy(&self) -> bool {
        match self {
            Wire::Quic(_) => true,
            Wire::Tcp(t) => Arc::strong_count(&t.mux.life) > 1,
        }
    }

    /// Bytes received on it so far (over QUIC all its datagrams', keep-alives included;
    /// over TCP what its streams read): whether data is moving on it.
    pub(super) fn rx_bytes(&self) -> u64 {
        match self {
            Wire::Quic(c) => c.stats().udp_rx.bytes,
            Wire::Tcp(t) => t.mux.life.rx.load(Ordering::Relaxed),
        }
    }

    /// The port of the peer's endpoint, for the duplicate rule (§E.12.3).
    pub(super) fn port(&self) -> u16 {
        match self {
            Wire::Quic(c) => c.remote_address().port(),
            Wire::Tcp(t) => t.port,
        }
    }

    /// `quic` or `tcp`.
    pub(super) fn transport(&self) -> &'static str {
        match self {
            Wire::Quic(_) => "quic",
            Wire::Tcp(_) => "tcp",
        }
    }

    /// The peer's certificate.
    pub(super) fn peer_cert(&self) -> Option<Vec<u8>> {
        match self {
            Wire::Quic(c) => c
                .peer_identity()
                .and_then(|i| {
                    i.downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
                        .ok()
                })
                .and_then(|c| c.first().map(|c| c.to_vec())),
            Wire::Tcp(t) => Some(t.cert.clone()),
        }
    }

    /// Opens a stream both ways.
    pub(super) async fn open_bi(&self) -> io::Result<(Tx, Rx)> {
        match self {
            Wire::Quic(c) => {
                let (s, r) = c.open_bi().await.map_err(io::Error::other)?;
                Ok((Tx::Quic(s), Rx::Quic(r)))
            }
            Wire::Tcp(t) => t.mux.open().await,
        }
    }

    /// A stream for a one-way message: unidirectional over QUIC; over TCP one both ways
    /// that only its sender uses and ends (§E.12.8).
    pub(super) async fn open_message(&self) -> io::Result<Tx> {
        match self {
            Wire::Quic(c) => c.open_uni().await.map(Tx::Quic).map_err(io::Error::other),
            Wire::Tcp(t) => Ok(t.mux.open().await?.0),
        }
    }

    /// The next stream both ways the peer opens.
    pub(super) async fn accept_bi(&self) -> io::Result<(Tx, Rx)> {
        match self {
            Wire::Quic(c) => {
                let (s, r) = c.accept_bi().await.map_err(io::Error::other)?;
                Ok((Tx::Quic(s), Rx::Quic(r)))
            }
            Wire::Tcp(t) => t.mux.accept().await,
        }
    }
}

/// The two ends of a connection over TCP, with neither the network nor TLS: the one that
/// opens streams first, then the one that accepts them.
#[cfg(test)]
pub(super) fn wire_pair() -> (Wire, Wire) {
    fn end(io: tokio::io::DuplexStream, mode: yamux::Mode) -> Wire {
        Wire::Tcp(Arc::new(TcpConn {
            mux: Mux::start(io, mode),
            port: 0,
            cert: Vec::new(),
        }))
    }
    let (a, b) = tokio::io::duplex(1 << 16);
    (end(a, yamux::Mode::Client), end(b, yamux::Mode::Server))
}

/// [`wire_pair`] over QUIC, through this machine's loopback.
#[cfg(test)]
pub(super) async fn quic_pair() -> (Wire, Wire) {
    let (a, b) = crate::quic::client::conn_pair().await;
    (Wire::Quic(a), Wire::Quic(b))
}

/// A QUIC connection to `addr`, if its handshake completes within `wait`.
pub(super) async fn connect_quic(
    ep: &quinn::Endpoint,
    addr: SocketAddr,
    name: &str,
    wait: Duration,
) -> io::Result<Wire> {
    let connecting = ep.connect(addr, "idn-site").map_err(io::Error::other)?;
    match tokio::time::timeout(wait, connecting).await {
        Ok(Ok(c)) => Ok(Wire::Quic(c)),
        Ok(Err(e)) => Err(io::Error::other(format!("channel to {name}: {e}"))),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("channel to {name}: no answer over QUIC (UDP blocked?)"),
        )),
    }
}

/// The TLS server name a TCP connection asks for: `p<port>.idn-site`, with the
/// connecting endpoint's own port, so that the peer tells its endpoints apart as QUIC's
/// source port does (§E.12.3). Certificates are checked by site, not by name.
fn server_name(port: u16) -> String {
    format!("p{port}.idn-site")
}

fn port_of_name(name: Option<&str>) -> Option<u16> {
    name?
        .strip_prefix('p')?
        .strip_suffix(".idn-site")?
        .parse()
        .ok()
}

/// No delay for small writes, and keep-alive every 5 s so that a dead peer or path ends
/// the connection as QUIC's idle timeout does (§E.12.3, §E.12.8).
fn tune(tcp: &tokio::net::TcpStream) {
    let _ = tcp.set_nodelay(true);
    crate::mux::limit_unsent(tcp);
    let ka = socket2::TcpKeepalive::new()
        .with_time(KEEP_ALIVE)
        .with_interval(KEEP_ALIVE);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let ka = ka.with_retries((IDLE_TIMEOUT.as_secs() / KEEP_ALIVE.as_secs()) as u32);
    let s = socket2::SockRef::from(tcp);
    let _ = s.set_tcp_keepalive(&ka);
    // (Unacknowledged data: given up after the idle timeout too.)
    #[cfg(target_os = "linux")]
    let _ = s.set_tcp_user_timeout(Some(IDLE_TIMEOUT));
}

/// A TCP connection to `addr` (TLS 1.3, ALPN `idn-channel/1`, yamux), from this device's
/// endpoint on port `mine`.
pub(super) async fn connect_tcp(
    addr: SocketAddr,
    tls: Arc<rustls::ClientConfig>,
    mine: u16,
) -> io::Result<Wire> {
    let work = async move {
        let tcp = tokio::net::TcpStream::connect(addr).await?;
        tune(&tcp);
        let name =
            rustls::pki_types::ServerName::try_from(server_name(mine)).map_err(io::Error::other)?;
        let tls = tokio_rustls::TlsConnector::from(tls)
            .connect(name, tcp)
            .await?;
        let (_, s) = tls.get_ref();
        if s.alpn_protocol() != Some(ALPN) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "not an IDN channel endpoint",
            ));
        }
        let cert = s
            .peer_certificates()
            .and_then(|c| c.first())
            .map(|c| c.to_vec())
            .ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "no certificate"))?;
        Ok(Wire::Tcp(Arc::new(TcpConn {
            mux: Mux::start(tls, yamux::Mode::Client),
            port: addr.port(),
            cert,
        })))
    };
    tokio::time::timeout(CONNECT_TIMEOUT, work)
        .await
        .unwrap_or_else(|_| {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "no answer over TCP",
            ))
        })
}

/// Accepts TCP connections until `stop`: the TLS handshake checks the peer's device
/// certificate against the site CA and the CRL, as over QUIC.
pub(super) async fn tcp_accept_loop(
    listener: tokio::net::TcpListener,
    tls: Arc<rustls::ServerConfig>,
    ch: Weak<Channel>,
    stop: Arc<tokio::sync::Notify>,
) {
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    loop {
        let (tcp, from) = tokio::select! {
            _ = stop.notified() => return,
            r = listener.accept() => match r {
                Ok(a) => a,
                Err(_) => {
                    // (Out of descriptors, say: not a reason to stop listening.)
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let (acceptor, ch) = (acceptor.clone(), ch.clone());
        tokio::spawn(async move {
            tune(&tcp);
            let Ok(Ok(tls)) = tokio::time::timeout(CONNECT_TIMEOUT, acceptor.accept(tcp)).await
            else {
                return;
            };
            let (_, s) = tls.get_ref();
            if s.alpn_protocol() != Some(ALPN) {
                return;
            }
            let Some(cert) = s
                .peer_certificates()
                .and_then(|c| c.first())
                .map(|c| c.to_vec())
            else {
                return;
            };
            let port = port_of_name(s.server_name()).unwrap_or(from.port());
            let wire = Wire::Tcp(Arc::new(TcpConn {
                mux: Mux::start(tls, yamux::Mode::Server),
                port,
                cert,
            }));
            match ch.upgrade() {
                Some(ch) => ch.accepted(wire),
                None => wire.close(0, b"closed"),
            }
        });
    }
}

/// The connection's yamux session ([`crate::mux`], as the link's WebSocket transport,
/// idn-link.md §L.4.2), and its life as its streams see it.
struct Mux {
    inner: Arc<crate::mux::Mux>,
    /// Its end; one more holder per half of a stream not yet dropped.
    life: Arc<Life>,
}

impl Mux {
    fn start<T>(io: T, mode: yamux::Mode) -> Mux
    where
        T: AsyncRead + AsyncWrite + std::marker::Send + Unpin + 'static,
    {
        let inner = Arc::new(crate::mux::Mux::start(io, mode));
        let life = Arc::new(Life {
            ended: AtomicBool::new(false),
            dead: tokio_util::sync::CancellationToken::new(),
            rx: AtomicU64::new(0),
        });
        // (Not a holder of its life: only streams' halves count as live.)
        let (life2, dead, watch) = (Arc::downgrade(&life), life.dead.clone(), inner.clone());
        tokio::spawn(async move {
            watch.ended().await;
            if let Some(l) = life2.upgrade() {
                l.ended.store(true, Ordering::Release);
            }
            dead.cancel();
        });
        Mux { inner, life }
    }

    fn halves(&self, s: crate::mux::MuxStream) -> (Tx, Rx) {
        let (r, w) = tokio::io::split(s.stream);
        (
            Tx::Tcp(w, self.life.clone(), s.class),
            Rx::Tcp(r, self.life.clone()),
        )
    }

    async fn open(&self) -> io::Result<(Tx, Rx)> {
        let s = self.inner.open().await.map_err(gone)?;
        Ok(self.halves(s))
    }

    async fn accept(&self) -> io::Result<(Tx, Rx)> {
        let s = self.inner.accept().await.map_err(gone)?;
        Ok(self.halves(s))
    }

    fn is_open(&self) -> bool {
        self.inner.is_open() && !self.life.ended.load(Ordering::Relaxed)
    }

    fn close(&self) {
        self.inner.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_name_carries_the_endpoint_port() {
        assert_eq!(port_of_name(Some(server_name(29210).as_str())), Some(29210));
        assert_eq!(port_of_name(Some("idn-site")), None);
        assert_eq!(port_of_name(Some("p99999.idn-site")), None);
        assert_eq!(port_of_name(None), None);
    }
}
