//! The offline desk's copy of a recording kept on another machine (idn-node.md §N.49): a
//! **mirror** the Node keeps in its state folder while the desk plays it. The small files
//! first (`session.json`, `desk.json`, `markers.json`, `moves.jsonl`, mix versions, edit
//! lists and their histories), then
//! every track in step, [`STEP`] of each in turn by byte ranges, so all tracks reach the
//! same place together; waveform data last. The folder carries the growing mark
//! ([`recording::LOCK`]) while the mirror isn't whole, so the desk follows it
//! (idn-mixer.md §M.36).
//!
//! A recording still being made at its source is mirrored the same way and is never whole
//! while it is: every [`POLL`] its files are asked for again, what each grew by taken, and
//! the small files taken again when their size or time changed (written whole: a
//! temporary file renamed over the old one). Once the source says it is finished, or
//! nothing of it changed there for [`GONE_AFTER`] (its desk stopped), the headers of its
//! tracks and waveform data ([`HEAD`]) are taken again (written last there), the rest
//! caught up and the mark removed. While the mirror goes on, its mark is kept fresh
//! ([`KeepMarked`]) so the desk follows it whatever the source does meanwhile.
//!
//! A track `session.json` names that the source doesn't list is waited for at most
//! [`MISSING_WAIT`] once the others are ready (not at all for a finished recording): the
//! desk then starts without it, and [`Progress::missing`] names it.
//!
//! The files the desk makes in a recording ([`recording::desk_file`]: mix versions, clip
//! edit lists and their histories) are taken from the source once and never replaced
//! here; those stored with the recording on the mirror go back to the library's copy
//! ([`Puts`]), one taken away here is taken out of it, one the source lists no more is
//! dropped here; those the desk keeps on this machine only are in its own state folder,
//! never here. An edit list's lock ([`recording::edit_lock`]) is this machine's own: never
//! taken, never sent. The mirror is built around a [`Source`], the site's library in use
//! ([`LibrarySource`]).

use idn_common::sync::LockOk as _;
use idn_common::wav::{WavChunks, WavFmt};
use idn_library::{self as lib, recording};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

mod library_source;
mod puts;
pub(super) use library_source::LibrarySource;
pub(super) use puts::{From, OURS, Puts, SENT};

/// Bytes of each track (and of each waveform file) taken in turn.
pub(super) const STEP: u64 = 4 << 20;
/// Seconds of sound every track has on the disk before the desk is started on a mirror
/// (or the whole track, when it is shorter).
pub(super) const START_AFTER_S: u64 = 10;
/// How often a recording still being made is asked for its files again.
pub(super) const POLL: Duration = Duration::from_secs(1);
/// How often, at most, the desk's files (mix versions, edit lists) changed on a mirror are
/// sent back to the library.
pub(super) const PUT_EVERY: Duration = Duration::from_secs(10);
/// How often a finished recording is asked for its files again, for the desk's files only
/// (mix versions, edit lists): those stored in the library, or taken out of it, from
/// another machine since.
pub(super) const VERSIONS_EVERY: Duration = Duration::from_secs(5);
/// The bytes at the start of a track or waveform file taken again once the recording is
/// finished: its header, which its desk writes last.
pub(super) const HEAD: u64 = 4096;
/// How often the growing mark is touched while the mirror isn't whole ([`KeepMarked`]):
/// well within the time after which a desk following the mirror takes it for one a
/// stopped desk left (idn-mixer's `GONE_AFTER`, 10 s), so a source that pauses, or a slow
/// network, never ends the following.
const MARK_EVERY: Duration = Duration::from_secs(2);
/// A recording still being made at its source of which nothing changed there for this
/// long (no file grew, none was written: its desk brings its tracks' headers up to date
/// every two seconds, whatever comes) was left by a desk that stopped: taken as finished.
/// As a desk following a recording takes it (idn-mixer's `GONE_AFTER`); sooner than the
/// library says so (its `recording::STALE`).
pub(super) const GONE_AFTER: Duration = Duration::from_secs(10);
/// How long a track `session.json` names that the source doesn't list is waited for once
/// every other track is ready: one its desk never made (or lost) never holds up the
/// desk, and one a moment behind the others still comes before it starts.
pub(super) const MISSING_WAIT: Duration = Duration::from_secs(20);
/// How long one byte range may take from the library.
const READ_WAIT: Duration = Duration::from_secs(30);

