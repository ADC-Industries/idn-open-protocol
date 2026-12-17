//! Multitrack recording and virtual soundcheck (spec/extensions/idn-mixer.md §M.13, M5):
//! each recorded channel's input as it came (before any of the desk's processing) to a
//! WAV file of its own, and a recording played back in place of the live inputs, so a
//! mix can be made with no one on stage.
//!
//! Files are mono WAVs at the desk's rate, 32-bit float or 24-bit PCM ([`Format`], fixed
//! for a recording at its start), one folder a recording, with a `session.json` naming
//! each track's channel and input, and the desk's settings at its start and its end
//! ([`DESK`], [`DESK_END`], as a snapshot holds them). They are written on a thread of
//! their own (the desk never waits for the disk), their headers brought up to date every
//! two seconds, so a crash or a power cut leaves files that open, all but the last
//! seconds. A file near 4 GB (about six hours of float) goes on in a second part. While it
//! records, the folder holds the library's growing mark (`recording.lock`). Playback reads
//! these, or any folder of WAVs (16/24/32-bit PCM or 32-bit float, any number of
//! channels: a console's own multitrack), its channels taken as desk inputs in order; a
//! section of it loops at another speed, its pitch kept ([`Transport::Section`], by
//! [`crate::stretch`]). A recording another desk is still making is followed as it grows
//! ([`Session::open_now`]): its length what every track has on the disk, looked at again
//! every [`LOOK_EVERY`], until its mark is gone or nothing of it changed for
//! [`GONE_AFTER`] (its desk stopped). A track its manifest names whose file isn't there
//! plays silence until the file comes. A recording's markers: [`markers`]; its waveform
//! data: [`peaks`]; its mix moves: [`moves`].

use crate::stretch::{SPEED_MAX, SPEED_MIN, Stretch};
use idn_common::pcm::Pcm;
use idn_common::sync::LockOk as _;
use idn_common::wav::WavWriter;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub mod edit;
#[cfg(test)]
mod edited_tests;
pub mod markers;
pub mod moves;
pub mod moving;
pub mod peaks;
#[cfg(test)]
mod section_tests;
#[cfg(test)]
mod setup_tests;

/// The data a WAV file part holds, at most (4 GB less room for its header; a whole number
/// of 3-byte and of 4-byte samples).
const PART_BYTES: u64 = 0xFFFF_0000;
/// The manifest in a recording's folder.
pub const SESSION: &str = "session.json";
/// The desk's settings as the recording started, as a snapshot holds them.
pub const DESK: &str = "desk.json";
/// The desk's settings as it stopped.
pub const DESK_END: &str = "desk-end.json";

/// A mono WAV being written, its header kept true as it grows.
type WavOut = WavWriter<BufWriter<File>>;

