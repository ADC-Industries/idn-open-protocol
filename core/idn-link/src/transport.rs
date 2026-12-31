//! The link's two transports (idn-link.md §L.4): QUIC, and a WebSocket carrying IDN's own TLS with
//! yamux streams inside it, for networks (and Cloudflare Tunnels) that pass only HTTPS.
//! Above this module both are the same: streams both ways, the ALPN negotiated and the
//! peer's certificate. A link on the WebSocket may move to QUIC once it is up (idn-link.md §L.4.4,
//! `punch.rs`).

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use rustls::pki_types::{CertificateDer, ServerName};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;

/// One half of a stream.
pub type Send = Box<dyn SendHalf>;

/// A stream's sending half: its bytes, and its priority on the link.
pub trait SendHalf: AsyncWrite + std::marker::Send + Unpin {
    /// This stream's priority among the link's (QUIC: higher goes first, 0 by default;
    /// file streams are sent below the rest, idn-link.md §L.9.2). On the WebSocket its
    /// class in the session's priority writer ([`idn_open_protocol::mux::Class`]).
    fn set_priority(&self, _priority: i32) {}
}

impl SendHalf for quinn::SendStream {
    fn set_priority(&self, priority: i32) {
        let _ = quinn::SendStream::set_priority(self, priority);
    }
}

impl<T: AsyncRead + AsyncWrite + std::marker::Send> SendHalf for tokio::io::WriteHalf<T> {}

impl SendHalf for tokio::io::DuplexStream {}
/// The other half of a stream.
pub type Recv = Box<dyn AsyncRead + std::marker::Send + Unpin>;

/// The WebSocket subprotocol (idn-link.md §L.4.2).
pub const WS_PROTOCOL: &str = "idn-machine.1";
/// The path the Site Manager serves the WebSocket link on.
pub const WS_PATH: &str = "/idn/link";

/// How long a connection attempt may take.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

use idn_common::err::other as err;

/// An established link, either transport.
#[derive(Clone)]
pub struct Link {
    inner: Inner,
    /// The ALPN agreed (`idn-machine/1` or `idn-machine-join/1`).
    pub alpn: Vec<u8>,
    /// The peer's certificate chain, if it presented one.
    pub peer_certs: Option<Vec<CertificateDer<'static>>>,
    /// `quic` or `websocket`.
    pub transport: &'static str,
    /// The peer's address as seen here (for a WebSocket behind a tunnel: the tunnel's).
    pub remote: String,
}

#[derive(Clone)]
enum Inner {
    /// A QUIC connection, with its own endpoint when it has one (a machine's side): a
    /// close waits for that endpoint to have sent it.
    Quic(quinn::Connection, Option<quinn::Endpoint>),
    Mux(Mux),
}

impl Link {
    /// Opens a stream both ways.
    pub async fn open(&self) -> io::Result<(Send, Recv)> {
        match &self.inner {
            Inner::Quic(c, _) => {
                let (s, r) = c.open_bi().await.map_err(crate::busy::io_error)?;
                Ok((Box::new(s), Box::new(r)))
            }
            Inner::Mux(m) => m.open().await,
        }
    }

    /// The next stream the peer opened; an error once the link has ended.
    pub async fn accept(&self) -> io::Result<(Send, Recv)> {
        match &self.inner {
            Inner::Quic(c, _) => {
                let (s, r) = c.accept_bi().await.map_err(crate::busy::io_error)?;
                Ok((Box::new(s), Box::new(r)))
            }
            Inner::Mux(m) => m.accept().await,
        }
    }

    /// Ends the link: the peer is told (QUIC's close with `reason`; on the WebSocket,
    /// yamux's end and the WebSocket's close), once the link's tasks get to send it.
    pub fn close(&self, reason: &str) {
        match &self.inner {
            Inner::Quic(c, _) => c.close(0u32.into(), reason.as_bytes()),
            Inner::Mux(m) => m.close(),
        }
    }

    /// Ends the link for want of room: the peer reads it as busy ([`crate::busy`]) and
    /// tries again soon (on the WebSocket it only sees the link end).
    pub fn close_busy(&self) {
        match &self.inner {
            Inner::Quic(c, _) => c.close(idn_nat::door::BUSY.into(), b"busy: try again"),
            Inner::Mux(m) => m.close(),
        }
    }

    /// [`close`](Self::close), then waits up to `within` for the close to have gone out
    /// (QUIC: the machine's endpoint idle; the WebSocket: its close sent): for a program
    /// about to exit, whose peer would otherwise notice only when the link times out.
    pub async fn close_sent(&self, reason: &str, within: Duration) {
        self.close(reason);
        match &self.inner {
            Inner::Quic(_, Some(ep)) => {
                let _ = tokio::time::timeout(within, ep.wait_idle()).await;
            }
            // (The Site Manager's shared endpoint: its driver sends the close at once.)
            Inner::Quic(_, None) => {
                tokio::time::sleep(within.min(Duration::from_millis(50))).await;
            }
            Inner::Mux(m) => {
                let _ = tokio::time::timeout(within, m.closed()).await;
            }
        }
    }

