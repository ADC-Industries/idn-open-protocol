//! A restore from a copy ([`crate::backup`]): the files of one job of one machine brought
//! back from the remote into a folder here.
//!
//! - **What is brought back** ([`state_at`]): the copy as it is now (`current`), or as it
//!   was at the end of a past day. For a past day, a file replaced or deleted since is
//!   taken from the `removed` folder of the first run after that day that holds it, and a
//!   file that came into the copy only later is left out.
//! - **How** ([`Mode`]): merged into what is here (a file missing here is fetched; one
//!   that is here with other content is kept, and the copy's comes in beside it under
//!   another name; one here whose name differs from the copy's only in its letters' case
//!   is the same file, where the place takes the two for one), or in place of what is here
//!   (what the copy doesn't have, or has otherwise, is first put aside by the caller: a
//!   library's trash; then the copy's files are put in their places).
//! - Before anything is changed, [`look`] says what a restore would do ([`Preview`]):
//!   what is here, what would be fetched, what differs. The program in front asks the
//!   person with it.
//!
//! A library's copy also carries what it keeps per item beside its index (transcripts,
//! thumbnails, preview copies, facts, in `.library`): fetched last, for the items that
//! came back ([`Host::side_files`]).
//!
//! Nothing is changed in the remote. A file is fetched under a temporary name and renamed
//! when whole. What the job leaves out ([`crate::own::Filter`]) is neither fetched nor
//! put aside. A restore stopped mid-way leaves whole files only, and can be run again. A
//! destination that goes away meanwhile is waited for ([`Patience`]), then the restore
//! ends, saying so, instead of failing each file left.

use crate::own::Filter;
use idn_rclone::path::{self, join, under};
use idn_rclone::place::{
    Entry, Place, Trouble, folder_on_its_way, on_its_way, replaced_by, stopped as cut, trouble,
    wait_unless_stopped, write_whole,
};
use idn_rclone::walk::{Found, modified_of, walk};

mod library;
pub use library::{LibraryHost, library_skips};

/// What a file's name ends in while it is fetched: an ending a library never takes for
/// an item, and a backup never copies.
pub(crate) const FETCHING: &str = ".part";
use crate::backup::READABLE_INDEX;
use crate::own::Limiter;
use crate::{Location, Storage};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// How what is brought back meets what is here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The copy's files added to what is here; nothing here is removed or changed.
    Merge,
    /// The copy takes the place of what is here; what it replaces is put aside first.
    Replace,
}

impl Mode {
    /// `merge` or `replace`.
    pub fn name(self) -> &'static str {
        match self {
            Mode::Merge => "merge",
            Mode::Replace => "replace",
        }
    }

    /// The mode named `s` ([`Mode::name`]).
    pub fn from_name(s: &str) -> Option<Mode> {
        match s {
            "merge" => Some(Mode::Merge),
            "replace" => Some(Mode::Replace),
            _ => None,
        }
    }
}

/// A file to bring back: where it is in the remote, and what the remote says of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Version {
    /// Its path in the remote, from the copy's folder (`current/a.txt`,
    /// `removed/2030-01-02/030405/a.txt`).
    pub at: String,
    pub size: u64,
    /// Its time there ([`Entry::modified`]).
    pub modified: u64,
}

/// How many seconds this machine's clock is ahead of the world's (behind: negative), to
/// the minute: a run's stamp and a day asked for are by this clock, file times by the
/// world's.
fn local_ahead() -> i64 {
    let t = idn_open_protocol::localtime::now();
    let world = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let day = format!("{:04}-{:02}-{:02}", t.year, t.month, t.day);
    let Some(days) = crate::backup::days_since_1970(&day) else {
        return 0;
    };
    let here = days as i64 * 86_400
        + i64::from(t.hour) * 3600
        + i64::from(t.minute) * 60
        + i64::from(t.second);
    // (To the minute; never more than a day.)
    (((here - world) as f64 / 60.0).round() as i64 * 60).clamp(-86_400, 86_400)
}

/// The day `YYYY-MM-DD` a `removed` run's stamp (`YYYY-MM-DD/HHMMSS[-n]`) begins with.
fn day_of(stamp: &str) -> &str {
    stamp.split('/').next().unwrap_or(stamp)
}

/// The path a file of the copy is to have: one in a folder left between two names (a
/// rename only in letter case, cut short) is in the folder that one was on its way to.
fn settled(path: &str) -> std::borrow::Cow<'_, str> {
    match folder_on_its_way(path).and_then(|d| Some((d, replaced_by(d)?))) {
        Some((dir, name)) => format!("{name}{}", &path[dir.len()..]).into(),
        None => path.into(),
    }
}

/// `e` of the copy's `current` among `out` at its [`settled`] path; a file already in the
/// folder under its name stays the one taken.
fn put_settled(out: &mut BTreeMap<String, Version>, e: &Entry) {
    let v = Version {
        at: join("current", &e.path),
        size: e.size,
        modified: e.modified,
    };
    match settled(&e.path) {
        std::borrow::Cow::Owned(path) => {
            out.entry(path).or_insert(v);
        }
        std::borrow::Cow::Borrowed(path) => {
            out.insert(path.to_owned(), v);
        }
    }
}

/// The files of a copy as they were at the end of the day `as_of` (`YYYY-MM-DD`; `None`:
/// as they are now), by their path in the job's folder.
///
/// `current`: the files of the copy's `current`. `removed`: those of its `removed`, by
/// their path there (`DAY/TIME/path`). For a past day:
/// - a file some run after that day moved away is as the first such run left it, unless
///   that one too only came into the copy after that day (`times`: the remote keeps each
///   file's own time, and this one's is later): made and deleted since, it was no file
///   of the copy then;
/// - else it is the one in `current`, unless it only came there after that day (its time
///   in the remote is later: a folder keeps a file's own time, a store the time it was
///   sent), which was no file of the copy then.
///
/// The day ends by this machine's clock, as the stamps are written (`ahead`: how many
/// seconds its clock is ahead of the world's, [`local_ahead`]). The library's index
/// ([`READABLE_INDEX`]) is written again before each run, so its time says nothing of
/// when its content held: it is always as the first later run left it.
pub(crate) fn state_at(
    current: Vec<Entry>,
    removed: Vec<Entry>,
    as_of: Option<&str>,
    times: bool,
    ahead: i64,
) -> BTreeMap<String, Version> {
    let mut out: BTreeMap<String, Version> = BTreeMap::new();
    let Some(day) = as_of else {
        for e in current {
            put_settled(&mut out, &e);
        }
        return out;
    };
    // The first run after the day that holds each path: (its stamp, the file).
    let mut first: BTreeMap<String, (String, Entry)> = BTreeMap::new();
    for e in removed {
        let mut parts = e.path.splitn(3, '/');
        let (Some(d), Some(t), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if crate::backup::days_since_1970(d).is_none() || d <= day {
            continue;
        }
        let stamp = format!("{d}/{t}");
        let earlier = first.get(path).is_none_or(|(s, _)| stamp < *s);
        if earlier {
            first.insert(path.to_owned(), (stamp, e.clone()));
        }
    }
    // (The end of the day here, in the world's seconds.)
    let mut end = crate::backup::days_since_1970(day)
        .map(|d| ((d as i64 + 1) * 86_400 - ahead).max(0) as u64);
    // In a store a file's time is when it was sent. What a run of the next day sent before
    // the day's first run that moved files away was in the copy "as of the day": that is
    // the copy as it was before that run, which is what the day stands for ([`days`]).
    // Without this, a copy made and changed within one day was, as of the day before,
    // only the files moved away.
    if !times
        && let Some(end) = end.as_mut()
        && let Some(run) = next_days_first_run(&first, *end, ahead)
    {
        *end = run;
    }
    for e in current {
        if first.contains_key(settled(&e.path).as_ref()) {
            continue;
        }
        if end.is_some_and(|end| e.modified >= end) {
            continue;
        }
        put_settled(&mut out, &e);
    }
    for (path, (stamp, e)) in first {
        debug_assert_eq!(day_of(&stamp).len(), 10);
        if times && path != READABLE_INDEX && end.is_some_and(|end| e.modified >= end) {
            continue;
        }
        out.insert(
            path,
            Version {
                at: join("removed", &e.path),
                size: e.size,
                modified: e.modified,
            },
        );
    }
    out
}

/// When the first run that moved files away on the day after the one ending at `end` began,
/// in the world's seconds (`first`: such runs' stamps `YYYY-MM-DD/HHMMSS[-n]`, by this
/// machine's clock, `ahead` of the world's); `None`: no run that day.
fn next_days_first_run(
    first: &BTreeMap<String, (String, Entry)>,
    end: u64,
    ahead: i64,
) -> Option<u64> {
    first
        .values()
        .filter_map(|(stamp, _)| {
            let (d, t) = stamp.split_once('/')?;
            let day = crate::backup::days_since_1970(d)? as i64;
            let t = t
                .get(..6)
                .filter(|t| t.bytes().all(|b| b.is_ascii_digit()))?;
            let n = |i: usize| t[i..i + 2].parse::<i64>().unwrap_or(0);
            let at = day * 86_400 + n(0) * 3600 + n(2) * 60 + n(4) - ahead;
            u64::try_from(at).ok()
        })
        .filter(|at| (end..end + 86_400).contains(at))
        .min()
}

/// A file here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Here {
    size: u64,
    modified: u64,
}

