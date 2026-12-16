//! Waveform data (§M.34): beside each track of a recording a small `peaks` file, the
//! track's lowest and highest sample of every 256, as 8-bit values (about 0.1% of the
//! track), so a three-hour service is drawn at once without reading its sound.
//!
//! The file: `IDNPEAK1`, the rate (u32) and the samples a pair covers (u32, 256), the
//! track's samples (u64; 0 while it is being written), all little-endian; then a pair of
//! signed bytes (low, high: full scale is ±127) for every 256 samples, in order. It is
//! written as the track is ([`PeaksWriter`]), or made from a track's files ([`make`]);
//! [`read`] gives a range at any coarser level, worked out from the pairs.

use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Samples a pair in the file covers.
pub const BASE: u32 = 256;
/// The levels a reader is offered (any multiple of [`BASE`] is answered).
pub const LEVELS: [u32; 3] = [256, 4096, 65_536];
/// The most pairs one [`read`] gives.
pub const PAIRS_MAX: usize = 16_384;
/// A peaks file's ending.
pub const EXT: &str = "peaks";

const MAGIC: &[u8; 8] = b"IDNPEAK1";
const HEAD: u64 = 24;

/// The peaks file of the track whose first file is `track` (`01 Kick.wav` →
/// `01 Kick.peaks`).
pub fn path_for(track: &Path) -> PathBuf {
    track.with_extension(EXT)
}

fn header(rate: u32, frames: u64) -> [u8; HEAD as usize] {
    let mut h = [0u8; HEAD as usize];
    h[..8].copy_from_slice(MAGIC);
    h[8..12].copy_from_slice(&rate.to_le_bytes());
    h[12..16].copy_from_slice(&BASE.to_le_bytes());
    h[16..24].copy_from_slice(&frames.to_le_bytes());
    h
}

/// A sample as its 8-bit value: low values rounded down, high ones up, so the pair
/// always holds the sound (a quiet track still shows as a line, not as nothing).
fn low(x: f32) -> i8 {
    (x.clamp(-1.0, 1.0) * 127.0).floor() as i8
}

fn high(x: f32) -> i8 {
    (x.clamp(-1.0, 1.0) * 127.0).ceil() as i8
}

/// A track's peaks being written as its samples come.
pub struct PeaksWriter {
    out: BufWriter<File>,
    rate: u32,
    /// The pair being filled, and how many samples it has.
    lo: f32,
    hi: f32,
    n: u32,
    frames: u64,
    /// Pairs written since the last flush (flushed about once a second, so a recording
    /// being made can be drawn as it grows).
    unflushed: u32,
}

impl PeaksWriter {
    pub fn create(path: &Path, rate: u32) -> io::Result<PeaksWriter> {
        let mut out = BufWriter::new(File::create(path)?);
        out.write_all(&header(rate, 0))?;
        Ok(PeaksWriter {
            out,
            rate,
            lo: 0.0,
            hi: 0.0,
            n: 0,
            frames: 0,
            unflushed: 0,
        })
    }

    /// The track's next samples.
    pub fn push(&mut self, samples: &[f32]) -> io::Result<()> {
        for &x in samples {
            if self.n == 0 {
                (self.lo, self.hi) = (x, x);
            } else {
                self.lo = self.lo.min(x);
                self.hi = self.hi.max(x);
            }
            self.n += 1;
            if self.n == BASE {
                self.pair()?;
            }
        }
        self.frames += samples.len() as u64;
        if self.unflushed >= self.rate / BASE {
            self.out.flush()?;
            self.unflushed = 0;
        }
        Ok(())
    }

    fn pair(&mut self) -> io::Result<()> {
        self.out
            .write_all(&[low(self.lo) as u8, high(self.hi) as u8])?;
        self.n = 0;
        self.unflushed += 1;
        Ok(())
    }

    /// The track ended: its last samples' pair, and its length in the header.
    pub fn finish(mut self) -> io::Result<()> {
        if self.n > 0 {
            self.pair()?;
        }
        self.out.flush()?;
        let f = self.out.get_mut();
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&header(self.rate, self.frames))?;
        f.sync_data()
    }
}

