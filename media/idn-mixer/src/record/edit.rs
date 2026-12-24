//! Clip editing (spec/extensions/idn-mixer.md §M.37): an **edit list**, a small file
//! beside a recording that says which parts of which track play where. The recorded
//! files are never changed.
//!
//! A list has **lanes**: one for each recorded track, and the cut lane ([`Lane::All`]),
//! which carries no sound and maps the timeline to recording time for what belongs to
//! no single track. A lane holds **regions** ([`Region`]): runs of the lane's own
//! recorded samples placed on the timeline. Two regions of a lane overlap only as a
//! crossfade (the earlier one's fade-out and the later one's fade-in over exactly the
//! overlap).
//!
//! This module is the list by itself, without sound: its file ([`EditList`]), the
//! operations and the overlap rule ([`ops`]), and the history ([`history`]). [`Edit`]
//! is a list open with its history, kept on the disk at each step.

use super::moves::Store;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

pub mod history;
pub mod ops;
pub mod peaks;
pub mod play;
#[cfg(test)]
mod tests;
pub mod warp;

pub use history::{Delta, History, Step, Taken, Turn};
pub use ops::{Op, Outcome, Refused, Ripple};

/// A list's file: `edit.<name>.json` (the library's names for it, so it knows which of a
/// recording's files a desk may put into it and which never leave their machine).
const PREFIX: &str = idn_library::recording::EDIT_PREFIX;
const SUFFIX: &str = idn_library::recording::EDIT_SUFFIX;
/// Its history's file: `edit.<name>.undo.jsonl`.
const UNDO_SUFFIX: &str = idn_library::recording::EDIT_UNDO_SUFFIX;
/// Its lock's file, held by the desk that has it open: `edit.<name>.lock`.
const LOCK_SUFFIX: &str = idn_library::recording::EDIT_LOCK_SUFFIX;
/// Regions in one list, at most.
pub const REGIONS_MAX: usize = 20_000;
/// Markers in one list (the timeline's and the regions' together), at most.
pub const MARKERS_MAX: usize = 2_000;
/// Lists of one recording, at most.
pub const LISTS_MAX: usize = 32;
/// A region's or a marker's name, at most (characters).
pub const NAME_MAX: usize = 80;
/// A fade, at most (seconds).
pub const FADE_MAX_SECS: u64 = 60;
/// A region's gain (dB), from and to.
pub const GAIN_MIN: f64 = -60.0;
pub const GAIN_MAX: f64 = 24.0;
/// A stretched region, at least (milliseconds): four of the stretcher's hops.
pub const STRETCH_MIN_MS: u64 = 43;
/// A list's file read, at most (bytes).
const FILE_MAX: u64 = 64 << 20;

/// A lane of a list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Lane {
    /// The cut lane (`"all"`): no sound, the timeline's map to recording time.
    All,
    /// A recorded track's, by its number in the recording.
    Track(u32),
}

impl Lane {
    /// From a command's or the file's value: `"all"` or a track's number.
    pub fn parse(v: &Value) -> Option<Lane> {
        match v {
            Value::String(s) if s == "all" => Some(Lane::All),
            Value::Number(n) => n
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .map(Lane::Track),
            _ => None,
        }
    }

    pub fn json(self) -> Value {
        match self {
            Lane::All => json!("all"),
            Lane::Track(n) => json!(n),
        }
    }

    /// As a key of an answer's `places`.
    pub fn key(self) -> String {
        match self {
            Lane::All => "all".to_owned(),
            Lane::Track(n) => n.to_string(),
        }
    }

    /// In words, for a description or a refusal.
    pub fn words(self) -> String {
        match self {
            Lane::All => "the cut lane".to_owned(),
            Lane::Track(n) => format!("track {n}"),
        }
    }
}

impl Serialize for Lane {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.json().serialize(s)
    }
}

impl<'de> Deserialize<'de> for Lane {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Lane, D::Error> {
        let v = Value::deserialize(d)?;
        Lane::parse(&v).ok_or_else(|| serde::de::Error::custom("a lane: \"all\" or a track"))
    }
}

