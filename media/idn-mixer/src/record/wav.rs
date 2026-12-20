//! The track files: WAVs written (their format) and read, and markers after the sound.

use super::*;

/// A mono WAV being written, its header kept true as it grows.
pub(super) type WavOut = WavWriter<BufWriter<File>>;

pub(super) fn wav_out(path: &Path, rate: u32, format: Format) -> io::Result<WavOut> {
    WavWriter::create(path, format.pcm(), 1, rate)
}

/// A recording's track format (§M.34): fixed for the recording at its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Format {
    /// 32-bit float: no clipping above full scale.
    #[default]
    Float32,
    /// 24-bit PCM: three quarters of the size, what every editor opens.
    Pcm24,
}

impl Format {
    /// By its name in the desk's `record_format`.
    pub fn of(name: &str) -> Option<Format> {
        match name {
            "float32" => Some(Format::Float32),
            "pcm24" => Some(Format::Pcm24),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Format::Float32 => "float32",
            Format::Pcm24 => "pcm24",
        }
    }

    pub(super) fn pcm(self) -> Pcm {
        match self {
            Format::Float32 => Pcm::F32,
            Format::Pcm24 => Pcm::I24,
        }
    }

    /// Bytes a sample.
    pub fn bytes(self) -> u64 {
        self.pcm().bytes() as u64
    }
}

/// A WAV being read: its format and where its samples start.
pub struct WavIn {
    pub(super) file: io::BufReader<File>,
    /// Its path, for its length looked at again ([`WavIn::look`]).
    pub(super) path: PathBuf,
    pub channels: u16,
    pub rate: u32,
    /// 1: PCM (16, 24 or 32 bits); 3: IEEE float (32 bits).
    pub(super) format: u16,
    pub(super) bits: u16,
    pub(super) data_at: u64,
    /// Frames in the file, and the next one to read.
    pub frames: u64,
    pub(super) pos: u64,
}

