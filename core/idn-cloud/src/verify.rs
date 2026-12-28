//! A restore rehearsal ([`verify`]): the nightly copies in a remote read back without
//! restoring them, to show they are whole and readable.
//!
//! Each copy is a folder `FOLDER/JOB/MACHINE/current` ([`crate::backup`]); every one under
//! the plan's folder is checked (`FOLDER/sync`, which older versions wrote, left out), or
//! only those of one job or one machine ([`Only`]):
//!
//! - its files are listed;
//! - a copy carrying a library's index ([`READABLE_INDEX`], written just before each
//!   library copy) has the index fetched into a temporary file and read: every item it
//!   lists that the copy holds (not one of another indexed folder, `@NAME/…`, nor one an
//!   older version's index marks as not on that machine) must be there, of its size, and
//!   of its SHA-256 where the index knows it (of a recording's files the index knows the
//!   sizes alone: its sound files, which only grow, must not be shorter). An index that
//!   can't be fetched or read fails the copy;
//! - of two items whose names differ only in their letters' case, in a place that takes the
//!   two for one, the copy holds one: the other is told as not copied, not as missing, and
//!   doesn't fail the copy (its run warned of it);
//! - every file is read back whole (its hash worked out from its bytes): one that can't
//!   be read is `unreadable`. Without an index, the hash read is the one the remote keeps
//!   for its files where it keeps one cheaply ([`Place::kept_sums`]), and compared with it.
//!   In a place that notes each file's SHA-256 when it is put ([`Place::notes_sums`]: an S3
//!   store), with an index or without, what is read is compared with that: a file with none
//!   noted is `unnoted`, and fails the copy, as nothing says that its bytes are the ones sent.
//!   A file that a copy running meanwhile replaced or moved away isn't judged.
//!
//! A place that goes away under it is waited for ([`AWAY_MOST`], counted from the last that came
//! of it, so the wait for the answer that never came is a part of it); one that stays away ends the
//! check, saying so: the files not read then count as nothing, neither read nor unreadable.
//!
//! Every kind of location is read the same way, as a [`Place`]: a folder and an S3 store
//! with no rclone, the other kinds through the location's rclone, which reads the files back
//! itself ([`Place::read_sums`]).
//!
//! Nothing is written in the remote: the calls made only list and read. A stop is seen
//! within a tenth of a second.

use crate::backup::READABLE_INDEX;
use crate::own::{Limiter, case};
use crate::restore::{INDEX_MOST, copy_there, place_failed, read_index, with_place};
use crate::{Location, Storage};
use idn_common::backoff::Backoff;
use idn_rclone::path::join;
use idn_rclone::place::{
    Place, Sums, Trouble, on_its_way, stopped, told, trouble, wait_unless_stopped,
};
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// At most this many paths are named in each of a copy's lists (all are counted).
pub const NAMED_MOST: usize = 50;
/// How long a check waits for a place that went away, in all, before it ends: from the last
/// that came of it.
const AWAY_MOST: Duration = Duration::from_secs(60);
/// How long one request waits for a place that says nothing ([`Place::set_patience`]): a part
/// of [`AWAY_MOST`], so that it is asked again within that.
const SILENT_MOST: Duration = Duration::from_secs(20);
/// The first wait before it is asked again; each after it is twice as long, up to 15 s.
const AWAY_FIRST: Duration = Duration::from_secs(1);
/// How often one file is read when its read is cut.
const READ_TRIES: u32 = 3;
/// The folder beside the copies that older versions kept other files in: never a copy.
const OLD_SYNC_FOLDER: &str = "sync";

/// Which copies are checked: those of one job's folder, of one machine's folder ("": any).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Only {
    pub job: String,
    pub machine: String,
}

/// One copy, as found in the remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Found {
    /// Its job's folder's name (`library`, `site`, `recordings-voice`).
    pub job: String,
    /// Its machine's folder's name (`Stage PC (3fa9c1)`).
    pub machine: String,
    /// Its folder from the remote's top: `FOLDER/JOB/MACHINE`.
    pub folder: String,
}

