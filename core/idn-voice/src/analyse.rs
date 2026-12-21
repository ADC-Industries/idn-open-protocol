//! A recording's waveform and loudness (§V.7), made once its talk has ended: its sound
//! decoded (48 kHz, mono) on a thread of its own, never in the hub's lock or on the sound's
//! way, from its file on disk or, once sent there, its object in the site's bucket.
//!
//! The waveform is a (lowest, highest) pair of signed bytes for every `48000 / per_s`
//! samples, as the desk's recordings keep theirs ([`idn_dsp::peaks`]); the loudness is
//! integrated and gated as EBU R 128 measures it ([`idn_dsp::loudness`]), none for silence.
//!
//! Without the `opus` feature nothing is decoded: recordings carry neither.

use crate::store::Peaks;

/// Waveform pairs one recording carries at most: a long talk gets fewer a second, so its
/// waveform stays near 200 kB as base64 (150 kB of pairs).
pub const MAX_PAIRS: u64 = 75_000;

/// Recordings waiting to be analysed at most; past that one is left for its first
/// `analyse` call.
#[cfg(feature = "opus")]
const QUEUE: usize = 1024;

/// The pairs a second a recording of `duration_ms` gets for `per_s` asked: `per_s` (1 to
/// 200), fewer for a long one so it holds at most [`MAX_PAIRS`].
pub fn pairs_per_s(per_s: u32, duration_ms: i64) -> u32 {
    let secs = (duration_ms.max(0) as u64).div_ceil(1000).max(1);
    let most = (MAX_PAIRS / secs).clamp(1, 200) as u32;
    per_s.clamp(1, 200).min(most)
}

/// A waveform's pairs as a recording carries them.
pub fn peaks(per_s: u32, pairs: &[u8]) -> Peaks {
    Peaks {
        per_s,
        pairs: idn_common::text::base64(pairs),
    }
}

#[cfg(feature = "opus")]
pub use decode::*;

#[cfg(feature = "opus")]
mod decode {
    use super::{QUEUE, pairs_per_s, peaks};
    use crate::hub::Hub;
    use crate::store::{Peaks, Transmission};
    use idn_dsp::loudness::{Loudness, SILENCE_LUFS};
    use idn_dsp::peaks::Pairs;
    use std::io;
    use std::sync::mpsc;
    use std::sync::{Arc, OnceLock, Weak};

    /// The rate recordings decode at.
    pub const RATE: u32 = 48_000;
    /// The longest silence put in for a jump in a recording's times (a damaged file).
    const MAX_GAP: u64 = 10 * RATE as u64;
    /// How much later than the end of the sound before it a packet must be timed for
    /// silence to stand between them (100 ms): less is the network's jitter, and the
    /// packets are played back to back, as a player plays the recording's file.
    const LATE: u64 = RATE as u64 / 10;

    /// A recording's frames, as read from disk or out of its object in the bucket.
    pub type FrameIter = Box<dyn Iterator<Item = io::Result<(u32, Vec<u8>)>> + Send>;

    /// A recording's frames: its file while it is on disk, else its object in the site's
    /// bucket (fetched whole: a recording's Opus is small). Its entry is read again when
    /// the file is gone, for one sent to the bucket meanwhile. On a thread that may wait.
    pub fn frames_of(hub: &Hub, t: &Transmission) -> io::Result<FrameIter> {
        match crate::record::Frames::open(&hub.dir, t.id) {
            Ok(f) => Ok(Box::new(f)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let key = match &t.object {
                    Some(k) => Some(k.clone()),
                    None => hub.store.transmission(t.id)?.and_then(|t| t.object),
                };
                let Some(key) = key else { return Err(e) };
                let frames = hub.bucket_frames(&key).map_err(io::Error::other)?;
                Ok(Box::new(frames.into_iter().map(Ok)))
            }
            Err(e) => Err(e),
        }
    }

    /// A recording's sound, decoded a piece at a time: 48 kHz mono (a stereo one mixed
    /// down), the packets back to back (a pause of [`LATE`] or more in their times is
    /// silence), a packet that doesn't decode silence as long as it is.
    pub struct Decoded {
        frames: FrameIter,
        dec: Option<idn_voice_audio::Decoder>,
        /// Samples given so far, or due before the packet waiting.
        at: u64,
        /// Silence still to give before the packet waiting.
        gap: u64,
        /// The last packet decoded, and how much of it is given.
        pending: Vec<f32>,
        given: usize,
        /// Samples still to drop from the start: the decoder's first ones, which a
        /// player of the recording's file drops too (its pre-skip).
        skip: usize,
    }

