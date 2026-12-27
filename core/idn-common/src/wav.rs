//! WAV files written as sound comes, their header kept true as they grow (a recording's
//! tracks, `idn recv`'s sound, a test handset's speaker), and read: one writer and one
//! reader of a WAV's chunks ([`WavChunks`]), beside [`crate::pcm`] for the samples.
//!
//! Integers (16, 24 or 32 bits) are written as PCM (format 1, a 16-byte `fmt `: 44 bytes
//! of header); 32-bit float as IEEE float (format 3, an 18-byte `fmt ` and a `fact` chunk,
//! as non-PCM formats have them: 58 bytes; a 16-byte `fmt ` for float makes sox warn on
//! every file). Sizes stop at what a WAV can say (4 GiB): a file that reaches it is
//! [`WavWriter::full`] and takes no more.

use crate::pcm::{self, Pcm};
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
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
    /// Not at the end of the file: a header's writing failed part way. Put right before
    /// anything more is written.
    away: bool,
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

    /// The file ended where it is after an error: what is still in the buffer is dropped
    /// (not written again: it failed once), and the header says what the file holds, in
    /// whole frames, by its length. The frames it has. The header is written in place, so a
    /// full disk takes it.
    pub fn cut(self) -> io::Result<u64> {
        let (mut file, _unwritten) = self.out.into_parts();
        let head = header(self.fmt, self.channels, self.rate, 0).len() as u64;
        let frame = (self.fmt.bytes() * usize::from(self.channels.max(1))) as u64;
        let there = file.metadata()?.len().saturating_sub(head);
        let data = there / frame * frame;
        if data < there {
            // (Part of a frame left after the sound does no harm.)
            let _ = file.set_len(head + data);
        }
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&header(self.fmt, self.channels, self.rate, data))?;
        file.sync_data()?;
        Ok(data / frame)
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
            away: false,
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
        if self.away {
            self.back_to_end()?;
        }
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

    /// The header brought up to date, then back at the end; flushed. After an error too,
    /// what is written next goes to the end.
    pub fn update_header(&mut self) -> io::Result<()> {
        self.out.flush()?;
        self.away = true;
        self.out.seek(SeekFrom::Start(0))?;
        let put = self
            .out
            .write_all(&header(self.fmt, self.channels, self.rate, self.data));
        // (Also when the header's writing failed: the next sound was written over the
        // first.)
        let back = self.back_to_end();
        put.and(back)?;
        self.out.flush()
    }

    /// At the end again. (A buffered writer writes what it holds of a header first, at
    /// the start where it belongs.)
    fn back_to_end(&mut self) -> io::Result<()> {
        self.out.seek(SeekFrom::End(0))?;
        self.away = false;
        Ok(())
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

/// A chunk of a WAV: its id, where its contents start and how long it says they are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    pub id: [u8; 4],
    pub at: u64,
    pub len: u32,
}

impl Chunk {
    /// The chunk whose 8-byte head `h` starts at `at`.
    fn of(at: u64, h: [u8; 8]) -> Chunk {
        Chunk {
            id: [h[0], h[1], h[2], h[3]],
            at: at + 8,
            len: u32::from_le_bytes([h[4], h[5], h[6], h[7]]),
        }
    }

    /// Where the next chunk starts: after its contents and their pad byte.
    pub fn end(&self) -> u64 {
        self.at + u64::from(self.len) + u64::from(self.len % 2)
    }
}

/// A WAV's chunks read one after the other, their contents only when asked for. What a
/// chunk must hold, and what is refused, is the caller's to say.
///
/// Just after [`WavChunks::chunk`] gave a chunk, the file is at the start of its contents:
/// a reader of the sound goes on from there.
pub struct WavChunks<R> {
    r: R,
    riff: u32,
    /// Where the next chunk starts, and where the file is (`None`: not known, after a
    /// failed read).
    next: u64,
    pos: Option<u64>,
}

