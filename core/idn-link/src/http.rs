//! HTTP requests over a link stream (idn-link.md §L.9.5): the Site Manager forwards a
//! request for a machine's own API (the display service's, `display.api`) and the machine
//! answers it in-process. One request and its answer per stream.
//!
//! Each side sends one message: a 4-byte little-endian length and that many bytes of JSON
//! (the head), then a 4-byte little-endian length and that many bytes of body. The
//! request's head is `{"method", "path", "query", "headers": [[name, value], …], "peer"}`
//! (names in lower case; `peer` the caller's address as the Site Manager saw it); the
//! answer's `{"status": 200, "ctype", "headers": [[name, value], …]}`. A WebSocket can't
//! go this way (answered 501).

use crate::machine::streams::Streams;
use crate::stream::Class;
use idn_open_protocol::web::{Request, Response};
use serde::{Deserialize, Serialize};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// A head's most bytes.
pub const MAX_HEAD: usize = 64 * 1024;
/// A body's most bytes either way.
pub const MAX_BODY: usize = 16 * 1024 * 1024;
/// How long a request may take to arrive, and its answer to be made.
pub const WAIT: Duration = Duration::from_secs(30);

/// A request's head.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestHead {
    /// `GET`, `POST`, …
    pub method: String,
    /// The path on the machine's API (`/api/v1/state`).
    pub path: String,
    /// The query, without the `?`.
    #[serde(default)]
    pub query: String,
    /// The headers passed on.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// The caller's address as the forwarder saw it (for the machine's log and limits).
    #[serde(default)]
    pub peer: String,
}

/// An answer's head.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ResponseHead {
    /// The HTTP status code.
    pub status: u16,
    /// The body's content type.
    #[serde(default)]
    pub ctype: String,
    /// The answer's other headers.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
}

/// Writes one message: the head as JSON, then the body.
pub async fn write_message<W: AsyncWrite + Unpin>(
    w: &mut W,
    head: &impl Serialize,
    body: &[u8],
) -> io::Result<()> {
    let head = serde_json::to_vec(head).map_err(io::Error::other)?;
    if head.len() > MAX_HEAD || body.len() > MAX_BODY {
        return Err(idn_common::err::invalid_input(
            "http over the link: too large",
        ));
    }
    w.write_all(&(head.len() as u32).to_le_bytes()).await?;
    w.write_all(&head).await?;
    w.write_all(&(body.len() as u32).to_le_bytes()).await?;
    w.write_all(body).await?;
    w.flush().await
}

/// Reads one message: its head and body.
pub async fn read_message<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    r: &mut R,
) -> io::Result<(T, Vec<u8>)> {
    let head = read_part(r, MAX_HEAD).await?;
    let head = serde_json::from_slice(&head)
        .map_err(|e| idn_common::err::invalid_data(format!("http over the link: {e}")))?;
    let body = read_part(r, MAX_BODY).await?;
    Ok((head, body))
}

async fn read_part<R: AsyncRead + Unpin>(r: &mut R, max: usize) -> io::Result<Vec<u8>> {
    let mut n = [0u8; 4];
    r.read_exact(&mut n).await?;
    let n = u32::from_le_bytes(n) as usize;
    if n > max {
        return Err(idn_common::err::invalid_data(
            "http over the link: too large",
        ));
    }
    let mut b = vec![0u8; n];
    r.read_exact(&mut b).await?;
    Ok(b)
}

/// The request a head and body make, as the machine's own API takes it: over TLS (the
/// link), from the address the forwarder gave (unspecified if none or not one).
pub fn to_request(head: RequestHead, body: Vec<u8>) -> Request {
    Request {
        method: head.method,
        path: head.path,
        query: head.query,
        headers: head
            .headers
            .into_iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect(),
        body,
        peer: head
            .peer
            .parse()
            .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)),
        tls: true,
    }
}

