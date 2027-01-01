//! The requests that come under a Site Manager's own `/voice` passed on to its Voice server
//! ([`router`]), so that address goes on working wherever Voice runs: its API with whatever
//! credential the request carries, answers as they are made, and WebSockets. While the Voice
//! server doesn't answer: 503 `not_reached`.
//!
//! Each goes over a connection of its own to the port on this machine the Voice server says
//! ([`crate::wire::SERVER_FILE`]), with the key in a header of its own beside the request's
//! credential ([`KEY`]) and the address it came from ([`PEER`]): the Voice server takes it as
//! if it had come there itself. Nothing of a request is in a log line or an error.
//!
//! Anyone can send one, and whose it is only the Voice server knows. So it has a place among
//! those passed on once it is here whole; while its body is on the way it has one of a kind of
//! its own, shared out by address ([`Shares`]): slow senders are in each other's way alone.

use crate::asks::not_reached;
use crate::wire::Loopback;
use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use idn_common::code::Code;
use idn_web::TrustedProxies;
use idn_web::shares::{Peer, Shares, from_address};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;

/// The header with the key ([`crate::wire::KEY_FILE`]).
pub(crate) const KEY: &str = "x-idn-voice-host";
/// The header with the address the request came from (`ADDR:PORT`).
pub(crate) const PEER: &str = "x-idn-voice-peer";

/// The largest body passed on: Voice's own limit.
const BODY_MOST: usize = 2 << 20;
/// The largest head of an answer, and its headers.
const HEAD_MOST: usize = 64 * 1024;
const HEADERS_MOST: usize = 128;
/// Requests passed on at once, and WebSockets.
const REQUESTS: usize = 256;
const SOCKETS: usize = 1024;
/// Bodies on their way at once, and from one address.
const BODIES: (usize, usize) = (256, 32);
/// How long a body may take to come, and while many are on their way.
const BODY_WITHIN: Duration = Duration::from_secs(30);
const BODY_WITHIN_CROWDED: Duration = Duration::from_secs(5);
/// How long the connection may take to be there, and the answer to begin.
const THERE_WITHIN: Duration = Duration::from_secs(5);
const ANSWER_WITHIN: Duration = Duration::from_secs(120);

/// Headers about one connection, not the request.
const OWN: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];
/// Those of a request made here, whatever its client sent.
const MADE_HERE: [&str; 4] = [KEY, PEER, "content-length", "expect"];

struct Pass {
    way: Loopback,
    requests: Arc<Semaphore>,
    sockets: Arc<Semaphore>,
    bodies: Shares,
    trust: TrustedProxies,
}

type Io = TlsStream<TcpStream>;

/// The routes to mount at `/voice` (they are given what follows it), `vdir` Voice's folder.
pub fn router(vdir: impl Into<PathBuf>) -> axum::Router {
    let pass = Arc::new(Pass {
        way: Loopback::to_server(vdir),
        requests: Arc::new(Semaphore::new(REQUESTS)),
        sockets: Arc::new(Semaphore::new(SOCKETS)),
        bodies: Shares::new(BODIES.0, BODIES.1),
        trust: TrustedProxies::from_env(),
    });
    axum::Router::new().fallback(move |req: Request| {
        let pass = pass.clone();
        async move { pass.on(req).await }
    })
}

impl Pass {
    async fn on(&self, mut req: Request) -> Response {
        let socket = is_upgrade(req.headers());
        let upgraded = socket.then(|| hyper::upgrade::on(&mut req));
        let method = req.method().clone();
        let path = path_of(&req);
        let peer = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map_or_else(|| SocketAddr::from(([127, 0, 0, 1], 0)), |c| c.0);
        let (parts, body) = req.into_parts();
        let from = sender(&parts.headers, peer, &self.trust);
        let body = match self.whole(body, from).await {
            Ok(b) => b,
            Err(no) => return no,
        };
        let room = match socket {
            true => &self.sockets,
            false => &self.requests,
        };
        let Ok(room) = room.clone().try_acquire_owned() else {
            return too_many();
        };
        let way = self.way.clone();
        let asked = Asked {
            method: &method,
            path: &path,
            headers: &parts.headers,
            peer,
            socket,
            body: &body,
        };
        // (Why not is no answer's to say: the health says that it is away.)
        let Ok((status, headers, rest, io)) = ask(way, asked).await else {
            return idn_web::axum::refused(
                StatusCode::SERVICE_UNAVAILABLE,
                Code::NotReached,
                not_reached(),
            );
        };
        if status == StatusCode::SWITCHING_PROTOCOLS
            && let Some(upgraded) = upgraded
        {
            tokio::spawn(async move {
                let _room = room;
                if let Ok(client) = upgraded.await {
                    let _ = both_ways(client, io, &rest).await;
                }
            });
            return (status, headers).into_response();
        }
        let empty = method == Method::HEAD
            || status == StatusCode::NO_CONTENT
            || status == StatusCode::NOT_MODIFIED;
        let body = match empty {
            true => Body::empty(),
            false => as_it_comes(&headers, rest, io, room),
        };
        (status, headers, body).into_response()
    }