/// How one copy did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyCheck {
    pub job: String,
    pub machine: String,
    /// Its folder from the remote's top (`FOLDER/JOB/MACHINE`; the files in its `current`).
    pub folder: String,
    /// It carries a library's index, checked against.
    pub index: bool,
    /// Files in the copy.
    pub files: u64,
    /// Files the index lists that the copy should hold.
    pub listed: u64,
    /// Files read back whole, and their bytes.
    pub checked: u64,
    pub bytes: u64,
    /// Files the index lists that aren't there.
    pub missing: Vec<String>,
    /// Files there of another size or hash than the index (or the remote) says.
    pub mismatched: Vec<String>,
    /// Files read whole that have no SHA-256 noted with them, in a place that notes each
    /// one's when it is put: whether they are what was sent can't be told.
    pub unnoted: Vec<String>,
    /// Files there that couldn't be read back.
    pub unreadable: Vec<String>,
    /// Files the index lists that aren't copied, as their name differs only in its letters'
    /// case from another's the place takes for the same: each with that other (a folder's
    /// ends in `/`). Not counted in `listed`.
    pub not_copied: Vec<(String, String)>,
    /// Why the copy couldn't be checked whole ("" it could): its listing refused, its
    /// index unreadable, the read-back failing, the place going away.
    pub error: String,
    /// The place went away under it: what kind of trouble, and its text.
    pub gone: Option<(Trouble, String)>,
}

impl CopyCheck {
    /// Whether the copy is whole and readable.
    pub fn ok(&self) -> bool {
        self.error.is_empty()
            && self.missing.is_empty()
            && self.mismatched.is_empty()
            && self.unnoted.is_empty()
            && self.unreadable.is_empty()
    }

    /// `{"job", "machine", "folder", "ok", "index", "files", "listed", "checked", "bytes",
    /// "missing", "mismatched", "unnoted", "unreadable", "missing_paths", "mismatched_paths",
    /// "unnoted_paths", "unreadable_paths", "not_copied", "not_copied_files": [{"path",
    /// "reason"}], "error"}`: the counts whole, at most [`NAMED_MOST`] paths each.
    pub fn to_json(&self) -> Value {
        let not_copied = self
            .not_copied
            .iter()
            .take(NAMED_MOST)
            .map(|(path, other)| {
                json!({"path": path, "reason":
                format!("not copied: its name differs only in case from {other}")})
            });
        let named = |l: &[String]| l.iter().take(NAMED_MOST).cloned().collect::<Vec<_>>();
        json!({"job": self.job, "machine": self.machine, "folder": self.folder,
            "ok": self.ok(), "index": self.index, "files": self.files, "listed": self.listed,
            "checked": self.checked, "bytes": self.bytes,
            "missing": self.missing.len(), "mismatched": self.mismatched.len(),
            "unnoted": self.unnoted.len(), "unreadable": self.unreadable.len(),
            "missing_paths": named(&self.missing),
            "mismatched_paths": named(&self.mismatched),
            "unnoted_paths": named(&self.unnoted),
            "unreadable_paths": named(&self.unreadable),
            "not_copied": self.not_copied.len(),
            "not_copied_files": not_copied.collect::<Vec<_>>(),
            "error": self.error})
    }
}

/// A whole check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub copies: Vec<CopyCheck>,
    /// When it began (Unix seconds), and how long it took (ms).
    pub started: u64,
    pub took_ms: u64,
    /// It was stopped before the end (what was checked till then is in `copies`).
    pub stopped: bool,
    /// Why it couldn't be done ("" it could): rclone not starting, the location refusing,
    /// no copy found; it went away before the end (what was checked till then is in
    /// `copies`).
    pub error: String,
    /// It went away before the end: what kind of trouble, and its text.
    pub gone: Option<(Trouble, String)>,
}

impl Report {
    /// Whether every copy found was checked and is whole and readable.
    pub fn ok(&self) -> bool {
        !self.stopped
            && self.error.is_empty()
            && !self.copies.is_empty()
            && self.copies.iter().all(CopyCheck::ok)
    }

