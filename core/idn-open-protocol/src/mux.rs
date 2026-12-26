//! yamux over one byte stream, shared by the link's WebSocket transport (idn-link.md
//! §L.4.2) and channel/1 over TCP (§E.12.8): a task of its own drives the session, opening
//! streams is asked of it over a channel, and streams the peer opens come out of another.
//!
//! Priority: yamux has none, and a bulk stream's window of bytes queued ahead of a
//! realtime one (in the TLS, the WebSocket and the socket's send buffer) held it up for
//! hundreds of milliseconds on a slow uplink. So the session's frames are written through
//! a priority writer: each frame goes in the queue of its stream's [`Class`] (the session's
//! own frames first), the highest queue is sent first, and a socket under it keeps only a
//! little unsent ([`limit_unsent`]), so what waits, waits here where realtime goes ahead.

use idn_common::sync::LockOk as _;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt as _, TokioAsyncReadCompatExt as _};

/// How long the session's close may take (its last frames sent and flushed) before it
/// counts as ended all the same: a peer that stopped reading would hold it for ever.
pub const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);
/// Streams open at once on one session, both ways.
pub const MAX_STREAMS: usize = 512;
/// The window every stream starts with and never goes under (yamux's own).
const STREAM_CREDIT: usize = 256 << 10;
/// Bytes a session may have received and not yet read, all its streams together: each stream's
/// first window for as many as may be open (less isn't possible), and 32 MiB more, what the
/// QUIC carriers give a connection, for the windows of the streams that need larger ones (a
/// file or pictures on a long path). (Unset it was the library's 1 GiB: a peer could make a
/// server hold that much for one connection whose streams it read slowly.)
const RECEIVE_WINDOW: usize = MAX_STREAMS * STREAM_CREDIT + (32 << 20);
/// Bytes queued in the priority writer before the session waits for the socket (each
/// stream's window bounds its own share; this bounds them together).
pub const QUEUED_MAX: usize = 8 << 20;
/// Unsent bytes a socket under a session keeps at most ([`limit_unsent`]).
pub const UNSENT_MAX: u32 = 32 << 10;

/// A stream's place in the queue: realtime (media, control) before normal before bulk
/// (files). QUIC priorities map onto it: above 0 realtime, 0 normal, below 0 bulk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Class {
    /// Media, control: sent first.
    Realtime = 0,
    /// Everything else (the default).
    #[default]
    Normal = 1,
    /// Files: sent when nothing else waits.
    Bulk = 2,
}

impl Class {
    /// The class of a QUIC-style priority (higher first, 0 by default).
    pub fn of_priority(p: i32) -> Class {
        match p {
            1.. => Class::Realtime,
            0 => Class::Normal,
            _ => Class::Bulk,
        }
    }

    /// A QUIC send priority for it: realtime 10, normal 0, bulk -10.
    pub fn priority(self) -> i32 {
        match self {
            Class::Realtime => 10,
            Class::Normal => 0,
            Class::Bulk => -10,
        }
    }
}

/// The QUIC send priorities of IDN's streams, by what they carry (higher goes first; each
/// one's [`Class`] by [`Class::of_priority`]). One list, so a stream kind has one place in
/// the queue whatever carries it.
pub mod priority {
    /// Re-sent multicast messages (§E.17.6): only useful soon (realtime).
    pub const REPAIR: i32 = AUDIO + 9;
    /// A session's control stream (§E.11.5): before its media (realtime).
    pub const CONTROL: i32 = AUDIO + 1;
    /// Sound: before pictures, those on per-frame streams too (realtime). Above every
    /// per-frame priority: numbered from 2 upwards, the pictures' streams went ahead of the
    /// sound, and on a path too slow for the pictures the sound was held back behind them.
    pub const AUDIO: i32 = FRAMES_TO + 1;
    /// The highest of the per-frame video streams' priorities: after it they start again
    /// from [`FRAMES_FROM`] (a year of pictures at 30 a second).
    pub const FRAMES_TO: i32 = 1_000_000_000;
    /// The lowest of the per-frame video streams' rising priorities, newer frames higher
    /// (realtime).
    pub const FRAMES_FROM: i32 = 1;
    /// Pictures on one stream (normal).
    pub const VIDEO: i32 = 0;
    /// Files (§E.12.5): when nothing else waits (bulk).
    pub const FILES: i32 = -10;

