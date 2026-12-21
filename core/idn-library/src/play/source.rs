//! A track's sound as a player's segments need it: read from its WAV files (on the disk,
//! or in the library's bucket by ranged reads, never fetched whole), any stretch of it at
//! its own rate or at 48 kHz, silence outside it.
//!
//! The conversion to 48 kHz works out each output sample from its own place in the track
//! (a windowed sinc, 32 taps), not from a filter's state: the same output sample comes out
//! the same whichever segment asks for it, so segments cut from a 44.1 or 96 kHz
//! recording join without a seam and every track stays on one grid.

use crate::archive::ArchivedSource;
use idn_common::pcm::{self, Pcm};
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// The rate segments are made at (Opus's).
pub(crate) const OUT_RATE: u32 = 48_000;
/// How much of a file's start is read for its header (a desk's track has three chunks
/// before its sound; another program's WAV a few more).
const HEAD_READ: u64 = 64 * 1024;
/// Frames read from a file at once, at most.
const READ_FRAMES: u64 = 1 << 18;
/// Half the converter's taps.
const HALF: usize = 16;
const TAPS: usize = 2 * HALF;

/// Where a file's bytes are.
#[derive(Clone, Debug)]
pub(crate) enum Bytes {
    File(PathBuf),
    /// A recording's track in the library's bucket, read a range at a time.
    Archived(ArchivedSource),
}

impl Bytes {
    /// Its size in bytes.
    pub(crate) fn size(&self) -> io::Result<u64> {
        match self {
            Bytes::File(p) => Ok(std::fs::metadata(p)?.len()),
            Bytes::Archived(s) => Ok(s.size()),
        }
    }

    /// `len` bytes from `at`: fewer only where the file ends.
    pub(crate) fn read(&self, at: u64, len: u64) -> io::Result<Vec<u8>> {
        match self {
            Bytes::File(p) => {
                use std::io::{Read as _, Seek as _, SeekFrom};
                let mut f = std::fs::File::open(p)?;
                f.seek(SeekFrom::Start(at))?;
                let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
                f.take(len).read_to_end(&mut out)?;
                Ok(out)
            }
            Bytes::Archived(s) => {
                let len = len.min(s.size().saturating_sub(at));
                let mut out = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
                // (The bucket's reader gives a range at most at a time: asked again for the
                // rest.)
                while (out.len() as u64) < len {
                    let got = s.read(at + out.len() as u64, len - out.len() as u64)?;
                    if got.is_empty() {
                        break;
                    }
                    out.extend_from_slice(&got);
                }
                Ok(out)
            }
        }
    }
}

