//! Live streams over the link (idn-link.md §L.9.3): an `OP_STREAM` item names a service,
//! the other side answers, and from `ST_OK` on the link stream carries raw bytes both ways
//! until either side ends it. Nothing is stored. Shared by the Node and the Site Manager:
//! opening and answering a stream, the per-link cap, and the idle end.
//!
//! Priority: each stream has a [`Class`] (realtime, normal, bulk), set by whoever opens
//! or serves it: QUIC's stream priority, or on the WebSocket the yamux session's priority
//! writer. The opener's class goes along in the item's JSON (`"class"`), so a relay and
//! the far end send their side in it too. Files (idn-link.md §L.9.2) are bulk. Either side
//! may change its own sending class mid-stream ([`LinkStream::set_class`]; a program on a
//! WebSocket bridge by a text message, [`splice_ws`]); the other side keeps its own.

use crate::transport::{Link, Recv, Send};
use crate::wire::{self, Item};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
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
    class_from(payload.get("class")?.as_str()?)
}

/// A class by its name (`realtime`, `normal`, `bulk`, as [`class_name`] gives it); `None`
/// for another word.
pub fn class_from(name: &str) -> Option<Class> {
    match name {
        "realtime" => Some(Class::Realtime),
        "normal" => Some(Class::Normal),
        "bulk" => Some(Class::Bulk),
        _ => None,
    }
}

/// A class change on a WebSocket bridged to a stream ([`splice_ws`]): the text message
/// `{"class": "realtime"|"normal"|"bulk"}`; `None` for any other text.
pub fn class_message(text: &str) -> Option<Class> {
    class_in(&serde_json::from_str::<serde_json::Value>(text).ok()?)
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
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < max).then_some(n + 1)
            })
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
    ///
    /// The stream's bytes always arrive in the order they were written, across any
    /// number of class changes: there is no need to wait for earlier bytes to be sent
    /// before changing the class. Over QUIC the class applies at once to all of the
    /// stream's unsent bytes. Over WebSocket, bytes written after a change to a higher
    /// class wait behind the stream's bytes still queued in the lower class, and the new
    /// class takes effect once those have gone (a stream that never stops writing may
    /// keep sending in the lower class); a change to a lower class takes effect at once.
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
/// reason in the text, with the code the other side gave (`code_of` reads it; one that
/// gave none: `not_found`, `not_allowed`, `outside_failed`).
pub fn refusal(service: &str, status: u8, why: &[u8]) -> io::Error {
    let (kind, otherwise) = match status {
        wire::ST_UNKNOWN => (io::ErrorKind::NotFound, Code::NotFound),
        wire::ST_REFUSED => (io::ErrorKind::PermissionDenied, Code::NotAllowed),
        _ => (io::ErrorKind::ConnectionRefused, Code::OutsideFailed),
    };
    let no = Refusal::read(why, otherwise);
    let what = match status {
        wire::ST_UNKNOWN => "no such service".to_owned(),
        wire::ST_REFUSED => format!("refused: {no}"),
        _ => no.text,
    };
    no.code.io_as(kind, format_args!("{service}: {what}"))
}

