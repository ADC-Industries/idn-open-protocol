//! A stream's packets as they arrive, or handed out at the stream's own times.

use crate::ffi::{Demuxer, ReadPacket};
use idn_open_protocol::audio::pace::SiteRate;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Where packets come from: the demuxer as they arrive, or a pacer.
pub(super) enum Packets {
    Live(Demuxer),
    Paced(Pacer),
}

impl Packets {
    pub(super) fn next(&mut self, stop: &AtomicBool) -> io::Result<Option<ReadPacket>> {
        match self {
            Packets::Live(d) => d.read(),
            Packets::Paced(p) => p.next(stop),
        }
    }

    /// What the pacer's clock runs at ("site", "own"); `None` as they arrive.
    pub(super) fn paced_by(&self) -> Option<&'static str> {
        match self {
            Packets::Live(_) => None,
            Packets::Paced(p) => Some(p.clock.source_name()),
        }
    }
}

/// A stream that comes in bursts (HLS: a segment at a time) read ahead on a thread of its
/// own — up to about 30 s — and handed out at its own times, a second behind its first
/// packet, so a segment's download (which happens while the last one plays) doesn't
/// stall the pictures. Its times are kept by a clock that runs at the site clock's rate
/// while this machine's is usable, else at this machine's own ([`SiteRate`]).
pub(super) struct Pacer {
    rx: std::sync::mpsc::Receiver<io::Result<Option<ReadPacket>>>,
    tbs: [(Option<usize>, (i32, i32)); 2],
    clock: SiteRate,
    /// (the stream's time of the first packet, when it is handed out), µs and a time of
    /// `clock`.
    zero: Option<(i64, Duration)>,
    quit: Arc<AtomicBool>,
}

/// A paced stream that brings nothing for this long has stopped (an HLS address whose
/// playlist isn't renewed; its segments come up to some ten seconds apart).
const PACED_QUIET: Duration = Duration::from_secs(30);

/// The longest a pacer sleeps between looks at `stop`.
const PACE_STEP: Duration = Duration::from_millis(50);

impl Pacer {
    pub(super) fn start(
        mut demux: Demuxer,
        stop: &AtomicBool,
        tbs: [(Option<usize>, (i32, i32)); 2],
    ) -> Pacer {
        let (tx, rx) = std::sync::mpsc::sync_channel(3000);
        let quit = Arc::new(AtomicBool::new(stop.load(Ordering::Relaxed)));
        let q = quit.clone();
        let _ = std::thread::Builder::new()
            .name("idn-ingest-read".into())
            .spawn(move || {
                while !q.load(Ordering::Relaxed) {
                    let r = demux.read();
                    let end = !matches!(r, Ok(Some(_)));
                    if tx.send(r).is_err() || end {
                        break;
                    }
                }
            });
        Pacer {
            rx,
            tbs,
            clock: SiteRate::new(),
            zero: None,
            quit,
        }
    }

    fn next(&mut self, stop: &AtomicBool) -> io::Result<Option<ReadPacket>> {
        let asked = Instant::now();
        let p = loop {
            if stop.load(Ordering::Relaxed) {
                return Ok(None);
            }
            // (It said "receiving" for as long as its reader went on asking.)
            if asked.elapsed() >= PACED_QUIET {
                return Err(io::Error::other(format!(
                    "no pictures for {} s",
                    PACED_QUIET.as_secs()
                )));
            }
            match self.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(r) => break r?,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => return Ok(None),
            }
        };
        let Some(p) = p else { return Ok(None) };
        let tb = self
            .tbs
            .iter()
            .find(|(i, _)| *i == Some(p.stream))
            .map(|(_, tb)| *tb);
        if let (Some(tb), Some(t)) = (tb, p.dts.or(p.pts)) {
            let us = (t as i128 * tb.0 as i128 * 1_000_000 / tb.1.max(1) as i128) as i64;
            let now = self.clock.elapsed();
            let (t0, at0) = *self.zero.get_or_insert((us, now + Duration::from_secs(1)));
            let due = at0 + Duration::from_micros((us - t0).max(0) as u64);
            if due > now {
                // A jump forward (a new stream, a wrap): start over from here.
                if due - now > Duration::from_secs(5) {
                    self.zero = Some((us, now));
                } else {
                    // In steps, so a stop is seen (a dropped ingest waited up to 5 s, past
                    // its Drop's wait).
                    while !stop.load(Ordering::Relaxed) {
                        let left = self.clock.until(due);
                        if left.is_zero() {
                            break;
                        }
                        std::thread::sleep(left.min(PACE_STEP));
                    }
                }
            } else if now - due > Duration::from_secs(5) {
                // Far behind (the network stalled): from here again.
                self.zero = Some((us, now));
            }
        }
        Ok(Some(p))
    }
}

impl Drop for Pacer {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pacer waiting for a packet's time sees a stop within a step (it slept up to 5 s,
    /// past a dropped ingest's wait). Uses the ffmpeg program (skipped without it).
    #[test]
    fn a_waiting_pacer_sees_a_stop() {
        let dir = idn_common::testing::TempDir::new("pacer");
        let file = dir.join("a.ts");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i"])
            .args(["testsrc2=s=64x36:r=25", "-t", "2", "-c:v", "mpeg2video"])
            .arg(&file)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            idn_common::testing::skip("ffmpeg", "no ffmpeg program");
            return;
        }
        let demux = Demuxer::open(file.to_str().unwrap()).unwrap();
        let (idx, tb) = (demux.streams[0].index, demux.streams[0].time_base);
        let stop = Arc::new(AtomicBool::new(false));
        let mut pacer = Pacer::start(demux, &stop, [(Some(idx), tb), (None, (1, 1))]);
        let s = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            s.store(true, Ordering::Relaxed);
        });
        // The first packet is handed out a second after it came: the stop cuts that short.
        let t = Instant::now();
        let _ = pacer.next(&stop);
        assert!(
            t.elapsed() < Duration::from_millis(600),
            "{:?}",
            t.elapsed()
        );
    }
}
