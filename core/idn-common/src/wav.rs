//! WAV files written as sound comes, their header kept true as they grow (a recording's
//! tracks, `idn recv`'s sound, a test handset's speaker): one writer, beside [`crate::pcm`]
//! for the samples.
//!
//! Integers (16, 24 or 32 bits) are written as PCM (format 1, a 16-byte `fmt `: 44 bytes
//! of header); 32-bit float as IEEE float (format 3, an 18-byte `fmt ` and a `fact` chunk,
//! as non-PCM formats have them: 58 bytes; a 16-byte `fmt ` for float makes sox warn on
//! every file). Sizes stop at what a WAV can say (4 GiB): a file that reaches it is
//! [`WavWriter::full`] and takes no more.

use crate::pcm::{self, Pcm};
use std::fs::File;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

/// The most sound data a WAV says it holds, bytes (its sizes are 32 bits; less room for
/// the header).
pub const MAX_DATA: u64 = 0xFFFF_FF00;

/// The header for `data` bytes of `fmt` samples, `channels` interleaved at `rate`.
pub fn header(fmt: Pcm, channels: u16, rate: u32, data: u64) -> Vec<u8> {
    let float = fmt == Pcm::F32;
    let size = fmt.bytes() as u32;
    let frame = u32::from(channels).saturating_mul(size);
    let data = data.min(MAX_DATA) as u32;
    let head = if float { 58 } else { 44 };
    let mut w = Vec::with_capacity(head);
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(head as u32 - 8 + data).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&(if float { 18u32 } else { 16 }).to_le_bytes());
    w.extend_from_slice(&(if float { 3u16 } else { 1 }).to_le_bytes());
    w.extend_from_slice(&channels.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&rate.saturating_mul(frame).to_le_bytes());
    w.extend_from_slice(&(frame.min(u32::from(u16::MAX)) as u16).to_le_bytes());
    w.extend_from_slice(&(size as u16 * 8).to_le_bytes());
    if float {
        w.extend_from_slice(&0u16.to_le_bytes());
        w.extend_from_slice(b"fact");
        w.extend_from_slice(&4u32.to_le_bytes());
        w.extend_from_slice(&(data / frame.max(1)).to_le_bytes());
    }
    w.extend_from_slice(b"data");
    w.extend_from_slice(&data.to_le_bytes());
    w
}

/// A WAV being written: samples in as they come, the header brought up to date by
/// [`WavWriter::update_header`] (a file cut off between two updates still opens, all but
/// its last part).
pub struct WavWriter<W: Write + Seek> {
    out: W,
    fmt: Pcm,
    channels: u16,
    rate: u32,
    data: u64,
    full: bool,
    buf: Vec<u8>,
}

impl WavWriter<BufWriter<File>> {
    /// A new file at `path` (replacing one there), written through a buffer.
    pub fn create(path: &Path, fmt: Pcm, channels: u16, rate: u32) -> io::Result<Self> {
        WavWriter::new(
            BufWriter::with_capacity(1 << 18, File::create(path)?),
            fmt,
            channels,
            rate,
        )
    }

    /// The header brought up to date and everything on the disk.
    pub fn sync(&mut self) -> io::Result<()> {
        self.update_header()?;
        self.out.get_ref().sync_data()
    }
}

impl<W: Write + Seek> WavWriter<W> {
    /// Writing into `out` from its start: the header first.
    pub fn new(mut out: W, fmt: Pcm, channels: u16, rate: u32) -> io::Result<Self> {
        out.write_all(&header(fmt, channels, rate, 0))?;
        Ok(WavWriter {
            out,
            fmt,
            channels,
            rate,
            data: 0,
            full: false,
            buf: Vec::new(),
        })
    }

    /// Sound data written so far, bytes.
    pub fn data_bytes(&self) -> u64 {
        self.data
    }

    /// The file reached [`MAX_DATA`]: what comes after is left out.
    pub fn full(&self) -> bool {
        self.full
    }

