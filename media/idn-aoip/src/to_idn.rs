//! Network → IDN: the receive rings read behind the media clock, out as the IDN source
//! `HOST (NAME)`, each block stamped with its site time.
//!
//! The engine writes a sample stamped T at T + the flow's latency; what didn't come is
//! silence (cleared ahead, [`crate::sound::keep`]); this reads rx_margin() behind the clock.

use crate::clock::{SiteClock, idn_timestamp, rate};
use idn_aoip_device::engine::MediaClock;
use idn_common::netrings::Rings;
use idn_open_protocol::api::{AudioBlock, AudioOptions, Output, SamplePool, Samples};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// Blocks handed to IDN: about 1 ms (44, 48 or 96 samples).
pub fn block() -> u64 {
    crate::clock::ms()
}
/// How far behind the media clock the network's sound is read (3 ms).
pub fn rx_margin() -> u64 {
    3 * block()
}
/// The most it catches up block by block after a stall (50 ms); past it, on from the
/// limit (a burst of old blocks helps no receiver).
pub fn rx_catch_up() -> u64 {
    50 * block()
}

/// How long the reader sleeps while the IDN source has no receiver: it woke a thousand
/// times a second for nobody. A receiver that comes gets its first block up to this much
/// later, once.
const NOBODY: Duration = Duration::from_millis(20);

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Step {
    Resync,
    Read(u64),
}

/// The reader's step: read up to `limit` (media time) from `pos`.
pub fn plan(limit: u64, pos: Option<u64>) -> Step {
    let Some(p) = pos else { return Step::Resync };
    let ready = limit as i128 - p as i128;
    if ready.unsigned_abs() > u128::from(rx_catch_up()) {
        Step::Resync
    } else {
        Step::Read(ready.max(0) as u64 / block())
    }
}

/// The blocks a pool keeps buffers for, per channel: 32 ms of 1 ms blocks (the blocks in
/// the output's hands and those its receivers still hold).
const POOL_BLOCKS: usize = 32;

/// `blocks` blocks as (how many are sent, the samples of each): one after another, or with
/// nobody to send them to in one piece, which the source's place in the site's list, its
/// meters and the peak still need.
fn pieces(blocks: u64, nobody: bool) -> (u64, u64) {
    if nobody && blocks > 0 {
        (1, blocks * block())
    } else {
        (blocks, block())
    }
}

/// `len` samples of `rx` channels read from the receive rings at media time `at`, each into a
/// buffer of `pool`'s (it goes back to the pool when the output has sent it: no buffer is
/// made per block; shared sound buffers).
fn read_block(rings: &Rings, rx: usize, at: u64, len: u64, pool: &SamplePool) -> Vec<Samples> {
    (0..rx)
        .map(|c| {
            // (Every sample written: the read fills the whole buffer.)
            let mut v = pool.take(len as usize);
            rings.read(c, at as usize, &mut v);
            pool.share(v)
        })
        .collect()
}

/// Counters.
#[derive(Default)]
pub struct Counts {
    pub blocks: AtomicU64,
    pub skipped: AtomicU64,
    pub peak: std::sync::atomic::AtomicU32,
}

/// The latency blocks are stamped with, `was` until now, with receive flows that play at
/// `flows`: the largest there has been. (Smaller again when a flow went, the stamps jumped
/// ahead, and the sound still flowing clicked at every receiver, for a flow of its own that
/// had gone.)
fn stamped(was: u64, flows: impl Iterator<Item = u64>) -> u64 {
    flows.fold(was, u64::max)
}

