//! `secure/1` media over QUIC with real TLS 1.3 (spec/extensions/idn-extensions.md §E.8.4):
//! QUIC v1 (quinn, RFC 9000/9001), ALPN `IDN_v1`, mutual authentication with the site
//! certificate. The sender is the QUIC client and the receiver the server, as in
//! chapter 2. Each media stream starts with the session's 16-byte media token, then the
//! §2.3.1 stream token, then §2.3.2 framing.
//!
//! quinn is asynchronous; it runs on a small private tokio runtime, and this module
//! offers blocking/channel interfaces to the thread-based rest of the crate.

use crate::carrier::{Kind, MediaQueue, PlaceRules, Places, Taken, read_length, read_rest};
use crate::frame::Limits;
use crate::quic::server::{MediaKind, stream_token};
use crate::random::secure_random;
use crate::secure::Creds;
use crate::transport::receiver::Sink;
use idn_common::sync::LockOk as _;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// ALPN of the secure media connection (§E.8.4).
pub const MEDIA_ALPN: &[u8] = b"IDN_v1";

static SIMULATE_BLOCKED: AtomicBool = AtomicBool::new(false);

/// Makes every secure QUIC server ignore incoming connections, as if UDP were blocked.
/// For testing the inline fallback.
#[doc(hidden)]
pub fn simulate_udp_blocked(on: bool) {
    SIMULATE_BLOCKED.store(on, Ordering::Relaxed);
}

/// Secure media connections served at once, in all and from one address (as the plain
/// QUIC receiver's: one sender per session, a few more while reconnecting).
const MAX_CONNECTIONS: usize = 16;
const MAX_PER_ADDRESS: usize = 4;

/// An address is proven (a QUIC Retry answered) before it takes a place: made-up first
/// packets claiming an address hold none of its places. The sender's quinn follows the Retry
/// by itself.
const PLACES: PlaceRules = PlaceRules {
    all: MAX_CONNECTIONS,
    per_address: MAX_PER_ADDRESS,
    open_per_address: usize::MAX,
    unproven: 0,
};
/// Sound is skipped only with this much of it waiting.
const SOUND_LIMIT: u64 = 2 << 20;

/// How long a sender tries secure QUIC before falling back to encrypted inline media.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// What a receiver lets one stream have on the way to it and not yet read (its
/// flow-control window): the most of the pictures the sender's QUIC holds at a time.
const STREAM_WINDOW: u32 = 2 << 20;

/// What the sender's QUIC may hold unacknowledged, all streams together: twice a stream's
/// window, so that the pictures waiting on a slow path (one stream's window at most)
/// always leave as much room for the sound. With one window for both, the pictures filled
/// it, the sound waited behind them for room and was dropped.
const SEND_WINDOW: u64 = 2 * STREAM_WINDOW as u64;

fn runtime() -> &'static tokio::runtime::Runtime {
    crate::quic::runtime()
}

fn transport_config() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    // Media streams are long-lived and carry up to ~100 Mbit/s; a keep-alive well inside
    // the idle timeout. A stream's window is a few frames, so that a receiver behind (a
    // slow Wi-Fi link) makes the sender skip frames instead of queueing seconds of video.
    t.stream_receive_window(STREAM_WINDOW.into());
    t.receive_window((32u32 << 20).into());
    t.send_window(SEND_WINDOW);
    t.max_concurrent_uni_streams(8u32.into());
    t.max_concurrent_bidi_streams(0u32.into());
    t.keep_alive_interval(Some(Duration::from_secs(2)));
    t.max_idle_timeout(Some(Duration::from_secs(10).try_into().unwrap()));
    Arc::new(t)
}

fn server_crypto(creds: &Creds) -> io::Result<Arc<dyn quinn::crypto::ServerConfig>> {
    let mut tls = creds.server_config(MEDIA_ALPN)?;
    tls.max_early_data_size = 0;
    let crypto =
        quinn::crypto::rustls::QuicServerConfig::try_from(tls).map_err(io::Error::other)?;
    Ok(Arc::new(crypto))
}

fn server_config(creds: &Creds) -> io::Result<quinn::ServerConfig> {
    let mut c = quinn::ServerConfig::with_crypto(server_crypto(creds)?);
    c.transport_config(transport_config());
    Ok(c)
}