impl<R: Read + Seek> WavChunks<R> {
    /// The WAV in `r`, from its start; `None` when it isn't one (`RIFF` … `WAVE`). Too
    /// short for that head is an error (`UnexpectedEof`).
    pub fn open(mut r: R) -> io::Result<Option<WavChunks<R>>> {
        let mut head = [0u8; 12];
        r.seek(SeekFrom::Start(0))?;
        r.read_exact(&mut head)?;
        if &head[..4] != b"RIFF" || &head[8..] != b"WAVE" {
            return Ok(None);
        }
        Ok(Some(WavChunks {
            r,
            riff: u32::from_le_bytes([head[4], head[5], head[6], head[7]]),
            next: 12,
            pos: Some(12),
        }))
    }

    /// What its RIFF header says the rest of the file is, bytes.
    pub fn riff(&self) -> u32 {
        self.riff
    }

    /// The next chunk; `None` where the file ends before a whole chunk's head.
    pub fn chunk(&mut self) -> io::Result<Option<Chunk>> {
        let (at, mut head) = (self.next, [0u8; 8]);
        match self.read_at(at, &mut head) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            r => r?,
        }
        let c = Chunk::of(at, head);
        self.next = c.end();
        Ok(Some(c))
    }

    /// The first `n` bytes of the contents of `c` (`UnexpectedEof` when the file ends
    /// before).
    pub fn contents(&mut self, c: &Chunk, n: u32) -> io::Result<Vec<u8>> {
        let mut b = vec![0u8; n as usize];
        self.read_at(c.at, &mut b)?;
        Ok(b)
    }

    /// The next chunk is looked for at `at`: after sound that goes on past what its chunk
    /// says.
    pub fn go_on_at(&mut self, at: u64) {
        self.next = at;
    }

    fn read_at(&mut self, at: u64, b: &mut [u8]) -> io::Result<()> {
        // (Sought only when it isn't there already: a buffered file keeps what it has read.)
        if self.pos != Some(at) {
            self.r.seek(SeekFrom::Start(at))?;
        }
        self.pos = None;
        self.r.read_exact(b)?;
        self.pos = Some(at + b.len() as u64);
        Ok(())
    }
}

/// What a `fmt ` chunk says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavFmt {
    /// 1: PCM, 3: IEEE float; of a WAVE_FORMAT_EXTENSIBLE its sub-format's.
    pub tag: u16,
    pub channels: u16,
    pub rate: u32,
    /// Bytes a frame, as it says.
    pub align: u16,
    /// Bits a sample.
    pub bits: u16,
}

impl WavFmt {
    /// From the chunk's contents (their first 26 bytes tell all); `None` when they are
    /// shorter than a format (16 bytes).
    pub fn of(b: &[u8]) -> Option<WavFmt> {
        if b.len() < 16 {
            return None;
        }
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
        let mut tag = u16_at(0);
        // WAVE_FORMAT_EXTENSIBLE: the sub-format's first two bytes.
        if tag == 0xFFFE && b.len() >= 26 {
            tag = u16_at(24);
        }
        Some(WavFmt {
            tag,
            channels: u16_at(2),
            rate: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            align: u16_at(12),
            bits: u16_at(14),
        })
    }

    /// Its samples, when they are 16, 24 or 32-bit PCM or 32-bit float.
    pub fn pcm(&self) -> Option<Pcm> {
        match self.tag {
            1 => Pcm::of(usize::from(self.bits), false),
            3 => Pcm::of(usize::from(self.bits), true),
            _ => None,
        }
    }

    /// Bytes a frame, by its channels (one at least) and bits.
    pub fn frame(&self) -> u64 {
        u64::from(self.channels.max(1)) * u64::from(self.bits) / 8
    }
}

/// The bytes of sound a `data` chunk says it has, with `room` bytes from its start to the
/// file's end; `None` when it doesn't say (0 or the greatest: still being written) or says
/// more than there is (cut short). The sound is then what is there.
pub fn said_data(said: u32, room: u64) -> Option<u64> {
    (said != 0 && said != u32::MAX && u64::from(said) <= room).then_some(u64::from(said))
}