/// One file of the recording at its source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Remote {
    /// Its path in the recording (`/` between folders).
    pub file: String,
    pub bytes: u64,
    /// Its modification time (milliseconds), when the source says it.
    pub stamp: Option<u64>,
}

/// Where a mirror takes its recording from.
pub(super) trait Source {
    /// The recording's files now; [`finished`](Self::finished) says from then on whether
    /// it was still being made.
    fn files(&mut self) -> Result<Vec<Remote>, String>;
    /// Up to `len` bytes of `file` from byte `from` on: fewer at its end, none past it.
    fn read(&mut self, file: &str, from: u64, len: u64) -> Result<Vec<u8>, String>;
    /// Whether the recording was finished (no longer being made) when its files were last
    /// listed.
    fn finished(&self) -> bool;
    /// A finished recording's length (seconds), when the source says it.
    fn seconds(&self) -> Option<f64> {
        None
    }
}

/// How a mirror is doing, for the desk's answer (§N.49 `"mirror"`).
#[derive(Default)]
pub(crate) struct Progress {
    /// Bytes here, of `size` (the source's as last listed).
    pub done: AtomicU64,
    pub size: AtomicU64,
    /// The recording is still being made at its source.
    pub following: AtomicBool,
    /// Every file is here as the finished recording has it; the mark is removed.
    pub whole: AtomicBool,
    /// The tracks `session.json` names that the source doesn't list (their files'
    /// names): the desk plays without them.
    pub missing: std::sync::Mutex<Vec<String>>,
}

/// What a file is to the mirror.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// Taken whole, again when it changes.
    Small,
    /// A track's WAV: appended to, in step with the others.
    Track,
    /// Waveform data (`.peaks`): appended to, after the tracks.
    Waveform,
}

/// What `file` is to the mirror; `None`: never taken (an edit list's lock, held by a desk
/// on the source's machine).
fn kind_of(file: &str) -> Option<Kind> {
    if recording::edit_lock(file) {
        return None;
    }
    let lower = file.to_ascii_lowercase();
    Some(if lower.ends_with(".wav") {
        Kind::Track
    } else if lower.ends_with(".peaks") {
        Kind::Waveform
    } else {
        Kind::Small
    })
}

/// A file of the source as the mirror knows it.
struct Have {
    kind: Kind,
    /// The source's bytes and time as last listed.
    there: u64,
    stamp: Option<u64>,
    /// Bytes here (a track's or waveform file's: taken so far).
    here: u64,
    /// A small file: the source's bytes and time it was last taken at.
    taken: Option<(u64, Option<u64>)>,
    /// A desk's file (mix version, edit list) that was here once: never fetched again
    /// (one taken away here, kept on this machine only or deleted, is taken out of the
    /// library's copy, not brought back).
    had: bool,
}

/// A recording mirrored into a folder here from a [`Source`].
pub(super) struct Mirror<S: Source> {
    src: S,
    dir: PathBuf,
    files: BTreeMap<String, Have>,
    progress: Arc<Progress>,
    /// When the source was last listed (none yet: at the next step).
    looked: Option<Instant>,
    /// The tracks `session.json` here names (its files), and its rate.
    named: Vec<String>,
    rate: Option<u64>,
    /// When every track the source lists was first found ready while one named was
    /// missing ([`MISSING_WAIT`] from then).
    others_ready: Option<Instant>,
    /// When anything of the recording last changed at its source, and whether nothing
    /// did for [`GONE_AFTER`] (taken as finished).
    changed: Instant,
    gone: bool,
    /// Desk's files the source listed and lists no more (taken away there), until
    /// [`take_dropped`](Self::take_dropped).
    dropped: Vec<String>,
    /// The desk's files seen in the folder here at any look: one of them the source
    /// lists later is not fetched (it was taken away here).
    seen_here: BTreeSet<String>,
    /// Edit lists' files here that are not the library's to change
    /// ([`keep_only`](Self::keep_only)); none said: every desk's file here is kept.
    busy: Option<BTreeSet<String>>,
    /// The desk's files taken from the source, each with the source's copy it is (its
    /// bytes and time), until [`take_fetched`](Self::take_fetched).
    fetched: Vec<(String, Option<(u64, u64)>)>,
}