    /// Resolves when the link has ended.
    pub async fn closed(&self) {
        match &self.inner {
            Inner::Quic(c, _) => {
                c.closed().await;
            }
            Inner::Mux(m) => m.closed().await,
        }
    }

    /// What the link has carried since it began, as its transport counts it
    /// (idn-link.md §L.4.9): read twice, the difference is the traffic between.
    pub fn stats(&self) -> LinkStats {
        match &self.inner {
            Inner::Quic(c, _) => {
                let s = c.stats();
                LinkStats {
                    sent_bytes: s.udp_tx.bytes,
                    received_bytes: s.udp_rx.bytes,
                    sent_packets: Some(s.path.sent_packets),
                    lost_packets: Some(s.path.lost_packets),
                }
            }
            Inner::Mux(m) => LinkStats {
                sent_bytes: m.counts.sent.load(Ordering::Relaxed),
                received_bytes: m.counts.received.load(Ordering::Relaxed),
                sent_packets: None,
                lost_packets: None,
            },
        }
    }
}

/// What a link has carried since it began ([`Link::stats`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkStats {
    /// Bytes sent: QUIC's UDP payloads; on the WebSocket, the bytes of IDN's TLS inside it.
    pub sent_bytes: u64,
    /// Bytes received, counted as the sent ones are.
    pub received_bytes: u64,
    /// QUIC's packets sent (none on the WebSocket: TCP keeps its losses to itself).
    pub sent_packets: Option<u64>,
    /// Of those, the ones QUIC found lost (none on the WebSocket).
    pub lost_packets: Option<u64>,
}

/// The bytes through a WebSocket link's byte stream, each way.
#[derive(Debug, Default)]
struct Counts {
    sent: AtomicU64,
    received: AtomicU64,
}

/// A byte stream with what is read and written through it counted in [`Counts`].
struct Counted<T> {
    io: T,
    counts: Arc<Counts>,
}

impl<T: AsyncRead + Unpin> AsyncRead for Counted<T> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = std::pin::Pin::new(&mut self.io).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &r {
            let n = (buf.filled().len() - before) as u64;
            self.counts.received.fetch_add(n, Ordering::Relaxed);
        }
        r
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Counted<T> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        let r = std::pin::Pin::new(&mut self.io).poll_write(cx, buf);
        if let std::task::Poll::Ready(Ok(n)) = &r {
            self.counts.sent.fetch_add(*n as u64, Ordering::Relaxed);
        }
        r
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

/// A byte stream that ends with an error once more than `left` bytes were read from it.
struct AtMost<T> {
    io: T,
    left: u64,
}

impl<T: AsyncRead + Unpin> AsyncRead for AtMost<T> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = std::pin::Pin::new(&mut self.io).poll_read(cx, buf);
        if let std::task::Poll::Ready(Ok(())) = &r {
            let n = (buf.filled().len() - before) as u64;
            match self.left.checked_sub(n) {
                Some(left) => self.left = left,
                None => return std::task::Poll::Ready(Err(err("more sent than a join needs"))),
            }
        }
        r
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for AtMost<T> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

// ---------------------------------------------------------------------------------------
// QUIC

/// How long a QUIC link may hear nothing before it counts as lost, by default: a
/// machine whose power was cut is offline at the Site Manager about this long after.
pub const QUIC_IDLE_DEFAULT: Duration = Duration::from_secs(10);
/// The bounds `IDN_LINK_IDLE_S` is held to, seconds.
const QUIC_IDLE_RANGE: (u64, u64) = (3, 300);

/// The QUIC link's idle timeout: `IDN_LINK_IDLE_S` (seconds, 3-300) or
/// [`QUIC_IDLE_DEFAULT`]. Both sides send theirs; the shorter holds.
pub fn quic_idle() -> Duration {
    quic_idle_from(idn_common::switches::value("IDN_LINK_IDLE_S").as_deref())
}

fn quic_idle_from(v: Option<&str>) -> Duration {
    v.and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| Duration::from_secs(s.clamp(QUIC_IDLE_RANGE.0, QUIC_IDLE_RANGE.1)))
        .unwrap_or(QUIC_IDLE_DEFAULT)
}

/// The keep-alive for an idle timeout of `idle`: a third of it (two lost in a row are
/// still within it), at least one second. One small packet each way per interval.
fn quic_keep_alive(idle: Duration) -> Duration {
    (idle / 3).max(Duration::from_secs(1))
}

/// The door's settings for the machine link: its keep-alive, and an idle timeout at least
/// the link's (each client sends its own; the shorter holds, so a service that wants a
/// longer one raises `idle_timeout` without changing the machines').
pub fn door_limits() -> idn_nat::door::DoorLimits {
    let idle = quic_idle();
    let d = idn_nat::door::DoorLimits::default();
    idn_nat::door::DoorLimits {
        keep_alive: quic_keep_alive(idle),
        idle_timeout: d.idle_timeout.max(idle),
        ..d
    }
}

