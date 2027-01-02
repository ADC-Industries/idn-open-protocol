//! Voice over IDN's link (§V.14): QUIC with connection migration, ALPN `idn-voice/1`,
//! for handsets that move between networks. The client opens one stream both ways; each
//! direction is frames of a u32 little-endian length (of what follows), a kind byte (0:
//! the WebSocket's JSON, 1: its binary sound message) and the payload. The first frame
//! is the client's `auth`; then it is the WebSocket's session (`session.rs`), the same in
//! every way. After `hello` the client may open a second stream, for app data alone
//! (`data_streams`). In the site's `datagram` latency mode sound may also go as QUIC
//! datagrams, each exactly one binary sound message (no length), both ways.

use crate::Voice;
use crate::data::{DataQueue, MAX_ENCODED};
use crate::hub::{Hub, Sid};
use crate::session::{Reader, Writer};
use idn_common::code::{Code, Refusal};
use serde::Serialize;
use serde_json::Value;
use std::io;
use std::sync::{Arc, Weak};
use std::time::Duration;

// The frames, both sides' (idn_voice_audio::link). The server ends a session rather than
// write a frame longer than MAX_FROM_SERVER; its WebSocket messages are held to the same.
pub use idn_voice_audio::link::{ALPN, MAX_FRAME, MAX_FROM_SERVER};
pub(crate) use idn_voice_audio::link::{KIND_JSON, KIND_SOUND};
/// CONNECTION_CLOSE codes: done, refused (the reason says why), a protocol error (as
/// the link's, idn-extensions.md §E.11.6).
pub(crate) const DONE: u32 = 0;
const REFUSED: u32 = 1;
pub(crate) const PROTOCOL: u32 = 2;
/// The stream and the `auth` frame come within this long, both together (§V.14); a
/// WebSocket's first message too, where it signs in by it.
pub(crate) const AUTH_WITHIN: Duration = Duration::from_secs(10);
/// What a client may send ahead of Voice's reading on the whole connection, and what
/// Voice holds unacknowledged (a slow client's backlog stays in Voice's own queue, which
/// drops what is too old, not in QUIC's). A stream holds at most the door's stream
/// window; this bounds the total.
pub const RECEIVE_WINDOW: u64 = 256 << 10;
pub const SEND_WINDOW: u64 = 256 << 10;
/// How long a closing connection waits for the client to close it, having read the last
/// frame (an error, a `bye`).
const LINGER: Duration = Duration::from_secs(2);

/// Where Voice's QUIC is offered: told to clients in `hello` and at enrolment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinkOffer {
    /// The UDP port.
    pub port: u16,
    /// Addresses (`host:port`) from the server's configured ones (`IDN_VOICE_URLS`):
    /// clients try the host they reached Voice by first, at `port`.
    pub addrs: Vec<String>,
    /// The SHA-256 of the listener's certificate, `AA:BB:…`: what clients pin.
    pub cert_sha256: String,
    /// The TLS server name clients send (the site's name on IDN's link, idn-link.md
    /// §L.4.1): on a door several sites share it picks this site's Voice. `None`: any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_name: Option<String>,
}

/// The TLS server name handsets send to Voice's QUIC, and how the door takes it
/// ([`Voice::serve_link`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LinkName {
    /// None told: the door gives Voice every connection of its ALPN.
    #[default]
    None,
    /// Told to handsets (the offer's `server_name`) on a door of the site's own: Voice
    /// gets every connection of its ALPN, whatever name it sends.
    Told(String),
    /// Told, on a door several sites share: Voice gets only the connections that send it
    /// (compared in lower case); others are the other sites'.
    Routed(String),
}

impl LinkName {
    /// The name handsets are told; `None`: none.
    pub fn told(&self) -> Option<&str> {
        match self {
            LinkName::None => None,
            LinkName::Told(n) | LinkName::Routed(n) => Some(n),
        }
    }

