//! A link's bandwidth (idn-link.md §L.4.9): the transport's own counters made into rates
//! and loss over a sample, and the on-demand link test both sides run, a bounded burst on
//! one stream at the lowest priority, measured where it arrives.
//!
//! One way of the test is one stream the asking side (the Site Manager) opens: an
//! `OP_LINK` item of type [`TEST`] with a JSON [`Ask`] (`dir`, `bytes`, `ms`).
//! - `down`: the asking side sends at most `bytes` of filler for at most `ms` after the
//!   item and ends its side; the machine measures what arrives and answers `ST_OK` with
//!   the [`Leg`] (JSON).
//! - `up`: the machine answers `ST_OK` with no payload, its side left open, then sends at
//!   most `bytes` for at most `ms` and ends it; the asking side measures what arrives.
//!
//! A rate is the bytes after the first read over the time from that read to the last, so
//! neither the request's own trip nor the burst's start is counted.

use crate::transport::{Link, LinkStats, Recv, Send};
use crate::wire::{self, Item};
use idn_common::code::{Code, Refusal};
use serde::{Deserialize, Serialize};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The link request that runs one way of the test (op `OP_LINK`, payload an [`Ask`]).
pub const TEST: &str = "idn.link.test";

/// The most bytes one way of a test carries, whatever is asked.
pub const MAX_BYTES: u64 = 1 << 30;
/// The longest one way of a test sends, whatever is asked.
pub const MAX_TIME: Duration = Duration::from_secs(30);
/// Once its time is up, how long the receiving side still reads what is on its way.
pub const DRAIN: Duration = Duration::from_secs(3);
/// Fewer packets than this sent in a sample: too few for a loss figure.
pub const LOSS_MIN_PACKETS: u64 = 20;
/// A burst's pieces.
const CHUNK: usize = 16 << 10;
/// What the receiving side reads at a time.
const READ: usize = 64 << 10;
/// A shorter span between the first read and the last says nothing of a rate.
const MIN_SPAN: Duration = Duration::from_millis(1);
/// The test's streams: as files, sent when nothing else waits.
const PRIORITY: i32 = crate::files::PRIORITY;

/// kbit/s for `bytes` over `span`, rounded; none for an empty span.
pub fn kbps(bytes: u64, span: Duration) -> Option<u64> {
    let s = span.as_secs_f64();
    (s > 0.0).then(|| (bytes as f64 * 8.0 / 1000.0 / s).round() as u64)
}

/// The share of `sent` packets that were `lost`, %, to one decimal; none when fewer than
/// [`LOSS_MIN_PACKETS`] were sent.
pub fn loss_pct(sent: u64, lost: u64) -> Option<f64> {
    (sent >= LOSS_MIN_PACKETS)
        .then(|| (lost.min(sent) as f64 * 1000.0 / sent as f64).round() / 10.0)
}

/// A link's traffic over one sample, from the side whose counters they are.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rates {
    /// What this side sent, kbit/s.
    pub sent_kbps: Option<u64>,
    /// What this side received, kbit/s.
    pub received_kbps: Option<u64>,
    /// The share of this side's packets that were lost, % (QUIC only, enough sent).
    pub loss_pct: Option<f64>,
}

/// The rates between two readings of a link's counters taken `span` apart. A counter
/// lower in `after` than in `before` (another link's) gives none.
pub fn rates(before: &LinkStats, after: &LinkStats, span: Duration) -> Rates {
    Rates {
        sent_kbps: after
            .sent_bytes
            .checked_sub(before.sent_bytes)
            .and_then(|b| kbps(b, span)),
        received_kbps: after
            .received_bytes
            .checked_sub(before.received_bytes)
            .and_then(|b| kbps(b, span)),
        loss_pct: packets_loss(
            before.sent_packets.zip(before.lost_packets),
            after.sent_packets.zip(after.lost_packets),
        ),
    }
}

/// The loss between two readings of (packets sent, packets lost); none without both, or
/// with a counter that went back.
pub fn packets_loss(before: Option<(u64, u64)>, after: Option<(u64, u64)>) -> Option<f64> {
    let ((s0, l0), (s1, l1)) = (before?, after?);
    loss_pct(s1.checked_sub(s0)?, l1.checked_sub(l0)?)
}

