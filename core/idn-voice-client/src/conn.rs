//! One connection to the server, either transport, as two channels: what comes in (JSON
//! text and sound frames, in order) and what goes out. A reader and a writer task each;
//! the connection ends when either does (the incoming channel closes).
//!
//! - **WebSocket**: `GET …/ws` with `Authorization: Bearer CREDENTIAL` (TLS with the pin;
//!   plain only to loopback, or with `allow_plain` where the site allows plain handsets),
//!   `?resume=TOKEN&have=…` to come back, and `data_ack=1&data_from=TOKEN` for app data.
//! - **QUIC** (the link, `idn-voice/1`): one bidirectional stream; the first frame a JSON
//!   `auth` with the credential, `resume` and `have`. The site's name as the TLS server
//!   name when known (on a UDP port several sites share it picks the site's Voice). QUIC
//!   datagrams are taken in too (a `datagram` site sends sound that way: each one sound
//!   message, as the stream's kind-1 payload), and the session sends its own through
//!   [`Conn::quic_connection`]. A port with no room now closes the connection as busy
//!   ([`Refused::Busy`]): tried again soon.
//!
//! App data ([`Conn::data`]) never holds the rest up: on QUIC it has a second stream, opened
//! after `hello` (its first frame `data_stream`), of a lower priority; on the WebSocket a
//! long message goes in pieces, everything else waiting sent before the next piece.
//!
//! Either way the server's first message is `hello` (or `bye`/`error` and the end).

use crate::config::{Config, ResumeState, parse_url, split_host_port};
use crate::data::{Acks, Outgoing, QUEUE, ToSend, next_of};
use crate::event::Transport;
use crate::framing::{KIND_JSON, KIND_SOUND, MAX_FROM_SERVER, read_frame, write_frame};
use crate::tls;
use futures_util::{SinkExt, StreamExt};
use idn_common::code::Code;
use serde_json::{Value, json};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

/// A message either way. (No `Debug`: it may carry an app's data.)
pub(crate) enum Wire {
    Json(String),
    Sound(Vec<u8>),
    /// A sound message that came as a QUIC datagram (incoming only; written out, it goes
    /// as sound on the stream).
    Datagram(Vec<u8>),
}

/// Messages a writer holds before the session waits on it (a stalled link).
const WRITER_QUEUE: usize = 256;

/// QUIC datagrams received and not yet read, bytes at most (about a second of a few
/// talkers' sound); past it quinn drops them.
const DATAGRAM_RECEIVE: usize = 64 * 1024;
/// QUIC datagrams waiting to be sent, bytes at most: a congested path drops the oldest
/// rather than delaying the newest (a datagram talk is live or not at all).
const DATAGRAM_SEND: usize = 16 * 1024;

/// How long the server may take to allow the app data's stream; past it (a server that takes
/// one stream alone) app data goes on the commands' stream.
const DATA_OPEN: Duration = Duration::from_secs(2);