fn wav_out(path: &Path, rate: u32, format: Format) -> io::Result<WavOut> {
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

    fn pcm(self) -> Pcm {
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

/// A recording's set-up beyond its tracks: its format, the desk's name and its settings.
#[derive(Debug, Clone, Default)]
pub struct Setup {
    pub format: Format,
    /// The desk's name, in `session.json`.
    pub desk: Option<String>,
    /// The desk's settings now, as a snapshot holds them: written as [`DESK`].
    pub settings: Option<Vec<u8>>,
}

/// Each track's peaks being written (`None`: none, or dropped at an error), with its file.
type PeaksOut = Vec<Option<(PathBuf, peaks::PeaksWriter)>>;
/// Each track's WAV being written: its first part's path, the writer, the part it is on.
type TrackOuts = Vec<(PathBuf, WavOut, u32)>;

/// A WAV being read: its format and where its samples start.
pub struct WavIn {
    file: io::BufReader<File>,
    /// Its path, for its length looked at again ([`WavIn::look`]).
    path: PathBuf,
    pub channels: u16,
    pub rate: u32,
    /// 1: PCM (16, 24 or 32 bits); 3: IEEE float (32 bits).
    format: u16,
    bits: u16,
    data_at: u64,
    /// Frames in the file, and the next one to read.
    pub frames: u64,
    pos: u64,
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
    fn frame_bytes(&self) -> u64 {
        self.channels as u64 * self.bits as u64 / 8
    }

    /// Its length looked at again (§M.36): `by_size`, by the file's size (its header lags
    /// by up to 2 s while it is written, and stays behind when its desk stopped before it
    /// finished it), else as [`WavIn::open`] takes it. Kept as it was when the file can't
    /// be read now.
    fn look(&mut self, by_size: bool) {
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
fn frames_now(path: &Path, data_at: u64, frame: u64, by_size: bool) -> io::Result<u64> {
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
fn marker_chunk_at(f: &mut File, at: u64) -> bool {
    let mut id = [0u8; 4];
    f.seek(SeekFrom::Start(at)).is_ok()
        && f.read_exact(&mut id).is_ok()
        && matches!(&id, b"cue " | b"LIST")
}

/// The folders of the recordings this program is making now, each as given and as the
/// file system names it: a desk never follows one of its own (§M.36).
static MAKING: Mutex<Vec<(PathBuf, PathBuf)>> = Mutex::new(Vec::new());

fn canonical(dir: &Path) -> PathBuf {
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned())
}

/// The recording in `dir` is being made by this program (`on`: from its growing mark to
/// the mark let go), or no more.
fn making(dir: &Path, on: bool) {
    let canon = canonical(dir);
    let mut m = MAKING.lock_ok();
    m.retain(|(d, c)| d != dir && *c != canon);
    if on {
        m.push((dir.to_owned(), canon));
    }
}

/// Whether a desk of this program is making the recording in `dir`.
pub fn made_here(dir: &Path) -> bool {
    let canon = canonical(dir);
    MAKING
        .lock_ok()
        .iter()
        .any(|(d, c)| d == dir || *c == canon)
}

/// The growing mark let go, and the recording made here no more.
fn let_go(dir: &Path) -> io::Result<()> {
    let r = idn_library::recording::clear_growing(dir);
    making(dir, false);
    r
}

/// A track to record: a desk input, and the channel it is recorded for.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    /// The desk input (from 0).
    pub input: usize,
    /// The channel (from 1) and its name, for the file's name and the session.
    pub channel: usize,
    pub name: String,
}

/// A recording under way; stopped (its files finished) when dropped or with
/// [`Recorder::stop`].
pub struct Recorder {
    pub dir: PathBuf,
    pub tracks: Vec<Track>,
    started: Instant,
    rate: u32,
    format: Format,
    tx: Option<SyncSender<Vec<Vec<f32>>>>,
    /// Blocks' buffers the writer is done with, filled again by [`push`](Self::push): no
    /// allocation per block on the desk's clock.
    spare: Receiver<Vec<Vec<f32>>>,
    frames: Arc<AtomicU64>,
    /// Frames handed to the writer (blocks dropped not counted): the sample the files are
    /// at once it has written them, where a marker placed now goes.
    queued: AtomicU64,
    /// The site time of the first sample, ns ([`NO_TIME`]: none, or not yet).
    site_start: Arc<AtomicI64>,
    /// Its markers (§M.13).
    pub markers: Arc<markers::Store>,
    dropped: Arc<AtomicU64>,
    error: Arc<Mutex<Option<String>>>,
    /// The writer ended (at an error): set before it lets go of the queues.
    ended: Arc<AtomicBool>,
    /// The writer, giving back the tracks' peaks to be finished.
    thread: Option<std::thread::JoinHandle<PeaksOut>>,
}

/// No site time.
const NO_TIME: i64 = i64::MIN;

/// A file's name from a channel's: what a file system takes everywhere.
fn file_safe(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " -_.()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    t.trim().trim_matches('.').to_owned()
}

impl Recorder {
    /// Starts recording `tracks` at `rate`, in blocks of `block` frames, into a new folder
    /// `name` (or the date and time) under `root`, as float with no desk settings.
    pub fn start(
        root: &Path,
        name: Option<&str>,
        tracks: Vec<Track>,
        rate: u32,
        block: usize,
    ) -> io::Result<Recorder> {
        Recorder::start_with(root, name, tracks, rate, block, &Setup::default())
    }

    /// [`Recorder::start`] as `setup` says. In this order: `session.json`, the growing
    /// mark, the desk's settings, the track files.
    pub fn start_with(
        root: &Path,
        name: Option<&str>,
        tracks: Vec<Track>,
        rate: u32,
        block: usize,
        setup: &Setup,
    ) -> io::Result<Recorder> {
        if tracks.is_empty() {
            return Err(idn_common::err::invalid_input("no channels to record"));
        }
        let stamp = idn_open_protocol::localtime::now().stamp();
        let base = name
            .map(file_safe)
            .filter(|n| !n.is_empty())
            .unwrap_or(stamp);
        let mut dir = root.join(&base);
        let mut k = 2;
        while dir.exists() {
            dir = root.join(format!("{base} ({k})"));
            k += 1;
        }
        std::fs::create_dir_all(&dir)?;
        let files: Vec<String> = tracks
            .iter()
            .map(|t| format!("{:02} {}.wav", t.channel, file_safe(&t.name)))
            .collect();
        let mut session = json!({
            "rate": rate,
            "format": setup.format.name(),
            "started": idn_open_protocol::localtime::now().stamp(),
            "start_site_ns": null,
            "tracks": tracks.iter().zip(&files).map(|(t, f)| json!({
                "channel": t.channel, "name": t.name, "input": t.input + 1, "file": f,
            })).collect::<Vec<_>>(),
        });
        if let Some(d) = &setup.desk {
            session["desk"] = json!(d);
        }
        idn_common::fsutil::write_atomic(
            &dir.join(SESSION),
            &serde_json::to_vec_pretty(&session).unwrap_or_default(),
        )?;
        // Growing from before its first track is made: the library leaves it alone.
        idn_library::recording::mark_growing(&dir)?;
        making(&dir, true);
        let made = Recorder::make_files(&dir, &files, rate, setup);
        let (outs, peaks) = match made {
            Ok(m) => m,
            Err(e) => {
                let _ = let_go(&dir);
                return Err(e);
            }
        };
        // The site time of its first sample into `session.json`, by the writer once that
        // sample is written (the desk's clock takes it, with the first block).
        let site_start = Arc::new(AtomicI64::new(NO_TIME));
        let note_start: Box<dyn FnOnce() + Send> = {
            let (site, path, mut session) = (site_start.clone(), dir.join(SESSION), session);
            Box::new(move || {
                let ns = site.load(Ordering::Acquire);
                if ns != NO_TIME {
                    session["start_site_ns"] = json!(ns);
                    let b = serde_json::to_vec_pretty(&session).unwrap_or_default();
                    let _ = idn_common::fsutil::write_atomic(&path, &b);
                }
            })
        };
        // 4 s of blocks waiting at most, whatever their size (the disk stalling that long
        // drops blocks, counted, rather than holding up the desk).
        let depth = (4 * rate as usize / block.max(1)).max(64);
        let (tx, rx) = sync_channel::<Vec<Vec<f32>>>(depth);
        let (back, spare) = sync_channel::<Vec<Vec<f32>>>(depth);
        // Blocks made here, ahead, as many as can wait: the clock thread only ever takes a
        // spare (made on it while none had come back yet, 64 against a queue of 1500; a bug
        // round).
        for _ in 0..depth {
            // (Each its own capacity: a cloned empty Vec keeps none.)
            let b = (0..tracks.len())
                .map(|_| Vec::with_capacity(block))
                .collect();
            let _ = back.try_send(b);
        }
        let frames = Arc::new(AtomicU64::new(0));
        let error = Arc::new(Mutex::new(None));
        let ended = Arc::new(AtomicBool::new(false));
        let (fr, er, en, format) = (frames.clone(), error.clone(), ended.clone(), setup.format);
        let thread = std::thread::Builder::new()
            .name("idn-mixer-record".into())
            .spawn(move || {
                let mut peaks = peaks;
                let files = Files {
                    outs,
                    peaks: &mut peaks,
                    rate,
                    format,
                };
                write_loop(rx, back, files, &fr, &er, &en, Some(note_start));
                peaks
            });
        let thread = match thread {
            Ok(t) => t,
            Err(e) => {
                let _ = let_go(&dir);
                return Err(e);
            }
        };
        Ok(Recorder {
            markers: Arc::new(markers::Store::new(dir.clone(), rate)),
            dir,
            tracks,
            started: Instant::now(),
            rate,
            format: setup.format,
            tx: Some(tx),
            spare,
            frames,
            queued: AtomicU64::new(0),
            site_start,
            dropped: Arc::new(AtomicU64::new(0)),
            error,
            ended,
            thread: Some(thread),
        })
    }

    /// This block of the desk's inputs: the recorded ones' samples queued for the writer.
    pub fn push(&self, inputs: &[Vec<f32>]) {
        self.push_except(inputs, &[]);
    }

    /// [`Recorder::push`], silence written for the channels marked in `quiet` (by channel,
    /// from 0): those for the musicians' ears only (§M.32) never reach a recording.
    pub fn push_except(&self, inputs: &[Vec<f32>], quiet: &[bool]) {
        let Some(tx) = &self.tx else { return };
        // The writer gone (it stopped at an error): nothing more taken, filled or freed on
        // the clock (each block freed one of the spares it had given
        // back, until none was left). None spare: every block is waiting for the writer
        // (the queue full), so this one is dropped, counted, as a full queue drops it
        // (nothing made on the clock thread).
        if self.ended.load(Ordering::Acquire) {
            return;
        }
        let mut block = match self.spare.try_recv() {
            Ok(b) => b,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        block.resize_with(self.tracks.len(), Vec::new);
        let n = inputs.first().map_or(0, Vec::len);
        for (b, t) in block.iter_mut().zip(&self.tracks) {
            b.clear();
            match inputs.get(t.input) {
                Some(_) if quiet.get(t.channel.wrapping_sub(1)) == Some(&true) => {
                    b.resize(n, 0.0);
                }
                Some(v) => b.extend_from_slice(v),
                None => {}
            }
        }
        let n = block.first().map_or(0, Vec::len) as u64;
        if self.queued.load(Ordering::Relaxed) == 0 {
            // The first block: the site time of its first sample (now, less the block).
            let ns = idn_open_protocol::node::clock::site_now().map(|t| {
                let t = t - i128::from(n) * 1_000_000_000 / i128::from(self.rate.max(1));
                t.clamp(i128::from(i64::MIN) + 1, i128::from(i64::MAX)) as i64
            });
            self.site_start
                .store(ns.unwrap_or(NO_TIME), Ordering::Release);
        }
        match tx.try_send(block) {
            Ok(()) => {
                self.queued.fetch_add(n, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// The sample the recording is at: the frames handed to its writer (a marker placed
    /// now goes here).
    pub fn position(&self) -> u64 {
        self.queued.load(Ordering::Relaxed)
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// The site time of its first sample, ns (TAI since the PTP epoch): `None` when the
    /// desk had no site clock then, or before it has a sample.
    pub fn start_site_ns(&self) -> Option<i64> {
        let ns = self.site_start.load(Ordering::Acquire);
        (ns != NO_TIME).then_some(ns)
    }

    /// Where it is: its folder, length, size, blocks dropped and any error.
    pub fn status(&self) -> Value {
        let frames = self.frames.load(Ordering::Relaxed);
        json!({
            "folder": self.dir.file_name().map(|n| n.to_string_lossy().into_owned()),
            "path": self.dir.to_string_lossy(),
            "seconds": frames as f64 / self.rate as f64,
            "running_s": self.started.elapsed().as_secs_f64(),
            "bytes": frames * self.format.bytes() * self.tracks.len() as u64,
            "format": self.format.name(),
            "tracks": self.tracks.len(),
            "dropped_blocks": self.dropped.load(Ordering::Relaxed),
            "error": *self.error.lock_ok(),
            "start_site_ns": self.start_site_ns(),
            "markers": self.markers.markers(),
        })
    }

    /// Finishes its files, its markers written into them: the status at the end.
    pub fn stop(self) -> Value {
        self.stop_with(None)
    }

    /// Finishes it, in this order: its tracks, their markers, their peaks, `desk_end` (the
    /// desk's settings now) as [`DESK_END`], and the growing mark let go last. The status
    /// at the end.
    pub fn stop_with(mut self, desk_end: Option<&[u8]>) -> Value {
        let peaks = self.finish();
        let mut st = self.status();
        if let Err(e) = markers::finish(&self.markers) {
            st["markers_error"] = json!(e.to_string());
        }
        finish_peaks(peaks);
        if let Some(b) = desk_end
            && let Err(e) = idn_common::fsutil::write_atomic(&self.dir.join(DESK_END), b)
        {
            st["desk_error"] = json!(e.to_string());
        }
        if let Err(e) = let_go(&self.dir) {
            st["lock_error"] = json!(e.to_string());
        }
        st
    }

    /// The writer ended, its files finished: the tracks' peaks it gives back.
    fn finish(&mut self) -> PeaksOut {
        self.tx = None;
        self.thread
            .take()
            .and_then(|t| t.join().ok())
            .unwrap_or_default()
    }

    /// Its folder made ready: each track's file and peaks.
    fn make_files(
        dir: &Path,
        files: &[String],
        rate: u32,
        setup: &Setup,
    ) -> io::Result<(TrackOuts, PeaksOut)> {
        if let Some(b) = &setup.settings {
            idn_common::fsutil::write_atomic(&dir.join(DESK), b)?;
        }
        let mut outs = Vec::new();
        let mut pk = Vec::new();
        for f in files {
            let path = dir.join(f);
            outs.push((path.clone(), wav_out(&path, rate, setup.format)?, 1u32));
            // (No peaks is no reason not to record: `peaks_make` makes them after.)
            let p = peaks::path_for(&path);
            pk.push(match peaks::PeaksWriter::create(&p, rate) {
                Ok(w) => Some((p, w)),
                Err(e) => {
                    peaks_failed(&p, &e);
                    None
                }
            });
        }
        Ok((outs, pk))
    }
}

impl Drop for Recorder {
    /// Not stopped (its desk gone): its tracks and peaks finished, the growing mark let go.
    fn drop(&mut self) {
        if self.thread.is_some() {
            finish_peaks(self.finish());
            let _ = let_go(&self.dir);
        }
    }
}

/// A track's peaks given up: said once, the file taken away (`peaks_make` makes it later).
fn peaks_failed(path: &Path, e: &io::Error) {
    idn_open_protocol::log::log(&format!(
        "mixer: recording: {}: no waveform data ({e})",
        path.display()
    ));
    let _ = std::fs::remove_file(path);
}

/// The tracks' peaks finished, their lengths in their headers.
fn finish_peaks(peaks: PeaksOut) {
    for (p, w) in peaks.into_iter().flatten() {
        if let Err(e) = w.finish() {
            peaks_failed(&p, &e);
        }
    }
}

/// A recording's files as its writer has them: each track's WAV (its path, the part it
/// is on), each track's peaks, their rate and format.
struct Files<'a> {
    outs: TrackOuts,
    peaks: &'a mut PeaksOut,
    rate: u32,
    format: Format,
}

/// The writer: blocks to their files (and each track's peaks), headers up to date every
/// 2 s, a new part near 4 GB; `first` once the first block is written.
fn write_loop(
    rx: Receiver<Vec<Vec<f32>>>,
    back: SyncSender<Vec<Vec<f32>>>,
    files: Files<'_>,
    frames: &AtomicU64,
    error: &Mutex<Option<String>>,
    ended: &AtomicBool,
    mut first: Option<Box<dyn FnOnce() + Send>>,
) {
    let Files {
        mut outs,
        peaks,
        rate,
        format,
    } = files;
    let mut synced = Instant::now();
    let fail = |e: io::Error| *error.lock_ok() = Some(e.to_string());
    let mut stopped = false;
    loop {
        let block = match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(b) => Some(b),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if let Some(block) = block {
            let n = block.first().map_or(0, Vec::len) as u64;
            let tracks = outs.iter_mut().zip(&block).zip(peaks.iter_mut());
            for (((path, w, part), samples), pk) in tracks {
                if w.data_bytes() + samples.len() as u64 * format.bytes() > PART_BYTES {
                    if let Err(e) = w.sync() {
                        fail(e);
                    }
                    *part += 1;
                    let stem = path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let next = path.with_file_name(format!("{stem} part {part}.wav"));
                    match wav_out(&next, rate, format) {
                        Ok(n) => *w = n,
                        Err(e) => {
                            fail(e);
                            stopped = true;
                            break;
                        }
                    }
                }
                if let Err(e) = w.write(samples) {
                    fail(e);
                    stopped = true;
                    break;
                }
                // (A peaks file that fails is dropped, never the recording.)
                if let Some((p, pw)) = pk
                    && let Err(e) = pw.push(samples)
                {
                    peaks_failed(p, &e);
                    *pk = None;
                }
            }
            if stopped {
                // The recording ends at the first error (a full disk, a part that couldn't
                // be made): it went on with some tracks short and others whole, or past
                // a WAV's 4 GB, the tracks no longer lined up.
                for (_, w, _) in &mut outs {
                    let _ = w.sync();
                }
                break;
            }
            frames.fetch_add(n, Ordering::Relaxed);
            let _ = back.try_send(block);
            if let Some(f) = first.take() {
                f();
            }
        }
        if synced.elapsed() >= Duration::from_secs(2) {
            for (_, w, _) in &mut outs {
                if let Err(e) = w.sync() {
                    fail(e);
                }
            }
            synced = Instant::now();
        }
    }
    for (_, w, _) in &mut outs {
        if let Err(e) = w.sync() {
            fail(e);
        }
    }
    // (Before the queues go, with the function's end: the clock sees it first.)
    ended.store(true, Ordering::Release);
}

/// The recordings under `root`, newest first: each folder's name, start, length, tracks.
pub fn recordings(root: &Path) -> Vec<Value> {
    recordings_by_time(root)
        .into_iter()
        .map(|(_, v)| v)
        .collect()
}

/// [`recordings`] with each folder's time, to be listed with another place's.
pub fn recordings_by_time(root: &Path) -> Vec<(std::time::SystemTime, Value)> {
    let mut list: Vec<(std::time::SystemTime, Value)> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir() && !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|e| {
            let dir = e.path();
            let facts = idn_library::recording::facts(&dir);
            let growing = facts["growing"] == true;
            let (tracks, seconds) = match Session::open(&dir) {
                Ok(s) => (s.labels(), s.frames as f64 / s.rate.max(1) as f64),
                // One being made, its files not yet read as a finished one's are: listed
                // by its manifest, as long as its files say so far.
                Err(_) if growing => (
                    facts["tracks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|t| t["name"].as_str().unwrap_or("").to_owned())
                        .collect(),
                    facts["seconds"].as_f64().unwrap_or(0.0),
                ),
                Err(_) => return None,
            };
            // The site time of its first sample, when the desk had the site clock.
            let start = std::fs::read(dir.join(SESSION))
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .map_or(Value::Null, |v| v["start_site_ns"].clone());
            let modified = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            Some((
                modified,
                json!({
                    "name": e.file_name().to_string_lossy(),
                    "seconds": seconds,
                    "tracks": tracks,
                    "channels": facts["tracks"],
                    "growing": growing,
                    "bytes": facts["bytes"],
                    "format": facts["format"],
                    "start": facts["start"],
                    "start_site_ns": start,
                    "markers": markers::listing(&dir),
                    "peaks": has_peaks(&dir),
                    "moves": dir.join(moves::FILE).is_file(),
                    "mixes": moves::listing(&dir, None),
                    "edits": edit::listing(&dir, None),
                }),
            ))
        })
        .collect();
    list.sort_by_key(|x| std::cmp::Reverse(x.0));
    list
}

/// The tracks of the recording in `dir`, each with its number and its first file: by its
/// `session.json`, each track's channel; else its WAV files by name, numbered from 1.
pub fn track_files(dir: &Path) -> io::Result<Vec<(usize, PathBuf)>> {
    if let Ok(b) = std::fs::read(dir.join(SESSION)) {
        let v: Value = serde_json::from_slice(&b).map_err(idn_common::err::invalid_data)?;
        let mut out = Vec::new();
        for t in v["tracks"].as_array().into_iter().flatten() {
            let file = t["file"].as_str().unwrap_or("");
            // A file in the session's folder only.
            if file.is_empty() || file.contains(['/', '\\', ':', '\0']) || file == ".." {
                continue;
            }
            let n = t["channel"].as_u64().map_or(out.len() + 1, |n| n as usize);
            out.push((n, dir.join(file)));
        }
        return Ok(out);
    }
    let mut wavs: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("wav")))
        .filter(|p| !later_part(p))
        .collect();
    wavs.sort();
    Ok(wavs
        .into_iter()
        .enumerate()
        .map(|(i, p)| (i + 1, p))
        .collect())
}

/// Whether every track of the recording in `dir` has its peaks file.
pub fn has_peaks(dir: &Path) -> bool {
    track_files(dir)
        .is_ok_and(|t| !t.is_empty() && t.iter().all(|(_, f)| peaks::path_for(f).is_file()))
}

/// A block of a recording: each desk input it plays to, with its samples.
pub type Block = Vec<(usize, Vec<f32>)>;

/// A track as its parts: the file and the `<stem> part 2.wav`, `part 3`… the writer goes
/// on in near 4 GB (else only the first is played, a long service stopping there), read
/// as one.
pub struct Parts {
    parts: Vec<WavIn>,
    at: usize,
    pub channels: u16,
    pub rate: u32,
    pub frames: u64,
}

impl Parts {
    /// `path` and the parts after it that exist (with its channels and rate).
    pub fn open(path: &Path) -> io::Result<Parts> {
        let first = WavIn::open(path)?;
        let (channels, rate) = (first.channels, first.rate);
        let mut parts = vec![first];
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        for n in 2.. {
            let next = path.with_file_name(format!("{stem} part {n}.wav"));
            match WavIn::open(&next) {
                Ok(w) if w.channels == channels && w.rate == rate => parts.push(w),
                _ => break,
            }
        }
        let frames = parts.iter().map(|w| w.frames).sum();
        Ok(Parts {
            parts,
            at: 0,
            channels,
            rate,
            frames,
        })
    }

    pub fn seek(&mut self, mut frame: u64) -> io::Result<()> {
        let last = self.parts.len().saturating_sub(1);
        for (i, w) in self.parts.iter_mut().enumerate() {
            if frame < w.frames || i == last {
                self.at = i;
                return w.seek(frame);
            }
            frame -= w.frames;
        }
        Ok(())
    }

    /// Up to `n` frames into `out`, across parts: how many came. At the end of the last
    /// part it stays there (a track being made goes on in it, or in a part still to come).
    pub fn read(&mut self, n: usize, out: &mut [Vec<f32>]) -> io::Result<usize> {
        let mut got = 0;
        while got < n && self.at < self.parts.len() {
            let k = self.parts[self.at].read(n - got, out)?;
            got += k;
            if got < n {
                if self.at + 1 >= self.parts.len() {
                    break;
                }
                self.at += 1;
                self.parts[self.at].seek(0)?;
            }
        }
        Ok(got)
    }

    /// Its length looked at again (§M.36): its new parts found first (a part after
    /// another means that one is whole), then the last part's length (every part's once
    /// it is no longer `growing`) as [`WavIn::look`] takes it, `by_size` or not.
    fn look(&mut self, growing: bool, by_size: bool) {
        let last = self.parts.len().saturating_sub(1);
        let first = self.parts[0].path.clone();
        let stem = first
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        while self.parts.len() < PARTS_MAX {
            let next = first.with_file_name(format!("{stem} part {}.wav", self.parts.len() + 1));
            match WavIn::open(&next) {
                Ok(w) if w.channels == self.channels && w.rate == self.rate => self.parts.push(w),
                _ => break,
            }
        }
        let from = if growing { last } else { 0 };
        for w in &mut self.parts[from..] {
            w.look(by_size);
        }
        self.frames = self.parts.iter().map(|w| w.frames).sum();
    }
}

/// Parts of one track looked for, at most.
const PARTS_MAX: usize = 1000;

/// `"<stem> part N"` (N from 2) beside a `<stem>.wav`: a later part of that track, not a
/// track of its own (one with no first part is a track: another recorder's "Bass part
/// 2.wav" was hidden).
fn later_part(p: &Path) -> bool {
    let Some(stem) = p.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
        return false;
    };
    stem.rsplit_once(" part ").is_some_and(|(base, n)| {
        n.parse::<u32>().is_ok_and(|n| n >= 2) && p.with_file_name(format!("{base}.wav")).exists()
    })
}

/// A recording another desk is making is taken as ended once nothing of it changed for
/// this long (§M.36): no file of it written (its desk writes its tracks as they come and
/// brings their headers up to date every two seconds, whatever comes) and its growing
/// mark not touched (the Node keeping a mirror of one touches it every two seconds,
/// whatever its source does). Well above those and a slow disk's pause; well under the
/// library's own rule for a mark a stopped desk left ([`idn_library::recording::STALE`]),
/// which keeps a recording out of a backup.
pub const GONE_AFTER: Duration = Duration::from_secs(10);

/// Whether the recording in `dir` is being made now, as a desk that follows it takes it
/// (§M.36): its growing mark there, and the mark or a file of it changed within
/// [`GONE_AFTER`].
pub fn being_made(dir: &Path) -> bool {
    idn_library::recording::changed_within(dir, GONE_AFTER)
}

/// Whether the recording in `dir` was left by a desk that stopped before it finished it:
/// its growing mark still there, nothing of it changed within [`GONE_AFTER`]. Its
/// tracks' headers may say less than they hold.
fn left_unfinished(dir: &Path) -> bool {
    dir.join(idn_library::recording::LOCK).is_file() && !being_made(dir)
}

/// A track of a recording to play: its file, as its parts (`None` while the file isn't
/// there: silent), and the desk input each of its channels plays to.
struct TrackIn {
    /// Its file's name, as the manifest gives it, and its path.
    file: String,
    path: PathBuf,
    parts: Option<Parts>,
    map: Vec<usize>,
    /// The frame its file is at, when it is read by an edit list's regions (`None`: not
    /// known, sought before the next read).
    next: Option<u64>,
    /// Its number: the manifest's `channel` (as its waveform data and its exports have
    /// it), else its place in the folder from 1. An edit list's lanes go by it.
    number: u32,
}

/// What a stretched region's stretcher is fed: `feed(from, into)` fills `into` (a list
/// a channel, silence) with what it is fed from frame `from` on (`from` below 0: before
/// the start of it). Only the region's own recording: past its edges its own first and
/// last samples repeated ([`Ends`]), never what is around it in the recording.
type Feed<'a> = dyn FnMut(i64, &mut [Vec<f32>]) -> io::Result<()> + 'a;

/// A region's place in what a group's stretcher is fed (frames of the group before the
/// stretch): where it starts and ends, how far before and after its ends are repeated,
/// and how far its recording lies from its place.
type Span = (i64, i64, i64, i64, i64);

/// How much output a stretcher makes and throws away before a stretched region's first
/// sample when it starts afresh, in the stretcher's own frame lengths.
const STRETCH_LEAD_FRAMES: usize = 2;

/// A time-stretched region of an edit list being played (§M.37): its stretcher, where
/// on the timeline its next frame goes, and the frame it is fed next.
///
/// The stretcher starts a little ahead of the region, and is fed past both its edges
/// what the region's own first and last samples make when they go on (repeated: see
/// [`Ends`]): its frames at the region's edges then hold sound all through, as in its
/// middle, so its output is the region's sound from the first sample to the last and
/// the fades put on it after are heard in full. Nothing from outside the region is fed,
/// so nothing cut away comes back. (Started cold on the region's first sample, the
/// frames that reach over its edges into silence come out late at one edge and short at
/// the other, by an amount that goes with the speed.)
struct Runner {
    sx: Stretch,
    next: Option<u64>,
    src: i64,
    /// Output frames still to be thrown away before the region's sound.
    lead: usize,
    input: Vec<Vec<f32>>,
    made: Vec<Vec<f32>>,
    spare: Vec<Vec<f32>>,
}

impl Runner {
    fn new(channels: usize, rate: u32) -> Runner {
        Runner {
            sx: Stretch::new(channels, rate),
            next: None,
            src: 0,
            lead: 0,
            input: vec![Vec::new(); channels],
            made: vec![Vec::new(); channels],
            spare: vec![Vec::new(); channels],
        }
    }

    /// The stretcher's frame length.
    fn frame_len(&self) -> usize {
        self.sx.latency() + self.sx.hop()
    }

    /// The output frames made ahead of a region's sound when it starts afresh.
    fn lead_frames(&self) -> usize {
        STRETCH_LEAD_FRAMES * self.frame_len()
    }

    /// How far past a region's edges (frames of what it is fed) the stretcher reads at
    /// most, at any speed.
    fn reach(&self) -> u64 {
        (self.lead_frames() as f64 * SPEED_MAX).ceil() as u64
    }

    /// The stretched sound for the `k` timeline frames from `a` (a list a channel): on
    /// from where it was when `a` is where it stopped, else afresh at `ratio` with frame
    /// `first` of what it is fed at `a`.
    fn pull(
        &mut self,
        a: u64,
        k: usize,
        ratio: f64,
        first: u64,
        feed: &mut Feed<'_>,
    ) -> io::Result<&[Vec<f32>]> {
        if self.next != Some(a) {
            self.sx.set_speed(ratio);
            self.sx.reset();
            // (Output frame `lead` plays input frame `lead × speed`: that one is `first`.)
            self.lead = self.lead_frames();
            let back = (self.lead as f64 * self.sx.speed()).round() as i64;
            self.src = i64::try_from(first).unwrap_or(i64::MAX) - back;
        }
        for m in &mut self.made {
            m.clear();
            m.resize(k, 0.0);
        }
        let mut off = 0;
        while off < k {
            let room = if self.lead > 0 { self.lead } else { k - off };
            let want = self.sx.wanted(room);
            for i in &mut self.input {
                i.clear();
                i.resize(want, 0.0);
            }
            if want > 0 {
                feed(self.src, &mut self.input)?;
            }
            self.src += want as i64;
            let got = if self.lead > 0 {
                for s in &mut self.spare {
                    s.resize(room, 0.0);
                }
                let got = self.sx.process(&self.input, &mut self.spare[..]);
                self.lead -= got;
                got
            } else {
                let mut dst: Vec<&mut [f32]> =
                    self.made.iter_mut().map(|m| &mut m[off..]).collect();
                let got = self.sx.process(&self.input, &mut dst[..]);
                off += got;
                got
            };
            if got == 0 && want == 0 {
                // (Not reached: it was given what it asked for.)
                break;
            }
        }
        self.next = Some(a + k as u64);
        Ok(&self.made)
    }
}

/// What a stretched region is fed past its edges, a list a channel: a stretch of its
/// own first samples (`head`), repeated back before its start, and of its last
/// (`tail`), repeated on after its end. Each is as long as the repeat that goes on most
/// smoothly from the edge ([`repeat_len`]): a steady sound goes on steady, so the
/// stretcher's frames over the edge see what they see in the region's middle. (Its
/// samples mirrored about the edge play the sound backwards there, and the frames over
/// the edge come out a good deal weaker or stronger than the sound.)
#[derive(Default)]
struct Ends {
    head: Vec<Vec<f32>>,
    tail: Vec<Vec<f32>>,
}

impl Ends {
    /// The ends of the region holding the `source` samples of track `t` from `start`,
    /// the track `len` long, for a stretcher of frame length `frame`.
    fn read(t: &mut TrackIn, start: u64, source: u64, len: u64, frame: usize) -> io::Result<Ends> {
        let (lo, hi, w) = (frame / 8, frame, frame / 4);
        let source = source.min(len.saturating_sub(start));
        let look = source.min((hi + w) as u64);
        let ch = t.map.len();
        let mut part = vec![vec![0f32; look as usize]; ch];
        Session::fetch(t, start, &mut part)?;
        let head = part
            .iter()
            .map(|x| x[..repeat_len(x, lo, hi, w)].to_vec())
            .collect();
        let mut part = vec![vec![0f32; look as usize]; ch];
        Session::fetch(t, start + source - look, &mut part)?;
        let tail = part
            .iter()
            .map(|x| {
                let back: Vec<f32> = x.iter().rev().copied().collect();
                x[x.len() - repeat_len(&back, lo, hi, w)..].to_vec()
            })
            .collect();
        Ok(Ends { head, tail })
    }
}

/// The repeat that goes on most smoothly from an edge, `x` the samples from it inward:
/// the lag in `lo..=hi` whose `w` samples best match the first `w` (by normalised
/// correlation: a steady sound's period, or a whole number of them); all of `x` when it
/// is too short to look in.
fn repeat_len(x: &[f32], lo: usize, hi: usize, w: usize) -> usize {
    if x.len() < lo + w || w == 0 {
        return x.len();
    }
    let hi = hi.min(x.len() - w);
    let energy = |s: &[f32]| s.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>();
    let a = &x[..w];
    let ea = energy(a);
    let mut eb = energy(&x[lo..lo + w]);
    let (mut best, mut at) = (f64::NEG_INFINITY, lo);
    for p in lo..=hi {
        if p > lo {
            // (The window slid on one sample.)
            let (gone, came) = (f64::from(x[p - 1]), f64::from(x[p + w - 1]));
            eb = (eb - gone * gone + came * came).max(0.0);
        }
        let dot: f64 = a
            .iter()
            .zip(&x[p..p + w])
            .map(|(&u, &v)| f64::from(u) * f64::from(v))
            .sum();
        let d = (ea * eb).sqrt();
        let c = if d > 0.0 { dot / d } else { 0.0 };
        if c > best {
            (best, at) = (c, p);
        }
    }
    at
}

/// A recording to play: its files, which desk input each channel goes to, its length.
pub struct Session {
    files: Vec<TrackIn>,
    labels: Vec<String>,
    pub rate: u32,
    /// Its length: the recording's, or with an edit list ([`Session::set_plan`]) the
    /// timeline's.
    pub frames: u64,
    /// The recording's own length.
    recorded: u64,
    /// The edit list it is read through (§M.37): places are then the timeline's.
    plan: Option<Arc<edit::play::Plan>>,
    /// The stretchers of the list's time-stretched regions being played, by region.
    stretched: std::collections::HashMap<String, Runner>,
    /// What those regions are fed past their edges, by region (read when first needed).
    ends: std::collections::HashMap<String, Option<Ends>>,
    /// The frame the files are at (read up to): where a track whose file comes later is
    /// taken from.
    at: u64,
    /// The folder of a recording another desk is still making, followed as it grows
    /// ([`Session::look`]); `None` once it is finished, or for one that was.
    follow: Option<PathBuf>,
    /// The length it will have (frames), while it is followed and its mark says so: a
    /// copy still being fetched of a recording that is finished where it comes from.
    whole: Option<u64>,
}

impl Session {
    /// A folder: by its `session.json` (each track to the input it was recorded from), or
    /// its WAV files by name, their channels to desk inputs 1, 2, … in order. A track the
    /// manifest names whose file isn't there is silent ([`Session::missing`]); one left by
    /// a desk that stopped before it finished it has its tracks' lengths from their sizes
    /// (their headers stayed behind).
    pub fn open(dir: &Path) -> io::Result<Session> {
        let mut files = Vec::new();
        let mut labels = Vec::new();
        if let Ok(b) = std::fs::read(dir.join(SESSION)) {
            let v: Value = serde_json::from_slice(&b).map_err(idn_common::err::invalid_data)?;
            for t in v["tracks"].as_array().into_iter().flatten() {
                let file = t["file"].as_str().unwrap_or("");
                // A file in the session's folder only.
                if file.is_empty() || file.contains(['/', '\\', ':', '\0']) || file == ".." {
                    return Err(idn_common::err::invalid_data(format!(
                        "{file:?}: not a file in the session's folder"
                    )));
                }
                // (At most the desk's largest: a huge number overflowed.)
                let input = t["input"].as_u64().unwrap_or(1).clamp(1, 4096) as usize - 1;
                let path = dir.join(file);
                // (Not there: silent, one channel as a desk records them, until it comes.)
                let parts = match Parts::open(&path) {
                    Ok(w) => Some(w),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e),
                };
                labels.push(format!(
                    "{} → In {}",
                    t["name"].as_str().unwrap_or(file),
                    input + 1
                ));
                let ch = parts.as_ref().map_or(1, |w| w.channels as usize);
                files.push(TrackIn {
                    file: file.to_owned(),
                    path,
                    parts,
                    map: (input..input + ch).collect(),
                    next: None,
                    number: t["channel"]
                        .as_u64()
                        .and_then(|n| u32::try_from(n).ok())
                        .unwrap_or(files.len() as u32 + 1),
                });
            }
        } else {
            let mut wavs: Vec<PathBuf> = std::fs::read_dir(dir)?
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("wav")))
                .filter(|p| !later_part(p))
                .collect();
            wavs.sort();
            let mut next = 0;
            for p in wavs {
                let w = Parts::open(&p)?;
                let ch = w.channels as usize;
                let name = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                labels.push(if ch == 1 {
                    format!("{name} → In {}", next + 1)
                } else {
                    format!("{name} → In {}–{}", next + 1, next + ch)
                });
                files.push(TrackIn {
                    file: p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    path: p,
                    parts: Some(w),
                    map: (next..next + ch).collect(),
                    next: None,
                    number: files.len() as u32 + 1,
                });
                next += ch;
            }
        }
        let rates: Vec<u32> = files
            .iter()
            .filter_map(|t| t.parts.as_ref().map(|w| w.rate))
            .collect();
        let Some(&rate) = rates.first() else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "no recording here"));
        };
        if rates.iter().any(|&r| r != rate) {
            return Err(idn_common::err::invalid_data("its files' rates differ"));
        }
        // (Two tracks of one number: by their order instead.)
        let mut numbers: Vec<u32> = files.iter().map(|t| t.number).collect();
        numbers.sort_unstable();
        numbers.dedup();
        if numbers.len() != files.len() {
            for (i, t) in files.iter_mut().enumerate() {
                t.number = i as u32 + 1;
            }
        }
        if left_unfinished(dir) {
            for w in files.iter_mut().filter_map(|t| t.parts.as_mut()) {
                w.look(false, true);
            }
        }
        let mut s = Session {
            files,
            labels,
            rate,
            frames: 0,
            recorded: 0,
            plan: None,
            stretched: std::collections::HashMap::new(),
            ends: std::collections::HashMap::new(),
            at: 0,
            follow: None,
            whole: None,
        };
        let frames = s.lengths().max();
        s.recorded = frames.unwrap_or(0);
        s.frames = s.recorded;
        Ok(s)
    }

    /// The recording's own length, frames (with an edit list too).
    pub fn recorded(&self) -> u64 {
        self.recorded
    }

    /// Its tracks, by the number an edit list's lanes have them by (the manifest's
    /// `channel`; without one, from 1 in the folder's order), each with the frames it holds now: while the recording is
    /// followed what every track has, else the track's own (0: its file isn't there).
    pub fn lanes(&self) -> Vec<(u32, u64)> {
        (0..self.files.len())
            .map(|i| (self.files[i].number, self.lane_len(i)))
            .collect()
    }

    /// What is recorded, as an edit list's operations need to know it (no zero
    /// crossings: [`edit::Ground::zero`] answers none).
    pub fn ground(&self) -> edit::Lengths {
        edit::Lengths {
            tracks: self.lanes().into_iter().collect(),
            frames: Some(self.recorded),
            growing: self.follow.is_some(),
        }
    }

    fn lane_len(&self, track: usize) -> u64 {
        if self.follow.is_some() {
            return self.recorded;
        }
        self.files[track].parts.as_ref().map_or(0, |p| p.frames)
    }

    fn lane_len_of(&self, lane: edit::Lane) -> u64 {
        match lane {
            edit::Lane::All => self.recorded,
            edit::Lane::Track(n) => self
                .files
                .iter()
                .position(|t| t.number == n)
                .map_or(0, |i| self.lane_len(i)),
        }
    }

    /// Read through an edit list from now on (`None`: as recorded): [`Session::seek`]
    /// and [`Session::read`] are then on the list's timeline, and `frames` its length.
    /// The place it is at stays, as a place on the new timeline.
    pub fn set_plan(&mut self, plan: Option<Arc<edit::play::Plan>>) {
        self.plan = plan;
        self.stretched.clear();
        self.ends.clear();
        for t in &mut self.files {
            t.next = None;
        }
        self.measure();
    }

    /// Its length: the timeline's with an edit list, else the recording's.
    fn measure(&mut self) {
        self.frames = match &self.plan {
            Some(p) => p.frames(|lane| self.lane_len_of(lane)),
            None => self.recorded,
        };
    }

    /// A track's samples of the recording from frame `from`, into `into` (a list a
    /// channel, filled; silence past the file's end and for a file that isn't there).
    fn fetch(t: &mut TrackIn, from: u64, into: &mut [Vec<f32>]) -> io::Result<()> {
        let Some(p) = &mut t.parts else {
            return Ok(());
        };
        let n = into.first().map_or(0, Vec::len);
        if t.next != Some(from) {
            p.seek(from)?;
        }
        for c in into.iter_mut() {
            c.clear();
        }
        let got = p.read(n, into);
        for c in into.iter_mut() {
            c.resize(n, 0.0);
        }
        t.next = got.as_ref().ok().map(|g| from + *g as u64);
        got.map(|_| ())
    }

    /// A stretched region of track `t` as its stretcher is fed it, for `into`'s span
    /// from frame `from` (in the stretcher's frames: the region's own samples are `x..y`
    /// there, read from the recording `shift` frames on), added into `into`: inside it
    /// the recording, past its edges (within `lo..hi`) its `ends` repeated, nothing
    /// from around it. `ends` is read when first needed, the track `len` long, for a
    /// stretcher of frame length `frame`.
    #[allow(clippy::too_many_arguments)]
    fn feed_region(
        t: &mut TrackIn,
        len: u64,
        from: i64,
        (x, y): (i64, i64),
        (lo, hi): (i64, i64),
        shift: i64,
        ends: &mut Option<Ends>,
        frame: usize,
        into: &mut [Vec<f32>],
    ) -> io::Result<()> {
        let to = from + into.first().map_or(0, Vec::len) as i64;
        Session::fetch_span(t, from + shift, (x + shift, y + shift), len, into)?;
        let before = (from.max(lo), to.min(x));
        let after = (from.max(y), to.min(hi));
        if before.0 >= before.1 && after.0 >= after.1 {
            return Ok(());
        }
        if ends.is_none() {
            let start = u64::try_from(x + shift).unwrap_or(0);
            let source = u64::try_from(y - x).unwrap_or(0);
            *ends = Some(Ends::read(t, start, source, len, frame)?);
        }
        let Some(e) = ends.as_ref() else {
            return Ok(());
        };
        for (c, o) in into.iter_mut().enumerate() {
            for ((a, b), edge, tile) in [(before, x, e.head.get(c)), (after, y, e.tail.get(c))] {
                let Some(tile) = tile.filter(|t| !t.is_empty()) else {
                    continue;
                };
                let n = tile.len() as i64;
                for q in a..b {
                    o[(q - from) as usize] += tile[(q - edge).rem_euclid(n) as usize];
                }
            }
        }
        Ok(())
    }

    /// A track's samples of the recording for `into`'s span from frame `from` (before
    /// the recording's start when negative) added into `into`, only those inside
    /// `lo..hi` (and the recording, `0..len`); the rest of it left as it is.
    fn fetch_span(
        t: &mut TrackIn,
        from: i64,
        (lo, hi): (i64, i64),
        len: u64,
        into: &mut [Vec<f32>],
    ) -> io::Result<()> {
        let want = into.first().map_or(0, Vec::len) as i64;
        let len = i64::try_from(len).unwrap_or(i64::MAX);
        let (x, y) = (from.max(lo).max(0), (from + want).min(hi).min(len));
        if x >= y {
            return Ok(());
        }
        let mut part = vec![vec![0f32; (y - x) as usize]; into.len()];
        Session::fetch(t, x as u64, &mut part)?;
        for (o, v) in into.iter_mut().zip(&part) {
            for (o, v) in o[(x - from) as usize..(y - from) as usize]
                .iter_mut()
                .zip(v)
            {
                *o += *v;
            }
        }
        Ok(())
    }

    /// The lengths of the tracks there.
    fn lengths(&self) -> impl Iterator<Item = u64> + '_ {
        self.files
            .iter()
            .filter_map(|t| t.parts.as_ref().map(|w| w.frames))
    }

    /// The recording in `dir` as it is now: one another desk is still making (its
    /// growing mark, changed within [`GONE_AFTER`], and not made by a desk of this
    /// program) followed as it grows, its length what every track has on the disk
    /// ([`Session::look`]); else as [`Session::open`] opens it.
    pub fn open_now(dir: &Path) -> io::Result<Session> {
        let mut s = Session::open(dir)?;
        if being_made(dir) && !made_here(dir) {
            s.follow = Some(dir.to_owned());
            s.look();
        }
        Ok(s)
    }

    /// Whether it follows a recording being made.
    pub fn following(&self) -> bool {
        self.follow.is_some()
    }

    /// A recording being made looked at again (§M.36): each track's length from its
    /// files' sizes now (never their headers), a track's new parts found, the length the
    /// shortest track's; a track whose file wasn't there taken in once its file is there
    /// and as far as the others are. Once it is no longer being made ([`being_made`]: its
    /// growing mark gone, or nothing of it changed within [`GONE_AFTER`]), the final
    /// lengths, from the sizes still (short of a finished track's marker chunks: a desk
    /// that stopped before it finished left its headers behind, so all that was written
    /// is played), the length the longest track's, and it is followed no more. Nothing
    /// for a recording not followed.
    pub fn look(&mut self) {
        let Some(dir) = &self.follow else {
            return;
        };
        let growing = being_made(dir);
        for t in &mut self.files {
            if let Some(p) = &mut t.parts {
                p.look(growing, true);
                continue;
            }
            // (One channel at this rate, as the manifest's tracks are; taken where the
            // others are, once it has that much: a seek short of that would leave it
            // behind them as it grows.)
            let Ok(mut p) = Parts::open(&t.path) else {
                continue;
            };
            p.look(growing, true);
            let fits = usize::from(p.channels) == t.map.len() && p.rate == self.rate;
            if fits && (p.frames >= self.at || !growing) && p.seek(self.at).is_ok() {
                t.parts = Some(p);
            }
        }
        let frames = if growing {
            self.lengths().min()
        } else {
            self.lengths().max()
        };
        self.recorded = frames.unwrap_or(0);
        // (A copy still being fetched of a finished recording says how long it will be.)
        self.whole = idn_library::recording::whole_seconds(dir)
            .filter(|_| growing)
            .map(|s| (s * f64::from(self.rate)) as u64);
        if !growing {
            self.follow = None;
        }
        self.measure();
    }

    /// Every track's label (`Name → In N`), those whose files aren't there too.
    pub fn labels(&self) -> Vec<String> {
        self.labels.clone()
    }

    /// The labels of the tracks there.
    pub fn labels_there(&self) -> Vec<String> {
        self.files
            .iter()
            .zip(&self.labels)
            .filter(|(t, _)| t.parts.is_some())
            .map(|(_, l)| l.clone())
            .collect()
    }

    /// The files of the tracks the manifest names that aren't there (silent).
    pub fn missing(&self) -> Vec<String> {
        self.files
            .iter()
            .filter(|t| t.parts.is_none())
            .map(|t| t.file.clone())
            .collect()
    }

    /// The desk inputs those tracks play to.
    pub fn missing_inputs(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self
            .files
            .iter()
            .filter(|t| t.parts.is_none())
            .flat_map(|t| t.map.iter().copied())
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// The desk inputs it plays to.
    pub fn inputs(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self
            .files
            .iter()
            .flat_map(|t| t.map.iter().copied())
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    /// The desk input each of a block's tracks plays to, in its order ([`Session::read`]):
    /// those `inputs` has.
    fn order(&self, inputs: usize) -> Vec<usize> {
        self.files
            .iter()
            .flat_map(|t| t.map.iter().copied())
            .filter(|&i| i < inputs)
            .collect()
    }

    pub(crate) fn seek(&mut self, frame: u64) -> io::Result<()> {
        self.at = frame;
        // (Through an edit list each region's read finds its own place in the files.)
        if self.plan.is_some() {
            return Ok(());
        }
        for w in self.files.iter_mut().filter_map(|t| t.parts.as_mut()) {
            w.seek(frame)?;
        }
        Ok(())
    }

    /// [`Session::read`] through the edit list: each track's lane over the next `n`
    /// frames of the timeline. A time-stretched region goes through a stretcher of its
    /// own; a span stretched on every lane together through one for all its tracks.
    fn read_edited(
        &mut self,
        plan: &edit::play::Plan,
        n: usize,
        inputs: usize,
    ) -> io::Result<Option<Block>> {
        let any = self.at < self.frames;
        let (at, rate) = (self.at, self.rate);
        let lens: Vec<u64> = (0..self.files.len()).map(|i| self.lane_len(i)).collect();
        let (files, runners, ends) = (&mut self.files, &mut self.stretched, &mut self.ends);
        let mut all: Vec<Vec<Vec<f32>>> = files
            .iter()
            .map(|t| vec![vec![0f32; n]; t.map.len()])
            .collect();
        let mut scratch = Vec::new();
        // The stretchers used in this block: the others are let go.
        let mut live: Vec<&str> = Vec::new();
        for (i, t) in files.iter_mut().enumerate().filter(|_| any) {
            let (len, chans) = (lens[i], &mut all[i]);
            let lane = edit::Lane::Track(t.number);
            plan.lane_into(lane, len, at, chans, &mut scratch, &mut |from, into| {
                Session::fetch(t, from, into)
            })?;
            for p in plan.touching(lane, at, n as u64, len) {
                let (a, b) = (p.at.max(at), p.end_now(len).min(at + n as u64));
                if !p.stretched || p.group.is_some() || p.gain == 0.0 || a >= b {
                    continue;
                }
                live.push(&p.id);
                let r = runners
                    .entry(p.id.clone())
                    .or_insert_with(|| Runner::new(chans.len(), rate));
                let source = p.source.unwrap_or(0);
                let ratio = source as f64 / (p.end_now(len) - p.at).max(1) as f64;
                // (Fed the region's own samples alone, in the recording's frames, its
                // ends repeated past its edges.)
                let (x, frame) = (i64::try_from(p.start).unwrap_or(i64::MAX), r.frame_len());
                let own = (x, x + i64::try_from(source).unwrap_or(0));
                let end = ends.entry(p.id.clone()).or_default();
                let made = r.pull(
                    a,
                    (b - a) as usize,
                    ratio,
                    p.source_at(a, len),
                    &mut |from, into| {
                        let every = (i64::MIN, i64::MAX);
                        Session::feed_region(t, len, from, own, every, 0, end, frame, into)
                    },
                )?;
                let off = (a - at) as usize;
                for (o, m) in chans.iter_mut().zip(made) {
                    for (k, (x, y)) in o[off..].iter_mut().zip(m).enumerate() {
                        *x += *y * p.gain_now(a + k as u64, len);
                    }
                }
            }
        }
        for (gi, g) in plan.groups().iter().enumerate().filter(|_| any) {
            let (a, b) = (g.at.max(at), g.end.min(at + n as u64));
            if a >= b {
                continue;
            }
            // The tracks with regions in the group, each with them.
            let members: Vec<(usize, Vec<&edit::play::Piece>)> = files
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let lane = plan.lane(edit::Lane::Track(t.number));
                    let of = |p: &&edit::play::Piece| p.group.is_some_and(|(x, _)| x == gi);
                    (i, lane.iter().filter(of).collect::<Vec<_>>())
                })
                .filter(|(_, p)| !p.is_empty())
                .collect();
            let channels: usize = members.iter().map(|(i, _)| files[*i].map.len()).sum();
            if channels == 0 {
                continue;
            }
            live.push(&g.id);
            let r = runners
                .entry(g.id.clone())
                .or_insert_with(|| Runner::new(channels, rate));
            if r.sx.channels() != channels {
                *r = Runner::new(channels, rate);
            }
            let len = (g.end - g.at).max(1);
            let ratio = g.source as f64 / len as f64;
            let first =
                u64::try_from(u128::from(a - g.at) * u128::from(g.source) / u128::from(len))
                    .unwrap_or(u64::MAX);
            // (What the stretcher is fed: the group as it was before the stretch, every
            // region's own recording at its place in it, its ends repeated on past its
            // edges where nothing else of the track is: before the group, after it, and
            // half way into a hole each side. Nothing from outside the regions. Where
            // it is heard the regions' gains say after the stretch.)
            let (reach, frame) = (i64::try_from(r.reach()).unwrap_or(i64::MAX), r.frame_len());
            let spans: Vec<Vec<Span>> = members
                .iter()
                .map(|(_, pieces)| {
                    let edge = |p: &edit::play::Piece| {
                        let before = i64::try_from(p.group.map_or(0, |g| g.1)).unwrap_or(0);
                        (
                            before,
                            before + i64::try_from(p.source.unwrap_or(0)).unwrap_or(0),
                        )
                    };
                    (0..pieces.len())
                        .map(|j| {
                            let (x, y) = edge(pieces[j]);
                            let lo = match j.checked_sub(1).map(|h| edge(pieces[h]).1) {
                                Some(e) => x - (x - e - (x - e) / 2).clamp(0, reach),
                                None => x - reach,
                            };
                            let hi = match pieces.get(j + 1).map(|&q| edge(q).0) {
                                Some(s) => y + ((s - y) / 2).clamp(0, reach),
                                None => y + reach,
                            };
                            let shift = i64::try_from(pieces[j].start).unwrap_or(i64::MAX) - x;
                            (x, y, lo, hi, shift)
                        })
                        .collect()
                })
                .collect();
            for (_, pieces) in &members {
                for p in pieces {
                    ends.entry(p.id.clone()).or_default();
                }
            }
            let mut feed = |from: i64, into: &mut [Vec<f32>]| -> io::Result<()> {
                let mut c0 = 0;
                for ((i, pieces), spans) in members.iter().zip(&spans) {
                    let ch = files[*i].map.len();
                    for (p, &(x, y, lo, hi, shift)) in pieces.iter().zip(spans) {
                        let Some(end) = ends.get_mut(&p.id) else {
                            continue;
                        };
                        Session::feed_region(
                            &mut files[*i],
                            lens[*i],
                            from,
                            (x, y),
                            (lo, hi),
                            shift,
                            end,
                            frame,
                            &mut into[c0..c0 + ch],
                        )?;
                    }
                    c0 += ch;
                }
                Ok(())
            };
            let made = r.pull(a, (b - a) as usize, ratio, first, &mut feed)?;
            let off = (a - at) as usize;
            let mut c0 = 0;
            for (i, pieces) in &members {
                for o in all[*i].iter_mut() {
                    for (k, (x, y)) in o[off..].iter_mut().zip(&made[c0]).enumerate() {
                        let t = a + k as u64;
                        let p = pieces.iter().find(|p| p.at <= t && t < p.end_now(lens[*i]));
                        *x += *y * p.map_or(0.0, |p| p.gain_now(t, lens[*i]));
                    }
                    c0 += 1;
                }
            }
        }
        runners.retain(|id, _| live.contains(&id.as_str()));
        let mut out = Vec::new();
        for (t, mut chans) in files.iter().zip(all) {
            for (c, &input) in t.map.iter().enumerate() {
                if input < inputs {
                    out.push((input, std::mem::take(&mut chans[c])));
                }
            }
        }
        self.at += n as u64;
        Ok(any.then_some(out))
    }

    /// The next `n` frames, by desk input (`inputs` lists, each `n` long; silence past a
    /// file's end, and for a track whose file isn't there); `None` at the end.
    pub(crate) fn read(&mut self, n: usize, inputs: usize) -> io::Result<Option<Block>> {
        if let Some(plan) = self.plan.clone() {
            return self.read_edited(&plan, n, inputs);
        }
        let mut any = false;
        let mut out = Vec::new();
        for t in &mut self.files {
            let mut chans = vec![Vec::with_capacity(n); t.map.len()];
            if let Some(w) = &mut t.parts {
                any |= w.read(n, &mut chans)? > 0;
            }
            for (c, &input) in t.map.iter().enumerate() {
                if input < inputs {
                    let mut v = std::mem::take(&mut chans[c]);
                    v.resize(n, 0.0);
                    out.push((input, v));
                }
            }
        }
        self.at += n as u64;
        Ok(any.then_some(out))
    }
}