/// The chunks from `at` to `end` in `r`, if that is what is there: each a four-character
/// id and a size that fits (the last one's pad byte may be missing).
pub fn chunks_to(
    r: &mut (impl Read + Seek),
    mut at: u64,
    end: u64,
) -> io::Result<Option<Vec<Chunk>>> {
    let mut out = Vec::new();
    while at < end {
        if at + 8 > end {
            return Ok(None);
        }
        let mut head = [0u8; 8];
        r.seek(SeekFrom::Start(at))?;
        r.read_exact(&mut head)?;
        let c = Chunk::of(at, head);
        if !c.id.iter().all(|b| (0x20..0x7f).contains(b)) || c.at + u64::from(c.len) > end {
            return Ok(None);
        }
        at = c.end();
        out.push(c);
    }
    Ok(Some(out))
}

/// Whether a marker chunk (`cue `, `LIST`) starts at `at` in `r`.
pub fn marker_chunk_at(r: &mut (impl Read + Seek), at: u64) -> io::Result<bool> {
    let mut id = [0u8; 4];
    r.seek(SeekFrom::Start(at))?;
    match r.read_exact(&mut id) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        r => r.map(|()| matches!(&id, b"cue " | b"LIST")),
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

    /// Fails one write at the start of the file, once armed.
    struct Flaky {
        file: Cursor<Vec<u8>>,
        armed: bool,
    }

    impl Write for Flaky {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            if self.armed && self.file.position() == 0 {
                self.armed = false;
                return Err(io::Error::other("not this time"));
            }
            self.file.write(b)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for Flaky {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.file.seek(to)
        }
    }

    fn flaky() -> Flaky {
        Flaky {
            file: Cursor::new(Vec::new()),
            armed: false,
        }
    }

    /// The header written over by one with `samples` after it, as it should be.
    fn whole(samples: &[f32]) -> Vec<u8> {
        let mut w = WavWriter::new(Cursor::new(Vec::new()), Pcm::I16, 1, 48_000).unwrap();
        w.write(samples).unwrap();
        w.update_header().unwrap();
        w.get_mut().get_ref().clone()
    }

    /// After a header that couldn't be written, what comes next goes to the end of the
    /// file, not over its first sound: written through, and through a buffer.
    #[test]
    fn a_header_that_fails_leaves_the_sound_in_place() {
        let mut w = WavWriter::new(flaky(), Pcm::I16, 1, 48_000).unwrap();
        w.write(&[0.5, 0.5]).unwrap();
        w.get_mut().armed = true;
        assert!(w.update_header().is_err());
        w.write(&[0.25]).unwrap();
        w.update_header().unwrap();
        assert_eq!(*w.get_mut().file.get_ref(), whole(&[0.5, 0.5, 0.25]));

        let mut w = WavWriter::new(BufWriter::new(flaky()), Pcm::I16, 1, 48_000).unwrap();
        w.write(&[0.5, 0.5]).unwrap();
        w.get_mut().get_mut().armed = true;
        assert!(w.update_header().is_err());
        w.write(&[0.25]).unwrap();
        w.update_header().unwrap();
        let file = w.get_mut().get_ref().file.get_ref();
        assert_eq!(*file, whole(&[0.5, 0.5, 0.25]));
    }

    /// Ended at an error, a file says what it holds, whole frames of it; what was only in
    /// the buffer doesn't come after.
    #[test]
    fn a_file_cut_at_an_error_says_what_it_holds() {
        let dir = crate::testing::TempDir::new("wav-cut");
        let path = dir.join("a.wav");
        let mut w = WavWriter::create(&path, Pcm::I24, 1, 48_000).unwrap();
        w.write(&[0.5; 4]).unwrap();
        w.sync().unwrap();
        // Two frames and a part of one on the disk, more in the buffer.
        w.write(&[0.25; 2]).unwrap();
        w.get_mut().write_all(&[1, 2]).unwrap();
        w.get_mut().flush().unwrap();
        w.write(&[0.125; 50]).unwrap();
        assert_eq!(w.cut().unwrap(), 6);
        let b = std::fs::read(&path).unwrap();
        assert_eq!(b.len(), 44 + 18);
        assert_eq!(b[..44], header(Pcm::I24, 1, 48_000, 18));
        // One whose header never reached the disk.
        let w = WavWriter::create(&path, Pcm::F32, 1, 48_000).unwrap();
        assert_eq!(w.cut().unwrap(), 0);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            header(Pcm::F32, 1, 48_000, 0)
        );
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

    /// The chunks in turn, contents or not; the file left at the sound's start.
    #[test]
    fn the_chunks_are_read_in_turn() {
        let files = crate::testing::odd_wavs();
        let file = |name: &str| &files.iter().find(|(n, _)| *n == name).unwrap().1;
        let mut r = Cursor::new(file("chunks before its sound").clone());
        let mut w = WavChunks::open(&mut r).unwrap().unwrap();
        assert_eq!(w.riff(), 68);
        let junk = w.chunk().unwrap().unwrap();
        assert_eq!(
            (&junk.id, junk.at, junk.len, junk.end()),
            (b"JUNK", 20, 3, 24)
        );
        let f = w.chunk().unwrap().unwrap();
        let fmt = WavFmt::of(&w.contents(&f, f.len).unwrap()).unwrap();
        assert_eq!((fmt.tag, fmt.channels, fmt.rate), (1, 2, 44_100));
        assert_eq!((fmt.align, fmt.bits, fmt.frame()), (4, 16, 4));
        assert_eq!(fmt.pcm(), Some(Pcm::I16));
        assert_eq!(&w.chunk().unwrap().unwrap().id, b"LIST");
        let data = w.chunk().unwrap().unwrap();
        assert_eq!((&data.id, data.at, data.len), (b"data", 68, 8));
        // Read back, then on from there.
        assert_eq!(w.contents(&junk, 3).unwrap(), [0; 3]);
        assert!(w.contents(&data, 9).is_err());
        assert_eq!(w.chunk().unwrap(), None);
        w.go_on_at(24);
        assert_eq!(w.chunk().unwrap(), Some(f));
        assert_eq!(r.position(), f.at);
        assert!(WavChunks::open(Cursor::new(b"RIFF")).is_err());
        let rf64 = Cursor::new(file("an RF64"));
        assert!(WavChunks::open(rf64).unwrap().is_none());
    }

    #[test]
    fn what_a_header_says_of_its_sound() {
        assert_eq!(said_data(8, 8), Some(8));
        assert_eq!(said_data(8, 20), Some(8));
        for (said, room) in [(0, 8), (u32::MAX, 8), (u32::MAX, u64::MAX), (9, 8)] {
            assert_eq!(said_data(said, room), None, "{said} of {room}");
        }
        // The chunks after it, as far as they are chunks.
        let mut b = cue_chunks(&[WavCue {
            id: 1,
            at: 0,
            label: "One".into(),
        }]);
        let end = b.len() as u64;
        let of = |b: &[u8]| chunks_to(&mut Cursor::new(b), 0, b.len() as u64).unwrap();
        let ids: Vec<[u8; 4]> = of(&b).unwrap().iter().map(|c| c.id).collect();
        assert_eq!(ids, [*b"cue ", *b"LIST"]);
        assert!(marker_chunk_at(&mut Cursor::new(&b), 0).unwrap());
        assert!(!marker_chunk_at(&mut Cursor::new(&b), 4).unwrap());
        assert!(!marker_chunk_at(&mut Cursor::new(&b), end - 2).unwrap());
        assert_eq!(of(&b[..b.len() - 1]), None, "cut");
        b.extend_from_slice(&[0; 8]);
        assert_eq!(of(&b), None, "no id");
        assert_eq!(of(&[]), Some(Vec::new()));
    }
}