/// Every file under `dir` that `filter` doesn't leave out, by its path; links and special
/// files skipped, half-fetched files ([`FETCHING`]), and those whose names no copy can
/// hold (never taken for files the copy lacks).
fn here(dir: &Path, filter: &Filter) -> io::Result<BTreeMap<String, Here>> {
    let mut out = BTreeMap::new();
    let walked = walk(dir, &|d| !filter.excludes_folder(d), &mut |f| {
        if let Found::File(e) = f
            && !e.path.ends_with(FETCHING)
            && !filter.excludes(&e.path)
        {
            out.insert(
                e.path,
                Here {
                    size: e.size,
                    modified: e.modified,
                },
            );
        }
        Ok(())
    });
    match walked {
        // (The folder isn't there yet.)
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(out),
        other => other.map(|()| out),
    }
}

/// Whether the file here is the one in the copy, as far as sizes and times tell: of its
/// size, and of its time where the remote keeps a file's own (`exact`), else no newer
/// than when the remote got it.
fn same(h: &Here, v: &Version, exact: bool) -> bool {
    h.size == v.size
        && if exact {
            h.modified.abs_diff(v.modified) <= 1
        } else {
            h.modified <= v.modified
        }
}

/// Whether the file here was changed after the day asked for (`day_end`: that day's end,
/// in the world's seconds), `v` being the day's version of it that a later run moved away.
/// Where the remote keeps no file's own time, the size and this are all that tell the two
/// apart: taken for the same, a file changed since without a change of size stayed at its
/// newer content after a restore as of the day. A file here whose time is the version's
/// own in the remote is the one a restore fetched.
fn changed_since(h: &Here, v: &Version, day_end: Option<u64>) -> bool {
    v.at.starts_with("removed/")
        && h.modified.abs_diff(v.modified) > 1
        && day_end.is_some_and(|end| h.modified >= end)
}

/// A copy as the files here are told apart from its own ([`Compared::same`]).
struct Compared<'a> {
    place: &'a dyn Place,
    /// The copy's folder in the place.
    base: &'a str,
    /// The end of the day asked for ([`changed_since`]).
    day_end: Option<u64>,
    stopped: &'a dyn Fn() -> bool,
}

impl Compared<'_> {
    /// Whether the file `h` at `at` here is the copy's `v`. Where the place keeps no file's
    /// own time, two files of one size are told apart by the SHA-256 noted with the copy's
    /// ([`Place::kept_sha256`]), the file here read for it; without one, as far as [`same`]
    /// and [`changed_since`] tell. An error: the place didn't answer, or stopped.
    fn same(&self, at: &Path, h: &Here, v: &Version) -> io::Result<bool> {
        if h.size != v.size {
            return Ok(false);
        }
        if self.place.keeps_times() {
            return Ok(same(h, v, true));
        }
        if (self.stopped)() {
            return Err(cut());
        }
        let noted = noted(self.place, &join(self.base, &v.at), self.stopped)?;
        self.same_as_noted(at, h, v, noted)
    }

    /// [`Compared::same`] for two files of one size in a place that keeps no file's own
    /// time, `noted` being the SHA-256 it has of the copy's.
    fn same_as_noted(
        &self,
        at: &Path,
        h: &Here,
        v: &Version,
        noted: Option<String>,
    ) -> io::Result<bool> {
        if let Some(noted) = noted {
            match sha256_here(at, self.stopped) {
                Ok(sum) => return Ok(sum == noted),
                Err(e) if trouble(&e) == Trouble::Stopped => return Err(e),
                // (It can't be read now: as without one.)
                Err(_) => {}
            }
        }
        Ok(same(h, v, false) && !changed_since(h, v, self.day_end))
    }

    /// [`Compared::same`] of many files at once, by where the copy's is ([`Version::at`]),
    /// for a place that keeps no file's own time: `pairs`, each a file here (its path in
    /// `target`) of the copy's size. The place is asked about [`ASKED_AT_ONCE`] of them at
    /// a time (a request each: one after the other took very long for a large copy); the files here
    /// are read one after the other meanwhile, as one disk does best.
    fn same_of(
        &self,
        target: &Path,
        pairs: &[(&str, Here, &Version)],
    ) -> io::Result<HashMap<String, bool>> {
        let (place, base) = (self.place, self.base);
        let mut out = HashMap::new();
        several(
            ASKED_AT_ONCE,
            pairs.len(),
            self.stopped,
            &|n, stopped| noted(place, &join(base, &pairs[n].2.at), stopped),
            &mut |n, noted| {
                let (path, h, v) = &pairs[n];
                let same = self.same_as_noted(&under(target, path), h, v, noted)?;
                out.insert(v.at.clone(), same);
                Ok(())
            },
        )?;
        Ok(out)
    }
}

/// How many files a place is asked about at once ([`Compared::same_of`]).
const ASKED_AT_ONCE: usize = 16;

/// [`Place::kept_sha256`], asked again when the place didn't answer: one of many questions
/// lost doesn't end a restore.
fn noted(place: &dyn Place, path: &str, stopped: &dyn Fn() -> bool) -> io::Result<Option<String>> {
    const AGAIN: Duration = Duration::from_secs(1);
    let mut tries = 1;
    loop {
        match place.kept_sha256(path) {
            Err(e) if trouble(&e) == Trouble::NotReached && tries < FETCH_TRIES => {
                tries += 1;
                if !pause(AGAIN, stopped) {
                    return Err(cut());
                }
            }
            other => return other,
        }
    }
}

/// What [`several`] runs for each: given its number and what to ask whether to give up.
type One<'a, T> = dyn Fn(usize, &dyn Fn() -> bool) -> io::Result<T> + Sync + 'a;