    /// Interleaved samples (−1…+1, `channels` a frame) appended.
    pub fn write(&mut self, samples: &[f32]) -> io::Result<()> {
        self.buf.clear();
        pcm::write(self.fmt, false, samples, &mut self.buf);
        let frame = (self.fmt.bytes() * usize::from(self.channels.max(1))) as u64;
        let room = (MAX_DATA - self.data) / frame * frame;
        if self.buf.len() as u64 > room {
            self.buf.truncate(room as usize);
            self.full = true;
        }
        self.out.write_all(&self.buf)?;
        self.data += self.buf.len() as u64;
        Ok(())
    }

    /// Planar samples (a list per channel, as long) appended, interleaved.
    pub fn write_planar(&mut self, ch: &[Vec<f32>]) -> io::Result<()> {
        let n = ch.first().map_or(0, Vec::len);
        let mut all = Vec::with_capacity(n * ch.len());
        for t in 0..n {
            for c in ch {
                all.push(c.get(t).copied().unwrap_or(0.0));
            }
        }
        self.write(&all)
    }

    /// The header brought up to date, then back at the end; flushed.
    pub fn update_header(&mut self) -> io::Result<()> {
        self.out.flush()?;
        self.out.seek(SeekFrom::Start(0))?;
        self.out
            .write_all(&header(self.fmt, self.channels, self.rate, self.data))?;
        self.out.seek(SeekFrom::End(0))?;
        self.out.flush()
    }

    /// The writer it writes into.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.out
    }

    /// The file ended with `tail` (whole chunks, each of an even length, such as
    /// [`cue_chunks`]) after the sound data: the header brought up to date, the data's pad
    /// byte where it needs one, the chunks, and the RIFF size taking them in. Nothing is
    /// written after this; flushed.
    pub fn end_with(&mut self, tail: &[u8]) -> io::Result<()> {
        self.update_header()?;
        let pad = self.data % 2;
        if pad == 1 {
            self.out.write_all(&[0])?;
        }
        self.out.write_all(tail)?;
        let head = header(self.fmt, self.channels, self.rate, self.data).len() as u64;
        let riff = (head - 8 + self.data.min(MAX_DATA) + pad + tail.len() as u64)
            .min(u64::from(u32::MAX)) as u32;
        self.out.flush()?;
        self.out.seek(SeekFrom::Start(4))?;
        self.out.write_all(&riff.to_le_bytes())?;
        self.out.seek(SeekFrom::End(0))?;
        self.out.flush()
    }
}

/// A marker as a WAV holds it: a cue point's id, its sample in that file, and its label.
#[derive(Debug, Clone, PartialEq)]
pub struct WavCue {
    pub id: u32,
    pub at: u32,
    pub label: String,
}

