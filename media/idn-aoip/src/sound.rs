//! The device's sound: the shared rings (R.33, `idn_common::netrings`), so a desk on this
//! machine works in them directly. The engine writes what it receives into the receive
//! rings at its play-out time and reads what it sends from the transmit rings; nothing is
//! copied in between.
//!
//! Unwritten time must be silence, not a ring-old sample: every millisecond the receive
//! rings are cleared from half a ring ahead of the clock (what is received is written
//! a few milliseconds ahead, so the clearing never meets it).

use crate::clock::SiteClock;
use idn_aoip_device::engine::{MediaClock, Sound};
use idn_common::netrings::{LEN, Rings};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The rings as the engine's sound, with each channel's loudest sample since the last
/// heartbeat (its meters, idn-aoip-device.md §4.8).
pub struct RingSound {
    pub rings: &'static Rings,
    pub tx_peaks: Vec<std::sync::atomic::AtomicU32>,
    pub rx_peaks: Vec<std::sync::atomic::AtomicU32>,
}

impl RingSound {
    pub fn new(rings: &'static Rings, rx: usize, tx: usize) -> RingSound {
        let v = |n| {
            (0..n)
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect()
        };
        RingSound {
            rings,
            tx_peaks: v(tx),
            rx_peaks: v(rx),
        }
    }

    /// The peaks since the last call as the heartbeat's level bytes: TX, then RX.
    pub fn take_levels(&self) -> (Vec<u8>, Vec<u8>) {
        let take = |v: &[std::sync::atomic::AtomicU32]| {
            v.iter()
                .map(|p| {
                    idn_aoip_device::settings::level_byte(f32::from_bits(
                        p.swap(0, Ordering::Relaxed),
                    ))
                })
                .collect()
        };
        (take(&self.tx_peaks), take(&self.rx_peaks))
    }
}

/// A raw peak (a left-justified magnitude) into `slot` as a float's bits.
fn peak_raw(slot: Option<&std::sync::atomic::AtomicU32>, most: u32) {
    if let Some(p) = slot {
        let v = (f64::from(most) / 2_147_483_648.0) as f32;
        p.fetch_max(v.to_bits(), Ordering::Relaxed);
    }
}

fn peak(slot: Option<&std::sync::atomic::AtomicU32>, samples: &[f32]) {
    if let Some(p) = slot {
        let m = samples.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        p.fetch_max(m.to_bits(), Ordering::Relaxed);
    }
}

impl Sound for RingSound {
    fn read(&self, tx_channel: usize, at: u64, out: &mut [f32]) {
        match tx_channel
            .checked_sub(1)
            .and_then(|c| self.rings.ring(false, c))
        {
            Some(r) => {
                for (i, o) in out.iter_mut().enumerate() {
                    *o = r[(at as usize).wrapping_add(i) & (LEN - 1)].load(Ordering::Relaxed)
                        as f32
                        / 2_147_483_648.0;
                }
            }
            None => out.fill(0.0),
        }
        peak(
            tx_channel.checked_sub(1).and_then(|c| self.tx_peaks.get(c)),
            out,
        );
    }

    fn read_raw(&self, tx_channel: usize, at: u64, out: &mut [i32]) {
        match tx_channel
            .checked_sub(1)
            .and_then(|c| self.rings.ring(false, c))
        {
            Some(r) => {
                let mut most = 0u32;
                for (i, o) in out.iter_mut().enumerate() {
                    *o = r[(at as usize).wrapping_add(i) & (LEN - 1)].load(Ordering::Relaxed);
                    most = most.max(o.unsigned_abs());
                }
                peak_raw(
                    tx_channel.checked_sub(1).and_then(|c| self.tx_peaks.get(c)),
                    most,
                );
            }
            None => out.fill(0),
        }
    }

    fn write_raw(&self, rx_channel: usize, at: u64, samples: &[i32]) {
        if let Some(r) = rx_channel
            .checked_sub(1)
            .and_then(|c| self.rings.ring(true, c))
        {
            let mut most = 0u32;
            for (i, &x) in samples.iter().enumerate() {
                r[(at as usize).wrapping_add(i) & (LEN - 1)].store(x, Ordering::Relaxed);
                most = most.max(x.unsigned_abs());
            }
            peak_raw(
                rx_channel.checked_sub(1).and_then(|c| self.rx_peaks.get(c)),
                most,
            );
        }
    }

