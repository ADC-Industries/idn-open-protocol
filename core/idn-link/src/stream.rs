//! Live streams over the link (idn-link.md §L.9.3): an `OP_STREAM` item names a service,
//! the other side answers, and from `ST_OK` on the link stream carries raw bytes both ways
//! until either side ends it. Nothing is stored. Shared by the Node and the Site Manager:
//! opening and answering a stream, the per-link cap, and the idle end.
//!
//! Priority: each stream has a [`Class`] (realtime, normal, bulk), set by whoever opens
//! or serves it: QUIC's stream priority, or on the WebSocket the yamux session's priority
//! writer. The opener's class goes along in the item's JSON (`"class"`), so a relay and
//! the far end send their side in it too. Files (idn-link.md §L.9.2) are bulk.

use crate::transport::{Link, Recv, Send};
use crate::wire::{self, Item};
use std::future::Future as _;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};

/// Open streams per link at most, by default (`IDN_LINK_STREAMS`, `[streams] max`).
pub const MAX_DEFAULT: usize = 64;
/// A stream with no bytes either way this long is ended, by default
/// (`IDN_STREAM_IDLE_S`, `[streams] idle_s`).
pub const IDLE_DEFAULT: Duration = Duration::from_secs(1800);
/// How long the other side may take to answer an `OP_STREAM`.
pub const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
/// The reason a stream over the cap is refused with.
pub const TOO_MANY: &str = "too many streams";

pub use idn_open_protocol::mux::Class;

/// The class an opener asked for in its item's JSON (`"class"`: `realtime`, `normal`,
/// `bulk`), if any.
pub fn class_in(payload: &serde_json::Value) -> Option<Class> {
    match payload.get("class")?.as_str()? {
        "realtime" => Some(Class::Realtime),
        "normal" => Some(Class::Normal),
        "bulk" => Some(Class::Bulk),
        _ => None,
    }
}

/// `class` as [`class_in`] reads it.
pub fn class_name(class: Class) -> &'static str {
    match class {
        Class::Realtime => "realtime",
        Class::Normal => "normal",
        Class::Bulk => "bulk",
    }
}

/// Open streams on one link, both ways, against a cap. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct Counter(Arc<AtomicUsize>);

/// One stream counted on a [`Counter`]: uncounted when dropped.
#[derive(Debug)]
pub struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Counter {
    /// A slot if fewer than `max` streams are open; `None`: refuse ([`TOO_MANY`]).
    pub fn take(&self, max: usize) -> Option<Slot> {
        self.0
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < max).then_some(n + 1))
            .ok()
            .map(|_| Slot(self.0.clone()))
    }

    /// Streams open now.
    pub fn now(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }
}

/// When a stream last carried bytes either way, shared with [`splice`] so its idle end
/// holds however the copy is stuck (a half-closed side, a write the other end never takes).
#[derive(Debug)]
struct Activity {
    base: tokio::time::Instant,
    /// Since `base`, in milliseconds.
    last_ms: AtomicU64,
}

impl Activity {
    fn new() -> Activity {
        Activity {
            base: tokio::time::Instant::now(),
            last_ms: AtomicU64::new(0),
        }
    }

    fn touch(&self) {
        let ms = u64::try_from(self.base.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.last_ms.fetch_max(ms, Ordering::Relaxed);
    }

    /// How long since bytes last went either way.
    fn quiet(&self) -> Duration {
        self.base
            .elapsed()
            .saturating_sub(Duration::from_millis(self.last_ms.load(Ordering::Relaxed)))
    }
}

/// A live stream over the link, both ways: bytes as they come, ended after `idle` with no
/// bytes either way (a read then fails with `TimedOut`; [`splice`] ends with `TimedOut`),
/// its [`Slot`] given back when dropped.
pub struct LinkStream {
    send: Send,
    recv: Recv,
    idle: Option<(Duration, Pin<Box<tokio::time::Sleep>>)>,
    activity: Arc<Activity>,
    _slot: Option<Slot>,
}

impl std::fmt::Debug for LinkStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkStream").finish_non_exhaustive()
    }
}

impl LinkStream {
    /// A stream on the link's halves, after its answer.
    pub fn new(send: Send, recv: Recv, idle: Option<Duration>, slot: Option<Slot>) -> LinkStream {
        LinkStream {
            send,
            recv,
            idle: idle.map(|d| (d, Box::pin(tokio::time::sleep(d)))),
            activity: Arc::new(Activity::new()),
            _slot: slot,
        }
    }

    /// Sends this side's bytes in `class` from now on.
    pub fn set_class(&self, class: Class) {
        self.send.set_priority(class.priority());
    }