/// `one` done for each number below `count`, up to `most` at once on threads of their own
/// (it is given what to ask whether to give up); `each` is given what came of each, on this
/// thread, in the order they end. The first error, of either, ends it all, as does
/// `stopped()`.
fn several<T: Send>(
    most: usize,
    count: usize,
    stopped: &dyn Fn() -> bool,
    one: &One<'_, T>,
    each: &mut dyn FnMut(usize, T) -> io::Result<()>,
) -> io::Result<()> {
    const LOOK_EVERY: Duration = Duration::from_millis(100);
    let next = &AtomicUsize::new(0);
    let halt = &AtomicBool::new(false);
    std::thread::scope(|threads| {
        let (say, heard) = mpsc::channel();
        for _ in 0..most.min(count) {
            let say = say.clone();
            threads.spawn(move || {
                let halted = || halt.load(Ordering::Relaxed);
                while !halted() {
                    let n = next.fetch_add(1, Ordering::Relaxed);
                    if n >= count || say.send((n, one(n, &halted))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(say);
        let mut ended = Ok(());
        loop {
            if ended.is_ok() && stopped() {
                ended = Err(cut());
            }
            if ended.is_err() {
                halt.store(true, Ordering::Relaxed);
            }
            match heard.recv_timeout(LOOK_EVERY) {
                Ok((n, got)) if ended.is_ok() => ended = got.and_then(|v| each(n, v)),
                Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return ended,
            }
        }
    })
}

/// The SHA-256 (hex) of the file at `at` here, read a piece at a time; `stopped` ends it
/// ([`cut`]).
fn sha256_here(at: &Path, stopped: &dyn Fn() -> bool) -> io::Result<String> {
    struct Until<'a>(std::fs::File, &'a dyn Fn() -> bool);
    impl io::Read for Until<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if (self.1)() {
                return Err(cut());
            }
            loop {
                match self.0.read(buf) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    r => return r,
                }
            }
        }
    }
    idn_open_protocol::hash::sha256_read_hex(Until(std::fs::File::open(at)?, stopped))
}

/// What a restore would do ([`look`]), or did ([`restore`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preview {
    /// Files in the copy (as of the day asked for), and their bytes.
    pub copy_files: u64,
    pub copy_bytes: u64,
    /// Files here now.
    pub here_files: u64,
    /// Files of the copy that are here as they are in it: nothing to do.
    pub same: u64,
    /// Files of the copy that aren't here: fetched, and their bytes.
    pub missing: u64,
    pub missing_bytes: u64,
    /// Files that are here with other content than in the copy, and the copy's bytes:
    /// merged, the copy's come in beside them; replaced, those here are put aside.
    pub differing: u64,
    pub differing_bytes: u64,
    /// Files here that the copy doesn't have: kept when merging, put aside when
    /// replacing.
    pub only_here: u64,
    /// The items of a library's copy (its index's, those whose files are in it); `None`:
    /// no library's, or not looked at.
    pub items: Option<u64>,
    /// The items of a library's copy, recordings among them, whose files are in the
    /// library's archive: not in the copy, so not brought back onto a machine that doesn't
    /// have them; 0: none, or no library's.
    pub archived: u64,
}

impl Preview {
    /// The bytes a restore fetches (what it replaces is put aside in the same folder, not
    /// removed).
    pub fn need(&self) -> u64 {
        self.missing_bytes.saturating_add(self.differing_bytes)
    }

    /// `{"copy_files", "copy_bytes", "here_files", "same", "missing", "missing_bytes",
    /// "differing", "differing_bytes", "only_here", "items", "archived"}`.
    pub fn to_json(&self) -> Value {
        json!({"copy_files": self.copy_files, "copy_bytes": self.copy_bytes,
            "here_files": self.here_files, "same": self.same, "missing": self.missing,
            "missing_bytes": self.missing_bytes, "differing": self.differing,
            "differing_bytes": self.differing_bytes, "only_here": self.only_here,
            "items": self.items, "archived": self.archived})
    }
}

/// What a restore has to do with each file.
#[derive(Debug, Default)]
struct Todo {
    preview: Preview,
    /// Fetched to their own paths.
    fetch: Vec<(String, Version)>,
    /// Here with other content: (path, the copy's).
    differing: Vec<(String, Version)>,
    /// Here as they are in the copy: fetched only if putting another aside took them away
    /// (a library's item goes with those attached to it).
    same: Vec<(String, Version)>,
    /// Here only.
    only_here: Vec<String>,
    /// Files of the copy (counted as missing) whose names this system can't hold: why.
    unheld: Vec<(String, io::Error)>,
    /// The copy's readable index of a library, as of the day asked for, if it carries
    /// one (taken note of before the job's rules leave it out).
    index: Option<Version>,
    /// What the copy keeps in the folder `.library` that the rules leave out: what a
    /// library's host may ask for after the files ([`Host::side_file`]).
    side: BTreeMap<String, Version>,
}

/// The folder a library keeps its own files in ([`idn_library::META_DIR`]).
const LIBRARY_DIR: &str = ".library/";

/// The days a copy can be restored as of with another result than now, oldest first
/// (`YYYY-MM-DD`): the day before each day a run moved files into `removed` (the copy as
/// it was before that run). The state at the end of an earlier day isn't known whole.
pub(crate) fn days(place: &dyn Place, base: &str) -> io::Result<Vec<String>> {
    let mut d: Vec<String> = place
        .folders(&join(base, "removed"))?
        .into_iter()
        .filter_map(|n| crate::backup::days_since_1970(&n))
        .filter(|n| *n > 0)
        .map(|n| {
            let (y, m, d) = idn_common::epoch::civil_from_days(n as i64 - 1);
            format!("{y:04}-{m:02}-{d:02}")
        })
        .collect();
    d.sort();
    d.dedup();
    Ok(d)
}

/// The files under `dir` of `place`, those half sent left out; `stopped` ends it.
pub(crate) fn list_files(
    place: &dyn Place,
    dir: &str,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    place.files(dir, &mut |e| {
        if stopped() {
            return Err(cut());
        }
        if !on_its_way(&e.path) {
            out.push(e);
        }
        Ok(())
    })?;
    Ok(out)
}

/// The files of the copy at `base` of `place` as of the end of the day `as_of`
/// ([`state_at`]); an error when there is no copy.
pub(crate) fn copy_as_of(
    place: &dyn Place,
    base: &str,
    as_of: Option<&str>,
    stopped: &dyn Fn() -> bool,
) -> io::Result<BTreeMap<String, Version>> {
    // (Both lists asked for at once: each may take many requests, one after the other.)
    let dirs: &[&str] = match as_of {
        Some(_) => &["current", "removed"],
        None => &["current"],
    };
    let (mut current, mut removed) = (Vec::new(), Vec::new());
    several(
        dirs.len(),
        dirs.len(),
        stopped,
        &|n, stopped| list_files(place, &join(base, dirs[n]), stopped),
        &mut |n, files| {
            *(if n == 0 { &mut current } else { &mut removed }) = files;
            Ok(())
        },
    )?;
    if current.is_empty() && removed.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no copy at {base}"),
        ));
    }
    Ok(state_at(
        current,
        removed,
        as_of,
        place.keeps_times(),
        local_ahead(),
    ))
}