impl<S: Source> Mirror<S> {
    /// A mirror of `src` in folder `dir`, its progress told in `progress`. Nothing is
    /// done until [`begin`](Self::begin).
    pub fn new(src: S, dir: &Path, progress: Arc<Progress>) -> Self {
        Mirror {
            src,
            dir: dir.to_owned(),
            files: BTreeMap::new(),
            progress,
            looked: None,
            named: Vec::new(),
            rate: None,
            others_ready: None,
            changed: Instant::now(),
            gone: false,
            dropped: Vec::new(),
            seen_here: BTreeSet::new(),
            busy: None,
            fetched: Vec::new(),
        }
    }

    /// From now an edit list's file here follows the library's copy (taken again when
    /// that changes, or when none is here) unless it is in `busy`: its list open on
    /// this machine, or the file changed here and not yet sent ([`Puts::busy`]). Mix
    /// versions here are kept as before.
    pub fn keep_only(&mut self, busy: BTreeSet<String>) {
        self.busy = Some(busy);
    }

    /// Desk's files that were here before and were taken away here ([`Puts::taken_away`]):
    /// not taken from the source again as if they had never been here. Said before
    /// [`begin`](Self::begin), in a folder an earlier mirror was in.
    pub fn had_here(&mut self, files: impl IntoIterator<Item = String>) {
        self.seen_here.extend(files);
    }

    /// The desk's files taken from the source since this was last asked, each with the
    /// source's copy it is (bytes and time; none: the source gave no time).
    pub fn take_fetched(&mut self) -> Vec<(String, Option<(u64, u64)>)> {
        std::mem::take(&mut self.fetched)
    }

    /// Whether the recording is finished at its source: the source says so, or nothing
    /// of it changed there for [`GONE_AFTER`].
    fn finished(&self) -> bool {
        self.src.finished() || self.gone
    }

    /// The source, for what else is asked of it (the desk's files sent back).
    pub fn source(&self) -> &S {
        &self.src
    }

    /// Whether the mirror is whole: the recording finished at its source, every file
    /// here, the mark removed.
    pub fn whole(&self) -> bool {
        self.progress.whole.load(Ordering::Relaxed)
    }

    /// The desk's files (mix versions, edit lists) the source listed and lists no more
    /// since this was last asked: taken away at the library (kept on another machine
    /// only, or deleted), so no longer the recording's here either ([`Puts::dropped`]).
    pub fn take_dropped(&mut self) -> Vec<String> {
        std::mem::take(&mut self.dropped)
    }

    /// The desk's files (mix versions, edit lists) the source listed at its last look,
    /// and of those the ones taken from it by this mirror.
    pub fn desk_files_listed(&self) -> (Vec<String>, Vec<String>) {
        let of = |taken: bool| {
            self.files
                .iter()
                .filter(|(f, h)| recording::desk_file(f) && (!taken || h.taken.is_some()))
                .map(|(f, _)| f.clone())
                .collect()
        };
        (of(false), of(true))
    }