/// The reading thread, until `stop`: `rx` channels, the device's `latency` (samples).
/// Blocks are stamped with the largest latency the receive flows in `flows` have played at
/// since it started (a flow plays at the larger of its transmitter's and the device's), at
/// least the device's.
#[allow(clippy::too_many_arguments)]
pub fn spawn(
    rings: &'static Rings,
    rx: usize,
    out: Arc<Output>,
    latency: u64,
    flows: Arc<std::sync::Mutex<std::collections::BTreeMap<u16, idn_aoip_device::engine::RxRun>>>,
    clock: Arc<SiteClock>,
    stop: Arc<AtomicBool>,
    counts: Arc<Counts>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("idn-aoip-in".into())
        .spawn(move || {
            idn_common::rt::audio_this_thread_from_callback();
            idn_common::rt::flush_denormals();
            let mut pos: Option<u64> = None;
            let mut stamp_latency = latency;
            let mut looked: Option<std::time::Instant> = None;
            let pool = SamplePool::new(POOL_BLOCKS * rx.max(1));
            while !stop.load(Ordering::Relaxed) {
                // The flows' latency, looked at once a second (never waited for: the
                // engine's thread holds the map while it receives).
                if looked.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
                    && let Ok(f) = flows.try_lock()
                {
                    stamp_latency = stamped(stamp_latency, f.values().map(|r| r.latency));
                    looked = Some(std::time::Instant::now());
                }
                // Until its next block is final; longer while nobody receives.
                let nobody = out.receivers() == 0;
                let wait = match (clock.now(), pos) {
                    _ if nobody => NOBODY,
                    (Some(now), Some(p)) => {
                        let due = p + block() + rx_margin();
                        Duration::from_nanos(
                            due.saturating_sub(now) * 1_000_000_000 / u64::from(rate()),
                        )
                        .clamp(Duration::from_micros(50), Duration::from_millis(2))
                    }
                    _ => Duration::from_millis(1),
                };
                std::thread::sleep(wait);
                let Some(now) = clock.now() else { continue };
                let limit = now.saturating_sub(rx_margin());
                // The first receiver came while this slept: on from the clock (what was
                // slept through would reach it late, all at once).
                if nobody && pos.is_some() && out.receivers() > 0 {
                    pos = Some(limit);
                    continue;
                }
                let blocks = match plan(limit, pos) {
                    Step::Resync => {
                        if pos.is_some() {
                            counts.skipped.fetch_add(1, Ordering::Relaxed);
                        }
                        pos = Some(limit);
                        continue;
                    }
                    Step::Read(n) => n,
                };
                let mut p = pos.unwrap_or(limit);
                let (times, len) = pieces(blocks, nobody);
                for _ in 0..times {
                    let channels = read_block(rings, rx, p, len, &pool);
                    let peak = channels
                        .iter()
                        .flat_map(|c| c.iter())
                        .fold(0.0f32, |m, x| m.max(x.abs()));
                    counts.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);
                    // Taken the flows' latency before it was due here.
                    let ts = idn_timestamp(p.saturating_sub(stamp_latency));
                    let _ = out.send_audio(
                        AudioBlock::shared(rate(), channels),
                        AudioOptions {
                            timestamp: Some(ts),
                            // Cut at the media clock, site time × rate (idn-clock.md
                            // §C.3).
                            paced_by_site: true,
                            ..Default::default()
                        },
                    );
                    counts.blocks.fetch_add(len / block(), Ordering::Relaxed);
                    p += len;
                }
                pos = Some(p);
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reader_keeps_up_and_gives_up_on_a_long_stall() {
        let limit = 10_000_000u64;
        assert_eq!(plan(limit, None), Step::Resync);
        assert_eq!(plan(limit, Some(limit - block())), Step::Read(1));
        assert_eq!(plan(limit, Some(limit - block() + 1)), Step::Read(0));
        assert_eq!(plan(limit, Some(limit + 5)), Step::Read(0));
        assert_eq!(plan(limit, Some(limit - 20 * block())), Step::Read(20));
        assert_eq!(plan(limit, Some(limit - rx_catch_up() - 1)), Step::Resync);
        assert_eq!(plan(limit, Some(limit + rx_catch_up() + 1)), Step::Resync);
    }

    /// The stamps' latency grows with a flow that plays later, and stays when it goes.
    #[test]
    fn the_stamps_latency_only_grows() {
        let mut l = 48;
        for (flows, want) in [
            (vec![], 48),
            (vec![48, 240], 240),
            (vec![48], 240),
            (vec![], 240),
            (vec![480], 480),
        ] {
            l = stamped(l, flows.into_iter());
            assert_eq!(l, want);
        }
    }

    /// With no receiver what was slept through is read in one piece, the same samples as
    /// block by block, and always within what the reader catches up.
    #[test]
    fn with_nobody_receiving_blocks_are_read_in_one_piece() {
        assert_eq!(pieces(3, false), (3, block()));
        assert_eq!(pieces(20, true), (1, 20 * block()));
        assert_eq!(pieces(0, true).0, 0);
        let slept = NOBODY.as_millis() as u64 * block();
        assert!(2 * slept <= rx_catch_up(), "a sleep and one more");
        let rings = Rings::create(1, 0, 48_000, 96).unwrap();
        let pool = SamplePool::new(POOL_BLOCKS);
        let whole = read_block(&rings, 1, 10_000, 3 * block(), &pool);
        let apart: Vec<f32> = (0..3)
            .flat_map(|k| read_block(&rings, 1, 10_000 + k * block(), block(), &pool)[0].to_vec())
            .collect();
        assert_eq!(whole[0].to_vec(), apart);
    }

    /// A block read, sent and let go: the next block is read into the same buffers, not
    /// new ones.
    #[test]
    fn blocks_are_read_into_the_pools_buffers_again() {
        let rings = Rings::create(2, 0, 48_000, 96).unwrap();
        let pool = SamplePool::new(POOL_BLOCKS * 2);
        let first = read_block(&rings, 2, 10_000, block(), &pool);
        assert_eq!(first.len(), 2);
        assert!(first.iter().all(|c| c.len() == block() as usize));
        let at: Vec<*const f32> = first.iter().map(|c| c.as_ptr()).collect();
        // Still held (the output hasn't sent it): the next block has buffers of its own.
        let held = read_block(&rings, 2, 10_000 + block(), block(), &pool);
        assert!(held.iter().all(|c| !at.contains(&c.as_ptr())));
        drop(first);
        assert_eq!(pool.spare(), 2);
        let again = read_block(&rings, 2, 10_000 + 2 * block(), block(), &pool);
        assert!(again.iter().all(|c| at.contains(&c.as_ptr())));
        // A buffer used again holds an earlier block's sound: the read writes over all of
        // it (nothing written to the rings there yet: silence).
        pool.give_back(vec![1.0; block() as usize]);
        let over = read_block(&rings, 1, 10_000 + 3 * block(), block(), &pool);
        assert!(over[0].iter().all(|&x| x == 0.0));
    }
}