/// A `cue ` chunk and a `LIST`/`adtl` chunk of `labl`s for `cues` (nothing for none): the
/// markers other audio editors show (the desk's recordings, IDN Voice's exports).
pub fn cue_chunks(cues: &[WavCue]) -> Vec<u8> {
    if cues.is_empty() {
        return Vec::new();
    }
    let n = cues.len() as u32;
    let mut b = Vec::new();
    b.extend_from_slice(b"cue ");
    b.extend_from_slice(&(4 + 24 * n).to_le_bytes());
    b.extend_from_slice(&n.to_le_bytes());
    for c in cues {
        b.extend_from_slice(&c.id.to_le_bytes());
        // Its place in play order: its sample, in a file without a playlist.
        b.extend_from_slice(&c.at.to_le_bytes());
        b.extend_from_slice(b"data");
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&c.at.to_le_bytes());
    }
    let mut list = b"adtl".to_vec();
    for c in cues {
        let len = 4 + c.label.len() + 1;
        list.extend_from_slice(b"labl");
        list.extend_from_slice(&(len as u32).to_le_bytes());
        list.extend_from_slice(&c.id.to_le_bytes());
        list.extend_from_slice(c.label.as_bytes());
        list.push(0);
        if len % 2 == 1 {
            list.push(0);
        }
    }
    b.extend_from_slice(b"LIST");
    b.extend_from_slice(&(list.len() as u32).to_le_bytes());
    b.extend_from_slice(&list);
    b
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn headers_say_what_follows() {
        let f = header(Pcm::F32, 1, 48_000, 400);
        assert_eq!(f.len(), 58);
        assert_eq!(&f[..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(f[4..8].try_into().unwrap()), 50 + 400);
        assert_eq!(u16::from_le_bytes([f[20], f[21]]), 3);
        assert_eq!(
            u32::from_le_bytes(f[46..50].try_into().unwrap()),
            100,
            "fact"
        );
        assert_eq!(&f[50..54], b"data");
        let p = header(Pcm::I16, 2, 44_100, 8);
        assert_eq!(p.len(), 44);
        assert_eq!(u16::from_le_bytes([p[20], p[21]]), 1);
        assert_eq!(
            u32::from_le_bytes(p[28..32].try_into().unwrap()),
            44_100 * 4
        );
        assert_eq!(u16::from_le_bytes([p[34], p[35]]), 16);
        assert_eq!(u32::from_le_bytes(p[40..44].try_into().unwrap()), 8);
    }

    #[test]
    fn a_file_grows_and_its_header_follows() {
        let mut w = WavWriter::new(Cursor::new(Vec::new()), Pcm::I16, 2, 48_000).unwrap();
        w.write_planar(&[vec![0.5, -0.5], vec![0.25, 1.0]]).unwrap();
        assert_eq!(w.data_bytes(), 8);
        w.update_header().unwrap();
        let b = w.get_mut().get_ref().clone();
        assert_eq!(b.len(), 44 + 8);
        assert_eq!(u32::from_le_bytes(b[40..44].try_into().unwrap()), 8);
        let s: Vec<i16> = b[44..]
            .chunks(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(s, [16_384, 8_192, -16_384, 32_767]);
        assert!(!w.full());
    }

    /// Cue points and their labels after the sound data, the RIFF size taking them in;
    /// an odd label is padded to an even chunk.
    #[test]
    fn a_file_ends_with_its_cues() {
        let cues = [
            WavCue {
                id: 1,
                at: 0,
                label: "One".into(),
            },
            WavCue {
                id: 2,
                at: 3,
                label: "Two!".into(),
            },
        ];
        let tail = cue_chunks(&cues);
        assert!(cue_chunks(&[]).is_empty());
        assert_eq!(&tail[..4], b"cue ");
        assert_eq!(u32::from_le_bytes(tail[4..8].try_into().unwrap()), 4 + 48);
        assert_eq!(u32::from_le_bytes(tail[8..12].try_into().unwrap()), 2);
        // The second point's sample, twice (its place and its offset).
        assert_eq!(
            u32::from_le_bytes(tail[12 + 28..12 + 32].try_into().unwrap()),
            3
        );
        assert_eq!(
            u32::from_le_bytes(tail[12 + 44..12 + 48].try_into().unwrap()),
            3
        );
        assert_eq!(&tail[60..64], b"LIST");
        assert_eq!(&tail[68..72], b"adtl");
        assert_eq!(tail.len() % 2, 0);
        let mut w = WavWriter::new(Cursor::new(Vec::new()), Pcm::I16, 1, 48_000).unwrap();
        w.write(&[0.1, 0.2, 0.3, 0.4]).unwrap();
        w.end_with(&tail).unwrap();
        let b = w.get_mut().get_ref().clone();
        assert_eq!(b.len(), 44 + 8 + tail.len());
        assert_eq!(
            u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize,
            b.len() - 8
        );
        assert_eq!(u32::from_le_bytes(b[40..44].try_into().unwrap()), 8);
        assert_eq!(&b[52..56], b"cue ");
    }
}