/// Which way a test's burst goes, from the machine's side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dir {
    /// From the machine to the Site Manager.
    Up,
    /// From the Site Manager to the machine.
    Down,
}

/// One way of a test, as asked ([`TEST`]'s payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ask {
    /// Which way.
    pub dir: Dir,
    /// The most bytes sent.
    pub bytes: u64,
    /// The longest the sending lasts, ms.
    pub ms: u64,
}

impl Ask {
    /// Held to [`MAX_BYTES`] and [`MAX_TIME`], at least one byte and one millisecond.
    pub fn bounded(self) -> Ask {
        Ask {
            dir: self.dir,
            bytes: self.bytes.clamp(1, MAX_BYTES),
            ms: self.ms.clamp(1, MAX_TIME.as_millis() as u64),
        }
    }
}

/// One way of a test, measured where it arrived.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Leg {
    /// kbit/s; none when too little arrived to say.
    pub kbps: Option<u64>,
    /// The bytes that arrived.
    pub bytes: u64,
    /// From the first byte to the last, ms.
    pub ms: u64,
    /// What ended it: `bytes` (all that was asked arrived: the rate is at least this) or
    /// `time` (the time was up first).
    pub limited_by: String,
}

/// What arrives of one way of a test, as it arrives.
#[derive(Debug, Clone, Copy, Default)]
pub struct Meter {
    first: Option<Instant>,
    last: Option<Instant>,
    first_bytes: u64,
    /// The bytes so far.
    pub bytes: u64,
}

impl Meter {
    /// `n` bytes read at `at`.
    pub fn add(&mut self, n: usize, at: Instant) {
        if n == 0 {
            return;
        }
        if self.first.is_none() {
            self.first = Some(at);
            self.first_bytes = n as u64;
        }
        self.last = Some(at);
        self.bytes += n as u64;
    }

    /// From the first read to the last.
    pub fn span(&self) -> Duration {
        match (self.first, self.last) {
            (Some(f), Some(l)) => l.saturating_duration_since(f),
            _ => Duration::ZERO,
        }
    }

    /// The rate: the bytes after the first read over [`span`](Self::span); none over a
    /// span too short to say.
    pub fn kbps(&self) -> Option<u64> {
        let span = self.span();
        if span < MIN_SPAN {
            return None;
        }
        kbps(self.bytes - self.first_bytes, span)
    }

    /// The way measured, `cap` the bytes asked.
    pub fn leg(&self, cap: u64) -> Leg {
        Leg {
            kbps: self.kbps(),
            bytes: self.bytes,
            ms: self.span().as_millis() as u64,
            limited_by: if self.bytes >= cap { "bytes" } else { "time" }.to_owned(),
        }
    }
}

/// Sends up to `bytes` of filler within `time` on `w`; returns what was handed over.
async fn burst(w: &mut (impl AsyncWrite + Unpin), bytes: u64, time: Duration) -> io::Result<u64> {
    let chunk = vec![0x49u8; CHUNK];
    let until = tokio::time::Instant::now() + time;
    let mut sent = 0u64;
    while sent < bytes {
        let n = (bytes - sent).min(CHUNK as u64) as usize;
        match tokio::time::timeout_at(until, w.write_all(&chunk[..n])).await {
            Ok(r) => r?,
            // The time is up: what is on its way still arrives.
            Err(_) => break,
        }
        sent += n as u64;
    }
    Ok(sent)
}

/// Reads what arrives on `r` until its end, `cap` bytes, or `within`; measured.
async fn measure(r: &mut (impl AsyncRead + Unpin), cap: u64, within: Duration) -> io::Result<Leg> {
    let mut m = Meter::default();
    let mut buf = vec![0u8; READ];
    let until = tokio::time::Instant::now() + within;
    while m.bytes < cap {
        match tokio::time::timeout_at(until, r.read(&mut buf)).await {
            Err(_) | Ok(Ok(0)) => break,
            Ok(Ok(n)) => m.add(n, Instant::now()),
            Ok(Err(e)) => return Err(e),
        }
    }
    Ok(m.leg(cap))
}