/// A fade's shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Curve {
    Linear,
    /// Equal power.
    #[default]
    Power,
    S,
}

impl Curve {
    pub fn parse(s: &str) -> Option<Curve> {
        match s {
            "linear" => Some(Curve::Linear),
            "power" => Some(Curve::Power),
            "s" => Some(Curve::S),
            _ => None,
        }
    }

    /// The gain of a fade-in at `x` of its length (0 to 1); a fade-out's is this at
    /// `1 - x`.
    pub fn gain(self, x: f64) -> f64 {
        let x = x.clamp(0.0, 1.0);
        match self {
            Curve::Linear => x,
            Curve::Power => (x * std::f64::consts::FRAC_PI_2).sin(),
            Curve::S => x * x * (3.0 - 2.0 * x),
        }
    }
}

/// A fade at a region's start or end: its length on the timeline (samples).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fade {
    pub len: u64,
    #[serde(default)]
    pub curve: Curve,
}

/// A marker inside a region: a place in the region's own recording, so it goes with the
/// region and with its copies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionMarker {
    pub id: String,
    pub at: u64,
    #[serde(default)]
    pub name: String,
}

/// A marker on the timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    pub id: String,
    pub at: u64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub colour: Option<String>,
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// A run of a lane's own recorded samples placed on the timeline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Region {
    pub id: String,
    pub lane: Lane,
    /// Its first sample in the lane's recording.
    #[serde(rename = "in")]
    pub start: u64,
    /// The sample after its last (`None`: to the end of what is recorded, growing with a
    /// recording still being made).
    pub out: Option<u64>,
    /// Its first sample on the timeline.
    pub at: u64,
    /// With a time stretch: the speed asked for (kept on both pieces of a split), and
    /// the region's exact length on the timeline (what the stretcher is run to).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub len: Option<u64>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub gain_db: f64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub mute: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fade_in: Option<Fade>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fade_out: Option<Fade>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<RegionMarker>,
}

impl Region {
    /// A plain region: no gain, fades, name nor markers.
    pub fn plain(id: String, lane: Lane, start: u64, out: Option<u64>, at: u64) -> Region {
        Region {
            id,
            lane,
            start,
            out,
            at,
            speed: None,
            len: None,
            gain_db: 0.0,
            mute: false,
            name: None,
            colour: None,
            fade_in: None,
            fade_out: None,
            markers: Vec::new(),
        }
    }

    /// The sample after its last in the lane's recording, the lane holding `lane_len`
    /// samples now.
    pub fn out_now(&self, lane_len: u64) -> u64 {
        self.out.unwrap_or(lane_len).max(self.start)
    }

    /// Its samples of the recording.
    pub fn source_len(&self, lane_len: u64) -> u64 {
        self.out_now(lane_len) - self.start
    }

    /// Its length on the timeline.
    pub fn len_now(&self, lane_len: u64) -> u64 {
        match self.len {
            Some(l) if self.out.is_some() => l,
            _ => self.source_len(lane_len),
        }
    }

    /// The timeline sample after its last.
    pub fn end(&self, lane_len: u64) -> u64 {
        self.at.saturating_add(self.len_now(lane_len))
    }

    /// Whether it is time-stretched.
    pub fn stretched(&self) -> bool {
        self.out.is_some() && self.len.is_some()
    }

    /// The recording's samples that `d` timeline samples of it hold (`d` itself without
    /// a stretch).
    pub fn source_of(&self, d: u64, lane_len: u64) -> u64 {
        match self.len {
            Some(l) if self.out.is_some() && l > 0 => {
                let s = u128::from(self.source_len(lane_len));
                let l = u128::from(l);
                u64::try_from((u128::from(d) * s + l / 2) / l).unwrap_or(u64::MAX)
            }
            _ => d,
        }
    }