    /// The priority of the per-frame stream after one of `p`.
    pub fn next_frame(p: i32) -> i32 {
        if (FRAMES_FROM..FRAMES_TO).contains(&p) {
            p + 1
        } else {
            FRAMES_FROM
        }
    }
}

/// Each stream's class, by yamux stream id, as its sending half set it.
type Classes = Arc<Mutex<HashMap<u32, Class>>>;

/// The stream's bytes, as tokio reads and writes them.
pub type Stream = Compat<yamux::Stream>;

/// A stream of a [`Mux`], with its class settable from either half.
pub struct MuxStream {
    /// Its bytes both ways.
    pub stream: Stream,
    /// Sets this stream's class (frames already queued keep theirs).
    pub class: ClassHandle,
}

/// Sets one stream's [`Class`]; the class is forgotten when the last handle is dropped.
#[derive(Clone)]
pub struct ClassHandle(Arc<ClassInner>);

struct ClassInner {
    id: u32,
    classes: Classes,
}

impl ClassHandle {
    /// This stream's frames from now on in class `c`. The stream's frames keep their
    /// order: after a change to a higher class, its new frames wait behind its frames
    /// still queued in the lower class, and the new class takes effect once those have
    /// gone.
    pub fn set(&self, c: Class) {
        let mut m = self.0.classes.lock_ok();
        if c == Class::Normal {
            m.remove(&self.0.id);
        } else {
            m.insert(self.0.id, c);
        }
    }
}

impl Drop for ClassInner {
    fn drop(&mut self) {
        self.classes.lock_ok().remove(&self.id);
    }
}

/// What a session's task reports: `ENDED` once it stops moving bytes (the peer gone, an
/// error, or a close), `CLOSED` once its close went out (or timed out).
const RUNNING: u8 = 0;
const ENDED: u8 = 1;
const CLOSED: u8 = 2;

/// One yamux session on its own task. Dropping it doesn't end the session; [`Mux::close`]
/// does (or the peer, or the byte stream ending).
pub struct Mux {
    open: mpsc::Sender<oneshot::Sender<io::Result<yamux::Stream>>>,
    inbound: tokio::sync::Mutex<mpsc::UnboundedReceiver<yamux::Stream>>,
    state: watch::Receiver<u8>,
    closing: AtomicBool,
    stop: Arc<tokio::sync::Notify>,
    classes: Classes,
}

fn gone() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "the connection ended")
}