/// One file of a track (the track's first, or a later part): how its sound is laid out.
#[derive(Clone, Debug)]
pub(crate) struct Part {
    pub(crate) bytes: Bytes,
    pub(crate) fmt: Pcm,
    pub(crate) channels: u16,
    pub(crate) rate: u32,
    /// Where its sound starts, and its whole frames (as its header says; to the file's end
    /// when the header doesn't say or says more than there is).
    pub(crate) data_at: u64,
    pub(crate) frames: u64,
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

/// The WAV in `bytes` (16, 24 or 32-bit PCM or 32-bit float, any channels and rate): its
/// header read from its first bytes, no sound read.
pub(crate) fn part(bytes: Bytes) -> io::Result<Part> {
    let size = bytes.size()?;
    let head = bytes.read(0, HEAD_READ.min(size))?;
    if head.len() < 12 || &head[..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return Err(bad("not a WAV file"));
    }
    let u32_at = |i: usize| u32::from_le_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
    let u16_at = |i: usize| u16::from_le_bytes([head[i], head[i + 1]]);
    let mut at = 12usize;
    let mut format = None;
    while at + 8 <= head.len() {
        let len = u64::from(u32_at(at + 4));
        let body = at + 8;
        match &head[at..at + 4] {
            b"fmt " => {
                if len < 16 || body + 16 > head.len() {
                    return Err(bad("a WAV format cut short"));
                }
                let mut tag = u16_at(body);
                // WAVE_FORMAT_EXTENSIBLE: the sub-format's first two bytes.
                if tag == 0xFFFE && len >= 26 && body + 26 <= head.len() {
                    tag = u16_at(body + 24);
                }
                format = Some((tag, u16_at(body + 2), u32_at(body + 4), u16_at(body + 14)));
            }
            b"data" => {
                let (tag, channels, rate, bits) =
                    format.ok_or_else(|| bad("no WAV format before its sound"))?;
                let fmt = Pcm::of(usize::from(bits), tag == 3)
                    .filter(|_| tag == 1 || tag == 3)
                    .ok_or_else(|| {
                        bad("a WAV of other samples than 16, 24 or 32-bit PCM or 32-bit float")
                    })?;
                if channels == 0 || rate == 0 {
                    return Err(bad("a WAV of no channels or no rate"));
                }
                let frame = u64::from(channels) * fmt.bytes() as u64;
                let data_at = body as u64;
                let left = size.saturating_sub(data_at);
                let data = if len == 0 || len == 0xFFFF_FFFF || len > left {
                    left
                } else {
                    len
                };
                return Ok(Part {
                    bytes,
                    fmt,
                    channels,
                    rate,
                    data_at,
                    frames: data / frame,
                });
            }
            _ => {}
        }
        at = body.saturating_add(usize::try_from(len + len % 2).unwrap_or(usize::MAX));
    }
    Err(bad("no sound found in the WAV's first 64 KB"))
}

/// A track's sound: its files one after the other.
pub(crate) struct Source {
    parts: Vec<Part>,
    /// Each part's first frame in the whole.
    starts: Vec<u64>,
    pub(crate) frames: u64,
    pub(crate) rate: u32,
    /// Its files' channels.
    pub(crate) channels: u16,
    /// The conversion to 48 kHz when its rate is another, made once.
    to48: OnceLock<Arc<Exact>>,
}

impl std::fmt::Debug for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Source")
            .field("parts", &self.parts.len())
            .field("frames", &self.frames)
            .field("rate", &self.rate)
            .field("channels", &self.channels)
            .finish()
    }
}

impl Source {
    /// A track of `parts` (at least one), all of one rate and one channel count.
    pub(crate) fn new(parts: Vec<Part>) -> io::Result<Source> {
        let first = parts.first().ok_or_else(|| bad("a track of no files"))?;
        let (rate, channels) = (first.rate, first.channels);
        if parts
            .iter()
            .any(|p| p.rate != rate || p.channels != channels)
        {
            return Err(bad("a track's parts of different rates or channels"));
        }
        let mut starts = Vec::with_capacity(parts.len());
        let mut frames = 0u64;
        for p in &parts {
            starts.push(frames);
            frames += p.frames;
        }
        Ok(Source {
            parts,
            starts,
            frames,
            rate,
            channels,
            to48: OnceLock::new(),
        })
    }

    /// Frames `from..from + count` at its own rate as `out` planes (1 or 2): a file's own
    /// channels; a mono file on both of two, the first two of more, two averaged for one.
    /// Silence outside the track, and past where a file ends short of its header.
    pub(crate) fn read(&self, from: i64, count: usize, out: usize) -> io::Result<Vec<Vec<f32>>> {
        let mut planes = vec![vec![0f32; count]; out];
        let lo = from.max(0) as u64;
        let hi = (from.saturating_add(count as i64)).max(0) as u64;
        let hi = hi.min(self.frames);
        if lo >= hi {
            return Ok(planes);
        }
        let ch = usize::from(self.channels);
        let mut samples = Vec::new();
        for (p, &start) in self.parts.iter().zip(&self.starts) {
            let (a, b) = (lo.max(start), hi.min(start + p.frames));
            if a >= b {
                continue;
            }
            let fb = ch as u64 * p.fmt.bytes() as u64;
            let mut f = a;
            while f < b {
                let n = (b - f).min(READ_FRAMES);
                let bytes = p.bytes.read(p.data_at + (f - start) * fb, n * fb)?;
                samples.clear();
                pcm::read(p.fmt, false, &bytes, &mut samples);
                let got = samples.len() / ch;
                let at = (f as i64 - from) as usize;
                for (i, frame) in samples.chunks_exact(ch).enumerate() {
                    match (out, ch) {
                        (1, 1) => planes[0][at + i] = frame[0],
                        (1, _) => planes[0][at + i] = (frame[0] + frame[1]) * 0.5,
                        (_, 1) => {
                            planes[0][at + i] = frame[0];
                            planes[1][at + i] = frame[0];
                        }
                        _ => {
                            planes[0][at + i] = frame[0];
                            planes[1][at + i] = frame[1];
                        }
                    }
                }
                // (A file shorter than its header says: the rest is silence.)
                if (got as u64) < n {
                    break;
                }
                f += n;
            }
        }
        Ok(planes)
    }