fn client_config(creds: &Creds) -> io::Result<quinn::ClientConfig> {
    let tls = creds.client_config(MEDIA_ALPN)?;
    let crypto =
        quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(io::Error::other)?;
    let mut c = quinn::ClientConfig::new(Arc::new(crypto));
    c.transport_config(transport_config());
    Ok(c)
}

// ---------------------------------------------------------------------------------------
// Receiver side: the QUIC server.

/// What a receiver advertises for one control session (§E.8.4).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Offer {
    pub port: u16,
    pub video_id: u32,
    pub audio_id: u32,
    pub token: [u8; 16],
}

impl std::fmt::Debug for Offer {
    /// Secrets never shown.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            port,
            video_id,
            audio_id,
            token: _,
        } = self;
        f.debug_struct("Offer")
            .field("port", port)
            .field("video_id", video_id)
            .field("audio_id", audio_id)
            .field("token", &idn_common::secret::Hidden)
            .finish()
    }
}

impl Offer {
    /// The `ndi_enabled_streams` attributes.
    pub fn attrs(&self) -> Vec<(String, String)> {
        vec![
            ("x_idn_squic_port".into(), self.port.to_string()),
            ("x_idn_squic_video_id".into(), self.video_id.to_string()),
            ("x_idn_squic_audio_id".into(), self.audio_id.to_string()),
            (
                "x_idn_media_token".into(),
                idn_common::hex::hex(&self.token),
            ),
        ]
    }

    /// Parses the attributes from a receiver's `ndi_enabled_streams`.
    pub fn parse(e: &crate::control::Element) -> Option<Self> {
        let num = |k: &str| e.attr(k).and_then(|v| v.parse::<u64>().ok());
        let token = unhex16(e.attr("x_idn_media_token")?)?;
        Some(Offer {
            port: u16::try_from(num("x_idn_squic_port")?).ok()?,
            video_id: u32::try_from(num("x_idn_squic_video_id")?).ok()?,
            audio_id: u32::try_from(num("x_idn_squic_audio_id")?).ok()?,
            token,
        })
    }
}

fn unhex16(s: &str) -> Option<[u8; 16]> {
    idn_common::hex::unhex(s)?.try_into().ok()
}

/// The receiver's secure QUIC endpoint. Kept for the life of an input; each control
/// session gets a fresh token from [`SquicServer::new_session`].
pub struct SquicServer {
    endpoint: quinn::Endpoint,
    /// The config in use: [`SquicServer::set_creds`] changes its credentials only, so its
    /// Retry token key stays for the server's life.
    config: Mutex<quinn::ServerConfig>,
    port: u16,
    ids: (u32, u32),
    token: Arc<Mutex<Tokens>>,
}

/// The current session's media token, and the last few before it (§E.8.4).
struct Tokens {
    current: [u8; 16],
    old: Vec<[u8; 16]>,
}

/// The `via` a wrong media token is reported with (to the sink, as an error): the input
/// ends the session (§E.8.4).
pub const WRONG_TOKEN: &str = "squic-wrong-token";

