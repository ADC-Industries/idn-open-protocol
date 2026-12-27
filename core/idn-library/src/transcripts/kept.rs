//! Where transcripts are kept, and what is kept, in memory: an item's in the library's
//! meta folder (each sound track of a file with several its own), a recording's in its own
//! folder.

use super::{Part, Subject, Transcript, language_form};
use crate::META_DIR;
use crate::index::Entry;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The folder in the library's [`META_DIR`] that holds its items' transcripts
/// (`ID.LANG.json`; of a sound track after the file's first, `ID.track-K.LANG.json`).
pub const ITEMS_DIR: &str = "transcripts";
/// The folder in a recording's folder that holds its transcripts (`mix.LANG.json`,
/// `track-K.LANG.json`).
pub const RECORDING_DIR: &str = "Transcripts";
/// A transcript's file read, at most (bytes).
const FILE_MOST: u64 = 64 << 20;
const ENDING: &str = ".json";
const TRACK: &str = "track-";

/// An item's bytes as a transcript was made of them: its size and time, and its SHA-256
/// when known. One made of other bytes than the item has now is not given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) size: u64,
    pub(crate) modified: u64,
    pub(crate) sha256: Option<String>,
}

impl Stamp {
    pub(crate) fn of(e: &Entry) -> Stamp {
        Stamp {
            size: e.size,
            modified: e.mtime,
            sha256: e.sha256.clone(),
        }
    }

    /// Whether the bytes `now` are those it was made of: the same SHA-256 when both are
    /// known, else the same size and time.
    pub(crate) fn matches(&self, now: &Stamp) -> bool {
        match (&self.sha256, &now.sha256) {
            (Some(a), Some(b)) => a == b,
            _ => (self.size, self.modified) == (now.size, now.modified),
        }
    }

    fn to_json(&self) -> Value {
        json!({"size": self.size, "modified": self.modified, "sha256": self.sha256})
    }

    fn from_json(v: &Value) -> Option<Stamp> {
        Some(Stamp {
            size: v["size"].as_u64()?,
            modified: v["modified"].as_u64()?,
            sha256: v["sha256"].as_str().map(str::to_owned),
        })
    }
}

/// What a transcript's sound was: an item's bytes, or a recording's mix or track as
/// [`crate::play`] reads it (`LibraryServer::sound_keys`).
/// One made of other sound than its subject has now is not given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Of {
    Bytes(Stamp),
    Sound(String),
}

/// Where a subject's transcripts are kept.
#[derive(Debug, Clone)]
pub(crate) enum Place {
    /// An item's: in the library's meta folder.
    Item,
    /// A recording's: in its folder.
    Recording(PathBuf),
}

/// A transcript's file's name before its language: the item's id, `ID.track-K` for a sound
/// track after its first, `mix` or `track-K`.
fn stem(s: &Subject) -> String {
    match s.part {
        Part::Item => s.id.clone(),
        Part::Stream(k) => format!("{}.{TRACK}{k}", s.id),
        Part::Mix => "mix".into(),
        Part::Track(k) => format!("{TRACK}{k}"),
    }
}

/// A file's name as (its stem, its language): `STEM.LANG.json`.
fn parse(name: &str) -> Option<(&str, &str)> {
    let (stem, lang) = name.strip_suffix(ENDING)?.rsplit_once('.')?;
    (!stem.is_empty() && language_form(lang)).then_some((stem, lang))
}

/// `track-K`'s `K`.
fn track_number(name: &str) -> Option<usize> {
    name.strip_prefix(TRACK)
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse().ok())
}

/// An item's transcript's stem as its id and part: `ID`, or `ID.track-K` (`K` from 1: the
/// first sound track is the item's own).
fn item_part(stem: &str) -> Option<(&str, Part)> {
    let (id, part) = match stem.split_once('.') {
        None => (stem, Part::Item),
        Some((id, track)) => {
            let k = track_number(track).filter(|k| (1..crate::SOUND_TRACKS_MOST).contains(k))?;
            (id, Part::Stream(k))
        }
    };
    crate::index::is_id(id).then_some((id, part))
}