    /// `{"ok", "started", "took_ms", "stopped", "error", "copies", "failed", "files",
    /// "checked", "bytes", "missing", "mismatched", "unnoted", "unreadable", "not_copied",
    /// "results": [each copy's CopyCheck::to_json]}`.
    pub fn to_json(&self) -> Value {
        let sum = |f: &dyn Fn(&CopyCheck) -> u64| self.copies.iter().map(f).sum::<u64>();
        json!({"ok": self.ok(), "started": self.started, "took_ms": self.took_ms,
            "stopped": self.stopped, "error": self.error,
            "copies": self.copies.len(),
            "failed": self.copies.iter().filter(|c| !c.ok()).count(),
            "files": sum(&|c| c.files), "checked": sum(&|c| c.checked),
            "bytes": sum(&|c| c.bytes),
            "missing": sum(&|c| c.missing.len() as u64),
            "mismatched": sum(&|c| c.mismatched.len() as u64),
            "unnoted": sum(&|c| c.unnoted.len() as u64),
            "unreadable": sum(&|c| c.unreadable.len() as u64),
            "not_copied": sum(&|c| c.not_copied.len() as u64),
            "results": self.copies.iter().map(CopyCheck::to_json).collect::<Vec<_>>()})
    }
}

/// The check was stopped.
#[derive(Debug, PartialEq, Eq)]
struct Halted;

/// [`Halted`] once `stop` is set.
fn go_on(stop: &AtomicBool) -> Result<(), Halted> {
    if stop.load(Ordering::Relaxed) {
        Err(Halted)
    } else {
        Ok(())
    }
}

