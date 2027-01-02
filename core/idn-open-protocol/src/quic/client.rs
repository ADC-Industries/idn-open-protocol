//! QUIC client for the sender role (spec chapters 2 and 4), on quinn with the NDI stub
//! crypto (`quic/ndi_crypto.rs`): connects to a receiver and sends media messages on
//! two streams. quinn provides loss recovery, congestion control, pacing, keep-alives
//! and the idle timeout.

use super::ndi_crypto;
use super::server::{close_reason, stream_token};
use crate::carrier::{Backlog, Kind, Writer, message_len};
use bytes::Bytes;
use idn_common::sync::LockOk as _;
use std::collections::BTreeMap;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// No packet from the receiver for this long ends the connection (§4.4).
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// A PING after this long without traffic keeps a quiet connection alive.
const KEEPALIVE: Duration = Duration::from_secs(5);
/// Bytes quinn may hold unacknowledged across streams: twice what the receiver lets one
/// stream have ([`super::STREAM_WINDOW`]), as over secure QUIC. The pictures waiting on a
/// slow path (one stream's window at most: a few frames, so a receiver that is behind makes
/// the sender skip frames, see [`Client::waiting`]) then always leave as much room for the
/// sound. With one window of 2 MB for both and 8 MB for a stream, the pictures filled it
/// and the sound, whole, came seconds late in bursts.
const SEND_WINDOW: u64 = 2 * super::STREAM_WINDOW as u64;
/// Sound is skipped only with this much of it waiting.
const SOUND_LIMIT: u64 = 16 << 20;
/// How long the receiver may take to grant a media stream.
const STREAM_OPEN_TIMEOUT: Duration = Duration::from_secs(5);

fn transport() -> Arc<quinn::TransportConfig> {
    let mut t = quinn::TransportConfig::default();
    t.max_idle_timeout(Some(IDLE_TIMEOUT.try_into().unwrap()));
    t.keep_alive_interval(Some(KEEPALIVE));
    t.send_window(SEND_WINDOW);
    super::window::for_media(&mut t);
    // The receiver sends nothing on our streams and opens none.
    t.max_concurrent_bidi_streams(0u32.into());
    t.max_concurrent_uni_streams(0u32.into());
    Arc::new(t)
}

struct MediaStream {
    kind: Kind,
    tx: tokio::sync::mpsc::UnboundedSender<Bytes>,
    task: tokio::task::JoinHandle<()>,
}

/// The longest `close` waits for the receiver to have what was sent.
const CLOSE_WAIT: Duration = Duration::from_secs(10);

/// A connection to one receiver.
pub struct Client {
    endpoint: quinn::Endpoint,
    conn: quinn::Connection,
    streams: BTreeMap<u64, MediaStream>,
    /// Bytes queued with `send_message` and not yet taken by quinn.
    backlog: Arc<Backlog>,
    /// Why a stream write failed, if one did.
    failed: Arc<Mutex<Option<String>>>,
}

/// One media stream of a [`Client`], fed from another thread than the client's: a
/// receiver's sound. The stream ends once the client has let go of it
/// ([`Client::close`]) and this is dropped too.
pub(crate) struct StreamSender {
    kind: Kind,
    tx: tokio::sync::mpsc::UnboundedSender<Bytes>,
    backlog: Arc<Backlog>,
}

impl StreamSender {
    /// Queues one media message, its own buffer handed on; false if it was skipped (sound:
    /// only far behind) or the stream has ended. Never waits.
    pub(crate) fn send(&self, frame_bytes: impl Into<Bytes>) -> bool {
        let frame_bytes = frame_bytes.into();
        let len = message_len(&frame_bytes);
        if !self.backlog.takes(self.kind, len) {
            return false;
        }
        self.backlog.add(self.kind, len);
        let queued = self.tx.send(frame_bytes).is_ok();
        if !queued {
            self.backlog.done(self.kind, len);
        }
        queued
    }

    /// Bytes queued here and not yet handed to quinn.
    pub(crate) fn waiting(&self) -> u64 {
        self.backlog.waiting(self.kind)
    }
}