    /// The site the door gives Voice's connections for; `None`: any.
    fn routed(&self) -> Option<String> {
        match self {
            LinkName::Routed(n) => Some(n.clone()),
            _ => None,
        }
    }
}

/// Voice's service on the site's door; dropped, it stops taking connections and Voice's
/// QUIC is no longer offered (the offer cleared only if it is still this one's).
pub struct VoiceLink {
    port: u16,
    cert_sha256: String,
    taking: tokio::task::AbortHandle,
    hub: Weak<crate::hub::Hub>,
    /// The offer it made (`Hub::set_link_offer`'s number).
    offer: u64,
    /// Held: a door made for Voice alone (tests, a host of its own) lives as long.
    _door: Arc<idn_nat::door::Door>,
}

impl VoiceLink {
    /// The door's UDP port.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// The certificate's SHA-256, `AA:BB:…`.
    pub fn cert_sha256(&self) -> String {
        self.cert_sha256.clone()
    }
}

impl Drop for VoiceLink {
    fn drop(&mut self) {
        self.taking.abort();
        if let Some(h) = self.hub.upgrade() {
            h.clear_link_offer(self.offer);
        }
    }
}

/// `host:port` for each address's host (`https://H[:P]/…`, or `H:P`), at `port`; repeats
/// left out.
pub fn addrs<'a>(port: u16, urls: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    addrs_outside(port, urls, &[])
}

/// As [`addrs`], where the door is reached from outside at `outside` (`host:port`, the
/// port as forwarded, [`crate::Host::link_addrs`]): a host named there is told as it is
/// there instead of at `port`; the rest of `outside` after, in its order. Repeats left
/// out.
pub fn addrs_outside<'a>(
    port: u16,
    urls: impl IntoIterator<Item = &'a str>,
    outside: &[String],
) -> Vec<String> {
    fn host_of(u: &str) -> &str {
        let rest = u
            .strip_prefix("https://")
            .or_else(|| u.strip_prefix("http://"))
            .unwrap_or(u);
        let authority = rest.split('/').next().unwrap_or_default();
        idn_web::split_host(authority).0
    }
    let mut out: Vec<String> = Vec::new();
    for u in urls {
        let host = host_of(u);
        if host.is_empty() {
            continue;
        }
        let mut named: Vec<String> = outside
            .iter()
            .filter(|o| host_of(o).eq_ignore_ascii_case(host))
            .cloned()
            .collect();
        if named.is_empty() {
            named.push(if host.contains(':') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            });
        }
        for a in named {
            if !out.contains(&a) {
                out.push(a);
            }
        }
    }
    for o in outside {
        if !out.contains(o) {
            out.push(o.clone());
        }
    }
    out
}

/// One frame from the server: its length, its kind, the payload. Longer than
/// [`MAX_FROM_SERVER`]: `InvalidInput`, never written.
pub(crate) fn frame(kind: u8, payload: &[u8]) -> io::Result<Vec<u8>> {
    idn_voice_audio::link::frame(kind, payload, MAX_FROM_SERVER)
}

/// A [`Voice`] that doesn't keep it running: what the listener holds, so a Site Manager
/// that holds the listener and is held by Voice (the link component: its host) makes no cycle,
/// and Voice's store is closed (its last writes made) when the Site Manager lets it go.
struct WeakVoice {
    hub: Weak<crate::hub::Hub>,
    feeds: Weak<crate::feeds::Feeds>,
    cfg: Arc<crate::VoiceConfig>,
    logins: Arc<crate::http::Logins>,
    late_cert: Arc<std::sync::OnceLock<String>>,
}

impl WeakVoice {
    fn of(v: &Voice) -> WeakVoice {
        WeakVoice {
            hub: Arc::downgrade(&v.hub),
            feeds: Arc::downgrade(&v.feeds),
            cfg: v.cfg.clone(),
            logins: v.logins.clone(),
            late_cert: v.late_cert.clone(),
        }
    }