/// Transport commands for a soundcheck.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Transport {
    Play,
    Pause,
    /// To a time, seconds (a section looped is let go when the time is out of it).
    Locate(f64),
    Loop(bool),
    /// A section looped at a speed, its pitch kept: from where it plays when that is in
    /// the section, else from its start. The same section again changes the speed alone.
    Section(Section),
    /// The section loop let go: on from where it is, at 1×.
    Release,
}

/// A section of a recording looped: `from..to`, recording frames, at `speed` (0.5–1.5,
/// pitch kept).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Section {
    pub from: u64,
    pub to: u64,
    pub speed: f64,
}

struct PlayState {
    playing: bool,
    looped: bool,
    /// Blocks read ahead, each with its frame position.
    queue: VecDeque<(u64, Block)>,
    /// The frame position the reader is at, and where a locate asks it to go.
    read_at: u64,
    locate: Option<u64>,
    /// The frame position of the block last played.
    played: u64,
    underruns: u64,
    ended: bool,
    error: Option<String>,
    /// The section looped (none: the recording as it is), and its changes counted: the
    /// reader acts on each.
    section: Option<Section>,
    plan: u64,
    /// The recording's length now, frames: it grows while the recording is followed.
    frames: u64,
    /// The length it will have, when that is known and more than is there (a copy still
    /// being fetched of a finished recording): a place up to it can be asked for.
    whole: Option<u64>,
    /// Following a recording another desk is still making (§M.36); the reader at the end
    /// of what is there of it, waiting for more.
    following: bool,
    at_end: bool,
    /// The files of the tracks its manifest names that aren't there (silent until they
    /// come, while it is followed).
    missing: Vec<String>,
    /// The edit list it plays through (§M.37), its changes counted (the reader takes
    /// each), and what the last change moved along the timeline (from a place on, by so
    /// many frames): the place played goes with the sound.
    edit: Option<Arc<edit::play::Plan>>,
    edits: u64,
    moved: Vec<(u64, i64)>,
}

