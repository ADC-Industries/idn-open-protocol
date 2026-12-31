//! The sound a transcript is made of, read a stretch at a time: a recording's mix or one
//! of its tracks as the browser's player reads them ([`crate::play`]), a sound item from
//! its WAV or Ogg Opus file (an archived one's from the bucket), and any other sound file
//! or a video's sound tracks decoded by the media worker ([`crate::proxy::make::MediaTools`]).

use super::{OpenPcm, Part, Pcm, Subject};
use crate::play::source::{Bytes, OUT_RATE, Source, part};
use crate::play::{Pick, Session};
use crate::proxy::make::MediaTools;
use crate::server::LibraryServer;
use idn_common::code::Code;
use idn_common::media_worker::{Samples, UNREADABLE};
use idn_common::sync::LockOk as _;
use idn_voice_audio::{Decoder, ogg, packet_samples};
use std::io;
use std::path::Path;
use std::sync::{Arc, Weak};

/// How an item's file is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Wav,
    OggOpus,
    /// By the media worker: every other kind of file, and those two where they hold what
    /// the library doesn't decode itself.
    Worker,
}

/// The rate the media worker gives a file's sound at: whisper's own.
const WORKER_RATE: u32 = 16_000;

/// Seconds of sound read at once.
const CHUNK_S: u64 = 10;
/// What the library reads sound from itself, as refusals say it.
const READS: &str = "the library itself reads WAV and Ogg Opus sound files, the media worker \
                     the others";

