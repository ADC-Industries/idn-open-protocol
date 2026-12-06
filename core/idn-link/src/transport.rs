//! The link's two transports (idn-link.md §L.4): QUIC, and a WebSocket carrying IDN's own TLS with
//! yamux streams inside it, for networks (and Cloudflare Tunnels) that pass only HTTPS.
//! Above this module both are the same: streams both ways, the ALPN negotiated and the
//! peer's certificate. A link on the WebSocket may move to QUIC once it is up (idn-link.md §L.4.4,
//! `punch.rs`).

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use idn_common::sync::LockOk as _;
use rustls::pki_types::{CertificateDer, ServerName};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};

/// One half of a stream.
pub type Send = Box<dyn SendHalf>;

/// A stream's sending half: its bytes, and its priority on the link.
pub trait SendHalf: AsyncWrite + std::marker::Send + Unpin {
    /// This stream's priority among the link's (QUIC: higher goes first, 0 by default;
    /// file streams are sent below the rest, idn-link.md §L.9.2). Nothing on the
    /// WebSocket: yamux has no priorities.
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
                let (s, r) = c.open_bi().await.map_err(err)?;
                Ok((Box::new(s), Box::new(r)))
            }
            Inner::Mux(m) => m.open().await,
        }
    }

    /// The next stream the peer opened; an error once the link has ended.
    pub async fn accept(&self) -> io::Result<(Send, Recv)> {
        match &self.inner {
            Inner::Quic(c, _) => {
                let (s, r) = c.accept_bi().await.map_err(err)?;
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

fn quic_transport() -> Arc<quinn::TransportConfig> {
    let idle = quic_idle();
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(quic_keep_alive(idle)));
    // (At most 300 s: always within QUIC's range.)
    t.max_idle_timeout(Some(idle.try_into().expect("idle timeout in range")));
    t.max_concurrent_bidi_streams(256u32.into());
    Arc::new(t)
}

/// Connects over QUIC to `host:port`.
pub async fn connect_quic(hostport: &str, tls: rustls::ClientConfig) -> io::Result<Link> {
    let addr = tokio::net::lookup_host(hostport)
        .await?
        .next()
        .ok_or_else(|| err(format!("{hostport}: no address")))?;
    let bind: SocketAddr = if addr.is_ipv6() {
        "[::]:0".parse().unwrap()
    } else {
        "0.0.0.0:0".parse().unwrap()
    };
    connect_quic_on(quinn::Endpoint::client(bind)?, addr, tls, CONNECT_TIMEOUT).await
}

/// Connects over QUIC to `addr` from a socket of the caller's: the one hole punching
/// learned the public address of and opened the NAT from (idn-link.md §L.4.4).
pub async fn connect_quic_from(
    sock: std::net::UdpSocket,
    addr: SocketAddr,
    tls: rustls::ClientConfig,
    timeout: Duration,
) -> io::Result<Link> {
    let ep = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        sock,
        Arc::new(quinn::TokioRuntime),
    )?;
    connect_quic_on(ep, addr, tls, timeout).await
}

async fn connect_quic_on(
    mut ep: quinn::Endpoint,
    addr: SocketAddr,
    tls: rustls::ClientConfig,
    timeout: Duration,
) -> io::Result<Link> {
    let mut cfg = quinn::ClientConfig::new(Arc::new(
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(err)?,
    ));
    cfg.transport_config(quic_transport());
    ep.set_default_client_config(cfg);
    let connecting = ep.connect(addr, crate::tls::SERVER_NAME).map_err(err)?;
    let conn = tokio::time::timeout(timeout, connecting)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("UDP {addr}: no answer")))?
        .map_err(err)?;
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

/// The Site Manager's QUIC side.
pub struct QuicServer {
    endpoint: quinn::Endpoint,
    /// Its socket, shared with STUN and hole punching (idn-link.md §L.4.4).
    socket: Arc<idn_nat::punch::SharedUdp>,
    /// Links whose handshake finished, from the accepting task (started on first use).
    links: tokio::sync::Mutex<Option<mpsc::Receiver<Link>>>,
}

/// Handshakes at once, in all and from one address: each went in turn, 10 s each, so one
/// slow or silent client held every machine's link up.
const MAX_HANDSHAKES: usize = 64;
const HANDSHAKES_PER_ADDRESS: usize = 8;

/// A handshake counted until it ends.
struct Handshaking {
    busy: Arc<std::sync::Mutex<(usize, std::collections::HashMap<std::net::IpAddr, usize>)>>,
    ip: std::net::IpAddr,
}

impl Handshaking {
    fn start(
        busy: &Arc<std::sync::Mutex<(usize, std::collections::HashMap<std::net::IpAddr, usize>)>>,
        ip: std::net::IpAddr,
    ) -> Option<Handshaking> {
        let mut b = busy.lock_ok();
        let mine = b.1.get(&ip).copied().unwrap_or(0);
        if b.0 >= MAX_HANDSHAKES || mine >= HANDSHAKES_PER_ADDRESS {
            return None;
        }
        b.0 += 1;
        b.1.insert(ip, mine + 1);
        Some(Handshaking {
            busy: busy.clone(),
            ip,
        })
    }
}

