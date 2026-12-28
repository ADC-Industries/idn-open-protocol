//! Markers in a recording (§M.13): named places on its timeline, each exact to the
//! sample, with an id that never changes and is never used again in that recording.
//!
//! They are kept in `markers.json` beside `session.json`, written whole and synced at
//! each change, so they survive a crash as the audio does. A finished recording has them
//! in each track WAV's own chunks too (`cue ` points and `LIST`/`adtl` labels, after the
//! sound data), so other audio editors show them; a track in parts has each marker in the
//! part its sample falls in, at its place in that part. A finished recording's WAVs get
//! its changes together, shortly after the last one ([`Wavs`]). While a recording is being
//! made, by whichever desk, its markers are in `markers.json` alone: nobody but its own
//! recorder writes into its WAVs, or cuts them.

use super::Session;
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use idn_common::wav::{Chunk, WavChunks, WavFmt, chunks_to, marker_chunk_at, said_data};
use idn_library::recording::RecordingFolder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The markers' file in a recording's folder.
pub const FILE: &str = "markers.json";
/// A marker's own JSON (`data`), serialized, at most (bytes).
pub const DATA_MAX: usize = 1024;
/// Markers in one recording, at most.
pub const MARKERS_MAX: usize = 2000;
/// A marker's name, at most (characters): a recording's, and one of an edit list.
pub const NAME_MAX: usize = 200;
/// A colour and a kind, at most (characters).
const COLOR_MAX: usize = 32;
const KIND_MAX: usize = 64;
/// `markers.json` read, at most (bytes): the most markers, each with the most data.
const FILE_MAX: u64 = 16 << 20;
/// The chunks after a WAV's sound data read, at most (bytes): more is not a file of ours.
const TAIL_MAX: u64 = 4 << 20;

/// A marker: a named place in a recording.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Marker {
    /// Its id in the recording: never changes, never used again (a deleted one's too).
    pub id: u32,
    /// Its place from the recording's start: samples, and the same in seconds.
    pub at_samples: u64,
    pub at_s: f64,
    /// Its name ("Marker N" when none was given).
    pub name: String,
    /// Its colour in panels (free text, e.g. `#rrggbb`).
    #[serde(default)]
    pub color: Option<String>,
    /// What it marks, free text (song, sermon, note), for filtering.
    #[serde(default)]
    pub kind: Option<String>,
    /// The caller's own JSON, kept as given (at most [`DATA_MAX`] bytes).
    #[serde(default)]
    pub data: Option<Value>,
    /// Who placed it: the caller's name, when known.
    #[serde(default)]
    pub by: Option<String>,
}

/// A marker's fields as a command gives them. Adding: `None` is none. Changing: `None`
/// leaves it as it is; an empty name gives back "Marker N", an empty colour or kind and a
/// null `data` clear them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MarkerFields {
    pub name: Option<String>,
    pub color: Option<String>,
    pub kind: Option<String>,
    pub data: Option<Value>,
}

/// Text for a marker: trimmed, `None` when empty; refused when too long or with control
/// characters (they go into the WAVs' labels).
pub(super) fn text(what: &str, v: &str, max: usize) -> Result<Option<String>, String> {
    let t = v.trim();
    if t.chars().count() > max {
        return Err(format!("{what}: at most {max} characters"));
    }
    if t.chars().any(char::is_control) {
        return Err(format!("{what}: no control characters"));
    }
    Ok((!t.is_empty()).then(|| t.to_owned()))
}

/// The caller's JSON, refused over [`DATA_MAX`] bytes.
fn data_ok(v: &Value) -> Result<(), String> {
    let n = serde_json::to_vec(v).map_or(usize::MAX, |b| b.len());
    if n > DATA_MAX {
        return Err(format!(
            "data: at most {DATA_MAX} bytes of JSON ({n} given)"
        ));
    }
    Ok(())
}

/// A recording's markers, as `markers.json` holds them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarkerList {
    /// The recording's rate (samples a second).
    pub rate: u32,
    /// The next marker's id (ids are never used twice in a recording).
    pub next_id: u32,
    /// In order of their place (then of their ids).
    pub markers: Vec<Marker>,
}