    fn touch(&mut self) {
        self.activity.touch();
        if let Some((d, t)) = &mut self.idle {
            t.as_mut().reset(tokio::time::Instant::now() + *d);
        }
    }
}

impl AsyncRead for LinkStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        let before = buf.filled().len();
        let r = Pin::new(&mut me.recv).poll_read(cx, buf);
        match r {
            Poll::Ready(Ok(())) => {
                if buf.filled().len() > before {
                    me.touch();
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => {
                if let Some((d, t)) = &mut me.idle
                    && t.as_mut().poll(cx).is_ready()
                {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("no bytes either way for {} s", d.as_secs()),
                    )));
                }
                Poll::Pending
            }
        }
    }
}

impl AsyncWrite for LinkStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let r = Pin::new(&mut me.send).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &r
            && *n > 0
        {
            me.touch();
        }
        r
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().send).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().send).poll_shutdown(cx)
    }
}

/// The error for a stream's refusal: `ST_UNKNOWN` → `NotFound`, `ST_REFUSED` →
/// `PermissionDenied`, `ST_ERROR` (its target unreachable) → `ConnectionRefused`; the
/// reason in the text.
pub fn refusal(service: &str, status: u8, why: &[u8]) -> io::Error {
    let why = String::from_utf8_lossy(why);
    let (kind, what) = match status {
        wire::ST_UNKNOWN => (io::ErrorKind::NotFound, "no such service".to_owned()),
        wire::ST_REFUSED => (io::ErrorKind::PermissionDenied, format!("refused: {why}")),
        _ => (io::ErrorKind::ConnectionRefused, why.into_owned()),
    };
    io::Error::new(kind, format!("{service}: {what}"))
}

/// Opens `service` on the other side of `link` (idn-link.md §L.9.3) with `payload` as the
/// item's JSON (`class` added when not normal) and this side sent in `class`: the stream
/// once answered `ST_OK`, else the refusal ([`refusal`]).
pub async fn open(
    link: &Link,
    service: &str,
    payload: &serde_json::Value,
    idle: Option<Duration>,
    slot: Option<Slot>,
    class: Class,
) -> io::Result<LinkStream> {
    open_within(link, service, payload, idle, slot, OPEN_TIMEOUT, class).await
}

/// [`open`], waiting at most `wait` for the answer (a relay waits less than its opener).
pub async fn open_within(
    link: &Link,
    service: &str,
    payload: &serde_json::Value,
    idle: Option<Duration>,
    slot: Option<Slot>,
    wait: Duration,
    class: Class,
) -> io::Result<LinkStream> {
    if !wire::valid_kind(service) {
        return Err(idn_common::err::invalid_input(
            "service: lower-case letters, digits, '.', '-', '_'; at most 128",
        ));
    }
    let mut payload = payload.clone();
    if let Some(o) = payload.as_object_mut() {
        o.remove("class");
        if class != Class::Normal {
            o.insert("class".into(), class_name(class).into());
        }
    }
    let it = Item::new(
        wire::OP_STREAM,
        service,
        serde_json::to_vec(&payload).map_err(idn_common::err::other)?,
    );
    // The whole exchange bounded: opening a stream on a stalled link waits too.
    let (s, r, st, why) = tokio::time::timeout(wait, async {
        let (mut s, mut r) = link.open().await?;
        s.set_priority(class.priority());
        wire::write_item(&mut s, &it).await?;
        let (st, why) = wire::read_answer(&mut r).await?;
        Ok::<_, io::Error>((s, r, st, why))
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("{service}: no answer")))??;
    if st != wire::ST_OK {
        return Err(refusal(service, st, &why));
    }
    Ok(LinkStream::new(s, r, idle, slot))
}

/// Answers an `OP_STREAM` with `ST_OK` and keeps the stream open, this side sent in
/// `class`: the bytes follow.
pub async fn accept(
    mut send: Send,
    recv: Recv,
    idle: Option<Duration>,
    slot: Option<Slot>,
    class: Class,
) -> io::Result<LinkStream> {
    send.set_priority(class.priority());
    send.write_all(&[wire::ST_OK, 0, 0, 0, 0]).await?;
    send.flush().await?;
    Ok(LinkStream::new(send, recv, idle, slot))
}

/// Refuses an `OP_STREAM` with `status` and why; the stream ends.
pub async fn refuse(mut send: Send, status: u8, why: &str) {
    let _ = wire::write_answer(&mut send, status, why.as_bytes()).await;
}