    /// The folder made and marked, the source listed, its small files taken. What is here
    /// from an earlier mirror is kept: a track goes on from its bytes here (started again
    /// when it is longer here than at the source); a mix version or edit list here is
    /// never replaced by the source's (it is the desk's own on this machine).
    pub fn begin(&mut self) -> Result<(), String> {
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("{}: {e}", self.dir.display()))?;
        self.mark()?;
        self.look()?;
        // (Again, now the source has said whether it is finished and how long it is: a
        // desk started in the first seconds must find the whole length.)
        self.mark()?;
        if self.files.is_empty() {
            return Err("the recording has no files in the library".into());
        }
        self.small()?;
        self.count();
        Ok(())
    }

    /// One step: the source listed again when it is still being made and [`POLL`] has
    /// passed, small files that changed taken again, then one round over the tracks (each
    /// given up to [`STEP`]), or once they are level with the source one over the waveform
    /// data. Level with a finished recording: the headers taken again, the mark removed,
    /// the mirror whole. Whether there is more to take now (false: wait for the source).
    pub fn step(&mut self) -> Result<bool, String> {
        if self.finished() && self.looked.is_none_or(|t| t.elapsed() >= VERSIONS_EVERY) {
            self.desk_files_look()?;
        }
        if self.whole() {
            return Ok(false);
        }
        if !self.finished() && self.looked.is_none_or(|t| t.elapsed() >= POLL) {
            self.look()?;
            self.small()?;
            if self.src.finished() {
                // (It stopped since the last look: its length is known from now.)
                self.mark()?;
            }
        }
        let moved = self.round(Kind::Track)? || self.round(Kind::Waveform)?;
        if !moved && self.finished() {
            if !self.level() {
                // (Bytes listed that couldn't be read: listed again.)
                self.look()?;
                self.count();
                return Ok(false);
            }
            self.heads()?;
            recording::clear_growing(&self.dir)
                .map_err(|e| format!("{}: {e}", self.dir.display()))?;
            self.progress.whole.store(true, Ordering::Relaxed);
        }
        self.count();
        Ok(moved)
    }

    /// The source listed again at the next step, whatever the time: the desk asks about
    /// an edit list ([`recording::ask`]) and must find it here if the library has it.
    pub fn look_now(&mut self) {
        self.looked = None;
    }

    /// Whether the desk can be started on the mirror: every track (as `session.json`
    /// here names them; none named: every WAV) has [`START_AFTER_S`] of sound here, or
    /// all of a finished recording's. A track named that the source doesn't list isn't
    /// waited for when the recording is finished, else for [`MISSING_WAIT`] once the
    /// others are ready ([`Progress::missing`] names it); at least one track is.
    pub fn ready(&mut self) -> bool {
        if self.whole() {
            return true;
        }
        let tracks: Vec<String> = if self.named.is_empty() {
            self.files
                .iter()
                .filter(|(_, h)| h.kind == Kind::Track)
                .map(|(f, _)| f.clone())
                .collect()
        } else {
            self.named.clone()
        };
        let (listed, missing): (Vec<&String>, Vec<&String>) =
            tracks.iter().partition(|t| self.files.contains_key(*t));
        if listed.is_empty() || !listed.iter().all(|t| self.track_ready(t, self.rate)) {
            self.others_ready = None;
            return false;
        }
        if missing.is_empty() || self.finished() {
            return true;
        }
        let since = *self.others_ready.get_or_insert_with(Instant::now);
        since.elapsed() >= MISSING_WAIT
    }

    /// The tracks `session.json` here names, and its rate, read again (after it was
    /// taken).
    fn read_session(&mut self) {
        let manifest = recording::RecordingFolder::new(&self.dir)
            .manifest()
            .unwrap_or_default();
        self.rate = manifest.rate().filter(|r| *r > 0).map(u64::from);
        self.named = manifest
            .tracks()
            .filter_map(|t| t.value()["file"].as_str().map(str::to_owned))
            .collect();
    }

    /// A test's way to have waited [`MISSING_WAIT`] for a missing track already.
    #[cfg(test)]
    pub fn missing_waited(&mut self) {
        self.others_ready = Instant::now().checked_sub(MISSING_WAIT);
    }

    /// A test's way to have seen nothing change at the source for [`GONE_AFTER`].
    #[cfg(test)]
    pub fn went_quiet(&mut self) {
        if let Some(t) = Instant::now().checked_sub(GONE_AFTER) {
            self.changed = t;
        }
    }

    fn track_ready(&self, file: &str, rate: Option<u64>) -> bool {
        let Some(h) = self.files.get(file) else {
            return false;
        };
        if self.finished() && h.here >= h.there {
            return true;
        }
        let mut head = Vec::new();
        let read = std::fs::File::open(self.dir.join(file))
            .and_then(|f| f.take(HEAD).read_to_end(&mut head));
        match (read, wav_layout(&head)) {
            (Ok(_), Some(w)) => enough(h.here, &w, rate.unwrap_or(u64::from(w.rate))),
            _ => false,
        }
    }

    /// Whether every file is here as the source last listed it.
    fn level(&self) -> bool {
        self.files.iter().all(|(f, h)| match h.kind {
            Kind::Small => {
                h.taken.is_some()
                    || (recording::desk_file(f) && (h.had || self.dir.join(f).is_file()))
            }
            _ => h.here >= h.there,
        })
    }

    /// The growing mark written (again).
    /// Of a finished recording, with its whole length: the desk then takes a place past
    /// what is here so far and waits there.
    fn mark(&mut self) -> Result<(), String> {
        match self.src.seconds().filter(|_| self.src.finished()) {
            Some(s) => recording::mark_fetching(&self.dir, s),
            None => recording::mark_growing(&self.dir),
        }
        .map_err(|e| format!("{}: {e}", self.dir.display()))
    }

    /// The source's files listed: new ones noted (a track's or waveform file's bytes here
    /// counted as taken), sizes and times kept, an edit list's lock passed over; a track
    /// longer here than at the source is started again. A recording still being made
    /// there of which nothing changed for [`GONE_AFTER`] is taken as finished.
    fn look(&mut self) -> Result<(), String> {
        let list = self.src.files()?;
        self.looked = Some(Instant::now());
        let mut changed = self.drop_unlisted(&list);
        for r in list {
            // (A plain path inside the folder, whatever the source names.)
            if !lib::safe_name(&r.file) || r.file == recording::LOCK {
                return Err(format!("the library names a file {:?}: not taken", r.file));
            }
            let Some(kind) = kind_of(&r.file) else {
                continue;
            };
            let path = self.dir.join(&r.file);
            let h = self.files.entry(r.file.clone()).or_insert_with(|| {
                let here = match kind {
                    Kind::Small => 0,
                    _ => std::fs::metadata(&path).map_or(0, |m| m.len()),
                };
                changed = true;
                Have {
                    kind,
                    there: 0,
                    stamp: None,
                    here,
                    taken: None,
                    had: false,
                }
            });
            changed |= (h.there, h.stamp) != (r.bytes, r.stamp);
            h.there = r.bytes;
            h.stamp = r.stamp;
            if h.kind != Kind::Small && h.here > h.there {
                let f = std::fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(&path)
                    .and_then(|f| f.set_len(0));
                f.map_err(|e| format!("{}: {e}", path.display()))?;
                h.here = 0;
            }
        }
        if changed || self.src.finished() {
            self.changed = Instant::now();
        } else if self.changed.elapsed() >= GONE_AFTER {
            self.gone = true;
        }
        Ok(())
    }

    /// The desk's files this mirror knows that the source's `list` no longer has:
    /// forgotten and noted as dropped. Whether there was one.
    fn drop_unlisted(&mut self, list: &[Remote]) -> bool {
        let gone: Vec<String> = self
            .files
            .keys()
            .filter(|f| recording::desk_file(f) && !list.iter().any(|r| r.file == **f))
            .cloned()
            .collect();
        for f in &gone {
            self.files.remove(f);
            self.seen_here.remove(f);
        }
        let any = !gone.is_empty();
        self.dropped.extend(gone);
        any
    }

    /// A finished recording's files listed for the desk's files only (mix versions, edit
    /// lists): one the source lists no more is noted as dropped, a new one is taken (when
    /// none of that name was here). Its tracks are as they were when it finished, and are
    /// not looked at.
    fn desk_files_look(&mut self) -> Result<(), String> {
        let list = self.src.files()?;
        self.looked = Some(Instant::now());
        self.drop_unlisted(&list);
        for r in list {
            if !recording::desk_file(&r.file) {
                continue;
            }
            if let Some(h) = self.files.get_mut(&r.file) {
                h.there = r.bytes;
                h.stamp = r.stamp;
            } else {
                self.files.insert(
                    r.file,
                    Have {
                        kind: Kind::Small,
                        there: r.bytes,
                        stamp: r.stamp,
                        here: 0,
                        taken: None,
                        had: false,
                    },
                );
            }
        }
        self.small()
    }

    /// Small files new or changed at the source taken whole (a desk's file here kept).
    fn small(&mut self) -> Result<(), String> {
        // (One just dropped is still here until the caller has dealt with it.)
        let here = recording::desk_files(&self.dir).into_keys();
        self.seen_here
            .extend(here.filter(|f| !self.dropped.contains(f)));
        for (f, h) in &mut self.files {
            if recording::desk_file(f) && (h.taken.is_some() || self.seen_here.contains(f)) {
                h.had = true;
            }
        }
        let due: Vec<(String, u64)> = self
            .files
            .iter()
            .filter(|(f, h)| {
                let follows =
                    recording::edit_file(f) && self.busy.as_ref().is_some_and(|b| !b.contains(*f));
                h.kind == Kind::Small && h.taken != Some((h.there, h.stamp)) && (!h.had || follows)
            })
            .map(|(f, h)| (f.clone(), h.there))
            .collect();
        let manifest = due.iter().any(|(f, _)| f == recording::SESSION);
        for (file, there) in due {
            let mut bytes = Vec::new();
            loop {
                let got = self.src.read(&file, bytes.len() as u64, STEP)?;
                let short = (got.len() as u64) < STEP;
                bytes.extend_from_slice(&got);
                if short || bytes.len() as u64 >= there {
                    break;
                }
            }
            let path = self.dir.join(&file);
            idn_common::fsutil::write_atomic(&path, &bytes)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            if let Some(h) = self.files.get_mut(&file) {
                h.here = bytes.len() as u64;
                h.taken = Some((h.there, h.stamp));
                if recording::desk_file(&file) {
                    // (As long as the source listed it: else it changed meanwhile, and
                    // is taken again at the next look.)
                    let copy = h.stamp.filter(|_| h.here == h.there).map(|t| (h.there, t));
                    self.fetched.push((file, copy));
                }
            }
        }
        if manifest {
            self.read_session();
        }
        Ok(())
    }

    /// One round over the files of `kind` behind the source: each given up to [`STEP`],
    /// in turn. Whether any moved.
    fn round(&mut self, kind: Kind) -> Result<bool, String> {
        let behind: Vec<String> = self
            .files
            .iter()
            .filter(|(_, h)| h.kind == kind && h.here < h.there)
            .map(|(f, _)| f.clone())
            .collect();
        let mut moved = false;
        for file in behind {
            let Some(h) = self.files.get(&file) else {
                continue;
            };
            let (at, want) = (h.here, (h.there - h.here).min(STEP));
            let mut got = self.src.read(&file, at, want)?;
            got.truncate(want as usize);
            if got.is_empty() {
                // (Listed ahead of what can be read yet.)
                continue;
            }
            write_at(&self.dir.join(&file), at, &got)?;
            if let Some(h) = self.files.get_mut(&file) {
                h.here = at + got.len() as u64;
            }
            moved = true;
        }
        Ok(moved)
    }

    /// The first [`HEAD`] bytes of every track and waveform file taken again (written
    /// last by the desk that made them).
    fn heads(&mut self) -> Result<(), String> {
        let files: Vec<(String, u64)> = self
            .files
            .iter()
            .filter(|(_, h)| h.kind != Kind::Small)
            .map(|(f, h)| (f.clone(), HEAD.min(h.there)))
            .collect();
        for (file, n) in files {
            if n == 0 {
                continue;
            }
            let mut got = self.src.read(&file, 0, n)?;
            got.truncate(n as usize);
            write_at(&self.dir.join(&file), 0, &got)?;
        }
        Ok(())
    }

    /// The progress told: bytes here of the source's, whether it is still being made, and
    /// the tracks named that it doesn't list.
    fn count(&self) {
        let (mut done, mut size) = (0, 0);
        for h in self.files.values() {
            size += h.there;
            done += match h.kind {
                Kind::Small => h.taken.map_or(0, |_| h.there),
                _ => h.here.min(h.there),
            };
        }
        self.progress.done.store(done, Ordering::Relaxed);
        self.progress.size.store(size, Ordering::Relaxed);
        self.progress
            .following
            .store(!self.finished(), Ordering::Relaxed);
        let missing: Vec<String> = self
            .named
            .iter()
            .filter(|t| !self.files.contains_key(*t))
            .cloned()
            .collect();
        let mut was = self.progress.missing.lock_ok();
        if *was != missing {
            *was = missing;
        }
    }
}