    /// The timeline samples that `s` samples of its recording take.
    pub fn timeline_of(&self, s: u64, lane_len: u64) -> u64 {
        match self.len {
            Some(l) if self.out.is_some() => {
                let src = u128::from(self.source_len(lane_len)).max(1);
                u64::try_from((u128::from(s) * u128::from(l) + src / 2) / src).unwrap_or(u64::MAX)
            }
            _ => s,
        }
    }

    /// The speed its sound really plays at (1 without a stretch).
    pub fn ratio(&self, lane_len: u64) -> f64 {
        match self.len {
            Some(l) if self.out.is_some() && l > 0 => self.source_len(lane_len) as f64 / l as f64,
            _ => 1.0,
        }
    }

    /// Whether `next` goes on exactly where this one stops, on the timeline and in the
    /// recording, at the same speed: a cut that is not heard, so it takes no cut fade.
    pub fn joins(&self, next: &Region, lane_len: u64) -> bool {
        self.lane == next.lane
            && self.end(lane_len) == next.at
            && self.out == Some(next.start)
            && self.speed == next.speed
    }
}

/// What is recorded, as a list's operations need to know it.
pub trait Ground {
    /// The recording's tracks, by number.
    fn tracks(&self) -> Vec<u32>;
    /// The samples a lane holds now (the cut lane: the recording's length); `None`: no
    /// such track.
    fn len(&self, lane: Lane) -> Option<u64>;
    /// Whether the recording is still being made.
    fn growing(&self) -> bool;
    /// The zero crossing of a track's sound nearest sample `at` of its recording, no
    /// further than `within` samples away.
    fn zero(&self, track: u32, at: u64, within: u64) -> Option<u64>;
}

/// A recording's tracks and length as plain numbers.
#[derive(Debug, Clone, Default)]
pub struct Lengths {
    pub tracks: BTreeMap<u32, u64>,
    /// The recording's length (`None`: its shortest track's).
    pub frames: Option<u64>,
    pub growing: bool,
}

impl Ground for Lengths {
    fn tracks(&self) -> Vec<u32> {
        self.tracks.keys().copied().collect()
    }

    fn len(&self, lane: Lane) -> Option<u64> {
        match lane {
            Lane::All => Some(
                self.frames
                    .unwrap_or_else(|| self.tracks.values().copied().min().unwrap_or(0)),
            ),
            Lane::Track(n) => self.tracks.get(&n).copied(),
        }
    }

    fn growing(&self) -> bool {
        self.growing
    }

    fn zero(&self, _: u32, _: u64, _: u64) -> Option<u64> {
        None
    }
}

/// An edit list, as its file holds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EditList {
    /// Its name.
    pub edit: String,
    /// The recording's rate (samples a second).
    pub rate: u32,
    /// Goes up at each change (an undo and a redo too).
    #[serde(default)]
    pub rev: u64,
    /// The number the next id takes; never goes back.
    #[serde(default)]
    pub next: u64,
    #[serde(default)]
    pub regions: Vec<Region>,
    #[serde(default)]
    pub markers: Vec<Marker>,
}

impl EditList {
    /// A new list: one region for each lane, the whole of it, so it plays exactly as
    /// the recording (open-ended while the recording is being made).
    pub fn new(name: &str, rate: u32, g: &dyn Ground) -> EditList {
        let mut l = EditList {
            edit: name.to_owned(),
            rate,
            rev: 0,
            next: 1,
            regions: Vec::new(),
            markers: Vec::new(),
        };
        let lanes = std::iter::once(Lane::All).chain(g.tracks().into_iter().map(Lane::Track));
        for lane in lanes {
            let out = (!g.growing()).then(|| g.len(lane).unwrap_or(0));
            if out == Some(0) {
                continue;
            }
            let id = l.id('r');
            l.regions.push(Region::plain(id, lane, 0, out, 0));
        }
        l
    }

    /// A new id of a kind (`r` regions, `k` region markers, `m` timeline markers).
    pub fn id(&mut self, kind: char) -> String {
        let id = format!("{kind}{}", self.next);
        self.next += 1;
        id
    }

    /// The list in `text`.
    pub fn parse(text: &str) -> Result<EditList, String> {
        serde_json::from_str(text).map_err(|e| format!("not an edit list: {e}"))
    }

