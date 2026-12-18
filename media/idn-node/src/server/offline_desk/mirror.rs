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
use idn_library::{self as lib, recording};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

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
        let session: Value =
            idn_common::fsutil::read_capped(&self.dir.join(recording::SESSION), 1 << 20)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or(Value::Null);
        self.rate = session["rate"].as_u64().filter(|r| *r > 0);
        self.named = session["tracks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["file"].as_str().map(str::to_owned))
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
        let here = desk_files(&self.dir).into_keys();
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
    if head.len() < 12 || &head[..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return None;
    }
    let u16_at = |i: usize| Some(u16::from_le_bytes([*head.get(i)?, *head.get(i + 1)?]));
    let u32_at = |i: usize| {
        Some(u32::from_le_bytes([
            *head.get(i)?,
            *head.get(i + 1)?,
            *head.get(i + 2)?,
            *head.get(i + 3)?,
        ]))
    };
    let (mut at, mut fmt) = (12usize, None);
    while at + 8 <= head.len() {
        let len = u32_at(at + 4)? as usize;
        match &head[at..at + 4] {
            b"fmt " => {
                let channels = u64::from(u16_at(at + 10)?.max(1));
                let rate = u32_at(at + 12)?;
                let bits = u64::from(u16_at(at + 22)?);
                fmt = Some((channels * bits / 8, rate));
            }
            b"data" => {
                let (frame, rate) = fmt?;
                return (frame > 0 && rate > 0).then_some(WavLayout {
                    data_at: at as u64 + 8,
                    frame,
                    rate,
                });
            }
            _ => {}
        }
        at = at.checked_add(8 + len + len % 2)?;
    }
    None
}

/// Whether `here` bytes of a track laid out as `w` hold [`START_AFTER_S`] of sound at
/// `rate`.
pub(super) fn enough(here: u64, w: &WavLayout, rate: u64) -> bool {
    here >= w.data_at + rate * START_AFTER_S * w.frame
}

/// The desk's files stored with the recording on a mirror (its mix versions, edit lists
/// and their histories, made or moved here by its operator), sent back to the library's
/// copy when they change (§N.49): at most every [`PUT_EVERY`], and once more when the desk
/// stops.
pub(super) struct Puts {
    /// Each file's bytes and time when it was last sent (or found here). Kept in
    /// [`SENT`] in the mirror's folder, so a later mirror of the recording knows them.
    sent: BTreeMap<String, (u64, u128)>,
    /// The library's copy each of them was in step with then (its bytes and time there),
    /// where that is known: an edit list's file is sent as made from that copy, and
    /// refused when the library has another meanwhile.
    lib: BTreeMap<String, (u64, u64)>,
    last: Option<Instant>,
}

/// The file in a mirror's folder that keeps which of the desk's files there are as the
/// library has them (each one's bytes and time when it was last sent or taken).
const SENT: &str = ".versions-sent.json";

/// The library's copy a file sent was made from: `None`: not said (sent whatever the
/// library has); `Some(None)`: the library had none; else that copy's bytes and time.
pub type From = Option<Option<(u64, u64)>>;

/// Sends one file to the library: its name, its bytes (`None`: the file was taken away
/// here, and is taken out of the library's copy) and the copy it was made from. The
/// library's copy from then, when it says so.
pub type PutFile<'a> =
    dyn FnMut(&str, Option<&[u8]>, From) -> Result<Option<(u64, u64)>, String> + 'a;

/// What [`Puts::send`] did.
#[derive(Debug, Default, PartialEq)]
pub struct Sent {
    /// Files sent or taken out.
    pub files: usize,
    /// Edit lists changed here that the library has another copy of since: `(name,
    /// kept as)`, each kept here under the second name as a list of its own.
    pub aside: Vec<(String, String)>,
}

impl Puts {
    /// The desk's files in `dir` now count as sent: those taken from the library.
    pub fn new(dir: &Path) -> Puts {
        let p = Puts {
            sent: desk_files(dir),
            lib: BTreeMap::new(),
            last: None,
        };
        p.keep(dir);
        p
    }

    /// As [`new`](Self::new) for a mirror begun again in a folder it was in before:
    /// what an earlier mirror kept is gone on from. `listed`: the desk's files the
    /// library has now, `taken`: those just taken from it. One that was in step with the
    /// library and that the library has no more was taken away there meanwhile, and is
    /// removed here ([`dropped`](Self::dropped)); one made, changed or taken away here
    /// since is sent at the next [`send`](Self::send).
    pub fn resume(dir: &Path, listed: &[String], taken: &[String]) -> Puts {
        // (Each `[bytes, "time"]`, with `[bytes, time]` of the library's copy after
        // them when that is known.)
        let kept: Option<BTreeMap<String, Vec<Value>>> = std::fs::read(dir.join(SENT))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        let Some(kept) = kept else {
            return Puts::new(dir);
        };
        let now = desk_files(dir);
        let mut p = Puts {
            sent: kept
                .iter()
                .filter_map(|(f, v)| {
                    let t = v.get(1)?.as_str()?.parse().ok()?;
                    Some((f.clone(), (v.first()?.as_u64()?, t)))
                })
                .collect(),
            lib: kept
                .iter()
                .filter_map(|(f, v)| Some((f.clone(), (v.get(2)?.as_u64()?, v.get(3)?.as_u64()?))))
                .collect(),
            last: None,
        };
        for f in taken {
            if let Some(st) = now.get(f) {
                p.sent.insert(f.clone(), *st);
            }
        }
        let unlisted: Vec<String> = p
            .sent
            .keys()
            .filter(|f| !listed.contains(f) && now.contains_key(*f))
            .cloned()
            .collect();
        p.dropped(dir, &unlisted);
        p.keep(dir);
        p
    }

    /// The desk's files an earlier mirror in `dir` had in step with the library that are
    /// here no more: taken away here (a list deleted, or kept on this machine only) and
    /// the library not told before that mirror ended. The next [`send`](Self::send)
    /// tells it; until then they are not the library's to give back
    /// ([`Mirror::had_here`]). None when the recording's folder itself is gone.
    pub fn taken_away(dir: &Path) -> Vec<String> {
        if !dir.join(recording::SESSION).is_file() {
            return Vec::new();
        }
        let kept: BTreeMap<String, Vec<Value>> = std::fs::read(dir.join(SENT))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let now = desk_files(dir);
        kept.into_keys().filter(|f| !now.contains_key(f)).collect()
    }

    /// What was sent, written in the folder (when the folder is there).
    fn keep(&self, dir: &Path) {
        if !dir.is_dir() {
            return;
        }
        let v: BTreeMap<&String, Vec<Value>> = self
            .sent
            .iter()
            .map(|(f, (n, t))| {
                let mut v = vec![json!(n), json!(t.to_string())];
                if let Some((b, ms)) = self.lib.get(f) {
                    v.extend([json!(b), json!(ms)]);
                }
                (f, v)
            })
            .collect();
        if let Ok(b) = serde_json::to_vec(&v) {
            let _ = idn_common::fsutil::write_atomic(&dir.join(SENT), &b);
        }
    }

    /// Whether [`PUT_EVERY`] passed since the last [`send`](Self::send).
    pub fn due(&self) -> bool {
        self.last.is_none_or(|t| t.elapsed() >= PUT_EVERY)
    }

    /// The next [`due`](Self::due) is now: a list was opened or let go here (one just
    /// made is in the library at once, for the machines that ask it).
    pub fn hurry(&mut self) {
        self.last = None;
    }

    /// Desk's files the library lists no more (taken away there): each one here as it was
    /// last sent or taken is removed here too, with its `.bak`, and nothing is sent for
    /// it. One changed here since is kept, and goes back to the library as this
    /// machine's at the next [`send`](Self::send).
    pub fn dropped(&mut self, dir: &Path, files: &[String]) {
        if files.is_empty() {
            return;
        }
        let now = desk_files(dir);
        for f in files {
            match (now.get(f), self.sent.get(f)) {
                (Some(here), Some(sent)) if here == sent => {
                    let _ = std::fs::remove_file(dir.join(f));
                    let _ = std::fs::remove_file(dir.join(format!("{f}.bak")));
                    self.sent.remove(f);
                    self.lib.remove(f);
                }
                (None, _) => {
                    self.sent.remove(f);
                    self.lib.remove(f);
                }
                _ => {}
            }
        }
        self.keep(dir);
    }