/// The copy at `base` of `place` against the folder `target`.
fn todo(
    place: &dyn Place,
    base: &str,
    target: &Path,
    filter: &Filter,
    as_of: Option<&str>,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Todo> {
    if let Some(day) = as_of
        && crate::backup::days_since_1970(day).is_none()
    {
        return Err(idn_common::err::invalid_input(format!(
            "{day}: a day is written YYYY-MM-DD"
        )));
    }
    let mut copy = copy_as_of(place, base, as_of, stopped)?;
    let index = copy.get(READABLE_INDEX).cloned();
    let side = copy
        .iter()
        .filter(|(p, _)| p.starts_with(LIBRARY_DIR) && filter.excludes(p))
        .map(|(p, v)| (p.clone(), v.clone()))
        .collect();
    copy.retain(|p, _| !filter.excludes(p));
    let mut local = here(target, filter)?;
    let compared = Compared {
        place,
        base,
        // (The end of the day asked for, by this machine's clock, in the world's seconds.)
        day_end: as_of
            .and_then(crate::backup::days_since_1970)
            .map(|d| ((d as i64 + 1) * 86_400 - local_ahead()).max(0) as u64),
        stopped,
    };
    let mut t = Todo {
        index,
        side,
        ..Default::default()
    };
    t.preview.here_files = local.len() as u64;
    // The files here whose names the copy may have in another case only (a place that takes
    // the two for one, before the copy that names it anew): by their names in small letters.
    let cased: HashMap<String, String> = if place.ignores_case() {
        let new = local.keys().filter(|p| !copy.contains_key(*p));
        new.map(|p| (p.to_lowercase(), p.clone())).collect()
    } else {
        HashMap::new()
    };
    // Where sizes and times don't decide: those of one size told apart by content, many at
    // once. (The pairs are those looked at below.)
    let by_content = if place.keeps_times() {
        HashMap::new()
    } else {
        let pairs: Vec<(&str, Here, &Version)> = copy
            .iter()
            .filter_map(|(path, v)| {
                let (name, h) = local
                    .get_key_value(path)
                    .or_else(|| local.get_key_value(cased.get(&path.to_lowercase())?))?;
                (h.size == v.size).then_some((name.as_str(), *h, v))
            })
            .collect();
        compared.same_of(target, &pairs)?
    };
    let same = |name: &str, h: &Here, v: &Version| match by_content.get(&v.at) {
        Some(same) => Ok(*same),
        None => compared.same(&under(target, name), h, v),
    };
    for (path, v) in copy {
        t.preview.copy_files += 1;
        t.preview.copy_bytes += v.size;
        if let Err(e) = path::check_here(&path) {
            t.preview.missing += 1;
            t.preview.missing_bytes += v.size;
            t.unheld.push((path, e));
            continue;
        }
        // (The same file only: another one comes in under its own name, as any.)
        if !local.contains_key(&path)
            && let Some(name) = cased.get(&path.to_lowercase())
            && let Some(h) = local.get(name).copied()
            && same(name, &h, &v)?
        {
            local.remove(name);
            t.preview.same += 1;
            t.same.push((name.clone(), v));
            continue;
        }
        match local.remove(&path) {
            None => {
                t.preview.missing += 1;
                t.preview.missing_bytes += v.size;
                t.fetch.push((path, v));
            }
            Some(h) if same(&path, &h, &v)? => {
                t.preview.same += 1;
                t.same.push((path, v));
            }
            Some(_) => {
                t.preview.differing += 1;
                t.preview.differing_bytes += v.size;
                t.differing.push((path, v));
            }
        }
    }
    t.only_here = local.into_keys().collect();
    t.preview.only_here = t.only_here.len() as u64;
    Ok(t)
}

/// What a restore of the copy at `base` of `place` into `target` would do, as of the end
/// of the day `as_of` (`None`: as the copy is now). Nothing is changed anywhere.
pub(crate) fn look_through(
    place: &dyn Place,
    base: &str,
    target: &Path,
    filter: &Filter,
    as_of: Option<&str>,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Preview> {
    let mut t = todo(place, base, target, filter, as_of, stopped)?;
    if let Some(v) = &t.index {
        let index = read_json(place, &join(base, &v.at))?;
        t.preview.items = index.as_ref().map(items_of);
        t.preview.archived = index.as_ref().map_or(0, archived_of);
    }
    Ok(t.preview)
}

/// The JSON file at `at` of `place`; `None`: not there.
pub(crate) fn read_json(place: &dyn Place, at: &str) -> io::Result<Option<Value>> {
    let mut bytes = Vec::new();
    let got = place.read(at, &mut |b| {
        bytes.extend_from_slice(b);
        Ok(())
    })?;
    match got {
        None => Ok(None),
        Some(_) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| idn_common::err::invalid_data(format!("{at}: not read ({e})"))),
    }
}

/// How many items of a library's readable index have their files in its copy: not those of
/// another indexed folder, nor those archived in the library's bucket.
pub(crate) fn items_of(index: &Value) -> u64 {
    own_items(index).filter(|x| x["archived"].is_null()).count() as u64
}

/// How many items of a library's readable index are archived in the library's bucket, a
/// recording counted as one item: their files (a recording's sound) aren't in its copy.
pub(crate) fn archived_of(index: &Value) -> u64 {
    own_items(index)
        .filter(|x| !x["archived"].is_null())
        .count() as u64
}

/// The items of a library's readable index that are in its own folder: not those of
/// another indexed folder.
fn own_items(index: &Value) -> impl Iterator<Item = &Value> {
    index["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|x| x["away"] != true)
        .filter(|x| x["path"].as_str().is_some_and(|p| !p.starts_with('@')))
}

/// The room a restore leaves free on the disk of its folder, unless told otherwise.
pub const KEEP_FREE: u64 = 2 << 30;

/// The space free on the disk `target` is on, or will be made on (bytes); `None`: not
/// known.
pub fn free_for(target: &Path) -> Option<u64> {
    let at = target.ancestors().find(|p| p.exists())?;
    idn_open_protocol::diag::free_space(at).map(|(free, _)| free)
}

/// Whether `need` bytes more fit on the disk of `target`, `keep` left free: why not.
pub fn room_for(target: &Path, need: u64, keep: u64) -> Result<(), String> {
    match free_for(target) {
        Some(free) if need > 0 && free < need.saturating_add(keep) => Err(format!(
            "no room: the restore needs {} MB, and {} MB are free on the disk of {} (of which \
             {} MB are kept free)",
            need.div_ceil(1_000_000),
            free / 1_000_000,
            target.display(),
            keep / 1_000_000
        )),
        _ => Ok(()),
    }
}

/// `NAME (n).EXT` for `rel`, the first such name (from 2) that no file here has.
pub(crate) fn beside(target: &Path, rel: &str) -> String {
    let (dir, name) = match rel.rsplit_once('/') {
        Some((d, n)) => (d, n),
        None => ("", rel),
    };
    // (A name that begins with a dot and has no other is all stem: `.notes (2)`.)
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    let mut n = 2u32;
    loop {
        let candidate = join(dir, &format!("{stem} ({n}){ext}"));
        if !under(target, &candidate).exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Whether the copy's file `v` for `rel` already came in beside the one here in an
/// earlier merge: one of its "NAME (n).EXT" is that file ([`Compared::same`]).
fn came_beside(compared: &Compared, target: &Path, rel: &str, v: &Version) -> io::Result<bool> {
    let (dir, name) = match rel.rsplit_once('/') {
        Some((d, n)) => (d, n),
        None => ("", rel),
    };
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s, format!(".{e}")),
        _ => (name, String::new()),
    };
    for n in 2..100u32 {
        let at = under(target, &join(dir, &format!("{stem} ({n}){ext}")));
        let Ok(m) = std::fs::metadata(&at) else {
            break;
        };
        let here = Here {
            size: m.len(),
            modified: modified_of(&m),
        };
        if compared.same(&at, &here, v)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The file at `from` of `place` fetched to `to`: under a temporary name, flushed, given
/// the time `modified`, renamed when whole ([`write_whole`]). Nothing is at its place when a
/// restore begins a fetch: one there by its end was made here meanwhile, and is not written
/// over; a later run deals with it. `moved` is told the bytes of each piece; an error from
/// it ends the fetch.
pub(crate) fn fetch(
    place: &dyn Place,
    from: &str,
    to: &Path,
    modified: u64,
    moved: &mut dyn FnMut(usize) -> io::Result<()>,
) -> io::Result<()> {
    let temp = idn_rclone::place::beside(to, FETCHING)?;
    write_whole(
        to,
        &temp,
        Some(modified),
        false,
        &mut |part| match place.read_into(from, part, &mut *moved)? {
            Some(_) => Ok(()),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{from}: not in the copy any more"),
            )),
        },
    )
}

/// How long a restore waits for a destination that went away under it.
#[derive(Debug, Clone, Copy)]
struct Patience {
    /// How long before it first asks again; each wait after it is twice as long.
    first: Duration,
    /// The longest one wait gets.
    most: Duration,
    /// How long in all before the restore ends.
    total: Duration,
}

/// A router started again, a share mounted again: the restore goes on after those.
const OUTAGE: Patience = Patience {
    first: Duration::from_secs(1),
    most: Duration::from_secs(15),
    total: Duration::from_secs(5 * 60),
};

/// How often one file is tried when its fetch is cut.
const FETCH_TRIES: u32 = 3;

/// Whether the copy at `base` of `place` can be listed and is there. (Never
/// [`Place::reach`], which makes a folder set to be made: a drive taken out is gone.)
fn copy_there(place: &dyn Place, base: &str) -> io::Result<()> {
    if place.folders(base)?.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no copy at {base} now"),
        ));
    }
    Ok(())
}

