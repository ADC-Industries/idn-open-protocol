//! The sound a transcript is made of, read a stretch at a time: a recording's mix or one
//! of its tracks as the browser's player reads them ([`crate::play`]), a sound item from
//! its WAV or Ogg Opus file (an archived one's from the bucket).

use super::{OpenPcm, Part, Pcm, Subject};
use crate::play::source::{Bytes, OUT_RATE, Source, part};
use crate::play::{Pick, Session};
use crate::server::LibraryServer;
use idn_common::sync::LockOk as _;
use idn_voice_audio::{Decoder, ogg, packet_samples};
use std::io;
use std::path::Path;
use std::sync::{Arc, Weak};

/// What a sound item's file is, by its ending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Wav,
    OggOpus,
}

/// Seconds of sound read at once.
const CHUNK_S: u64 = 10;
/// What the library reads sound from, as refusals say it.
const READS: &str = "transcripts are made of WAV and Ogg Opus sound files (convert it first)";

/// The format of the sound item at library path `path`, by its ending; why not, for one
/// the library doesn't read.
pub(crate) fn format_of(path: &str) -> Result<Format, String> {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "wav" => Ok(Format::Wav),
        "opus" | "ogg" => Ok(Format::OggOpus),
        "" => Err(format!("a sound file of no known format: {READS}")),
        e => Err(format!("a {} file (.{e}): {READS}", e.to_ascii_uppercase())),
    }
}

/// Whether the file at `path` is one `format` reads, from its first bytes: its length
/// (ms) when its header says it; why not, else.
pub(crate) fn check_file(path: &Path, format: Format) -> Result<Option<u64>, String> {
    match format {
        Format::Wav => {
            let p = part(Bytes::File(path.to_owned()))
                .map_err(|e| format!("a WAV file it can't read ({e}): {READS}"))?;
            Ok((p.rate > 0).then(|| p.frames * 1000 / u64::from(p.rate)))
        }
        Format::OggOpus => {
            let head = Bytes::File(path.to_owned())
                .read(0, 128)
                .map_err(|e| format!("its file: {e}"))?;
            if head.len() < 4 || &head[..4] != b"OggS" {
                return Err(format!("not an Ogg file: {READS}"));
            }
            if !head.windows(8).any(|w| w == b"OpusHead") {
                return Err(format!(
                    "an Ogg file whose sound isn't Opus (Vorbis, FLAC…): {READS}"
                ));
            }
            Ok(None)
        }
    }
}

/// How subject `s` of the library `lib` is opened, when the transcriber's turn for it
/// comes.
pub(crate) fn opener(lib: Weak<LibraryServer>, s: Subject) -> OpenPcm {
    Box::new(move || {
        let lib = lib
            .upgrade()
            .ok_or_else(|| io::Error::other("the library has closed"))?;
        open(&lib, &s).map_err(io::Error::other)
    })
}

/// Subject `s`'s sound, opened now.
fn open(lib: &LibraryServer, s: &Subject) -> Result<Box<dyn Pcm>, String> {
    match s.part {
        Part::Item => {
            let (path, archived) = {
                let ix = lib.index.lock_ok();
                let e = ix
                    .items
                    .get(&s.id)
                    .ok_or("the item was removed meanwhile")?;
                (e.path.clone(), e.archived.is_some())
            };
            let format = format_of(&path)?;
            let bytes = if archived {
                Bytes::Archived(lib.archived_source(&s.id)?)
            } else {
                // (Read now: not archived meanwhile.)
                lib.archive.note_read(&s.id);
                Bytes::File(
                    lib.path_of(&s.id)
                        .ok_or("its file isn't in the library's folder now")?,
                )
            };
            Ok(match format {
                Format::Wav => Box::new(Chunked::new(WavRead::new(bytes)?)),
                Format::OggOpus => Box::new(Chunked::new(OpusRead::new(bytes)?)),
            })
        }
        Part::Mix | Part::Track(_) => {
            let (session, _) = lib.play_session(&s.id)?;
            let pick = match s.part {
                Part::Track(k) => Pick::Track(k),
                _ => Pick::Mix,
            };
            if session.channels(pick).is_none() {
                return Err("no such track in the recording now".into());
            }
            Ok(Box::new(Chunked::new(SessionRead::new(session, pick))))
        }
    }
}