    /// Samples `from..from + count` at 48 kHz (sample `n` at the track's time `n / 48000`
    /// s) as `out` planes, as [`read`](Self::read) gives them.
    pub(crate) fn read48(&self, from: i64, count: usize, out: usize) -> io::Result<Vec<Vec<f32>>> {
        if self.rate == OUT_RATE {
            return self.read(from, count, out);
        }
        let f = self
            .to48
            .get_or_init(|| Arc::new(Exact::new(self.rate)))
            .clone();
        f.run(self, from, count, out)
    }
}

/// A conversion from one rate to 48 kHz worked out per output sample from its place: the
/// filter's taps for every fractional place that rate can give (the rate's and 48 kHz's
/// greatest common divisor apart: 160 places from 44.1 kHz, one from 96 kHz).
pub(crate) struct Exact {
    from: u64,
    /// The places' spacing, in 48 000ths of an input sample.
    step: u64,
    table: Vec<[f32; TAPS]>,
}

/// The windowed sinc at `x` input samples from the output's place, its cut-off `cut` of
/// the input's Nyquist (Blackman over the taps).
fn kernel(x: f64, cut: f64) -> f64 {
    let a = x.abs();
    if a >= HALF as f64 {
        return 0.0;
    }
    let y = std::f64::consts::PI * x * cut;
    let sinc = if y.abs() < 1e-9 { 1.0 } else { y.sin() / y };
    let t = (x / HALF as f64 + 1.0) * 0.5;
    let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * t).cos()
        + 0.08 * (4.0 * std::f64::consts::PI * t).cos();
    cut * sinc * w
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

impl Exact {
    pub(crate) fn new(from: u32) -> Exact {
        let from = u64::from(from.max(1));
        let out = u64::from(OUT_RATE);
        let step = gcd(from, out);
        let places = (out / step) as usize;
        // (Down from a higher rate: cut below the new Nyquist; up: below the old one.)
        let cut = (out as f64 / from as f64).min(1.0) * 0.92;
        let table = (0..places)
            .map(|p| {
                let frac = (p as u64 * step) as f64 / out as f64;
                let mut taps = [0f32; TAPS];
                for (j, t) in taps.iter_mut().enumerate() {
                    *t = kernel(frac + (HALF as f64 - 1.0) - j as f64, cut) as f32;
                }
                taps
            })
            .collect();
        Exact { from, step, table }
    }

    /// Output samples `from..from + count` of `src` (at 48 kHz) as `out` planes.
    pub(crate) fn run(
        &self,
        src: &Source,
        from: i64,
        count: usize,
        out: usize,
    ) -> io::Result<Vec<Vec<f32>>> {
        let mut planes = vec![vec![0f32; count]; out];
        if count == 0 {
            return Ok(planes);
        }
        let (r, o) = (i128::from(self.from), i128::from(OUT_RATE));
        // Output sample n sits at input place n·r/48000: its whole part q and the rest.
        let place = |n: i64| -> (i128, usize) {
            let m = i128::from(n) * r;
            let q = m.div_euclid(o);
            (q, (m.rem_euclid(o) as u64 / self.step) as usize)
        };
        let (q0, _) = place(from);
        let (q1, _) = place(from + count as i64 - 1);
        // Taps q−15 … q+16 around each place.
        let first = q0 - (HALF as i128 - 1);
        let len = (q1 + HALF as i128 + 1 - first) as usize;
        let input = src.read(first as i64, len, out)?;
        for n in 0..count {
            let (q, ph) = place(from + n as i64);
            let taps = &self.table[ph];
            let base = (q - (HALF as i128 - 1) - first) as usize;
            for (c, plane) in planes.iter_mut().enumerate() {
                let x = &input[c][base..base + TAPS];
                plane[n] = x.iter().zip(taps).map(|(a, b)| a * b).sum();
            }
        }
        Ok(planes)
    }
}
