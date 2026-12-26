//! What a restore has to do ([`plan()`]): told from two lists, what the copy has as of the
//! day asked for ([`state_at`]) and what is here ([`here`]). [`todo`] reads the two and asks
//! the place what sizes and times don't tell; nothing is changed anywhere.

use super::FETCHING;
use super::known::Known;
use super::work::{FETCH_TRIES, pause};
use crate::backup::READABLE_INDEX;
use crate::own::Filter;
use idn_common::code::Code;
use idn_rclone::path::{self, join, under};
use idn_rclone::place::{
    Entry, Place, Trouble, folder_on_its_way, on_its_way, replaced_by, stopped as cut, trouble,
};
use idn_rclone::walk::{Found, walk};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, UNIX_EPOCH};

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
    let Some(days) = crate::backup::days_since_1970(&t.date()) else {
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
pub(super) struct Here {
    pub(super) size: u64,
    pub(super) modified: u64,
}

/// Every file under `dir` that `filter` doesn't leave out, by its path; links and special
/// files skipped, half-fetched files ([`FETCHING`]), and those whose names no copy can
/// hold (never taken for files the copy lacks).
fn here(dir: &Path, filter: &Filter) -> io::Result<BTreeMap<String, Here>> {
    let mut out = BTreeMap::new();
    let walked = walk(dir, &|d| !filter.excludes_folder(d), &mut |f| {
        // (It is here: a restore that took it for missing would bring the copy's in.)
        if let Found::Unread(path, why) = &f
            && !filter.excludes(path)
            && !filter.excludes_folder(path)
        {
            let at = under(dir, path);
            return Err(io::Error::other(format!(
                "{}: can't be read ({why})",
                at.display()
            )));
        }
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
pub(super) struct Compared<'a> {
    pub(super) place: &'a dyn Place,
    /// The copy's folder in the place.
    pub(super) base: &'a str,
    /// The end of the day asked for ([`changed_since`]).
    pub(super) day_end: Option<u64>,
    /// How the files here are told by their content.
    pub(super) known: &'a Known,
    pub(super) stopped: &'a dyn Fn() -> bool,
}

impl Compared<'_> {
    /// Whether the file `h` at `at` here is the copy's `v`. Where the place keeps no file's
    /// own time, two files of one size are told apart by the SHA-256 noted with the copy's
    /// ([`Place::kept_sha256`]) and that of the file here ([`Known::sha256`]); without one, as far as [`same`]
    /// and [`changed_since`] tell. An error: the place didn't answer, or stopped.
    pub(super) fn same(&self, at: &Path, h: &Here, v: &Version) -> io::Result<bool> {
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
            match self.known.sha256(at, h, self.stopped) {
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
pub(super) fn several<T: Send>(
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
        for n in 0..most.min(count) {
            let say = say.clone();
            let work = move || {
                let halted = || halt.load(Ordering::Relaxed);
                while !halted() {
                    let n = next.fetch_add(1, Ordering::Relaxed);
                    if n >= count || say.send((n, one(n, &halted))).is_err() {
                        break;
                    }
                }
            };
            // (No thread to be had: as many at once as there are.)
            match std::thread::Builder::new().spawn_scoped(threads, work) {
                Ok(_) => {}
                Err(e) if n == 0 => return Err(e),
                Err(_) => break,
            }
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
pub(crate) fn sha256_here(at: &Path, stopped: &dyn Fn() -> bool) -> io::Result<String> {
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

/// What a restore would do ([`look`](super::look)), or did ([`run`](super::run)).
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
pub(super) struct Todo {
    pub(super) preview: Preview,
    /// Fetched to their own paths.
    pub(super) fetch: Vec<(String, Version)>,
    /// Here with other content: (path, the copy's).
    pub(super) differing: Vec<(String, Version)>,
    /// Here as they are in the copy: fetched only if putting another aside took them away
    /// (a library's item goes with those attached to it).
    pub(super) same: Vec<(String, Version)>,
    /// Here only.
    pub(super) only_here: Vec<String>,
    /// Files of the copy (counted as missing) whose names this system can't hold: why.
    pub(super) unheld: Vec<(String, io::Error)>,
    /// The copy's readable index of a library, as of the day asked for, if it carries
    /// one (taken note of before the job's rules leave it out).
    pub(super) index: Option<Version>,
    /// What the copy keeps in the folder `.library` that the rules leave out: what a
    /// library's host may ask for after the files ([`Host::side_file`]).
    pub(super) side: BTreeMap<String, Version>,
}

/// The folder a library keeps its own files in ([`idn_library::META_DIR`]).
pub(super) const LIBRARY_DIR: &str = ".library/";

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

/// The most files one listing of a copy takes in, for the memory they need. (A store is held
/// to as many by its client.)
const LISTED_MOST: usize = 2_000_000;

/// The files under `dir` of `place`, those half sent left out; `stopped` ends it. More than
/// [`LISTED_MOST`]: an error.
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
        if out.len() >= LISTED_MOST {
            return Err(io::Error::other(format!(
                "{dir}: more than {LISTED_MOST} files: too many to look through"
            )));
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
        return Err(Code::NotFound.io(format_args!("no copy at {base}")));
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
pub(super) fn todo(
    place: &dyn Place,
    base: &str,
    target: &Path,
    filter: &Filter,
    as_of: Option<&str>,
    known: &Known,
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
    let local = here(target, filter)?;
    let alike = Alike {
        ignores_case: place.ignores_case(),
        // (Where sizes and times don't decide: those of one size told apart by content, many
        // at once.)
        by_content: if place.keeps_times() {
            None
        } else {
            let compared = Compared {
                place,
                base,
                // (The end of the day asked for, by this machine's clock, in the world's
                // seconds.)
                day_end: as_of
                    .and_then(crate::backup::days_since_1970)
                    .map(|d| ((d as i64 + 1) * 86_400 - local_ahead()).max(0) as u64),
                known,
                stopped,
            };
            let pairs = of_one_size(&copy, &local, place.ignores_case());
            Some(compared.same_of(target, &pairs)?)
        },
    };
    Ok(Todo {
        index,
        side,
        ..plan(copy, local, &alike)
    })
}

/// How a file of the copy and one here are told to be the same file ([`plan`]).
#[derive(Debug, Default)]
pub(super) struct Alike {
    /// The place takes two names that differ only in their letters' case for one.
    pub(super) ignores_case: bool,
    /// Whether a file here is the copy's of its size, by where the copy's is
    /// ([`Compared::same_of`], of the pairs [`of_one_size`] gives); `None`: the place keeps
    /// each file's own time, so size and time tell ([`same`]).
    pub(super) by_content: Option<HashMap<String, bool>>,
}

impl Alike {
    fn same(&self, h: &Here, v: &Version) -> bool {
        match &self.by_content {
            None => same(h, v, true),
            Some(told) => h.size == v.size && told.get(&v.at).is_some_and(|same| *same),
        }
    }
}

/// The files of `local` whose names the copy may have in another case only (a place that
/// takes the two for one, before the copy that names it anew): by their names in small
/// letters.
fn cased_names(
    copy: &BTreeMap<String, Version>,
    local: &BTreeMap<String, Here>,
) -> HashMap<String, String> {
    let new = local.keys().filter(|p| !copy.contains_key(*p));
    new.map(|p| (p.to_lowercase(), p.clone())).collect()
}

/// The files of `copy` that one of the same size here may be, each with that one (its path
/// and what is known of it): those [`plan`] asks about.
fn of_one_size<'a>(
    copy: &'a BTreeMap<String, Version>,
    local: &'a BTreeMap<String, Here>,
    ignores_case: bool,
) -> Vec<(&'a str, Here, &'a Version)> {
    let cased = if ignores_case {
        cased_names(copy, local)
    } else {
        HashMap::new()
    };
    copy.iter()
        .filter_map(|(path, v)| {
            let (name, h) = local
                .get_key_value(path)
                .or_else(|| local.get_key_value(cased.get(&path.to_lowercase())?))?;
            (h.size == v.size).then_some((name.as_str(), *h, v))
        })
        .collect()
}

/// What there is to do, from two lists alone: the files the copy has (`copy`) and those here
/// (`local`), each by its path. Nothing is read or asked for: what sizes and times don't
/// tell is in `alike`.
pub(super) fn plan(
    copy: BTreeMap<String, Version>,
    mut local: BTreeMap<String, Here>,
    alike: &Alike,
) -> Todo {
    let mut t = Todo::default();
    t.preview.here_files = local.len() as u64;
    let cased = if alike.ignores_case {
        cased_names(&copy, &local)
    } else {
        HashMap::new()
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
            && local.get(name).is_some_and(|h| alike.same(h, &v))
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
            Some(h) if alike.same(&h, &v) => {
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
    t
}

/// What a restore of the copy at `base` of `place` into `target` would do, as of the end
/// of the day `as_of` (`None`: as the copy is now). Nothing is changed anywhere.
pub(crate) fn look_through(
    place: &dyn Place,
    base: &str,
    target: &Path,
    filter: &Filter,
    as_of: Option<&str>,
    known: &Known,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Preview> {
    let mut t = todo(place, base, target, filter, as_of, known, stopped)?;
    if let Some(v) = &t.index {
        let index = read_json(place, &join(base, &v.at), stopped)?;
        t.preview.items = index.as_ref().map(items_of);
        t.preview.archived = index.as_ref().map_or(0, archived_of);
    }
    Ok(t.preview)
}

/// The largest index of a copy that is read: far more than any library's own. (It is held in
/// memory, and whoever may write to the place says how large it is.)
pub(crate) const INDEX_MOST: usize = 256 << 20;

/// The file at `at` of `place`, a copy's index, whole; `None`: not there. `paced` is told the
/// bytes of each piece, an error from it ends the read. One larger than `most` is an error,
/// and no more of it is held.
pub(crate) fn read_index(
    place: &dyn Place,
    at: &str,
    most: usize,
    paced: &mut dyn FnMut(usize) -> io::Result<()>,
) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    let got = place.read(at, &mut |b| {
        if bytes.len() + b.len() > most {
            return Err(idn_common::err::invalid_data(format!(
                "{at}: larger than an index may be ({} MiB)",
                most >> 20
            )));
        }
        bytes.extend_from_slice(b);
        paced(b.len())
    })?;
    Ok(got.map(|_| bytes))
}

/// The JSON file at `at` of `place` ([`read_index`]); `None`: not there.
pub(super) fn read_json(
    place: &dyn Place,
    at: &str,
    stopped: &dyn Fn() -> bool,
) -> io::Result<Option<Value>> {
    let got = read_index(place, at, INDEX_MOST, &mut |_| {
        if stopped() { Err(cut()) } else { Ok(()) }
    })?;
    got.map(|bytes| {
        serde_json::from_slice(&bytes)
            .map_err(|e| idn_common::err::invalid_data(format!("{at}: not read ({e})")))
    })
    .transpose()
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