/// A source of mono samples read a stretch at a time.
trait Stretches {
    fn rate(&self) -> u32;
    /// The next stretch; none at the end.
    fn next(&mut self) -> io::Result<Option<Vec<f32>>>;
}

/// [`Stretches`] as a [`Pcm`]: each fill as long as asked but at the end.
struct Chunked<S: Stretches> {
    s: S,
    buf: Vec<f32>,
    from: usize,
}

impl<S: Stretches> Chunked<S> {
    fn new(s: S) -> Chunked<S> {
        Chunked {
            s,
            buf: Vec::new(),
            from: 0,
        }
    }
}

impl<S: Stretches> Pcm for Chunked<S> {
    fn rate(&self) -> u32 {
        self.s.rate()
    }

    fn fill(&mut self, out: &mut [f32]) -> io::Result<usize> {
        let mut n = 0;
        while n < out.len() {
            if self.from >= self.buf.len() {
                match self.s.next()? {
                    Some(b) => {
                        self.buf = b;
                        self.from = 0;
                        continue;
                    }
                    None => break,
                }
            }
            let k = (out.len() - n).min(self.buf.len() - self.from);
            out[n..n + k].copy_from_slice(&self.buf[self.from..self.from + k]);
            self.from += k;
            n += k;
        }
        Ok(n)
    }
}

/// A WAV file (on the disk, or in the bucket by ranged reads) at its own rate, its
/// channels averaged.
struct WavRead {
    src: Source,
    at: u64,
}

impl WavRead {
    fn new(bytes: Bytes) -> Result<WavRead, String> {
        let p = part(bytes).map_err(|e| format!("a WAV file it can't read ({e}): {READS}"))?;
        let src = Source::new(vec![p]).map_err(|e| e.to_string())?;
        Ok(WavRead { src, at: 0 })
    }
}

impl Stretches for WavRead {
    fn rate(&self) -> u32 {
        self.src.rate
    }

    fn next(&mut self) -> io::Result<Option<Vec<f32>>> {
        let n = (u64::from(self.src.rate) * CHUNK_S).min(self.src.frames.saturating_sub(self.at));
        if n == 0 {
            return Ok(None);
        }
        let mut planes = self.src.read(self.at as i64, n as usize, 1)?;
        self.at += n;
        Ok(planes.pop())
    }
}

/// An Ogg Opus file decoded at 48 kHz, mono (a stereo stream mixed down): its pre-skip
/// dropped, ended where its last page says. Read a piece at a time, a page after another
/// (an archived one's by ranged reads from the bucket).
struct OpusRead {
    dec: Decoder,
    pages: OggPages,
    /// Samples still to drop (the pre-skip).
    skip: usize,
    /// Samples still to give, when the stream says its length.
    left: Option<u64>,
    frame: Vec<f32>,
}