    /// Voice, while something else still holds it.
    fn upgrade(&self) -> Option<Voice> {
        Some(Voice {
            hub: self.hub.upgrade()?,
            feeds: self.feeds.upgrade()?,
            cfg: self.cfg.clone(),
            logins: self.logins.clone(),
            late_cert: self.late_cert.clone(),
        })
    }
}

/// The next frame from a client (kind, payload); `None` at the stream's end between
/// frames. Too long or empty: `InvalidData`.
pub(crate) async fn read_frame(r: &mut quinn::RecvStream) -> io::Result<Option<(u8, Vec<u8>)>> {
    idn_voice_audio::link::read_frame(r, MAX_FRAME).await
}

impl Voice {
    /// Serves Voice over IDN's link on the site's `door` (idn-nat.md §NAT.6), ALPN
    /// `idn-voice/1`, presenting `certs` (Voice's HTTPS certificate: one pin for both),
    /// whose SHA-256 is `cert_sha256` (hex, with or without colons), the TLS server name
    /// handsets send as `name` says (on a door several sites share: the site's, which
    /// picks this Voice); connections run on `rt`. Hold what it returns: dropped, Voice
    /// leaves the door. Offered to clients while the site's `link` setting is on.
    pub fn serve_link(
        &self,
        door: &Arc<idn_nat::door::Door>,
        certs: Arc<dyn rustls::server::ResolvesServerCert>,
        cert_sha256: &str,
        name: &LinkName,
        rt: &tokio::runtime::Handle,
    ) -> io::Result<VoiceLink> {
        let pin = crate::model::cert_fingerprint_text(cert_sha256)
            .ok_or_else(|| io::Error::other("the certificate's SHA-256 isn't one"))?;
        let port = door.local_addr()?.port();
        let mut arrivals = door.add(idn_nat::door::Service {
            name: "voice",
            tls: Box::new(move || {
                Ok(idn_nat::door::ServiceTls {
                    alpns: vec![ALPN.as_bytes().to_vec()],
                    certs: certs.clone(),
                    clients: None,
                })
            }),
            // The same every time (one resolver, asked at each handshake: a certificate it
            // renews counts there), so asked once.
            site: name.routed(),
            tls_changes: Some(idn_nat::door::TlsChanges::new()),
            // One stream both ways and one more for app data (no one-way streams), bytes ahead each way, and the
            // site's idle timeout (`idle_timeout_s`: roaming handsets stay silent longer
            // than the door's own allows; the handsets keep alive at `link_keepalive_ms`).
            limits: {
                let hub = Arc::downgrade(&self.hub);
                Box::new(move || idn_nat::door::Limits {
                    bi_streams: 2,
                    uni_streams: 0,
                    receive_window: RECEIVE_WINDOW,
                    send_window: SEND_WINDOW,
                    idle_timeout: hub.upgrade().map(|h| {
                        std::time::Duration::from_secs(u64::from(h.settings().idle_timeout_s))
                    }),
                })
            },
        });
        // (Weak: the door's task must not keep Voice alive. Held strongly, the Site
        // Manager holding it is held by Voice's host: a cycle, and Voice's last writes
        // never made at exit.)
        let weak = WeakVoice::of(self);
        let rt2 = rt.clone();
        let taking = rt
            .spawn(async move {
                while let Some(a) = arrivals.recv().await {
                    // Voice let go (its Site Manager stopping): no new sessions.
                    let Some(v) = weak.upgrade() else {
                        a.conn.close(REFUSED.into(), b"Voice is stopping");
                        continue;
                    };
                    rt2.spawn(async move {
                        v.serve_link_conn(a.conn, Some(Box::new(a.counted))).await;
                        // (Voice may have been let go meanwhile: its last handle is
                        // dropped off the runtime's workers, as its store's drop waits for
                        // its writer thread.)
                        drop(tokio::task::spawn_blocking(move || drop(v)));
                    });
                }
            })
            .abort_handle();
        let offer = self
            .hub
            .set_link_offer(self.link_offer_at(Some((port, &pin)), name.told().map(str::to_owned)));
        Ok(VoiceLink {
            port,
            cert_sha256: pin,
            taking,
            hub: Arc::downgrade(&self.hub),
            offer,
            _door: door.clone(),
        })
    }