/// A place on the timeline after `moved` (each: everything from a place on, by so many
/// frames; a place in a part closed up waits at the cut).
fn moved_to(moved: &[(u64, i64)], mut at: u64) -> u64 {
    for &(from, by) in moved {
        if at >= from {
            at = at.saturating_add_signed(by);
        } else if by < 0 && at >= from.saturating_sub(by.unsigned_abs()) {
            at = from.saturating_sub(by.unsigned_abs());
        }
    }
    at
}

/// A recording playing in place of the live inputs (virtual soundcheck): read ahead on a
/// thread of its own, a block handed to the desk each tick.
pub struct Soundcheck {
    pub name: String,
    dir: PathBuf,
    labels: Vec<String>,
    pub inputs: Vec<usize>,
    rate: u32,
    /// The stretcher's hop at the rate.
    hop: usize,
    st: Arc<(Mutex<PlayState>, Condvar)>,
    stop: Arc<AtomicBool>,
    /// Blocks played, back to the reader to be freed there ([`Soundcheck::done`]).
    used: SyncSender<Block>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Read ahead, at most, in seconds (in blocks: by the block's size).
const AHEAD_SECS: usize = 2;

/// Blocks played that can wait to be freed by the reader (it frees them each time it
/// wakes, which a block taken does).
const USED_DEPTH: usize = 64;

/// A crossfade at a section's turn, and where a change cuts what was read ahead, seconds.
const FADE_SECS: f64 = 0.005;

/// What was read ahead kept when the section loop changes while playing (the rest made
/// again by the new plan), seconds; two blocks at least.
const KEEP_SECS: f64 = 0.04;

/// A section looped is this many of the stretcher's hops long at least.
const SECTION_HOPS: usize = 4;

/// A recording being made is looked at again this often (§M.36).
pub const LOOK_EVERY: Duration = Duration::from_millis(500);

/// Where playing goes on from at recording frame `at`: there, or the section's start
/// when `at` is out of the section looped.
fn start_in(section: Option<Section>, at: u64) -> u64 {
    match section {
        Some(s) if !(s.from..s.to).contains(&at) => s.from,
        _ => at,
    }
}

/// A crossfade's other side (the sound that would have gone on past a turn or a cut), by
/// track, and how far it has gone.
struct Fade {
    tail: Vec<Vec<f32>>,
    len: usize,
    at: usize,
}

impl Fade {
    /// `len` frames long; none under way.
    fn new(len: usize) -> Fade {
        Fade {
            tail: Vec::new(),
            len,
            at: len,
        }
    }

    fn stop(&mut self) {
        self.at = self.len;
    }

    /// Under way afresh from `tail` (`len` frames a track).
    fn restart(&mut self, tail: Vec<Vec<f32>>) {
        self.tail = tail;
        self.at = 0;
    }

    /// Under way afresh from the blocks a cut dropped: their first frames.
    fn restart_from_blocks(&mut self, tracks: usize, gone: &VecDeque<(u64, Block)>) {
        let mut tail = vec![Vec::with_capacity(self.len); tracks];
        for (_, b) in gone {
            for (t, (_, v)) in tail.iter_mut().zip(b) {
                let k = (self.len - t.len()).min(v.len());
                t.extend_from_slice(&v[..k]);
            }
        }
        for t in &mut tail {
            t.resize(self.len, 0.0);
        }
        self.restart(tail);
    }

    /// Into frames `off..off + n` of `lanes` (the sound after the change, faded in), as
    /// far as it still goes: the other side faded out under them.
    fn mix<'a>(&mut self, lanes: impl Iterator<Item = &'a mut Vec<f32>>, off: usize, n: usize) {
        let k = self.len.saturating_sub(self.at).min(n);
        if k == 0 {
            return;
        }
        let whole = (self.len + 1) as f32;
        for (l, t) in lanes.zip(&self.tail) {
            for i in 0..k {
                let w = (self.at + i + 1) as f32 / whole;
                l[off + i] = l[off + i] * w + t[self.at + i] * (1.0 - w);
            }
        }
        self.at += k;
    }
}

/// A section loop's stretcher: every track on its one timeline, from a place in the
/// recording.
struct Looper {
    sx: Stretch,
    /// The recording frame of the stretcher's input frame 0 (since its last reset).
    base: u64,
    /// The input fed, by track.
    input: Vec<Vec<f32>>,
}

impl Looper {
    fn new(tracks: usize, rate: u32) -> Looper {
        Looper {
            sx: Stretch::new(tracks, rate),
            base: 0,
            input: vec![Vec::new(); tracks],
        }
    }