/// The file of subject `s`'s transcript in `lang`, kept at `place` (the library at
/// `lib`).
pub(crate) fn file(lib: &Path, place: &Place, s: &Subject, lang: &str) -> PathBuf {
    let name = format!("{}.{lang}{ENDING}", stem(s));
    match place {
        Place::Item => lib.join(META_DIR).join(ITEMS_DIR).join(name),
        Place::Recording(dir) => dir.join(RECORDING_DIR).join(name),
    }
}

/// Subject `s`'s transcript in `lang`, if it is kept and reads.
pub(crate) fn read(lib: &Path, place: &Place, s: &Subject, lang: &str) -> Option<Transcript> {
    let b = idn_common::fsutil::read_capped(&file(lib, place, s, lang), FILE_MOST).ok()?;
    Transcript::from_json(&serde_json::from_slice::<Value>(&b).ok()?)
}

/// Transcript `t` of subject `s` written (under its language), with what it was made of:
/// an item's bytes, a recording's mix's or track's sound (`"sound"`).
pub(crate) fn write(
    lib: &Path,
    place: &Place,
    s: &Subject,
    made_of: Option<&Of>,
    t: &Transcript,
) -> io::Result<()> {
    let path = file(lib, place, s, &t.language);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut v = t.to_json();
    let mut of = match made_of {
        Some(Of::Bytes(st)) => st.to_json(),
        Some(Of::Sound(k)) => json!({ "sound": k }),
        None => json!({}),
    };
    of["id"] = json!(s.id);
    if let Some(track) = s.part.track_json() {
        of["track"] = track;
    }
    v["of"] = of;
    idn_common::fsutil::write_atomic(&path, v.to_string().as_bytes())
}

/// A recording's transcripts kept: by part and language, the sound each was made of
/// (none: not said), and its transcripts' folder as it was when they were read.
#[derive(Debug, Default, Clone)]
pub(crate) struct RecordingKept {
    pub(crate) parts: BTreeMap<Part, BTreeMap<String, Option<String>>>,
    /// The recording's folder, and its transcripts' folder's time (none: no such folder).
    pub(crate) seen: Option<(PathBuf, Option<SystemTime>)>,
}

/// What recording folder `folder`'s transcripts' folder is now, as [`RecordingKept::seen`]
/// keeps it.
pub(crate) fn seen_now(folder: &Path) -> (PathBuf, Option<SystemTime>) {
    let t = std::fs::metadata(folder.join(RECORDING_DIR))
        .and_then(|m| m.modified())
        .ok();
    (folder.to_owned(), t)
}

/// The transcripts kept in recording folder `folder`, read from its files (one that
/// can't be read now is not listed).
pub(crate) fn read_recording(folder: &Path) -> RecordingKept {
    let seen = seen_now(folder);
    let mut parts: BTreeMap<Part, BTreeMap<String, Option<String>>> = BTreeMap::new();
    for e in std::fs::read_dir(folder.join(RECORDING_DIR))
        .into_iter()
        .flatten()
        .flatten()
    {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some((stem, lang)) = parse(&name) else {
            continue;
        };
        let part = if stem == "mix" {
            Part::Mix
        } else if let Some(n) = track_number(stem) {
            Part::Track(n)
        } else {
            continue;
        };
        let Some(of) = idn_common::fsutil::read_capped(&e.path(), FILE_MOST)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .map(|v| v["of"]["sound"].as_str().map(str::to_owned))
        else {
            continue;
        };
        parts.entry(part).or_default().insert(lang.to_owned(), of);
    }
    RecordingKept {
        parts,
        seen: Some(seen),
    }
}

/// The transcripts kept, by subject and language (an item's with the bytes it was made
/// of, a recording's with the sound): what the catalog lists and a search reads, without
/// a look at the disk but a recording's transcripts' folder's time.
#[derive(Debug, Default)]
pub(crate) struct Kept {
    items: BTreeMap<String, BTreeMap<Part, BTreeMap<String, Stamp>>>,
    recordings: BTreeMap<String, RecordingKept>,
}

impl Kept {
    /// Item `id`'s languages by part, its first sound track's and each other's (made of its
    /// bytes as they are `now`).
    pub(crate) fn item(&self, id: &str, now: &Stamp) -> BTreeMap<Part, Vec<String>> {
        self.items
            .get(id)
            .into_iter()
            .flatten()
            .map(|(p, l)| (*p, of_bytes(l, Some(now))))
            .filter(|(_, l)| !l.is_empty())
            .collect()
    }