    /// A desk's file just taken from the library into `dir` (`copy`: the library's copy
    /// it is): in step with it from now, and not sent back.
    pub fn fetched(&mut self, dir: &Path, file: &str, copy: Option<(u64, u64)>) {
        let Some(st) = desk_files(dir).remove(file) else {
            return;
        };
        self.sent.insert(file.to_owned(), st);
        match copy {
            Some(c) => self.lib.insert(file.to_owned(), c),
            None => self.lib.remove(file),
        };
        self.keep(dir);
    }

    /// The edit lists' files in `dir` that are not the library's to change now
    /// ([`Mirror::keep_only`]): those of the lists `open` on this machine, and those
    /// changed (or taken away) here and not yet sent.
    pub fn busy(&self, dir: &Path, open: &[String]) -> BTreeSet<String> {
        let now = desk_files(dir);
        let mut out: BTreeSet<String> = open.iter().flat_map(|n| edit_files(n)).collect();
        out.extend(
            now.keys()
                .chain(self.sent.keys())
                .filter(|f| recording::edit_file(f) && now.get(*f) != self.sent.get(*f))
                .cloned(),
        );
        out
    }

    /// The desk's files in `dir` changed since they were last sent, each sent by `put` (its
    /// file's name and bytes, and for an edit list's the library's copy it was made
    /// from). Nothing is sent of the edit lists in `theirs` (open on another machine: its
    /// alone meanwhile). An edit list changed here that the library has another copy of
    /// since is not sent over that one: once it is closed here (not in `open`) it is
    /// kept under a new name, as a list of its own, and the library's is taken again
    /// under the old. What went; the last error when any didn't (those are tried again
    /// next time).
    pub fn send(
        &mut self,
        dir: &Path,
        open: &[String],
        theirs: &BTreeSet<String>,
        put: &mut PutFile<'_>,
    ) -> Result<Sent, String> {
        self.last = Some(Instant::now());
        let (mut out, mut failed) = (Sent::default(), None);
        let mut apart: BTreeSet<String> = BTreeSet::new();
        let now = desk_files(dir);
        let waits = |f: &str| recording::edit_name(f).is_some_and(|n| theirs.contains(n));
        let since = |e: &str| e.contains(recording::CHANGED_SINCE);
        // One that was here and is gone (kept on this machine only from now, or
        // deleted): out of the library's copy too. Only while the recording's folder
        // itself is here (a mirror being removed takes nothing out of the library).
        if dir.join(recording::SESSION).is_file() {
            let gone: Vec<String> = self
                .sent
                .keys()
                .filter(|f| !now.contains_key(*f) && !waits(f))
                .cloned()
                .collect();
            for file in gone {
                match put(&file, None, self.from(&file)) {
                    Ok(_) => {
                        self.sent.remove(&file);
                        self.lib.remove(&file);
                        out.files += 1;
                    }
                    // (Changed there since: the library's stays, and is taken again.)
                    Err(e) if since(&e) => {
                        self.sent.remove(&file);
                        self.lib.remove(&file);
                    }
                    Err(e) => failed = Some(e),
                }
            }
        }
        for (file, stamp) in now {
            if self.sent.get(&file) == Some(&stamp) || waits(&file) {
                continue;
            }
            let r = std::fs::read(dir.join(&file))
                .map_err(|e| format!("{file}: {e}"))
                .map(|b| fitting(&file, b))
                .and_then(|b| recording::put_ok(&file, b.len() as u64).map(|()| b))
                .and_then(|b| put(&file, Some(&b), self.from(&file)));
            match r {
                Ok(copy) => {
                    match copy {
                        Some(c) => self.lib.insert(file.clone(), c),
                        None => self.lib.remove(&file),
                    };
                    self.sent.insert(file, stamp);
                    out.files += 1;
                }
                Err(e) if since(&e) => {
                    match recording::edit_name(&file) {
                        Some(n) if !open.iter().any(|o| o == n) => {
                            apart.insert(n.to_owned());
                        }
                        _ => {}
                    }
                    failed = Some(e);
                }
                Err(e) => failed = Some(e),
            }
        }
        for name in apart {
            if let Some(as_) = self.aside(dir, &name) {
                out.aside.push((name, as_));
            }
        }
        if out.files > 0 || !out.aside.is_empty() {
            self.keep(dir);
        }
        match failed {
            Some(e) if out.aside.is_empty() => Err(e),
            _ => Ok(out),
        }
    }

    /// The library's copy `file` here was made from, as it is said when it is sent: for
    /// an edit list's file the copy it was last in step with (one never in step: none
    /// there); not said for one whose copy isn't known, and for a mix version.
    fn from(&self, file: &str) -> From {
        if !recording::edit_file(file) {
            return None;
        }
        match (self.sent.contains_key(file), self.lib.get(file)) {
            (_, Some(c)) => Some(Some(*c)),
            (false, None) => Some(None),
            (true, None) => None,
        }
    }

    /// Edit list `name` in `dir` kept under a new name ([`aside_name`]) with its
    /// history, as one made here and not yet sent; nothing of the old name counts as
    /// sent, so the library's list of that name is taken again. The new name; `None`:
    /// no name was free, or the list couldn't be renamed (tried again next time).
    fn aside(&mut self, dir: &Path, name: &str) -> Option<String> {
        let old = edit_files(name);
        let (new, to) = (1..100).map(|i| aside_name(name, i)).find_map(|n| {
            let to = edit_files(&n);
            to.iter().all(|f| !dir.join(f).exists()).then_some((n, to))
        })?;
        for (a, b) in old.iter().zip(&to) {
            match std::fs::rename(dir.join(a), dir.join(b)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return None,
                _ => {}
            }
            let _ = std::fs::remove_file(dir.join(format!("{a}.bak")));
            self.sent.remove(a);
            self.lib.remove(a);
        }
        Some(new)
    }
}

/// The files of edit list `name`: the list and its history.
fn edit_files(name: &str) -> [String; 2] {
    [recording::EDIT_SUFFIX, recording::EDIT_UNDO_SUFFIX]
        .map(|s| format!("{}{name}{s}", recording::EDIT_PREFIX))
}

/// The `i`th name (from 1) for a copy of edit list `name` set aside: `NAME-kept`,
/// `NAME-kept2`, … (the name cut short where that is over a list's longest name).
fn aside_name(name: &str, i: u32) -> String {
    let tail = if i < 2 {
        "-kept".to_owned()
    } else {
        format!("-kept{i}")
    };
    let room = recording::EDIT_NAME_MAX.saturating_sub(tail.len());
    let head: String = name.chars().take(room).collect();
    format!("{head}{tail}")
}

/// A desk's file as it is sent: an edit list's history over what a recording takes
/// ([`recording::PUT_MAX`]) as its newest steps that fit (the whole of it stays here);
/// every other file as it is.
fn fitting(file: &str, bytes: Vec<u8>) -> Vec<u8> {
    if bytes.len() as u64 <= recording::PUT_MAX || !file.ends_with(recording::EDIT_UNDO_SUFFIX) {
        return bytes;
    }
    let text = String::from_utf8_lossy(&bytes);
    recording::edit_history_newest(&text, recording::PUT_MAX as usize).into_bytes()
}

/// The desk's files in `dir` ([`recording::desk_file`]: mix versions, edit lists and their
/// histories; never an edit list's lock), each with its bytes and modification time
/// (nanoseconds).
fn desk_files(dir: &Path) -> BTreeMap<String, (u64, u128)> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let m = e.metadata().ok().filter(|m| m.is_file())?;
            let t = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            recording::desk_file(&name).then_some((name, (m.len(), t)))
        })
        .collect()
}