    fn write_slot(
        &self,
        rx_channel: usize,
        at: u64,
        audio: &[u8],
        channels: usize,
        bytes: usize,
        slot: usize,
    ) {
        let stride = channels * bytes;
        let Some(r) = rx_channel
            .checked_sub(1)
            .and_then(|c| self.rings.ring(true, c))
        else {
            return;
        };
        if stride == 0 || slot >= channels || !(2..=4).contains(&bytes) {
            return;
        }
        let mut most = 0u32;
        let o = slot * bytes;
        let at = at as usize;
        // Each width with fixed-size reads (a variable-length copy a sample cost more
        // than the buffer it saved).
        let mut put = |i: usize, x: i32| {
            r[at.wrapping_add(i) & (LEN - 1)].store(x, Ordering::Relaxed);
            most = most.max(x.unsigned_abs());
        };
        match bytes {
            3 => {
                for (i, f) in audio.chunks_exact(stride).enumerate() {
                    put(i, i32::from_be_bytes([f[o], f[o + 1], f[o + 2], 0]));
                }
            }
            2 => {
                for (i, f) in audio.chunks_exact(stride).enumerate() {
                    put(i, i32::from_be_bytes([f[o], f[o + 1], 0, 0]));
                }
            }
            _ => {
                for (i, f) in audio.chunks_exact(stride).enumerate() {
                    put(i, i32::from_be_bytes([f[o], f[o + 1], f[o + 2], f[o + 3]]));
                }
            }
        }
        peak_raw(
            rx_channel.checked_sub(1).and_then(|c| self.rx_peaks.get(c)),
            most,
        );
    }

    fn write(&self, rx_channel: usize, at: u64, samples: &[f32]) {
        peak(
            rx_channel.checked_sub(1).and_then(|c| self.rx_peaks.get(c)),
            samples,
        );
        if let Some(r) = rx_channel
            .checked_sub(1)
            .and_then(|c| self.rings.ring(true, c))
        {
            for (i, &x) in samples.iter().enumerate() {
                r[(at as usize).wrapping_add(i) & (LEN - 1)]
                    .store(idn_common::netrings::to_sample(x), Ordering::Relaxed);
            }
        }
    }
}

/// What is cleared at the media time `now` when it was last cleared up to `cleared`: from
/// and up to (not with it).
fn to_clear(cleared: Option<usize>, now: usize, rate: u32) -> (usize, usize) {
    let ahead = now.wrapping_add(LEN / 2);
    let from = match cleared {
        Some(c) if ahead.wrapping_sub(c) < LEN / 2 => c,
        // The first time: the last block.
        None => ahead.wrapping_sub(rate as usize / 1000),
        // A step back, or forward half a ring or more (a stall, a clock step):
        // everything the reader can still reach, from 100 ms behind the new time (a
        // step back replayed the last second; only one block was cleared). A packet
        // written in the last millisecond may go with it. (Up to half a ring forward,
        // what was cleared last still lies ahead of the new time: clearing it all from
        // a quarter ring on took the sound just received too.)
        Some(_) => now.wrapping_sub(rate as usize / 10),
    };
    (from, ahead)
}