impl Drop for Handshaking {
    fn drop(&mut self) {
        let mut b = self.busy.lock_ok();
        b.0 -= 1;
        if let Some(n) = b.1.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                b.1.remove(&self.ip);
            }
        }
    }
}

impl QuicServer {
    /// Listens on UDP `addr`.
    pub fn bind(addr: SocketAddr, tls: rustls::ServerConfig) -> io::Result<QuicServer> {
        let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(
            quinn::crypto::rustls::QuicServerConfig::try_from(tls).map_err(err)?,
        ));
        cfg.transport_config(quic_transport());
        // The socket bound here and wrapped, so STUN and punching use the very port QUIC
        // answers on (quinn's `Endpoint::server` would bind one of its own).
        let socket = Arc::new(idn_nat::punch::SharedUdp::new(std::net::UdpSocket::bind(addr)?)?);
        let endpoint = quinn::Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            Some(cfg),
            socket.clone(),
            Arc::new(quinn::TokioRuntime),
        )?;
        Ok(QuicServer {
            endpoint,
            socket,
            links: tokio::sync::Mutex::new(None),
        })
    }

    /// The address the QUIC socket is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    /// The QUIC socket's address as `server` (a STUN server) sees it.
    pub async fn public_addr(
        &self,
        server: SocketAddr,
        timeout: Duration,
    ) -> io::Result<SocketAddr> {
        self.socket.stun(server, timeout).await
    }

    /// Sends hole-punching packets to `to` from the QUIC socket for `window`.
    pub fn punch(&self, to: SocketAddr, window: Duration) {
        let o = idn_nat::PunchOptions {
            window,
            ..Default::default()
        };
        self.socket.punch(to, &o);
    }

    /// The next link; `None` once closed. Handshakes that fail are skipped (logged); they
    /// run side by side, within [`MAX_HANDSHAKES`] and [`HANDSHAKES_PER_ADDRESS`].
    pub async fn accept(&self) -> Option<Link> {
        let mut links = self.links.lock().await;
        if links.is_none() {
            let (tx, rx) = mpsc::channel(64);
            tokio::spawn(accepting(self.endpoint.clone(), tx));
            *links = Some(rx);
        }
        links.as_mut()?.recv().await
    }

    /// Closes the endpoint: every link on it, and no more accepted.
    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"closed");
    }
}