    /// The recording frame the next frame made plays (rounded down).
    fn place(&self) -> u64 {
        self.base + self.sx.position() as u64
    }

    /// Afresh at recording frame `at` (where the files are), at the section's speed.
    fn start(&mut self, s: Section, at: u64) {
        self.sx.set_speed(s.speed);
        self.sx.reset();
        self.base = at;
    }

    /// Up to `n` frames made into `out` (by track) from `off`, the stretcher given what
    /// it asks for from the files (silence past their end): how many.
    fn pull(
        &mut self,
        session: &mut Session,
        inputs: usize,
        out: &mut [Vec<f32>],
        off: usize,
        n: usize,
    ) -> io::Result<usize> {
        let want = self.sx.wanted(n);
        let read = if want > 0 {
            session.read(want, inputs)?
        } else {
            None
        };
        match read {
            Some(b) => {
                for (i, (_, v)) in self.input.iter_mut().zip(b) {
                    *i = v;
                }
            }
            None => {
                for i in &mut self.input {
                    i.clear();
                    i.resize(want, 0.0);
                }
            }
        }
        let mut dst: Vec<&mut [f32]> = out.iter_mut().map(|o| &mut o[off..off + n]).collect();
        Ok(self.sx.process(&self.input, &mut dst[..]))
    }