/// Ends a sending side, waiting at most [`DRAIN`] (a stream behind a full window).
async fn end(w: &mut (impl AsyncWrite + Unpin)) {
    let _ = tokio::time::timeout(DRAIN, w.shutdown()).await;
}

/// How long the asking side waits for one way of a test in all.
pub fn ask_wait(ask: &Ask) -> Duration {
    Duration::from_millis(ask.bounded().ms) + DRAIN + Duration::from_secs(10)
}

/// Runs one way of the test on `link` from the asking side (the Site Manager): `down` sends
/// the burst and the machine says what arrived, `up` measures the machine's here.
pub async fn ask(link: &Link, ask: Ask) -> io::Result<Leg> {
    let ask = ask.bounded();
    tokio::time::timeout(ask_wait(&ask), async {
        let (s, r) = link.open().await?;
        ask_on(s, r, ask).await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the link test took too long"))?
}

/// [`ask`] on a stream opened already.
pub async fn ask_on(mut s: Send, mut r: Recv, ask: Ask) -> io::Result<Leg> {
    let ask = ask.bounded();
    s.set_priority(PRIORITY);
    let payload = serde_json::to_vec(&ask).map_err(io::Error::other)?;
    wire::write_item(&mut s, &Item::new(wire::OP_LINK, TEST, payload)).await?;
    let time = Duration::from_millis(ask.ms);
    match ask.dir {
        Dir::Down => {
            burst(&mut s, ask.bytes, time).await?;
            end(&mut s).await;
            let (st, p) = wire::read_answer(&mut r).await?;
            if st != wire::ST_OK {
                return Err(refused(st, &p));
            }
            serde_json::from_slice(&p).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("the machine's answer: {e}"),
                )
            })
        }
        Dir::Up => {
            end(&mut s).await;
            let (st, p) = wire::read_answer(&mut r).await?;
            if st != wire::ST_OK {
                return Err(refused(st, &p));
            }
            measure(&mut r, ask.bytes, time + DRAIN).await
        }
    }
}

/// An answer other than `ST_OK` as an error, with the code the machine gave.
fn refused(st: u8, p: &[u8]) -> io::Error {
    let no = Refusal::read(p, Code::MachineRefused);
    let (code, text) = match st {
        wire::ST_UNKNOWN => (
            Code::Unsupported,
            "the machine doesn't run link tests".to_owned(),
        ),
        _ if no.text.is_empty() => (no.code, format!("the machine refused the link test ({st})")),
        _ => (no.code, format!("the machine refused the link test: {no}")),
    };
    code.io_as(io::ErrorKind::Other, text)
}