/// How an HTTP server answers for a stream that couldn't be opened or used ([`open`]): the
/// status and the code. One that says nothing of its own is the service behind the link
/// failing, or the link breaking under it, not a fault of the program that answers.
pub fn http_refusal(e: &io::Error) -> (u16, Code) {
    let status = match e.kind() {
        io::ErrorKind::NotFound => 404,
        io::ErrorKind::PermissionDenied => 403,
        io::ErrorKind::NotConnected => 503,
        io::ErrorKind::InvalidInput => 400,
        io::ErrorKind::TimedOut => 504,
        _ => 502,
    };
    let code = match idn_common::code::code_of(e) {
        Code::Internal if status == 502 => Code::OutsideFailed,
        c => c,
    };
    (status, code)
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
pub async fn refuse(mut send: Send, status: u8, why: Refusal) {
    let _ = wire::write_refusal(&mut send, status, why).await;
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
    let idle = a.idle.as_ref().map(|(d, _)| *d);
    let activity = a.activity.clone();
    copy_idle(a, other, idle, activity).await
}

/// Class changes for [`splice_classed`], in the order asked: each `(at, class)` sends
/// this side's bytes from the `at`-th on (counted from the splice's start) in `class`.
/// Shared between whoever asks and the splice.
#[derive(Debug, Clone, Default)]
pub struct ClassChanges(Arc<std::sync::Mutex<std::collections::VecDeque<(u64, Class)>>>);

impl ClassChanges {
    /// Bytes from the `at`-th on in `class`. `at` must not go back; a second change at the
    /// same byte replaces the first.
    pub fn push(&self, at: u64, class: Class) {
        let mut q = self.0.lock_ok();
        if q.back().is_some_and(|&(last, _)| last >= at) {
            q.pop_back();
        }
        q.push_back((at, class));
    }

    /// The class due by byte `written` (the last of the changes up to it), if any, and
    /// the byte of the next change after it.
    fn due(&self, written: u64) -> (Option<Class>, Option<u64>) {
        let mut q = self.0.lock_ok();
        let mut class = None;
        while let Some(&(at, c)) = q.front() {
            if at > written {
                break;
            }
            class = Some(c);
            q.pop_front();
        }
        (class, q.front().map(|&(at, _)| at))
    }
}

/// [`splice`], with this side's class changed as `changes` say, each at its exact byte:
/// the bytes before it go in the old class, from it on in the new one (the stream's order
/// kept either way, [`LinkStream::set_class`]). The other side's class is its own.
pub async fn splice_classed(
    a: &mut LinkStream,
    other: &mut (impl AsyncRead + AsyncWrite + Unpin + ?Sized),
    changes: ClassChanges,
) -> io::Result<(u64, u64)> {
    let idle = a.idle.as_ref().map(|(d, _)| *d);
    let activity = a.activity.clone();
    let mut a = Classed {
        stream: a,
        changes,
        written: 0,
    };
    copy_idle(&mut a, other, idle, activity).await
}

/// What a text message on a WebSocket bridged to a stream ([`splice_ws`]) that isn't a
/// class change is answered (the words a class that isn't one is refused with at the
/// opening).
pub const CLASS_REFUSED: &str = "class: realtime, normal or bulk";

/// The answer to a class change taken on a WebSocket bridged to a stream ([`splice_ws`]):
/// `{"class": NAME, "at": BYTES}`, the bytes of the stream sent toward the link before it
/// (those after it go in that class).
pub fn class_taken(class: Class, at: u64) -> String {
    serde_json::json!({ "class": class_name(class), "at": at }).to_string()
}

/// Bridges an upgraded WebSocket (axum) to `st` (idn-link.md §L.9.3) until either ends:
/// binary messages carry the bytes both ways; a text message `{"class": ...}`
/// ([`class_message`]) sends this side's bytes after it in that class (the far side keeps
/// its own), answered with a text message ([`class_taken`]). Any other text message is
/// answered `{"error": ...}` ([`CLASS_REFUSED`]) and otherwise ignored, the first one
/// logged. The answers go out between the binary messages, whose order is kept.
pub async fn splice_ws(
    st: &mut LinkStream,
    ws: axum::extract::ws::WebSocket,
    service: &str,
) -> io::Result<(u64, u64)> {
    let changes = ClassChanges::default();
    let asked = changes.clone();
    let service = service.to_owned();
    let mut said = false;
    let mut io =
        crate::transport::axum_bytes_answering(ws, move |at, text| match class_message(text) {
            Some(class) => {
                asked.push(at, class);
                Some(class_taken(class, at))
            }
            None => {
                if !std::mem::replace(&mut said, true) {
                    idn_open_protocol::log::log(&format!(
                        "link: stream {service}: a text message not taken (a class change is \
                         {{\"class\": \"realtime\"|\"normal\"|\"bulk\"}}); others ignored"
                    ));
                }
                Some(serde_json::json!({ "error": CLASS_REFUSED }).to_string())
            }
        });
    splice_classed(st, &mut io, changes).await
}

/// A stream written through [`splice_classed`]: a write stops at the next class change,
/// which is made before the bytes after it.
struct Classed<'a> {
    stream: &'a mut LinkStream,
    changes: ClassChanges,
    /// Bytes written so far.
    written: u64,
}