    /// As the file holds it.
    pub fn text(&self) -> String {
        let mut t = serde_json::to_string(self).unwrap_or_default();
        t.push('\n');
        t
    }

    /// The list `name` kept in folder `dir`: `None` when it has none of that name.
    pub fn load(dir: &Path, name: &str) -> io::Result<Option<EditList>> {
        let file = list_file(name).ok_or_else(not_a_name)?;
        match idn_common::fsutil::read_capped(&dir.join(file), FILE_MAX) {
            Ok(b) => {
                let mut l = EditList::parse(&String::from_utf8_lossy(&b))
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                // (The file's name is the list's: a copy made by hand keeps no old one.)
                name.clone_into(&mut l.edit);
                Ok(Some(l))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Written whole into folder `dir` (made when it isn't there; through a temporary
    /// file), the file it replaces kept beside it as `.bak`.
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let file = list_file(&self.edit).ok_or_else(not_a_name)?;
        let path = dir.join(&file);
        match std::fs::read(&path) {
            Ok(old) => idn_common::fsutil::write_atomic(&dir.join(format!("{file}.bak")), &old)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => std::fs::create_dir_all(dir)?,
            Err(e) => return Err(e),
        }
        idn_common::fsutil::write_atomic(&path, self.text().as_bytes())
    }

    /// The region `id`.
    pub fn region(&self, id: &str) -> Option<&Region> {
        self.regions.iter().find(|r| r.id == id)
    }

    /// A lane's regions in the order of the timeline.
    pub fn lane(&self, lane: Lane) -> Vec<&Region> {
        let mut v: Vec<&Region> = self.regions.iter().filter(|r| r.lane == lane).collect();
        v.sort_by_key(|r| r.at);
        v
    }

    /// The timeline's length: the end of its last region.
    pub fn frames(&self, g: &dyn Ground) -> u64 {
        self.regions
            .iter()
            .map(|r| r.end(g.len(r.lane).unwrap_or(0)))
            .max()
            .unwrap_or(0)
    }

    /// Open-ended regions closed at what is recorded: for a recording that is finished.
    /// Whether any was.
    pub fn close(&mut self, g: &dyn Ground) -> bool {
        let mut any = false;
        for r in &mut self.regions {
            if r.out.is_none() {
                r.out = Some(g.len(r.lane).unwrap_or(0).max(r.start));
                any = true;
            }
        }
        any
    }

    /// What plays on a lane at timeline sample `t`: the regions there (two in a
    /// crossfade, the earlier first), each with the sample of the lane's recording.
    pub fn under(&self, lane: Lane, t: u64, g: &dyn Ground) -> Vec<(&Region, u64)> {
        let n = g.len(lane).unwrap_or(0);
        let mut v: Vec<(&Region, u64)> = self
            .regions
            .iter()
            .filter(|r| r.lane == lane && r.at <= t && t < r.end(n))
            .map(|r| (r, r.start + r.source_of(t - r.at, n)))
            .collect();
        v.sort_by_key(|(r, _)| r.at);
        v
    }

    /// Where sample `s` of a lane's recording is on the timeline: once for each region
    /// that holds it (none: cut away), with the region's id, in the timeline's order.
    pub fn places_of(&self, lane: Lane, s: u64, g: &dyn Ground) -> Vec<(&str, u64)> {
        let n = g.len(lane).unwrap_or(0);
        let mut v: Vec<(&str, u64)> = self
            .regions
            .iter()
            .filter(|r| r.lane == lane && r.start <= s && s < r.out_now(n))
            .map(|r| (r.id.as_str(), r.at + r.timeline_of(s - r.start, n)))
            .collect();
        v.sort_by_key(|(_, t)| *t);
        v
    }

    /// The list, or the regions of `lanes` that touch the span `from..to`, as `edit_get`
    /// answers it.
    pub fn get(&self, lanes: Option<&[Lane]>, span: Option<(u64, u64)>, g: &dyn Ground) -> Value {
        let regions: Vec<&Region> = self
            .regions
            .iter()
            .filter(|r| lanes.is_none_or(|l| l.contains(&r.lane)))
            .filter(|r| span.is_none_or(|(a, b)| r.at < b && a < r.end(g.len(r.lane).unwrap_or(0))))
            .collect();
        json!({
            "edit": self.edit,
            "rate": self.rate,
            "rev": self.rev,
            "frames": self.frames(g),
            "regions": regions,
            "markers": self.markers,
        })
    }
}

fn not_a_name() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "not an edit list's name")
}

/// Whether `name` names a list: as a mix version's, 1–40 of `A–Z a–z 0–9 - _`.
pub fn list_name_ok(name: &str) -> bool {
    super::moves::version_name_ok(name)
}

/// The file of the list `name` in the folder that keeps it (`None`: not a name).
pub fn list_file(name: &str) -> Option<String> {
    list_name_ok(name).then(|| format!("{PREFIX}{name}{SUFFIX}"))
}

/// The file of the list `name`'s history.
pub fn undo_file(name: &str) -> Option<String> {
    list_name_ok(name).then(|| format!("{PREFIX}{name}{UNDO_SUFFIX}"))
}

/// The file of the list `name`'s lock, beside it: held by the desk that has it open.
pub fn lock_file(name: &str) -> Option<String> {
    list_name_ok(name).then(|| format!("{PREFIX}{name}{LOCK_SUFFIX}"))
}

/// The lists kept in folder `dir` (a recording's, or a desk's local folder for one), by
/// name.
pub fn lists(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            let name = n.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)?;
            list_name_ok(name).then(|| name.to_owned())
        })
        .collect();
    out.sort();
    out
}