/// The answer's head for `r`: its status code (500 if it has none), type and headers.
pub fn response_head(r: &Response) -> ResponseHead {
    ResponseHead {
        status: r
            .status
            .split(' ')
            .next()
            .and_then(|c| c.parse().ok())
            .unwrap_or(500),
        ctype: r.ctype.to_owned(),
        headers: r.headers.clone(),
    }
}

/// Serves `name` on the link: each stream is one request, answered by `handler` (on a
/// blocking thread: a machine's API may wait).
pub fn serve(
    streams: &Streams,
    name: &str,
    handler: Arc<dyn Fn(Request) -> Response + Send + Sync>,
) -> io::Result<()> {
    streams.serve(name, Class::Normal, move |inc| {
        let handler = handler.clone();
        tokio::spawn(async move {
            let mut st = inc.stream;
            let got = tokio::time::timeout(WAIT, read_message::<_, RequestHead>(&mut st)).await;
            let Ok(Ok((head, body))) = got else {
                return;
            };
            let upgrade = head
                .headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("upgrade") && !v.is_empty());
            let resp = if upgrade {
                Response::json_err(
                    "501 Not Implemented",
                    "a WebSocket can't be forwarded by the Site Manager",
                )
            } else {
                let req = to_request(head, body);
                match tokio::task::spawn_blocking(move || handler(req)).await {
                    Ok(r) => r,
                    Err(_) => Response::json_err("500 Internal Server Error", "the API failed"),
                }
            };
            let _ = write_message(&mut st, &response_head(&resp), &resp.body).await;
            let _ = st.shutdown().await;
        });
    })
}

/// Sends a request on `st` and reads its answer (the Site Manager's side).
pub async fn ask<S: AsyncRead + AsyncWrite + Unpin>(
    st: &mut S,
    head: &RequestHead,
    body: &[u8],
) -> io::Result<(ResponseHead, Vec<u8>)> {
    tokio::time::timeout(WAIT, async {
        write_message(st, head, body).await?;
        read_message(st).await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer over the link"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_request_and_its_answer_go_through_a_stream() {
        let (mut a, mut b) = tokio::io::duplex(1 << 16);
        let head = RequestHead {
            method: "POST".into(),
            path: "/api/v1/identify".into(),
            query: "s=3".into(),
            headers: vec![("Authorization".into(), "Bearer t".into())],
            peer: "203.0.113.9".into(),
        };
        let server = tokio::spawn(async move {
            let (h, body): (RequestHead, Vec<u8>) = read_message(&mut b).await.unwrap();
            let r = to_request(h, body);
            assert_eq!(r.header("authorization"), Some("Bearer t"));
            assert_eq!(r.peer.to_string(), "203.0.113.9");
            assert_eq!(r.param("s"), Some("3"));
            let resp = Response::ok("application/json", r.body);
            write_message(&mut b, &response_head(&resp), &resp.body)
                .await
                .unwrap();
        });
        let (h, body) = ask(&mut a, &head, b"{\"x\":1}").await.unwrap();
        server.await.unwrap();
        assert_eq!(h.status, 200);
        assert_eq!(h.ctype, "application/json");
        assert_eq!(body, b"{\"x\":1}");
    }

    #[tokio::test]
    async fn a_length_past_the_limit_is_refused_unread() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&(MAX_HEAD as u32 + 1).to_le_bytes())
            .await
            .unwrap();
        let r: io::Result<(RequestHead, Vec<u8>)> = read_message(&mut b).await;
        assert_eq!(r.unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn an_unknown_peer_is_unspecified_and_names_are_lower_case() {
        let r = to_request(
            RequestHead {
                method: "GET".into(),
                path: "/".into(),
                query: String::new(),
                headers: vec![("X-Thing".into(), "1".into())],
                peer: "nonsense".into(),
            },
            Vec::new(),
        );
        assert!(r.peer.is_unspecified());
        assert_eq!(r.header("x-thing"), Some("1"));
    }
}