    /// A request's body once all of it has come, `from` there; or the answer why not.
    #[allow(clippy::result_large_err)] // (a response to hand back as it is)
    async fn whole(&self, body: Body, from: Peer) -> Result<Bytes, Response> {
        if body.is_end_stream() {
            return Ok(Bytes::new());
        }
        let place = self.bodies.take(from).ok_or_else(too_many)?;
        let within = match place.crowded {
            true => BODY_WITHIN_CROWDED,
            false => BODY_WITHIN,
        };
        match timeout(within, axum::body::to_bytes(body, BODY_MOST)).await {
            Ok(Ok(b)) => Ok(b),
            Ok(Err(_)) => Err(idn_web::axum::err(
                StatusCode::PAYLOAD_TOO_LARGE,
                "the request's body is too large, or didn't come whole",
            )),
            Err(_) => Err(idn_web::axum::err(
                StatusCode::REQUEST_TIMEOUT,
                "the request's body didn't come in time",
            )),
        }
    }
}

fn too_many() -> Response {
    idn_web::axum::refused(
        StatusCode::SERVICE_UNAVAILABLE,
        Code::Busy,
        "too many requests for Voice at once; try again",
    )
}

/// Whom a request's place is counted for: its client's own address, behind a proxy too (a
/// tunnel's program on this machine).
fn sender(h: &HeaderMap, peer: SocketAddr, trust: &TrustedProxies) -> Peer {
    let proxy = |ip: std::net::IpAddr| ip.to_canonical().is_loopback() || trust.trusts(ip);
    from_address(idn_web::client_ip(h, peer.ip(), proxy))
}

/// A request as it is passed on.
struct Asked<'a> {
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    peer: SocketAddr,
    /// It asks for a WebSocket.
    socket: bool,
    body: &'a Bytes,
}

/// Whether a request asks for another protocol on its connection.
fn is_upgrade(h: &HeaderMap) -> bool {
    let named = |v: &HeaderValue| {
        v.to_str().is_ok_and(|v| {
            v.split(',')
                .any(|p| p.trim().eq_ignore_ascii_case("upgrade"))
        })
    };
    h.contains_key(header::UPGRADE) && h.get_all(header::CONNECTION).iter().any(named)
}

/// Its path at the Voice server: `/voice` and what follows it here.
fn path_of(req: &Request) -> String {
    let rest = req.uri().path_and_query().map_or("/", |p| p.as_str());
    format!("/voice{rest}")
}

/// The request's head. Without what is about its own connection, and never with a key or an
/// address its client put there.
fn head_of(a: &Asked<'_>, key: &str) -> Vec<u8> {
    // (An answer to HTTP/1.0 is never in chunks: it ends with the connection.)
    let version = if a.socket { "1.1" } else { "1.0" };
    let mut out = format!("{} {} HTTP/{version}\r\n", a.method, a.path).into_bytes();
    let mut put = |name: &str, value: &[u8]| {
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value);
        out.extend_from_slice(b"\r\n");
    };
    for (name, value) in a.headers {
        if OWN.contains(&name.as_str()) || MADE_HERE.contains(&name.as_str()) {
            continue;
        }
        put(name.as_str(), value.as_bytes());
    }
    if a.socket {
        put("connection", b"upgrade");
        for v in a.headers.get_all(header::UPGRADE) {
            put("upgrade", v.as_bytes());
        }
    } else {
        put("connection", b"close");
    }
    // (A body, or a method that has one: said even when it is empty.)
    let bodyless = matches!(*a.method, Method::GET | Method::HEAD | Method::OPTIONS);
    if !a.body.is_empty() || !bodyless {
        put("content-length", a.body.len().to_string().as_bytes());
    }
    put(KEY, key.as_bytes());
    put(PEER, a.peer.to_string().as_bytes());
    out.extend_from_slice(b"\r\n");
    out
}

type Head = (StatusCode, HeaderMap, Vec<u8>, Io);

/// The request made: the answer's head, what came of its body with it, and the connection the
/// rest comes by.
async fn ask(way: Loopback, a: Asked<'_>) -> io::Result<Head> {
    let (io, key) = timeout(THERE_WITHIN, there(way)).await??;
    timeout(ANSWER_WITHIN, answered(io, &key, &a)).await?
}