impl OpusRead {
    fn new(bytes: Bytes) -> Result<OpusRead, String> {
        let unread = |e: io::Error| format!("not an Ogg Opus file it reads ({e}): {READS}");
        let size = bytes.size().map_err(|e| format!("its file: {e}"))?;
        let end = last_granule(&bytes, size).map_err(|e| format!("its file: {e}"))?;
        let mut pages = OggPages::new(bytes, size);
        let head = pages.packet().map_err(unread)?.unwrap_or_default();
        if head.len() < 19 || !head.starts_with(b"OpusHead") {
            return Err(unread(bad("no OpusHead: not Ogg Opus")));
        }
        let tags = pages.packet().map_err(unread)?.unwrap_or_default();
        if !tags.starts_with(b"OpusTags") {
            return Err(unread(bad("no OpusTags: not Ogg Opus")));
        }
        let channels = head[9];
        if !(1..=2).contains(&channels) {
            return Err(format!(
                "an Ogg Opus file of {channels} channels: one or two are read"
            ));
        }
        let pre_skip = u16::from_le_bytes([head[10], head[11]]);
        let dec = Decoder::new(channels == 2).map_err(|e| e.to_string())?;
        let left = end
            .filter(|&e| e > 0)
            .map(|e| e.saturating_sub(u64::from(pre_skip)));
        Ok(OpusRead {
            dec,
            pages,
            skip: usize::from(pre_skip),
            left,
            frame: Vec::new(),
        })
    }
}

/// A page's header flag: its first packet goes on from the page before.
const GOES_ON: u8 = 0x01;
/// The longest Ogg page (bytes): its header, 255 lacing values, 255 × 255 bytes.
const PAGE_MOST: u64 = 27 + 255 + 255 * 255;
/// Bytes read at a time (in tests, a few pages' worth: pages over pieces' ends read).
const PIECE: u64 = if cfg!(test) { 4096 } else { 1 << 20 };

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("ogg: {what}"))
}

/// An Ogg page at the start of `b`, whole and with its CRC right: its length, its header
/// flags, granule position and serial number. `None`: not one (yet: `b` may stop short).
fn page_at(b: &[u8]) -> Option<(usize, u8, u64, u32)> {
    if b.len() < 27 || &b[..4] != b"OggS" || b[4] != 0 {
        return None;
    }
    let n = usize::from(b[26]);
    let table = b.get(27..27 + n)?;
    let len = 27 + n + table.iter().map(|&v| usize::from(v)).sum::<usize>();
    let page = b.get(..len)?;
    let mut zeroed = page.to_vec();
    zeroed[22..26].fill(0);
    if ogg::crc32(&zeroed) != u32::from_le_bytes([page[22], page[23], page[24], page[25]]) {
        return None;
    }
    let mut g = [0u8; 8];
    g.copy_from_slice(&page[6..14]);
    let serial = u32::from_le_bytes([page[14], page[15], page[16], page[17]]);
    Some((len, page[5], u64::from_le_bytes(g), serial))
}

/// The granule position of the stream's last page (the samples to its end, its
/// pre-skip with them), read from the file's end: `None` when no page is found there.
fn last_granule(bytes: &Bytes, size: u64) -> io::Result<Option<u64>> {
    let from = size.saturating_sub(PAGE_MOST);
    let tail = bytes.read(from, size - from)?;
    Ok((0..tail.len().saturating_sub(26))
        .rev()
        .filter(|&i| &tail[i..i + 4] == b"OggS")
        .find_map(|i| page_at(&tail[i..]).filter(|p| i + p.0 == tail.len()))
        .map(|p| p.2)
        .filter(|&g| g != u64::MAX))
}

/// An Ogg stream's packets, read from its file a piece at a time. Refused: a page that
/// isn't one or whose CRC doesn't match, more than one stream.
struct OggPages {
    bytes: Bytes,
    size: u64,
    /// Where in the file `buf` starts.
    at: u64,
    buf: Vec<u8>,
    /// Where in `buf` the next page starts.
    pos: usize,
    /// A packet the last page went on with.
    part: Vec<u8>,
    serial: Option<u32>,
    packets: std::collections::VecDeque<Vec<u8>>,
}

impl OggPages {
    fn new(bytes: Bytes, size: u64) -> OggPages {
        OggPages {
            bytes,
            size,
            at: 0,
            buf: Vec::new(),
            pos: 0,
            part: Vec::new(),
            serial: None,
            packets: std::collections::VecDeque::new(),
        }
    }

