//! A channel connection over QUIC or, where UDP is blocked, over TCP: TLS 1.3 with the
//! same certificates, checks and ALPN, and streams multiplexed by yamux (§E.12.8). Above
//! this module both are the same: streams both ways, the peer's certificate, a close.

use super::*;
use std::future::Future as _;
use std::net::SocketAddr;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt as _, TokioAsyncReadCompatExt as _};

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
/// How long a yamux session's close may take before the connection counts as ended.
const MUX_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

type MuxStream = Compat<yamux::Stream>;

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
    /// session no longer driven (closed here) would otherwise wait for ever (lab F9).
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
    Tcp(tokio::io::WriteHalf<MuxStream>, Arc<Life>),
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
            Tx::Tcp(s, life) => life.guard(async { s.write_all(b).await.map_err(gone) }).await,
        }
    }

    /// Ends the stream: everything written.
    pub(super) async fn finish(&mut self) -> io::Result<()> {
        match self {
            Tx::Quic(s) => s.finish().map_err(io::Error::other),
            Tx::Tcp(s, life) => life.guard(async { s.shutdown().await.map_err(gone) }).await,
        }
    }

    /// File streams go last on their connection (§E.12.5). yamux has no priorities: it
    /// sends its streams' frames (16 KiB) in turn, so another stream's data waits behind a
    /// frame or so of the file's (and what TCP already holds), not behind the file; the
    /// cap and the slow-down for video trouble apply as over QUIC (§E.12.8).
    pub(super) fn files_last(&mut self) {
        if let Tx::Quic(s) = self {
            let _ = s.set_priority(-1);
        }
    }

    pub(super) fn is_tcp(&self) -> bool {
        matches!(self, Tx::Tcp(..))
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
            Rx::Quic(s) => crate::quic::read_len(s, len).await,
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
/// whole file (§E.12.5). Over QUIC: every byte and the end acknowledged. Over TCP: the
/// fetcher's one byte once it has read to the end, then its own end (yamux acknowledges
/// no stream's end, and a stream dropped half-read ends just the same).
pub(super) async fn taken(tx: &mut Tx, rx: &mut Rx, who: &str) -> io::Result<()> {
    match tx {
        Tx::Quic(s) => match s.stopped().await {
            Ok(None) => Ok(()),
            Ok(Some(code)) => Err(io::Error::other(format!(
                "{who} stopped the transfer (code {})",
                u64::from(code)
            ))),
            Err(e) => Err(io::Error::other(e)),
        },
        Tx::Tcp(..) => {
            let mut b = [0u8; 16];
            let mut acked = false;
            loop {
                match rx.read(&mut b).await {
                    Ok(Some(_)) => acked = true,
                    Ok(None) if acked => return Ok(()),
                    _ => return Err(io::Error::other(format!("{who} stopped the transfer"))),
                }
            }
        }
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
        let name = rustls::pki_types::ServerName::try_from(server_name(mine))
            .map_err(io::Error::other)?;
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

/// yamux over a byte stream, driven by a task of its own (as the link's WebSocket
/// transport, idn-link.md §L.4.2): opening streams is asked of it over a channel, and
/// streams the peer opens come out of another. Its streams' windows are yamux's 256 KiB.
struct Mux {
    open: mpsc::Sender<oneshot::Sender<io::Result<yamux::Stream>>>,
    inbound: tokio::sync::Mutex<mpsc::UnboundedReceiver<yamux::Stream>>,
    /// Its end; one more holder per half of a stream not yet dropped.
    life: Arc<Life>,
    /// A close was asked for.
    closing: AtomicBool,
    stop: Arc<tokio::sync::Notify>,
}

impl Mux {
    fn start<T>(io: T, mode: yamux::Mode) -> Mux
    where
        T: AsyncRead + AsyncWrite + std::marker::Send + Unpin + 'static,
    {
        let mut cfg = yamux::Config::default();
        cfg.set_max_num_streams(512);
        let mut conn = yamux::Connection::new(io.compat(), cfg, mode);
        let (open, mut open_rx) = mpsc::channel::<oneshot::Sender<io::Result<yamux::Stream>>>(64);
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let life = Arc::new(Life {
            ended: AtomicBool::new(false),
            dead: tokio_util::sync::CancellationToken::new(),
            rx: AtomicU64::new(0),
        });
        let stop = Arc::new(tokio::sync::Notify::new());
        // (Not a holder of its life: only streams' halves count as live.)
        let (life2, dead, stop2) = (Arc::downgrade(&life), life.dead.clone(), stop.clone());
        tokio::spawn(async move {
            let mut pending: Option<oneshot::Sender<io::Result<yamux::Stream>>> = None;
            let mut stopping = std::pin::pin!(stop2.notified());
            let drive = std::future::poll_fn(|cx| {
                use std::task::Poll;
                if stopping.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(());
                }
                // Streams asked for.
                loop {
                    if pending.is_none()
                        && let Poll::Ready(Some(tx)) = open_rx.poll_recv(cx)
                    {
                        pending = Some(tx);
                    }
                    let Some(tx) = pending.take() else { break };
                    match conn.poll_new_outbound(cx) {
                        Poll::Ready(r) => {
                            let _ = tx.send(r.map_err(gone));
                        }
                        Poll::Pending => {
                            pending = Some(tx);
                            break;
                        }
                    }
                }
                // The peer's streams; this also moves every stream's bytes.
                loop {
                    match conn.poll_next_inbound(cx) {
                        Poll::Ready(Some(Ok(s))) => {
                            let _ = in_tx.send(s);
                        }
                        Poll::Ready(Some(Err(_))) | Poll::Ready(None) => return Poll::Ready(()),
                        Poll::Pending => return Poll::Pending,
                    }
                }
            });
            drive.await;
            if let Some(l) = life2.upgrade() {
                l.ended.store(true, Ordering::Release);
            }
            dead.cancel();
            // A peer that stopped reading would hold the close for ever.
            let _ = tokio::time::timeout(
                MUX_CLOSE_TIMEOUT,
                std::future::poll_fn(|cx| conn.poll_close(cx)),
            )
            .await;
        });
        Mux {
            open,
            inbound: tokio::sync::Mutex::new(in_rx),
            life,
            closing: AtomicBool::new(false),
            stop,
        }
    }

    fn halves(&self, s: yamux::Stream) -> (Tx, Rx) {
        let (r, w) = tokio::io::split(s.compat());
        (
            Tx::Tcp(w, self.life.clone()),
            Rx::Tcp(r, self.life.clone()),
        )
    }

    async fn open(&self) -> io::Result<(Tx, Rx)> {
        let (tx, rx) = oneshot::channel();
        self.open
            .send(tx)
            .await
            .map_err(|_| gone("the connection ended"))?;
        let s = rx.await.map_err(|_| gone("the connection ended"))??;
        Ok(self.halves(s))
    }

    async fn accept(&self) -> io::Result<(Tx, Rx)> {
        let s = self
            .inbound
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| gone("the connection ended"))?;
        Ok(self.halves(s))
    }

    fn is_open(&self) -> bool {
        !self.closing.load(Ordering::Relaxed) && !self.life.ended.load(Ordering::Relaxed)
    }

    fn close(&self) {
        self.closing.store(true, Ordering::Relaxed);
        self.stop.notify_one();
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