/// The copies under `folder` of `location` (the plan's; as [`Only`] narrows them) read back,
/// at the location's speed, which it shares with what this machine sends meanwhile;
/// `progress` told (copies done, copies found, the copy now) before each. Ends promptly once
/// `stop` is set.
pub fn verify(
    storage: &Arc<Storage>,
    location: &Location,
    folder: &str,
    only: &Only,
    stop: &Arc<AtomicBool>,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> Report {
    let began = Instant::now();
    let started = idn_common::epoch::secs();
    let lost = |r: &Report| r.gone.clone().map(|(kind, text)| told(kind, text));
    let mut report = with_place(storage, location, stop, lost, |place, limit| {
        verify_place(place, limit, folder, only, stop, progress)
    })
    .unwrap_or_else(|e| Report {
        error: location.remote.hide(&format!("the location: {e}")),
        ..Default::default()
    });
    report.started = started;
    report.took_ms = began.elapsed().as_millis() as u64;
    report
}

/// [`verify`] of the copies in `place`, read at `limit`. The error: the place can't be listed.
fn verify_place(
    place: &dyn Place,
    limit: &Limiter,
    folder: &str,
    only: &Only,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(usize, usize, &str),
) -> io::Result<Report> {
    let mut report = Report::default();
    place.set_patience(SILENT_MOST);
    let folder = folder.trim_matches('/');
    let found = find_copies(place, folder, only, stop);
    if go_on(stop).is_err() {
        report.stopped = true;
        return Ok(report);
    }
    let copies = found?;
    if copies.is_empty() {
        report.error = format!(
            "no copy found under {}",
            if folder.is_empty() {
                "the location's top"
            } else {
                folder
            }
        );
    }
    for (n, c) in copies.iter().enumerate() {
        progress(n, copies.len(), &c.folder);
        match check_copy(place, limit, c, stop) {
            Ok(cc) => {
                report.gone.clone_from(&cc.gone);
                report.copies.push(cc);
                // (The others would each wait for it, to say the same.)
                if let Some((_, why)) = &report.gone {
                    report.error = format!("the location went away before the end: {why}");
                    break;
                }
            }
            Err(Halted) => {
                report.stopped = true;
                break;
            }
        }
    }
    Ok(report)
}

/// The copies under `folder` (`JOB/MACHINE` folders holding a `current`), as `only`
/// narrows them; [`OLD_SYNC_FOLDER`] left out.
pub(crate) fn find_copies(
    place: &dyn Place,
    folder: &str,
    only: &Only,
    stop: &AtomicBool,
) -> io::Result<Vec<Found>> {
    let dirs = |path: &str| {
        go_on(stop).map_err(|_| stopped())?;
        place.folders(path)
    };
    let mut out = Vec::new();
    for job in dirs(folder)? {
        if job == OLD_SYNC_FOLDER || (!only.job.is_empty() && job != only.job) {
            continue;
        }
        let in_job = join(folder, &job);
        for machine in dirs(&in_job)? {
            if !only.machine.is_empty() && machine != only.machine {
                continue;
            }
            let path = join(&in_job, &machine);
            if dirs(&path)?.iter().any(|d| d == "current") {
                out.push(Found {
                    job: job.clone(),
                    machine,
                    folder: path,
                });
            }
        }
    }
    Ok(out)
}

/// One copy checked ([`verify`]): every file read back whole, at `limit` where it is read
/// here; `Err` only when stopped.
fn check_copy(
    place: &dyn Place,
    limit: &Limiter,
    copy: &Found,
    stop: &AtomicBool,
) -> Result<CopyCheck, Halted> {
    go_on(stop)?;
    let mut cc = CopyCheck {
        job: copy.job.clone(),
        machine: copy.machine.clone(),
        folder: copy.folder.clone(),
        ..Default::default()
    };
    let current = join(&copy.folder, "current");
    // When something last came of the place.
    let heard = Cell::new(Instant::now());
    // Each file's size.
    let mut listed: BTreeMap<String, u64> = BTreeMap::new();
    let all = place.files(&current, &mut |e| {
        go_on(stop).map_err(|_| stopped())?;
        // (A file half written by a copy that was cut short is no file of the copy.)
        if !on_its_way(&e.path) {
            listed.insert(e.path, e.size);
        }
        heard.set(Instant::now());
        Ok(())
    });
    go_on(stop)?;
    // Whether the place is away, and not only what `e` was met with refused.
    let away = |e: &io::Error| may_be_away(e) && copy_there(place, &copy.folder).is_err();
    let lost = |e: &io::Error| Some((trouble(e), e.to_string()));
    if let Err(e) = all {
        cc.gone = if away(&e) { lost(&e) } else { None };
        cc.error = format!("its files can't be listed: {e}");
        return Ok(cc);
    }
    heard.set(Instant::now());
    cc.files = listed.len() as u64;
    // Read at the limit, a stop seen within a tenth of a second.
    let paced = |n: usize| {
        if wait_unless_stopped(limit.owe(n as u64), stop) {
            heard.set(Instant::now());
            Ok(())
        } else {
            Err(stopped())
        }
    };
    let mut errors = Vec::new();
    let mut failed = None;
    let mut index = None;
    // The hash the remote keeps for each file, and its kind: looked at when there is no
    // index to go by.
    let mut kept: Option<(String, Sums)> = None;
    if listed.contains_key(READABLE_INDEX) {
        cc.index = true;
        let at = join(&current, READABLE_INDEX);
        let got = read_index(place, &at, INDEX_MOST, &mut &paced).and_then(|bytes| match bytes {
            Some(bytes) => index_items(&bytes),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "not there")),
        });
        match got {
            Ok(items) => index = Some(items),
            Err(e) => {
                errors.push(format!("its index ({READABLE_INDEX}) can't be read: {e}"));
                failed = Some(e);
            }
        }
    } else {
        match place.kept_sums(&current) {
            Ok(k) => kept = k,
            Err(e) => {
                errors.push(format!("its files' hashes can't be listed: {e}"));
                failed = Some(e);
            }
        }
    }
    go_on(stop)?;
    // (Each file would be waited for anew.)
    if let Some(e) = failed.filter(may_be_away)
        && !there_again(place, &copy.folder, stop, heard.get() + AWAY_MOST)?
    {
        cc.gone = lost(&e);
        cc.error = errors.join("; ");
        return Ok(cc);
    }
    heard.set(Instant::now());
    let kind = kept.as_ref().map_or("sha256", |(k, _)| k.as_str());
    let (back, same_kind) = match place.read_sums(&current, kind) {
        Ok(Some(sums)) => {
            let back = Back {
                sums,
                ..Default::default()
            };
            (back, true)
        }
        Ok(None) => (
            read_back(
                place,
                &copy.folder,
                &listed,
                &paced,
                &heard,
                stop,
                AWAY_MOST,
            )?,
            kind == "sha256",
        ),
        Err(e) => {
            errors.push(format!("its files can't be read back: {e}"));
            let back = Back {
                gone: away(&e).then_some(e),
                ..Default::default()
            };
            (back, false)
        }
    };
    go_on(stop)?;
    let Back {
        sums,
        changed,
        unread,
        noted,
        unnoted,
        gone,
    } = back;
    if let Some(e) = &gone {
        cc.gone = lost(e);
        if errors.is_empty() {
            errors.push(format!("not all its files were read back: {e}"));
        }
    }
    // What can be judged: not a file a copy running meanwhile replaced, nor, the place gone,
    // one that wasn't read.
    let judged = |p: &str| {
        !changed.contains(p) && (gone.is_none() || sums.contains_key(p) || unread.contains(p))
    };
    // (An index names files by their own paths, in a place that may have them in another case.)
    if let Some(items) = &mut index {
        items.retain(|i| judged(&i.path) && (gone.is_none() || listed.contains_key(&i.path)));
    }
    if let Some(items) = &mut index
        && items.iter().any(|i| !listed.contains_key(&i.path))
        && place.ignores_case()
    {
        cc.not_copied = as_named_there(items, &listed);
    }
    listed.retain(|p, _| judged(p));
    let kept = if place.notes_sums() {
        Some(noted)
    } else {
        kept.filter(|_| same_kind).map(|(_, s)| s)
    };
    cc.unnoted = unnoted.into_iter().collect();
    compare(&mut cc, &listed, index.as_deref(), &sums, kept.as_ref());
    cc.error = errors.join("; ");
    Ok(cc)
}