/// A recording's lists as they are listed: `{"name", "store"}` each, those with the
/// recording (in `dir`) and those in `local` (this desk's folder for it), by name.
pub fn listing(dir: &Path, local: Option<&Path>) -> Vec<Value> {
    let mut all: Vec<(String, Store)> = lists(dir)
        .into_iter()
        .map(|n| (n, Store::Library))
        .collect();
    if let Some(l) = local {
        all.extend(lists(l).into_iter().map(|n| (n, Store::Local)));
    }
    all.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.name().cmp(b.1.name())));
    all.into_iter()
        .map(|(n, s)| json!({"name": n, "store": s.name()}))
        .collect()
}

/// A list's files in a folder: the list, the one before it, its history.
fn files_of(name: &str) -> Option<[String; 3]> {
    let (file, undo) = (list_file(name)?, undo_file(name)?);
    Some([file.clone(), format!("{file}.bak"), undo])
}

fn there(dir: &Path, name: &str) -> bool {
    list_file(name).is_some_and(|f| dir.join(f).is_file())
}

fn taken() -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, "a list of that name is there")
}

/// The list `from` in folder `dir` copied as `to` in folder `into` (its history is not:
/// a copy starts its own). Refused (`AlreadyExists`) over a list of that name, and with
/// [`LISTS_MAX`] lists there already.
pub fn copy_list(dir: &Path, from: &str, into: &Path, to: &str) -> io::Result<()> {
    let mut l = EditList::load(dir, from)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no list of that name"))?;
    if list_file(to).is_none() {
        return Err(not_a_name());
    }
    if there(into, to) {
        return Err(taken());
    }
    if lists(into).len() >= LISTS_MAX {
        return Err(io::Error::other(format!(
            "at most {LISTS_MAX} lists a recording"
        )));
    }
    to.clone_into(&mut l.edit);
    l.save(into)
}