fn quic_transport() -> Arc<quinn::TransportConfig> {
    let idle = quic_idle();
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(quic_keep_alive(idle)));
    // (At most 300 s: always within QUIC's range.)
    t.max_idle_timeout(Some(idle.try_into().expect("idle timeout in range")));
    t.max_concurrent_bidi_streams(256u32.into());
    Arc::new(t)
}

/// A QUIC connection is watched after its handshake for the door closing it as busy (a
/// door with no room closes a connection as soon as its handshake is done), so the caller
/// learns it from the connect, not from the link's first use: two round trips and this...
pub const ADMIT_EXTRA: Duration = Duration::from_millis(100);
/// ... at most this.
pub const ADMIT_MOST: Duration = Duration::from_secs(1);

/// Connects over QUIC to `host:port`, sending `name` as the TLS server name (the site's,
/// [`crate::tls::site_name`]: on a UDP port several sites share it picks the site). A
/// name with several addresses: each tried, those this machine has a route to first
/// (`first_to_answer`). A door that had no room ends it with an error
/// [`crate::busy::classify`] reads as busy.
pub async fn connect_quic(
    hostport: &str,
    tls: rustls::ClientConfig,
    name: &str,
) -> io::Result<Link> {
    let addrs = by_route(crate::blocking::addresses_of(hostport).await?, |a| {
        idn_common::net::local_addr_towards(a.ip()).is_some()
    });
    if addrs.is_empty() {
        return Err(err(format!("{hostport}: no address")));
    }
    first_to_answer(addrs, |addr| {
        let tls = tls.clone();
        async move {
            let bind: SocketAddr = if addr.is_ipv6() {
                "[::]:0".parse().unwrap()
            } else {
                "0.0.0.0:0".parse().unwrap()
            };
            let ep = quinn::Endpoint::client(bind)?;
            connect_quic_on(ep, addr, tls, CONNECT_TIMEOUT, name).await
        }
    })
    .await
}

/// How long one of a name's addresses gets before the next is tried beside it.
const NEXT_ADDRESS: Duration = Duration::from_millis(300);

/// A name's addresses with those `routed` first, else in the order given: a name often
/// has an IPv6 address on a network without IPv6.
fn by_route(mut addrs: Vec<SocketAddr>, routed: impl Fn(&SocketAddr) -> bool) -> Vec<SocketAddr> {
    addrs.sort_by_cached_key(|a| !routed(a));
    addrs
}

/// The first of `addrs` that `connect` reaches: the next is begun when one failed, or
/// after [`NEXT_ADDRESS`] with no answer, the ones before still waited for (a lost packet
/// answers with silence, and the caller may not wait long enough for one address after
/// the other). A door that says it is busy ends it, as with one address; else the last
/// error once all have failed.
async fn first_to_answer<T, F>(
    addrs: Vec<SocketAddr>,
    mut connect: impl FnMut(SocketAddr) -> F,
) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    let mut left = addrs.into_iter();
    let mut tries = futures::stream::FuturesUnordered::new();
    loop {
        if let Some(a) = left.next() {
            tries.push(connect(a));
        }
        let more = left.len() > 0;
        tokio::select! {
            r = tries.next() => match r {
                Some(Ok(t)) => return Ok(t),
                Some(Err(e)) => {
                    let busy = crate::busy::classify(&e) == crate::busy::Attempt::Busy;
                    if busy || (!more && tries.is_empty()) {
                        return Err(e);
                    }
                }
                None => return Err(err("no address")),
            },
            _ = tokio::time::sleep(NEXT_ADDRESS), if more => {}
        }
    }
}

/// Connects over QUIC to `addr` from a socket of the caller's: the one hole punching
/// learned the public address of and opened the NAT from (idn-link.md §L.4.4); `name` as
/// for [`connect_quic`].
pub async fn connect_quic_from(
    sock: std::net::UdpSocket,
    addr: SocketAddr,
    tls: rustls::ClientConfig,
    timeout: Duration,
    name: &str,
) -> io::Result<Link> {
    let ep = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        sock,
        Arc::new(quinn::TokioRuntime),
    )?;
    connect_quic_on(ep, addr, tls, timeout, name).await
}

async fn connect_quic_on(
    mut ep: quinn::Endpoint,
    addr: SocketAddr,
    tls: rustls::ClientConfig,
    timeout: Duration,
    name: &str,
) -> io::Result<Link> {
    let mut cfg = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(err)?,
    ));
    cfg.transport_config(quic_transport());
    ep.set_default_client_config(cfg);
    let connecting = ep.connect(addr, name).map_err(err)?;
    let conn = tokio::time::timeout(timeout, connecting)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("UDP {addr}: no answer")))?
        .map_err(crate::busy::io_error)?;
    // A door with no room closes it now: said here (the error kept for the caller).
    let watch = (conn.rtt() * 2 + ADMIT_EXTRA).min(ADMIT_MOST);
    if let Ok(e) = tokio::time::timeout(watch, conn.closed()).await {
        return Err(crate::busy::io_error(e));
    }
    // The endpoint lives as long as the connection.
    let (c, e) = (conn.clone(), ep.clone());
    tokio::spawn(async move {
        c.closed().await;
        e.wait_idle().await;
    });
    Ok(quic_link(conn, Some(ep)))
}