/// A connection that said `hello`.
pub(crate) struct Conn {
    pub transport: Transport,
    pub tx: mpsc::Sender<Wire>,
    pub rx: mpsc::Receiver<Wire>,
    /// App data to the server (what comes is in `rx`).
    pub data: mpsc::Sender<ToSend>,
    /// The pushes of app data to acknowledge on it.
    pub acks: Arc<Acks>,
    /// The server is the pinned one: QUIC (its pin is required), or TLS whose leaf
    /// certificate matched `cert_sha256` (not a public authority's, not plain).
    pub pinned: bool,
    /// The QUIC connection, to close at once.
    quic: Option<quinn::Connection>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Conn {
    /// The QUIC connection (QUIC only), for sending datagrams.
    pub fn quic_connection(&self) -> Option<quinn::Connection> {
        self.quic.clone()
    }

    /// Ends it at once (no `bye`: the session waits for a resume, or moved on).
    pub fn drop_now(&mut self) {
        if let Some(q) = &self.quic {
            q.close(0u32.into(), b"");
        }
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl Conn {
    /// What was queued written (a `bye`), within `within`; then the writer ends.
    pub async fn flush(&mut self, within: Duration) {
        let (closed, _) = mpsc::channel(1);
        drop(std::mem::replace(&mut self.tx, closed));
        if let Some(writer) = self.tasks.get_mut(1) {
            let _ = tokio::time::timeout(within, writer).await;
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.drop_now();
    }
}

/// Why a connection didn't come up.
#[derive(Debug)]
pub(crate) enum Refused {
    /// The credential was refused (401, an error of the code `not_signed_in`, or `bye`
    /// before `hello`): trying again won't help. `code`: the server's, where it gave one.
    Credential { why: String, code: Option<String> },
    /// Anything else (the network, a timeout, a certificate): try again later.
    Other(String),
    /// QUIC's port had no room now (the connection closed as busy, or refused): nothing
    /// against the path. Tried again soon (`again_in`, once the session has counted it:
    /// [`idn_nat::upgrade::Busy`]), not counted as QUIC failing.
    Busy {
        why: String,
        again_in: Option<Duration>,
    },
}

fn other(e: impl std::fmt::Display) -> Refused {
    Refused::Other(e.to_string())
}

/// Whether a QUIC connection's end is a door's "no room now": closed with
/// [`idn_nat::upgrade::BUSY`], or refused by QUIC itself (the port's handshakes at their
/// most). (As the site link's `idn_link::busy::is_busy`, which this library doesn't
/// depend on.)
pub(crate) fn is_busy(e: &quinn::ConnectionError) -> bool {
    match e {
        quinn::ConnectionError::ApplicationClosed(c) => {
            c.error_code == quinn::VarInt::from_u32(idn_nat::upgrade::BUSY)
        }
        quinn::ConnectionError::ConnectionClosed(c) => {
            c.error_code == quinn::TransportErrorCode::CONNECTION_REFUSED
        }
        _ => false,
    }
}

/// A QUIC connection's end as why it didn't come up.
fn ended(e: quinn::ConnectionError) -> Refused {
    if is_busy(&e) {
        Refused::Busy {
            why: format!("busy: {e}"),
            again_in: None,
        }
    } else {
        other(e)
    }
}

/// A failure on `conn` (`e`, on its stream) as why it didn't come up: busy when the
/// connection was closed so.
fn lost(conn: &quinn::Connection, e: impl std::fmt::Display) -> Refused {
    match conn.close_reason() {
        Some(c) if is_busy(&c) => ended(c),
        _ => other(e),
    }
}

/// What a new connection goes on with.
#[derive(Default)]
pub(crate) struct Back {
    /// The session to resume.
    pub resume: Option<ResumeState>,
    /// The stream of app data pushes it had ([`crate::data::Had::token`]).
    pub data_from: Option<String>,
}

impl Back {
    fn resume(&self) -> Option<&ResumeState> {
        self.resume.as_ref().filter(|r| !r.token.is_empty())
    }
}

/// `TALKER:SEQ,…` and the tokens as a query, percent-encoded; and that pushes of app data
/// are acknowledged here.
fn query(back: &Back) -> String {
    let enc = |s: &str| idn_common::text::percent_encode(s, ":,");
    let mut q = String::from("?data_ack=1");
    if let Some(t) = &back.data_from {
        q += &format!("&data_from={}", enc(t));
    }
    if let Some(r) = back.resume() {
        q += &format!("&resume={}", enc(&r.token));
        if !r.have.is_empty() {
            q += &format!("&have={}", enc(&r.have));
        }
    }
    q
}

fn user_agent(cfg: &Config) -> String {
    let me = format!("idn-voice-client/{}", env!("CARGO_PKG_VERSION"));
    // A header takes visible ASCII only: the rest of a name ("Fahrer-Ä") as '?'.
    let ascii = |s: &str| -> String {
        s.chars()
            .map(|c| if (' '..='~').contains(&c) { c } else { '?' })
            .collect()
    };
    match (cfg.app.is_empty(), cfg.app_version.is_empty()) {
        (true, _) => me,
        (false, true) => format!("{} {me}", ascii(&cfg.app)),
        (false, false) => format!("{}/{} {me}", ascii(&cfg.app), ascii(&cfg.app_version)),
    }
}

/// The first message: `hello`, or why not.
fn first(text: &str) -> Result<Value, Refused> {
    let v: Value = serde_json::from_str(text).map_err(other)?;
    match v["t"].as_str() {
        Some("hello") => Ok(v),
        Some("bye") => Err(Refused::Credential {
            why: v["why"].as_str().unwrap_or("refused").to_owned(),
            code: None,
        }),
        Some("error") => {
            let why = v["error"].as_str().unwrap_or("refused").to_owned();
            // (By its code, never its text: a sign-in that ended, told in words not known
            // here, was tried again for ever. Anything else, QUIC off at the site say, is a
            // reason to use the WebSocket.)
            let code = v["code"].as_str().map(str::to_owned);
            if code.as_deref() == Some(Code::NotSignedIn.as_str()) {
                Err(Refused::Credential { why, code })
            } else {
                Err(Refused::Other(why))
            }
        }
        _ => Err(Refused::Other(format!(
            "not a hello first: {:.40}",
            v["t"].as_str().unwrap_or("no t")
        ))),
    }
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// The WebSocket at `url` (one of the configuration's), going on with `back`.
pub(crate) async fn websocket(
    cfg: &Config,
    url: &str,
    back: &Back,
) -> Result<(Conn, Value), Refused> {
    let u = parse_url(url).ok_or_else(|| other(format!("not an address: {url}")))?;
    // The credential never in the clear on the network ([`Config::allow_plain`]): not
    // even dialled.
    if !u.tls && !cfg.allow_plain && !crate::config::loopback_host(&u.host) {
        return Err(other(format!(
            "{url}: plain ws:// to another machine (the credential in the clear); \
             not without allow_plain"
        )));
    }
    let tcp = tokio::net::TcpStream::connect((u.host.as_str(), u.port))
        .await
        .map_err(|e| other(format!("{url}: {e}")))?;
    // Each sound frame at once (Nagle held them up to 40 ms at the server).
    let _ = tcp.set_nodelay(true);
    let mut pinned = false;
    let stream: Box<dyn Io> = if u.tls {
        let name = rustls::pki_types::ServerName::try_from(u.host.clone()).map_err(other)?;
        let tls = tokio_rustls::TlsConnector::from(
            tls::websocket_config(cfg.cert_sha256).map_err(other)?,
        )
        .connect(name, tcp)
        .await
        .map_err(|e| other(format!("{url}: {e}")))?;
        pinned = cfg.cert_sha256.is_some_and(|pin| {
            tls.get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .is_some_and(|leaf| *idn_pin::CertFingerprint::of(leaf.as_ref()).as_bytes() == pin)
        });
        Box::new(tls)
    } else {
        Box::new(tcp)
    };
    let mut req = format!("{url}{}", query(back))
        .into_client_request()
        .map_err(other)?;
    let h = req.headers_mut();
    h.insert(
        "Authorization",
        format!("Bearer {}", cfg.credential)
            .parse()
            .map_err(other)?,
    );
    h.insert("User-Agent", user_agent(cfg).parse().map_err(other)?);
    // The server's messages at most as long as the link's frames (tungstenite's own
    // default is 64 MiB: a handset's memory).
    let limits = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(MAX_FROM_SERVER))
        .max_frame_size(Some(MAX_FROM_SERVER));
    let (ws, _) = match tokio_tungstenite::client_async_with_config(req, stream, Some(limits)).await
    {
        Ok(x) => x,
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => {
            let status = r.status().as_u16();
            let body = r
                .body()
                .as_ref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default();
            let answer = serde_json::from_str::<Value>(&body).unwrap_or_default();
            let why = answer["error"].as_str().unwrap_or(&body);
            let text = format!("{url}: {status} {why}");
            // 401 is the credential refused; 403 is this address refusing (a handset over
            // plain HTTP where the site wants HTTPS, another site's page): the next one.
            return Err(if status == 401 {
                Refused::Credential {
                    why: text,
                    code: answer["code"].as_str().map(str::to_owned),
                }
            } else {
                Refused::Other(text)
            });
        }
        Err(e) => return Err(other(format!("{url}: {e}"))),
    };
    let (mut sink, mut stream) = ws.split();
    // The first message is `hello`.
    let hello = loop {
        match stream.next().await {
            Some(Ok(Message::Text(t))) => break first(t.as_str())?,
            Some(Ok(Message::Close(_))) | None => return Err(other(format!("{url}: closed"))),
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(other(format!("{url}: {e}"))),
        }
    };
    let (in_tx, rx) = mpsc::channel(WRITER_QUEUE);
    let (tx, mut out_rx) = mpsc::channel::<Wire>(WRITER_QUEUE);
    let reader = tokio::spawn(async move {
        while let Some(Ok(m)) = stream.next().await {
            let w = match m {
                Message::Text(t) => Wire::Json(t.as_str().to_owned()),
                Message::Binary(b) => Wire::Sound(b.to_vec()),
                Message::Close(_) => break,
                _ => continue,
            };
            if in_tx.send(w).await.is_err() {
                break;
            }
        }
    });
    let (data, data_rx) = mpsc::channel(QUEUE);
    let acks = Arc::new(Acks::default());
    let mut data_out = Outgoing::new(data_rx, acks.clone());
    let writer = tokio::spawn(async move {
        loop {
            let m = tokio::select! {
                // Whatever else waits goes before the next piece of app data.
                biased;
                w = out_rx.recv() => match w {
                    Some(Wire::Json(s)) => Message::text(s),
                    Some(Wire::Sound(b) | Wire::Datagram(b)) => Message::binary(b),
                    None => break,
                },
                p = data_out.next() => Message::text(p),
            };
            if sink.send(m).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    Ok((
        Conn {
            transport: Transport::WebSocket,
            tx,
            rx,
            data,
            acks,
            pinned,
            quic: None,
            tasks: vec![reader, writer],
        },
        hello,
    ))
}

/// The client's QUIC endpoints (IPv4 and IPv6), made when first needed and moved to new
/// sockets when the network changes.
#[derive(Default)]
pub(crate) struct Endpoints {
    v4: Option<quinn::Endpoint>,
    v6: Option<quinn::Endpoint>,
}

impl Endpoints {
    fn for_addr(&mut self, addr: &SocketAddr) -> io::Result<quinn::Endpoint> {
        let (slot, bind): (&mut Option<quinn::Endpoint>, SocketAddr) = if addr.is_ipv4() {
            (&mut self.v4, SocketAddr::from(([0, 0, 0, 0], 0)))
        } else {
            (&mut self.v6, SocketAddr::from(([0u16; 8], 0)))
        };
        if let Some(e) = slot {
            return Ok(e.clone());
        }
        let e = quinn::Endpoint::client(bind)?;
        *slot = Some(e.clone());
        Ok(e)
    }

    /// The network changed (Android's connectivity callback): each endpoint on a fresh
    /// socket. A live connection goes on from its new address (connection migration).
    pub fn rebind(&mut self) {
        for (e, bind) in [
            (&self.v4, SocketAddr::from(([0, 0, 0, 0], 0))),
            (&self.v6, SocketAddr::from(([0u16; 8], 0))),
        ] {
            if let Some(e) = e
                && let Ok(s) = std::net::UdpSocket::bind(bind)
            {
                let _ = e.rebind(s);
            }
        }
    }
}

/// QUIC's timings: keep-alive, the idle timeout (the session's), and the time to connect
/// (shared by the addresses).
#[derive(Debug, Clone, Copy)]
pub(crate) struct LinkTimes {
    pub keepalive: Duration,
    pub idle: Duration,
    pub connect: Duration,
}

/// The least an address is given to answer, however many there are.
const ADDRESS_FLOOR: Duration = Duration::from_millis(1_000);

/// Where QUIC goes: the link's addresses (`host:port`, in order), the SHA-256 its
/// certificate must have, and the TLS server name to send (the site's name; `None`: each
/// address's host).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LinkTarget {
    pub addrs: Vec<String>,
    pub pin: [u8; 32],
    pub server_name: Option<String>,
}

impl LinkTarget {
    /// The time all the addresses get: `connect`, or each its least (and a name lookup).
    pub fn budget(&self, connect: Duration) -> Duration {
        connect.max(ADDRESS_FLOOR * self.addrs.len().max(1) as u32) + Duration::from_secs(1)
    }
}

/// QUIC to one of the link's addresses (in order), going on with `back`.
pub(crate) async fn quic(
    cfg: &Config,
    to: &LinkTarget,
    endpoints: &std::sync::Mutex<Endpoints>,
    times: LinkTimes,
    back: &Back,
) -> Result<(Conn, Value), Refused> {
    use crate::LockOk as _;
    let mut last = Refused::Other("no link address".into());
    // Each address its share of the time (a handshake alone waits out the idle timeout):
    // one that never answers (a LAN address from the road, a dead IPv6) leaves the rest
    // their turn.
    let share = (times.connect / to.addrs.len().max(1) as u32).max(ADDRESS_FLOOR);
    for l in &to.addrs {
        let Some((host, port)) = split_host_port(l) else {
            continue;
        };
        let addrs = match tokio::net::lookup_host((host.as_str(), port)).await {
            Ok(a) => a.collect::<Vec<_>>(),
            Err(e) => {
                last = other(format!("{l}: {e}"));
                continue;
            }
        };
        let each = (share / addrs.len().max(1) as u32).max(ADDRESS_FLOOR);
        for addr in addrs {
            let endpoint = endpoints.lock_ok().for_addr(&addr);
            let r = match endpoint {
                Ok(e) => {
                    match tokio::time::timeout(
                        each,
                        quic_one(cfg, &e, addr, &host, to, times, back),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(_) => Err(other(format!("no answer in {} ms", each.as_millis()))),
                    }
                }
                Err(e) => Err(other(e)),
            };
            match r {
                Ok(c) => return Ok(c),
                Err(e @ Refused::Credential { .. }) => return Err(e),
                // The site's port answered: it has no room now, whichever address
                // reaches it.
                Err(Refused::Busy { why, again_in }) => {
                    return Err(Refused::Busy {
                        why: format!("{l}: {why}"),
                        again_in,
                    });
                }
                Err(Refused::Other(e)) => last = Refused::Other(format!("{l}: {e}")),
            }
        }
    }
    Err(last)
}

async fn quic_one(
    cfg: &Config,
    endpoint: &quinn::Endpoint,
    addr: SocketAddr,
    host: &str,
    to: &LinkTarget,
    times: LinkTimes,
    back: &Back,
) -> Result<(Conn, Value), Refused> {
    let tls = tls::link_config(to.pin).map_err(other)?;
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(other)?;
    let mut qc = quinn::ClientConfig::new(Arc::new(crypto));
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(times.keepalive));
    t.max_idle_timeout(Some(times.idle.try_into().map_err(other)?));
    // Voice uses the streams the client opens (the session's, app data's); the server
    // opens none.
    t.max_concurrent_bidi_streams(0u32.into());
    t.max_concurrent_uni_streams(0u32.into());
    // Datagrams taken (a `datagram` site sends sound that way) and sent, each way
    // bounded.
    t.datagram_receive_buffer_size(Some(DATAGRAM_RECEIVE));
    t.datagram_send_buffer_size(DATAGRAM_SEND);
    qc.transport_config(Arc::new(t));
    // The site's name when known: on a port several sites share it picks the site's
    // Voice. The pin, not the name, is checked; else the name only has to be one.
    let name = match &to.server_name {
        Some(n) => n.as_str(),
        None if rustls::pki_types::ServerName::try_from(host).is_ok() => host,
        None => "idn-link",
    };
    let conn = endpoint
        .connect_with(qc, addr, name)
        .map_err(other)?
        .await
        .map_err(ended)?;
    let (mut send, mut recv) = conn.open_bi().await.map_err(ended)?;
    let mut auth = json!({"t": "auth", "credential": cfg.credential, "data_ack": 1});
    if let Some(t) = &back.data_from {
        auth["data_from"] = json!(t);
    }
    if let Some(r) = back.resume() {
        auth["resume"] = json!(r.token);
        if !r.have.is_empty() {
            auth["have"] = json!(r.have);
        }
    }
    if !cfg.app.is_empty() {
        auth["app"] = json!(cfg.app);
        auth["version"] = json!(cfg.app_version);
    }
    // (A port with no room closes the connection as busy once its handshake is done:
    // seen here, on the stream.)
    write_frame(&mut send, KIND_JSON, auth.to_string().as_bytes())
        .await
        .map_err(|e| lost(&conn, e))?;
    let hello = loop {
        match read_frame(&mut recv, MAX_FROM_SERVER).await {
            Ok(Some((KIND_JSON, b))) => break first(&String::from_utf8_lossy(&b))?,
            Ok(Some(_)) => continue,
            Ok(None) => return Err(lost(&conn, "closed before hello")),
            Err(e) => return Err(lost(&conn, e)),
        }
    };
    let (in_tx, rx) = mpsc::channel(WRITER_QUEUE);
    let (tx, mut out_rx) = mpsc::channel::<Wire>(WRITER_QUEUE);
    // The datagrams' reader ends with the stream's (the incoming channel then closes).
    let (stream_done, mut stream_ended) = tokio::sync::oneshot::channel::<()>();
    // (Its ways into both channels weak: the stream's reader and `flush` end them.)
    let (data, data_rx) = mpsc::channel(QUEUE);
    let acks = Arc::new(Acks::default());
    let data_task = tokio::spawn(app_data(
        conn.clone(),
        (data_rx, acks.clone()),
        tx.downgrade(),
        in_tx.downgrade(),
    ));
    let datagram_in = in_tx.clone();
    let dconn = conn.clone();
    let datagrams = tokio::spawn(async move {
        loop {
            tokio::select! {
                d = dconn.read_datagram() => match d {
                    // (The session behind: dropped, as the network would.)
                    Ok(b) => {
                        if let Err(mpsc::error::TrySendError::Closed(_)) =
                            datagram_in.try_send(Wire::Datagram(b.to_vec()))
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                },
                _ = &mut stream_ended => break,
            }
        }
    });
    let reader = tokio::spawn(async move {
        let _done = stream_done;
        // A frame too long or cut ends it (a protocol error); another kind is skipped
        // (VOICE-CLIENT.md §12: a later server's).
        while let Ok(Some((kind, b))) = read_frame(&mut recv, MAX_FROM_SERVER).await {
            let w = match kind {
                KIND_JSON => Wire::Json(String::from_utf8_lossy(&b).into_owned()),
                KIND_SOUND => Wire::Sound(b),
                _ => continue,
            };
            if in_tx.send(w).await.is_err() {
                break;
            }
        }
    });
    let writer = tokio::spawn(async move {
        while let Some(w) = out_rx.recv().await {
            let r = match w {
                Wire::Json(s) => write_frame(&mut send, KIND_JSON, s.as_bytes()).await,
                Wire::Sound(b) | Wire::Datagram(b) => write_frame(&mut send, KIND_SOUND, &b).await,
            };
            if r.is_err() {
                break;
            }
        }
        // Ended on purpose (a `bye`): the peer acknowledges what was written before
        // the connection goes ([`Conn::flush`] bounds the wait).
        if send.finish().is_ok() {
            let _ = send.stopped().await;
        }
    });
    Ok((
        Conn {
            transport: Transport::Quic,
            tx,
            rx,
            data,
            acks,
            pinned: true,
            quic: Some(conn),
            // (The writer second: `flush` waits on it.)
            tasks: vec![reader, writer, datagrams, data_task],
        },
        hello,
    ))
}

/// App data on QUIC, both ways, on a stream of its own. Where the server doesn't give the
/// stream, or ends it, what is still to go goes on the commands' stream, the message being
/// written then too. (A frame the stream didn't take whole never reached the server: sent
/// there, it still goes once.)
async fn app_data(
    conn: quinn::Connection,
    (mut out, acks): (mpsc::Receiver<ToSend>, Arc<Acks>),
    commands: mpsc::WeakSender<Wire>,
    incoming: mpsc::WeakSender<Wire>,
) {
    // The message being written; kept out here, as `writing` is dropped when `reading` ends
    // first.
    let mut left: Option<String> = None;
    if let Ok(Ok((mut send, mut recv))) = tokio::time::timeout(DATA_OPEN, conn.open_bi()).await {
        // After the commands and the sound of the session's stream (priority 0).
        let _ = send.set_priority(-1);
        let reading = async {
            while let Ok(Some((kind, b))) = read_frame(&mut recv, MAX_FROM_SERVER).await {
                if kind != KIND_JSON {
                    continue;
                }
                let Some(tx) = incoming.upgrade() else {
                    return;
                };
                let w = Wire::Json(String::from_utf8_lossy(&b).into_owned());
                if tx.send(w).await.is_err() {
                    return;
                }
            }
        };
        let writing = async {
            let first = br#"{"t":"data_stream"}"#;
            if write_frame(&mut send, KIND_JSON, first).await.is_err() {
                return;
            }
            while let Some((m, _)) = next_of(&mut out, &acks).await {
                let m = left.insert(m);
                if write_frame(&mut send, KIND_JSON, m.as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
                left = None;
            }
        };
        tokio::select! {
            _ = reading => {}
            _ = writing => {}
        }
    }
    loop {
        let next = match left.take() {
            Some(m) => Some(m),
            None => next_of(&mut out, &acks).await.map(|(m, _)| m),
        };
        let (Some(m), Some(tx)) = (next, commands.upgrade()) else {
            return;
        };
        let _ = tx.send(Wire::Json(m)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A QUIC server on this machine with a certificate of its own, and its pin.
    fn server(transport: quinn::TransportConfig) -> (quinn::Endpoint, [u8; 32]) {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let cert = rcgen::CertificateParams::new(vec!["idn-link".to_owned()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let der = cert.der().clone();
        let pin = tls::sha256(der.as_ref());
        let mut st = rustls::ServerConfig::builder_with_provider(tls::provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![der],
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()),
                ),
            )
            .unwrap();
        st.alpn_protocols = vec![tls::ALPN_VOICE.to_vec()];
        let mut sc = quinn::ServerConfig::with_crypto(Arc::new(
            quinn::crypto::rustls::QuicServerConfig::try_from(st).unwrap(),
        ));
        sc.transport_config(Arc::new(transport));
        let server = quinn::Endpoint::server(sc, "127.0.0.1:0".parse().unwrap()).unwrap();
        (server, pin)
    }

    /// The server ends the app data's stream while a message is half written: it goes on
    /// the commands' stream, once, and those after it too.
    #[tokio::test]
    async fn a_message_half_written_when_the_stream_ends_goes_with_the_commands() {
        const WITHIN: Duration = Duration::from_secs(5);
        async fn next(sent: &mut mpsc::Receiver<Wire>) -> String {
            match tokio::time::timeout(WITHIN, sent.recv()).await {
                Ok(Some(Wire::Json(m))) => m,
                _ => panic!("no message on the commands' stream"),
            }
        }
        // (Room for a small part of the message, never read.)
        let mut t = quinn::TransportConfig::default();
        t.stream_receive_window(1024u32.into());
        let (server, pin) = server(t);
        let addr = server.local_addr().unwrap();
        let serving = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut send, recv) = conn.accept_bi().await.unwrap();
            send.finish().unwrap();
            // (Held, not stopped: the client's write only waits.)
            let _held = (server, recv);
            conn.closed().await;
        });
        let crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(tls::link_config(pin).unwrap())
                .unwrap();
        let client = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let conn = client
            .connect_with(quinn::ClientConfig::new(Arc::new(crypto)), addr, "idn-link")
            .unwrap()
            .await
            .unwrap();
        let (data, data_rx) = mpsc::channel::<ToSend>(QUEUE);
        let (commands, mut sent) = mpsc::channel(WRITER_QUEUE);
        let (incoming, _in_rx) = mpsc::channel(WRITER_QUEUE);
        let long = "x".repeat(20_000);
        data.send((long.clone(), 0)).await.unwrap();
        let task = tokio::spawn(app_data(
            conn.clone(),
            (data_rx, Arc::default()),
            commands.downgrade(),
            incoming.downgrade(),
        ));
        assert_eq!(next(&mut sent).await, long);
        data.send(("after".into(), 0)).await.unwrap();
        assert_eq!(next(&mut sent).await, "after");
        drop(data);
        tokio::time::timeout(WITHIN, task).await.unwrap().unwrap();
        conn.close(0u32.into(), b"");
        tokio::time::timeout(WITHIN, serving)
            .await
            .unwrap()
            .unwrap();
    }

    /// A port with no room now closes the connection as busy (as a door does, code
    /// `0x11`): told apart from another close; the site's name went as the server name.
    #[tokio::test]
    async fn a_busy_close_is_told_apart_and_the_site_s_name_is_sent() {
        let (server, pin) = server(quinn::TransportConfig::default());
        let addr = server.local_addr().unwrap();
        // Each connection closed at once with the next code; the name it sent told.
        let (named_tx, mut named) = mpsc::unbounded_channel::<Option<String>>();
        tokio::spawn(async move {
            for code in [idn_nat::upgrade::BUSY, 0x10] {
                let Some(incoming) = server.accept().await else {
                    return;
                };
                let Ok(c) = incoming.await else { continue };
                let name = c
                    .handshake_data()
                    .and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
                    .and_then(|d| d.server_name);
                let _ = named_tx.send(name);
                c.close(code.into(), b"busy: try again");
            }
            // (Held until the client has read the closes.)
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let cfg = Config::new("idnv1.h.s");
        let to = LinkTarget {
            addrs: vec![addr.to_string()],
            pin,
            server_name: Some("00112233445566778899aabbccddeeff.site.idn".into()),
        };
        let endpoints = std::sync::Mutex::new(Endpoints::default());
        let times = LinkTimes {
            keepalive: Duration::from_secs(5),
            idle: Duration::from_secs(30),
            connect: Duration::from_secs(3),
        };
        let r = quic(&cfg, &to, &endpoints, times, &Back::default()).await;
        assert!(
            matches!(r, Err(Refused::Busy { again_in: None, .. })),
            "{:?}",
            r.err()
        );
        assert_eq!(
            named.recv().await.flatten().as_deref(),
            Some("00112233445566778899aabbccddeeff.site.idn")
        );
        // Another close: an ordinary failure.
        let r = quic(&cfg, &to, &endpoints, times, &Back::default()).await;
        assert!(matches!(r, Err(Refused::Other(_))), "{:?}", r.err());
        assert!(named.recv().await.is_some());
        // The test of what counts as busy, as the site link's.
        let app = |code: u32| {
            quinn::ConnectionError::ApplicationClosed(quinn::ApplicationClose {
                error_code: quinn::VarInt::from_u32(code),
                reason: Vec::<u8>::new().into(),
            })
        };
        assert!(is_busy(&app(idn_nat::upgrade::BUSY)));
        assert!(!is_busy(&app(0)));
        assert!(is_busy(&quinn::ConnectionError::ConnectionClosed(
            quinn::ConnectionClose {
                error_code: quinn::TransportErrorCode::CONNECTION_REFUSED,
                frame_type: None,
                reason: Vec::<u8>::new().into(),
            }
        )));
        assert!(!is_busy(&quinn::ConnectionError::TimedOut));
    }

    #[test]
    fn the_resume_goes_in_the_query_encoded() {
        assert_eq!(query(&Back::default()), "?data_ack=1");
        let back = |token: &str, have: &str, data_from: Option<&str>| Back {
            resume: Some(ResumeState {
                token: token.into(),
                have: have.into(),
            }),
            data_from: data_from.map(str::to_owned),
        };
        assert_eq!(
            query(&back("a b/c", "17:204,22:9", None)),
            "?data_ack=1&resume=a%20b%2Fc&have=17:204,22:9"
        );
        assert_eq!(
            query(&back("t", "", Some("d/1"))),
            "?data_ack=1&data_from=d%2F1&resume=t"
        );
        assert_eq!(query(&back("", "1:2", None)), "?data_ack=1");
        let mut c = Config::new("x");
        assert!(user_agent(&c).starts_with("idn-voice-client/"));
        c.app = "Fleet".into();
        c.app_version = "2.4".into();
        assert!(user_agent(&c).starts_with("Fleet/2.4 idn-voice-client/"));
        c.app = "Fahrer-Ä".into();
        c.app_version = "2.4–beta".into();
        assert!(user_agent(&c).starts_with("Fahrer-?/2.4?beta idn-voice-client/"));
        assert!(
            user_agent(&c)
                .parse::<tokio_tungstenite::tungstenite::http::HeaderValue>()
                .is_ok()
        );
        assert!(first(r#"{"t":"hello","sid":1}"#).is_ok());
        assert!(matches!(
            first(r#"{"t":"bye","why":"this handset was revoked"}"#),
            Err(Refused::Credential { .. })
        ));
        assert!(matches!(first(r#"{"t":"pong"}"#), Err(Refused::Other(_))));
    }

    /// The refusals of the cases the browser library's tests read too: by the code alone,
    /// which goes on to the app.
    #[test]
    fn sign_ins_refused_of_the_shared_cases() {
        for c in crate::rules::cases("sign_in") {
            let m = json!({"t": "error", "what": "auth", "error": c["error"], "code": c["code"]});
            match first(&m.to_string()) {
                Err(Refused::Credential { why, code }) => {
                    assert_eq!(crate::rules::native(&c["then"]), "end", "{c}");
                    assert_eq!(
                        (json!(why), json!(code)),
                        (c["error"].clone(), c["code"].clone())
                    );
                }
                Err(Refused::Other(_)) => {
                    assert_eq!(crate::rules::native(&c["then"]), "again", "{c}");
                }
                other => panic!("{c}: {other:?}"),
            }
        }
    }
}