impl Client {
    /// Connects to `peer` and completes the stub handshake within `timeout`.
    pub fn connect(peer: SocketAddr, timeout: Duration) -> io::Result<Self> {
        let sock = UdpSocket::bind(if peer.is_ipv4() {
            "0.0.0.0:0"
        } else {
            "[::]:0"
        })?;
        // (The system's own send buffer, as over secure QUIC. With one of 8 MB, what QUIC
        // had sent waited in it behind a slow hop near this machine, where QUIC's own
        // limits no longer saw it: seconds of pictures, and the sound among them.)
        let mut ep = quinn::EndpointConfig::default();
        // The client's source connection ID is empty (§4.1).
        ep.cid_generator(|| Box::new(quinn_proto::RandomConnectionIdGenerator::new(0)));
        ep.grease_quic_bit(false);
        let endpoint = {
            let _g = super::runtime().enter();
            quinn::Endpoint::new(ep, None, sock, Arc::new(quinn::TokioRuntime))?
        };
        let mut cc = quinn::ClientConfig::new(Arc::new(ndi_crypto::ClientConfig));
        // An 8-byte original destination connection ID (§4.1).
        cc.initial_dst_cid_provider(Arc::new(|| {
            quinn_proto::ConnectionId::new(&crate::random::secure_random::<8>())
        }));
        cc.transport_config(transport());
        // The server name is the receiver's address as text (§4.3.1). (Inside the
        // runtime: this spawns the connection's driver.)
        let connecting = {
            let _g = super::runtime().enter();
            endpoint
                .connect_with(cc, peer, &peer.ip().to_string())
                .map_err(io::Error::other)?
        };
        let conn = super::runtime().block_on(async {
            match tokio::time::timeout(timeout, connecting).await {
                Ok(Ok(c)) => Ok(c),
                Ok(Err(e)) => Err(io::Error::other(close_reason(&e))),
                Err(_) => Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "QUIC handshake timed out",
                )),
            }
        })?;
        {
            let _g = super::runtime().enter();
            super::window::trace(&conn, "(plain)");
        }
        Ok(Client {
            endpoint,
            conn,
            streams: BTreeMap::new(),
            backlog: Arc::new(Backlog::new(SOUND_LIMIT)),
            failed: Arc::default(),
        })
    }

    /// Opens a media stream: stream id `4·n` (client-initiated bidirectional; open video
    /// before audio) carrying the token for `quic_id` (§2.3.1). `n` 1 is the sound's.
    pub fn open_media_stream(&mut self, n: u64, quic_id: u32) -> u64 {
        let id = 4 * n;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
        let kind = Kind::of(n != 1);
        let writer = Writer::new(kind, &self.backlog);
        let (conn, failed) = (self.conn.clone(), self.failed.clone());
        // Streams are opened here, in call order, so that video gets id 0 and audio 4. A
        // receiver that grants no streams fails the connection (see `closed`) instead of
        // blocking the caller forever.
        let opened = super::runtime()
            .block_on(async { tokio::time::timeout(STREAM_OPEN_TIMEOUT, conn.open_bi()).await });
        let task = super::runtime().spawn(async move {
            let fail = |e: String| *failed.lock_ok() = Some(e);
            let (mut send, _recv) = match opened {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => return fail(close_reason(&e)),
                Err(_) => return fail("the receiver granted no media stream".into()),
            };
            // Sound goes ahead of pictures, as on the other carriers (the order this side
            // sends in; nothing the receiver sees changes).
            let _ = send.set_priority(match kind {
                Kind::Pictures => crate::mux::priority::VIDEO,
                Kind::Sound => crate::mux::priority::AUDIO,
            });
            if let Err(e) = send.write_all(&stream_token(quic_id)).await {
                return fail(e.to_string());
            }
            if let Err(e) = writer.run(&mut send, move |cx| rx.poll_recv(cx)).await {
                return fail(e.to_string());
            }
            // Closed by `close`, the stream finished: wait for the receiver to have it all
            // (`close` bounds the whole wait; a 2 s wait per stream could cut a large
            // last frame on a loaded machine).
            let _ = send.stopped().await;
        });
        self.streams.insert(id, MediaStream { kind, tx, task });
        id
    }

    /// A second hand for media stream `stream` (as
    /// [`open_media_stream`](Self::open_media_stream) gave it), for another thread.
    pub(crate) fn sender(&self, stream: u64) -> Option<StreamSender> {
        let s = self.streams.get(&stream)?;
        Some(StreamSender {
            kind: s.kind,
            tx: s.tx.clone(),
            backlog: self.backlog.clone(),
        })
    }

    /// Queues one media message (`msg_len` prefix + frame bytes, §2.3.2) on a stream.
    pub fn send_message(&mut self, stream: u64, frame_bytes: &[u8]) {
        self.queue(stream, Bytes::copy_from_slice(frame_bytes));
    }

    /// As [`send_message`](Self::send_message), the frame's own buffer handed to quinn:
    /// no copy of a whole video frame to put its length in front.
    pub(crate) fn send_message_owned(&mut self, stream: u64, frame_bytes: Vec<u8>) {
        self.queue(stream, Bytes::from(frame_bytes));
    }

    fn queue(&mut self, stream: u64, frame: Bytes) {
        let Some(s) = self.streams.get(&stream) else {
            return;
        };
        let len = message_len(&frame);
        self.backlog.add(s.kind, len);
        if s.tx.send(frame).is_err() {
            self.backlog.done(s.kind, len);
        }
    }

    /// Bytes queued but not yet handed to quinn (which holds at most `SEND_WINDOW` more,
    /// not yet acknowledged): not a sign of delivery.
    pub fn unacked(&self) -> u64 {
        self.waiting(Kind::Pictures) + self.waiting(Kind::Sound)
    }

    /// As [`unacked`](Self::unacked), of `kind` alone: senders skip new pictures while many
    /// of the pictures' wait.
    pub(crate) fn waiting(&self, kind: Kind) -> u64 {
        self.backlog.waiting(kind)
    }

    /// Why the connection ended ("idle timeout" when the receiver went silent).
    pub fn closed(&self) -> Option<String> {
        if let Some(e) = self.conn.close_reason() {
            return Some(close_reason(&e));
        }
        self.failed.lock_ok().clone()
    }

    /// Lets time pass (quinn runs on its own threads). Kept for callers that poll.
    pub fn poll_once(&mut self) -> io::Result<()> {
        std::thread::sleep(Duration::from_millis(2));
        Ok(())
    }

    /// Sends what is queued and waits (10 s at most in all) for the receiver to have
    /// it, then closes the connection (error 0).
    pub fn close(&mut self) {
        let tasks: Vec<_> = std::mem::take(&mut self.streams)
            .into_values()
            .map(|s| s.task)
            .collect();
        super::runtime().block_on(async {
            let all = async {
                for t in tasks {
                    let _ = t.await;
                }
            };
            let _ = tokio::time::timeout(CLOSE_WAIT, all).await;
        });
        self.conn.close(0u32.into(), b"");
        let ep = self.endpoint.clone();
        super::runtime().block_on(async {
            let _ = tokio::time::timeout(Duration::from_millis(200), ep.wait_idle()).await;
        });
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.conn.close(0u32.into(), b"");
    }
}