impl MarkerList {
    pub fn new(rate: u32) -> MarkerList {
        MarkerList {
            rate,
            next_id: 1,
            markers: Vec::new(),
        }
    }

    fn secs(&self, at: u64) -> f64 {
        at as f64 / f64::from(self.rate.max(1))
    }

    /// A time in seconds as samples at the recording's rate.
    pub fn samples(&self, s: f64) -> Result<u64, String> {
        if !s.is_finite() || s < 0.0 {
            return Err("at: seconds from the recording's start, 0 or more".into());
        }
        Ok((s * f64::from(self.rate)).round() as u64)
    }

    fn sort(&mut self) {
        self.markers.sort_by_key(|m| (m.at_samples, m.id));
    }

    /// A new marker at sample `at`, placed by `by`.
    pub fn add(&mut self, at: u64, f: MarkerFields, by: Option<String>) -> Result<Marker, String> {
        if self.markers.len() >= MARKERS_MAX {
            return Err(format!("at most {MARKERS_MAX} markers in a recording"));
        }
        let name = f.name.map(|n| text("name", &n, NAME_MAX)).transpose()?;
        let color = f.color.map(|c| text("color", &c, COLOR_MAX)).transpose()?;
        let kind = f.kind.map(|k| text("kind", &k, KIND_MAX)).transpose()?;
        let data = f.data.filter(|d| !d.is_null());
        if let Some(d) = &data {
            data_ok(d)?;
        }
        let id = self.next_id;
        self.next_id = id.checked_add(1).ok_or("no more marker ids")?;
        let m = Marker {
            id,
            at_samples: at,
            at_s: self.secs(at),
            name: name.flatten().unwrap_or_else(|| format!("Marker {id}")),
            color: color.flatten(),
            kind: kind.flatten(),
            data,
            by: by.filter(|b| !b.is_empty()),
        };
        self.markers.push(m.clone());
        self.sort();
        Ok(m)
    }

    /// Marker `id` changed: the fields given, and its place when `at` is given.
    pub fn set(&mut self, id: u32, f: MarkerFields, at: Option<u64>) -> Result<Marker, String> {
        // (All checked before anything changes.)
        let name = f.name.map(|n| text("name", &n, NAME_MAX)).transpose()?;
        let color = f.color.map(|c| text("color", &c, COLOR_MAX)).transpose()?;
        let kind = f.kind.map(|k| text("kind", &k, KIND_MAX)).transpose()?;
        if let Some(d) = f.data.as_ref().filter(|d| !d.is_null()) {
            data_ok(d)?;
        }
        let rate = self.rate.max(1);
        let m = self
            .markers
            .iter_mut()
            .find(|m| m.id == id)
            .ok_or_else(|| format!("no marker {id} in this recording"))?;
        if let Some(n) = name {
            m.name = n.unwrap_or_else(|| format!("Marker {id}"));
        }
        if let Some(c) = color {
            m.color = c;
        }
        if let Some(k) = kind {
            m.kind = k;
        }
        if let Some(d) = f.data {
            m.data = (!d.is_null()).then_some(d);
        }
        if let Some(at) = at {
            m.at_samples = at;
            m.at_s = at as f64 / f64::from(rate);
        }
        let m = m.clone();
        self.sort();
        Ok(m)
    }

    /// Marker `id` deleted: it, as it was.
    pub fn delete(&mut self, id: u32) -> Result<Marker, String> {
        let i = self
            .markers
            .iter()
            .position(|m| m.id == id)
            .ok_or_else(|| format!("no marker {id} in this recording"))?;
        Ok(self.markers.remove(i))
    }

    /// The markers of the recording in `dir` (none yet: an empty list at `rate`).
    pub fn load(dir: &Path, rate: u32) -> io::Result<MarkerList> {
        let b = match idn_common::fsutil::read_capped(&dir.join(FILE), FILE_MAX) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(MarkerList::new(rate)),
            Err(e) => return Err(e),
        };
        let mut l: MarkerList = serde_json::from_slice(&b).map_err(|e| {
            idn_common::err::invalid_data(format_args!("{FILE}: {e} (the file left as it is)"))
        })?;
        if l.rate == 0 {
            l.rate = rate;
        }
        // (A file changed by hand: its ids still never used twice.)
        let after = l.markers.iter().map(|m| m.id).max().unwrap_or(0);
        l.next_id = l.next_id.max(after.saturating_add(1));
        l.sort();
        Ok(l)
    }

    /// Written whole into `dir` and synced to the disk.
    pub fn save(&self, dir: &Path) -> io::Result<()> {
        let b = serde_json::to_vec_pretty(self).map_err(idn_common::err::other)?;
        idn_common::fsutil::write_atomic(&dir.join(FILE), &b)
    }
}