/// Whether `e` may be the place gone: it fails, or a folder of it isn't there.
fn may_be_away(e: &io::Error) -> bool {
    place_failed(e) || trouble(e) == Trouble::NotThere
}

/// What came of reading a copy's files back ([`read_back`]).
#[derive(Debug, Default)]
struct Back {
    /// The hash of each that was read whole.
    sums: Sums,
    /// Those that aren't there any more as they were listed: a copy made meanwhile.
    changed: BTreeSet<String>,
    /// Those that are there and couldn't be read.
    unread: BTreeSet<String>,
    /// The SHA-256 noted with each that was read whole, in a place that notes them.
    noted: Sums,
    /// Those read whole there that have none noted.
    unnoted: BTreeSet<String>,
    /// The place went away before the end, and stayed away.
    gone: Option<io::Error>,
}

/// Each file of `listed` (path, size) of the copy in `folder` read whole, `paced` told each
/// piece and noting in `heard` when it came. A place that goes away is waited for, `most` in all
/// each time, counted from then. (Each file left was called unreadable then, with the copy as
/// good as ever.)
fn read_back(
    place: &dyn Place,
    folder: &str,
    listed: &BTreeMap<String, u64>,
    paced: &dyn Fn(usize) -> io::Result<()>,
    heard: &Cell<Instant>,
    stop: &AtomicBool,
    most: Duration,
) -> Result<Back, Halted> {
    let current = join(folder, "current");
    let notes = place.notes_sums();
    let mut back = Back::default();
    for (path, size) in listed {
        let at = join(&current, path);
        let mut tries = 1;
        loop {
            let mut sha = ring::digest::Context::new(&ring::digest::SHA256);
            let mut came = 0u64;
            // (Asked before the file is read, and failing as the read does.)
            let mut noted = None;
            let asked = match notes {
                true => place.kept_sha256(&at).map(|n| noted = n),
                false => Ok(()),
            };
            let mut sink = |b: &[u8]| {
                // (Not the file listed, whatever follows: one without end was read for ever.)
                came += b.len() as u64;
                if came > *size {
                    return Err(idn_common::err::invalid_data("more came than was listed"));
                }
                sha.update(b);
                paced(b.len())
            };
            let read = asked.and_then(|()| place.read(&at, &mut sink));
            go_on(stop)?;
            let again = match read {
                Ok(n) if n == Some(*size) => {
                    heard.set(Instant::now());
                    let sum = idn_common::hex::hex(sha.finish().as_ref());
                    let same = |n: &String| n.eq_ignore_ascii_case(&sum);
                    // (Another file put there since it was asked: not judged.)
                    if notes
                        && !noted.as_ref().is_some_and(same)
                        && place.kept_sha256(&at).is_ok_and(|now| now != noted)
                    {
                        back.changed.insert(path.clone());
                        break;
                    }
                    if let Some(n) = noted {
                        back.noted.insert(path.clone(), n);
                    } else if notes {
                        back.unnoted.insert(path.clone());
                    }
                    back.sums.insert(path.clone(), sum);
                    break;
                }
                Err(e) if may_be_away(&e) => {
                    if !there_again(place, folder, stop, heard.get() + most)? {
                        back.gone = Some(e);
                        return Ok(back);
                    }
                    heard.set(Instant::now());
                    // (This file alone refused: no use in asking for it again.)
                    trouble(&e) != Trouble::Refused
                }
                _ => false,
            };
            if again && tries < READ_TRIES {
                tries += 1;
                continue;
            }
            // (Looked at now: it may not be the file that was listed.)
            match place.size(&at) {
                Ok(n) if n != Some(*size) => back.changed.insert(path.clone()),
                _ => back.unread.insert(path.clone()),
            };
            break;
        }
    }
    Ok(back)
}