/// The site's library as a mirror's source: the recording's files as it lists them, and
/// their bytes by byte ranges of its links (one a file, asked for again when it stops
/// answering).
pub(super) struct LibrarySource {
    library: lib::Library,
    /// The recording's library item.
    id: String,
    links: BTreeMap<String, String>,
    finished: bool,
    /// Its length as the library says it (a finished one's).
    seconds: Option<f64>,
}

impl LibrarySource {
    pub fn new(library: lib::Library, id: &str) -> Self {
        LibrarySource {
            library,
            id: id.to_owned(),
            links: BTreeMap::new(),
            finished: false,
            seconds: None,
        }
    }

    /// File `file` (a mix version, an edit list or its history) put into the library's
    /// copy of the recording; `None`: taken out of it. `from`: the library's copy it was
    /// made from ([`From`]). The library's copy from then.
    pub fn put(
        &self,
        file: &str,
        bytes: Option<&[u8]>,
        from: From,
    ) -> Result<Option<(u64, u64)>, String> {
        match (bytes, from) {
            (_, Some(was)) => self
                .library
                .recording_change_from(&self.id, file, bytes, was),
            (Some(b), None) => self.library.recording_put(&self.id, file, b).map(|()| None),
            (None, None) => self
                .library
                .recording_take_out(&self.id, file)
                .map(|()| None),
        }
        .map_err(|e| format!("{file}: {e}"))
    }

    /// The library told which edit lists of the recording are `open` on this machine
    /// (again within [`recording::HOLD_FOR`] while they are). The lists held now: each
    /// one's name, the machine it is open on, and whether that is this one.
    pub fn hold(&self, open: &[String]) -> Result<Vec<(String, String, bool)>, String> {
        self.library
            .recording_hold(&self.id, open)
            .map_err(|e| format!("the edit lists open: {e}"))
    }

    /// The link to `file`: the one kept, or (none, or `fresh`) a new one asked for.
    fn link(&mut self, file: &str, fresh: bool) -> Result<String, String> {
        if !fresh && let Some(u) = self.links.get(file) {
            return Ok(u.clone());
        }
        let u = self
            .library
            .recording_link(&self.id, file)
            .map_err(|e| format!("a link to {file}: {e}"))?;
        self.links.insert(file.to_owned(), u.clone());
        Ok(u)
    }
}