/// Takes connections on `ep`, each one's handshake on a task of its own, the links made
/// sent on `tx`; ends when the endpoint closes or nobody takes links any more.
async fn accepting(ep: quinn::Endpoint, tx: mpsc::Sender<Link>) {
    let busy = Arc::new(std::sync::Mutex::new((
        0usize,
        std::collections::HashMap::new(),
    )));
    while let Some(incoming) = ep.accept().await {
        if tx.is_closed() {
            return;
        }
        // From the internet: the address proven first (a Retry), so forged sources cost
        // a packet each.
        if !incoming.remote_address_validated() && incoming.may_retry() {
            let _ = incoming.retry();
            continue;
        }
        let Some(counted) = Handshaking::start(&busy, incoming.remote_address().ip()) else {
            incoming.refuse();
            continue;
        };
        let tx = tx.clone();
        tokio::spawn(async move {
            let _counted = counted;
            match tokio::time::timeout(CONNECT_TIMEOUT, async { incoming.await }).await {
                Ok(Ok(c)) => {
                    let _ = tx.send(quic_link(c, None)).await;
                }
                Ok(Err(e)) => {
                    idn_open_protocol::log::log(&format!("link: QUIC handshake: {e}"))
                }
                Err(_) => {}
            }
        });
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
    use axum::extract::ws::Message;
    let (sink, stream) = ws.split();
    let stream = stream
        .take_while(|m| {
            futures::future::ready(matches!(m, Ok(m) if !matches!(m, Message::Close(_))))
        })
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

/// The Site Manager's side of a WebSocket the HTTP server upgraded (axum).
pub async fn accept_ws(
    ws: axum::extract::ws::WebSocket,
    tls: Arc<rustls::ServerConfig>,
    remote: String,
) -> io::Result<Link> {
    let io = axum_bytes(ws);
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
    Ok(Link {
        inner: Inner::Mux(Mux::start(tls, yamux::Mode::Server)),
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

/// The host and port of a `ws(s)://` address's rest (after the scheme): `[v6]:port`,
/// `[v6]`, a bare IPv6 address all host, `host:port`, `host`; no port, 443 or 80.
fn ws_host_port(rest: &str, secure: bool) -> (String, u16) {
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let (host, port) = idn_common::net::split_host(host_port);
    (host.to_owned(), port.unwrap_or(if secure { 443 } else { 80 }))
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
        let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
        let _ = tcp.set_nodelay(true);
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
        let inner = tokio_rustls::TlsConnector::from(Arc::new(tls))
            .connect(ServerName::try_from(crate::tls::SERVER_NAME).unwrap(), io)
            .await?;
        let (_, conn) = inner.get_ref();
        let alpn = conn.alpn_protocol().map(<[u8]>::to_vec).unwrap_or_default();
        let peer_certs = conn
            .peer_certificates()
            .map(|c| c.iter().map(|c| c.clone().into_owned()).collect());
        Ok::<_, io::Error>(Link {
            inner: Inner::Mux(Mux::start(inner, yamux::Mode::Client)),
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

/// How long the yamux session's close may take (its last frames sent and flushed) before
/// the link counts as ended all the same.
const MUX_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// yamux over a byte stream, driven by a task of its own: opening streams is asked of it
/// over a channel, and streams the peer opens come out of another.
#[derive(Clone)]
struct Mux {
    open: mpsc::Sender<oneshot::Sender<io::Result<yamux::Stream>>>,
    inbound: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<yamux::Stream>>>,
    done: tokio::sync::watch::Receiver<bool>,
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
        let (done_tx, done) = tokio::sync::watch::channel(false);
        let stop = Arc::new(tokio::sync::Notify::new());
        let stop2 = stop.clone();
        tokio::spawn(async move {
            let mut pending: Option<oneshot::Sender<io::Result<yamux::Stream>>> = None;
            let mut stopping = std::pin::pin!(stop2.notified());
            let drive = futures::future::poll_fn(|cx| {
                use std::task::Poll;
                if stopping.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(());
                }
                // Streams asked for.
                loop {
                    if pending.is_none() {
                        match open_rx.poll_recv(cx) {
                            Poll::Ready(Some(tx)) => pending = Some(tx),
                            Poll::Ready(None) | Poll::Pending => {}
                        }
                    }
                    let Some(tx) = pending.take() else { break };
                    match conn.poll_new_outbound(cx) {
                        Poll::Ready(r) => {
                            let _ = tx.send(r.map_err(err));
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
            use std::future::Future;
            drive.await;
            // A peer that stopped reading (half dead) would hold the close for ever, and
            // the link would never be seen to end.
            let _ = tokio::time::timeout(
                MUX_CLOSE_TIMEOUT,
                futures::future::poll_fn(|cx| conn.poll_close(cx)),
            )
            .await;
            let _ = done_tx.send(true);
        });
        Mux {
            open,
            inbound: Arc::new(tokio::sync::Mutex::new(in_rx)),
            done,
            stop,
        }
    }

    fn halves(s: yamux::Stream) -> (Send, Recv) {
        let (r, w) = tokio::io::split(s.compat());
        (Box::new(w), Box::new(r))
    }

    async fn open(&self) -> io::Result<(Send, Recv)> {
        let (tx, rx) = oneshot::channel();
        self.open.send(tx).await.map_err(|_| err("link ended"))?;
        let s = rx.await.map_err(|_| err("link ended"))??;
        Ok(Self::halves(s))
    }

    async fn accept(&self) -> io::Result<(Send, Recv)> {
        let s = self
            .inbound
            .lock()
            .await
            .recv()
            .await
            .ok_or_else(|| err("link ended"))?;
        Ok(Self::halves(s))
    }

    fn close(&self) {
        self.stop.notify_one();
    }

    async fn closed(&self) {
        let mut d = self.done.clone();
        let _ = d.wait_for(|v| *v).await;
    }
}

#[cfg(test)]
mod tests {
    use super::{QUIC_IDLE_DEFAULT, quic_idle_from, quic_keep_alive, ws_host_port};
    use std::time::Duration;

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
        assert_eq!(quic_keep_alive(Duration::from_secs(3)), Duration::from_secs(1));
    }

    #[test]
    fn websocket_hosts_and_ports() {
        let hp = |r: &str, s: bool| ws_host_port(r, s);
        assert_eq!(hp("sm.local/idn/link", true), ("sm.local".into(), 443));
        assert_eq!(hp("sm.local:8443/idn/link", true), ("sm.local".into(), 8443));
        assert_eq!(hp("10.0.0.5:29210", false), ("10.0.0.5".into(), 29210));
        assert_eq!(hp("10.0.0.5", false), ("10.0.0.5".into(), 80));
        assert_eq!(hp("[fd00::5]:29210/idn/link", true), ("fd00::5".into(), 29210));
        assert_eq!(hp("[fd00::5]/idn/link", true), ("fd00::5".into(), 443));
        // A bare IPv6 address: all host, not `fd00:` at port 5.
        assert_eq!(hp("fd00::5", true), ("fd00::5".into(), 443));
        assert_eq!(hp("sm.local?x=1", true), ("sm.local".into(), 443));
    }
}