/// Whether the copy in `folder` can be listed, asked at least once, and again with growing
/// waits until `until`. No request waits past that for a place that says nothing, where the
/// place can be told so. (The read cut off had waited its minute, and so did each look.)
fn there_again(
    place: &dyn Place,
    folder: &str,
    stop: &AtomicBool,
    until: Instant,
) -> Result<bool, Halted> {
    let left = || until.saturating_duration_since(Instant::now());
    let mut waits = Backoff::new(AWAY_FIRST, Duration::from_secs(15));
    loop {
        place.set_patience(left().min(SILENT_MOST));
        if copy_there(place, folder).is_ok() {
            place.set_patience(SILENT_MOST);
            return Ok(true);
        }
        go_on(stop)?;
        if !wait_unless_stopped(waits.next().min(left()), stop) {
            return Err(Halted);
        }
        if left().is_zero() {
            return Ok(false);
        }
    }
}

/// A file a library's index says its copy should hold.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Indexed {
    path: String,
    /// Its size, where the index is sure of it (a recording's files may have changed since).
    size: Option<u64>,
    /// The least it can be: a recording's sound file only grows.
    least: u64,
    sha256: Option<String>,
}

/// The files a library's readable index (`{"items": [{"path", "size", "sha256"}, …], …}`)
/// says its copy holds: not those of another indexed folder (`@NAME/…`), nor those an
/// older version's index marks as not held on its machine (`"away": true`), nor those
/// `archived`, whose files are in the library's bucket (each was called missing, and the
/// copy not whole). An item that is a recording is a folder: each of its `files`
/// (`{"file", "size", …}`) is looked for in it, not the folder as a file (which called every
/// recording kept in a library missing). The index is written before the copy is made, and a
/// recording may go on meanwhile: its sound files may be longer than listed, never shorter,
/// and its other files (its markers, its edits) of any size. No SHA-256 is listed for them.
fn index_items(bytes: &[u8]) -> io::Result<Vec<Indexed>> {
    let v: Value = serde_json::from_slice(bytes)
        .map_err(|e| idn_common::err::invalid_data(format!("not JSON: {e}")))?;
    let items = v["items"]
        .as_array()
        .ok_or_else(|| idn_common::err::invalid_data("no list of items in it"))?;
    let mut out = Vec::new();
    let held = |x: &&Value| x["away"] != true && x["archived"].is_null();
    for x in items.iter().filter(held) {
        let Some(path) = x["path"].as_str() else {
            continue;
        };
        if path.is_empty() || path.starts_with('@') {
            continue;
        }
        if x["kind"] == "recording" {
            let files = x["files"].as_array().into_iter().flatten();
            out.extend(files.filter_map(|f| {
                let file = f["file"].as_str()?;
                let sound = Path::new(file)
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("wav"));
                Some(Indexed {
                    path: join(path, file),
                    size: None,
                    least: f["size"].as_u64().filter(|_| sound).unwrap_or(0),
                    sha256: None,
                })
            }));
            continue;
        }
        out.push(Indexed {
            path: path.to_owned(),
            size: Some(x["size"].as_u64().unwrap_or(0)),
            least: 0,
            // (One just moved: its SHA-256 was still to be checked, so says nothing.)
            sha256: x["sha256"]
                .as_str()
                .filter(|s| !s.is_empty() && x["unsettled"] != true)
                .map(str::to_ascii_lowercase),
        });
    }
    Ok(out)
}

