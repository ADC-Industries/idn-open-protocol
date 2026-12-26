//! The connections of the link's HTTP port: how many at once ([`HttpLimits`]), and how long
//! one may take over its request or stay silent. Anyone reaches the port, and a connection
//! is a socket, a task and up to a request's headers in memory from its first packet: none of
//! them had an end or a limit.
//!
//! A connection a handler upgraded (a WebSocket) has its service's limits from there on and
//! holds no place here.

use axum::Router;
use idn_web::TrustedProxies;
use idn_web::shares::{Peer, Share, Shares};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Instant, Sleep};

/// Connections at once in all by default ([`HttpLimits::connections`]).
pub const HTTP_CONNECTIONS: usize = 1024;
/// ... and from one address ([`HttpLimits::per_address`]).
pub const HTTP_PER_ADDRESS: usize = 256;

/// The HTTP port's limits ([`super::serve_with`]).
#[derive(Debug, Clone)]
pub struct HttpLimits {
    /// Connections at once in all (`IDN_HTTP_CONNECTIONS`, default [`HTTP_CONNECTIONS`]; 0: no
    /// limit). Upgraded ones aren't counted.
    pub connections: usize,
    /// ... and from one address (`IDN_HTTP_PER_ADDRESS`, default [`HTTP_PER_ADDRESS`]; 0: no
    /// limit), shared out as [`idn_web::shares`] says. Not for `trust`'s addresses, behind
    /// which many clients are.
    pub per_address: usize,
    /// The proxies in front of the port.
    pub trust: TrustedProxies,
    /// The first request's headers are here by then.
    pub headers_within: Duration,
    /// After a response, a connection with no byte either way this long is ended.
    pub quiet: Duration,
    /// The same after what the client sent: a handler may be at work on it.
    pub working: Duration,
}

impl Default for HttpLimits {
    fn default() -> Self {
        HttpLimits {
            connections: HTTP_CONNECTIONS,
            per_address: HTTP_PER_ADDRESS,
            trust: TrustedProxies::default(),
            headers_within: Duration::from_secs(10),
            quiet: Duration::from_secs(5 * 60),
            working: Duration::from_secs(3600),
        }
    }
}

impl HttpLimits {
    /// The limits and the proxies the environment sets (`IDN_HTTP_CONNECTIONS`,
    /// `IDN_HTTP_PER_ADDRESS`, `IDN_TRUST_PROXY`); a value that isn't a number is left out,
    /// said in the log.
    pub fn from_env() -> HttpLimits {
        let number = |name: &str, default: usize| {
            let Some(v) = idn_common::switches::value(name) else {
                return default;
            };
            v.trim().parse().unwrap_or_else(|_| {
                idn_open_protocol::log::log(&format!(
                    "{name}: {v}: not a number of connections, left out"
                ));
                default
            })
        };
        HttpLimits {
            connections: number("IDN_HTTP_CONNECTIONS", HTTP_CONNECTIONS),
            per_address: number("IDN_HTTP_PER_ADDRESS", HTTP_PER_ADDRESS),
            trust: TrustedProxies::from_env(),
            ..HttpLimits::default()
        }
    }
}

/// Connections refused since the program started, on every HTTP port of this kind it has.
static REFUSED: AtomicU64 = AtomicU64::new(0);

/// How many connections this program's link HTTP ports refused since it started: their
/// limits in all or an address's reached ([`HttpLimits`]).
pub fn http_refused() -> u64 {
    REFUSED.load(Ordering::Relaxed)
}