/// `d` waited, in steps: `false` as soon as `stopped()`.
fn pause(d: Duration, stopped: &dyn Fn() -> bool) -> bool {
    const STEP: Duration = Duration::from_millis(100);
    let end = Instant::now() + d;
    loop {
        if stopped() {
            return false;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(STEP));
    }
}

/// Why a file wasn't fetched ([`fetch_patiently`]).
enum Miss {
    /// This file alone: the others go on.
    File(io::Error),
    /// The restore was stopped.
    Stopped,
    /// The copy went away and didn't come back in time: no other file would come either.
    Gone(io::Error),
}

/// [`fetch`] from the copy at `base`, tried again when it was cut; a copy that went away is
/// waited for as `patience` says. `moved` is told how many bytes of the file are here and how
/// many of them came now: none of either before its first, and when it was cut (it is
/// fetched from its beginning again). An error from it is a stop.
#[allow(clippy::too_many_arguments)]
fn fetch_patiently(
    place: &dyn Place,
    base: &str,
    from: &str,
    to: &Path,
    modified: u64,
    moved: &mut dyn FnMut(u64, usize) -> io::Result<()>,
    stopped: &dyn Fn() -> bool,
    patience: Patience,
) -> Result<(), Miss> {
    let mut tries = 1;
    if moved(0, 0).is_err() {
        return Err(Miss::Stopped);
    }
    loop {
        let mut here = 0u64;
        let got = fetch(place, from, to, modified, &mut |n| {
            here += n as u64;
            moved(here, n)
        });
        let e = match got {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(Miss::Stopped),
            // (Of this machine or this file, whatever the destination does.)
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::StorageFull
                ) || trouble(&e) == Trouble::BadPath =>
            {
                return Err(Miss::File(e));
            }
            Err(e) => e,
        };
        if moved(0, 0).is_err() {
            return Err(Miss::Stopped);
        }
        once_more(place, base, e, &mut tries, stopped, patience)?;
    }
}

/// After `e`, met with one file of the copy at `base`: a copy that went away is waited for
/// as `patience` says. `Ok`: that file is to be tried again (`tries`: how often it was).
fn once_more(
    place: &dyn Place,
    base: &str,
    e: io::Error,
    tries: &mut u32,
    stopped: &dyn Fn() -> bool,
    patience: Patience,
) -> Result<(), Miss> {
    let mut cut_off = matches!(trouble(&e), Trouble::NotReached | Trouble::NotMounted);
    let began = Instant::now();
    let mut wait = patience.first;
    while let Err(gone) = copy_there(place, base) {
        cut_off = true;
        if began.elapsed() >= patience.total {
            return Err(Miss::Gone(gone));
        }
        if !pause(wait, stopped) {
            return Err(Miss::Stopped);
        }
        wait = (wait * 2).min(patience.most);
    }
    if !cut_off || *tries >= FETCH_TRIES {
        return Err(Miss::File(e));
    }
    *tries += 1;
    if pause(patience.first, stopped) {
        Ok(())
    } else {
        Err(Miss::Stopped)
    }
}

/// [`came_beside`], asked again when the copy didn't answer, as a fetch is
/// ([`once_more`]).
fn came_beside_patiently(
    compared: &Compared,
    target: &Path,
    rel: &str,
    v: &Version,
    patience: Patience,
) -> Result<bool, Miss> {
    let mut tries = 1;
    loop {
        let e = match came_beside(compared, target, rel, v) {
            Ok(came) => return Ok(came),
            Err(e) if trouble(&e) == Trouble::Stopped => return Err(Miss::Stopped),
            Err(e) => e,
        };
        let (place, base) = (compared.place, compared.base);
        once_more(place, base, e, &mut tries, compared.stopped, patience)?;
    }
}

/// What `failed` says when the copy went away for good ([`Miss::Gone`]).
fn gone_text(e: &io::Error) -> String {
    format!("the copy can't be reached any more: run the restore again when it can ({e})")
}

/// What a restore did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Done {
    /// What there was to do when it began.
    pub preview: Preview,
    /// Files fetched, and their bytes.
    pub fetched: u64,
    pub bytes: u64,
    /// What a library keeps per item (transcripts, thumbnails, preview copies, facts)
    /// fetched for the items that came back: files, not counted in `fetched`.
    pub side_files: u64,
    /// Files put aside (replacing).
    pub aside: u64,
    /// Files of the copy that came in beside one here (merging): `(the file here, the
    /// name the copy's came in under)`.
    pub beside: Vec<(String, String)>,
    /// Files that couldn't be fetched or put aside: `path: why`.
    pub failed: Vec<String>,
    /// Archived recordings of the copy that couldn't be listed, another one being at their
    /// place: `path: why` ([`Host::left`]).
    pub left: Vec<String>,
    /// It was stopped before the end.
    pub stopped: bool,
    /// Files of the copy it meant to fetch and didn't (stopped, or failed): how many.
    pub owed: u64,
}

/// The program a restore is made for: what it does with the files of the folder beside
/// fetching them. [`Plain`] for a folder of plain files; a library gives its own.
pub trait Host {
    /// Puts the file `path` of the folder aside before the copy's takes its place, or
    /// because the copy doesn't have it (replacing only): a library moves it to its
    /// trash. After it the file must be gone from its path. `coming`: the copy's file
    /// then takes its place (a library keeps the item for it, and puts only the file
    /// aside).
    fn aside(&self, path: &str, coming: bool) -> io::Result<()>;

    /// The place the copy's file comes in at when `path` is taken by another one here
    /// (merging): [`beside`], or a library's own rule, which also knows the places of
    /// items whose files aren't in the folder.
    fn free(&self, path: &str) -> String;

    /// Whether `need` bytes more may come into the folder: asked before anything is
    /// changed; an error ends the restore there.
    fn room(&self, _need: u64) -> io::Result<()> {
        Ok(())
    }

    /// Told, after [`Host::expect`], each file about to come (its path here, its bytes): a
    /// library lists their items from then on, before their files are here.
    fn coming(&self, _files: &[(String, u64)]) {}

    /// A number that is another one each time what comes first was changed
    /// ([`Host::turn`]); 0: never said.
    fn turns(&self) -> u64 {
        0
    }

    /// The turn of the file coming to `path` here, before [`Host::order`].
    fn turn(&self, _path: &str) -> usize {
        usize::MAX
    }

    /// Told, before anything is fetched, the copy's readable index (a library's, when
    /// the copy carries one) and each file about to come: `(its path in the copy, its
    /// path here)`. Answers the time each file is to be given here (by its path here),
    /// for those it knows better than the remote: a library gives each the time its item
    /// had, so the file comes back as that item.
    fn expect(
        &self,
        _index: Option<&Value>,
        _files: &[(String, String)],
        _mode: Mode,
    ) -> HashMap<String, u64> {
        HashMap::new()
    }

    /// What of the copy's index [`Host::expect`] left out for what is at its place here:
    /// `path: why` ([`Done::left`]).
    fn left(&self) -> Vec<String> {
        Vec::new()
    }

