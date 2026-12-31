//! The small web server behind the IDN Node's panel and the IDN Site Manager's
//! (spec/extensions/idn-node.md §N.6, §N.11): one request per connection, plain HTTP on
//! the loopback or HTTPS with a self-signed certificate, sessions, login rate limits and
//! Argon2id password hashes. Not a general web server.

use idn_common::sync::LockOk as _;
pub mod audit;
pub mod auth;
#[cfg(feature = "axum")]
pub mod axum;
pub mod engine;
pub mod events;
pub mod headers;
mod hosts;
#[cfg(feature = "http-client")]
pub mod httpc;
pub mod lan;
pub mod problems;
mod ring;
mod server;
mod sessions;
pub mod shares;
pub mod status;
pub use auth::{SiteKeys, TokenCheck, TokenCheckBuilder, Via, Who};
pub use headers::{
    Headers, SameSite, SetCookie, TrustedProxies, bearer, came_by_https, client_ip, cookie,
    is_loopback_host, is_loopback_name, same_origin, same_origin_by, set_cookie, split_host,
};
pub(crate) use hosts::panel_cert;
pub use hosts::{lan_host_ok, loopback_host, self_signed};
pub use idn_common::code::Code;
pub use idn_open_protocol::access::{guard, limits};
pub use limits::{
    LoginLimits, LoginRefused, LoginVerdict, Logins, NoCheck, PasswordChecks, PinLock,
};
pub use server::{Gate, Server, serve};
pub use sessions::{
    HandOff, MIN_PASSWORD, PasswordGate, Role, SITE_PASSWORD_FILE, Sessions, check_password_rules,
    hash_password, login_life, set_site_password, verify_password,
};

use idn_common::code::Refusal;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A request.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    /// Header names in lower case.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
    /// The client's address.
    pub peer: IpAddr,
    /// Whether it came over HTTPS.
    pub tls: bool,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// A query parameter.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.query
            .split('&')
            .find_map(|p| p.strip_prefix(name)?.strip_prefix('='))
    }

    /// A cookie ([`cookie()`]).
    pub fn cookie(&self, name: &str) -> Option<&str> {
        cookie(self, name)
    }

    /// A change that may be made: the custom header that no cross-site form can send,
    /// and, when the browser names one, the page's own origin.
    pub fn may_change(&self, header: &str) -> bool {
        self.change_refused(header).is_none()
    }

    /// Why a change may not be made ([`may_change`](Self::may_change)), as the 403 says
    /// it: the header missing, or another site's page (a lab check: a foreign page with the
    /// header was told the header was missing).
    pub fn change_refused(&self, header: &str) -> Option<String> {
        if self.header(&header.to_ascii_lowercase()) != Some("1") {
            return Some(format!("missing {header}: 1"));
        }
        (!self.same_origin()).then(|| "another site's page".to_owned())
    }

    /// The page's own origin, when the browser names one (a program sends none): no other
    /// site's page (a WebSocket can't carry a custom header; this is its check).
    pub fn same_origin(&self) -> bool {
        same_origin_by(self, self.tls)
    }
}

/// A response.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: &'static str,
    pub ctype: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The Content-Length said instead of the body's: a HEAD's answer, the length a GET's
    /// body would have.
    pub length: Option<u64>,
    /// A WebSocket: the connection is handed over after the 101 ([`Response::websocket`]).
    pub upgrade: Option<Box<Upgrade>>,
    /// The rest of the body, sent after `body` a piece at a time ([`Response::then`]).
    pub more: Option<More>,
}

/// The rest of a body too large to hold whole: pieces asked for one after another as the
/// ones before are sent.
#[derive(Clone)]
pub struct More(Arc<std::sync::Mutex<Option<NextPiece>>>);

/// What gives a body's next piece.
type NextPiece = Box<dyn FnMut() -> io::Result<Vec<u8>> + Send>;

impl std::fmt::Debug for More {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("More")
    }
}

/// A connection both ways (plain or TLS), as a WebSocket runs over it.
pub trait Duplex: Read + Write + Send {
    /// Whether a read waits for something to come (for the connection's read timeout), or
    /// gives [`io::ErrorKind::WouldBlock`] at once when nothing is there.
    fn set_waiting(&mut self, on: bool) -> io::Result<()>;
}