/// Serves `router` on `listener` within `limits` until `stop`, each request knowing its
/// peer's address (connections still open then finish). TCP_NODELAY, and little unsent in the
/// socket ([`super::serve`] says why).
pub async fn serve_until(
    listener: TcpListener,
    router: Router,
    limits: HttpLimits,
    stop: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    use axum::serve::ListenerExt as _;
    let none = |n: usize| if n == 0 { usize::MAX } else { n };
    let taken = Taken {
        listener,
        places: Shares::new(none(limits.connections), none(limits.per_address)),
        limits,
    };
    // (Tapped with nothing to do: axum gives the peer's address of a tapped listener.)
    axum::serve(
        taken.tap_io(|_| {}),
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(stop)
    .await
}

/// The listener, each connection in its place.
struct Taken {
    listener: TcpListener,
    places: Shares,
    limits: HttpLimits,
}

impl axum::serve::Listener for Taken {
    type Io = Conn;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Conn, SocketAddr) {
        loop {
            // (axum's own accept of a TCP listener: a failed one is waited out.)
            let (tcp, from) = axum::serve::Listener::accept(&mut self.listener).await;
            let peer = match self.limits.trust.trusts(from.ip()) {
                true => Peer::Own,
                false => Peer::Stranger(from.ip()),
            };
            // (None left: closed, counted and not logged.)
            let Some(place) = self.places.take(peer) else {
                REFUSED.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            let _ = tcp.set_nodelay(true);
            idn_open_protocol::mux::limit_unsent(&tcp);
            return (Conn::new(tcp, place, &self.limits), from);
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

/// Where a connection is, for how long it may stay silent.
#[derive(Clone, Copy)]
enum At {
    /// Its first request's headers still to come whole: until then, since it was taken.
    Headers(Instant),
    /// It last sent bytes, then.
    Heard(Instant),
    /// It was last sent bytes, then.
    Told(Instant),
    /// Upgraded: its service's.
    Upgraded,
}

/// One connection, with its place and its time limit.
struct Conn {
    io: TcpStream,
    place: Option<Share>,
    at: At,
    /// How many bytes of the headers' end (an empty line) were the last ones read.
    ending: usize,
    headers_within: Duration,
    quiet: Duration,
    working: Duration,
    timer: Pin<Box<Sleep>>,
}

impl Conn {
    fn new(io: TcpStream, place: Share, limits: &HttpLimits) -> Conn {
        // (While many are here, those not yet known to want something get less time.)
        let headers_within = match place.crowded {
            true => limits.headers_within / 2,
            false => limits.headers_within,
        };
        let now = Instant::now();
        Conn {
            io,
            place: Some(place),
            at: At::Headers(now),
            ending: 0,
            headers_within,
            quiet: limits.quiet,
            working: limits.working,
            timer: Box::pin(tokio::time::sleep_until(now + headers_within)),
        }
    }

    fn until(&self) -> Option<Instant> {
        match self.at {
            At::Headers(t) => Some(t + self.headers_within),
            At::Heard(t) => Some(t + self.working),
            At::Told(t) => Some(t + self.quiet),
            At::Upgraded => None,
        }
    }

    /// The bytes just read from it.
    fn heard(&mut self, bytes: &[u8]) {
        match self.at {
            At::Upgraded => {}
            At::Headers(_) => {
                for b in bytes {
                    self.ending = match (self.ending, b) {
                        (0 | 2, b'\r') => self.ending + 1,
                        (1 | 3, b'\n') => self.ending + 1,
                        (_, b'\r') => 1,
                        _ => 0,
                    };
                    if self.ending == 4 {
                        self.at = At::Heard(Instant::now());
                        break;
                    }
                }
            }
            _ => self.at = At::Heard(Instant::now()),
        }
    }

    /// `bytes`, the start of a write, were just taken.
    fn told(&mut self, bytes: &[u8]) {
        match self.at {
            At::Upgraded => {}
            _ if bytes.starts_with(b"HTTP/1.1 101 ") => {
                self.at = At::Upgraded;
                self.place = None;
            }
            // (An early answer to a request that never came whole ends nothing.)
            At::Headers(_) => {}
            _ => self.at = At::Told(Instant::now()),
        }
    }

    /// Nothing to read or write now: an error once its time is over.
    fn wait<T>(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<T>> {
        let Some(until) = self.until() else {
            return Poll::Pending;
        };
        if until < self.timer.deadline() {
            self.timer.as_mut().reset(until);
        }
        loop {
            if self.timer.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
            if Instant::now() >= until {
                return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
            }
            self.timer.as_mut().reset(until);
        }
    }

    fn wrote(
        &mut self,
        r: Poll<io::Result<usize>>,
        start: &[u8],
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<usize>> {
        match r {
            Poll::Ready(Ok(n)) => {
                self.told(&start[..n.min(start.len())]);
                Poll::Ready(Ok(n))
            }
            Poll::Ready(e) => Poll::Ready(e),
            Poll::Pending => self.wait(cx),
        }
    }
}

impl AsyncRead for Conn {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        match Pin::new(&mut self.io).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                self.heard(&buf.filled()[before..]);
                Poll::Ready(Ok(()))
            }
            Poll::Ready(e) => Poll::Ready(e),
            Poll::Pending => self.wait(cx),
        }
    }
}

impl AsyncWrite for Conn {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.io).poll_write(cx, buf);
        self.wrote(r, buf, cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.io).poll_write_vectored(cx, bufs);
        let start = bufs.iter().find(|b| !b.is_empty());
        self.wrote(r, start.map_or(&[][..], |b| &b[..]), cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::ConnectInfo;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    async fn within<T>(f: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), f)
            .await
            .expect("in time")
    }

    /// Reads until the server ends the connection: what came before.
    async fn to_the_end(tcp: &mut TcpStream) -> String {
        let mut all = Vec::new();
        // (A reset is an end too.)
        let _ = within(tcp.read_to_end(&mut all)).await;
        String::from_utf8_lossy(&all).into_owned()
    }

    /// Connections that say nothing hold their address's places only so long, and one past
    /// them is closed at once; a request then has its answer, with its peer's address.
    #[tokio::test]
    async fn silent_connections_are_bounded_and_ended() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let limits = HttpLimits {
            per_address: 2,
            // (This machine counted as any address.)
            trust: TrustedProxies {
                loopback: false,
                addrs: Vec::new(),
            },
            headers_within: Duration::from_secs(1),
            quiet: Duration::from_millis(300),
            ..Default::default()
        };
        let who = |ConnectInfo(a): ConnectInfo<SocketAddr>| async move { a.ip().to_string() };
        let router = Router::new().route("/", axum::routing::get(who));
        let served = tokio::spawn(serve_until(
            listener,
            router,
            limits,
            std::future::pending(),
        ));
        let before = http_refused();
        let mut a = TcpStream::connect(at).await.unwrap();
        let mut b = TcpStream::connect(at).await.unwrap();
        // (One that drips its headers is as silent.)
        b.write_all(b"GET / HTTP/1.1\r\n").await.unwrap();
        let mut c = TcpStream::connect(at).await.unwrap();
        assert_eq!(to_the_end(&mut c).await, "");
        assert!(http_refused() > before);
        assert_eq!(to_the_end(&mut a).await, "");
        to_the_end(&mut b).await;
        let mut d = TcpStream::connect(at).await.unwrap();
        d.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        // (Kept open for another request, and ended for none.)
        let answer = to_the_end(&mut d).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.ends_with("127.0.0.1"), "{answer}");
        served.abort();
    }

    /// An upgraded connection lets its place go and has no time limit here.
    #[tokio::test]
    async fn an_upgraded_connection_holds_no_place() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut far = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (tcp, from) = listener.accept().await.unwrap();
        let places = Shares::new(8, 8);
        let limits = HttpLimits {
            headers_within: Duration::from_millis(50),
            quiet: Duration::from_millis(50),
            working: Duration::from_millis(50),
            ..Default::default()
        };
        let place = places.take(Peer::Stranger(from.ip())).unwrap();
        let mut conn = Conn::new(tcp, place, &limits);
        assert_eq!(places.held(), 1);
        conn.write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(places.held(), 0);
        tokio::time::sleep(Duration::from_millis(200)).await;
        far.write_all(b"x").await.unwrap();
        assert_eq!(within(conn.read_u8()).await.unwrap(), b'x');
    }
}