impl WavIn {
    pub fn open(path: &Path) -> io::Result<WavIn> {
        let bad = |m: &str| idn_common::err::invalid_data(format!("{}: {m}", path.display()));
        let mut f = io::BufReader::with_capacity(1 << 18, File::open(path)?);
        let mut head = [0u8; 12];
        f.read_exact(&mut head)?;
        if &head[..4] != b"RIFF" || &head[8..12] != b"WAVE" {
            return Err(bad("not a WAV file"));
        }
        let (mut fmt, mut at) = (None, 12u64);
        loop {
            let mut ch = [0u8; 8];
            if f.read_exact(&mut ch).is_err() {
                return Err(bad("no data"));
            }
            let len = u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]) as u64;
            at += 8;
            match &ch[..4] {
                b"fmt " => {
                    // (A format chunk is a few dozen bytes: a file's claim of more isn't
                    // allocated.)
                    if len > 1024 {
                        return Err(bad("a format chunk too long"));
                    }
                    let mut b = vec![0u8; len as usize];
                    f.read_exact(&mut b)?;
                    if b.len() < 16 {
                        return Err(bad("a short format"));
                    }
                    let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
                    let mut format = u16_at(0);
                    // WAVE_FORMAT_EXTENSIBLE: the sub-format's first two bytes.
                    if format == 0xFFFE && b.len() >= 26 {
                        format = u16_at(24);
                    }
                    fmt = Some((
                        format,
                        u16_at(2),
                        u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
                        u16_at(14),
                    ));
                    if len % 2 == 1 {
                        f.seek(SeekFrom::Current(1))?;
                    }
                    at += len + len % 2;
                }
                b"data" => {
                    let (format, channels, rate, bits) =
                        fmt.ok_or_else(|| bad("data before its format"))?;
                    if !matches!((format, bits), (1, 16) | (1, 24) | (1, 32) | (3, 32))
                        || channels == 0
                    {
                        return Err(bad("not 16/24/32-bit PCM or 32-bit float"));
                    }
                    let frame = channels as u64 * bits as u64 / 8;
                    // A file still being written (or cut short) says less, or 0 / ~0.
                    let size = f.get_ref().metadata()?.len().saturating_sub(at);
                    let len = if len == 0 || len == 0xFFFF_FFFF || len > size {
                        size
                    } else {
                        len
                    };
                    return Ok(WavIn {
                        file: f,
                        path: path.to_owned(),
                        channels,
                        rate,
                        format,
                        bits,
                        data_at: at,
                        frames: len / frame,
                        pos: 0,
                    });
                }
                _ => {
                    f.seek(SeekFrom::Current((len + len % 2) as i64))?;
                    at += len + len % 2;
                }
            }
        }
    }

    /// One frame, bytes.
    pub(super) fn frame_bytes(&self) -> u64 {
        self.channels as u64 * self.bits as u64 / 8
    }

    /// Its length looked at again (§M.36): `by_size`, by the file's size (its header lags
    /// by up to 2 s while it is written, and stays behind when its desk stopped before it
    /// finished it), else as [`WavIn::open`] takes it. Kept as it was when the file can't
    /// be read now.
    pub(super) fn look(&mut self, by_size: bool) {
        if let Ok(n) = frames_now(&self.path, self.data_at, self.frame_bytes(), by_size) {
            self.frames = n;
        }
    }

    pub fn seek(&mut self, frame: u64) -> io::Result<()> {
        let frame = frame.min(self.frames);
        let bytes = self.frame_bytes();
        self.file
            .seek(SeekFrom::Start(self.data_at + frame * bytes))?;
        self.pos = frame;
        Ok(())
    }

    /// Up to `n` frames into `out` (one list per channel, appended): how many came.
    pub fn read(&mut self, n: usize, out: &mut [Vec<f32>]) -> io::Result<usize> {
        let n = (n as u64).min(self.frames.saturating_sub(self.pos)) as usize;
        let ch = self.channels as usize;
        let size = self.bits as usize / 8;
        let mut b = vec![0u8; n * ch * size];
        self.file.read_exact(&mut b)?;
        self.pos += n as u64;
        let fmt = idn_common::pcm::Pcm::of(size * 8, self.format == 3)
            .unwrap_or(idn_common::pcm::Pcm::I32);
        let mut all = Vec::with_capacity(n * ch);
        idn_common::pcm::read(fmt, false, &b, &mut all);
        for (k, v) in all.into_iter().enumerate() {
            if let Some(o) = out.get_mut(k % ch) {
                o.push(v);
            }
        }
        Ok(n)
    }
}

/// The frames of the WAV at `path` now, its sound from `data_at`, `frame` bytes a frame:
/// as [`WavIn::open`] takes them (its header; its size when that says nothing, or more
/// than there is); `by_size`, by its size, short of the marker chunks a finished track
/// has after the sound its header gives the end of (so a finished track's are its
/// header's).
pub(super) fn frames_now(path: &Path, data_at: u64, frame: u64, by_size: bool) -> io::Result<u64> {
    let mut f = File::open(path)?;
    let size = f.metadata()?.len().saturating_sub(data_at);
    let mut b = [0u8; 4];
    f.seek(SeekFrom::Start(data_at.saturating_sub(4)))?;
    f.read_exact(&mut b)?;
    let said = u64::from(u32::from_le_bytes(b));
    let told = said != 0 && said != 0xFFFF_FFFF && said <= size;
    let bytes = if !by_size {
        if told { said } else { size }
    } else if told && said < size && marker_chunk_at(&mut f, data_at + said + said % 2) {
        // (Its desk finished it and is writing its markers into it: its header is true.)
        said
    } else {
        size
    };
    Ok(bytes / frame.max(1))
}

/// Whether a marker chunk (`cue `, `LIST`) starts at `at` in `f`.
pub(super) fn marker_chunk_at(f: &mut File, at: u64) -> bool {
    let mut id = [0u8; 4];
    f.seek(SeekFrom::Start(at)).is_ok()
        && f.read_exact(&mut id).is_ok()
        && matches!(&id, b"cue " | b"LIST")
}