/// The peaks file `out` made from a track's files (`track` and its later parts), for a
/// recording that came without them. Written under another name and renamed when whole;
/// `Interrupted` (and nothing left) once `cancel` is set.
pub fn make(track: &Path, out: &Path, cancel: &AtomicBool) -> io::Result<()> {
    let mut parts = super::Parts::open(track)?;
    let part = out.with_extension("peaks.part");
    let r = (|| {
        let mut w = PeaksWriter::create(&part, parts.rate)?;
        let mut buf = vec![Vec::new(); usize::from(parts.channels.max(1))];
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            for b in &mut buf {
                b.clear();
            }
            if parts.read(1 << 16, &mut buf)? == 0 {
                break;
            }
            // (A track is one channel; of a file with more, the first.)
            w.push(&buf[0])?;
        }
        w.finish()?;
        std::fs::rename(&part, out)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    r
}

/// A range of a track's peaks.
#[derive(Debug, Clone, PartialEq)]
pub struct Range {
    pub rate: u32,
    /// Samples a pair covers.
    pub level: u32,
    /// The track's first sample the first pair covers (a multiple of `level`).
    pub from: u64,
    /// The track's samples: as its header says, else (still being written) what its
    /// pairs cover.
    pub frames: u64,
    /// Whether the file is still being written.
    pub growing: bool,
    /// The lowest and the highest of each `level` samples, full scale ±127.
    pub min: Vec<i8>,
    pub max: Vec<i8>,
}

/// The peaks in `path` from sample `from` up to `to` (`None`: the end), a pair for every
/// `level` samples (rounded up to a multiple of [`BASE`]); at most [`PAIRS_MAX`] pairs
/// (a longer range ends early: ask again from `from + level × pairs`, or more coarsely).
pub fn read(path: &Path, level: u32, from: u64, to: Option<u64>) -> io::Result<Range> {
    let bad = |m: &str| idn_common::err::invalid_data(format!("{}: {m}", path.display()));
    let mut f = File::open(path)?;
    let mut h = [0u8; HEAD as usize];
    f.read_exact(&mut h).map_err(|_| bad("not a peaks file"))?;
    if &h[..8] != MAGIC {
        return Err(bad("not a peaks file"));
    }
    let word = |at: usize| u32::from_le_bytes([h[at], h[at + 1], h[at + 2], h[at + 3]]);
    let (rate, base) = (word(8), word(12));
    if base != BASE {
        return Err(bad("another kind of peaks file"));
    }
    let said = u64::from_le_bytes([h[16], h[17], h[18], h[19], h[20], h[21], h[22], h[23]]);
    let pairs = f.metadata()?.len().saturating_sub(HEAD) / 2;
    let base = u64::from(BASE);
    let frames = if said > 0 { said } else { pairs * base };
    let group = u64::from(level.max(BASE).div_ceil(BASE));
    let level = group * base;
    let first = from / level;
    let end = to.map_or(frames, |t| t.min(frames));
    let want = end
        .div_ceil(level)
        .saturating_sub(first)
        .min(PAIRS_MAX as u64) as usize;
    let mut bytes = Vec::new();
    let at = first * group;
    if want > 0 && at < pairs {
        let n = (want as u64 * group).min(pairs - at);
        f.seek(SeekFrom::Start(HEAD + at * 2))?;
        bytes.resize((n * 2) as usize, 0);
        f.read_exact(&mut bytes)?;
    }
    let (mut min, mut max) = (Vec::with_capacity(want), Vec::with_capacity(want));
    for g in bytes.chunks(2 * group as usize) {
        let (mut lo, mut hi) = (i8::MAX, i8::MIN);
        for p in g.as_chunks::<2>().0 {
            lo = lo.min(p[0] as i8);
            hi = hi.max(p[1] as i8);
        }
        min.push(lo);
        max.push(hi);
    }
    Ok(Range {
        rate,
        level: level as u32,
        from: first * level,
        frames,
        growing: said == 0,
        min,
        max,
    })
}

#[cfg(test)]
mod tests;