impl Source for LibrarySource {
    fn files(&mut self) -> Result<Vec<Remote>, String> {
        let v = self
            .library
            .recording(&self.id)
            .map_err(|e| format!("the recording's files: {e}"))?;
        self.finished = !v["recording"]["growing"].as_bool().unwrap_or(false);
        self.seconds = v["recording"]["seconds"].as_f64();
        Ok(v["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| {
                Some(Remote {
                    file: f["file"].as_str()?.to_owned(),
                    bytes: f["bytes"].as_u64()?,
                    stamp: f["mtime_ms"].as_u64(),
                })
            })
            .collect())
    }

    fn read(&mut self, file: &str, from: u64, len: u64) -> Result<Vec<u8>, String> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let range = vec![(
            "Range".to_owned(),
            format!("bytes={from}-{}", from + len - 1),
        )];
        // (A link that stopped answering, its machine's Node restarted or the link old:
        // a new one asked for, once.)
        let mut last = String::new();
        for fresh in [false, true] {
            let url = self.link(file, fresh)?;
            match idn_web::httpc::request("GET", &url, &range, None, false, READ_WAIT) {
                Ok((206, body)) => return Ok(body),
                // Nothing there from `from` on (yet).
                Ok((416, _)) => return Ok(Vec::new()),
                Ok((status, _)) => last = format!("{file}: the library answered {status}"),
                Err(e) => last = format!("{file}: {e}"),
            }
        }
        Err(last)
    }

    fn finished(&self) -> bool {
        self.finished
    }

    fn seconds(&self) -> Option<f64> {
        self.seconds
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// What a test's put answers.
    type Got = Result<Option<(u64, u64)>, String>;

    /// [`Puts::send`] with no edit list open anywhere: how many files went.
    fn send(p: &mut Puts, dir: &Path, put: &mut PutFile<'_>) -> Result<usize, String> {
        p.send(dir, &[], &BTreeSet::new(), put).map(|s| s.files)
    }

    /// A recording at a fake source, changed by the test as the mirror runs.
    #[derive(Default)]
    struct Fake {
        files: BTreeMap<String, (Vec<u8>, u64)>,
        finished: bool,
        /// Whether it was finished when last listed (as a library says it).
        listed_finished: bool,
        /// Its length (seconds), said once it is listed finished.
        seconds: f64,
        /// The reads asked for: file, from, length.
        reads: Vec<(String, u64, u64)>,
    }

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Fake>>);

    impl Shared {
        fn put(&self, file: &str, bytes: &[u8], stamp: u64) {
            let mut f = self.0.lock().unwrap();
            f.files.insert(file.to_owned(), (bytes.to_vec(), stamp));
        }
        fn append(&self, file: &str, bytes: &[u8]) {
            let mut f = self.0.lock().unwrap();
            f.files.get_mut(file).unwrap().0.extend_from_slice(bytes);
        }
        fn bytes(&self, file: &str) -> Vec<u8> {
            self.0.lock().unwrap().files[file].0.clone()
        }
        fn finish(&self) {
            self.0.lock().unwrap().finished = true;
        }
        fn reads(&self) -> Vec<(String, u64, u64)> {
            std::mem::take(&mut self.0.lock().unwrap().reads)
        }
    }

    impl Source for Shared {
        fn files(&mut self) -> Result<Vec<Remote>, String> {
            let mut f = self.0.lock().unwrap();
            f.listed_finished = f.finished;
            Ok(f.files
                .iter()
                .map(|(n, (b, s))| Remote {
                    file: n.clone(),
                    bytes: b.len() as u64,
                    stamp: Some(*s),
                })
                .collect())
        }
        fn read(&mut self, file: &str, from: u64, len: u64) -> Result<Vec<u8>, String> {
            let mut f = self.0.lock().unwrap();
            f.reads.push((file.to_owned(), from, len));
            let b = &f.files.get(file).ok_or("no such file")?.0;
            let from = (from as usize).min(b.len());
            let to = (from + len as usize).min(b.len());
            Ok(b[from..to].to_vec())
        }
        #[allow(clippy::misnamed_getters)]
        fn finished(&self) -> bool {
            self.0.lock().unwrap().listed_finished
        }
        fn seconds(&self) -> Option<f64> {
            let f = self.0.lock().unwrap();
            f.listed_finished.then_some(f.seconds)
        }
    }

    /// Bytes that differ from place to place (a copy put together wrong shows).
    fn noise(n: usize, seed: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u32).wrapping_mul(2_654_435_761).to_le_bytes()[1] ^ seed)
            .collect()
    }

    /// A mono float WAV of `frames` frames at 48 kHz, its header saying `said` frames.
    fn wav(frames: usize, said: u64, seed: u8) -> Vec<u8> {
        let mut b = idn_common::wav::header(idn_common::pcm::Pcm::F32, 1, 48_000, said * 4);
        b.extend_from_slice(&noise(frames * 4, seed));
        b
    }

    fn session(files: &[&str]) -> Vec<u8> {
        let tracks: Vec<Value> = files
            .iter()
            .enumerate()
            .map(|(i, f)| serde_json::json!({"channel": i + 1, "name": f, "input": i + 1, "file": f}))
            .collect();
        serde_json::json!({"rate": 48_000, "tracks": tracks})
            .to_string()
            .into_bytes()
    }

    fn mirror(dir: &Path, src: &Shared) -> Mirror<Shared> {
        Mirror::new(src.clone(), dir, Arc::new(Progress::default()))
    }

    /// Steps until nothing more is there to take now.
    fn settle(m: &mut Mirror<Shared>) {
        for _ in 0..1000 {
            if !m.step().unwrap() {
                return;
            }
        }
        panic!("the mirror never settled");
    }

    #[test]
    fn small_files_first_then_the_tracks_in_step_then_the_waveform_data() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-step");
        let src = Shared::default();
        let (a, b) = (noise(9 << 20, 1), noise(5 << 20, 2));
        src.put("01 Vox.wav", &a, 1);
        src.put("02 Keys.wav", &b, 1);
        src.put("01 Vox.peaks", &noise(1000, 3), 1);
        src.put(
            recording::SESSION,
            &session(&["01 Vox.wav", "02 Keys.wav"]),
            1,
        );
        src.put(recording::MARKERS, b"{\"markers\": []}", 1);
        src.finish();
        let dir = d.join("Sunday");
        let mut m = mirror(&dir, &src);
        src.0.lock().unwrap().seconds = 49.0;
        m.begin().unwrap();
        assert!(recording::growing(&dir), "marked while not whole");
        // The whole length is in the mark from the start (a desk started now waits at a
        // place past what is here).
        assert_eq!(recording::whole_seconds(&dir), Some(49.0));
        settle(&mut m);
        let reads = src.reads();
        let order: Vec<(&str, u64, u64)> = reads
            .iter()
            .map(|(f, at, n)| (f.as_str(), *at, *n))
            .collect();
        let step = STEP;
        // The small files first, then 4 MB of each track in turn, then the waveform data,
        // then the headers once more.
        assert!(
            order[..2].iter().all(|(f, _, _)| f.ends_with(".json")),
            "{order:?}"
        );
        assert_eq!(
            &order[2..7],
            &[
                ("01 Vox.wav", 0, step),
                ("02 Keys.wav", 0, step),
                ("01 Vox.wav", step, step),
                ("02 Keys.wav", step, (5 << 20) - step),
                ("01 Vox.wav", 2 * step, (9 << 20) - 2 * step),
            ]
        );
        assert_eq!(order[7], ("01 Vox.peaks", 0, 1000));
        assert!(
            order[8..].iter().all(|(_, at, n)| *at == 0 && *n <= HEAD),
            "{order:?}"
        );
        assert_eq!(std::fs::read(dir.join("01 Vox.wav")).unwrap(), a);
        assert_eq!(std::fs::read(dir.join("02 Keys.wav")).unwrap(), b);
        assert!(m.whole() && !recording::growing(&dir) && !dir.join(recording::LOCK).exists());
        let p = &m.progress;
        assert_eq!(
            p.done.load(Ordering::Relaxed),
            p.size.load(Ordering::Relaxed)
        );
        assert!(!p.following.load(Ordering::Relaxed));
        // Whole: nothing more is asked for.
        assert!(!m.step().unwrap());
        assert!(src.reads().is_empty());
    }

    #[test]
    fn a_mirror_goes_on_from_what_is_here_and_starts_a_longer_track_again() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-resume");
        let src = Shared::default();
        let (a, b) = (noise(6 << 20, 4), noise(1 << 20, 5));
        src.put("01 Vox.wav", &a, 1);
        src.put("02 Keys.wav", &b, 1);
        src.put(
            recording::SESSION,
            &session(&["01 Vox.wav", "02 Keys.wav"]),
            1,
        );
        src.put("mix.follow.jsonl", b"theirs", 1);
        src.finish();
        let dir = d.join("Sunday");
        std::fs::create_dir_all(&dir).unwrap();
        // An earlier mirror's: half of one track, the other longer than the source's, and
        // a mix version of this machine's own.
        std::fs::write(dir.join("01 Vox.wav"), &a[..3 << 20]).unwrap();
        std::fs::write(dir.join("02 Keys.wav"), noise(2 << 20, 9)).unwrap();
        std::fs::write(dir.join("mix.follow.jsonl"), b"ours").unwrap();
        let mut m = mirror(&dir, &src);
        m.begin().unwrap();
        settle(&mut m);
        let reads = src.reads();
        let vox: Vec<u64> = reads
            .iter()
            .filter(|(f, _, n)| f == "01 Vox.wav" && *n > HEAD)
            .map(|(_, at, _)| *at)
            .collect();
        assert_eq!(vox, [3 << 20], "goes on from what is here");
        assert!(
            reads
                .iter()
                .any(|r| *r == ("02 Keys.wav".to_owned(), 0, 1 << 20))
        );
        assert!(!reads.iter().any(|(f, _, _)| f.starts_with("mix.")));
        assert_eq!(std::fs::read(dir.join("01 Vox.wav")).unwrap(), a);
        assert_eq!(std::fs::read(dir.join("02 Keys.wav")).unwrap(), b);
        assert_eq!(
            std::fs::read(dir.join("mix.follow.jsonl")).unwrap(),
            b"ours"
        );
        assert!(m.whole());
    }

    #[test]
    fn the_desk_starts_once_every_track_has_ten_seconds() {
        // The threshold from a header: 10 s of 48 kHz mono float after it.
        let h = idn_common::wav::header(idn_common::pcm::Pcm::F32, 1, 48_000, 0);
        let w = wav_layout(&h).unwrap();
        assert_eq!((w.data_at, w.frame, w.rate), (h.len() as u64, 4, 48_000));
        let ten = w.data_at + 48_000 * 10 * 4;
        assert!(enough(ten, &w, 48_000) && !enough(ten - 1, &w, 48_000));
        let stereo24 = idn_common::wav::header(idn_common::pcm::Pcm::I24, 2, 44_100, 0);
        assert_eq!(wav_layout(&stereo24).unwrap().frame, 6);
        // Not a WAV, or its header not all here yet.
        assert!(wav_layout(b"RIFF").is_none() && wav_layout(&h[..20]).is_none());
        assert!(wav_layout(b"OggS\0\0\0\0\0\0\0\0\0\0\0\0").is_none());

        // A recording being made: started once both tracks have 10 s; a finished one whose
        // track is shorter, once it is all here.
        let d = idn_common::testing::TempDir::new("idn-node-mirror-ready");
        let src = Shared::default();
        src.put("01 Vox.wav", &wav(48_000 * 12, 0, 1), 1);
        src.put("02 Keys.wav", &wav(48_000 * 6, 0, 2), 1);
        src.put(
            recording::SESSION,
            &session(&["01 Vox.wav", "02 Keys.wav"]),
            1,
        );
        let dir = d.join("Live");
        let mut m = mirror(&dir, &src);
        m.begin().unwrap();
        assert!(!m.ready());
        settle(&mut m);
        assert!(!m.ready(), "one track has 6 s");
        src.append("02 Keys.wav", &noise(48_000 * 4 * 4, 3));
        m.look_now();
        settle(&mut m);
        assert!(m.ready());
        assert!(m.progress.following.load(Ordering::Relaxed) && !m.whole());

        let src = Shared::default();
        src.put("01 Vox.wav", &wav(48_000 * 2, 48_000 * 2, 1), 1);
        src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
        src.finish();
        let mut m = mirror(&d.join("Short"), &src);
        m.begin().unwrap();
        assert!(!m.ready());
        m.step().unwrap();
        assert!(m.ready());
    }

    /// A track `session.json` names that the source doesn't list: once every other track
    /// is ready, waited for [`MISSING_WAIT`] at most (said missing meanwhile); one that
    /// comes is a track as any; a finished recording's isn't waited for at all.
    #[test]
    fn a_track_the_source_does_not_have_is_waited_for_a_while_only() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-missing");
        let src = Shared::default();
        src.put("01 Vox.wav", &wav(48_000 * 12, 0, 1), 1);
        src.put(
            recording::SESSION,
            &session(&["01 Vox.wav", "02 Bass.wav"]),
            1,
        );
        let mut m = mirror(&d.join("Live"), &src);
        m.begin().unwrap();
        settle(&mut m);
        assert!(!m.ready(), "waited for a while");
        assert_eq!(*m.progress.missing.lock().unwrap(), ["02 Bass.wav"]);
        m.missing_waited();
        assert!(m.ready());
        // It comes after all: its first seconds waited for as any track's.
        src.put("02 Bass.wav", &wav(48_000 * 2, 0, 2), 1);
        m.look_now();
        settle(&mut m);
        assert!(m.progress.missing.lock().unwrap().is_empty());
        assert!(!m.ready());

        let src = Shared::default();
        src.put("01 Vox.wav", &wav(48_000 * 2, 48_000 * 2, 1), 1);
        src.put(
            recording::SESSION,
            &session(&["01 Vox.wav", "02 Bass.wav"]),
            1,
        );
        src.finish();
        let mut m = mirror(&d.join("Done"), &src);
        m.begin().unwrap();
        m.step().unwrap();
        assert!(!m.whole() && m.ready(), "finished: not waited for");
        assert_eq!(*m.progress.missing.lock().unwrap(), ["02 Bass.wav"]);
        settle(&mut m);
        assert!(m.whole());
    }

    /// A recording being made at its source of which nothing changes there for
    /// [`GONE_AFTER`] (its desk stopped, the library not saying so yet): taken as finished,
    /// the mirror made whole and its mark removed.
    #[test]
    fn a_source_whose_desk_stopped_is_taken_as_finished() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-gone");
        let src = Shared::default();
        src.put("01 Vox.wav", &wav(48_000 * 12, 0, 1), 1);
        src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
        let dir = d.join("Live");
        let mut m = mirror(&dir, &src);
        m.begin().unwrap();
        settle(&mut m);
        // Listed again, unchanged, soon after: still being made.
        m.look_now();
        settle(&mut m);
        assert!(!m.whole() && m.progress.following.load(Ordering::Relaxed));
        m.went_quiet();
        m.look_now();
        settle(&mut m);
        assert!(m.whole() && !recording::growing(&dir));
        assert!(!m.progress.following.load(Ordering::Relaxed));
        assert_eq!(
            std::fs::read(dir.join("01 Vox.wav")).unwrap(),
            src.bytes("01 Vox.wav")
        );
    }

    /// The mark is kept fresh while the mirror goes on, never made again once removed.
    #[test]
    fn the_mark_is_kept_fresh_until_the_mirror_is_whole() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-mark");
        let dir = d.join("Live");
        std::fs::create_dir_all(&dir).unwrap();
        recording::mark_growing(&dir).unwrap();
        let lock = dir.join(recording::LOCK);
        let old = std::time::SystemTime::now() - Duration::from_secs(120);
        let age = || {
            std::fs::File::options()
                .write(true)
                .open(&lock)
                .unwrap()
                .set_modified(old)
                .unwrap();
        };
        age();
        let progress = Arc::new(Progress::default());
        let keep = KeepMarked::start(&dir, progress.clone());
        let fresh = || {
            std::fs::metadata(&lock)
                .and_then(|m| m.modified())
                .is_ok_and(|t| t > old + Duration::from_secs(60))
        };
        let end = Instant::now() + Duration::from_secs(10);
        while !fresh() {
            assert!(Instant::now() < end, "the mark was not touched");
            std::thread::sleep(Duration::from_millis(20));
        }
        recording::clear_growing(&dir).unwrap();
        std::thread::sleep(MARK_EVERY + Duration::from_millis(200));
        assert!(!lock.exists(), "never made again");
        progress.whole.store(true, Ordering::Relaxed);
        drop(keep);
    }

    #[test]
    fn a_recording_being_made_is_followed_and_its_headers_taken_again_at_the_end() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-follow");
        let src = Shared::default();
        // Being made: its header doesn't say its length yet.
        src.put("01 Vox.wav", &wav(48_000, 0, 1), 1);
        src.put("01 Vox.peaks", &noise(100, 2), 1);
        src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
        src.put(recording::MARKERS, b"{\"markers\": [1]}", 1);
        let dir = d.join("Live");
        let mut m = mirror(&dir, &src);
        m.begin().unwrap();
        settle(&mut m);
        assert_eq!(
            std::fs::read(dir.join("01 Vox.wav")).unwrap(),
            src.bytes("01 Vox.wav")
        );
        assert!(m.progress.following.load(Ordering::Relaxed));
        // Grown, and its markers changed (the same size, a new time); listed again only
        // when looked at.
        src.append("01 Vox.wav", &noise(48_000 * 4, 4));
        src.append("01 Vox.peaks", &noise(50, 5));
        src.put(recording::MARKERS, b"{\"markers\": [2]}", 2);
        src.reads();
        m.look_now();
        settle(&mut m);
        let reads = src.reads();
        let vox: Vec<(u64, u64)> = reads
            .iter()
            .filter(|(f, _, _)| f == "01 Vox.wav")
            .map(|(_, at, n)| (*at, *n))
            .collect();
        let before = wav(48_000, 0, 1).len() as u64;
        assert_eq!(vox, [(before, 48_000 * 4)], "only what it grew by");
        assert_eq!(
            std::fs::read(dir.join(recording::MARKERS)).unwrap(),
            b"{\"markers\": [2]}"
        );
        assert!(recording::growing(&dir) && !m.whole());
        // Not looked at again before its time: nothing asked for.
        assert!(!m.step().unwrap());
        // Finished: its header now says its length; taken again, the mark removed.
        let mut last = src.bytes("01 Vox.wav");
        let frames = (last.len() - wav(0, 0, 0).len()) as u64 / 4;
        let head = idn_common::wav::header(idn_common::pcm::Pcm::F32, 1, 48_000, frames * 4);
        last[..head.len()].copy_from_slice(&head);
        last.extend_from_slice(&noise(400, 6));
        src.put("01 Vox.wav", &last, 3);
        src.finish();
        m.look_now();
        settle(&mut m);
        assert_eq!(std::fs::read(dir.join("01 Vox.wav")).unwrap(), last);
        assert_eq!(
            std::fs::read(dir.join("01 Vox.peaks")).unwrap(),
            src.bytes("01 Vox.peaks")
        );
        assert!(m.whole() && !recording::growing(&dir));
        assert!(!m.progress.following.load(Ordering::Relaxed));
        // No temporary file left from the small files replaced.
        let left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    /// A whole mirror goes on looking for the mix versions another machine stored in the
    /// library or took out of it.
    #[test]
    fn a_whole_mirror_follows_the_librarys_versions() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-versions");
        let src = Shared::default();
        src.put("01 Vox.wav", &wav(480, 480, 1), 1);
        src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
        src.put("mix.radio.jsonl", b"theirs", 1);
        src.finish();
        let dir = d.join("Sunday");
        let mut m = mirror(&dir, &src);
        m.begin().unwrap();
        settle(&mut m);
        assert!(m.whole());
        let mut puts = Puts::new(&dir);
        assert_eq!(
            std::fs::read(dir.join("mix.radio.jsonl")).unwrap(),
            b"theirs"
        );
        // Taken out of the library from another machine: gone here at the next look,
        // and nothing is sent for it.
        src.0.lock().unwrap().files.remove("mix.radio.jsonl");
        m.look_now();
        m.step().unwrap();
        let dropped = m.take_dropped();
        assert_eq!(dropped, ["mix.radio.jsonl"]);
        puts.dropped(&dir, &dropped);
        assert!(!dir.join("mix.radio.jsonl").exists());
        let mut none = |f: &str, _: Option<&[u8]>, _: From| -> Got { Err(f.to_owned()) };
        assert_eq!(send(&mut puts, &dir, &mut none).unwrap(), 0);
        // Stored in the library again later, and another one new: both taken.
        src.put("mix.radio.jsonl", b"theirs, again", 2);
        src.put("mix.podcast.jsonl", b"new", 2);
        m.look_now();
        m.step().unwrap();
        assert!(m.take_dropped().is_empty());
        assert_eq!(
            std::fs::read(dir.join("mix.radio.jsonl")).unwrap(),
            b"theirs, again"
        );
        assert_eq!(
            std::fs::read(dir.join("mix.podcast.jsonl")).unwrap(),
            b"new"
        );
        // One taken away here is not brought back while the library still has it.
        std::fs::remove_file(dir.join("mix.podcast.jsonl")).unwrap();
        m.look_now();
        m.step().unwrap();
        assert!(!dir.join("mix.podcast.jsonl").exists());
        assert!(m.whole());
        // The mirror begun again later: a version the library dropped meanwhile is
        // removed, one made here meanwhile is kept and sent, one changed here is kept.
        let mut any = |_: &str, _: Option<&[u8]>, _: From| -> Got { Ok(None) };
        send(&mut puts, &dir, &mut any).unwrap();
        drop(m);
        src.0.lock().unwrap().files.remove("mix.radio.jsonl");
        std::fs::write(dir.join("mix.mine.jsonl"), b"made here").unwrap();
        let mut m = mirror(&dir, &src);
        m.begin().unwrap();
        let (listed, taken) = m.desk_files_listed();
        assert_eq!(listed, ["mix.podcast.jsonl"]);
        let mut puts = Puts::resume(&dir, &listed, &taken);
        assert!(!dir.join("mix.radio.jsonl").exists());
        assert!(dir.join("mix.mine.jsonl").is_file());
        let mut sent: Vec<String> = Vec::new();
        let mut note = |f: &str, b: Option<&[u8]>, _: From| -> Got {
            sent.push(format!("{f} {}", b.is_some()));
            Ok(None)
        };
        send(&mut puts, &dir, &mut note).unwrap();
        assert_eq!(sent, ["mix.mine.jsonl true"]);
    }

    #[test]
    fn mix_versions_changed_here_are_sent_back() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-puts");
        let dir = d.join("Sunday");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mix.taken.jsonl"), b"from the library").unwrap();
        let mut puts = Puts::new(&dir);
        assert!(puts.due());
        let mut got: Vec<(String, Vec<u8>)> = Vec::new();
        let mut put = |f: &str, b: Option<&[u8]>, _: From| -> Got {
            got.push((f.to_owned(), b.unwrap_or(b"(taken out)").to_vec()));
            Ok(None)
        };
        // Those taken from the library are not sent back as they are.
        assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 0);
        assert!(!puts.due());
        // A new version and a changed one are; other files never.
        std::fs::write(dir.join("mix.follow.jsonl"), b"{\"at\": 0}\n").unwrap();
        std::fs::write(dir.join("mix.taken.jsonl"), b"changed here").unwrap();
        std::fs::write(dir.join("mix.follow.jsonl.bak"), b"old").unwrap();
        std::fs::write(dir.join("moves.jsonl"), b"moves").unwrap();
        assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 2);
        // Sent once: not again until it changes.
        assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 0);
        let mut names: Vec<&str> = got.iter().map(|(f, _)| f.as_str()).collect();
        names.sort();
        assert_eq!(names, ["mix.follow.jsonl", "mix.taken.jsonl"]);
        assert!(got.contains(&("mix.taken.jsonl".to_owned(), b"changed here".to_vec())));
        // One the library refused is tried again.
        std::fs::write(dir.join("mix.follow.jsonl"), b"{\"at\": 0}\n{\"at\": 1}\n").unwrap();
        let mut refuse = |_: &str, _: Option<&[u8]>, _: From| -> Got { Err("away".into()) };
        assert_eq!(send(&mut puts, &dir, &mut refuse).unwrap_err(), "away");
        let mut n = 0;
        let mut count = |_: &str, _: Option<&[u8]>, _: From| -> Got {
            n += 1;
            Ok(None)
        };
        assert_eq!(send(&mut puts, &dir, &mut count).unwrap(), 1);
        assert_eq!(n, 1);
        // One taken away here (kept on this machine only now, or deleted) is taken out
        // of the library's copy, once; never when the recording's folder itself is gone.
        std::fs::remove_file(dir.join("mix.taken.jsonl")).unwrap();
        let mut out: Vec<(String, bool)> = Vec::new();
        let mut note = |f: &str, b: Option<&[u8]>, _: From| -> Got {
            out.push((f.to_owned(), b.is_none()));
            Ok(None)
        };
        assert_eq!(
            send(&mut puts, &dir, &mut note).unwrap(),
            0,
            "no manifest here"
        );
        std::fs::write(dir.join(recording::SESSION), b"{}").unwrap();
        assert_eq!(send(&mut puts, &dir, &mut note).unwrap(), 1);
        assert_eq!(send(&mut puts, &dir, &mut note).unwrap(), 0);
        assert_eq!(out, [("mix.taken.jsonl".to_owned(), true)]);
        // One the library lists no more is removed here as it was last sent, and nothing
        // is sent for it; one changed here since is kept and sent again.
        let mut count = |_: &str, _: Option<&[u8]>, _: From| -> Got { Ok(None) };
        std::fs::write(dir.join("mix.kept.jsonl"), b"sent").unwrap();
        assert_eq!(send(&mut puts, &dir, &mut count).unwrap(), 1);
        std::fs::write(dir.join("mix.follow.jsonl.bak"), b"old").unwrap();
        std::fs::write(dir.join("mix.kept.jsonl"), b"changed since, longer").unwrap();
        puts.dropped(
            &dir,
            &["mix.follow.jsonl".to_owned(), "mix.kept.jsonl".to_owned()],
        );
        assert!(!dir.join("mix.follow.jsonl").exists());
        assert!(!dir.join("mix.follow.jsonl.bak").exists());
        assert!(dir.join("mix.kept.jsonl").is_file());
        let mut back: Vec<(String, bool)> = Vec::new();
        let mut note = |f: &str, b: Option<&[u8]>, _: From| -> Got {
            back.push((f.to_owned(), b.is_none()));
            Ok(None)
        };
        assert_eq!(send(&mut puts, &dir, &mut note).unwrap(), 1);
        assert_eq!(back, [("mix.kept.jsonl".to_owned(), false)]);
    }

    /// An edit list stored in the library travels as a mix version does: taken with its
    /// history, kept here once here, dropped here when the library has it no more. Its
    /// lock is never taken.
    #[test]
    fn edit_lists_and_their_histories_are_taken_but_never_a_lock() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-edits");
        let src = Shared::default();
        src.put("01 Vox.wav", &wav(480, 480, 1), 1);
        src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
        src.put("edit.cut.json", b"{\"edit\": \"cut\"}", 1);
        src.put("edit.cut.undo.jsonl", b"{\"rev\": 1}\n", 1);
        // (A source that lists one: a desk there has the list open.)
        src.put("edit.cut.lock", b"", 1);
        src.finish();
        let dir = d.join("Sunday");
        let mut m = mirror(&dir, &src);
        m.begin().unwrap();
        settle(&mut m);
        assert!(m.whole());
        assert_eq!(
            std::fs::read(dir.join("edit.cut.json")).unwrap(),
            b"{\"edit\": \"cut\"}"
        );
        assert_eq!(
            std::fs::read(dir.join("edit.cut.undo.jsonl")).unwrap(),
            b"{\"rev\": 1}\n"
        );
        assert!(!dir.join("edit.cut.lock").exists());
        assert!(!src.reads().iter().any(|(f, _, _)| f.ends_with(".lock")));
        let (listed, taken) = m.desk_files_listed();
        assert_eq!(listed, ["edit.cut.json", "edit.cut.undo.jsonl"]);
        assert_eq!(taken, listed);
        let p = &m.progress;
        assert_eq!(
            p.done.load(Ordering::Relaxed),
            p.size.load(Ordering::Relaxed)
        );
        let mut puts = Puts::resume(&dir, &listed, &taken);
        // Changed at the library from another machine: the one here is kept.
        src.put("edit.cut.json", b"{\"edit\": \"cut\", \"theirs\": true}", 2);
        m.look_now();
        m.step().unwrap();
        assert_eq!(
            std::fs::read(dir.join("edit.cut.json")).unwrap(),
            b"{\"edit\": \"cut\"}"
        );
        // A new one stored there is taken.
        src.put("edit.radio.json", b"{\"edit\": \"radio\"}", 2);
        m.look_now();
        m.step().unwrap();
        assert!(dir.join("edit.radio.json").is_file());
        // Taken out of the library with its history: gone here too, nothing sent for it.
        // The lock of the desk here is left alone.
        std::fs::write(dir.join("edit.cut.lock"), b"").unwrap();
        {
            let mut f = src.0.lock().unwrap();
            f.files.remove("edit.cut.json");
            f.files.remove("edit.cut.undo.jsonl");
        }
        m.look_now();
        m.step().unwrap();
        let dropped = m.take_dropped();
        assert_eq!(dropped, ["edit.cut.json", "edit.cut.undo.jsonl"]);
        puts.dropped(&dir, &dropped);
        assert!(!dir.join("edit.cut.json").exists());
        assert!(!dir.join("edit.cut.undo.jsonl").exists());
        assert!(dir.join("edit.cut.lock").is_file());
        let mut sent: Vec<String> = Vec::new();
        let mut note = |f: &str, b: Option<&[u8]>, _: From| -> Got {
            sent.push(format!("{f} {}", b.is_some()));
            Ok(None)
        };
        send(&mut puts, &dir, &mut note).unwrap();
        assert!(!sent.iter().any(|s| s.starts_with("edit.cut")), "{sent:?}");
        assert!(m.whole());
    }

    /// An edit list's history over what a recording takes goes as its newest steps; a
    /// mix version, or a history that fits, as it is.
    #[test]
    fn a_history_too_long_is_sent_as_its_newest_steps() {
        use idn_mixer::record::edit::history::{Delta, History, Step};
        let d = idn_common::testing::TempDir::new("idn-node-mirror-edit-long");
        let mut h = History::new(100);
        let long = "x".repeat(1 << 20);
        for i in 0..20 {
            h.push(Step::new(
                &format!("{i} {long}"),
                1,
                Delta::default(),
                Vec::new(),
            ));
        }
        h.save(d.path(), "cut").unwrap();
        let file = "edit.cut.undo.jsonl";
        let bytes = std::fs::read(d.path().join(file)).unwrap();
        assert!(bytes.len() as u64 > recording::PUT_MAX);
        let sent = fitting(file, bytes.clone());
        assert!(recording::put_ok(file, sent.len() as u64).is_ok());
        let got = History::parse(&String::from_utf8(sent).unwrap(), 100).json();
        let steps = got["steps"].as_array().unwrap();
        assert!((10..20).contains(&steps.len()), "{} steps", steps.len());
        assert!(
            steps.last().unwrap()["description"]
                .as_str()
                .unwrap()
                .starts_with("19 ")
        );
        assert_eq!(got["position"], steps.len());
        // Another file of that size is not touched (and is refused as before).
        assert_eq!(fitting("mix.big.jsonl", bytes.clone()).len(), bytes.len());
        assert_eq!(fitting(file, b"short".to_vec()), b"short");
    }

    /// An edit list made or changed on the mirror, and its history, go back to the
    /// library; one deleted here is taken out there; a lock never goes.
    #[test]
    fn edit_lists_made_changed_or_deleted_here_go_back() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-edit-puts");
        let dir = d.join("Sunday");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(recording::SESSION), b"{}").unwrap();
        std::fs::write(dir.join("edit.taken.json"), b"from the library").unwrap();
        std::fs::write(dir.join("edit.taken.undo.jsonl"), b"its history").unwrap();
        let mut puts = Puts::new(&dir);
        let mut got: Vec<(String, Option<Vec<u8>>)> = Vec::new();
        let mut put = |f: &str, b: Option<&[u8]>, _: From| -> Got {
            got.push((f.to_owned(), b.map(<[u8]>::to_vec)));
            Ok(None)
        };
        assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 0);
        // Made here, open on the desk here (its lock beside it): the list and its history
        // sent, the lock not.
        std::fs::write(dir.join("edit.mine.json"), b"{\"rev\": 1}").unwrap();
        std::fs::write(dir.join("edit.mine.undo.jsonl"), b"step 1\n").unwrap();
        std::fs::write(dir.join("edit.mine.lock"), b"").unwrap();
        assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 2);
        assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 0);
        // Changed here: sent again.
        std::fs::write(dir.join("edit.mine.json"), b"{\"rev\": 22}").unwrap();
        std::fs::write(dir.join("edit.mine.undo.jsonl"), b"step 1\nstep 2\n").unwrap();
        assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 2);
        // Deleted here with its history: taken out of the library's copy, once.
        std::fs::remove_file(dir.join("edit.taken.json")).unwrap();
        std::fs::remove_file(dir.join("edit.taken.undo.jsonl")).unwrap();
        assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 2);
        assert_eq!(send(&mut puts, &dir, &mut put).unwrap(), 0);
        let mut names: Vec<String> = got
            .iter()
            .map(|(f, b)| format!("{f} {}", b.is_some()))
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "edit.mine.json true",
                "edit.mine.json true",
                "edit.mine.undo.jsonl true",
                "edit.mine.undo.jsonl true",
                "edit.taken.json false",
                "edit.taken.undo.jsonl false",
            ]
        );
        assert!(got.contains(&("edit.mine.json".to_owned(), Some(b"{\"rev\": 22}".to_vec()))));
        assert!(!got.iter().any(|(f, _)| f.ends_with(".lock")));
    }

    #[test]
    fn what_a_file_is_to_the_mirror() {
        assert_eq!(kind_of("01 Vox.wav"), Some(Kind::Track));
        assert_eq!(kind_of("02 Keys part 2.WAV"), Some(Kind::Track));
        assert_eq!(kind_of("01 Vox.peaks"), Some(Kind::Waveform));
        for small in [
            "session.json",
            "desk.json",
            "markers.json",
            "moves.jsonl",
            "mix.a.jsonl",
            "edit.a.json",
            "edit.a.undo.jsonl",
        ] {
            assert_eq!(kind_of(small), Some(Kind::Small), "{small}");
        }
        // An edit list's lock is its machine's own: never taken.
        assert_eq!(kind_of("edit.a.lock"), None);
    }
    /// The library as a test's put sees it: a file put as made from another copy than
    /// the one it has is refused, as the library refuses it; the copy it has from then.
    fn library_put(src: &Shared, f: &str, b: Option<&[u8]>, from: From, at: u64) -> Got {
        let mut l = src.0.lock().unwrap();
        let has = l.files.get(f).map(|(b, t)| (b.len() as u64, *t));
        if from.is_some_and(|was| was != has) {
            return Err(format!("{f}: {}", recording::CHANGED_SINCE));
        }
        match b {
            Some(b) => {
                l.files.insert(f.to_owned(), (b.to_vec(), at));
                Ok(Some((b.len() as u64, at)))
            }
            None => {
                l.files.remove(f);
                Ok(None)
            }
        }
    }

    /// One pass as the Node makes it: a step, what the library dropped and what was
    /// taken from it noted, then the lists that may follow the library said.
    fn pass(m: &mut Mirror<Shared>, puts: &mut Puts, dir: &Path, open: &[String]) {
        m.look_now();
        m.step().unwrap();
        puts.dropped(dir, &m.take_dropped());
        for (f, copy) in m.take_fetched() {
            puts.fetched(dir, &f, copy);
        }
        m.keep_only(puts.busy(dir, open));
    }

    /// An edit list here follows the library's copy while nothing of it is this
    /// machine's own: not open here, not changed here. One open here is left alone;
    /// one open on another machine is not sent.
    #[test]
    fn an_edit_list_follows_the_library_unless_it_is_in_use_here() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-edit-follow");
        let src = Shared::default();
        src.put("01 Vox.wav", &wav(480, 480, 1), 1);
        src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
        src.put("edit.cut.json", b"one", 1);
        src.finish();
        let dir = d.join("Sunday");
        let mut m = mirror(&dir, &src);
        m.begin().unwrap();
        settle(&mut m);
        let (listed, taken) = m.desk_files_listed();
        let mut puts = Puts::resume(&dir, &listed, &taken);
        let none: [String; 0] = [];
        let cut = ["cut".to_owned()];
        pass(&mut m, &mut puts, &dir, &none);
        let mut sent: Vec<String> = Vec::new();
        let mut put = |f: &str, b: Option<&[u8]>, from: From| -> Got {
            sent.push(f.to_owned());
            library_put(&src, f, b, from, 50)
        };
        // Changed at the library from another machine: taken, and not sent back.
        src.put("edit.cut.json", b"two, theirs", 2);
        pass(&mut m, &mut puts, &dir, &none);
        pass(&mut m, &mut puts, &dir, &none);
        assert_eq!(
            std::fs::read(dir.join("edit.cut.json")).unwrap(),
            b"two, theirs"
        );
        let all = BTreeSet::new();
        assert_eq!(
            puts.send(&dir, &none, &all, &mut put).unwrap(),
            Sent::default()
        );
        // Open here: the library's change is not taken while it is.
        pass(&mut m, &mut puts, &dir, &cut);
        src.put("edit.cut.json", b"three, theirs", 3);
        pass(&mut m, &mut puts, &dir, &cut);
        assert_eq!(
            std::fs::read(dir.join("edit.cut.json")).unwrap(),
            b"two, theirs"
        );
        // Closed again, nothing changed here: taken.
        pass(&mut m, &mut puts, &dir, &none);
        pass(&mut m, &mut puts, &dir, &none);
        assert_eq!(
            std::fs::read(dir.join("edit.cut.json")).unwrap(),
            b"three, theirs"
        );
        // Changed here while it is open on another machine: not sent, until it is let
        // go there.
        std::fs::write(dir.join("edit.cut.json"), b"four, changed here").unwrap();
        let theirs: BTreeSet<String> = cut.iter().cloned().collect();
        assert_eq!(puts.send(&dir, &none, &theirs, &mut put).unwrap().files, 0);
        assert_eq!(src.bytes("edit.cut.json"), b"three, theirs");
        assert_eq!(puts.send(&dir, &none, &all, &mut put).unwrap().files, 1);
        assert_eq!(src.bytes("edit.cut.json"), b"four, changed here");
        // The copy sent is in step: not taken back, not sent again; what was sent and
        // the library's copy are known to a later mirror in this folder.
        pass(&mut m, &mut puts, &dir, &none);
        pass(&mut m, &mut puts, &dir, &none);
        assert_eq!(puts.send(&dir, &none, &all, &mut put).unwrap().files, 0);
        let later = Puts::resume(&dir, &["edit.cut.json".to_owned()], &[]);
        assert_eq!(later.from("edit.cut.json"), Some(Some((18, 50))));
        assert_eq!(later.from("edit.new.json"), Some(None));
        assert_eq!(later.from("mix.radio.jsonl"), None);
        assert_eq!(sent, ["edit.cut.json"]);
    }

    /// An edit list deleted here just before the mirror ended, the library not yet told:
    /// the next mirror in the folder doesn't take it back from the library, and tells
    /// the library, which drops it.
    #[test]
    fn a_list_deleted_just_before_the_mirror_ended_stays_deleted() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-edit-deleted");
        let src = Shared::default();
        src.put("01 Vox.wav", &wav(480, 480, 1), 1);
        src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
        src.put("edit.cut.json", b"one", 1);
        src.put("edit.keep.json", b"kept", 1);
        src.finish();
        let dir = d.join("Sunday");
        let none: [String; 0] = [];
        {
            let mut m = mirror(&dir, &src);
            m.begin().unwrap();
            settle(&mut m);
            let (listed, taken) = m.desk_files_listed();
            let mut puts = Puts::resume(&dir, &listed, &taken);
            pass(&mut m, &mut puts, &dir, &none);
        }
        // Deleted by the desk; the Node ends before its next send.
        std::fs::remove_file(dir.join("edit.cut.json")).unwrap();
        assert_eq!(Puts::taken_away(&dir), ["edit.cut.json"]);
        let mut m = mirror(&dir, &src);
        m.had_here(Puts::taken_away(&dir));
        m.begin().unwrap();
        settle(&mut m);
        assert!(!dir.join("edit.cut.json").exists());
        let (listed, taken) = m.desk_files_listed();
        let mut puts = Puts::resume(&dir, &listed, &taken);
        pass(&mut m, &mut puts, &dir, &none);
        assert!(!dir.join("edit.cut.json").exists());
        let mut put =
            |f: &str, b: Option<&[u8]>, from: From| -> Got { library_put(&src, f, b, from, 70) };
        let all = BTreeSet::new();
        assert_eq!(puts.send(&dir, &none, &all, &mut put).unwrap().files, 1);
        assert!(!src.0.lock().unwrap().files.contains_key("edit.cut.json"));
        // Told: nothing more to say, and the other list untouched.
        pass(&mut m, &mut puts, &dir, &none);
        assert!(Puts::taken_away(&dir).is_empty());
        assert!(!dir.join("edit.cut.json").exists());
        assert_eq!(std::fs::read(dir.join("edit.keep.json")).unwrap(), b"kept");
        assert_eq!(src.bytes("edit.keep.json"), b"kept");
    }

    /// An edit list changed here and in the library both: this machine's is not written
    /// over the library's, and not lost. It is kept under a new name once closed here,
    /// the library's taken under the old.
    #[test]
    fn an_edit_list_changed_here_and_there_is_kept_twice() {
        let d = idn_common::testing::TempDir::new("idn-node-mirror-edit-twice");
        let src = Shared::default();
        src.put("01 Vox.wav", &wav(480, 480, 1), 1);
        src.put(recording::SESSION, &session(&["01 Vox.wav"]), 1);
        src.put("edit.cut.json", b"one", 1);
        src.put("edit.cut.undo.jsonl", b"{\"rev\": 1}\n", 1);
        src.finish();
        let dir = d.join("Sunday");
        let mut m = mirror(&dir, &src);
        m.begin().unwrap();
        settle(&mut m);
        let (listed, taken) = m.desk_files_listed();
        let mut puts = Puts::resume(&dir, &listed, &taken);
        let none: [String; 0] = [];
        let cut = ["cut".to_owned()];
        let all = BTreeSet::new();
        pass(&mut m, &mut puts, &dir, &cut);
        let mut put =
            |f: &str, b: Option<&[u8]>, from: From| -> Got { library_put(&src, f, b, from, 60) };
        // Changed here (the list open, the library not reached) and at the library.
        std::fs::write(dir.join("edit.cut.json"), b"mine, changed here").unwrap();
        src.put("edit.cut.json", b"theirs", 2);
        pass(&mut m, &mut puts, &dir, &cut);
        // Still open here: refused, nothing renamed under the desk.
        let e = puts.send(&dir, &cut, &all, &mut put).unwrap_err();
        assert!(e.contains(recording::CHANGED_SINCE), "{e}");
        assert_eq!(src.bytes("edit.cut.json"), b"theirs");
        assert!(dir.join("edit.cut.json").is_file());
        // Closed: kept as a list of its own with its history, and sent as one.
        pass(&mut m, &mut puts, &dir, &none);
        let sent = puts.send(&dir, &none, &all, &mut put).unwrap();
        assert_eq!(sent.aside, [("cut".to_owned(), "cut-kept".to_owned())]);
        assert_eq!(
            std::fs::read(dir.join("edit.cut-kept.json")).unwrap(),
            b"mine, changed here"
        );
        assert!(dir.join("edit.cut-kept.undo.jsonl").is_file());
        assert!(!dir.join("edit.cut.json").exists());
        assert_eq!(src.bytes("edit.cut.json"), b"theirs", "never taken out");
        pass(&mut m, &mut puts, &dir, &none);
        pass(&mut m, &mut puts, &dir, &none);
        assert_eq!(std::fs::read(dir.join("edit.cut.json")).unwrap(), b"theirs");
        assert_eq!(puts.send(&dir, &none, &all, &mut put).unwrap().files, 2);
        assert_eq!(src.bytes("edit.cut-kept.json"), b"mine, changed here");
        assert_eq!(src.bytes("edit.cut.json"), b"theirs");
        assert_eq!(
            puts.send(&dir, &none, &all, &mut put).unwrap(),
            Sent::default()
        );
        // The names for a copy kept: the next free one, never over a list's longest.
        assert_eq!(aside_name("cut", 2), "cut-kept2");
        assert_eq!(aside_name(&"a".repeat(40), 1).len(), 40);
        // One taken away here that the library changed since stays in the library.
        std::fs::remove_file(dir.join("edit.cut.json")).unwrap();
        src.put("edit.cut.json", b"theirs, again", 3);
        puts.send(&dir, &none, &all, &mut put).unwrap();
        assert_eq!(src.bytes("edit.cut.json"), b"theirs, again");
        pass(&mut m, &mut puts, &dir, &none);
        pass(&mut m, &mut puts, &dir, &none);
        assert_eq!(
            std::fs::read(dir.join("edit.cut.json")).unwrap(),
            b"theirs, again"
        );
    }
}