    /// Subject `s`'s languages (made of its sound as it is `now`, when given).
    pub(crate) fn languages(&self, s: &Subject, now: Option<&Of>) -> Vec<String> {
        match s.part {
            Part::Item | Part::Stream(_) => {
                let now = match now {
                    Some(Of::Bytes(b)) => Some(b),
                    _ => None,
                };
                self.items
                    .get(&s.id)
                    .and_then(|i| i.get(&s.part))
                    .map(|l| of_bytes(l, now))
                    .unwrap_or_default()
            }
            p => self
                .recordings
                .get(&s.id)
                .and_then(|r| r.parts.get(&p))
                .into_iter()
                .flatten()
                .filter(|(_, of)| sound_matches(of.as_deref(), now))
                .map(|(l, _)| l.clone())
                .collect(),
        }
    }

    /// Recording `id`'s languages by part (made of its sound as it is now: `now` gives
    /// it for a part, none for any).
    pub(crate) fn recording(
        &self,
        id: &str,
        now: impl Fn(Part) -> Option<Of>,
    ) -> BTreeMap<Part, Vec<String>> {
        self.recordings
            .get(id)
            .into_iter()
            .flat_map(|r| r.parts.iter())
            .map(|(p, l)| {
                let n = now(*p);
                let langs: Vec<String> = l
                    .iter()
                    .filter(|(_, of)| sound_matches(of.as_deref(), n.as_ref()))
                    .map(|(l, _)| l.clone())
                    .collect();
                (*p, langs)
            })
            .filter(|(_, l)| !l.is_empty())
            .collect()
    }

    /// The parts of item or recording `id` with a transcript kept, of whatever sound.
    pub(crate) fn parts(&self, id: &str) -> Vec<Part> {
        let tracks = self.items.get(id).into_iter().flatten();
        let tracks = tracks.filter(|(_, l)| !l.is_empty()).map(|(p, _)| *p);
        let recording = self
            .recordings
            .get(id)
            .into_iter()
            .flat_map(|r| r.parts.iter())
            .filter(|(_, l)| !l.is_empty())
            .map(|(p, _)| *p);
        tracks.chain(recording).collect()
    }

    /// Recording `id`'s transcripts' folder as it was when they were read.
    pub(crate) fn seen(&self, id: &str) -> Option<&(PathBuf, Option<SystemTime>)> {
        self.recordings.get(id).and_then(|r| r.seen.as_ref())
    }

    /// Recording `id`'s transcripts as `r` says (read from its folder).
    pub(crate) fn set_recording(&mut self, id: &str, r: RecordingKept) {
        self.recordings.insert(id.to_owned(), r);
    }

    /// Every subject with a transcript kept.
    pub(crate) fn subjects(&self) -> Vec<Subject> {
        let items = self.items.iter().flat_map(|(id, parts)| {
            parts
                .iter()
                .filter(|(_, l)| !l.is_empty())
                .map(move |(p, _)| Subject {
                    id: id.clone(),
                    part: *p,
                })
        });
        let recordings = self.recordings.iter().flat_map(|(id, r)| {
            r.parts
                .iter()
                .filter(|(_, l)| !l.is_empty())
                .map(move |(p, _)| Subject {
                    id: id.clone(),
                    part: *p,
                })
        });
        items.chain(recordings).collect()
    }

    /// Recordings with a transcript kept, and their folders as last seen.
    pub(crate) fn recordings_kept(&self) -> Vec<(String, Option<PathBuf>)> {
        self.recordings
            .iter()
            .filter(|(_, r)| r.parts.values().any(|l| !l.is_empty()))
            .map(|(id, r)| (id.clone(), r.seen.as_ref().map(|s| s.0.clone())))
            .collect()
    }

    /// Recording `id`'s transcripts made of other sound than `now` gives for their part
    /// (none: not known, kept): their parts and languages.
    pub(crate) fn stale(&self, id: &str, now: impl Fn(Part) -> Option<Of>) -> Vec<(Part, String)> {
        self.recordings
            .get(id)
            .into_iter()
            .flat_map(|r| r.parts.iter())
            .flat_map(|(p, l)| {
                let n = now(*p);
                l.iter()
                    .filter(move |(_, of)| {
                        n.as_ref()
                            .is_some_and(|n| !sound_matches(of.as_deref(), Some(n)))
                    })
                    .map(move |(lang, _)| (*p, lang.clone()))
            })
            .collect()
    }