/// The markers of a recording being made, in memory for the state (each change also on
/// disk at once).
pub struct Store {
    pub dir: PathBuf,
    pub rate: u32,
    list: Mutex<MarkerList>,
    /// Its files finished and its WAVs given their markers (by [`finish`]): a change after
    /// that goes to the files on disk.
    finished: AtomicBool,
}

impl Store {
    pub fn new(dir: PathBuf, rate: u32) -> Store {
        Store {
            dir,
            rate,
            list: Mutex::new(MarkerList::new(rate)),
            finished: AtomicBool::new(false),
        }
    }

    pub fn markers(&self) -> Vec<Marker> {
        self.list.lock_ok().markers.clone()
    }
}

/// Every change of a recording's markers takes its turn on this: the file read, changed
/// and written (and the WAVs) as one, and a stop writes its WAVs' markers between two
/// changes, never during one.
static EDITS: super::Turns = super::Turns::new();

/// A finished recording's WAVs get its markers this long after the last change (each
/// write syncs every track's file: a row of changes to many tracks took minutes on a slow
/// disk).
const QUIET: Duration = Duration::from_secs(2);

/// WAVs that couldn't be given their markers are tried again this long after, then twice as
/// long each time up to the second, this many times in all.
const AGAIN: (Duration, Duration) = (Duration::from_secs(4), Duration::from_secs(300));
const TRIES: u32 = 10;

/// Told why a recording's WAVs couldn't be given its markers.
type Say = Box<dyn FnOnce(String) + Send>;

/// Whether the WAVs of the recording in `dir` may still be written by a recorder: one of this
/// program's (also while it finishes its files), or, by the growing mark in the folder, one of
/// another desk or machine. (The library's time for a mark left by a desk that stopped, not the
/// shorter one a follower goes by: a disk that stalls isn't an end.)
fn still_written(dir: &Path) -> bool {
    super::made_here(dir) || idn_library::recording::growing(dir)
}

/// WAVs owed their markers.
struct Owed {
    /// When they are written.
    due: Instant,
    /// Who is told of a failure, once.
    say: Option<Say>,
    waits: Backoff,
    tries: u32,
}

/// The recordings whose WAVs are owed their markers, and whether the thread that writes
/// them runs.
struct Owing {
    dirs: BTreeMap<PathBuf, Owed>,
    runs: bool,
}

static OWED: Mutex<Owing> = Mutex::new(Owing {
    dirs: BTreeMap::new(),
    runs: false,
});

/// What a change leaves to be done: a finished recording's WAVs given their markers
/// (nothing for the one being made: its stop does it).
#[must_use = "the WAVs aren't given the change yet"]
#[derive(Debug, PartialEq)]
pub struct Wavs(Option<PathBuf>);

impl Wavs {
    /// In the background once the changes stop ([`QUIET`]): `say` told why when they
    /// couldn't be written (the change itself is kept).
    pub fn later(self, say: impl FnOnce(String) + Send + 'static) {
        let Some(dir) = self.0 else { return };
        let mut o = OWED.lock_ok();
        let owed = Owed {
            due: Instant::now() + QUIET,
            say: Some(Box::new(say)),
            waits: Backoff::new(AGAIN.0, AGAIN.1),
            tries: 0,
        };
        o.dirs.insert(dir.clone(), owed);
        if o.runs {
            return;
        }
        o.runs = std::thread::Builder::new()
            .name("idn-mixer-markers".into())
            .spawn(write_owed)
            .is_ok();
        let runs = o.runs;
        drop(o);
        if !runs {
            settle(&dir);
        }
    }