/// Each of `items` that `listed` has only in a folder named in another case taken for that
/// one, in a place that takes both names for one: a folder there may keep the name it was
/// made with. The file's own name has to be the same. The items the copy leaves out for
/// another's sake ([`case::clashes`]) are taken from `items` and returned, each with that
/// other.
fn as_named_there(
    items: &mut Vec<Indexed>,
    listed: &BTreeMap<String, u64>,
) -> Vec<(String, String)> {
    let name = |p: &str| p.rsplit('/').next().map(str::to_owned);
    let folded: BTreeMap<String, &String> = listed.keys().map(|p| (p.to_lowercase(), p)).collect();
    let paths: BTreeSet<String> = items.iter().map(|i| i.path.clone()).collect();
    let clashes = case::clashes(paths.iter().map(String::as_str));
    // The files there that are an item's, by their paths: that item's.
    let exact = paths.iter().filter(|p| listed.contains_key(*p));
    let mut held: BTreeMap<&str, &str> = exact.map(|p| (p.as_str(), p.as_str())).collect();
    // What each item is there, or the one it gives way to (in byte order, as a copy does).
    let mut there: BTreeMap<&str, &String> = BTreeMap::new();
    let mut left_out: BTreeMap<&str, String> = BTreeMap::new();
    for path in paths.iter().filter(|p| !listed.contains_key(*p)) {
        let at = folded.get(&path.to_lowercase()).copied();
        if let Some(at) = at.filter(|a| held.contains_key(a.as_str())) {
            left_out.insert(path, held[at.as_str()].to_owned());
        } else if let Some(at) = at.filter(|a| name(a) == name(path)) {
            held.insert(at, path);
            there.insert(path, at);
        } else if let Some((part, other)) = clashes.get(path.as_str()) {
            let end = if part.len() < path.len() { "/" } else { "" };
            left_out.insert(path, format!("{other}{end}"));
        }
    }
    items.retain(|i| !left_out.contains_key(i.path.as_str()));
    for it in items {
        if let Some(at) = there.get(it.path.as_str()) {
            it.path = (*at).clone();
        }
    }
    let out = left_out.into_iter();
    out.map(|(path, other)| (path.to_owned(), other)).collect()
}

/// A copy's files (`listed`, each with its size) against what was read back (`sums`) and its
/// index, if it has one: counted and named into `cc`. `kept`: the hashes the remote keeps
/// for them, of the kind read, compared with those.
fn compare(
    cc: &mut CopyCheck,
    listed: &BTreeMap<String, u64>,
    index: Option<&[Indexed]>,
    sums: &Sums,
    kept: Option<&Sums>,
) {
    let mut mismatched = BTreeSet::new();
    let mut unreadable = BTreeSet::new();
    let mut missing = BTreeSet::new();
    for (p, size) in listed {
        match sums.get(p) {
            Some(h) => {
                cc.checked += 1;
                cc.bytes += size;
                if kept
                    .and_then(|k| k.get(p))
                    .is_some_and(|k| !k.eq_ignore_ascii_case(h))
                {
                    mismatched.insert(p.clone());
                }
            }
            None => {
                unreadable.insert(p.clone());
            }
        }
    }
    for it in index.into_iter().flatten() {
        cc.listed += 1;
        let Some(size) = listed.get(&it.path) else {
            missing.insert(it.path.clone());
            continue;
        };
        let other_hash = it
            .sha256
            .as_deref()
            .zip(sums.get(&it.path))
            .is_some_and(|(want, got)| !want.eq_ignore_ascii_case(got));
        if it.size.is_some_and(|s| s != *size) || *size < it.least || other_hash {
            mismatched.insert(it.path.clone());
        }
    }
    cc.missing = missing.into_iter().collect();
    cc.mismatched = mismatched.into_iter().collect();
    cc.unreadable = unreadable.into_iter().collect();
}

#[cfg(test)]
mod tests;