/// The list `from` in folder `dir` renamed `to`, its history with it. Refused
/// (`AlreadyExists`) over a list of that name.
pub fn rename_list(dir: &Path, from: &str, to: &str) -> io::Result<()> {
    let (old, new) = (
        files_of(from).ok_or_else(not_a_name)?,
        files_of(to).ok_or_else(not_a_name)?,
    );
    let mut l = EditList::load(dir, from)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no list of that name"))?;
    if there(dir, to) {
        return Err(taken());
    }
    to.clone_into(&mut l.edit);
    idn_common::fsutil::write_atomic(&dir.join(&new[0]), l.text().as_bytes())?;
    let _ = std::fs::remove_file(dir.join(&new[1]));
    match std::fs::rename(dir.join(&old[2]), dir.join(&new[2])) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            let _ = std::fs::remove_file(dir.join(&new[0]));
            return Err(e);
        }
        _ => {}
    }
    std::fs::remove_file(dir.join(&old[0]))?;
    let _ = std::fs::remove_file(dir.join(&old[1]));
    Ok(())
}

/// The list `name` removed from folder `dir`, its history and the one before it too.
pub fn delete_list(dir: &Path, name: &str) -> io::Result<()> {
    let files = files_of(name).ok_or_else(not_a_name)?;
    std::fs::remove_file(dir.join(&files[0]))?;
    for f in &files[1..] {
        let _ = std::fs::remove_file(dir.join(f));
    }
    Ok(())
}

