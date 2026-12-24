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

mod reader;
mod recorder;
mod session;
mod soundcheck;
mod wav;
use reader::*;
pub use recorder::{Recorder, Setup, Track, made_here};
pub use session::Session;
use soundcheck::*;
pub use soundcheck::{LOOK_EVERY, Section, Soundcheck, Transport};
use wav::*;
pub use wav::{Format, WavIn};

/// The data a WAV file part holds, at most (4 GB less room for its header; a whole number
/// of 3-byte and of 4-byte samples).
const PART_BYTES: u64 = 0xFFFF_0000;
/// The manifest in a recording's folder.
pub const SESSION: &str = "session.json";
/// The desk's settings as the recording started, as a snapshot holds them.
pub const DESK: &str = "desk.json";
/// The desk's settings as it stopped.
pub const DESK_END: &str = "desk-end.json";

/// The id of the recording in `dir`: made as it was recorded, in its [`SESSION`], and its
/// own wherever its folder goes and whatever it is named. `None`: it has none (made by
/// another program), or not one that can be a folder's name.
pub fn id_of(dir: &Path) -> Option<String> {
    let b = idn_common::fsutil::read_capped(&dir.join(SESSION), 1 << 20).ok()?;
    let v: Value = serde_json::from_slice(&b).ok()?;
    v["id"]
        .as_str()
        .filter(|i| (8..=64).contains(&i.len()) && i.bytes().all(|b| b.is_ascii_alphanumeric()))
        .map(str::to_owned)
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

#[cfg(test)]
mod tests;