fn quic_link(conn: quinn::Connection, ep: Option<quinn::Endpoint>) -> Link {
    let alpn = conn
        .handshake_data()
        .and_then(|h| h.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .and_then(|h| h.protocol)
        .unwrap_or_default();
    let peer_certs = conn
        .peer_identity()
        .and_then(|p| p.downcast::<Vec<CertificateDer<'static>>>().ok())
        .map(|b| *b);
    Link {
        remote: conn.remote_address().to_string(),
        inner: Inner::Quic(conn, ep),
        alpn,
        peer_certs,
        transport: "quic",
    }
}

/// The Site Manager's QUIC side: the machine link's service on the site's door
/// (idn-nat.md §NAT.6), whose socket STUN and hole punching share (idn-link.md §L.4.4).
pub struct QuicServer {
    door: Arc<idn_nat::door::Door>,
    /// Links and joins whose handshake finished.
    links: tokio::sync::Mutex<Arrivals>,
}

/// What the door hands the machine link's two services.
struct Arrivals {
    links: mpsc::Receiver<idn_nat::door::Arrival>,
    joins: mpsc::Receiver<idn_nat::door::Arrival>,
}

/// What a machine link may hold once it is known to be one: its streams (no one-way
/// ones), and bytes ahead each way (quinn's own defaults are unbounded).
const LINK_LIMITS: idn_nat::door::Limits = idn_nat::door::Limits {
    idle_timeout: None,
    bi_streams: 256,
    uni_streams: 0,
    receive_window: 32 << 20,
    send_window: 32 << 20,
};

/// What a join may hold, whose client nobody vouched for yet: the one stream it asks on,
/// and little more ahead than the longest ask. (It had an enrolled machine's limits, so
/// anyone who reached the door could fill the Site Manager's memory.)
const JOIN_LIMITS: idn_nat::door::Limits = idn_nat::door::Limits {
    idle_timeout: None,
    bi_streams: 1,
    uni_streams: 0,
    receive_window: 64 << 10,
    send_window: 256 << 10,
};

/// The bytes a join on the WebSocket may send in all, inside its TLS: twice the
/// longest ask.
const JOIN_BYTES: u64 = 128 << 10;

impl QuicServer {
    /// The machine link on `door`, presenting `creds`' certificate with the site CA `ca_der`
    /// after it and checking machines' against `creds`' anchor ([`crate::tls::door_tls`]).
    /// `site`: on a door several sites share, this site's name
    /// ([`crate::tls::site_name`]), which its machines send; `None` on a door of its own
    /// (any name taken, an older machine's too).
    pub fn on_door(
        door: Arc<idn_nat::door::Door>,
        creds: Arc<idn_open_protocol::trust::pki::DeviceCreds>,
        ca_der: Vec<u8>,
        site: Option<String>,
    ) -> QuicServer {
        let (join_creds, join_ca) = (creds.clone(), ca_der.clone());
        let joins = door.add(idn_nat::door::Service {
            name: "machine join",
            tls: Box::new(move || crate::tls::join_tls(&join_creds, &join_ca)),
            site: site.clone(),
            tls_changes: Some(idn_nat::door::TlsChanges::new()),
            limits: Box::new(|| JOIN_LIMITS),
        });
        let links = door.add(idn_nat::door::Service {
            name: "machine link",
            tls: Box::new(move || crate::tls::door_tls(&creds, &ca_der)),
            site,
            // Made from what is fixed here (the key, the two certificates; the anchor is
            // shared, its CRL read at each check): the same every time, so asked once.
            tls_changes: Some(idn_nat::door::TlsChanges::new()),
            limits: Box::new(|| LINK_LIMITS),
        });
        QuicServer {
            door,
            links: tokio::sync::Mutex::new(Arrivals { links, joins }),
        }
    }

    /// The address the door's socket is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.door.local_addr()
    }

    /// The door's address as `server` (a STUN server) sees it.
    pub async fn public_addr(
        &self,
        server: SocketAddr,
        timeout: Duration,
    ) -> io::Result<SocketAddr> {
        self.door.public_addr(server, timeout).await
    }

    /// Sends hole-punching packets to `to` from the door's socket for `window`.
    pub fn punch(&self, to: SocketAddr, window: Duration) {
        self.door.punch(to, window);
    }

    /// The next link, or a machine joining ([`crate::tls::ALPN_JOIN`]); `None` once the
    /// door closed. (TLS proved who a machine is, so it is no longer counted against the
    /// door's handshakes; a join is counted by its server from here, among the joins.)
    pub async fn accept(&self) -> Option<Link> {
        let a = {
            let mut q = self.links.lock().await;
            let Arrivals { links, joins } = &mut *q;
            tokio::select! {
                Some(a) = links.recv() => a,
                Some(a) = joins.recv() => a,
                else => return None,
            }
        };
        drop(a.counted);
        Some(quic_link(a.conn, None))
    }

    /// Closes the door: every link on it, and no more accepted.
    pub fn close(&self) {
        self.door.close();
    }
}

// ---------------------------------------------------------------------------------------
// WebSocket: bytes over binary messages, IDN's TLS over the bytes, yamux over the TLS.

/// A WebSocket's messages as a byte stream both ways.
fn ws_bytes<St, Si>(stream: St, sink: Si) -> impl AsyncRead + AsyncWrite + std::marker::Send + Unpin
where
    St: futures::Stream<Item = io::Result<Bytes>> + std::marker::Send + Unpin + 'static,
    Si: futures::Sink<Bytes, Error = io::Error> + std::marker::Send + Unpin + 'static,
{
    let reader = tokio_util::io::StreamReader::new(stream);
    let writer = tokio_util::io::SinkWriter::new(tokio_util::io::CopyToBytes::new(sink));
    tokio::io::join(reader, writer)
}

/// Binary messages only; a close (or an error) ends the stream; pings are answered by
/// the WebSocket library.
fn tungstenite_bytes<S>(
    ws: tokio_tungstenite::WebSocketStream<S>,
) -> impl AsyncRead + AsyncWrite + std::marker::Send + Unpin
where
    S: AsyncRead + AsyncWrite + std::marker::Send + Unpin + 'static,
{
    use tokio_tungstenite::tungstenite::Message;
    let (sink, stream) = ws.split();
    let stream = stream
        .take_while(|m| futures::future::ready(matches!(m, Ok(m) if !m.is_close())))
        .filter_map(|m| {
            futures::future::ready(match m {
                Ok(Message::Binary(b)) => Some(Ok(b)),
                _ => None,
            })
        });
    let sink = sink
        .sink_map_err(err)
        .with(|b: Bytes| futures::future::ready(Ok::<_, io::Error>(Message::Binary(b))));
    ws_bytes(Box::pin(stream), Box::pin(sink))
}

/// An upgraded WebSocket (axum) as bytes both ways: binary messages only, a close ends
/// it. (MQTT over WebSocket uses it too.)
pub fn axum_bytes(
    ws: axum::extract::ws::WebSocket,
) -> impl AsyncRead + AsyncWrite + std::marker::Send + Unpin {
    axum_bytes_with_text(ws, |_, _| {})
}

/// [`axum_bytes`], each text message given to `text` as it comes, with how many bytes the
/// binary messages before it carried (where it falls among the bytes).
pub fn axum_bytes_with_text(
    ws: axum::extract::ws::WebSocket,
    text: impl FnMut(u64, &str) + std::marker::Send + 'static,
) -> impl AsyncRead + AsyncWrite + std::marker::Send + Unpin {
    use axum::extract::ws::Message;
    let (sink, stream) = ws.split();
    let sink = sink
        .sink_map_err(err)
        .with(|b: Bytes| futures::future::ready(Ok::<_, io::Error>(Message::Binary(b))));
    ws_bytes(Box::pin(axum_incoming(stream, text)), Box::pin(sink))
}

/// How many answers to text messages wait to go out ([`axum_bytes_answering`]); more
/// are dropped (a client that sends text and reads nothing).
const ANSWERS_WAITING: usize = 16;

/// [`axum_bytes_with_text`], with a text message sent back for each answer `text` gives:
/// the answers go out between the binary messages, whose order is kept (one task sends
/// both, in the order each came). The binary messages' end (the writer shut down or
/// dropped) closes the WebSocket, as with [`axum_bytes`].
pub fn axum_bytes_answering(
    ws: axum::extract::ws::WebSocket,
    mut text: impl FnMut(u64, &str) -> Option<String> + std::marker::Send + 'static,
) -> impl AsyncRead + AsyncWrite + std::marker::Send + Unpin {
    use axum::extract::ws::Message;
    let (mut sink, stream) = ws.split();
    // (Bounded: the WebSocket's pace holds the writer back, as when it wrote there itself.)
    let (bin_tx, mut bin_rx) = futures::channel::mpsc::channel::<Bytes>(8);
    let (text_tx, mut text_rx) = mpsc::channel::<String>(ANSWERS_WAITING);
    tokio::spawn(async move {
        loop {
            let m = tokio::select! {
                b = bin_rx.next() => match b {
                    Some(b) => Message::Binary(b),
                    None => break,
                },
                Some(t) = text_rx.recv() => Message::Text(t.into()),
            };
            if sink.send(m).await.is_err() {
                return;
            }
        }
        let _ = sink.close().await;
    });
    let incoming = axum_incoming(stream, move |at, t| {
        if let Some(a) = text(at, t) {
            let _ = text_tx.try_send(a);
        }
    });
    ws_bytes(Box::pin(incoming), Box::pin(bin_tx.sink_map_err(err)))
}

/// An upgraded WebSocket's (axum) incoming binary messages as bytes, until a close (or an
/// error); each text message given to `text` as it comes, with how many bytes the binary
/// messages before it carried.
fn axum_incoming(
    stream: futures::stream::SplitStream<axum::extract::ws::WebSocket>,
    mut text: impl FnMut(u64, &str) + std::marker::Send + 'static,
) -> impl futures::Stream<Item = io::Result<Bytes>> + std::marker::Send + 'static {
    use axum::extract::ws::Message;
    let mut seen = 0u64;
    stream
        .take_while(|m| {
            futures::future::ready(matches!(m, Ok(m) if !matches!(m, Message::Close(_))))
        })
        .filter_map(move |m| {
            futures::future::ready(match m {
                Ok(Message::Binary(b)) => {
                    seen += b.len() as u64;
                    Some(Ok(b))
                }
                Ok(Message::Text(t)) => {
                    let t: &str = &t;
                    text(seen, t);
                    None
                }
                _ => None,
            })
        })
}