    /// At once: why they couldn't be written, if they couldn't.
    pub fn now(self) -> Option<String> {
        let dir = self.0?;
        let turn = EDITS.of(&dir);
        let _turn = turn.lock_ok();
        if still_written(&dir) {
            return Some(idn_library::recording::GROWING.to_owned());
        }
        wavs_from_disk(&dir).err().map(|e| e.to_string())
    }
}

/// The WAVs owed their markers written, each once its recording is quiet (again later where
/// they couldn't be), until none is.
fn write_owed() {
    loop {
        let next = {
            let mut o = OWED.lock_ok();
            let first = o.dirs.iter().min_by_key(|(_, w)| w.due);
            let next = first.map(|(d, w)| (d.clone(), w.due));
            o.runs = next.is_some();
            next
        };
        let Some((dir, due)) = next else { return };
        let wait = due.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            write_one(&dir, true);
        } else {
            // (Looked at again each time: another may be due before it.)
            std::thread::sleep(wait.min(QUIET));
        }
    }
}

/// The WAVs of the recording in `dir` given the markers they are still owed, now: before
/// its folder is moved, renamed or deleted.
pub fn settle(dir: &Path) {
    write_one(dir, false);
}

/// The WAVs of the recording in `dir` given what they are owed. `again`: where they can't
/// be, they are still owed it, to be tried later. (They were tried once, and other editors
/// never saw the markers.) A recording still being made isn't written into: it is looked at
/// again until it has ended, and that is no try.
fn write_one(dir: &Path, again: bool) {
    // (The turn first: one being written now is waited for.)
    let turn = EDITS.of(dir);
    let _turn = turn.lock_ok();
    // (The marker chunks go where the sound ended at the look, and the file is cut after them:
    // what its recorder wrote meanwhile was lost, and what it wrote next lay past them.)
    if still_written(dir) {
        if let Some(owed) = OWED.lock_ok().dirs.get_mut(dir) {
            owed.due = Instant::now() + QUIET;
        }
        return;
    }
    let Some(mut owed) = OWED.lock_ok().dirs.remove(dir) else {
        return;
    };
    let Err(e) = wavs_from_disk(dir) else { return };
    // (A folder gone, or its disk away, is not told; it may be back.)
    if dir.is_dir()
        && let Some(say) = owed.say.take()
    {
        say(e.to_string());
    }
    owed.tries += 1;
    if again && owed.tries < TRIES {
        owed.due = Instant::now() + owed.waits.next();
        // (A change since has its own turn.)
        OWED.lock_ok().dirs.entry(dir.to_owned()).or_insert(owed);
    }
}

/// [`settle`] for every recording: as the desk closes.
pub fn settle_all() {
    let dirs: Vec<PathBuf> = OWED.lock_ok().dirs.keys().cloned().collect();
    for d in dirs {
        settle(&d);
    }
}

/// The markers `markers.json` holds now into the WAVs beside it.
fn wavs_from_disk(dir: &Path) -> io::Result<()> {
    write_wavs(dir, &MarkerList::load(dir, 0)?)
}

/// Changes the markers of the recording in `dir` by `f` (given the list and the
/// recording's length in samples): `markers.json` written whole and synced. `live`: the
/// recording being made, and the sample it is at. With what `f` gave, and a finished
/// recording's WAVs still to be given the change.
pub fn change<T>(
    dir: &Path,
    live: Option<(&Store, u64)>,
    f: impl FnOnce(&mut MarkerList, u64) -> Result<T, String>,
) -> Result<(T, Wavs), String> {
    let turn = EDITS.of(dir);
    let _turn = turn.lock_ok();
    let saving = |e: io::Error| format!("the markers couldn't be saved: {e}");
    if let Some((store, now)) = live.filter(|(s, _)| !s.finished.load(Ordering::Acquire)) {
        // (A copy changed and saved, then put in place: the state never shows a marker
        // the disk doesn't have.)
        let mut l = store.list.lock_ok().clone();
        let out = f(&mut l, now)?;
        l.save(dir).map_err(saving)?;
        *store.list.lock_ok() = l;
        return Ok((out, Wavs(None)));
    }
    let (rate, len) = {
        let s = Session::open(dir).map_err(|e| e.to_string())?;
        (s.rate, s.frames)
    };
    let mut l = MarkerList::load(dir, rate).map_err(|e| e.to_string())?;
    let out = f(&mut l, len)?;
    l.save(dir).map_err(saving)?;
    Ok((out, Wavs(Some(dir.to_owned()))))
}

