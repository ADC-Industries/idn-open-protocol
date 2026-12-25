//! A recording's folder: its manifest, its tracks and the parts each goes on in. The one
//! place that knows how a recording lies on the disk: the desk that writes and plays it,
//! the library that lists it and the Node that mirrors it all ask here.

use super::{LOCK, SESSION, SESSION_MAX, plain};
use serde_json::Value;
use std::io;
use std::path::{Path, PathBuf};

/// Parts of one track, at most (its first file one of them).
pub const PARTS_MAX: u32 = 1000;
/// Folders inside a recording followed, at most this deep.
pub const DEPTH_MAX: usize = 8;

/// The name of part `n` (from 2) of the track whose first file is `file`: `01 Vox.wav`
/// goes on in `01 Vox part 2.wav`.
pub fn part_name(file: &str, n: u32) -> String {
    let stem = Path::new(file)
        .file_stem()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    format!("{stem} part {n}.wav")
}

/// The path of part `n` (from 2) of the track whose first file is at `first`
/// ([`part_name`]).
pub fn part_path(first: &Path, n: u32) -> PathBuf {
    let file = first.file_name().unwrap_or_default().to_string_lossy();
    first.with_file_name(part_name(&file, n))
}

/// Whether the file at `p` is a later part of a track, not a track of its own: named as
/// one, its track's first file beside it. (One with no first file is a track: another
/// recorder's "Bass part 2.wav".)
fn later_part(p: &Path) -> bool {
    let Some(stem) = p.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
        return false;
    };
    stem.rsplit_once(" part ").is_some_and(|(base, n)| {
        n.parse::<u32>().is_ok_and(|n| n >= 2) && p.with_file_name(format!("{base}.wav")).exists()
    })
}

/// A track's file `file` and its later parts, those `there` says are there (an archived
/// recording's are in the bucket).
pub(crate) fn parts_where(file: &str, there: impl Fn(&str) -> bool) -> Vec<String> {
    let mut out = vec![file.to_owned()];
    out.extend(
        (2..=PARTS_MAX)
            .map(|n| part_name(file, n))
            .take_while(|p| there(p)),
    );
    out
}

/// The folder of a recording. Nothing is kept: each question looks at the disk, and
/// nothing is written, so one being made is not disturbed.
#[derive(Debug, Clone, Copy)]
pub struct RecordingFolder<'a> {
    dir: &'a Path,
}

impl<'a> RecordingFolder<'a> {
    pub fn new(dir: &'a Path) -> RecordingFolder<'a> {
        RecordingFolder { dir }
    }

    /// Its manifest ([`SESSION`]). `InvalidData` when it is no JSON; the file's own error
    /// when it can't be read (`NotFound`: a folder of WAVs without one).
    pub fn manifest(&self) -> io::Result<Manifest> {
        let b = idn_common::fsutil::read_capped(&self.dir.join(SESSION), SESSION_MAX)?;
        serde_json::from_slice(&b)
            .map(Manifest)
            .map_err(idn_common::err::invalid_data)
    }

    /// The recording's id: made as it was recorded, in its manifest, and its own wherever
    /// its folder goes and whatever it is named. `None`: it has none (made by another
    /// program), or not one that can be a folder's name.
    pub fn id(&self) -> Option<String> {
        self.manifest().ok()?.0["id"]
            .as_str()
            .filter(|i| (8..=64).contains(&i.len()) && i.bytes().all(|b| b.is_ascii_alphanumeric()))
            .map(str::to_owned)
    }

    /// Whether it was written whole: no growing mark ([`LOCK`]) in it. One with the mark is
    /// being made, being fetched, or was left by a desk that stopped
    /// ([`super::growing`] tells them apart).
    pub fn finished(&self) -> bool {
        !self.dir.join(LOCK).is_file()
    }

    /// Its tracks, each with its number and its first file: by its manifest, each track's
    /// channel; without one, its WAV files by name ([`RecordingFolder::wav_files`]),
    /// numbered from 1.
    pub fn track_files(&self) -> io::Result<Vec<(usize, PathBuf)>> {
        match self.manifest() {
            Ok(m) => {
                let mut out = Vec::new();
                for t in m.tracks() {
                    if let Some(file) = t.file_anywhere() {
                        let n = t.channel().map_or(out.len() + 1, |n| n as usize);
                        out.push((n, self.dir.join(file)));
                    }
                }
                Ok(out)
            }
            Err(e) if e.kind() == io::ErrorKind::InvalidData => Err(e),
            Err(_) => Ok((1..).zip(self.wav_files()?).collect()),
        }
    }

    /// The first files of the tracks of a folder without a manifest: its WAVs, by name,
    /// but for the later parts of others.
    pub fn wav_files(&self) -> io::Result<Vec<PathBuf>> {
        let mut wavs: Vec<PathBuf> = std::fs::read_dir(self.dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("wav")))
            .filter(|p| !later_part(p))
            .collect();
        wavs.sort();
        Ok(wavs)
    }

    /// The files of the track whose first file is `file`: it, and the later parts there, in
    /// order.
    pub fn parts(&self, file: &str) -> Vec<String> {
        parts_where(file, |p| self.dir.join(p).is_file())
    }
}

/// A recording's manifest, as read.
#[derive(Debug, Clone, Default)]
pub struct Manifest(Value);

impl Manifest {
    /// All of it.
    pub fn value(&self) -> &Value {
        &self.0
    }

    /// The recording's rate, when it says one.
    pub fn rate(&self) -> Option<u32> {
        self.0["rate"].as_u64().and_then(|r| u32::try_from(r).ok())
    }

    /// Its tracks, in its order.
    pub fn tracks(&self) -> impl Iterator<Item = ManifestTrack<'_>> {
        self.0["tracks"]
            .as_array()
            .into_iter()
            .flatten()
            .map(ManifestTrack)
    }
}

/// A track as a manifest has it.
#[derive(Debug, Clone, Copy)]
pub struct ManifestTrack<'a>(&'a Value);

impl<'a> ManifestTrack<'a> {
    /// All it says of it.
    pub fn value(&self) -> &'a Value {
        self.0
    }

    /// The channel it was recorded for (its number).
    pub fn channel(&self) -> Option<u64> {
        self.0["channel"].as_u64()
    }

    pub fn name(&self) -> Option<&'a str> {
        self.0["name"].as_str()
    }

    /// Its first file as the manifest says it, whatever that is (empty: nothing).
    pub fn file_said(&self) -> &'a str {
        self.0["file"].as_str().unwrap_or("")
    }

    /// Its first file, when that is a file of the recording's folder.
    pub fn file(&self) -> Option<&'a str> {
        Some(self.file_said()).filter(|f| plain(f))
    }

    /// As [`ManifestTrack::file`], only a name that stays in the folder on every system
    /// (on Windows `C:x` leads to a drive): what a desk opens.
    pub fn file_anywhere(&self) -> Option<&'a str> {
        self.file().filter(|f| !f.contains(':'))
    }
}