    impl Decoded {
        pub fn new(frames: FrameIter) -> Decoded {
            Decoded {
                frames,
                dec: None,
                at: 0,
                gap: 0,
                pending: Vec::new(),
                given: 0,
                skip: crate::ogg::PRE_SKIP as usize,
            }
        }

        /// Recording `t`'s sound ([`frames_of`]).
        pub fn open(hub: &Hub, t: &Transmission) -> io::Result<Decoded> {
            Ok(Decoded::new(frames_of(hub, t)?))
        }

        /// The next samples into `out`: how many (fewer than asked only at the end).
        pub fn fill(&mut self, out: &mut [f32]) -> io::Result<usize> {
            let mut n = 0;
            while n < out.len() {
                if self.gap > 0 {
                    let k = (self.gap.min((out.len() - n) as u64)) as usize;
                    out[n..n + k].fill(0.0);
                    self.gap -= k as u64;
                    n += k;
                    continue;
                }
                if self.given < self.pending.len() {
                    let k = (self.pending.len() - self.given).min(out.len() - n);
                    out[n..n + k].copy_from_slice(&self.pending[self.given..self.given + k]);
                    self.given += k;
                    n += k;
                    continue;
                }
                if !self.next_packet()? {
                    break;
                }
            }
            Ok(n)
        }

        /// The next packet decoded into `pending` (with the silence before it): `false` at
        /// the end.
        fn next_packet(&mut self) -> io::Result<bool> {
            let Some(f) = self.frames.next() else {
                return Ok(false);
            };
            let (ms, p) = f?;
            let Some(len) = crate::ogg::packet_samples(&p) else {
                return Ok(true);
            };
            let due = u64::from(ms) * u64::from(RATE / 1000);
            // (Packets are timed as they arrived, a few milliseconds early or late: only
            // one that comes well after the sound before it ended followed a pause.)
            if due >= self.at + LATE {
                self.gap = (due - self.at).min(MAX_GAP);
                self.at += self.gap;
            }
            if self.dec.is_none() {
                self.dec = Some(idn_voice_audio::Decoder::new(crate::ogg::packet_stereo(
                    &p,
                ))?);
            }
            self.pending.clear();
            self.pending.resize(len as usize, 0.0);
            self.given = 0;
            if let Some(d) = self.dec.as_mut()
                && d.decode_mono(Some(&p), false, &mut self.pending).is_err()
            {
                self.pending.fill(0.0);
            }
            if self.skip > 0 {
                self.given = self.skip.min(self.pending.len());
                self.skip -= self.given;
            }
            self.at += u64::from(len);
            Ok(true)
        }
    }

    /// Recording `t`'s waveform (`per_s` pairs a second asked, fewer for a long one,
    /// [`pairs_per_s`]) and integrated loudness (LUFS, one decimal; none for silence or
    /// under 400 ms), its sound decoded once. On a thread that may wait.
    pub fn analyse(hub: &Hub, t: &Transmission, per_s: u32) -> io::Result<(Peaks, Option<f32>)> {
        let per_s = pairs_per_s(per_s, t.end_ms - t.start_ms);
        let mut pairs = Pairs::new(RATE / per_s);
        let mut bytes = Vec::new();
        let mut loud = Loudness::at(RATE);
        let mut d = Decoded::open(hub, t)?;
        let mut block = vec![0f32; 4800];
        loop {
            let n = d.fill(&mut block)?;
            if n == 0 {
                break;
            }
            pairs.push(&block[..n], &mut bytes);
            loud.take(&block[..n], &block[..n]);
            if n < block.len() {
                break;
            }
        }
        if let Some((lo, hi)) = pairs.finish() {
            bytes.extend_from_slice(&[lo as u8, hi as u8]);
        }
        let lufs = Some(loud.integrated())
            .filter(|l| l.is_finite() && *l > SILENCE_LUFS)
            .map(|l| (l * 10.0).round() / 10.0);
        Ok((peaks(per_s, &bytes), lufs))
    }