    /// Subject `s`'s transcript in `lang` kept (made of `of`).
    pub(crate) fn add(&mut self, s: &Subject, lang: &str, of: Option<Of>) {
        match (s.part, of) {
            (Part::Item | Part::Stream(_), Some(Of::Bytes(st))) => {
                self.items
                    .entry(s.id.clone())
                    .or_default()
                    .entry(s.part)
                    .or_default()
                    .insert(lang.to_owned(), st);
            }
            (Part::Item | Part::Stream(_), _) => {}
            (p, of) => {
                let sound = match of {
                    Some(Of::Sound(k)) => Some(k),
                    _ => None,
                };
                self.recordings
                    .entry(s.id.clone())
                    .or_default()
                    .parts
                    .entry(p)
                    .or_default()
                    .insert(lang.to_owned(), sound);
            }
        }
    }

    /// Subject `s`'s transcript in `lang` no longer kept.
    pub(crate) fn remove(&mut self, s: &Subject, lang: &str) {
        match s.part {
            Part::Item | Part::Stream(_) => {
                if let Some(parts) = self.items.get_mut(&s.id) {
                    if let Some(l) = parts.get_mut(&s.part) {
                        l.remove(lang);
                        if l.is_empty() {
                            parts.remove(&s.part);
                        }
                    }
                    if parts.is_empty() {
                        self.items.remove(&s.id);
                    }
                }
            }
            p => {
                if let Some(r) = self.recordings.get_mut(&s.id)
                    && let Some(l) = r.parts.get_mut(&p)
                {
                    l.remove(lang);
                    if l.is_empty() {
                        r.parts.remove(&p);
                    }
                }
            }
        }
    }

    /// What is kept in the library at `lib`, read from its files: its items' (those of
    /// items now, `stamps` their bytes, and of items in the trash) and those of
    /// `recordings` (id, folder). Also the files of items' transcripts to remove: of
    /// items gone for good, or made of other bytes than the item has now.
    pub(crate) fn load(
        lib: &Path,
        recordings: &[(String, PathBuf)],
        stamps: &BTreeMap<String, Stamp>,
        trash: &BTreeSet<String>,
    ) -> (Kept, Vec<PathBuf>) {
        let mut k = Kept::default();
        let mut gone = Vec::new();
        let dir = lib.join(META_DIR).join(ITEMS_DIR);
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some((stem, lang)) = parse(&name) else {
                continue;
            };
            let Some((id, part)) = item_part(stem) else {
                continue;
            };
            let path = e.path();
            let now = stamps.get(id);
            if now.is_none() && !trash.contains(id) {
                gone.push(path);
                continue;
            }
            // (One that can't be read now is left as it is, and not listed.)
            let Some(stamp) = idn_common::fsutil::read_capped(&path, FILE_MOST)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| Stamp::from_json(&v["of"]))
            else {
                continue;
            };
            if now.is_some_and(|n| !stamp.matches(n)) {
                gone.push(path);
                continue;
            }
            let s = Subject {
                id: id.to_owned(),
                part,
            };
            k.add(&s, lang, Some(Of::Bytes(stamp)));
        }
        for (id, folder) in recordings {
            k.recordings.insert(id.clone(), read_recording(folder));
        }
        (k, gone)
    }
}

/// The languages of `kept` made of the bytes `now` (none given: all).
fn of_bytes(kept: &BTreeMap<String, Stamp>, now: Option<&Stamp>) -> Vec<String> {
    kept.iter()
        .filter(|(_, st)| now.is_none_or(|n| st.matches(n)))
        .map(|(l, _)| l.clone())
        .collect()
}

/// Whether a transcript made of sound `of` (none: not said) is of the sound `now` (none:
/// not known, any is).
fn sound_matches(of: Option<&str>, now: Option<&Of>) -> bool {
    match now {
        None => true,
        Some(Of::Sound(n)) => of == Some(n.as_str()),
        Some(Of::Bytes(_)) => false,
    }
}