impl Mux {
    /// Starts a session on `io` (the client opens odd stream ids, the server even).
    pub fn start<T>(io: T, mode: yamux::Mode) -> Mux
    where
        T: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let classes = Classes::default();
        let mut cfg = yamux::Config::default();
        // (The streams first: the window must hold each one's first.)
        cfg.set_max_num_streams(MAX_STREAMS);
        cfg.set_max_connection_receive_window(Some(RECEIVE_WINDOW));
        let io = Prio::new(io, classes.clone());
        let mut conn = yamux::Connection::new(io.compat(), cfg, mode);
        let (open, mut open_rx) = mpsc::channel::<oneshot::Sender<io::Result<yamux::Stream>>>(64);
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let (state_tx, state) = watch::channel(RUNNING);
        let stop = Arc::new(tokio::sync::Notify::new());
        let stop2 = stop.clone();
        tokio::spawn(async move {
            let mut pending: Option<oneshot::Sender<io::Result<yamux::Stream>>> = None;
            let mut stopping = std::pin::pin!(stop2.notified());
            let drive = std::future::poll_fn(|cx| {
                use std::future::Future as _;
                if stopping.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(());
                }
                // Streams asked for.
                loop {
                    if pending.is_none()
                        && let Poll::Ready(Some(tx)) = open_rx.poll_recv(cx)
                    {
                        pending = Some(tx);
                    }
                    let Some(tx) = pending.take() else { break };
                    match conn.poll_new_outbound(cx) {
                        Poll::Ready(r) => {
                            let _ = tx.send(r.map_err(io::Error::other));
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
            drive.await;
            let _ = state_tx.send(ENDED);
            let _ = tokio::time::timeout(
                CLOSE_TIMEOUT,
                std::future::poll_fn(|cx| conn.poll_close(cx)),
            )
            .await;
            let _ = state_tx.send(CLOSED);
        });
        Mux {
            open,
            inbound: tokio::sync::Mutex::new(in_rx),
            state,
            closing: AtomicBool::new(false),
            stop,
            classes,
        }
    }

    fn wrap(&self, s: yamux::Stream) -> MuxStream {
        let id = s.id().val();
        MuxStream {
            stream: s.compat(),
            class: ClassHandle(Arc::new(ClassInner {
                id,
                classes: self.classes.clone(),
            })),
        }
    }

    /// Opens a stream (of class normal until set).
    pub async fn open(&self) -> io::Result<MuxStream> {
        let (tx, rx) = oneshot::channel();
        self.open.send(tx).await.map_err(|_| gone())?;
        let s = rx.await.map_err(|_| gone())??;
        Ok(self.wrap(s))
    }

    /// The next stream the peer opened; an error once the session has ended.
    pub async fn accept(&self) -> io::Result<MuxStream> {
        let s = self.inbound.lock().await.recv().await.ok_or_else(gone)?;
        Ok(self.wrap(s))
    }

    /// Whether neither side ended it (nor a close was asked for).
    pub fn is_open(&self) -> bool {
        !self.closing.load(Ordering::Relaxed) && *self.state.borrow() == RUNNING
    }

    /// Ends the session: the peer is told once the task gets to send it.
    pub fn close(&self) {
        self.closing.store(true, Ordering::Relaxed);
        self.stop.notify_one();
    }

    /// Resolves once the session stopped moving bytes.
    pub async fn ended(&self) {
        let _ = self.state.clone().wait_for(|v| *v >= ENDED).await;
    }

    /// Resolves once the session ended and its close went out (or timed out).
    pub async fn closed(&self) {
        let _ = self.state.clone().wait_for(|v| *v == CLOSED).await;
    }
}

/// yamux's frame header: version, type, flags, stream id, length (big-endian).
const HEADER: usize = 12;
/// The frame type whose length counts the bytes after the header.
const TYPE_DATA: u8 = 0;

/// The priority writer under a session: reads pass through; writes are cut into yamux
/// frames, queued by their stream's class, and sent highest class first, a frame at a
/// time (never two frames' bytes mixed).
struct Prio<T> {
    io: T,
    classes: Classes,
    /// The frame being taken in, and how long it will be once whole.
    taking: Vec<u8>,
    want: usize,
    queues: [VecDeque<Vec<u8>>; 3],
    queued: usize,
    /// Each stream's frames waiting in the queues: how many, and the lowest class among
    /// them (its later frames wait there too, never passing them).
    waiting: HashMap<u32, (usize, usize)>,
    /// The frame being sent, and how much of it went.
    sending: Option<(Vec<u8>, usize)>,
}

/// The yamux stream id of a frame (0: the session's own).
fn stream_id(frame: &[u8]) -> u32 {
    u32::from_be_bytes([frame[4], frame[5], frame[6], frame[7]])
}

impl<T> Prio<T> {
    fn new(io: T, classes: Classes) -> Prio<T> {
        Prio {
            io,
            classes,
            taking: Vec::with_capacity(HEADER),
            want: HEADER,
            queues: Default::default(),
            queued: 0,
            waiting: HashMap::new(),
            sending: None,
        }
    }

    /// The queue a frame goes in: its stream's class, or a lower one where the stream's
    /// earlier frames still wait. yamux has no sequence numbers, so a stream's frames must
    /// go in order: a bulk stream whose class handle went (it finished writing) had its
    /// last frames and its FIN classed normal, sent ahead of its queued data, and the file
    /// arrived cut or the stream reset. Likewise for a class changed
    /// while frames wait.
    fn class_of(&mut self, frame: &[u8]) -> usize {
        let id = stream_id(frame);
        if id == 0 {
            // The session's own (ping, go-away): first.
            return Class::Realtime as usize;
        }
        let c = self.classes.lock_ok().get(&id).copied().unwrap_or_default() as usize;
        let w = self.waiting.entry(id).or_insert((0, c));
        w.0 += 1;
        w.1 = w.1.max(c);
        w.1
    }

    /// A frame left its queue: its stream has one fewer waiting.
    fn dequeued(&mut self, frame: &[u8]) {
        let id = stream_id(frame);
        if let Some(w) = self.waiting.get_mut(&id) {
            w.0 -= 1;
            if w.0 == 0 {
                self.waiting.remove(&id);
            }
        }
    }

    /// Takes in what fits of `buf` towards whole frames; how much was taken.
    fn take(&mut self, buf: &[u8]) -> usize {
        let mut used = 0;
        while used < buf.len() {
            let n = (self.want - self.taking.len()).min(buf.len() - used);
            self.taking.extend_from_slice(&buf[used..used + n]);
            used += n;
            if self.taking.len() < self.want {
                break;
            }
            if self.want == HEADER {
                let h = &self.taking;
                let body = if h[1] == TYPE_DATA {
                    u32::from_be_bytes([h[8], h[9], h[10], h[11]]) as usize
                } else {
                    0
                };
                if body > 0 {
                    self.want = HEADER + body;
                    self.taking.reserve(body);
                    continue;
                }
            }
            let frame = std::mem::replace(&mut self.taking, Vec::with_capacity(HEADER));
            self.want = HEADER;
            let c = self.class_of(&frame);
            self.queued += frame.len();
            self.queues[c].push_back(frame);
        }
        used
    }
}

impl<T: AsyncWrite + Unpin> Prio<T> {
    /// Sends queued frames, highest class first, until all went or the socket is full.
    fn drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if self.sending.is_none() {
                let Some(f) = self.queues.iter_mut().find_map(|q| q.pop_front()) else {
                    return Poll::Ready(Ok(()));
                };
                self.dequeued(&f);
                self.sending = Some((f, 0));
            }
            let (f, at) = self.sending.as_mut().expect("set above");
            match Pin::new(&mut self.io).poll_write(cx, &f[*at..]) {
                Poll::Ready(Ok(0)) => return Poll::Ready(Err(io::ErrorKind::WriteZero.into())),
                Poll::Ready(Ok(n)) => {
                    *at += n;
                    self.queued -= n;
                    if *at == f.len() {
                        self.sending = None;
                    }
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Prio<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Prio<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        // Send what's queued first (it may be of a higher class than this).
        if let Poll::Ready(Err(e)) = me.drain(cx) {
            return Poll::Ready(Err(e));
        }
        if me.queued >= QUEUED_MAX {
            // Full: the socket's waker (registered by the drain) brings the session back.
            return Poll::Pending;
        }
        let n = me.take(buf);
        if let Poll::Ready(Err(e)) = me.drain(cx) {
            return Poll::Ready(Err(e));
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        match me.drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut me.io).poll_flush(cx),
            other => other,
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        match me.drain(cx) {
            Poll::Ready(Ok(())) => Pin::new(&mut me.io).poll_shutdown(cx),
            other => other,
        }
    }
}

/// Keeps a TCP socket's unsent bytes to [`UNSENT_MAX`] (Linux, macOS: `TCP_NOTSENT_LOWAT`;
/// elsewhere nothing), so a session's queue, not the kernel's, holds what waits.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
pub fn limit_unsent(sock: &impl std::os::fd::AsRawFd) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const TCP_NOTSENT_LOWAT: libc::c_int = 25;
    #[cfg(target_os = "macos")]
    const TCP_NOTSENT_LOWAT: libc::c_int = 0x201;
    let v: libc::c_int = UNSENT_MAX as libc::c_int;
    // SAFETY: a valid descriptor, an int option of the right size.
    unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_TCP,
            TCP_NOTSENT_LOWAT,
            (&v as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// Nothing here (no such option).
#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
pub fn limit_unsent<S>(_sock: &S) {}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn frame(ty: u8, id: u32, body: &[u8]) -> Vec<u8> {
        let mut f = vec![0, ty, 0, 0];
        f.extend_from_slice(&id.to_be_bytes());
        f.extend_from_slice(&(body.len() as u32).to_be_bytes());
        f.extend_from_slice(body);
        f
    }

    #[test]
    fn frames_are_cut_whole_from_any_writes_and_queued_by_class() {
        let classes = Classes::default();
        classes.lock_ok().insert(3, Class::Bulk);
        classes.lock_ok().insert(5, Class::Realtime);
        let mut p = Prio::new(Vec::<u8>::new(), classes);
        let mut all = frame(TYPE_DATA, 3, &[7; 40]);
        all.extend(frame(1, 1, &[])); // a window update (length is not a body)
        all.extend(frame(TYPE_DATA, 5, &[9; 3]));
        all.extend(frame(2, 0, &[])); // a ping
        for chunk in all.chunks(5) {
            assert_eq!(p.take(chunk), chunk.len());
        }
        assert_eq!(p.queued, all.len());
        assert_eq!(p.queues[Class::Realtime as usize].len(), 2);
        assert_eq!(p.queues[Class::Normal as usize].len(), 1);
        assert_eq!(p.queues[Class::Bulk as usize].len(), 1);
        assert_eq!(p.queues[Class::Bulk as usize][0].len(), HEADER + 40);
    }

    /// A stream's frames go in order even when its class goes while some wait:
    /// a bulk stream's last data and FIN, classed normal once its handle was
    /// dropped, went ahead of its queued data.
    #[test]
    fn a_streams_frames_keep_their_order_when_its_class_goes() {
        let classes = Classes::default();
        classes.lock_ok().insert(3, Class::Bulk);
        let mut p = Prio::new(Vec::<u8>::new(), classes.clone());
        let (data, last, other) = (
            frame(TYPE_DATA, 3, &[1; 10]),
            frame(TYPE_DATA, 3, &[2; 5]),
            frame(TYPE_DATA, 5, &[3; 4]),
        );
        assert_eq!(p.take(&data), data.len());
        // The handle went (the stream finished writing); its last frame follows.
        classes.lock_ok().remove(&3);
        assert_eq!(p.take(&last), last.len());
        assert_eq!(p.take(&other), other.len());
        assert_eq!(p.queues[Class::Bulk as usize].len(), 2, "behind its data");
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(matches!(p.drain(&mut cx), Poll::Ready(Ok(()))));
        assert_eq!(p.io, [other, data, last].concat());
        assert!(p.waiting.is_empty());
        // Nothing of it waits now: its frames take their class again.
        p.take(&frame(1, 3, &[]));
        assert_eq!(p.queues[Class::Normal as usize].len(), 1);
    }

    /// Sound goes ahead of every picture, the per-frame streams' too, and control and
    /// repairs ahead of sound.
    #[test]
    fn sound_is_above_every_frame_stream() {
        use super::priority::*;
        const {
            assert!(VIDEO < FRAMES_FROM && FRAMES_TO < AUDIO && AUDIO < CONTROL && CONTROL < REPAIR)
        };
        assert_eq!(next_frame(FRAMES_FROM), FRAMES_FROM + 1);
        assert_eq!(next_frame(FRAMES_TO - 1), FRAMES_TO);
        // Started again at the top: never the sound's.
        assert_eq!(next_frame(FRAMES_TO), FRAMES_FROM);
        assert_eq!(next_frame(i32::MAX), FRAMES_FROM);
        for p in [FRAMES_FROM, FRAMES_TO, AUDIO, CONTROL, REPAIR] {
            assert_eq!(Class::of_priority(p), Class::Realtime);
        }
    }

    #[test]
    fn priorities_map_to_classes() {
        assert_eq!(Class::of_priority(10), Class::Realtime);
        assert_eq!(Class::of_priority(0), Class::Normal);
        assert_eq!(Class::of_priority(-10), Class::Bulk);
        for c in [Class::Realtime, Class::Normal, Class::Bulk] {
            assert_eq!(Class::of_priority(c.priority()), c);
        }
    }

    #[tokio::test]
    async fn streams_carry_bytes_both_ways() {
        let (a, b) = tokio::io::duplex(64 << 10);
        let (ca, sb) = (
            Mux::start(a, yamux::Mode::Client),
            Mux::start(b, yamux::Mode::Server),
        );
        let mut s = ca.open().await.unwrap();
        s.class.set(Class::Bulk);
        s.stream.write_all(&[1u8; 100_000]).await.unwrap();
        s.stream.flush().await.unwrap();
        let mut r = sb.accept().await.unwrap();
        let mut got = vec![0u8; 100_000];
        r.stream.read_exact(&mut got).await.unwrap();
        assert!(got.iter().all(|b| *b == 1));
        r.stream.write_all(b"ok").await.unwrap();
        r.stream.flush().await.unwrap();
        let mut two = [0u8; 2];
        s.stream.read_exact(&mut two).await.unwrap();
        assert_eq!(&two, b"ok");
        ca.close();
        tokio::time::timeout(Duration::from_secs(5), ca.closed())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), sb.ended())
            .await
            .unwrap();
    }

    /// A pipe of about 2 MB/s one way (the client's uplink), free the other.
    fn slow_pipe() -> (tokio::io::DuplexStream, tokio::io::DuplexStream) {
        let (a, mut a2) = tokio::io::duplex(8 << 10);
        let (mut b1, b) = tokio::io::duplex(8 << 10);
        tokio::spawn(async move {
            let (mut ar, mut aw) = tokio::io::split(&mut a2);
            let (mut br, mut bw) = tokio::io::split(&mut b1);
            let up = async {
                let mut buf = vec![0u8; 8 << 10];
                loop {
                    let n = ar.read(&mut buf).await.unwrap_or(0);
                    if n == 0 || bw.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(4)).await;
                }
            };
            let down = async {
                let _ = tokio::io::copy(&mut br, &mut aw).await;
            };
            tokio::join!(up, down);
        });
        (a, b)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn realtime_passes_a_bulk_upload() {
        let (a, b) = slow_pipe();
        let (ca, sb) = (
            Mux::start(a, yamux::Mode::Client),
            Mux::start(b, yamux::Mode::Server),
        );
        let mut bulk = ca.open().await.unwrap();
        bulk.class.set(Class::Bulk);
        let mut rt = ca.open().await.unwrap();
        rt.class.set(Class::Realtime);
        // The peer takes both (in the order they were opened) and reads all.
        bulk.stream.write_all(&[0u8; 1]).await.unwrap();
        bulk.stream.flush().await.unwrap();
        let mut bulk_in = sb.accept().await.unwrap();
        rt.stream.write_all(&[0u8; 8]).await.unwrap();
        rt.stream.flush().await.unwrap();
        let mut rt_in = sb.accept().await.unwrap();
        tokio::spawn(async move {
            let mut sink = vec![0u8; 64 << 10];
            while bulk_in.stream.read(&mut sink).await.unwrap_or(0) > 0 {}
        });
        let up = tokio::spawn(async move {
            let block = vec![1u8; 64 << 10];
            for _ in 0..32 {
                if bulk.stream.write_all(&block).await.is_err() {
                    break;
                }
            }
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Each ping's time to the far end, with 2 MiB of bulk queued at 2 MB/s.
        let base = tokio::time::Instant::now();
        let mut first = [0u8; 8];
        rt_in.stream.read_exact(&mut first).await.unwrap();
        let mut worst = Duration::ZERO;
        for _ in 0..20 {
            let sent = base.elapsed().as_micros() as u64;
            rt.stream.write_all(&sent.to_be_bytes()).await.unwrap();
            rt.stream.flush().await.unwrap();
            let mut got = [0u8; 8];
            rt_in.stream.read_exact(&mut got).await.unwrap();
            let took = base.elapsed() - Duration::from_micros(u64::from_be_bytes(got));
            worst = worst.max(took);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        up.abort();
        // Without classes a ping waits behind the bulk window (256 KiB: ~130 ms here).
        assert!(worst < Duration::from_millis(60), "worst {worst:?}");
    }
}