    /// Tells clients where Voice's QUIC is: a UDP port and the SHA-256 of the certificate
    /// there (hex, with or without colons); `None`: not offered. For a host whose own link
    /// listener hands `idn-voice/1` connections to [`Voice::serve_link_connection`].
    pub fn offer_link(&self, at: Option<(u16, &str)>) {
        self.hub.set_link_offer(self.link_offer_at(at, None));
    }

    fn link_offer_at(
        &self,
        at: Option<(u16, &str)>,
        server_name: Option<String>,
    ) -> Option<LinkOffer> {
        at.and_then(|(port, fp)| {
            Some(LinkOffer {
                port,
                addrs: addrs(port, self.urls().iter().map(String::as_str)),
                cert_sha256: crate::model::cert_fingerprint_text(fp)?,
                server_name,
            })
        })
    }

    /// Serves one accepted QUIC connection of ALPN `idn-voice/1`: its stream, the `auth`
    /// frame (a handset's credential, a Site Manager site token for `app:voice`, or the site
    /// program's Bearer token; with a handset's
    /// `resume` and `have`), then the session, as on the WebSocket. The host's own
    /// QUIC should bound what an unauthenticated client may send and how many such
    /// connections it holds, as the door does for [`Voice::serve_link`].
    pub async fn serve_link_connection(&self, conn: quinn::Connection) {
        self.serve_link_conn(conn, None).await
    }

    /// As [`Voice::serve_link_connection`]; `pending` (the connection counted among
    /// those not yet signed in) is let go once the client has signed in.
    async fn serve_link_conn(
        &self,
        conn: quinn::Connection,
        pending: Option<Box<dyn std::any::Any + Send>>,
    ) {
        let peer = conn.remote_address().ip().to_canonical();
        // One deadline for the stream and the auth frame (each had 10 s of its own).
        let deadline = tokio::time::Instant::now() + AUTH_WITHIN;
        let Ok(Ok((mut send, mut recv))) =
            tokio::time::timeout_at(deadline, conn.accept_bi()).await
        else {
            conn.close(DONE.into(), b"no stream");
            return;
        };
        let auth = match tokio::time::timeout_at(deadline, read_frame(&mut recv)).await {
            Ok(Ok(Some((KIND_JSON, p)))) => serde_json::from_slice::<Value>(&p).ok(),
            Ok(Err(e)) if e.kind() == io::ErrorKind::InvalidData => {
                conn.close(PROTOCOL.into(), e.to_string().as_bytes());
                return;
            }
            _ => None,
        };
        let auth = match crate::http::people::auth_message(auth) {
            Ok(a) => a,
            Err(why) => return refuse(&conn, &mut send, &why).await,
        };
        if !self.hub.settings().link {
            return refuse(
                &conn,
                &mut send,
                &Code::NotRunning.why("QUIC is off on this site: use the WebSocket"),
            )
            .await;
        }
        // Who it is as the WebSocket takes a Bearer (no cookies or guests over the link;
        // QUIC is TLS, so every credential crosses it).
        let signed = match crate::http::people::sign_in(self, &auth, true).await {
            Ok(s) => s,
            Err(why) => return refuse(&conn, &mut send, &why).await,
        };
        // Signed in: no longer counted among the connections still proving who they are.
        drop(pending);
        crate::session::run(
            self.clone(),
            (
                Reader::Link(recv, conn.clone()),
                Writer::Link(send, conn.clone()),
            ),
            signed.who,
            peer,
            signed.resume,
            signed.have,
            signed.acks,
        )
        .await;
        // (A `bye` sent: read before the close, as an error is.)
        let _ = tokio::time::timeout(LINGER, conn.closed()).await;
        conn.close(DONE.into(), b"done");
    }
}

/// App data is written to its stream in parts of this many bytes, each given its time
/// on the path before the next ([`write_paced`]).
const DATA_PART: usize = 16 << 10;