/// The Site Manager's side of a WebSocket the HTTP server upgraded (axum).
pub async fn accept_ws(
    ws: axum::extract::ws::WebSocket,
    tls: Arc<rustls::ServerConfig>,
    remote: String,
) -> io::Result<Link> {
    let counts = Arc::new(Counts::default());
    let io = Counted {
        io: axum_bytes(ws),
        counts: counts.clone(),
    };
    let tls = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_rustls::TlsAcceptor::from(tls).accept(io),
    )
    .await
    .map_err(|_| err("TLS inside the WebSocket took too long"))??;
    let (_, conn) = tls.get_ref();
    let alpn = conn.alpn_protocol().map(<[u8]>::to_vec).unwrap_or_default();
    let peer_certs = conn
        .peer_certificates()
        .map(|c| c.iter().map(|c| c.clone().into_owned()).collect());
    // (Bounded here, for a client nobody vouched for: the session's own windows are an
    // enrolled machine's.)
    let mux = match alpn == crate::tls::ALPN_JOIN {
        true => {
            let io = AtMost {
                io: tls,
                left: JOIN_BYTES,
            };
            Mux::start(io, yamux::Mode::Server, counts)
        }
        false => Mux::start(tls, yamux::Mode::Server, counts),
    };
    Ok(Link {
        inner: Inner::Mux(mux),
        alpn,
        peer_certs,
        transport: "websocket",
        remote,
    })
}