/// The machine's side of one way of a test, its item `it` read from the stream already;
/// answered on the stream. `busy` is held while it runs: a second at once is refused.
pub async fn answer(mut s: Send, mut r: Recv, it: &Item, busy: &AtomicBool) {
    let ask = match serde_json::from_slice::<Ask>(&it.payload) {
        Ok(a) => a.bounded(),
        Err(e) => {
            let why = Code::BadRequest.why(format_args!("the link test: {e}"));
            let _ = wire::write_refusal(&mut s, wire::ST_ERROR, why).await;
            return;
        }
    };
    if busy.swap(true, Ordering::AcqRel) {
        let _ = wire::write_refusal(
            &mut s,
            wire::ST_REFUSED,
            Code::Busy.why("a link test runs already"),
        )
        .await;
        return;
    }
    struct Done<'a>(&'a AtomicBool);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }
    let _done = Done(busy);
    let time = Duration::from_millis(ask.ms);
    match ask.dir {
        Dir::Down => match measure(&mut r, ask.bytes, time + DRAIN).await {
            Ok(leg) => {
                let p = serde_json::to_vec(&leg).unwrap_or_default();
                let _ = wire::write_answer(&mut s, wire::ST_OK, &p).await;
            }
            Err(e) => {
                let _ = wire::write_refusal(&mut s, wire::ST_ERROR, e).await;
            }
        },
        Dir::Up => {
            s.set_priority(PRIORITY);
            // An answer with no payload, the stream left open for the burst.
            let mut head = vec![wire::ST_OK];
            head.extend_from_slice(&0u32.to_le_bytes());
            if s.write_all(&head).await.is_err() {
                return;
            }
            let _ = burst(&mut s, ask.bytes, time).await;
            end(&mut s).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::code::code_of;

    #[test]
    fn a_refused_test_keeps_its_code() {
        let said = |st, p: &[u8]| {
            let e = refused(st, p);
            (code_of(&e), e.to_string())
        };
        assert_eq!(
            said(wire::ST_REFUSED, &Code::Busy.why("one runs").wire()),
            (
                Code::Busy,
                "the machine refused the link test: one runs".into()
            )
        );
        // Plain text, no words, and a machine that knows no link tests.
        assert_eq!(
            said(wire::ST_ERROR, b"no"),
            (
                Code::MachineRefused,
                "the machine refused the link test: no".into()
            )
        );
        assert_eq!(
            said(wire::ST_ERROR, b"").1,
            "the machine refused the link test (1)"
        );
        assert_eq!(said(wire::ST_UNKNOWN, b"").0, Code::Unsupported);
    }

    #[test]
    fn rates_in_kilobits_per_second() {
        assert_eq!(kbps(125_000, Duration::from_secs(1)), Some(1000));
        assert_eq!(kbps(1_250_000, Duration::from_secs(10)), Some(1000));
        assert_eq!(kbps(1000, Duration::from_millis(500)), Some(16));
        assert_eq!(kbps(0, Duration::from_secs(1)), Some(0));
        assert_eq!(kbps(1000, Duration::ZERO), None, "no span, no rate");
    }

    #[test]
    fn loss_needs_enough_packets() {
        assert_eq!(loss_pct(100, 5), Some(5.0));
        assert_eq!(loss_pct(1000, 1), Some(0.1));
        assert_eq!(loss_pct(300, 1), Some(0.3));
        assert_eq!(loss_pct(40, 0), Some(0.0));
        assert_eq!(loss_pct(19, 10), None, "too few sent to say");
        assert_eq!(loss_pct(50, 80), Some(100.0), "never more than all");
    }

    #[test]
    fn rates_between_two_readings() {
        let before = LinkStats {
            sent_bytes: 1_000,
            received_bytes: 2_000,
            sent_packets: Some(100),
            lost_packets: Some(1),
        };
        let after = LinkStats {
            sent_bytes: 1_000 + 1_250_000,
            received_bytes: 2_000 + 250_000,
            sent_packets: Some(300),
            lost_packets: Some(5),
        };
        let r = rates(&before, &after, Duration::from_secs(10));
        assert_eq!(r.sent_kbps, Some(1000));
        assert_eq!(r.received_kbps, Some(200));
        assert_eq!(r.loss_pct, Some(2.0));
        // The WebSocket: bytes, no packets.
        let ws = |b: u64| LinkStats {
            sent_bytes: b,
            received_bytes: b,
            ..Default::default()
        };
        let r = rates(&ws(0), &ws(500_000), Duration::from_secs(4));
        assert_eq!((r.sent_kbps, r.loss_pct), (Some(1000), None));
        // Counters of another link (lower): nothing said.
        let r = rates(&after, &before, Duration::from_secs(10));
        assert_eq!(r, Rates::default());
        assert_eq!(packets_loss(Some((10, 0)), Some((110, 3))), Some(3.0));
        assert_eq!(packets_loss(None, Some((110, 3))), None);
    }

    #[test]
    fn a_meter_leaves_out_the_first_read() {
        let t = Instant::now();
        let mut m = Meter::default();
        assert_eq!(m.kbps(), None);
        m.add(0, t);
        assert_eq!(m.bytes, 0, "an empty read is nothing");
        // The first read arrived after the request's trip: its bytes aren't timed.
        m.add(50_000, t);
        assert_eq!(m.kbps(), None, "one read: no span");
        m.add(62_500, t + Duration::from_millis(250));
        m.add(62_500, t + Duration::from_millis(500));
        assert_eq!(m.span(), Duration::from_millis(500));
        assert_eq!(m.kbps(), Some(2000));
        let leg = m.leg(175_000);
        assert_eq!((leg.bytes, leg.ms, leg.kbps), (175_000, 500, Some(2000)));
        assert_eq!(leg.limited_by, "bytes", "all that was asked came");
        assert_eq!(m.leg(1 << 20).limited_by, "time");
    }

    #[test]
    fn an_ask_is_bounded() {
        let a = Ask {
            dir: Dir::Up,
            bytes: u64::MAX,
            ms: u64::MAX,
        }
        .bounded();
        assert_eq!((a.bytes, a.ms), (MAX_BYTES, MAX_TIME.as_millis() as u64));
        let a = Ask {
            dir: Dir::Down,
            bytes: 0,
            ms: 0,
        }
        .bounded();
        assert_eq!((a.bytes, a.ms), (1, 1));
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            r#"{"dir":"down","bytes":1,"ms":1}"#
        );
    }

    /// Two streams (one each way) between an asking side and a machine, as a link's.
    fn streams() -> ((Send, Recv), (Send, Recv)) {
        let (a, b) = tokio::io::duplex(256 << 10);
        let (c, d) = tokio::io::duplex(256 << 10);
        let asker: (Send, Recv) = (Box::new(a), Box::new(d));
        let machine: (Send, Recv) = (Box::new(c), Box::new(b));
        (asker, machine)
    }

    /// The machine's side of a stream: its item read, then answered.
    async fn machine_side(m: (Send, Recv), busy: &AtomicBool) {
        let (s, mut r) = m;
        let it = wire::read_item(&mut r).await.unwrap();
        assert_eq!((it.op, it.kind.as_str()), (wire::OP_LINK, TEST));
        answer(s, r, &it, busy).await;
    }

    #[tokio::test]
    async fn both_ways_within_the_byte_cap() {
        let busy = AtomicBool::new(false);
        for dir in [Dir::Down, Dir::Up] {
            let (asker, machine) = streams();
            let ask = Ask {
                dir,
                bytes: 1 << 20,
                ms: 10_000,
            };
            let (leg, ()) =
                tokio::join!(ask_on(asker.0, asker.1, ask), machine_side(machine, &busy));
            let leg = leg.unwrap();
            assert_eq!(leg.bytes, 1 << 20, "{dir:?}: the cap, all of it");
            assert_eq!(leg.limited_by, "bytes");
            assert!(leg.ms < 10_000, "{dir:?}: {leg:?}");
            assert!(!busy.load(Ordering::Relaxed), "free again");
        }
    }

    #[tokio::test]
    async fn the_time_limit_ends_a_burst() {
        let busy = AtomicBool::new(false);
        let (asker, (ms, mr)) = streams();
        // A machine that reads slowly: 16 KiB every 50 ms.
        let slow = async move {
            let (s, mut r) = (ms, mr);
            let it = wire::read_item(&mut r).await.unwrap();
            let (tx, rx) = tokio::io::duplex(16 << 10);
            let pump = async move {
                let mut tx = tx;
                let mut buf = vec![0u8; 16 << 10];
                loop {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    match r.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            };
            tokio::join!(pump, answer(s, Box::new(rx), &it, &busy));
        };
        let t = Instant::now();
        let ask = Ask {
            dir: Dir::Down,
            bytes: 64 << 20,
            ms: 300,
        };
        let (leg, _) = tokio::join!(ask_on(asker.0, asker.1, ask), slow);
        let leg = leg.unwrap();
        assert_eq!(leg.limited_by, "time", "{leg:?}");
        assert!(leg.bytes < 64 << 20);
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    }

    #[tokio::test]
    async fn a_second_test_at_once_is_refused() {
        let busy = AtomicBool::new(true);
        let (asker, machine) = streams();
        let ask = Ask {
            dir: Dir::Up,
            bytes: 1 << 10,
            ms: 100,
        };
        let (leg, ()) = tokio::join!(ask_on(asker.0, asker.1, ask), machine_side(machine, &busy));
        let e = leg.unwrap_err().to_string();
        assert!(e.contains("runs already"), "{e}");
        assert!(
            busy.load(Ordering::Relaxed),
            "the one running still holds it"
        );
    }
}