    /// The next packet; none at the stream's end.
    fn packet(&mut self) -> io::Result<Option<Vec<u8>>> {
        while self.packets.is_empty() {
            if !self.page()? {
                return Ok(None);
            }
        }
        Ok(self.packets.pop_front())
    }

    /// The next page's packets taken: whether there was one.
    fn page(&mut self) -> io::Result<bool> {
        loop {
            let rest = &self.buf[self.pos..];
            if let Some((len, flags, _, serial)) = page_at(rest) {
                if *self.serial.get_or_insert(serial) != serial {
                    return Err(bad("more than one stream"));
                }
                if flags & GOES_ON == 0 {
                    self.part.clear();
                }
                let page = &rest[..len];
                let n = usize::from(page[26]);
                let mut at = 27 + n;
                for &v in &page[27..27 + n] {
                    self.part.extend_from_slice(&page[at..at + usize::from(v)]);
                    at += usize::from(v);
                    if v < 255 {
                        self.packets.push_back(std::mem::take(&mut self.part));
                    }
                }
                self.pos += len;
                return Ok(true);
            }
            // (Not a whole page in what is read: more read, unless that was all.)
            let read_to = self.at + self.buf.len() as u64;
            if read_to >= self.size {
                return if rest.is_empty() {
                    Ok(false)
                } else if rest.len() < 27 || &rest[..4] != b"OggS" {
                    Err(bad("not an Ogg page"))
                } else {
                    Err(bad("a page cut short, or its CRC doesn't match"))
                };
            }
            if rest.len() as u64 >= PAGE_MOST {
                return Err(bad("not an Ogg page, or its CRC doesn't match"));
            }
            let more = self.bytes.read(read_to, PIECE)?;
            if more.is_empty() {
                return Err(bad("a page cut short"));
            }
            self.buf.drain(..self.pos);
            self.at += self.pos as u64;
            self.pos = 0;
            self.buf.extend_from_slice(&more);
        }
    }
}

impl Stretches for OpusRead {
    fn rate(&self) -> u32 {
        OUT_RATE
    }

    fn next(&mut self) -> io::Result<Option<Vec<f32>>> {
        let mut out = Vec::new();
        let want = OUT_RATE as usize;
        while out.len() < want {
            if self.left == Some(0) {
                break;
            }
            let Some(p) = self.pages.packet()? else {
                break;
            };
            let n = packet_samples(&p).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "an Opus packet it can't read")
            })?;
            self.frame.resize(n, 0.0);
            self.dec
                .decode_mono(Some(p.as_slice()), false, &mut self.frame)?;
            let mut s = &self.frame[..];
            let d = self.skip.min(s.len());
            s = &s[d..];
            self.skip -= d;
            if let Some(l) = self.left.as_mut() {
                let k = (*l).min(s.len() as u64) as usize;
                s = &s[..k];
                *l -= k as u64;
            }
            out.extend_from_slice(s);
        }
        Ok((!out.is_empty()).then_some(out))
    }
}

/// A recording's mix or track as the browser's player reads it, at 48 kHz, mono.
struct SessionRead {
    session: Arc<Session>,
    pick: Pick,
    at: i64,
    end: i64,
}

impl SessionRead {
    fn new(session: Arc<Session>, pick: Pick) -> SessionRead {
        let end = (session.duration_ms.saturating_mul(u64::from(OUT_RATE)) / 1000) as i64;
        SessionRead {
            session,
            pick,
            at: 0,
            end,
        }
    }
}

impl Stretches for SessionRead {
    fn rate(&self) -> u32 {
        OUT_RATE
    }

    fn next(&mut self) -> io::Result<Option<Vec<f32>>> {
        let n = (i64::from(OUT_RATE) * CHUNK_S as i64).min(self.end - self.at);
        if n <= 0 {
            return Ok(None);
        }
        let mut planes = self
            .session
            .sound(self.pick, self.at, n as usize, 1)
            .map_err(io::Error::other)?;
        self.at += n;
        Ok(planes.pop())
    }
}