    /// The section loop's next `len` frames, by track, and the recording frame the first
    /// plays. At the section's end it turns, sample-exact: on from its start, the sound
    /// that would have gone on faded out under it.
    fn render(
        &mut self,
        s: Section,
        session: &mut Session,
        inputs: usize,
        len: usize,
        fade: &mut Fade,
    ) -> io::Result<(u64, Vec<Vec<f32>>)> {
        let mut out = vec![vec![0f32; len]; self.input.len()];
        let mut first = None;
        let mut off = 0;
        while off < len {
            let end = s.to.saturating_sub(self.base) as f64;
            let p = self.sx.position();
            if p >= end {
                self.turn(s, session, inputs, fade)?;
                continue;
            }
            first.get_or_insert(self.base + p as u64);
            // To the section's end at most: output frame `k` from here plays `p + k × speed`.
            let n = (((end - p) / self.sx.speed()).ceil() as usize).clamp(1, len - off);
            let got = self.pull(session, inputs, &mut out, off, n)?;
            if got == 0 {
                // (Not reached: it was given what it asked for.)
                break;
            }
            fade.mix(out.iter_mut(), off, got);
            off += got;
        }
        Ok((first.unwrap_or(s.from), out))
    }

    /// At the section's end: the next frames made (a crossfade's length) kept as the
    /// fade's other side, and the stretcher started again at the section's start.
    fn turn(
        &mut self,
        s: Section,
        session: &mut Session,
        inputs: usize,
        fade: &mut Fade,
    ) -> io::Result<()> {
        let len = fade.len;
        let mut tail = vec![vec![0f32; len]; self.input.len()];
        let mut off = 0;
        while off < len {
            let got = self.pull(session, inputs, &mut tail, off, len - off)?;
            if got == 0 {
                break;
            }
            off += got;
        }
        // (A fade still under way goes on in it, as it would have been heard.)
        fade.mix(tail.iter_mut(), 0, off);
        fade.restart(tail);
        session.seek(s.from)?;
        self.start(s, s.from);
        Ok(())
    }
}

/// The soundcheck's reader: blocks read ahead into `st`'s queue, up to `ahead`; then (or
/// at the end) it sleeps until the desk takes a block, a transport command comes, or
/// `stop`. Under a section loop the blocks are the stretcher's, every track on one
/// timeline; a change to the loop cuts what was read ahead a few blocks on, crossfaded.
fn read_ahead(
    mut session: Session,
    st: &(Mutex<PlayState>, Condvar),
    stop: &AtomicBool,
    used: &Receiver<Block>,
    block: usize,
    inputs: usize,
    ahead: usize,
) {
    let (lock, cv) = st;
    // Back at the start for a loop, nothing read since: a second end there means nothing
    // to play (a recording with no frames), ended rather than going round again at once.
    let mut wrapped = false;
    // The desk input each of a block's tracks plays to, in its order.
    // (A track whose file comes later keeps its place: the order never changes.)
    let order = session.order(inputs);
    let tracks = order.len();
    let rate = session.rate;
    let keep = ((KEEP_SECS * f64::from(rate)) as usize)
        .div_ceil(block.max(1))
        .max(2);
    let mut fade = Fade::new(((FADE_SECS * f64::from(rate)) as usize).max(1));
    // The section loop played (none: the files as they are), the plan change last taken,
    // and the stretcher (made at the first section).
    let mut plan: Option<Section> = None;
    let mut seen = 0;
    let mut looper: Option<Looper> = None;
    // The edit list's change last taken.
    let mut edits = 0;
    // A recording being made: when it was last looked at, and the wait until the next look.
    let mut looked = Instant::now();
    // A place asked for past what is there: the files are taken there when they reach it.
    let mut seek_due: Option<u64> = None;
    let next_look = |looked: Instant| {
        LOOK_EVERY
            .saturating_sub(looked.elapsed())
            .max(Duration::from_millis(5))
    };
    loop {
        // The blocks the desk played, freed here (not on its clock thread).
        while used.try_recv().is_ok() {}
        // (Its files looked at with the lock let go: the clock takes it each block.)
        let look = session.following() && looked.elapsed() >= LOOK_EVERY;
        if look {
            session.look();
            looked = Instant::now();
        }
        let mut g = lock.lock_ok();
        // (Checked under the lock: `Drop` sets it under the lock too, so its wakeup
        // isn't missed.)
        if stop.load(Ordering::Relaxed) {
            return;
        }
        if look {
            g.frames = session.frames;
            g.whole = session.whole;
            g.following = session.following();
            g.missing = session.missing();
            if !g.following {
                // Finished: played on to its end as any recording (it waits no more).
                g.at_end = false;
            }
        }
        if g.edits != edits {
            // The edit list changed: read through the new one from here on. What was
            // read ahead is made again as for a section loop's change (below).
            edits = g.edits;
            session.set_plan(g.edit.clone());
            g.frames = session.frames;
        }
        if let Some(to) = g.locate.take() {
            // The blocks dropped and the files' seeks (up to one per track) outside the
            // lock: the desk's clock takes it each block.
            let gone = std::mem::take(&mut g.queue);
            // The section loop as asked now (one the place is out of was let go).
            (plan, seen) = (g.section, g.plan);
            // (A place asked for is on the timeline as it is now.)
            g.moved.clear();
            let to = start_in(plan, to);
            g.read_at = to;
            g.ended = false;
            g.at_end = false;
            wrapped = false;
            fade.stop();
            drop(g);
            drop(gone);
            // (A place past what is there, of a copy still being fetched: waited at,
            // and the files taken there once they reach it.)
            seek_due = (to > session.frames).then_some(to);
            let r = session.seek(to);
            if let Some(s) = plan {
                looper
                    .get_or_insert_with(|| Looper::new(tracks, rate))
                    .start(s, to);
            }
            let mut g = lock.lock_ok();
            if let Err(e) = r {
                g.error = Some(e.to_string());
            }
            // Checked again from the top: another locate, or `stop`, may have come.
            continue;
        }
        if g.plan != seen {
            // The section loop changed: what was read ahead dropped but for the next few
            // blocks (playing), and made again from there by the new plan, crossfaded.
            seen = g.plan;
            let kept = if g.playing {
                keep.min(g.queue.len())
            } else {
                0
            };
            let gone = g.queue.split_off(kept);
            let here = match (gone.front(), plan, looper.as_ref()) {
                (Some(&(at, _)), _, _) => at,
                (None, Some(_), Some(l)) => l.place(),
                _ => g.read_at,
            };
            // (An edit moved what plays there: the place goes with the sound.)
            let moved = std::mem::take(&mut g.moved);
            let here = moved_to(&moved, here);
            for (at, _) in g.queue.iter_mut() {
                *at = moved_to(&moved, *at);
            }
            g.played = moved_to(&moved, g.played);
            plan = g.section;
            let to = start_in(plan, here);
            g.read_at = to;
            g.ended = false;
            g.at_end = false;
            wrapped = false;
            let playing = g.playing;
            drop(g);
            // (Paused, nothing heard is cut: no fade.)
            if !playing {
                fade.stop();
            } else if !gone.is_empty() {
                fade.restart_from_blocks(tracks, &gone);
            }
            drop(gone);
            let r = session.seek(to);
            if let Some(s) = plan {
                looper
                    .get_or_insert_with(|| Looper::new(tracks, rate))
                    .start(s, to);
            }
            let mut g = lock.lock_ok();
            if let Err(e) = r {
                g.error = Some(e.to_string());
            }
            continue;
        }
        if g.queue.len() >= ahead || g.ended {
            // Woken by `next` taking a block, `transport` and `Drop`; the timeout only a
            // safety net (and, following, the next look).
            let wait = if session.following() {
                next_look(looked)
            } else {
                Duration::from_secs(1)
            };
            let _ = cv.wait_timeout(g, wait);
            continue;
        }
        let at = g.read_at;
        if session.following() && plan.is_none() && at.saturating_add(block as u64) > session.frames
        {
            // At the end of what is there of a recording being made (§M.36): waiting for
            // more until the next look (whole blocks only, so every track has its sound),
            // neither ended nor round to the start.
            g.at_end = true;
            let _ = cv.wait_timeout(g, next_look(looked));
            continue;
        }
        drop(g);
        if let (Some(s), Some(l)) = (plan, looper.as_mut()) {
            let r = l.render(s, &mut session, inputs, block, &mut fade);
            let mut g = lock.lock_ok();
            // A locate or a change meanwhile: the stretcher starts afresh for it.
            if g.locate.is_some() || g.plan != seen {
                continue;
            }
            match r {
                Ok((pos, lanes)) => {
                    g.queue
                        .push_back((pos, order.iter().copied().zip(lanes).collect()));
                    g.read_at = l.place();
                }
                Err(e) => {
                    g.error = Some(e.to_string());
                    g.ended = true;
                }
            }
            continue;
        }
        // (Waited at a place the files hadn't reached: they are taken there now.)
        if seek_due.take() == Some(at)
            && let Err(e) = session.seek(at)
        {
            let mut g = lock.lock_ok();
            g.error = Some(e.to_string());
            g.ended = true;
            continue;
        }
        let mut r = session.read(block, inputs);
        if let Ok(Some(b)) = &mut r {
            // (Just after a section loop was let go: the sound it played faded out.)
            fade.mix(b.iter_mut().map(|(_, v)| v), 0, block);
        }
        let mut g = lock.lock_ok();
        // A locate meanwhile: this block is from before it.
        if g.locate.is_some() || g.read_at != at || g.plan != seen {
            continue;
        }
        match r {
            Ok(Some(b)) => {
                wrapped = false;
                g.at_end = false;
                g.queue.push_back((at, b));
                g.read_at = at + block as u64;
            }
            Ok(None) if g.looped && !wrapped => {
                // Round to the start, what is read ahead kept: a locate cleared it, the
                // last ~2 s never played and an underrun at each round. The seeks outside
                // the lock, as for a locate.
                drop(g);
                let r = session.seek(0);
                let mut g = lock.lock_ok();
                if g.locate.is_some() || g.read_at != at || g.plan != seen {
                    continue;
                }
                match r {
                    Ok(()) => {
                        g.read_at = 0;
                        wrapped = true;
                        // Loop turned off during the seek: the files are at the start
                        // now, so end here with the position to match; turning it on
                        // again goes on from there.
                        if !g.looped {
                            g.ended = true;
                        }
                    }
                    Err(e) => {
                        g.error = Some(e.to_string());
                        g.ended = true;
                    }
                }
            }
            Ok(None) => g.ended = true,
            Err(e) => {
                g.error = Some(e.to_string());
                g.ended = true;
            }
        }
    }
}

impl Soundcheck {
    /// Opens recording `dir` to play `block`-frame blocks to a desk of `inputs` inputs;
    /// paused at its start. One another desk is still making is followed as it grows
    /// (§M.36): its length looked at again every [`LOOK_EVERY`], and playing waits at the
    /// end of what is there for more. A track its manifest names whose file isn't there
    /// plays silence on its input (its status's `missing`), and is taken in if its file
    /// comes while the recording is followed.
    pub fn open(dir: &Path, block: usize, inputs: usize, rate: u32) -> io::Result<Soundcheck> {
        let ahead = (AHEAD_SECS * rate as usize / block.max(1)).max(16);
        let session = Session::open_now(dir)?;
        if session.rate != rate {
            return Err(idn_common::err::invalid_data(format!(
                "recorded at {} Hz; the desk runs at {rate}",
                session.rate
            )));
        }
        // (One being made may have nothing on the disk yet: it comes.)
        if session.frames == 0 && !session.following() {
            return Err(idn_common::err::invalid_data(
                "the recording is empty: its files hold no audio",
            ));
        }
        let st = Arc::new((
            Mutex::new(PlayState {
                playing: false,
                looped: false,
                queue: VecDeque::new(),
                read_at: 0,
                locate: None,
                played: 0,
                underruns: 0,
                ended: false,
                error: None,
                section: None,
                plan: 0,
                frames: session.frames,
                whole: session.whole,
                following: session.following(),
                at_end: false,
                missing: session.missing(),
                edit: None,
                edits: 0,
                moved: Vec::new(),
            }),
            Condvar::new(),
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let (labels, ins) = (session.labels(), session.inputs());
        let (s2, stop2) = (st.clone(), stop.clone());
        let (used, used_rx) = sync_channel::<Block>(USED_DEPTH);
        let thread = std::thread::Builder::new()
            .name("idn-mixer-soundcheck".into())
            .spawn(move || read_ahead(session, &s2, &stop2, &used_rx, block, inputs, ahead))?;
        Ok(Soundcheck {
            name: dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            dir: dir.to_owned(),
            labels,
            inputs: ins,
            rate,
            // (A stretcher of no tracks: its hop alone.)
            hop: Stretch::new(0, rate).hop(),
            st,
            stop,
            used,
            thread: Some(thread),
        })
    }

    /// The recording's folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The recording's rate.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// The recording's length, frames: what is there of it while it is followed.
    pub fn frames(&self) -> u64 {
        self.st.0.lock_ok().frames
    }

    /// Whether it follows a recording another desk is still making (§M.36): until a
    /// look finds it no longer being made ([`being_made`]).
    pub fn following(&self) -> bool {
        self.st.0.lock_ok().following
    }

    /// Played through an edit list from now on (`None`: as recorded): places and the
    /// length are then the list's timeline's. While playing, the change is heard within
    /// what is kept of the read-ahead (a few blocks), crossfaded; the place stays, but
    /// for `moved` (what the change moved along the timeline: from a place on, by so
    /// many frames), which the place goes with.
    pub fn set_plan(&self, plan: Option<Arc<edit::play::Plan>>, moved: &[(u64, i64)]) {
        let (lock, cv) = &*self.st;
        let mut g = lock.lock_ok();
        g.edit = plan;
        g.edits += 1;
        g.plan += 1;
        g.moved.extend_from_slice(moved);
        // (The section looped is a span of the timeline as it was: let go.)
        g.section = None;
        drop(g);
        cv.notify_all();
    }

    /// The edit list it plays through.
    pub fn plan(&self) -> Option<Arc<edit::play::Plan>> {
        self.st.0.lock_ok().edit.clone()
    }

    /// The shortest section [`Transport::Section`] should loop, frames: four of the
    /// stretcher's hops.
    pub fn section_min(&self) -> u64 {
        (SECTION_HOPS * self.hop) as u64
    }

    /// A block [`Soundcheck::next`] gave, played: back to the reader, which frees it (the
    /// clock thread freed one a block, a list a track). With the reader that
    /// far behind, freed here.
    pub fn done(&self, b: Block) {
        let _ = self.used.try_send(b);
    }

    pub fn transport(&self, t: Transport) {
        let (lock, cv) = &*self.st;
        let mut g = lock.lock_ok();
        // Blocks read ahead and dropped by a locate: freed after the lock (up to 1000,
        // which the clock waited on).
        let mut gone = std::collections::VecDeque::new();
        match t {
            Transport::Play => {
                if g.ended && g.queue.is_empty() {
                    g.locate = Some(0);
                }
                g.playing = true;
            }
            Transport::Pause => g.playing = false,
            Transport::Locate(s) => {
                // What was read ahead is from before it: gone at once. (Past the end, at
                // the end: of what is there, for a recording being made; of a copy still
                // being fetched, up to the length it will have: playing waits there.)
                let f = ((s.max(0.0) * self.rate as f64) as u64)
                    .min(g.frames.max(g.whole.unwrap_or(0)));
                gone = std::mem::take(&mut g.queue);
                g.locate = Some(f);
                g.played = f;
                g.ended = false;
                // Out of the section looped: let go (the reader takes it with the locate).
                if g.section.is_some_and(|c| !(c.from..c.to).contains(&f)) {
                    g.section = None;
                }
            }
            Transport::Loop(on) => {
                g.looped = on;
                if on && g.ended {
                    if g.queue.is_empty() {
                        // Played out (or stopped by an error): from the start again.
                        g.locate = Some(0);
                    } else {
                        // The reader hit the end with blocks still to play: it goes round
                        // from there (its looped end), those blocks kept. A locate would
                        // drop them, the last seconds never played.
                        g.ended = false;
                    }
                }
            }
            Transport::Section(s) => {
                let s = Section {
                    to: s.to.min(g.frames),
                    speed: if s.speed.is_nan() {
                        1.0
                    } else {
                        s.speed.clamp(SPEED_MIN, SPEED_MAX)
                    },
                    ..s
                };
                if s.from < s.to && g.section != Some(s) {
                    g.section = Some(s);
                    g.plan += 1;
                }
            }
            Transport::Release => {
                if g.section.take().is_some() {
                    g.plan += 1;
                }
            }
        }
        drop(g);
        drop(gone);
        cv.notify_all();
    }

    /// This tick's block, by desk input, while playing (`None`: paused, ended, or not read
    /// in time — an underrun, counted).
    pub fn next(&self) -> Option<Block> {
        let (lock, cv) = &*self.st;
        let mut g = lock.lock_ok();
        if !g.playing {
            return None;
        }
        match g.queue.pop_front() {
            Some((at, b)) => {
                g.played = at;
                cv.notify_all();
                Some(b)
            }
            None => {
                // Waiting for a locate's first block: nothing; at the end, stopped; at the
                // end of what is there of a recording being made, silence until more
                // comes; else late (an underrun).
                if g.locate.is_none() {
                    if g.ended {
                        g.playing = false;
                    } else if !g.at_end {
                        g.underruns += 1;
                    }
                }
                None
            }
        }
    }

    pub fn status(&self) -> Value {
        let g = self.st.0.lock_ok();
        let secs = |f: u64| f as f64 / self.rate as f64;
        json!({
            "name": self.name,
            "tracks": self.labels,
            "inputs": self.inputs.iter().map(|i| i + 1).collect::<Vec<_>>(),
            "seconds": secs(g.frames),
            "following": g.following,
            "seconds_whole": g.whole.map(secs),
            "waiting": g.playing && g.at_end && g.queue.is_empty(),
            "position": secs(g.played),
            "playing": g.playing,
            "loop": g.looped,
            "section": g.section.map(|s| json!({
                "from": secs(s.from),
                "to": secs(s.to),
                "speed": s.speed,
            })),
            "ended": g.ended && g.queue.is_empty(),
            "underruns": g.underruns,
            "error": g.error,
            "missing": g.missing,
        })
    }
}

impl Drop for Soundcheck {
    fn drop(&mut self) {
        {
            // Under the lock: the reader checks it under the lock before it sleeps.
            let _g = self.st.0.lock_ok();
            self.stop.store(true, Ordering::Relaxed);
        }
        self.st.1.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_track_in_parts_plays_as_one() {
        let dir = idn_common::testing::TempDir::new("mixer-parts");
        for (name, from) in [("01 Vox.wav", 0), ("01 Vox part 2.wav", 100)] {
            let mut w = wav_out(&dir.join(name), 48_000, Format::Float32).unwrap();
            let s: Vec<f32> = (from..from + 100).map(|i| i as f32 / 1000.0).collect();
            w.write(&s).unwrap();
            w.sync().unwrap();
        }
        // No session.json: one track (the part isn't a second one), 200 frames; a part
        // with no first part is a track of its own.
        let mut w = wav_out(&dir.join("02 Bass part 2.wav"), 48_000, Format::Float32).unwrap();
        w.write(&[0.5; 50]).unwrap();
        w.sync().unwrap();
        let mut ses = Session::open(&dir).unwrap();
        assert_eq!((ses.files.len(), ses.frames), (2, 200));
        ses.seek(90).unwrap();
        let b = ses.read(20, 4).unwrap().unwrap();
        let want: Vec<f32> = (90..110).map(|i| i as f32 / 1000.0).collect();
        assert_eq!(b[0].1, want, "across the parts' join");
    }

    fn dir(name: &str) -> idn_common::testing::TempDir {
        idn_common::testing::TempDir::new(&format!("mixer-rec-{name}"))
    }

    /// Recorded tracks read back as they went in; the session maps them to their inputs;
    /// a soundcheck plays them in order, locates, loops.
    #[test]
    fn record_then_play_back() {
        let root = dir("rt");
        let tracks = vec![
            Track {
                input: 2,
                channel: 1,
                name: "Pastor/Lectern".into(),
            },
            Track {
                input: 5,
                channel: 2,
                name: "Keys".into(),
            },
        ];
        let rec = Recorder::start(&root, Some("Sunday"), tracks, 48_000, 128).unwrap();
        assert!(rec.dir.ends_with("Sunday"));
        // 100 blocks of 96: input 2 a ramp, input 5 its negative; the others noise.
        for b in 0..100 {
            let block: Vec<Vec<f32>> = (0..8)
                .map(|i| {
                    (0..96)
                        .map(|k| {
                            let v = ((b * 96 + k) as f32) / 10_000.0;
                            match i {
                                2 => v,
                                5 => -v,
                                _ => 0.5,
                            }
                        })
                        .collect()
                })
                .collect();
            rec.push(&block);
        }
        let st = rec.stop();
        assert_eq!(st["seconds"].as_f64().unwrap(), 9600.0 / 48_000.0);
        assert_eq!(st["dropped_blocks"], 0);
        let folder = root.join("Sunday");
        assert!(
            folder.join("01 Pastor_Lectern.wav").exists() && folder.join("02 Keys.wav").exists()
        );
        let mut w = WavIn::open(&folder.join("02 Keys.wav")).unwrap();
        assert_eq!((w.channels, w.rate, w.frames), (1, 48_000, 9600));
        let mut out = vec![Vec::new()];
        w.read(5, &mut out).unwrap();
        assert_eq!(out[0], [0.0, -0.0001, -0.0002, -0.0003, -0.0004]);
        assert_eq!(recordings(&root)[0]["name"], "Sunday");
        // Played back: the same samples on inputs 2 and 5.
        let sc = Soundcheck::open(&folder, 96, 8, 48_000).unwrap();
        assert_eq!(sc.inputs, [2, 5]);
        assert!(sc.next().is_none(), "paused at first");
        sc.transport(Transport::Play);
        let mut got = None;
        for _ in 0..100 {
            if let Some(b) = sc.next() {
                got = Some(b);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let b = got.expect("a block");
        let on = |i: usize| {
            b.iter()
                .find(|(k, _)| *k == i)
                .map(|(_, v)| v.clone())
                .unwrap()
        };
        assert_eq!(on(2)[1], 0.0001);
        assert_eq!(on(5)[1], -0.0001);
        // Played: back to the reader to be freed (as the clock thread hands it).
        sc.done(b);
        // Locate to 0.1 s: the next block starts at frame 4800.
        sc.transport(Transport::Locate(0.1));
        let mut got = None;
        for _ in 0..100 {
            if let Some(b) = sc.next() {
                got = Some(b);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let b = got.unwrap();
        assert!((b.iter().find(|(k, _)| *k == 2).unwrap().1[0] - 0.48).abs() < 1e-6);
        // Wrong rate: refused.
        assert!(Soundcheck::open(&folder, 96, 8, 44_100).is_err());
    }

    /// A recording with no frames: refused to play, and its reader, looping, ends there
    /// and sleeps rather than going round at once for ever.
    #[test]
    fn an_empty_recording_ends_rather_than_spinning() {
        let root = dir("empty");
        let mut w = wav_out(&root.join("01 Vox.wav"), 48_000, Format::Float32).unwrap();
        w.sync().unwrap();
        drop(w);
        let err = Soundcheck::open(&root, 96, 4, 48_000)
            .err()
            .expect("refused");
        assert!(err.to_string().contains("empty"), "{err}");
        let session = Session::open(&root).unwrap();
        assert_eq!(session.frames, 0);
        let st = Arc::new((
            Mutex::new(PlayState {
                playing: true,
                looped: true,
                queue: VecDeque::new(),
                read_at: 0,
                locate: None,
                played: 0,
                underruns: 0,
                ended: false,
                error: None,
                section: None,
                plan: 0,
                frames: 0,
                whole: None,
                following: false,
                at_end: false,
                missing: Vec::new(),
                edit: None,
                edits: 0,
                moved: Vec::new(),
            }),
            Condvar::new(),
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let (s2, stop2) = (st.clone(), stop.clone());
        // (No played blocks come back in this test: the sender is kept so the reader's
        // channel stays open.)
        let (_used_tx, used_rx) = std::sync::mpsc::sync_channel::<Block>(1);
        let t = std::thread::spawn(move || read_ahead(session, &s2, &stop2, &used_rx, 96, 4, 16));
        let mut ended = false;
        for _ in 0..200 {
            if st.0.lock_ok().ended {
                ended = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            ended,
            "the looping reader ends on a recording with no frames"
        );
        assert!(st.0.lock_ok().queue.is_empty());
        {
            let _g = st.0.lock_ok();
            stop.store(true, Ordering::Relaxed);
        }
        st.1.notify_all();
        t.join().unwrap();
    }

    /// Loop turned on after the reader hit the end, blocks still queued: those blocks are
    /// kept and the reader goes round after them, rather than a locate dropping them.
    #[test]
    fn loop_on_at_the_end_keeps_what_is_read_ahead() {
        let root = dir("loop-end");
        let mut w = wav_out(&root.join("01 Vox.wav"), 48_000, Format::Float32).unwrap();
        w.write(&[0.25; 400]).unwrap();
        w.sync().unwrap();
        drop(w);
        // 400 frames in blocks of 96: five blocks, then the end.
        let sc = Soundcheck::open(&root, 96, 4, 48_000).unwrap();
        let mut ended = false;
        for _ in 0..200 {
            if sc.st.0.lock_ok().ended {
                ended = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(ended, "the reader reaches the end");
        assert_eq!(sc.st.0.lock_ok().queue.len(), 5);
        sc.transport(Transport::Loop(true));
        {
            let g = sc.st.0.lock_ok();
            assert!(
                g.locate.is_none() && !g.ended,
                "no locate: the reader goes round"
            );
            assert!(g.queue.len() >= 5, "what was read ahead is kept");
        }
        let mut at = Vec::new();
        for _ in 0..200 {
            let g = sc.st.0.lock_ok();
            if g.queue.len() >= 6 {
                at = g.queue.iter().take(6).map(|(a, _)| *a).collect();
                break;
            }
            drop(g);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            at,
            [0, 96, 192, 288, 384, 0],
            "the end, then round to the start"
        );
    }

    /// A folder of other WAVs (16 and 24-bit PCM, stereo): its channels to inputs in order.
    #[test]
    fn plays_a_consoles_own_wavs() {
        let root = dir("pcm");
        let write = |name: &str, bits: u16, ch: u16, samples: &[i32]| {
            let size = (bits / 8) as u32;
            let data = samples.len() as u32 * size;
            let mut b = Vec::new();
            b.extend_from_slice(b"RIFF");
            b.extend_from_slice(&(36 + data).to_le_bytes());
            b.extend_from_slice(b"WAVEfmt ");
            b.extend_from_slice(&16u32.to_le_bytes());
            b.extend_from_slice(&1u16.to_le_bytes());
            b.extend_from_slice(&ch.to_le_bytes());
            b.extend_from_slice(&48_000u32.to_le_bytes());
            b.extend_from_slice(&(48_000 * size * ch as u32).to_le_bytes());
            b.extend_from_slice(&((size * ch as u32) as u16).to_le_bytes());
            b.extend_from_slice(&bits.to_le_bytes());
            b.extend_from_slice(b"data");
            b.extend_from_slice(&data.to_le_bytes());
            for s in samples {
                b.extend_from_slice(&s.to_le_bytes()[..size as usize]);
            }
            std::fs::write(root.join(name), b).unwrap();
        };
        write("a.wav", 16, 1, &[16384; 200]);
        write("b.wav", 24, 2, &[-4_194_304, 4_194_304].repeat(200));
        let s = Session::open(&root).unwrap();
        assert_eq!(s.inputs(), [0, 1, 2]);
        assert_eq!(s.frames, 200);
        let sc = Soundcheck::open(&root, 96, 4, 48_000).unwrap();
        sc.transport(Transport::Play);
        let mut got = None;
        for _ in 0..100 {
            if let Some(b) = sc.next() {
                got = Some(b);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let b = got.unwrap();
        let on = |i: usize| b.iter().find(|(k, _)| *k == i).unwrap().1[0];
        assert_eq!((on(0), on(1), on(2)), (0.5, -0.5, 0.5));
    }

    /// Every file in `dir` last changed `ago` before now (a desk that stopped that long
    /// ago).
    fn age(dir: &Path, ago: Duration) {
        let t = std::time::SystemTime::now() - ago;
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let f = std::fs::File::options().write(true).open(e.path()).unwrap();
            f.set_modified(t).unwrap();
        }
    }

    /// A manifest of `files`, track k on input k + 1, at 48 kHz.
    fn manifest(dir: &Path, files: &[&str]) {
        let tracks: Vec<Value> = files
            .iter()
            .enumerate()
            .map(|(i, f)| json!({"channel": i + 1, "name": f, "input": i + 1, "file": f}))
            .collect();
        let v = json!({"rate": 48_000, "tracks": tracks});
        std::fs::write(dir.join(SESSION), v.to_string()).unwrap();
    }

    /// Frames `from..to` of a ramp (frame k is k / 48000).
    fn ramp(from: usize, to: usize) -> Vec<f32> {
        (from..to).map(|k| k as f32 / 48_000.0).collect()
    }

    /// A track the manifest names whose file isn't there: the recording opens all the
    /// same, that track silent on its input and said missing. Followed, its file is taken
    /// in once it has come as far as the others are read, from that place on.
    #[test]
    fn a_track_whose_file_is_not_there_is_silent_until_it_comes() {
        let root = dir("missing");
        manifest(&root, &["01 Vox.wav", "02 Bass.wav"]);
        idn_library::recording::mark_growing(&root).unwrap();
        let mut vox = wav_out(&root.join("01 Vox.wav"), 48_000, Format::Float32).unwrap();
        vox.write(&[0.25; 4800]).unwrap();
        vox.sync().unwrap();
        let mut s = Session::open_now(&root).unwrap();
        assert!(s.following());
        assert_eq!(s.missing(), ["02 Bass.wav"]);
        assert_eq!((s.inputs(), s.missing_inputs()), (vec![0, 1], vec![1]));
        assert_eq!((s.labels().len(), s.labels_there().len()), (2, 1));
        assert_eq!(s.frames, 4800, "the tracks there");
        let b = s.read(960, 4).unwrap().unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!(b[0], (0, vec![0.25; 960]));
        assert_eq!(b[1], (1, vec![0.0; 960]), "silent");
        // Its file comes, behind where the others are read: not taken yet.
        let mut bass = wav_out(&root.join("02 Bass.wav"), 48_000, Format::Float32).unwrap();
        bass.write(&ramp(0, 480)).unwrap();
        bass.sync().unwrap();
        s.look();
        assert_eq!(s.missing(), ["02 Bass.wav"]);
        // Past there: taken in, read from where the others are.
        bass.write(&ramp(480, 4800)).unwrap();
        bass.sync().unwrap();
        s.look();
        assert!(s.missing().is_empty());
        assert_eq!(s.frames, 4800);
        let b = s.read(960, 4).unwrap().unwrap();
        assert_eq!(b[1], (1, ramp(960, 1920)));
        // A recording not followed: opened with it silent, as said.
        drop(bass);
        std::fs::remove_file(root.join("02 Bass.wav")).unwrap();
        idn_library::recording::clear_growing(&root).unwrap();
        let s = Session::open_now(&root).unwrap();
        assert!(!s.following());
        assert_eq!(s.missing(), ["02 Bass.wav"]);
        let sc = Soundcheck::open(&root, 96, 4, 48_000).unwrap();
        assert_eq!(sc.inputs, [0, 1]);
        assert_eq!(sc.status()["missing"], json!(["02 Bass.wav"]));
        // None of its tracks there: no recording.
        drop((sc, vox));
        std::fs::remove_file(root.join("01 Vox.wav")).unwrap();
        assert!(Session::open(&root).is_err());
    }

    /// A recording whose desk stopped before it finished it (killed: its mark left, its
    /// headers behind what it wrote): a follower takes it as ended once nothing of it
    /// changed for [`GONE_AFTER`] (not the library's minute), and plays all that was
    /// written, its lengths from the files' sizes; opened afresh, the same. A mark touched
    /// is a desk still at it.
    #[test]
    fn a_recording_whose_desk_stopped_is_played_to_all_it_wrote() {
        let root = dir("stopped");
        manifest(&root, &["01 Vox.wav"]);
        idn_library::recording::mark_growing(&root).unwrap();
        let mut w = wav_out(&root.join("01 Vox.wav"), 48_000, Format::Float32).unwrap();
        w.write(&[0.25; 4800]).unwrap();
        w.sync().unwrap();
        // Written since its header was last brought up to date.
        w.write(&[0.25; 2400]).unwrap();
        std::io::Write::flush(w.get_mut()).unwrap();
        drop(w);
        let mut s = Session::open_now(&root).unwrap();
        assert!(s.following() && being_made(&root));
        assert_eq!(s.frames, 7200);
        // Nothing changed for longer than the follower waits: ended, though the library
        // still keeps it out of a backup for a while.
        age(&root, GONE_AFTER + Duration::from_secs(5));
        assert!(!being_made(&root) && idn_library::recording::growing(&root));
        s.look();
        assert!(!s.following());
        assert_eq!(
            s.frames, 7200,
            "all that was written, not the header's 4800"
        );
        let s = Session::open_now(&root).unwrap();
        assert!(!s.following());
        assert_eq!(s.frames, 7200);
        // Its mark touched: being made again.
        let lock = root.join(idn_library::recording::LOCK);
        std::fs::File::options()
            .write(true)
            .open(&lock)
            .unwrap()
            .set_modified(std::time::SystemTime::now())
            .unwrap();
        assert!(being_made(&root));
    }
}