/// Copies bytes both ways between a link stream and `other` until both have ended (or
/// either fails, or the stream goes idle): (bytes to `other`, bytes to the link). The idle
/// end is kept here, outside the copy: a stream with no bytes either way for its idle time
/// ends (`TimedOut`) even when one side has half-closed and the other never answers, or a
/// write waits on an end that never reads.
pub async fn splice(
    a: &mut LinkStream,
    other: &mut (impl AsyncRead + AsyncWrite + Unpin + ?Sized),
) -> io::Result<(u64, u64)> {
    let Some(idle) = a.idle.as_ref().map(|(d, _)| *d) else {
        return tokio::io::copy_bidirectional(a, other).await;
    };
    let activity = a.activity.clone();
    let mut copy = std::pin::pin!(tokio::io::copy_bidirectional(a, other));
    let mut wake = Box::pin(tokio::time::sleep(idle));
    std::future::poll_fn(|cx| {
        if let Poll::Ready(r) = copy.as_mut().poll(cx) {
            return Poll::Ready(r);
        }
        loop {
            let quiet = activity.quiet();
            if quiet >= idle {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("no bytes either way for {} s", idle.as_secs()),
                )));
            }
            wake.as_mut().reset(tokio::time::Instant::now() + (idle - quiet));
            if wake.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cap_counts_open_streams() {
        let c = Counter::default();
        let a = c.take(2).unwrap();
        let _b = c.take(2).unwrap();
        assert!(c.take(2).is_none());
        assert_eq!(c.now(), 2);
        drop(a);
        assert!(c.take(2).is_some());
    }

    #[test]
    fn refusals_say_why() {
        assert_eq!(
            refusal("a.b", wire::ST_REFUSED, TOO_MANY.as_bytes()).kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(refusal("a.b", wire::ST_UNKNOWN, b"").kind(), io::ErrorKind::NotFound);
        let e = refusal("a.b", wire::ST_ERROR, b"connection refused");
        assert!(e.to_string().contains("connection refused"), "{e}");
    }

    #[tokio::test]
    async fn an_idle_stream_ends() {
        let (a, _b) = tokio::io::duplex(64);
        let (r, w) = tokio::io::split(a);
        let mut s = LinkStream::new(Box::new(w), Box::new(r), Some(Duration::from_millis(50)), None);
        let mut buf = [0u8; 8];
        let e = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn a_half_closed_splice_still_ends_when_idle() {
        // The link's far end sends a little and half-closes; the other side never answers
        // and never closes: the copy is left waiting on the other side alone.
        let (near, mut far) = tokio::io::duplex(64);
        let (r, w) = tokio::io::split(near);
        let mut s = LinkStream::new(Box::new(w), Box::new(r), Some(Duration::from_millis(100)), None);
        let (mut other, _silent) = tokio::io::duplex(64);
        far.write_all(b"hi").await.unwrap();
        far.shutdown().await.unwrap();
        let e = tokio::time::timeout(Duration::from_secs(5), splice(&mut s, &mut other))
            .await
            .expect("the splice ended")
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        drop(far);
    }
}

/// A [`LinkStream`] for code that reads and writes without a runtime (`std::io::Read`,
/// `Write`): each call waits on `runtime`. For plain threads and blocking tasks only: a
/// call on a runtime's worker thread panics, as any wait there does.
pub struct Blocking {
    stream: LinkStream,
    runtime: tokio::runtime::Handle,
    /// How long a read may wait (the stream's own idle limit ends it too).
    read_timeout: Option<Duration>,
}

impl Blocking {
    /// `stream`, read and written through `runtime` (the one it was opened on).
    pub fn new(stream: LinkStream, runtime: tokio::runtime::Handle) -> Blocking {
        Blocking {
            stream,
            runtime,
            read_timeout: None,
        }
    }

    /// How long a read may wait from now on (`None`: until the stream's idle limit).
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.read_timeout = timeout;
    }

    /// Ends this side's sending properly (what was written is on its way, the other side
    /// reads the end), waiting a moment for it.
    pub fn close(&mut self) {
        let stream = &mut self.stream;
        let _ = self.runtime.block_on(async move {
            tokio::time::timeout(Duration::from_secs(5), stream.shutdown()).await
        });
    }
}

impl io::Read for Blocking {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use tokio::io::AsyncReadExt as _;
        let (stream, wait) = (&mut self.stream, self.read_timeout);
        self.runtime.block_on(async move {
            match wait {
                Some(t) => tokio::time::timeout(t, stream.read(buf))
                    .await
                    .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into())),
                None => stream.read(buf).await,
            }
        })
    }
}

impl io::Write for Blocking {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        use tokio::io::AsyncWriteExt as _;
        let stream = &mut self.stream;
        self.runtime.block_on(stream.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        use tokio::io::AsyncWriteExt as _;
        let stream = &mut self.stream;
        self.runtime.block_on(stream.flush())
    }
}