/// The ending of library path `path`, in small letters.
fn ending(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// How the item at library path `path` is read, by its ending.
pub(crate) fn format_of(path: &str) -> Format {
    match ending(path).as_str() {
        "wav" => Format::Wav,
        "opus" | "ogg" => Format::OggOpus,
        _ => Format::Worker,
    }
}

/// How the file at `file` of library path `path` is read, looked at now, and its length
/// (ms) when its header says it: by the library where it can, else with `tools`, asked for
/// only then (that may start the worker); without any, why not.
pub(crate) fn way_of(
    path: &str,
    file: &Path,
    tools: impl FnOnce() -> Result<MediaTools, String>,
) -> Result<(Format, Option<u64>), String> {
    let why = match format_of(path) {
        Format::Worker => needs_worker(path),
        own => match check_file(file, own) {
            Ok(length) => return Ok((own, length)),
            Err(why) => why,
        },
    };
    match tools() {
        Ok(_) => Ok((Format::Worker, None)),
        Err(none) => Err(format!("{why}: {none}")),
    }
}

/// The refusal of sound track `k` of a file that has `n`.
pub(crate) fn no_track(k: usize, n: usize) -> String {
    format!("track: no sound track {k} in the file (it has {n}, numbered from 0)")
}

/// What is said of the item at library path `path`, which the library doesn't decode.
fn needs_worker(path: &str) -> String {
    let ext = ending(path);
    format!("a {} file (.{ext}): {READS}", ext.to_ascii_uppercase())
}

/// Whether the file at `path` is one the library reads as `format`, from its first bytes:
/// its length (ms) when its header says it; why not, else.
fn check_file(path: &Path, format: Format) -> Result<Option<u64>, String> {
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
        Format::Worker => Ok(None),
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
        Part::Item | Part::Stream(_) => {
            // (As the media worker counts them: the file's sound streams, from 0.)
            let stream = match s.part {
                Part::Stream(k) => k,
                _ => 0,
            };
            // (A file the library reads itself has one.)
            let only_first = |sound: Box<dyn Pcm>| match stream {
                0 => Ok(sound),
                k => Err(no_track(k, 1)),
            };
            let (path, archived) = {
                let ix = lib.index.lock_ok();
                let e = ix
                    .items
                    .get(&s.id)
                    .ok_or("the item was removed meanwhile")?;
                (e.path.clone(), e.archived.is_some())
            };
            let format = format_of(&path);
            if archived {
                let bytes = Bytes::Archived(lib.archived_source(&s.id)?);
                return own(format, bytes, &path).and_then(only_first);
            }
            // (Read now: not archived meanwhile.)
            lib.archive.note_read(&s.id);
            let file = lib
                .path_of(&s.id)
                .ok_or("its file isn't in the library's folder now")?;
            // (What the library can't read of a WAV or an Ogg file, the worker may.)
            let why = match own(format, Bytes::File(file.clone()), &path) {
                Ok(sound) => return only_first(sound),
                Err(why) => why,
            };
            let tools = match lib.transcripts.tools() {
                Ok(t) => t,
                Err(none) => return Err(format!("{why}: {none}")),
            };
            let samples = (tools.listen)(&file, stream, WORKER_RATE).map_err(|e| e.to_string())?;
            Ok(Box::new(FromWorker(samples)))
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

/// The file `bytes` of library path `path`, read by the library itself as `format`.
fn own(format: Format, bytes: Bytes, path: &str) -> Result<Box<dyn Pcm>, String> {
    Ok(match format {
        Format::Wav => Box::new(Chunked::new(WavRead::new(bytes)?)),
        Format::OggOpus => Box::new(Chunked::new(OpusRead::new(bytes)?)),
        Format::Worker => return Err(needs_worker(path)),
    })
}

/// A file's sound as the media worker gives it: from the file's start, so that a video's
/// sound that starts later than its picture has its times in the video.
struct FromWorker(Samples);

impl Pcm for FromWorker {
    fn rate(&self) -> u32 {
        WORKER_RATE
    }

    fn fill(&mut self, out: &mut [f32]) -> io::Result<usize> {
        (self.0)(out)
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
                match self.s.next().map_err(damaged)? {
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

/// A failure of a file's own bytes (not of the disk or the bucket), said as one of a file
/// that can't be read.
fn damaged(e: io::Error) -> io::Error {
    if e.kind() != io::ErrorKind::InvalidData {
        return e;
    }
    Code::Unsupported.io_as(e.kind(), format!("{UNREADABLE}: {e}"))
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
            return Err(unread(ogg::invalid("no OpusHead: not Ogg Opus")));
        }
        let tags = pages.packet().map_err(unread)?.unwrap_or_default();
        if !tags.starts_with(b"OpusTags") {
            return Err(unread(ogg::invalid("no OpusTags: not Ogg Opus")));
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

/// The longest Ogg page (bytes): its header, 255 lacing values, 255 × 255 bytes.
const PAGE_MOST: u64 = 27 + 255 + 255 * 255;
/// Bytes read at a time (in tests, a few pages' worth: pages over pieces' ends read).
const PIECE: u64 = if cfg!(test) { 4096 } else { 1 << 20 };

/// The granule position of the stream's last page (the samples to its end, its
/// pre-skip with them), read from the file's end: `None` when no page is found there.
fn last_granule(bytes: &Bytes, size: u64) -> io::Result<Option<u64>> {
    let from = size.saturating_sub(PAGE_MOST);
    let tail = bytes.read(from, size - from)?;
    Ok((0..tail.len().saturating_sub(26))
        .rev()
        .filter(|&i| &tail[i..i + 4] == b"OggS")
        .filter_map(|i| Some((i, ogg::page_at(&tail[i..]).ok()?)))
        .find(|(i, p)| i + p.bytes() == tail.len())
        .map(|(_, p)| p.granule)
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
    joiner: ogg::Joiner,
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
            joiner: ogg::Joiner::default(),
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
            if let Ok(page) = ogg::page_at(rest) {
                self.joiner.take(&page, |p| self.packets.push_back(p))?;
                self.pos += page.bytes();
                return Ok(true);
            }
            // (Not a whole page in what is read: more read, unless that was all.)
            let read_to = self.at + self.buf.len() as u64;
            if read_to >= self.size {
                return if rest.is_empty() {
                    Ok(false)
                } else if rest.len() < 27 || &rest[..4] != b"OggS" {
                    Err(ogg::invalid("not an Ogg page"))
                } else {
                    Err(ogg::invalid("a page cut short, or its CRC doesn't match"))
                };
            }
            if rest.len() as u64 >= PAGE_MOST {
                return Err(ogg::invalid("not an Ogg page, or its CRC doesn't match"));
            }
            let more = self.bytes.read(read_to, PIECE)?;
            if more.is_empty() {
                return Err(ogg::invalid("a page cut short"));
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
                .decode_mono(Some(p.as_slice()), false, &mut self.frame)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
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