/// The web's certificate authorities, for the WebSocket's outer TLS (to a Cloudflare
/// edge, or any HTTPS front).
fn web_tls() -> io::Result<rustls::ClientConfig> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut c =
        rustls::ClientConfig::builder_with_provider(idn_open_protocol::secure::crypto_provider())
            .with_safe_default_protocol_versions()
            .map_err(err)?
            .with_root_certificates(roots)
            .with_no_client_auth();
    c.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(c)
}

/// The longest address of a Site Manager a machine takes, bytes.
pub const MAX_URL_LEN: usize = 512;

/// Whether machines can reach a Site Manager at `url`: `idn://HOST:PORT` (QUIC),
/// `wss://HOST[:PORT]/PATH` or `ws://…` (the WebSocket), an IPv6 address in brackets; else
/// what is wrong with it.
pub fn check_url(url: &str) -> Result<(), &'static str> {
    const FORMS: &str = "not idn://HOST:PORT, wss://HOST/idn/link or ws://HOST/idn/link";
    if url.len() > MAX_URL_LEN {
        return Err("longer than 512 bytes");
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("a space in it");
    }
    let (quic, rest) = match url.strip_prefix("idn://") {
        Some(rest) => (true, rest),
        None => (
            false,
            ["wss://", "ws://"]
                .iter()
                .find_map(|p| url.strip_prefix(p))
                .ok_or(FORMS)?,
        ),
    };
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (host, port) = idn_common::net::split_host(host_port);
    if host.is_empty() {
        return Err("no host in it");
    }
    // (A port that can't be read stays with the host; an IPv6 address without brackets is
    // all host, its port with it.)
    if host.contains(':') && !(host_port.starts_with('[') && idn_common::net::is_ipv6(host)) {
        return Err("its host or port can't be read (an IPv6 address goes in brackets)");
    }
    if port == Some(0) {
        return Err("port 0");
    }
    if quic && (port.is_none() || host_port != rest) {
        return Err("idn://HOST:PORT, with the port and nothing after it");
    }
    Ok(())
}

/// The host and port of a `ws(s)://` address's rest (after the scheme): `[v6]:port`,
/// `[v6]`, a bare IPv6 address all host, `host:port`, `host`; no port, 443 or 80.
fn ws_host_port(rest: &str, secure: bool) -> (String, u16) {
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let (host, port) = idn_common::net::split_host(host_port);
    (
        host.to_owned(),
        port.unwrap_or(if secure { 443 } else { 80 }),
    )
}