    /// [`analyse`] and its result kept in recording `id`'s entry: the entry as it is now,
    /// or none when there is none.
    pub fn analyse_and_keep(hub: &Hub, id: u64) -> io::Result<Option<Transmission>> {
        let Some(t) = hub.store.transmission(id)? else {
            return Ok(None);
        };
        let per_s = hub.settings().peaks_per_s;
        let (p, lufs) = analyse(hub, &t, per_s)?;
        hub.store.set_analysis(id, Some(p), lufs)?;
        hub.store.transmission(id)
    }

    /// The thread that analyses each recording once its entry is written ([`Hub`] starts
    /// it; the store's writer tells it, never waiting: past [`QUEUE`] waiting, one is left
    /// for its first `analyse` call).
    pub(crate) struct Analyser {
        tx: mpsc::SyncSender<u64>,
        hub: Arc<OnceLock<Weak<Hub>>>,
    }

    impl Analyser {
        pub fn start(log_name: Option<String>) -> io::Result<Analyser> {
            let (tx, rx) = mpsc::sync_channel::<u64>(QUEUE);
            let hub: Arc<OnceLock<Weak<Hub>>> = Arc::default();
            let seen = hub.clone();
            std::thread::Builder::new()
                .name("idn-voice-analyse".into())
                .spawn(move || {
                    // (Ends once every sender is gone: the store's hook goes with the hub.)
                    for id in rx {
                        let Some(h) = seen.get().and_then(Weak::upgrade) else {
                            continue;
                        };
                        let fresh = h.store.transmission(id).ok().flatten();
                        if fresh.is_none_or(|t| t.analysed) {
                            continue;
                        }
                        if let Err(e) = analyse_and_keep(&h, id) {
                            crate::log_as(
                                log_name.as_deref(),
                                &format!("voice: waveform of recording {id}: {e}"),
                            );
                        }
                    }
                })?;
            Ok(Analyser { tx, hub })
        }

        /// What the store's writer tells: each recording's id, queued (never waits).
        pub fn queue(&self) -> impl Fn(u64) + Send + Sync + 'static {
            let tx = self.tx.clone();
            move |id| {
                let _ = tx.try_send(id);
            }
        }

        /// The hub it reads from (once).
        pub fn attach(&self, hub: Weak<Hub>) {
            let _ = self.hub.set(hub);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A long talk gets fewer pairs a second; a short one what is asked (1 to 200).
    #[test]
    fn long_talks_get_fewer_pairs() {
        assert_eq!(pairs_per_s(50, 10_000), 50);
        assert_eq!(pairs_per_s(500, 1_000), 200);
        assert_eq!(pairs_per_s(0, 1_000), 1);
        // 30 minutes: 75 000 / 1800 = 41 a second.
        assert_eq!(pairs_per_s(50, 1_800_000), 41);
        let bytes = 2 * u64::from(pairs_per_s(50, 1_800_000)) * 1800;
        assert!(bytes * 4 / 3 < 200_000, "{bytes}");
        // Very long: one a second at least.
        assert_eq!(pairs_per_s(50, 200_000_000), 1);
    }

    /// Packets timed a little early or late play back to back; a pause in their times
    /// is silence.
    #[test]
    fn jitter_leaves_no_holes_and_a_pause_is_silence() {
        // (A CELT packet of 20 ms, mono, one frame: 960 samples.)
        let packet = || vec![0xf8u8, 0, 0, 0];
        let count = |times: &[u32]| {
            let frames: Vec<std::io::Result<(u32, Vec<u8>)>> =
                times.iter().map(|ms| Ok((*ms, packet()))).collect();
            let mut d = Decoded::new(Box::new(frames.into_iter()));
            let mut out = vec![0f32; 48_000];
            d.fill(&mut out).unwrap()
        };
        // On time, and 2 ms late then 1 ms early, late at the start too: three packets.
        // (Less the decoder's first samples, which a player drops too.)
        let skip = crate::ogg::PRE_SKIP as usize;
        assert_eq!(count(&[0, 20, 40]), 3 * 960 - skip);
        assert_eq!(count(&[41, 63, 80]), 3 * 960 - skip);
        // 300 ms after the first ended: that much silence between them.
        assert_eq!(count(&[0, 320]), 2 * 960 + 300 * 48 - skip);
    }

    #[test]
    fn peaks_are_base64() {
        let p = peaks(50, &[0x00, 0x7f, 0x81]);
        assert_eq!(p.per_s, 50);
        assert_eq!(p.pairs, "AH+B");
    }
}