/// Session `sid`'s app data stream (§V.14): the client's second, its first frame
/// `{"t": "data_stream"}`; then `data` from it, and its answers and the pushes to it,
/// behind the first stream's commands and sound. Ended, or its frames wrong, it alone is
/// closed, app data goes on the first stream again (the pushes kept once more: what was
/// written to the one closed may be lost), and the client may open another. Runs until the
/// connection ends.
pub(crate) async fn data_streams(
    hub: Arc<Hub>,
    conn: quinn::Connection,
    sid: Sid,
    generation: u64,
    data: Arc<DataQueue>,
) {
    /// The queue's stream, for as long as it is open.
    struct Open<'a>(&'a DataQueue);
    impl Drop for Open<'_> {
        fn drop(&mut self) {
            self.0.set_stream(false);
        }
    }
    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
        let first = tokio::time::timeout(AUTH_WITHIN, read_data(&mut recv)).await;
        if !matches!(first, Ok(Some(v)) if v["t"] == "data_stream") {
            let _ = send.reset(PROTOCOL.into());
            let _ = recv.stop(PROTOCOL.into());
            continue;
        }
        let _ = send.set_priority(-1);
        data.set_stream(true);
        let _open = Open(&data);
        let taken = async {
            while let Some(v) = read_data(&mut recv).await {
                if !hub.is_current(sid, generation) {
                    return;
                }
                if v["t"] == "data" {
                    hub.data_request(sid, &v);
                } else if v["t"] == "data_ack" {
                    hub.data_acked(sid, &v);
                }
            }
        };
        let sent = async {
            loop {
                let Some(m) = data.take(true) else {
                    data.stream_ready.notified().await;
                    continue;
                };
                let Ok(f) = frame(KIND_JSON, m.text.as_bytes()) else {
                    continue;
                };
                if write_paced(&conn, &mut send, &f).await.is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            _ = taken => {}
            _ = sent => {}
        }
        hub.data_again(sid, generation);
    }
}

/// The next JSON on a data stream (`null` for what isn't any); `None` once it has ended or
/// a frame is wrong. (Longer frames than the first stream's are read: a payload too long
/// is answered so, with its request's id.)
async fn read_data(r: &mut quinn::RecvStream) -> Option<Value> {
    let max = MAX_ENCODED + 1;
    let (kind, p) = idn_voice_audio::link::read_frame(r, max).await.ok()??;
    if kind != KIND_JSON {
        return Some(Value::Null);
    }
    Some(serde_json::from_slice(&p).unwrap_or_default())
}

/// Writes `f` no faster than the path takes it: the connection's streams share one bound
/// on what is sent and not yet acknowledged, and app data filling it would hold sound up
/// whatever the streams' priorities.
async fn write_paced(
    conn: &quinn::Connection,
    send: &mut quinn::SendStream,
    f: &[u8],
) -> Result<(), quinn::WriteError> {
    for part in f.chunks(DATA_PART) {
        send.write_all(part).await?;
        let window = conn.stats().path.cwnd.max(1) as f64;
        let takes = conn.rtt().as_secs_f64() * part.len() as f64 / window;
        tokio::time::sleep(Duration::from_secs_f64(takes.min(1.0))).await;
    }
    Ok(())
}

/// An `error` frame, then the connection closed.
async fn refuse(conn: &quinn::Connection, send: &mut quinn::SendStream, why: &Refusal) {
    let e = crate::session::err("auth", why);
    let f = frame(KIND_JSON, e.to_string().as_bytes()).unwrap_or_default();
    if tokio::time::timeout(LINGER, send.write_all(&f))
        .await
        .is_ok_and(|r| r.is_ok())
    {
        let _ = send.finish();
        // The client closes once it has read it: a close from here first could lose it.
        let _ = tokio::time::timeout(LINGER, conn.closed()).await;
    }
    conn.close(REFUSED.into(), why.text.as_bytes());
}