/// Connects a WebSocket link to `url` (`wss://host[:port]/idn/link`, or `ws://` on a
/// local network or in tests), then IDN's TLS (`tls`) inside it.
pub async fn connect_ws(url: &str, tls: rustls::ClientConfig) -> io::Result<Link> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("wss://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("ws://") {
        (false, r)
    } else {
        return Err(err(format!("{url}: not a ws:// or wss:// address")));
    };
    let (host, port) = ws_host_port(rest, secure);
    let work = async {
        let addrs = crate::blocking::addresses(&host, port).await?;
        let tcp = tokio::net::TcpStream::connect(addrs.as_slice()).await?;
        let _ = tcp.set_nodelay(true);
        idn_open_protocol::mux::limit_unsent(&tcp);
        let mut req =
            tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(url)
                .map_err(err)?;
        req.headers_mut()
            .insert("Sec-WebSocket-Protocol", WS_PROTOCOL.parse().map_err(err)?);
        let io: Box<dyn AsyncReadWrite> = if secure {
            let name = ServerName::try_from(host.clone()).map_err(err)?;
            let outer = tokio_rustls::TlsConnector::from(Arc::new(web_tls()?))
                .connect(name, tcp)
                .await?;
            let (ws, _) = tokio_tungstenite::client_async(req, outer)
                .await
                .map_err(err)?;
            Box::new(tungstenite_bytes(ws))
        } else {
            let (ws, _) = tokio_tungstenite::client_async(req, tcp)
                .await
                .map_err(err)?;
            Box::new(tungstenite_bytes(ws))
        };
        let counts = Arc::new(Counts::default());
        let io = Counted {
            io,
            counts: counts.clone(),
        };
        let inner = tokio_rustls::TlsConnector::from(Arc::new(tls))
            .connect(ServerName::try_from(crate::tls::SERVER_NAME).unwrap(), io)
            .await?;
        let (_, conn) = inner.get_ref();
        let alpn = conn.alpn_protocol().map(<[u8]>::to_vec).unwrap_or_default();
        let peer_certs = conn
            .peer_certificates()
            .map(|c| c.iter().map(|c| c.clone().into_owned()).collect());
        Ok::<_, io::Error>(Link {
            inner: Inner::Mux(Mux::start(inner, yamux::Mode::Client, counts)),
            alpn,
            peer_certs,
            transport: "websocket",
            remote: idn_common::net::with_default_port(&host, port),
        })
    };
    tokio::time::timeout(CONNECT_TIMEOUT, work)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("{url}: no answer")))?
}

trait AsyncReadWrite: AsyncRead + AsyncWrite + std::marker::Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + std::marker::Send + Unpin> AsyncReadWrite for T {}

/// The link's yamux session (shared with channel/1 over TCP), its frames sent by class,
/// and the bytes under it counted.
#[derive(Clone)]
struct Mux {
    session: Arc<idn_open_protocol::mux::Mux>,
    counts: Arc<Counts>,
}

/// A yamux stream's sending half: its class follows [`SendHalf::set_priority`].
struct MuxSend {
    w: tokio::io::WriteHalf<idn_open_protocol::mux::Stream>,
    class: idn_open_protocol::mux::ClassHandle,
}

impl AsyncWrite for MuxSend {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.w).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.w).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.w).poll_shutdown(cx)
    }
}

impl SendHalf for MuxSend {
    fn set_priority(&self, priority: i32) {
        self.class
            .set(idn_open_protocol::mux::Class::of_priority(priority));
    }
}

impl Mux {
    fn start<T>(io: T, mode: yamux::Mode, counts: Arc<Counts>) -> Mux
    where
        T: AsyncRead + AsyncWrite + std::marker::Send + Unpin + 'static,
    {
        Mux {
            session: Arc::new(idn_open_protocol::mux::Mux::start(io, mode)),
            counts,
        }
    }

    fn halves(s: idn_open_protocol::mux::MuxStream) -> (Send, Recv) {
        let (r, w) = tokio::io::split(s.stream);
        (Box::new(MuxSend { w, class: s.class }), Box::new(r))
    }

    async fn open(&self) -> io::Result<(Send, Recv)> {
        Ok(Self::halves(
            self.session.open().await.map_err(|_| err("link ended"))?,
        ))
    }

    async fn accept(&self) -> io::Result<(Send, Recv)> {
        Ok(Self::halves(
            self.session.accept().await.map_err(|_| err("link ended"))?,
        ))
    }

    fn close(&self) {
        self.session.close();
    }