async fn answered(mut io: Io, key: &str, a: &Asked<'_>) -> io::Result<Head> {
    io.write_all(&head_of(a, key)).await?;
    io.write_all(a.body).await?;
    io.flush().await?;
    let mut got = Vec::with_capacity(4096);
    loop {
        if io.read_buf(&mut got).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if let Some((status, headers, len)) = read_head(&got, a.socket)? {
            let rest = got.split_off(len);
            return Ok((status, headers, rest, io));
        }
        if got.len() > HEAD_MOST {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
}

/// A connection to the Voice server, and the key.
async fn there(way: Loopback) -> io::Result<(Io, String)> {
    let (addr, tls, key) = tokio::task::spawn_blocking(move || way.way())
        .await
        .map_err(io::Error::other)??;
    let tcp = TcpStream::connect(addr).await?;
    let _ = tcp.set_nodelay(true);
    // (The certificate is known by its SHA-256, whatever its name.)
    let name = rustls::pki_types::ServerName::IpAddress(addr.ip().into());
    let io = tokio_rustls::TlsConnector::from(tls)
        .connect(name, tcp)
        .await?;
    Ok((io, key))
}

/// The answer's status and headers, and how many bytes they were; `None`: not all there yet.
/// Without what is about that connection alone, unless it goes on as another protocol.
fn read_head(got: &[u8], socket: bool) -> io::Result<Option<(StatusCode, HeaderMap, usize)>> {
    let bad = || io::Error::from(io::ErrorKind::InvalidData);
    let mut headers = [httparse::EMPTY_HEADER; HEADERS_MOST];
    let mut r = httparse::Response::new(&mut headers);
    let httparse::Status::Complete(len) = r.parse(got).map_err(|_| bad())? else {
        return Ok(None);
    };
    let status = r.code.ok_or_else(bad)?;
    let status = StatusCode::from_u16(status).map_err(|_| bad())?;
    let goes_on = socket && status == StatusCode::SWITCHING_PROTOCOLS;
    let mut out = HeaderMap::with_capacity(r.headers.len());
    for h in r.headers.iter() {
        let name = HeaderName::from_bytes(h.name.as_bytes()).map_err(|_| bad())?;
        if OWN.contains(&name.as_str()) && !goes_on {
            continue;
        }
        out.append(name, HeaderValue::from_bytes(h.value).map_err(|_| bad())?);
    }
    Ok(Some((status, out, len)))
}

/// The answer's body as it comes, `rest` of it first: as long as it said, else until the
/// connection ends. (`room` is held as long.)
fn as_it_comes(
    headers: &HeaderMap,
    rest: Vec<u8>,
    io: Io,
    room: tokio::sync::OwnedSemaphorePermit,
) -> Body {
    let left: Option<u64> = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse().ok());
    let from = (rest, io, left, room);
    Body::from_stream(futures_util::stream::unfold(
        Some(from),
        |from| async move {
            let (mut got, mut io, left, room) = from?;
            if left == Some(0) {
                return None;
            }
            if got.is_empty() {
                got.reserve(16 * 1024);
                match io.read_buf(&mut got).await {
                    // (Before all of it was there: the client sees it cut off.)
                    Ok(0) if left.is_some() => {
                        let e = io::Error::from(io::ErrorKind::UnexpectedEof);
                        return Some((Err(e), None));
                    }
                    Ok(0) => return None,
                    Ok(_) => {}
                    Err(e) => return Some((Err(e), None)),
                }
            }
            let left = left.map(|n| n.saturating_sub(got.len() as u64));
            let next = (Vec::new(), io, left, room);
            Some((Ok(Bytes::from(got)), Some(next)))
        },
    ))
}

/// What either side of a WebSocket sends handed to the other until one ends, `rest` first.
async fn both_ways(client: hyper::upgrade::Upgraded, mut io: Io, rest: &[u8]) -> io::Result<()> {
    let mut client = hyper_util::rt::TokioIo::new(client);
    client.write_all(rest).await?;
    client.flush().await?;
    tokio::io::copy_bidirectional(&mut client, &mut io).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(all: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in all {
            h.append(*k, HeaderValue::from_static(v));
        }
        h
    }

    /// The request goes on as it came: its credential, `Host` and origin; not its connection's
    /// own headers, nor a key or an address its client made up.
    #[test]
    fn a_request_goes_on_as_it_came() {
        let h = headers(&[
            ("host", "hub.example.com"),
            ("authorization", "Bearer the-app-s"),
            ("connection", "keep-alive"),
            ("transfer-encoding", "chunked"),
            ("x-idn-voice-host", "made up"),
            ("x-idn-voice-peer", "127.0.0.1:1"),
            ("x-forwarded-for", "192.0.2.4"),
        ]);
        let peer = "192.0.2.7:5".parse().unwrap();
        let (put, body) = (Method::PUT, Bytes::from_static(b"{}"));
        let asked = Asked {
            method: &put,
            path: "/voice/api/channels/3?x=1",
            headers: &h,
            peer,
            socket: false,
            body: &body,
        };
        let text = String::from_utf8(head_of(&asked, "the-key")).unwrap();
        assert_eq!(
            text,
            "PUT /voice/api/channels/3?x=1 HTTP/1.0\r\nhost: hub.example.com\r\n\
             authorization: Bearer the-app-s\r\nx-forwarded-for: 192.0.2.4\r\n\
             connection: close\r\ncontent-length: 2\r\nx-idn-voice-host: the-key\r\n\
             x-idn-voice-peer: 192.0.2.7:5\r\n\r\n"
        );
        // A WebSocket's.
        let h = headers(&[
            ("connection", "keep-alive, Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-key", "k"),
        ]);
        assert!(is_upgrade(&h) && !is_upgrade(&headers(&[("upgrade", "websocket")])));
        let (get, none) = (Method::GET, Bytes::new());
        let asked = Asked {
            method: &get,
            path: "/voice/ws",
            headers: &h,
            peer,
            socket: true,
            body: &none,
        };
        let text = String::from_utf8(head_of(&asked, "the-key")).unwrap();
        assert!(text.contains(" HTTP/1.1\r\n") && text.contains("connection: upgrade\r\n"));
        assert!(text.contains("upgrade: websocket\r\n") && !text.contains("content-length"));
    }

    /// Bodies that don't come take the places of their own address alone, and none of the
    /// requests that are here whole.
    #[tokio::test]
    async fn slow_senders_are_in_their_own_way_alone() {
        let pass = Pass {
            way: Loopback::to_server("nowhere"),
            requests: Arc::new(Semaphore::new(1)),
            sockets: Arc::new(Semaphore::new(1)),
            bodies: Shares::new(16, 2),
            trust: TrustedProxies::default(),
        };
        let slow = || {
            let never = futures_util::stream::pending::<io::Result<Bytes>>();
            Body::from_stream(never)
        };
        let of = |forwarded: &'static str| {
            let h = headers(&[("x-forwarded-for", forwarded)]);
            sender(&h, "127.0.0.1:9".parse().unwrap(), &pass.trust)
        };
        let one = of("192.0.2.7");
        assert_eq!(one, Peer::Stranger("192.0.2.7".parse().unwrap()));
        let waits = [pass.whole(slow(), one), pass.whole(slow(), one)];
        let mut waits = waits.map(Box::pin);
        for w in &mut waits {
            assert!(futures_util::FutureExt::now_or_never(w).is_none());
        }
        let third = pass.whole(slow(), one).await.unwrap_err();
        assert_eq!(third.status(), StatusCode::SERVICE_UNAVAILABLE);
        let other = pass.whole(Body::from("{}"), of("192.0.2.8")).await;
        assert_eq!(other.unwrap(), Bytes::from_static(b"{}"));
        assert!(pass.whole(Body::empty(), one).await.unwrap().is_empty());
        assert_eq!(pass.requests.available_permits(), 1);
        drop(waits);
        assert!(pass.whole(Body::from("{}"), one).await.is_ok());
    }

    #[test]
    fn an_answer_s_head_is_read_whole() {
        let all = b"HTTP/1.0 200 OK\r\nconnection: close\r\nset-cookie: a=1\r\n\
            set-cookie: b=2\r\ncontent-length: 5\r\n\r\nhel";
        assert!(read_head(&all[..40], false).unwrap().is_none());
        let (status, h, len) = read_head(all, false).unwrap().unwrap();
        assert_eq!((status, &all[len..]), (StatusCode::OK, &b"hel"[..]));
        assert_eq!(h.get_all("set-cookie").iter().count(), 2);
        assert!(!h.contains_key("connection"));
        let up = b"HTTP/1.1 101 Switching Protocols\r\nconnection: upgrade\r\n\
            upgrade: websocket\r\n\r\n";
        let (_, h, _) = read_head(up, true).unwrap().unwrap();
        assert!(h.contains_key("connection") && h.contains_key("upgrade"));
        assert!(read_head(b"not http at all\r\n\r\n", false).is_err());
    }
}