/// The list `name` moved with its history from folder `from` to folder `to` (between a
/// recording's folder and a desk's local one). Refused (`AlreadyExists`) when `to` has
/// a list of that name, unless `replace`: then the one replaced is kept there as
/// `.bak`. An error leaves the list where it was.
pub fn move_list(name: &str, from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    let files = files_of(name).ok_or_else(not_a_name)?;
    let bytes = std::fs::read(from.join(&files[0]))?;
    let replaced = match std::fs::read(to.join(&files[0])) {
        Ok(_) if !replace => return Err(taken()),
        Ok(old) => Some(old),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    std::fs::create_dir_all(to)?;
    if let Some(old) = &replaced {
        idn_common::fsutil::write_atomic(&to.join(&files[1]), old)?;
    }
    let undo = std::fs::read(from.join(&files[2])).ok();
    match &undo {
        Some(u) => idn_common::fsutil::write_atomic(&to.join(&files[2]), u)?,
        None => {
            let _ = std::fs::remove_file(to.join(&files[2]));
        }
    }
    idn_common::fsutil::write_atomic(&to.join(&files[0]), &bytes)?;
    if let Err(e) = std::fs::remove_file(from.join(&files[0])) {
        // (Not in two places: the new copy taken back, the one replaced put back.)
        let _ = match &replaced {
            Some(old) => idn_common::fsutil::write_atomic(&to.join(&files[0]), old),
            None => std::fs::remove_file(to.join(&files[0])),
        };
        return Err(e);
    }
    for f in &files[1..] {
        let _ = std::fs::remove_file(from.join(f));
    }
    Ok(())
}

/// A list open with its history, in the folder that keeps it: each step is on the disk
/// before it is answered.
#[derive(Debug)]
pub struct Edit {
    pub list: EditList,
    pub history: History,
    dir: PathBuf,
    /// The gesture of the last step, while commands of it may still follow.
    gesture: Option<String>,
}

/// What a step, an undo or a redo did.
#[derive(Debug, Clone, PartialEq)]
pub struct Done {
    pub rev: u64,
    pub description: String,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
    pub added: Vec<String>,
    /// Whether the timeline's markers changed.
    pub markers: bool,
    pub places: serde_json::Map<String, Value>,
    /// What moved later sound along the timeline, for what else lies on it.
    pub ripples: Vec<Ripple>,
    /// For each of `ripples`: where what it takes to a cut is kept, or what it puts back
    /// (none: nothing either way).
    pub turns: Vec<Turn>,
}

impl Done {
    /// As `edit` answers it.
    pub fn json(&self) -> Value {
        json!({
            "rev": self.rev,
            "changed": self.changed,
            "removed": self.removed,
            "added": self.added,
            "markers": self.markers,
            "places": self.places,
            "description": self.description,
        })
    }

    /// Whether anything changed.
    pub fn any(&self) -> bool {
        self.markers
            || !(self.changed.is_empty() && self.removed.is_empty() && self.added.is_empty())
    }
}

impl Edit {
    /// The list `name` of folder `dir` opened, made when it isn't there. A finished
    /// recording's open-ended regions are closed.
    pub fn open(dir: &Path, name: &str, rate: u32, g: &dyn Ground, max: usize) -> io::Result<Edit> {
        let (list, new) = match EditList::load(dir, name)? {
            Some(l) => (l, false),
            None => {
                if lists(dir).len() >= LISTS_MAX {
                    return Err(io::Error::other(format!(
                        "at most {LISTS_MAX} lists a recording"
                    )));
                }
                (EditList::new(name, rate, g), true)
            }
        };
        let mut e = Edit {
            history: History::load(dir, name, max),
            list,
            dir: dir.to_owned(),
            gesture: None,
        };
        if (!g.growing() && e.list.close(g)) || new {
            e.list.save(dir)?;
        }
        Ok(e)
    }

    /// The folder that keeps it.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The folder that keeps it from now (the list was moved there).
    pub fn moved(&mut self, dir: &Path) {
        dir.clone_into(&mut self.dir);
    }

    fn done(&self, d: &Delta, out: Outcome, turns: Vec<Turn>, description: String) -> Done {
        let (changed, removed, added) = d.ids();
        Done {
            rev: self.list.rev,
            description,
            changed,
            removed,
            added,
            markers: d.markers.is_some(),
            places: out.places,
            ripples: out.ripples,
            turns,
        }
    }

    /// One step: all of `ops` done or none. With `rev`, refused when the list's is
    /// another. Commands that follow each other with one `gesture` are one step of the
    /// history: the list is first put back as it was before the gesture.
    pub fn apply(
        &mut self,
        ops: &[Op],
        description: Option<&str>,
        rev: Option<u64>,
        gesture: Option<&str>,
        g: &dyn Ground,
    ) -> Result<Done, Refused> {
        // (Within a gesture the client's `rev` is the one its last command answered.)
        if let Some(r) = rev
            && r != self.list.rev
        {
            return Err(Refused::Stale(self.list.rev));
        }
        let again =
            gesture.is_some() && self.gesture.as_deref() == gesture && self.history.can_undo();
        let before = if again {
            let mut l = self.list.clone();
            self.history
                .last()
                .ok_or_else(|| Refused::Other("no step".into()))?
                .delta
                .back(&mut l);
            l
        } else {
            self.list.clone()
        };
        let mut work = before.clone();
        let out = ops::apply(&mut work, ops, g)?;
        let delta = Delta::between(&before, &work);
        let description = match description.map(str::trim).filter(|d| !d.is_empty()) {
            Some(d) => d.chars().take(200).collect(),
            None => ops::describe(ops, before.rate),
        };
        if delta.is_empty() && !again {
            self.gesture = None;
            return Ok(self.done(&delta, out, Vec::new(), description));
        }
        work.rev = self.list.rev + 1;
        let step = Step::new(&description, ops.len(), delta, out.ripples.clone());
        // (A gesture's next command: what its last one moved goes back first.)
        let mut out = out;
        let mut turns = Vec::new();
        if again && let Some(last) = self.history.last() {
            let mut all = Ripple::all_back(&last.ripples);
            all.append(&mut out.ripples);
            out.ripples = all;
            turns = last.turns_back();
        }
        let fresh = step.ripples.len();
        let mut history = self.history.clone();
        if again {
            history.replace_last(step);
        } else {
            history.push(step);
        }
        // (What the client sees changed by this command: from the list as it had it.)
        let seen = self.keep(work, history)?;
        self.gesture = gesture.map(str::to_owned);
        let at = self.history.position() - 1;
        turns.extend((0..fresh).map(|ripple| Turn::Forth { step: at, ripple }));
        Ok(self.done(&seen, out, turns, description))
    }

    /// The list `work` with its history `history` in place of the ones open, once both are
    /// on the disk: what that changes in the list. An error (a full disk) leaves both as
    /// they were, here and on the disk.
    fn keep(&mut self, work: EditList, mut history: History) -> Result<Delta, Refused> {
        work.save(&self.dir).map_err(Refused::io)?;
        if let Err(e) = history.save(&self.dir, &work.edit) {
            // (The list's file before is the one its save kept beside it: given its name
            // again, which takes no room on the disk.)
            let back = files_of(&work.edit).map_or_else(
                || Err(not_a_name()),
                |f| std::fs::rename(self.dir.join(&f[1]), self.dir.join(&f[0])),
            );
            return Err(Refused::io(match back {
                Ok(()) => e,
                Err(b) => {
                    io::Error::other(format!("{e} (nor could the list's file be put back: {b})"))
                }
            }));
        }
        let seen = Delta::between(&self.list, &work);
        self.list = work;
        self.history = history;
        Ok(seen)
    }

    fn walk(&mut self, steps: usize, back: bool) -> Result<Done, Refused> {
        self.gesture = None;
        let mut work = self.list.clone();
        let mut history = self.history.clone();
        let mut description = String::new();
        let mut ripples = Vec::new();
        let mut turns = Vec::new();
        let mut n = 0;
        while n < steps.max(1) {
            let step = if back { history.undo() } else { history.redo() };
            let Some(step) = step else { break };
            if back {
                step.delta.back(&mut work);
                ripples.extend(Ripple::all_back(&step.ripples));
                turns.extend(step.turns_back());
            } else {
                step.delta.forth(&mut work);
                ripples.extend(step.ripples.iter().cloned());
                turns.extend(step.turns_forth(history.position() - 1));
            }
            step.description.clone_into(&mut description);
            n += 1;
        }
        if n == 0 {
            let what = if back {
                "nothing to undo"
            } else {
                "nothing to redo"
            };
            return Err(Refused::Other(what.into()));
        }
        work.rev = self.list.rev + 1;
        let seen = self.keep(work, history)?;
        let out = Outcome {
            ripples,
            ..Outcome::default()
        };
        Ok(self.done(&seen, out, turns, description))
    }

    /// What the ripples of steps took to a cut (§M.37), kept with those steps (by their
    /// place in the history) so an undo puts it back: while the list is still at `rev`
    /// (a change made since leaves them as they are).
    pub fn keep_taken(&mut self, rev: u64, taken: BTreeMap<usize, Vec<Taken>>) -> io::Result<()> {
        if self.list.rev != rev {
            return Ok(());
        }
        let mut any = false;
        for (i, t) in taken {
            any |= self.history.set_taken(i, t);
        }
        if any {
            self.history.save(&self.dir, &self.list.edit)?;
        }
        Ok(())
    }

    /// The last `steps` steps (1 at least) turned back.
    pub fn undo(&mut self, steps: usize) -> Result<Done, Refused> {
        self.walk(steps, true)
    }

    /// The last `steps` steps turned back, done again.
    pub fn redo(&mut self, steps: usize) -> Result<Done, Refused> {
        self.walk(steps, false)
    }

    /// The recording is finished: the list's open-ended regions closed at what was
    /// recorded and the list saved, as it was otherwise (no step of the history, its
    /// `rev` the same). Ends a gesture. Whether any was.
    pub fn finish(&mut self, g: &dyn Ground) -> io::Result<bool> {
        if g.growing() || !self.list.close(g) {
            return Ok(false);
        }
        self.gesture = None;
        self.list.save(&self.dir)?;
        Ok(true)
    }

    /// The gesture ended: what follows is a step of its own.
    pub fn gesture_end(&mut self) {
        self.gesture = None;
    }

    /// As the desk's state has it: `{name, rev, seconds, can_undo, can_redo, undo, redo}`.
    pub fn state(&self, g: &dyn Ground) -> Value {
        json!({
            "name": self.list.edit,
            "rev": self.list.rev,
            "seconds": self.list.frames(g) as f64 / f64::from(self.list.rate.max(1)),
            "can_undo": self.history.can_undo(),
            "can_redo": self.history.can_redo(),
            "undo": self.history.undo_words(),
            "redo": self.history.redo_words(),
        })
    }
}