    /// Where a file coming to `path` here is in the order they are fetched in: by this
    /// text, those with the same as they were. (A library's recording comes with its
    /// manifest first: a folder without one is no recording.)
    fn order(&self, _path: &str) -> String {
        String::new()
    }

    /// Whether `path` of the copy, left out by the rules, is one [`Host::side_files`]
    /// may ask for: owed (see [`owed_rules`]) until the restore ends whole.
    fn side_file(&self, _path: &str) -> bool {
        false
    }

    /// Told once the files are in place, the copy's readable index and which files
    /// [`Host::side_file`] said yes to: those to fetch now, each with its path here.
    fn side_files(&self, _index: &Value, _there: &[String]) -> Vec<(String, String)> {
        Vec::new()
    }

    /// The side files asked for are in place (those that could be fetched).
    fn side_files_done(&self) {}

    /// The file coming to `path` here is on its way, `here` bytes of it so far (0: begun, or
    /// begun again); `None`: it is no more, and didn't come. After its first piece, told at
    /// most twice a second.
    fn arriving(&self, _path: &str, _here: Option<u64>) {}

    /// A file was put in place (its path here).
    fn fetched(&self, _path: &str) {}

    /// The restore ended (also one stopped): a library looks at its folder now.
    fn end(&self) {}
}

/// A folder of plain files: what a restore replaces is moved into `.replaced/STAMP/`
/// in the folder, under its path.
pub struct Plain {
    target: PathBuf,
    stamp: String,
    /// How much must stay free on its disk ([`Host::room`]); `None`: not looked at.
    keep_free: Option<u64>,
}

/// The folder in a restored folder that what a restore replaced is moved into
/// ([`Plain`]); never copied or restored itself.
pub const REPLACED_DIR: &str = ".replaced";

impl Plain {
    /// For the folder `target`, in a restore begun now.
    pub fn new(target: &Path) -> Plain {
        let t = idn_open_protocol::localtime::now();
        Plain {
            target: target.to_owned(),
            stamp: format!(
                "{:04}-{:02}-{:02}-{:02}{:02}{:02}",
                t.year, t.month, t.day, t.hour, t.minute, t.second
            ),
            keep_free: None,
        }
    }

    /// Refused before anything is changed when less than `keep` bytes would be left free.
    pub fn keeping_free(mut self, keep: u64) -> Plain {
        self.keep_free = Some(keep);
        self
    }
}

impl Host for Plain {
    fn aside(&self, path: &str, _coming: bool) -> io::Result<()> {
        let to = under(&self.target.join(REPLACED_DIR).join(&self.stamp), path);
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::rename(under(&self.target, path), to)
    }

    fn free(&self, path: &str) -> String {
        beside(&self.target, path)
    }

    fn room(&self, need: u64) -> io::Result<()> {
        match self.keep_free {
            Some(keep) => room_for(&self.target, need, keep).map_err(io::Error::other),
            None => Ok(()),
        }
    }
}

/// The place the copy's file at `path` comes in at beside the one here ([`Host::free`]),
/// that no other file of this restore takes (`taken`): "NAME (2).EXT" onward.
fn free_among(host: &dyn Host, path: &str, taken: &HashSet<String>) -> String {
    let first = host.free(path);
    if !taken.contains(&first) {
        return first;
    }
    let (dir, name) = match path.rsplit_once('/') {
        Some((d, n)) => (format!("{d}/"), n),
        None => (String::new(), path),
    };
    let (stem, ext) = match name.rfind('.') {
        Some(at) if at > 0 => name.split_at(at),
        _ => (name, ""),
    };
    (2..)
        .map(|n| format!("{dir}{stem} ({n}){ext}"))
        .find(|c| !taken.contains(c) && host.free(c) == *c)
        .unwrap_or(first)
}

/// How often at most a [`Host`] is told how much of a file is here ([`Host::arriving`]).
const SAY_EVERY: Duration = Duration::from_millis(500);

/// A step of a restore's fetches, as it is told of them.
pub(crate) struct Step<'a> {
    /// The file (its path here).
    pub file: &'a str,
    /// The bytes that came now.
    pub came: usize,
    /// While it is on its way: its bytes here so far, and its size.
    pub now: Option<(u64, u64)>,
}