/// A marker placed in the recording being made: `ago_ms` before sample `now` (at its
/// start at the earliest).
pub fn place(
    store: &Store,
    now: u64,
    f: MarkerFields,
    ago_ms: u64,
    by: Option<String>,
) -> Result<(Marker, Wavs), String> {
    let back = (u128::from(ago_ms) * u128::from(store.rate) + 500) / 1000;
    let at = now.saturating_sub(u64::try_from(back).unwrap_or(u64::MAX));
    change(&store.dir, Some((store, now)), |l, _| l.add(at, f, by))
}

/// A recording's stop, its files finished: its markers into its track WAVs. `cut`: its
/// writer ended at an error, and the WAVs' headers may say less than they hold (a full disk
/// took no last update of them, and up to 2 s that were in the files were not seen): they
/// are put right too.
pub fn finish(store: &Store, cut: bool) -> io::Result<()> {
    let turn = EDITS.of(&store.dir);
    let _turn = turn.lock_ok();
    store.finished.store(true, Ordering::Release);
    let l = store.list.lock_ok().clone();
    // (New files have no marker chunks to take out.)
    if l.markers.is_empty() && !cut {
        return Ok(());
    }
    write_wavs(&store.dir, &l)
}

/// The finished recording in `dir`, whose WAVs couldn't be given its markers as it
/// stopped, is still owed them.
pub(super) fn owe(dir: &Path) {
    Wavs(Some(dir.to_owned())).later(|_| {});
}

/// The markers of the recording in `dir` (none: an empty list; a damaged file too).
pub fn listing(dir: &Path) -> Vec<Marker> {
    MarkerList::load(dir, 0)
        .map(|l| l.markers)
        .unwrap_or_default()
}