impl SquicServer {
    /// Binds UDP `port` (0 = any) and accepts sender connections authenticated with
    /// `creds`.
    pub fn start(creds: &Creds, port: u16, limits: Limits, sink: Sink) -> io::Result<Self> {
        let cfg = server_config(creds)?;
        // Port 0: the next free one of IDN's media range (senders connect in to it: a
        // firewall rule names the range).
        let sock = if port == 0 {
            idn_common::ports::media_udp(Ipv4Addr::UNSPECIFIED.into())?
        } else {
            std::net::UdpSocket::bind(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port))?
        };
        let endpoint = {
            let _g = runtime().enter();
            quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                Some(cfg.clone()),
                sock,
                Arc::new(quinn::TokioRuntime),
            )?
        };
        let port = endpoint.local_addr()?.port();
        let ids = (
            u32::from_le_bytes(secure_random()),
            u32::from_le_bytes(secure_random()),
        );
        let token = Arc::new(Mutex::new(Tokens {
            current: secure_random::<16>(),
            old: Vec::new(),
        }));
        let (ep, tok) = (endpoint.clone(), token.clone());
        let places: Arc<Places> = Places::new(PLACES);
        runtime().spawn(async move {
            while let Some(incoming) = ep.accept().await {
                if SIMULATE_BLOCKED.load(Ordering::Relaxed) {
                    incoming.ignore();
                    continue;
                }
                // So many at once, in all and from one address, before the handshake (a LAN
                // host flooding handshakes, or one site device opening connections without
                // end, can't fill it).
                let ip = incoming.remote_address().ip();
                let place = match places.take(ip, incoming.remote_address_validated()) {
                    Taken::Place(p) => p,
                    Taken::Prove => {
                        let _ = incoming.retry();
                        continue;
                    }
                    Taken::Full => {
                        incoming.refuse();
                        continue;
                    }
                };
                let (tok, sink) = (tok.clone(), sink.clone());
                tokio::spawn(async move {
                    let _place = place;
                    // A peer without the site certificate fails here, inside rustls.
                    let Ok(conn) = incoming.await else { return };
                    while let Ok(rs) = conn.accept_uni().await {
                        tokio::spawn(read_stream(
                            rs,
                            conn.clone(),
                            tok.clone(),
                            ids,
                            limits,
                            sink.clone(),
                        ));
                    }
                });
            }
        });
        Ok(SquicServer {
            endpoint,
            config: Mutex::new(cfg),
            port,
            ids,
            token,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Switches the credentials for new connections (the next session may use the other
    /// kind: passphrase or device certificate). The Retry token key stays: a sender that
    /// got its Retry just before still gets in (a new config made a new key, and its
    /// token no longer checked).
    pub fn set_creds(&self, creds: &Creds) -> io::Result<()> {
        let crypto = server_crypto(creds)?;
        let mut c = self.config.lock_ok();
        c.crypto = crypto;
        self.endpoint.set_server_config(Some(c.clone()));
        Ok(())
    }

    /// A new media token for a new control session; streams carrying an older token are
    /// closed from now on.
    pub fn new_session(&self) -> Offer {
        let token = secure_random::<16>();
        {
            let mut t = self.token.lock_ok();
            let prev = t.current;
            t.old.push(prev);
            if t.old.len() > 8 {
                t.old.remove(0);
            }
            t.current = token;
        }
        Offer {
            port: self.port,
            video_id: self.ids.0,
            audio_id: self.ids.1,
            token,
        }
    }
}

impl Drop for SquicServer {
    fn drop(&mut self) {
        self.endpoint.close(0u32.into(), b"closed");
    }
}

async fn read_stream(
    mut rs: quinn::RecvStream,
    conn: quinn::Connection,
    token: Arc<Mutex<Tokens>>,
    ids: (u32, u32),
    limits: Limits,
    sink: Sink,
) {
    let mut head = [0u8; 32];
    if rs.read_exact(&mut head).await.is_err() {
        return;
    }
    // The media token binds the stream to the current authenticated control session.
    let (current, stale) = {
        let t = token.lock_ok();
        // (Compared in constant time: it is a secret of the session.)
        (
            crate::trust::proto::same(&head[..16], &t.current),
            t.old
                .iter()
                .any(|o| crate::trust::proto::same(&head[..16], o)),
        )
    };
    if !current {
        let _ = rs.stop(1u32.into());
        if stale {
            // From one of this receiver's earlier sessions: just late.
            crate::log::log("secure QUIC: stream with a stale media token closed");
        } else {
            // A token this receiver never gave out, from a peer with the site's
            // credentials: possibly an attack. The connection and the session end
            // (§E.8.4).
            crate::log::log("secure QUIC: stream with a wrong media token: connection closed");
            conn.close(3u32.into(), b"wrong media token");
            sink(
                MediaKind::Video,
                WRONG_TOKEN,
                Err(crate::frame::FrameError::BadText),
            );
        }
        return;
    }
    let st: [u8; 16] = head[16..].try_into().unwrap();
    // Compared in constant time, as the session token above.
    let kind = if crate::trust::proto::same(&st, &stream_token(ids.0)) {
        MediaKind::Video
    } else if crate::trust::proto::same(&st, &stream_token(ids.1)) {
        MediaKind::Audio
    } else {
        let _ = rs.stop(1u32.into());
        return;
    };
    loop {
        // A later session's token makes this stream stale.
        let Some(len) = read_length(&mut rs).await else {
            return;
        };
        // (In constant time too, as at the start.)
        if !crate::trust::proto::same(&head[..16], &token.lock_ok().current) {
            let _ = rs.stop(1u32.into());
            return;
        }
        let Some(f) = read_rest(&mut rs, len, &limits).await else {
            return;
        };
        let bad = f.is_err();
        sink(kind, "squic", f);
        if bad {
            return;
        }
    }
}

// ---------------------------------------------------------------------------------------
// Sender side: the QUIC client.

/// Why a secure QUIC connection could not be used.
#[derive(Debug)]
pub enum ConnectError {
    /// Nothing answered in time (UDP blocked?): fall back to encrypted inline media.
    Unreachable(String),
    /// The peer answered but the connection failed (certificate, ALPN, protocol): no
    /// fallback, the session ends (§E.8.4).
    Rejected(String),
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            ConnectError::Unreachable(e) => write!(f, "secure QUIC unreachable: {e}"),
            ConnectError::Rejected(e) => write!(f, "secure QUIC rejected: {e}"),
        }
    }
}