impl Duplex for std::net::TcpStream {
    fn set_waiting(&mut self, on: bool) -> io::Result<()> {
        self.set_nonblocking(!on)
    }
}

impl Duplex for rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream> {
    fn set_waiting(&mut self, on: bool) -> io::Result<()> {
        self.sock.set_nonblocking(!on)
    }
}

/// A WebSocket on a connection of [`serve`]'s.
pub type WebSocket = tungstenite::WebSocket<Box<dyn Duplex>>;

/// What runs a WebSocket once the connection is upgraded (on the connection's thread), and
/// what keeps it allowed (a login checked again: the connection ends when it isn't).
#[derive(Clone)]
pub struct Upgrade(
    Arc<std::sync::Mutex<Option<RunSocket>>>,
    Option<StillAllowed>,
);

/// Whether an upgraded connection may go on (its session still valid).
pub type StillAllowed = Arc<dyn Fn() -> bool + Send + Sync>;

/// What a WebSocket is run with, once.
type RunSocket = Box<dyn FnOnce(WebSocket) + Send>;

impl std::fmt::Debug for Upgrade {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Upgrade")
    }
}

impl Response {
    pub fn new(status: &'static str, ctype: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Response {
            status,
            ctype,
            headers: Vec::new(),
            body: body.into(),
            length: None,
            upgrade: None,
            more: None,
        }
    }

    /// A body of `total` bytes in all, sent a piece at a time: `body` first, then what
    /// `next` gives, asked again and again until `total` bytes went out (more than that is
    /// left out). A piece that fails or comes empty before then ends the connection there:
    /// the client sees a body shorter than the length it was told, never a whole one.
    pub fn then(
        mut self,
        total: u64,
        next: impl FnMut() -> io::Result<Vec<u8>> + Send + 'static,
    ) -> Self {
        self.length = Some(total);
        self.more = Some(More(Arc::new(std::sync::Mutex::new(Some(Box::new(next))))));
        self
    }

    /// A WebSocket for request `r` (its `Upgrade: websocket` and key checked): `run` gets
    /// it on the connection's own thread once the 101 is sent, and the connection ends
    /// when `run` returns. Not a WebSocket request: 400.
    pub fn websocket(r: &Request, run: impl FnOnce(WebSocket) + Send + 'static) -> Response {
        let upgrade = r
            .header("upgrade")
            .is_some_and(|u| u.eq_ignore_ascii_case("websocket"));
        let Some(key) = r.header("sec-websocket-key").filter(|_| upgrade) else {
            return Response::json_err("400 Bad Request", "a WebSocket (Upgrade: websocket)");
        };
        if r.header("sec-websocket-version") != Some("13") {
            return Response::json_err("426 Upgrade Required", "WebSocket version 13")
                .with("Sec-WebSocket-Version", "13");
        }
        // A WebSocket can't carry the API's change header: the page's own origin is its
        // check (any web site's page took the switcher and the desk).
        if !r.same_origin() {
            return Response::json_err("403 Forbidden", "another site's page");
        }
        let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
        let mut resp = Response::new("101 Switching Protocols", "", Vec::new())
            .with("Upgrade", "websocket")
            .with("Connection", "Upgrade")
            .with("Sec-WebSocket-Accept", &accept);
        resp.upgrade = Some(Box::new(Upgrade(
            Arc::new(std::sync::Mutex::new(Some(Box::new(run)))),
            None,
        )));
        resp
    }

    /// An upgrade that goes on only while `still` says so (a session checked again about
    /// once a second; a logged-out client kept its WebSocket).
    pub fn while_allowed(mut self, still: StillAllowed) -> Response {
        if let Some(u) = &mut self.upgrade {
            u.1 = Some(still);
        }
        self
    }

    /// The 101's head, for an upgrade.
    fn write_upgrade(&self, w: &mut impl Write) -> io::Result<()> {
        let mut h = format!("HTTP/1.1 {}\r\n", self.status);
        for (k, v) in &self.headers {
            h.push_str(&format!("{k}: {v}\r\n"));
        }
        h.push_str("\r\n");
        w.write_all(h.as_bytes())?;
        w.flush()
    }

    pub fn ok(ctype: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self::new("200 OK", ctype, body)
    }

    pub fn json(v: impl Into<Vec<u8>>) -> Self {
        Self::new("200 OK", "application/json", v)
    }

    /// An error as JSON, `{"ok": false, "error": e}`, with `status`: what every panel's
    /// API answers a refused or failed request with. Beside it the `"code"` its status says
    /// ([`Code::of_answer`]; a missing FFmpeg program its own):
    /// [`json_refused`](Self::json_refused) where another one is right.
    pub fn json_err(status: &'static str, e: &str) -> Self {
        let code = Code::of_answer(status_number(status), e);
        Response::json_refused(status, code, e)
    }

    /// An error as JSON, `{"ok": false, "error": e, "code": code}`, with `status`.
    pub fn json_refused(status: &'static str, code: Code, e: &str) -> Self {
        Response::new(
            status,
            "application/json",
            format!(r#"{{"ok":false,"error":{},"code":"{code}"}}"#, json_str(e)),
        )
    }

    /// [`json_refused`](Self::json_refused) with the code and the text of `e`.
    pub fn json_coded(status: &'static str, e: &Refusal) -> Self {
        Response::json_refused(status, e.code, &e.text)
    }

    /// A login refused because the server is busy ([`LoginRefused::Busy`]): 503, the code
    /// `busy`, and `Retry-After`.
    pub fn login_busy() -> Self {
        Response::json_refused("503 Service Unavailable", Code::Busy, limits::LOGIN_BUSY)
            .with("Retry-After", "1")
    }

    /// Plain text: for an answer that is text, not for an error (those are
    /// [`json_err`](Self::json_err), in every program, since 2026-12-02).
    pub fn text(status: &'static str, t: &str) -> Self {
        Self::new(status, "text/plain; charset=utf-8", t.as_bytes())
    }

    pub fn redirect(to: &str) -> Self {
        Self::new("303 See Other", "text/plain; charset=utf-8", "").with("Location", to)
    }

    /// A header added. (Control characters in either part are made spaces: a value
    /// taken from a request split the answer's head.)
    pub fn with(mut self, k: &str, v: &str) -> Self {
        let clean = |t: &str| -> String {
            t.chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect()
        };
        self.headers.push((clean(k), clean(v)));
        self
    }

    fn write(&self, w: &mut impl Write) -> io::Result<()> {
        let mut h = format!(
            "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}\
X-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n\
Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self' data:; frame-ancestors 'none'; base-uri 'none'; form-action 'self'\r\n\
Connection: close\r\n",
            self.status,
            self.ctype,
            self.length.unwrap_or(self.body.len() as u64),
            // (Nothing is kept by a browser unless the answer says how itself: two
            // such headers read as one, and `no-store` won over the answer's own.)
            if self
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("cache-control"))
            {
                ""
            } else {
                "Cache-Control: no-store\r\n"
            }
        );
        for (k, v) in &self.headers {
            h.push_str(&format!("{k}: {v}\r\n"));
        }
        h.push_str("\r\n");
        w.write_all(h.as_bytes())?;
        w.write_all(&self.body)?;
        let next = self.more.as_ref().and_then(|m| {
            m.0.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        });
        if let Some(mut next) = next {
            let total = self.length.unwrap_or(0);
            let mut sent = self.body.len() as u64;
            while sent < total {
                let piece = next()?;
                if piece.is_empty() {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                let n = usize::try_from(total - sent).map_or(piece.len(), |l| l.min(piece.len()));
                w.write_all(&piece[..n])?;
                sent += n as u64;
            }
        }
        w.flush()
    }
}

/// The number of a status line (`404 Not Found`); 500 when it has none.
fn status_number(status: &str) -> u16 {
    status.get(..3).and_then(|n| n.parse().ok()).unwrap_or(500)
}

/// The refusal an answer that isn't 2xx says: the `error` and the `code` of its JSON; the
/// whole body and its status's code where it has none.
pub fn refusal_of(resp: &Response) -> Refusal {
    let said = String::from_utf8_lossy(&resp.body);
    Refusal::read(
        &resp.body,
        Code::of_answer(status_number(resp.status), &said),
    )
}

/// The request handler.
pub type Handler = Arc<dyn Fn(Request) -> Response + Send + Sync>;

/// A JSON string literal.
pub fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            '<' => o.push_str("\\u003c"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

#[cfg(test)]
mod tests;