    async fn closed(&self) {
        self.session.closed().await;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AtMost, Counted, Counts, JOIN_BYTES, QUIC_IDLE_DEFAULT, by_route, check_url,
        first_to_answer, quic_idle_from, quic_keep_alive, ws_host_port,
    };
    use std::io;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    /// A WebSocket link's bytes are counted each way as they pass, for its figures.
    #[tokio::test]
    async fn the_bytes_under_a_websocket_link_are_counted() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (a, mut b) = tokio::io::duplex(1 << 16);
        let counts = Arc::new(Counts::default());
        let mut a = Counted {
            io: a,
            counts: counts.clone(),
        };
        a.write_all(&[7u8; 1000]).await.unwrap();
        b.write_all(&[9u8; 300]).await.unwrap();
        let mut got = [0u8; 300];
        a.read_exact(&mut got).await.unwrap();
        assert_eq!(counts.sent.load(Ordering::Relaxed), 1000);
        assert_eq!(counts.received.load(Ordering::Relaxed), 300);
    }

    /// A join on the WebSocket is cut off once it sent more than any join takes: the session
    /// above would keep what nobody reads.
    #[tokio::test]
    async fn a_join_sends_only_so_much() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (io, mut far) = tokio::io::duplex(1 << 20);
        let mut near = AtMost {
            io,
            left: JOIN_BYTES,
        };
        let mut all = vec![0u8; JOIN_BYTES as usize];
        far.write_all(&all).await.unwrap();
        near.read_exact(&mut all).await.unwrap();
        near.write_all(b"answer").await.unwrap();
        far.write_all(b"more").await.unwrap();
        assert!(near.read_u8().await.is_err());
    }

    /// A name's address that never answers, or fails at once, doesn't keep the next from
    /// being reached; an address with a route is tried before one without.
    #[tokio::test]
    async fn every_address_of_a_name_is_tried() {
        let v6: SocketAddr = "[2001:db8::1]:29206".parse().unwrap();
        let v4: SocketAddr = "192.0.2.1:29206".parse().unwrap();
        assert_eq!(by_route(vec![v6, v4], |a| a.is_ipv4()), [v4, v6]);
        assert_eq!(by_route(vec![v6, v4], |_| false), [v6, v4]);
        // The first silent.
        let wait = Duration::from_secs(20);
        let r = tokio::time::timeout(
            wait,
            first_to_answer(vec![v6, v4], |a| async move {
                if a == v6 {
                    std::future::pending::<()>().await;
                }
                Ok(a)
            }),
        );
        assert_eq!(r.await.unwrap().unwrap(), v4);
        // The first refused, then all of them.
        let r = first_to_answer(vec![v6, v4], |a| async move {
            if a == v6 {
                return Err(io::Error::from(io::ErrorKind::ConnectionRefused));
            }
            Ok(a)
        });
        assert_eq!(r.await.unwrap(), v4);
        let r = first_to_answer(vec![v6, v4], |a| async move {
            Err::<(), _>(io::Error::other(format!("{a}: no")))
        });
        assert!(r.await.unwrap_err().to_string().starts_with("192.0.2.1"));
    }

    #[test]
    fn the_idle_timeout_is_a_setting_with_a_ten_second_default() {
        assert_eq!(quic_idle_from(None), QUIC_IDLE_DEFAULT);
        assert_eq!(QUIC_IDLE_DEFAULT, Duration::from_secs(10));
        assert_eq!(quic_idle_from(Some("30")), Duration::from_secs(30));
        assert_eq!(quic_idle_from(Some("1")), Duration::from_secs(3));
        assert_eq!(quic_idle_from(Some("99999")), Duration::from_secs(300));
        assert_eq!(quic_idle_from(Some("soon")), QUIC_IDLE_DEFAULT);
        // Keep-alives often enough that two lost in a row still don't end the link.
        assert!(quic_keep_alive(QUIC_IDLE_DEFAULT) * 3 <= QUIC_IDLE_DEFAULT);
        assert_eq!(
            quic_keep_alive(Duration::from_secs(3)),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn addresses_machines_can_use() {
        for good in [
            "idn://hub.example.com:29206",
            "idn://[fd00::5]:29206",
            "wss://hub.example.com/idn/link",
            "ws://10.0.0.5:29210/idn/link",
            "wss://[fd00::5]/idn/link",
        ] {
            assert_eq!(check_url(good), Ok(()), "{good}");
        }
        for bad in [
            "",
            "nonsense",
            "https://hub.example.com/idn/link",
            "idn://hub.example.com",
            "idn://hub.example.com:29206/idn/link",
            "idn://:29206",
            "idn://fd00::5:29206",
            "wss://",
            "wss:///idn/link",
            "wss://hub.example.com:port/idn/link",
            "wss://hub.example.com:0/idn/link",
            "wss://hub example.com/idn/link",
        ] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn websocket_hosts_and_ports() {
        let hp = |r: &str, s: bool| ws_host_port(r, s);
        assert_eq!(hp("sm.local/idn/link", true), ("sm.local".into(), 443));
        assert_eq!(
            hp("sm.local:8443/idn/link", true),
            ("sm.local".into(), 8443)
        );
        assert_eq!(hp("10.0.0.5:29210", false), ("10.0.0.5".into(), 29210));
        assert_eq!(hp("10.0.0.5", false), ("10.0.0.5".into(), 80));
        assert_eq!(
            hp("[fd00::5]:29210/idn/link", true),
            ("fd00::5".into(), 29210)
        );
        assert_eq!(hp("[fd00::5]/idn/link", true), ("fd00::5".into(), 443));
        // A bare IPv6 address: all host, not `fd00:` at port 5.
        assert_eq!(hp("fd00::5", true), ("fd00::5".into(), 443));
        assert_eq!(hp("sm.local?x=1", true), ("sm.local".into(), 443));
    }
}