/// The markers into each of the recording's track WAVs (and their later parts), in place
/// of those they had. Only the tracks its `session.json` lists (the desk's own files: a
/// folder of other WAVs keeps its markers in `markers.json` alone). Every track tried;
/// the first error said.
pub fn write_wavs(dir: &Path, list: &MarkerList) -> io::Result<()> {
    let folder = RecordingFolder::new(dir);
    let manifest = match folder.manifest() {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut first = None;
    for file in manifest.tracks().filter_map(|t| t.file_anywhere()) {
        let parts: Vec<PathBuf> = folder.parts(file).iter().map(|p| dir.join(p)).collect();
        if let Err(e) = write_track(&parts, list)
            && first.is_none()
        {
            first = Some(idn_common::err::other(format_args!("{file}: {e}")));
        }
    }
    first.map_or(Ok(()), Err)
}

/// One track's markers into its `parts`, in order: each in the part its sample falls in
/// (one at the very end, in the last).
fn write_track(parts: &[PathBuf], list: &MarkerList) -> io::Result<()> {
    let mut start = 0u64;
    for (i, p) in parts.iter().enumerate() {
        let mut f = OpenOptions::new().read(true).write(true).open(p)?;
        let l = layout(&mut f)?;
        let end = start + l.frames();
        let last = i + 1 == parts.len();
        // (None in a file without sound: a data chunk that says 0 is read to the file's
        // end, chunks after it taken for sound.)
        let cues: Vec<WavCue> = list
            .markers
            .iter()
            .filter(|_| l.data_len > 0)
            .filter(|m| {
                m.at_samples >= start && (m.at_samples < end || (last && m.at_samples == end))
            })
            .filter_map(|m| {
                Some(WavCue {
                    id: m.id,
                    at: u32::try_from(m.at_samples - start).ok()?,
                    label: m.name.clone(),
                })
            })
            .collect();
        set_cues(&mut f, &l, &cues)?;
        start = end;
    }
    Ok(())
}

/// A marker as a WAV holds it: a cue point's id, its sample in that file, and its label
/// (the WAV writer's, shared with IDN Voice's exports).
pub use idn_common::wav::WavCue;
use idn_common::wav::cue_chunks;

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// A WAV's chunks as far as its markers go.
struct Layout {
    file_len: u64,
    /// What the RIFF header says the rest of the file is.
    riff: u32,
    /// Where the sound data starts, and what its chunk says it is (bytes).
    data_at: u64,
    said: u32,
    /// The sound data's true length (a file cut off by a crash says less, or 0).
    data_len: u64,
    /// One frame, bytes.
    frame: u64,
    /// Where the `fact` chunk's frame count is, if there is one, and what it says.
    fact: Option<(u64, u32)>,
    /// The chunks after the data that aren't markers, as they are (kept, after ours).
    kept: Vec<u8>,
}

impl Layout {
    /// The end of the sound data (with its pad byte).
    fn end(&self) -> u64 {
        self.data_at + self.data_len + self.data_len % 2
    }

    fn frames(&self) -> u64 {
        self.data_len / self.frame
    }
}

/// Reads `n` bytes at `at`.
fn read_at(f: &mut File, at: u64, n: u64) -> io::Result<Vec<u8>> {
    f.seek(SeekFrom::Start(at))?;
    let mut b = vec![0u8; n as usize];
    f.read_exact(&mut b)?;
    Ok(b)
}

fn put_u32(f: &mut File, at: u64, v: u32) -> io::Result<()> {
    f.seek(SeekFrom::Start(at))?;
    f.write_all(&v.to_le_bytes())
}

/// Whether `c` is a marker chunk of the kind written here (`cue `, `LIST`/`adtl`).
fn is_marker_chunk(f: &mut File, c: &Chunk) -> io::Result<bool> {
    Ok(match &c.id {
        b"cue " => true,
        b"LIST" if c.len >= 4 => read_at(f, c.at, 4)? == b"adtl",
        _ => false,
    })
}

/// The file's layout: its format, its sound data's true length, the chunks after it.
fn layout(f: &mut File) -> io::Result<Layout> {
    let bad = |m: &str| idn_common::err::invalid_data(m.to_owned());
    let file_len = f.metadata()?.len();
    let mut w = WavChunks::open(&mut *f)?.ok_or_else(|| bad("not a WAV file"))?;
    let riff = w.riff();
    let (mut frame, mut fact) = (None, None);
    let data = loop {
        let c = w.chunk()?.ok_or_else(|| bad("no data"))?;
        match &c.id {
            b"data" => break c,
            b"fmt " if c.len <= 1024 => {
                if let Some(f) = WavFmt::of(&w.contents(&c, c.len)?) {
                    frame = Some(u64::from(f.align));
                }
            }
            b"fact" if c.len >= 4 => fact = Some((c.at, u32_at(&w.contents(&c, 4)?, 0))),
            _ => {}
        }
    };
    let frame = frame
        .filter(|&n| n > 0)
        .ok_or_else(|| bad("no format before the data"))?;
    let room = file_len.saturating_sub(data.at);
    let whole = room / frame * frame;
    let said_end = data.end();
    let (data_len, chunks) = match said_data(data.len, room) {
        // A file cut off before its header was first brought up to date: the data runs
        // to the end.
        None => (whole, Vec::new()),
        Some(said) if said_end >= file_len => (said, Vec::new()),
        Some(said) => {
            if let Some(c) = chunks_to(f, said_end, file_len)? {
                (said, c)
            } else if u64::from(riff) + 8 == said_end && marker_chunk_at(f, said_end)? {
                // Markers being written when it was cut off (the RIFF had been brought back
                // to the data's end first): what follows is theirs, not sound.
                (said, Vec::new())
            } else {
                // A recording cut off between two updates of its header: its sound goes on
                // past what the header says, to the end.
                (whole, Vec::new())
            }
        }
    };
    let mut kept = Vec::new();
    for c in chunks {
        if is_marker_chunk(f, &c)? {
            continue;
        }
        // (Whole: from its head to its pad byte, where the file has it.)
        let at = c.at - 8;
        let n = c.end().min(file_len) - at;
        if kept.len() as u64 + n > TAIL_MAX {
            return Err(bad("too much after the sound data"));
        }
        kept.extend(read_at(f, at, n)?);
        // (The last chunk without its pad byte: given one.)
        if n % 2 == 1 {
            kept.push(0);
        }
    }
    Ok(Layout {
        file_len,
        riff,
        data_at: data.at,
        said: data.len,
        data_len,
        frame,
        fact,
        kept,
    })
}

/// `cues` in the file laid out as `l`, in place of its marker chunks (other chunks after
/// the data kept). Nothing written when it has them already. A cut at any moment leaves
/// a file that opens with all its sound: the RIFF size is first brought back to the end
/// of the sound data (its header made true), so what follows is outside the file until
/// it is written and synced and the RIFF size takes it in.
fn set_cues(f: &mut File, l: &Layout, cues: &[WavCue]) -> io::Result<()> {
    let end = l.end();
    let mut tail = cue_chunks(cues);
    tail.extend_from_slice(&l.kept);
    let new_len = end + tail.len() as u64;
    let too_long = || idn_common::err::invalid_input("too many markers for a WAV this long");
    let riff_end = u32::try_from(end - 8).map_err(|_| too_long())?;
    let riff_all = u32::try_from(new_len - 8).map_err(|_| too_long())?;
    let data_len = u32::try_from(l.data_len).map_err(|_| too_long())?;
    let frames = u32::try_from(l.frames()).unwrap_or(u32::MAX);
    let header_true = l.said == data_len && l.fact.is_none_or(|(_, n)| n == frames);
    if header_true
        && l.riff == riff_all
        && l.file_len == new_len
        && read_at(f, end, tail.len() as u64)? == tail
    {
        return Ok(());
    }
    // The file as far as its sound data, its header true.
    put_u32(f, 4, riff_end)?;
    if !header_true {
        put_u32(f, l.data_at - 4, data_len)?;
        if let Some((at, _)) = l.fact {
            put_u32(f, at, frames)?;
        }
    }
    f.sync_data()?;
    // The chunks after it.
    if l.data_len % 2 == 1 {
        f.seek(SeekFrom::Start(l.data_at + l.data_len))?;
        f.write_all(&[0])?;
    }
    f.seek(SeekFrom::Start(end))?;
    f.write_all(&tail)?;
    f.set_len(new_len)?;
    f.sync_data()?;
    // Taken in.
    put_u32(f, 4, riff_all)?;
    f.sync_data()
}

/// The markers in a WAV's own chunks (`cue ` points with their `labl` labels), in the
/// file's order: what another audio editor sees.
pub fn wav_cues(path: &Path) -> io::Result<Vec<WavCue>> {
    let mut f = File::open(path)?;
    let l = layout(&mut f)?;
    let riff_end = (u64::from(l.riff) + 8).min(l.file_len);
    let mut points = Vec::new();
    let mut labels = BTreeMap::new();
    let mut w =
        WavChunks::open(&mut f)?.ok_or_else(|| idn_common::err::invalid_data("not a WAV file"))?;
    while let Some(c) = w.chunk()? {
        if c.at > riff_end {
            break;
        }
        if c.at == l.data_at {
            w.go_on_at(l.end());
            continue;
        }
        let len = u64::from(c.len);
        if c.at + len > riff_end || len > TAIL_MAX {
            break;
        }
        match &c.id {
            b"cue " if len >= 4 => {
                let b = w.contents(&c, c.len)?;
                let n = u32_at(&b, 0) as usize;
                for k in 0..n {
                    let o = 4 + 24 * k;
                    if o + 24 > b.len() {
                        break;
                    }
                    points.push((u32_at(&b, o), u32_at(&b, o + 20)));
                }
            }
            b"LIST" if len >= 4 => {
                let b = w.contents(&c, c.len)?;
                if &b[..4] == b"adtl" {
                    let mut o = 4;
                    while o + 8 <= b.len() {
                        let n = u32_at(&b, o + 4) as usize;
                        let Some(sub) = b.get(o + 8..o + 8 + n) else {
                            break;
                        };
                        if &b[o..o + 4] == b"labl" && n >= 4 {
                            let t = &sub[4..];
                            let t = t.split(|&c| c == 0).next().unwrap_or(t);
                            labels.insert(u32_at(sub, 0), String::from_utf8_lossy(t).into_owned());
                        }
                        o += 8 + n + n % 2;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(points
        .into_iter()
        .map(|(id, at)| WavCue {
            id,
            at,
            label: labels.remove(&id).unwrap_or_default(),
        })
        .collect())
}

#[cfg(test)]
mod tests;