/// A mirror's growing mark kept fresh on a thread of its own, every [`MARK_EVERY`] (never
/// held up by a slow read from the source), until dropped or the mirror is whole: the
/// desk following the mirror takes it as being made while the mirror goes on, whatever
/// the source does meanwhile. Only touched: never made again once removed.
pub(super) struct KeepMarked {
    done: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl KeepMarked {
    pub fn start(dir: &Path, progress: Arc<Progress>) -> KeepMarked {
        let done = Arc::new(AtomicBool::new(false));
        let (lock, stop) = (dir.join(recording::LOCK), done.clone());
        let thread = std::thread::Builder::new()
            .name("offline-desk-mark".into())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) && !progress.whole.load(Ordering::Relaxed) {
                    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&lock) {
                        let _ = f.set_modified(std::time::SystemTime::now());
                    }
                    let until = Instant::now() + MARK_EVERY;
                    while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
            })
            .ok();
        KeepMarked { done, thread }
    }
}

impl Drop for KeepMarked {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// `bytes` written into the file at `path` from byte `at` on (the file and its folder made
/// when missing).
fn write_at(path: &Path, at: u64, bytes: &[u8]) -> Result<(), String> {
    let r = (|| {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        f.seek(SeekFrom::Start(at))?;
        f.write_all(bytes)
    })();
    r.map_err(|e| format!("{}: {e}", path.display()))
}

/// Where a WAV's sound starts and how it is laid out, from its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct WavLayout {
    /// The byte its sound starts at.
    pub data_at: u64,
    /// Bytes a frame (every channel's sample).
    pub frame: u64,
    pub rate: u32,
}

/// The layout of a WAV whose first bytes are `head`; `None` until its `fmt ` chunk and the
/// start of its `data` chunk are there.
pub(super) fn wav_layout(head: &[u8]) -> Option<WavLayout> {
    let mut w = WavChunks::open(std::io::Cursor::new(head)).ok()??;
    let mut fmt = None;
    while let Some(c) = w.chunk().ok()? {
        match &c.id {
            b"fmt " => fmt = Some(WavFmt::of(&w.contents(&c, c.len.min(16)).ok()?)?),
            b"data" => {
                let f: WavFmt = fmt?;
                let (frame, rate) = (f.frame(), f.rate);
                return (frame > 0 && rate > 0).then_some(WavLayout {
                    data_at: c.at,
                    frame,
                    rate,
                });
            }
            _ => {}
        }
    }
    None
}

/// Whether `here` bytes of a track laid out as `w` hold [`START_AFTER_S`] of sound at
/// `rate`.
pub(super) fn enough(here: u64, w: &WavLayout, rate: u64) -> bool {
    here >= w.data_at + rate * START_AFTER_S * w.frame
}

#[cfg(test)]
mod tests;