/// Clears the receive rings ahead of the clock and beats the device's beat (a desk
/// watches it), every millisecond, until `stop`.
pub fn keep(
    rings: &'static Rings,
    rx: usize,
    clock: Arc<SiteClock>,
    stop: Arc<AtomicBool>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("idn-aoip-rings".into())
        .spawn(move || {
            let mut cleared: Option<usize> = None;
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
                rings.beat_device();
                let Some(now) = clock.now() else { continue };
                let (from, ahead) = to_clear(cleared, now as usize, crate::clock::rate());
                let n = ahead.wrapping_sub(from);
                for c in 0..rx {
                    if let Some(r) = rings.ring(true, c) {
                        for i in 0..n {
                            r[from.wrapping_add(i) & (LEN - 1)].store(0, Ordering::Relaxed);
                        }
                    }
                }
                cleared = Some(ahead);
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A device's sound over rings of its own: 3 channels in, 2 out.
    fn sound() -> RingSound {
        let rings = Rings::create(3, 2, 48_000, 96).unwrap();
        RingSound::new(Box::leak(Box::new(rings)), 3, 2)
    }

    /// `n` samples of a ring from `at` on.
    fn ring(s: &RingSound, rx: bool, c: usize, at: usize, n: usize) -> Vec<i32> {
        let r = s.rings.ring(rx, c).unwrap();
        (0..n)
            .map(|i| r[at.wrapping_add(i) & (LEN - 1)].load(Ordering::Relaxed))
            .collect()
    }

    /// Two frames of three channels in each width, each sample's bytes told apart.
    fn packet(bytes: usize) -> Vec<u8> {
        let frames = [[0x11, 0x21, 0x31], [0x12, 0x22, 0x32]];
        let mut p = Vec::new();
        for first in frames.concat() {
            p.extend_from_slice(&[first, 0xA2, 0xA3, 0xA4][..bytes]);
        }
        p
    }

    /// Each slot of a packet lands in its receive channel at its time, over the ring's end
    /// too, with the samples' top bytes in place; nothing else is written.
    #[test]
    fn a_packets_slot_into_its_ring() {
        for (bytes, low) in [(2, 0x00A2_0000), (3, 0x00A2_A300), (4, 0x00A2_A3A4)] {
            // One frame before the ring's end, one after it, many times round.
            for at in [100, 7 * LEN - 1] {
                let s = sound();
                // Slot 1 to channel 3, slot 2 to channel 1.
                s.write_slot(3, at as u64, &packet(bytes), 3, bytes, 1);
                s.write_slot(1, at as u64, &packet(bytes), 3, bytes, 2);
                let want = |a: i32, b: i32| [0, (a << 24) | low, (b << 24) | low, 0];
                assert_eq!(
                    ring(&s, true, 2, at - 1, 4),
                    want(0x21, 0x22),
                    "{bytes} {at}"
                );
                assert_eq!(
                    ring(&s, true, 0, at - 1, 4),
                    want(0x31, 0x32),
                    "{bytes} {at}"
                );
                assert_eq!(ring(&s, true, 1, at - 1, 4), [0; 4]);
            }
        }
    }

    /// A slot or channel that isn't there, or a width no flow has, writes nothing; a frame
    /// cut short is left out.
    #[test]
    fn what_is_not_a_slot_writes_nothing() {
        let s = sound();
        for (channel, channels, bytes, slot) in [
            (0, 3, 3, 0),
            (4, 3, 3, 0),
            (1, 3, 3, 3),
            (1, 0, 3, 0),
            (1, 3, 1, 0),
            (1, 3, 5, 0),
        ] {
            s.write_slot(channel, 100, &packet(3), channels, bytes, slot);
        }
        for c in 0..3 {
            assert_eq!(ring(&s, true, c, 100, 6), [0; 6]);
        }
        s.write_slot(1, 100, &packet(3)[..17], 3, 3, 0);
        assert_eq!(ring(&s, true, 0, 100, 2), [0x11A2_A300, 0]);
    }

    /// A negative sample keeps its sign, and each channel's loudest one is its meter.
    #[test]
    fn a_slots_sign_and_level() {
        let s = sound();
        // −0.5 and 0.25 of full scale, 24 bits.
        s.write_slot(2, 100, &[0xC0, 0, 0, 0x20, 0, 0], 1, 3, 0);
        assert_eq!(ring(&s, true, 1, 100, 2), [-0x4000_0000, 0x2000_0000]);
        let peak = f32::from_bits(s.rx_peaks[1].load(Ordering::Relaxed));
        assert_eq!(peak, 0.5);
        assert_eq!(s.rx_peaks[0].load(Ordering::Relaxed), 0);
    }

    /// What is sent is read from the transmit rings at its time, over the ring's end too; a
    /// silent slot (channel 0) and a channel that isn't there are silence.
    #[test]
    fn the_transmit_rings_read() {
        let s = sound();
        let at = 5 * LEN - 1;
        for (i, v) in [-7, 0x4000_0000].into_iter().enumerate() {
            s.rings.ring(false, 1).unwrap()[(at + i) & (LEN - 1)].store(v, Ordering::Relaxed);
        }
        let mut out = [9; 3];
        s.read_raw(2, at as u64, &mut out);
        assert_eq!(out, [-7, 0x4000_0000, 0]);
        for channel in [0, 3] {
            let mut out = [9; 3];
            s.read_raw(channel, at as u64, &mut out);
            assert_eq!(out, [0; 3], "channel {channel}");
        }
        let peak = f32::from_bits(s.tx_peaks[1].load(Ordering::Relaxed));
        assert_eq!(peak, 0.5);
    }

    /// What is cleared ahead of the clock, half a ring (32768 samples) ahead of it.
    #[test]
    fn what_is_cleared_ahead() {
        let half = 32_768;
        let now = 1_000_000;
        // The first time: a millisecond.
        assert_eq!(to_clear(None, now, 48_000), (now + half - 48, now + half));
        // A look later: from where it was cleared to.
        let last = Some(now + half);
        let next = now + 50;
        assert_eq!(to_clear(last, next, 48_000), (now + half, next + half));
        // The clock where it was: nothing.
        assert_eq!(to_clear(last, now, 48_000), (now + half, now + half));
        // Up to half a ring on (a stall): still from there, so nothing is missed and
        // nothing received goes.
        for stall in [now + 16_384, now + 32_767] {
            assert_eq!(to_clear(last, stall, 48_000), (now + half, stall + half));
        }
        // A step further, or back: all a reader can reach, from 100 ms behind the time.
        for now in [now + 32_768, now + 500_000, now - 1, now - 500_000] {
            assert_eq!(to_clear(last, now, 48_000), (now - 4_800, now + half));
            assert_eq!(to_clear(last, now, 96_000), (now - 9_600, now + half));
        }
        // Never more than the ring holds.
        const { assert!(LEN / 2 + 9_600 <= LEN) };
    }
}