impl<'a> Step<'a> {
    /// `came` bytes more of `file`, `here` in all now, of `size`.
    fn on_its_way(file: &'a str, came: usize, here: u64, size: u64) -> Step<'a> {
        Step {
            file,
            came,
            now: Some((here, size.max(here))),
        }
    }

    /// `file` is in, or was left.
    fn over(file: &'a str) -> Step<'a> {
        Step {
            file,
            came: 0,
            now: None,
        }
    }
}

/// The copy at `base` of `place` restored into `target` ([`Mode`]), as of the end of the
/// day `as_of` (`None`: as the copy is now), for `host`.
///
/// `moved` is told each piece fetched (a caller waits there to hold a speed), and when a file
/// begins and ends ([`Step`]); an error from it stops the restore (`stopped`), as does
/// `stopped()` between files. A file that can't be fetched or put aside is named in
/// `failed` and the others go on. A destination that goes away is waited for ([`OUTAGE`]);
/// one that stays away ends the restore, said once in `failed`, what wasn't fetched still
/// owed.
#[allow(clippy::too_many_arguments)]
pub(crate) fn restore(
    place: &dyn Place,
    base: &str,
    target: &Path,
    filter: &Filter,
    mode: Mode,
    as_of: Option<&str>,
    host: &dyn Host,
    moved: &mut dyn FnMut(&Step<'_>) -> io::Result<()>,
    stopped: &dyn Fn() -> bool,
    owed_file: Option<&Path>,
) -> io::Result<Done> {
    restore_with(
        place, base, target, filter, mode, as_of, host, moved, stopped, owed_file, OUTAGE,
    )
}

/// [`restore`], waiting for a destination that went away as `patience` says.
#[allow(clippy::too_many_arguments)]
fn restore_with(
    place: &dyn Place,
    base: &str,
    target: &Path,
    filter: &Filter,
    mode: Mode,
    as_of: Option<&str>,
    host: &dyn Host,
    moved: &mut dyn FnMut(&Step<'_>) -> io::Result<()>,
    stopped: &dyn Fn() -> bool,
    owed_file: Option<&Path>,
    patience: Patience,
) -> io::Result<Done> {
    let t = todo(place, base, target, filter, as_of, stopped)?;
    // What it means to fetch, kept until it has: a copy to the cloud made before a
    // later restore ends whole leaves these as they are in the copy ([`owed_rules`]),
    // also when this program ends under the restore.
    let mut owed: BTreeSet<String> = t
        .fetch
        .iter()
        .chain(&t.differing)
        .map(|(p, _)| p.clone())
        .chain(t.unheld.iter().map(|(p, _)| p.clone()))
        .collect();
    // (Which of them it needs is known once the files are here: all until then. None
    // without an index, which says whose they are.)
    let side: BTreeMap<String, Version> = t
        .side
        .into_iter()
        .filter(|(p, _)| t.index.is_some() && host.side_file(p))
        .collect();
    owed.extend(side.keys().cloned());
    let mut done = Done {
        preview: t.preview.clone(),
        owed: owed.len() as u64,
        failed: t.unheld.iter().map(|(_, e)| e.to_string()).collect(),
        ..Default::default()
    };
    // (Before anything is changed here.) Nothing in the copy as of then: a replace would
    // put everything here aside for nothing.
    if mode == Mode::Replace && t.preview.copy_files == 0 {
        return Err(idn_common::err::invalid_input(match as_of {
            Some(day) => format!("the copy holds no files as of {day}: nothing to replace with"),
            None => "the copy holds no files: nothing to replace with".to_owned(),
        }));
    }
    // The copy's index, for a host that knows what to do with one; one that is there
    // and can't be read ends the restore (its items would come back as new ones).
    let index: Option<Value> = match t.index.as_ref() {
        None => None,
        Some(v) => read_json(place, &join(base, &v.at))?,
    };
    done.preview.archived = index.as_ref().map_or(0, archived_of);
    // (Nor begun when it can't all come.)
    host.room(t.preview.need())?;
    if let Some(f) = owed_file {
        keep_owed(f, &owed);
    }
    let compared = Compared {
        place,
        base,
        day_end: None,
        stopped,
    };
    // Put aside first, so a name the copy has in another case or as a folder is free.
    if mode == Mode::Replace {
        let differing = t.differing.iter().map(|(p, _)| (p.as_str(), true));
        let only_here = t.only_here.iter().map(|p| (p.as_str(), false));
        for (path, coming) in only_here.chain(differing) {
            if stopped() {
                done.stopped = true;
                return Ok(done);
            }
            match host.aside(path, coming) {
                Ok(()) if !under(target, path).exists() => done.aside += 1,
                Ok(()) => done
                    .failed
                    .push(format!("{path}: still there after it was put aside")),
                Err(e) => done.failed.push(format!("{path}: {e}")),
            }
        }
    }
    // Each file to fetch: (its path in the copy, its path here, where it is).
    let mut jobs: Vec<(String, String, Version)> = Vec::new();
    // (The places this restore's own files take: none is given twice.)
    let mut taken: HashSet<String> = HashSet::new();
    // (What was here as in the copy and went with something put aside comes back too.)
    let went: Vec<(String, Version)> = if done.aside > 0 {
        t.same
            .into_iter()
            .filter(|(p, _)| {
                under(target, p)
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
            })
            .collect()
    } else {
        Vec::new()
    };
    if !went.is_empty() {
        owed.extend(went.iter().map(|(p, _)| p.clone()));
        if let Some(f) = owed_file {
            keep_owed(f, &owed);
        }
    }
    for (path, v) in t.fetch.into_iter().chain(went) {
        taken.insert(path.clone());
        jobs.push((path.clone(), path, v));
    }
    for (path, v) in t.differing {
        match mode {
            // (One that couldn't be put aside is left as it is.)
            Mode::Replace if under(target, &path).exists() => {}
            Mode::Replace => jobs.push((path.clone(), path, v)),
            // (Run again: the copy's file already came in beside the one here.)
            Mode::Merge => match came_beside_patiently(&compared, target, &path, &v, patience) {
                Ok(true) => {
                    owed.remove(&path);
                }
                Ok(false) => {
                    let name = free_among(host, &path, &taken);
                    taken.insert(name.clone());
                    jobs.push((path, name, v));
                }
                Err(Miss::Stopped) => {
                    done.stopped = true;
                    return Ok(done);
                }
                // (Nothing was changed here yet: all still owed.)
                Err(Miss::Gone(e)) => {
                    done.failed.push(gone_text(&e));
                    return Ok(done);
                }
                Err(Miss::File(e)) => done.failed.push(format!("{path}: {e}")),
            },
        }
    }
    let pairs: Vec<(String, String)> = jobs
        .iter()
        .map(|(path, name, _)| (path.clone(), name.clone()))
        .collect();
    let known = host.expect(index.as_ref(), &pairs, mode);
    done.left = host.left();
    jobs.sort_by_cached_key(|(_, name, _)| host.order(name));
    let files: Vec<(String, u64)> = jobs.iter().map(|(_, n, v)| (n.clone(), v.size)).collect();
    host.coming(&files);
    drop(files);
    let mut jobs = VecDeque::from(jobs);
    let mut turns = 0;
    let mut gone = false;
    loop {
        // (What comes first said anew: those left put in order again.)
        let said = host.turns();
        if said != turns {
            turns = said;
            jobs.make_contiguous()
                .sort_by_cached_key(|(_, name, _)| (host.turn(name), host.order(name)));
        }
        let Some((path, name, v)) = jobs.pop_front() else {
            break;
        };
        if stopped() {
            done.stopped = true;
            break;
        }
        let from = join(base, &v.at);
        let to = under(target, &name);
        // (Its own time when known; else the copy's, which on a remote that keeps none
        // is when it got the file: a later look then takes it for the same file.)
        let at = known.get(&name).copied().unwrap_or(v.modified);
        let mut said_at: Option<Instant> = None;
        let got = fetch_patiently(
            place,
            base,
            &from,
            &to,
            at,
            &mut |here, came| {
                // (Its beginning and its first piece always: a slow one's next may be long.)
                if here == came as u64 || said_at.is_none_or(|t| t.elapsed() >= SAY_EVERY) {
                    said_at = Some(Instant::now());
                    host.arriving(&name, Some(here));
                }
                moved(&Step::on_its_way(&name, came, here, v.size))
            },
            stopped,
            patience,
        );
        // (A stop is seen before the next file.)
        let _ = moved(&Step::over(&name));
        if got.is_err() {
            host.arriving(&name, None);
        }
        match got {
            Ok(()) => {
                owed.remove(&path);
                done.fetched += 1;
                done.bytes += v.size;
                if name != path {
                    done.beside.push((path, name.clone()));
                }
                host.fetched(&name);
            }
            Err(Miss::Stopped) => {
                done.stopped = true;
                break;
            }
            Err(Miss::Gone(e)) => {
                done.failed.push(gone_text(&e));
                gone = true;
                break;
            }
            Err(Miss::File(e)) => done.failed.push(format!("{path}: {e}")),
        }
    }
    match &index {
        Some(index) if !done.stopped && !gone && !side.is_empty() => fetch_side(
            place, base, target, host, index, &side, &mut owed, &mut done, moved, stopped, patience,
        ),
        // (Stopped, or the copy gone: all still owed.)
        Some(_) => {}
        None => owed.retain(|p| !side.contains_key(p)),
    }
    done.owed = owed.len() as u64;
    if let Some(f) = owed_file {
        keep_owed(f, &owed);
    }
    Ok(done)
}

/// The side files `side` of the copy that `host` asks for ([`Host::side_files`]) fetched;
/// those not asked for are owed no more. A stop among them leaves them all owed that
/// aren't here yet: the restore run again asks for those.
#[allow(clippy::too_many_arguments)]
fn fetch_side(
    place: &dyn Place,
    base: &str,
    target: &Path,
    host: &dyn Host,
    index: &Value,
    side: &BTreeMap<String, Version>,
    owed: &mut BTreeSet<String>,
    done: &mut Done,
    moved: &mut dyn FnMut(&Step<'_>) -> io::Result<()>,
    stopped: &dyn Fn() -> bool,
    patience: Patience,
) {
    let there: Vec<String> = side.keys().cloned().collect();
    let wanted = host.side_files(index, &there);
    let asked: HashSet<&String> = wanted.iter().map(|(path, _)| path).collect();
    for path in there.iter().filter(|p| !asked.contains(p)) {
        owed.remove(path);
    }
    for (path, name) in &wanted {
        let Some(v) = side.get(path) else {
            continue;
        };
        if stopped() {
            done.stopped = true;
            break;
        }
        let got = path::local(target, name)
            .map_err(Miss::File)
            .and_then(|to| {
                fetch_patiently(
                    place,
                    base,
                    &join(base, &v.at),
                    &to,
                    v.modified,
                    &mut |here, came| moved(&Step::on_its_way(name, came, here, v.size)),
                    stopped,
                    patience,
                )
            });
        let _ = moved(&Step::over(name));
        match got {
            Ok(()) => {
                owed.remove(path);
                done.side_files += 1;
            }
            Err(Miss::Stopped) => {
                done.stopped = true;
                break;
            }
            Err(Miss::Gone(e)) => {
                done.failed.push(gone_text(&e));
                break;
            }
            Err(Miss::File(e)) => done.failed.push(format!("{path}: {e}")),
        }
    }
    host.side_files_done();
}

/// Above this many files owed, [`owed_rules`] leaves out their top folders instead of
/// each file: a rule a file would make each look at the folder slow.
const OWED_EACH: usize = 2000;

/// The file in `dir` (a program's own folder) that keeps what a restore of `job` still
/// owes ([`Ask::owed`]).
pub fn owed_file(dir: &Path, job: &str) -> PathBuf {
    let name: String = job
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    dir.join(format!("{OWED_PREFIX}{name}.json"))
}

const OWED_PREFIX: &str = "cloud-restore-owed.";

/// Every [`owed_file`] of `dir` deleted: its copies are no longer this program's.
pub fn forget_owed(dir: &Path) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if e.file_name().to_string_lossy().starts_with(OWED_PREFIX) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// `owed` kept in `file`; none: the file deleted. A failure is logged.
fn keep_owed(file: &Path, owed: &BTreeSet<String>) {
    let r = if owed.is_empty() {
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        idn_common::fsutil::write_private(file, json!(owed).to_string().as_bytes())
    };
    if let Err(e) = r {
        idn_open_protocol::log::log(&format!("cloud restore: {}: {e}", file.display()));
    }
}

/// What a copy to the cloud leaves as it is in the copy (the job's rules to add,
/// [`crate::Job::exclude`]) while a restore owes files (`file`: [`owed_file`]): each
/// file it meant to fetch and didn't. Without them, the copy would take a file not yet
/// back for one deleted here, or put the one here in the place of the copy's. They end
/// when a restore of the job ends with nothing owed.
pub fn owed_rules(file: &Path) -> Vec<String> {
    let owed: Vec<String> = idn_common::fsutil::load_json(file)
        .ok()
        .flatten()
        .unwrap_or_default();
    let escaped = idn_library::recording::glob_escaped;
    if owed.len() <= OWED_EACH {
        return owed.iter().map(|p| format!("/{}", escaped(p))).collect();
    }
    let tops: BTreeSet<String> = owed
        .iter()
        .map(|p| {
            // (Of a library's own folder, the folder in it: its index is still copied.)
            let from = if p.starts_with(LIBRARY_DIR) {
                LIBRARY_DIR.len()
            } else {
                0
            };
            match p[from..].find('/') {
                Some(end) => format!("/{}/**", escaped(&p[..from + end])),
                None => format!("/{}", escaped(p)),
            }
        })
        .collect();
    tops.into_iter().collect()
}

impl Done {
    /// `{"fetched", "bytes", "side_files", "archived", "aside", "beside": [[here, came in
    /// as], …], "failed": [..], "left": [..], "stopped", "owed", "before":
    /// Preview::to_json}`; at most 50 of each list (all counted in `beside_count`,
    /// `failed_count` and `left_count`). `archived`: as
    /// [`Preview::archived`], the items left where they are.
    pub fn to_json(&self) -> Value {
        let some = |l: &[String]| l.iter().take(50).cloned().collect::<Vec<_>>();
        json!({"fetched": self.fetched, "bytes": self.bytes,
            "side_files": self.side_files, "archived": self.preview.archived,
            "aside": self.aside,
            "beside": self.beside.iter().take(50).map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
            "beside_count": self.beside.len(),
            "failed": some(&self.failed), "failed_count": self.failed.len(),
            "left": some(&self.left), "left_count": self.left.len(),
            "stopped": self.stopped, "owed": self.owed, "before": self.preview.to_json()})
    }
}

/// Which copy is restored, where to, and how.
#[derive(Debug, Clone)]
pub struct Ask {
    /// The storage location the copy is in: what is fetched keeps to its limit.
    pub location: Location,
    /// The copy's folder in it, from its top: `FOLDER/JOB/MACHINE`
    /// ([`crate::Plan::job_path`]).
    pub base: String,
    /// The folder here.
    pub target: PathBuf,
    /// What isn't restored nor put aside, as the job's rules ([`crate::Job::exclude`]);
    /// [`REPLACED_DIR`] is always left out.
    pub exclude: Vec<String>,
    pub mode: Mode,
    /// As of the end of this day (`YYYY-MM-DD`); `None`: the copy as it is now.
    pub as_of: Option<String>,
    /// Where what it still owes is kept ([`owed_file`]) for the copy to the cloud of the
    /// same folder ([`owed_rules`]); `None`: not kept.
    pub owed: Option<PathBuf>,
}

impl Ask {
    fn filter(&self) -> Filter {
        let mut rules = self.exclude.clone();
        rules.push(format!("/{REPLACED_DIR}/**"));
        Filter::new(&rules)
    }
}

/// How far a restore is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Progress {
    /// Bytes fetched so far (those of the file on its way included).
    pub bytes: u64,
    /// The file on its way, or the last one that was (its path here).
    pub file: String,
    /// While one is on its way: its bytes here so far, and its size.
    pub now: Option<(u64, u64)>,
}

/// `location` opened for reading by `storage`, and `f` run with it and the limiter its reads
/// go through (one that asks for nothing where rclone keeps the limit itself). Its health is
/// told how that went.
pub(crate) fn with_place<T>(
    storage: &Arc<Storage>,
    location: &Location,
    stop: &Arc<AtomicBool>,
    f: impl FnOnce(&dyn Place, &Limiter) -> io::Result<T>,
) -> io::Result<T> {
    let opened = location
        .remote
        .mounted()
        .and_then(|()| storage.open_location(location, "", stop.clone()));
    let place = opened.inspect_err(|e| {
        storage.report_failed(&location.id, e);
    })?;
    let _busy = place.fetching();
    let done = f(&*place, place.limiter_down());
    match &done {
        Ok(_) => {
            storage.report_ok(&location.id);
        }
        Err(e) if place_failed(e) => {
            storage.report_failed(&location.id, e);
        }
        Err(_) => {}
    }
    done
}

/// Whether the error `e` of work done with a place says the place itself fails (it isn't
/// reached, or refuses): not a file missing in it, nor anything of this machine's.
pub(crate) fn place_failed(e: &io::Error) -> bool {
    matches!(
        trouble(e),
        Trouble::NotMounted | Trouble::NotReached | Trouble::Refused
    )
}

/// What the restore `ask` would do, and the days the copy can be restored as of (oldest
/// first). Nothing is changed anywhere. Ends promptly once `stop` is set.
pub fn look(
    storage: &Arc<Storage>,
    ask: &Ask,
    stop: &Arc<AtomicBool>,
) -> io::Result<(Preview, Vec<String>)> {
    let stopped = || stop.load(Ordering::Relaxed);
    with_place(storage, &ask.location, stop, |place, _| {
        let p = look_through(
            place,
            &ask.base,
            &ask.target,
            &ask.filter(),
            ask.as_of.as_deref(),
            &stopped,
        )?;
        Ok((p, days(place, &ask.base)?))
    })
}

/// The restore `ask` made for `host`; `progress` told as it goes. Ends promptly once
/// `stop` is set (`stopped` in what it did): whole files only are left, and it can be
/// run again.
pub fn run(
    storage: &Arc<Storage>,
    ask: &Ask,
    host: &dyn Host,
    stop: &Arc<AtomicBool>,
    progress: &mut dyn FnMut(&Progress),
) -> io::Result<Done> {
    let stopped = || stop.load(Ordering::Relaxed);
    let done = with_place(storage, &ask.location, stop, |place, limit| {
        let mut at = Progress::default();
        restore(
            place,
            &ask.base,
            &ask.target,
            &ask.filter(),
            ask.mode,
            ask.as_of.as_deref(),
            host,
            &mut |s| {
                at.bytes += s.came as u64;
                if at.file != s.file {
                    at.file = s.file.to_owned();
                }
                at.now = s.now;
                progress(&at);
                if !wait_unless_stopped(limit.owe(s.came as u64), stop) {
                    return Err(cut());
                }
                Ok(())
            },
            &stopped,
            ask.owed.as_deref(),
        )
    });
    host.end();
    done
}

#[cfg(test)]
mod tests;