/// An open secure media connection: queue messages with [`SquicSender::send`].
pub struct SquicSender {
    media: MediaQueue,
    conn: quinn::Connection,
}

impl SquicSender {
    /// Queues one media message (frame bytes, §2.3.2 adds the length); returns false if
    /// it was skipped. A receiver that is behind loses whole messages, never parts of one:
    /// new video is skipped once about two frames are waiting (at least 512 kB), as on
    /// the NDI QUIC path, so latency stays at a few frames; audio only far behind. Each is
    /// judged by its own backlog: audio waiting on a slow path never keeps video skipped.
    pub fn send(&self, is_video: bool, frame_bytes: Vec<u8>) -> bool {
        self.media.send(Kind::of(is_video), frame_bytes)
    }

    /// Why the connection failed, once it has.
    pub fn failed(&self) -> Option<String> {
        self.media.failed()
    }
}

impl Drop for SquicSender {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"done");
    }
}

/// Connects to a receiver's offer and opens the two media streams.
pub fn connect(
    creds: &Creds,
    ip: std::net::IpAddr,
    offer: &Offer,
    timeout: Duration,
) -> Result<SquicSender, ConnectError> {
    let cfg = client_config(creds).map_err(|e| ConnectError::Rejected(e.to_string()))?;
    let offer = *offer;
    runtime().block_on(async move {
        let mut ep = quinn::Endpoint::client(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0))
            .map_err(|e| ConnectError::Unreachable(e.to_string()))?;
        ep.set_default_client_config(cfg);
        let connecting = ep
            .connect(SocketAddr::new(ip, offer.port), "idn-site")
            .map_err(|e| ConnectError::Rejected(e.to_string()))?;
        let conn = match tokio::time::timeout(timeout, connecting).await {
            Err(_) => {
                return Err(ConnectError::Unreachable(format!(
                    "no answer from UDP {} within {timeout:?}",
                    offer.port
                )));
            }
            Ok(Err(quinn::ConnectionError::TimedOut)) => {
                return Err(ConnectError::Unreachable("timed out".into()));
            }
            Ok(Err(e)) => return Err(ConnectError::Rejected(e.to_string())),
            Ok(Ok(c)) => c,
        };
        let (media, mut pictures, mut sound) = MediaQueue::new(SOUND_LIMIT);
        let head = |id: u32| [offer.token, stream_token(id)].concat();
        media.stream(&conn, Kind::Pictures, head(offer.video_id), move |cx| {
            pictures.poll_recv(cx)
        });
        media.stream(&conn, Kind::Sound, head(offer.audio_id), move |cx| {
            sound.poll_recv(cx)
        });
        // Keep the endpoint alive as long as the connection.
        let ep2 = ep.clone();
        let c2 = conn.clone();
        tokio::spawn(async move {
            let _ = c2.closed().await;
            ep2.wait_idle().await;
        });
        Ok(SquicSender { media, conn })
    })
}

#[cfg(test)]
mod tests;