/// Both ends of a QUIC connection over this machine's loopback, for tests of what runs on
/// one: the end that connected (only it may open streams), then the one that accepted.
#[cfg(test)]
pub(crate) async fn conn_pair() -> (quinn::Connection, quinn::Connection) {
    let endpoint = |ep, sc| {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        quinn::Endpoint::new(ep, sc, sock, Arc::new(quinn::TokioRuntime)).unwrap()
    };
    let sc = quinn::ServerConfig::with_crypto(Arc::new(ndi_crypto::ServerConfig));
    let server = endpoint(quinn::EndpointConfig::default(), Some(sc));
    let mut ep = quinn::EndpointConfig::default();
    ep.cid_generator(|| Box::new(quinn_proto::RandomConnectionIdGenerator::new(0)));
    ep.grease_quic_bit(false);
    let client = endpoint(ep, None);
    let mut cc = quinn::ClientConfig::new(Arc::new(ndi_crypto::ClientConfig));
    cc.initial_dst_cid_provider(Arc::new(|| {
        quinn_proto::ConnectionId::new(&crate::random::secure_random::<8>())
    }));
    cc.transport_config(transport());
    let connecting = client
        .connect_with(cc, server.local_addr().unwrap(), "127.0.0.1")
        .unwrap();
    let accepting = async { server.accept().await.unwrap().await.unwrap() };
    let (a, b) = tokio::join!(connecting, accepting);
    (a.unwrap(), b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_receiver_that_grants_no_stream_fails_the_connection() {
        // A receiver with the NDI profile that allows no bidirectional streams.
        let mut t = quinn::TransportConfig::default();
        t.max_concurrent_bidi_streams(0u32.into());
        let mut sc = quinn::ServerConfig::with_crypto(Arc::new(ndi_crypto::ServerConfig));
        sc.transport_config(Arc::new(t));
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let server = {
            let _g = super::super::runtime().enter();
            quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                Some(sc),
                sock,
                Arc::new(quinn::TokioRuntime),
            )
            .unwrap()
        };
        let ep = server.clone();
        super::super::runtime().spawn(async move {
            while let Some(i) = ep.accept().await {
                tokio::spawn(async move {
                    if let Ok(c) = i.await {
                        let _ = c.closed().await;
                    }
                });
            }
        });
        let mut c = Client::connect(server.local_addr().unwrap(), Duration::from_secs(5)).unwrap();
        let t0 = std::time::Instant::now();
        c.open_media_stream(0, 1);
        let end = t0 + Duration::from_secs(10);
        while c.closed().is_none() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            c.closed().as_deref(),
            Some("the receiver granted no media stream")
        );
        assert!(t0.elapsed() < Duration::from_secs(7), "{:?}", t0.elapsed());
    }

    /// On a path far too slow for the pictures, the sound still arrives whole: the pictures
    /// leave it the room it needs.
    #[test]
    fn sound_stays_whole_on_a_path_too_slow_for_the_pictures() {
        use super::super::server::{Event, MediaKind, Server};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let mut server = Server::bind(
            "127.0.0.1:0".parse().unwrap(),
            1,
            2,
            crate::frame::Limits::default(),
        )
        .unwrap();
        let port = server.local_addr().unwrap().port();
        let got: Arc<[AtomicUsize; 2]> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (g, st) = (got.clone(), stop.clone());
        let reader = std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                for e in server.poll() {
                    if let Event::Message(k, _) = e {
                        g[usize::from(k == MediaKind::Video)].fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        });
        let relay = crate::carrier::testing::slow_relay_to(port, 6_000_000);
        let relay = SocketAddr::from(([127, 0, 0, 1], relay));
        let mut c = Client::connect(relay, Duration::from_secs(5)).unwrap();
        let v = c.open_media_stream(0, 1);
        let a = c.open_media_stream(1, 2);
        let sound = c.sender(a).unwrap();
        crate::carrier::testing::sound_stays_whole(
            |is_video, m| {
                if !is_video {
                    return sound.send(m);
                }
                let goes =
                    c.waiting(Kind::Pictures) < crate::carrier::pictures_limit(m.len() as u64);
                if goes {
                    c.send_message_owned(v, m);
                }
                goes
            },
            |pictures| got[usize::from(pictures)].load(Ordering::Relaxed),
        );
        stop.store(true, Ordering::Relaxed);
        reader.join().unwrap();
    }

    /// On a path too slow for the pictures, with a deep queue, the sound is whole and in time.
    #[test]
    fn sound_is_in_time_on_a_path_too_slow_for_the_pictures() {
        use super::super::server::{Event, MediaKind, Server};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let mut server = Server::bind(
            "127.0.0.1:0".parse().unwrap(),
            1,
            2,
            crate::frame::Limits::default(),
        )
        .unwrap();
        let port = server.local_addr().unwrap().port();
        let got: Arc<[AtomicUsize; 2]> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (g, st) = (got.clone(), stop.clone());
        let reader = std::thread::spawn(move || {
            while !st.load(Ordering::Relaxed) {
                for e in server.poll() {
                    if let Event::Message(k, _) = e {
                        g[usize::from(k == MediaKind::Video)].fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        });
        let relay = crate::carrier::testing::slow_relay_holding(
            port,
            4_000_000,
            true,
            Duration::from_millis(600),
        );
        let relay = SocketAddr::from(([127, 0, 0, 1], relay));
        let mut c = Client::connect(relay, Duration::from_secs(5)).unwrap();
        let v = c.open_media_stream(0, 1);
        let a = c.open_media_stream(1, 2);
        let sound = c.sender(a).unwrap();
        let late = crate::carrier::testing::sound_lateness(
            15,
            |is_video, m| {
                if !is_video {
                    return sound.send(m);
                }
                let goes =
                    c.waiting(Kind::Pictures) < crate::carrier::pictures_limit(m.len() as u64);
                if goes {
                    c.send_message_owned(v, m);
                }
                goes
            },
            |pictures| got[usize::from(pictures)].load(Ordering::Relaxed),
        );
        crate::carrier::testing::assert_in_time("plain QUIC", 15, &late);
        stop.store(true, Ordering::Relaxed);
        reader.join().unwrap();
    }
}