impl AsyncRead for Classed<'_> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Classed<'_> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let (class, next) = me.changes.due(me.written);
        if let Some(class) = class {
            me.stream.set_class(class);
        }
        let room = next.map_or(buf.len(), |at| {
            usize::try_from(at - me.written).unwrap_or(usize::MAX)
        });
        let r = Pin::new(&mut *me.stream).poll_write(cx, &buf[..buf.len().min(room)]);
        if let Poll::Ready(Ok(n)) = &r {
            me.written += *n as u64;
        }
        r
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.get_mut().stream).poll_shutdown(cx)
    }
}

/// Copies both ways between `a` (a link stream's bytes) and `other`, ended after `idle`
/// with no bytes either way ([`splice`]).
async fn copy_idle<A, B>(
    a: &mut A,
    other: &mut B,
    idle: Option<Duration>,
    activity: Arc<Activity>,
) -> io::Result<(u64, u64)>
where
    A: AsyncRead + AsyncWrite + Unpin + ?Sized,
    B: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    let Some(idle) = idle else {
        return tokio::io::copy_bidirectional(a, other).await;
    };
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
            wake.as_mut()
                .reset(tokio::time::Instant::now() + (idle - quiet));
            if wake.as_mut().poll(cx).is_pending() {
                return Poll::Pending;
            }
        }
    })
    .await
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

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::code::code_of;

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
    fn a_link_breaking_under_a_stream_is_a_failure_outside() {
        let plain = |k: io::ErrorKind| http_refusal(&io::Error::new(k, "why"));
        assert_eq!(plain(io::ErrorKind::BrokenPipe), (502, Code::OutsideFailed));
        assert_eq!(plain(io::ErrorKind::Other), (502, Code::OutsideFailed));
        assert_eq!(plain(io::ErrorKind::TimedOut), (504, Code::Timeout));
        assert_eq!(plain(io::ErrorKind::NotFound), (404, Code::NotFound));
        assert_eq!(plain(io::ErrorKind::PermissionDenied).0, 403);
        // One with a code of its own keeps it.
        let e = refusal("a.b", wire::ST_ERROR, br#"{"error":"why","code":"busy"}"#);
        assert_eq!(http_refusal(&e), (502, Code::Busy));
    }

    #[test]
    fn refusals_say_why() {
        assert_eq!(
            refusal("a.b", wire::ST_REFUSED, TOO_MANY.as_bytes()).kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            refusal("a.b", wire::ST_UNKNOWN, b"").kind(),
            io::ErrorKind::NotFound
        );
        let e = refusal("a.b", wire::ST_ERROR, b"connection refused");
        assert!(e.to_string().contains("connection refused"), "{e}");
        assert_eq!(code_of(&e), Code::OutsideFailed);
    }

    #[test]
    fn a_refusal_keeps_the_code_it_was_sent_with() {
        let e = refusal("a.b", wire::ST_REFUSED, &Code::TooMany.why(TOO_MANY).wire());
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(e.to_string(), "a.b: refused: too many streams");
        assert_eq!(code_of(&e), Code::TooMany);
        let e = refusal(
            "a.b",
            wire::ST_ERROR,
            &Code::Timeout.why("127.0.0.1:9: no answer").wire(),
        );
        assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused);
        assert_eq!(e.to_string(), "a.b: 127.0.0.1:9: no answer");
        assert_eq!(code_of(&e), Code::Timeout);
    }

    #[tokio::test]
    async fn an_idle_stream_ends() {
        let (a, _b) = tokio::io::duplex(64);
        let (r, w) = tokio::io::split(a);
        let mut s = LinkStream::new(
            Box::new(w),
            Box::new(r),
            Some(Duration::from_millis(50)),
            None,
        );
        let mut buf = [0u8; 8];
        let e = tokio::io::AsyncReadExt::read(&mut s, &mut buf)
            .await
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn a_half_closed_splice_still_ends_when_idle() {
        // The link's far end sends a little and half-closes; the other side never answers
        // and never closes: the copy is left waiting on the other side alone.
        let (near, mut far) = tokio::io::duplex(64);
        let (r, w) = tokio::io::split(near);
        let mut s = LinkStream::new(
            Box::new(w),
            Box::new(r),
            Some(Duration::from_millis(100)),
            None,
        );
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

    #[test]
    fn class_names_read_back() {
        for c in [Class::Realtime, Class::Normal, Class::Bulk] {
            assert_eq!(class_from(class_name(c)), Some(c));
        }
        assert_eq!(class_from("fast"), None);
        assert_eq!(class_from("Realtime"), None);
        assert_eq!(class_message(r#"{"class": "bulk"}"#), Some(Class::Bulk));
        assert_eq!(class_message(r#"{"class": "fast"}"#), None);
        assert_eq!(class_message(r#"{"class": 1}"#), None);
        assert_eq!(class_message("realtime"), None);
    }

    #[test]
    fn class_changes_come_due_at_their_byte() {
        let c = ClassChanges::default();
        c.push(0, Class::Bulk);
        c.push(5, Class::Normal);
        // A second change at the same byte replaces the first.
        c.push(5, Class::Realtime);
        assert_eq!(c.due(0), (Some(Class::Bulk), Some(5)));
        assert_eq!(c.due(4), (None, Some(5)));
        assert_eq!(c.due(9), (Some(Class::Realtime), None));
        assert_eq!(c.due(9), (None, None));
    }

    /// A sending half that notes each write's length and the class it went in.
    struct Noted {
        w: tokio::io::DuplexStream,
        class: std::sync::Mutex<Class>,
        log: Arc<std::sync::Mutex<Vec<(usize, Class)>>>,
    }

    impl AsyncWrite for Noted {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let me = self.get_mut();
            let r = Pin::new(&mut me.w).poll_write(cx, buf);
            if let Poll::Ready(Ok(n)) = &r {
                let class = *me.class.lock_ok();
                me.log.lock_ok().push((*n, class));
            }
            r
        }

        fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().w).poll_flush(cx)
        }

        fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.get_mut().w).poll_shutdown(cx)
        }
    }

    impl crate::transport::SendHalf for Noted {
        fn set_priority(&self, priority: i32) {
            *self.class.lock_ok() = Class::of_priority(priority);
        }
    }

    #[tokio::test]
    async fn a_class_change_falls_on_its_byte() {
        use tokio::io::AsyncReadExt as _;
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        // The link: what this side sends read at `far`; nothing comes the other way.
        let (w, mut far) = tokio::io::duplex(64);
        let (r, none) = tokio::io::duplex(64);
        drop(none);
        let send = Noted {
            w,
            class: std::sync::Mutex::new(Class::Normal),
            log: log.clone(),
        };
        let mut s = LinkStream::new(Box::new(send), Box::new(r), None, None);
        let (mut other, mut program) = tokio::io::duplex(64);
        let changes = ClassChanges::default();
        changes.push(3, Class::Realtime);
        program.write_all(b"abcdefgh").await.unwrap();
        program.shutdown().await.unwrap();
        let n = tokio::time::timeout(
            Duration::from_secs(5),
            splice_classed(&mut s, &mut other, changes),
        )
        .await
        .expect("the splice ended")
        .unwrap();
        assert_eq!(n, (0, 8));
        let mut got = Vec::new();
        far.read_to_end(&mut got).await.unwrap();
        assert_eq!(got, b"abcdefgh");
        let log = log.lock_ok().clone();
        let sent_in =
            |class: Class| -> usize { log.iter().filter(|e| e.1 == class).map(|e| e.0).sum() };
        assert_eq!((sent_in(Class::Normal), sent_in(Class::Realtime)), (3, 5));
        drop(program);
    }
}
