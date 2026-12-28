//! The one order files are copied in, whatever the destination is: what
//! [`crate::backup`] does through a [`Place`] ([`sync`], [`prune`]). A folder and an S3 store
//! are reached with no rclone program; for the other kinds each file sent or moved is a call
//! to rclone.
//!
//! What is left in the destination is the same for all: `…/current/…` the files under
//! their real names, `…/removed/YYYY-MM-DD/HHMMSS/…` what a run replaced or deleted.
//!
//! - A file is sent when the destination has none of its name, or one of another size
//!   or time. Most places keep each file's time; an S3 store doesn't, so what was sent is
//!   remembered here ([`Sent`]) and, for a file not remembered, the store's copy counts
//!   as the same when it has the size and was put there no earlier than the file was
//!   last changed.
//! - A file renamed here isn't sent again to a store that copies one itself ([`copies`]): the
//!   store makes the new one from the one under the old path, which then goes as one deleted.
//! - What is replaced goes to the run's `removed` folder once the new file is whole in the
//!   destination ([`Place::replace`]), and what was deleted here at the end, once every file
//!   was sent: a run ended at any point leaves each file's old or new version in
//!   `current`. Where a destination was gone between the two moves of a file, the next run
//!   gives the new one its name before anything else.
//! - A file whose name changed only in its letters' case, in a destination that takes both
//!   names for one ([`Place::ignores_case`]), isn't sent again: the copy is given the new
//!   name there ([`rename_case`]). So is a folder ([`rename_folder_case`]), last of all, once
//!   nothing is sent into it any more; one that can't be given it there keeps the name it was
//!   made with, and is told ([`Progress::old_folders`]).
//! - Of two names here that differ only so, such a place holds one: the first in byte order
//!   is copied, the other passed over and named ([`Progress::clashes`]).
//! - A run cut short leaves a file half sent: in a folder one named `NAME.RANDOM.partial`
//!   ([`on_its_way`]; a file of the source whose name only ends so is copied as any), in a
//!   store an upload not ended, whose parts it keeps and charges for. The next run of the
//!   same copy removes its files at once (no other run of it goes on: a machine makes one
//!   copy at a time, and a run ends once none of its files is on its way); those of every
//!   copy nothing came to for [`crate::Rules::leftover_hours`] are removed as a round begins
//!   ([`clear_leftovers`]).
//! - Links and special files aren't copied; what the job leaves out ([`Filter`]) is
//!   neither sent nor, when the destination has it, removed.
//! - A file whose name a copy can't keep (not UTF-8, or with a `\` in it) is passed over
//!   and named ([`Progress::skipped`]); the others are copied.
//! - A file that is here but whose details can't be read is neither sent nor taken for
//!   deleted: the others are sent, nothing is moved away, and the run fails naming it.
//! - A folder that lost all, or more than a share, of the files its copy has is taken for
//!   a disk that isn't there, not for a cleaned-out folder: the run fails, and the copy
//!   stays as it was ([`held_back`]). Files a library keeps in its bucket alone aren't lost.

pub(crate) mod ages;
pub(crate) mod case;
pub(crate) mod copies;
pub(crate) mod filter;

use crate::backup::HOLD_BACK_MIN_FILES;
pub(crate) use ages::Ages;
use copies::{Brought, Copies, Gone};
pub(crate) use filter::Filter;
use idn_common::sync::LockOk as _;
use idn_rclone::path::{join, under};
use idn_rclone::place::{
    Entry, Place, PutAs, Trouble, folder_on_its_way, on_its_way, rename_case, rename_folder_case,
    replaced_by, told, trouble,
};
use idn_rclone::walk::{Found, device_of, walk};
pub(crate) use idn_storage::Limiter;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

/// What a copy has done so far, told to its caller at every look ([`sync`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Progress {
    /// Bytes sent, of whole files and of those on their way.
    pub bytes: u64,
    /// Files sent whole.
    pub files: u64,
    /// Files the store copied itself instead ([`copies`]), and their bytes, which weren't sent.
    pub copied: u64,
    pub copied_bytes: u64,
    /// The largest file on its way: its path, its size and the speed it goes at (bytes
    /// a second).
    pub flight: Option<(String, u64, f64)>,
    /// Files (a folder, whole, ending in `/`) not copied because the copy can't keep
    /// their names, as they can be shown.
    pub skipped: Vec<String>,
    /// Files and folders (ending in `/`) not copied because their name differs only in its
    /// letters' case from another's, with that other: the place takes the two for one.
    pub clashes: Vec<(String, String)>,
    /// Folders whose name changed here only in its letters' case that keep the old one in the
    /// copy, by that one.
    pub old_folders: Vec<String>,
}

/// Why a copy ended before it was done.
#[derive(Debug)]
pub(crate) enum End {
    /// Its caller ended it at a look, with the caller's own reason.
    Cut,
    /// It failed.
    Failed(io::Error),
}

impl From<io::Error> for End {
    fn from(e: io::Error) -> End {
        End::Failed(e)
    }
}

/// What was sent to a store that keeps no file times: each file's size and time when it
/// went, kept in a file of this machine's between runs. Lost, the copy still works: a
/// file is then sent again only when the store's copy is older than it or of another
/// size.
#[derive(Debug, Default)]
pub(crate) struct Sent {
    file: PathBuf,
    files: HashMap<String, (u64, u64)>,
    unsaved: usize,
    /// A save failed, and the log says so.
    said: bool,
}

impl Sent {
    /// What `file` holds (nothing when it isn't there or can't be read).
    pub(crate) fn load(file: &Path) -> Sent {
        let files = std::fs::read(file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .and_then(|v| {
                Some(
                    v["files"]
                        .as_object()?
                        .iter()
                        .filter_map(|(k, v)| Some((k.clone(), (v[0].as_u64()?, v[1].as_u64()?))))
                        .collect(),
                )
            })
            .unwrap_or_default();
        Sent {
            file: file.to_owned(),
            files,
            unsaved: 0,
            said: false,
        }
    }

    fn save(&mut self) {
        self.unsaved = 0;
        let v = json!({"files": self.files.iter()
            .map(|(k, (s, m))| (k.clone(), json!([s, m])))
            .collect::<serde_json::Map<String, Value>>()});
        if let Err(e) = idn_common::fsutil::write_quick(&self.file, v.to_string())
            && !self.said
        {
            self.said = true;
            idn_open_protocol::log::log(&format!(
                "backup: what was sent can't be noted (files may be sent again): {}: {e}",
                self.file.display()
            ));
        }
    }

    fn put(&mut self, path: &str, size: u64, modified: u64) {
        self.files.insert(path.to_owned(), (size, modified));
        self.unsaved += 1;
        // (Written now and then: a run cut short remembers most of what it sent.)
        if self.unsaved >= 200 {
            self.save();
        }
    }
}

/// How often, at most, a copy's caller is asked whether to go on while files are on their
/// way.
const LOOK_EVERY: Duration = Duration::from_millis(500);
/// The longest a file waiting for the speed limit goes without seeing that the copy is cut.
const CUT_STEP: Duration = Duration::from_millis(100);

/// The files a copy has on their way, each handled on a thread of its own.
#[derive(Default)]
struct Flights {
    /// The copy is cut: each ends as soon as it can.
    cut: AtomicBool,
    /// Those being sent, by their numbers.
    sent: Mutex<HashMap<usize, Flight>>,
}

#[derive(Clone)]
struct Flight {
    path: String,
    size: u64,
    sent: u64,
    began: Instant,
}

impl Flights {
    fn is_cut(&self) -> bool {
        self.cut.load(Ordering::Relaxed)
    }

    /// `look` asked with `progress` (of whole files) and what is on its way: whether the
    /// copy is cut, now or before.
    fn look(&self, progress: &mut Progress, look: &mut dyn FnMut(&Progress) -> bool) -> bool {
        let whole = progress.bytes;
        {
            let sent = self.sent.lock_ok();
            progress.bytes += sent.values().map(|f| f.sent).sum::<u64>();
            progress.flight = sent.values().max_by_key(|f| f.size).map(|f| {
                let secs = f.began.elapsed().as_secs_f64().max(0.001);
                (f.path.clone(), f.size, f.sent as f64 / secs)
            });
        }
        if look(progress) {
            self.cut.store(true, Ordering::Relaxed);
        }
        progress.bytes = whole;
        progress.flight = None;
        self.is_cut()
    }
}

/// `count` files handled by `one` (each by its number, in order), up to `most` at once;
/// `ended` is told how each did, and says whether to begin more. `look` is asked before each
/// and every [`LOOK_EVERY`] ([`Flights::look`]). Returns once none is on its way: whether the
/// copy was cut.
fn at_once(
    mut most: usize,
    count: usize,
    progress: &mut Progress,
    look: &mut dyn FnMut(&Progress) -> bool,
    one: &(dyn Fn(usize, &Flights) -> io::Result<()> + Sync),
    ended: &mut dyn FnMut(usize, io::Result<()>, &mut Progress) -> bool,
) -> bool {
    let flights = Flights::default();
    let flights = &flights;
    std::thread::scope(|threads| {
        let (say, heard) = mpsc::channel();
        let (mut next, mut busy, mut more) = (0, 0, true);
        let mut last = Instant::now();
        loop {
            while more && !flights.is_cut() && busy < most.max(1) && next < count {
                last = Instant::now();
                if flights.look(progress, look) {
                    break;
                }
                let (n, say) = (next, say.clone());
                let began = std::thread::Builder::new().spawn_scoped(threads, move || {
                    let done = catch_unwind(AssertUnwindSafe(|| one(n, flights)));
                    let done = done.unwrap_or_else(|_| Err(io::Error::other("broke off")));
                    let _ = say.send((n, done));
                });
                match began {
                    Ok(_) => {
                        next += 1;
                        busy += 1;
                    }
                    // (No thread to be had: as many at once as run now, this one after them.)
                    Err(_) if busy > 0 => most = busy,
                    Err(e) => {
                        let e = io::Error::new(e.kind(), format!("no thread to send it: {e}"));
                        ended(n, Err(e), progress);
                        more = false;
                    }
                }
            }
            if busy == 0 {
                return flights.is_cut();
            }
            match heard.recv_timeout(LOOK_EVERY.saturating_sub(last.elapsed())) {
                Ok((n, done)) => {
                    busy -= 1;
                    flights.sent.lock_ok().remove(&n);
                    match done {
                        // (The place was told to stop before a look saw it.)
                        Err(e) if trouble(&e) == Trouble::Stopped => {
                            flights.cut.store(true, Ordering::Relaxed);
                        }
                        Err(_) if flights.is_cut() => {}
                        done => more &= ended(n, done, progress),
                    }
                }
                Err(_) => {
                    last = Instant::now();
                    if !flights.is_cut() {
                        flights.look(progress, look);
                    }
                }
            }
        }
    })
}

/// The folder `source` copied into `base/current` of `place`, leaving out what `filter`
/// names: new and changed files sent, what they replace and what is no longer in
/// `source` moved to `base/removed/STAMP`. At most `limit` a second. `copies`: the store's
/// own, for files renamed here; `None`: they are sent.
///
/// `look` is called between files and, while some are on their way, every half second at
/// most, with what was done so far: `true` from it ends the copy ([`End::Cut`]).
///
/// A file that can't be sent doesn't end the copy: the others are sent, and the copy
/// then fails with the first such error and how many there were. One that vanished
/// before it was read is not an error. One whose name the copy can't keep is passed over
/// ([`Progress::skipped`]), and so is one the place would take for another
/// ([`Progress::clashes`]). A `source` without too many of the files its copy has
/// ([`held_back`], `hold_back` its share in percent) fails the copy: nothing is sent and
/// nothing moved away.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sync(
    place: &dyn Place,
    copies: Option<&Copies>,
    limit: &Limiter,
    source: &Path,
    filter: &Filter,
    base: &str,
    stamp: &str,
    hold_back: u32,
    sent: &mut Sent,
    look: &mut dyn FnMut(&Progress) -> bool,
) -> Result<(), End> {
    let current = join(base, "current");
    let removed = join(&join(base, "removed"), stamp);
    let mut progress = Progress::default();
    if look(&progress) {
        return Err(End::Cut);
    }
    // (Taken for a place that tells `A` from `a`, a file renamed so was moved away after it
    // was sent.)
    place.known()?;
    let device = std::fs::metadata(source).ok().and_then(|m| device_of(&m));
    let Here {
        files: local,
        skipped,
        unread,
    } = files_here(source, filter)?;
    progress.skipped = skipped;
    // What the destination has now.
    let mut there: HashMap<String, (u64, u64)> = HashMap::new();
    let mut leftovers: Vec<Entry> = Vec::new();
    let mut finished = false;
    loop {
        // (Folders a run cut short left between two names.)
        let mut between: BTreeSet<String> = BTreeSet::new();
        let listed = place.files(&current, &mut |e| {
            if let Some(dir) = folder_on_its_way(&e.path).filter(|d| !between.contains(*d)) {
                between.insert(dir.to_owned());
            }
            if on_its_way(&e.path) {
                leftovers.push(e);
            } else {
                there.insert(e.path, (e.size, e.modified));
            }
            Ok(())
        });
        match listed {
            Err(e) if trouble(&e) == Trouble::Stopped => return Err(End::Cut),
            other => other?,
        }
        // (One of that name here is a folder like any other.)
        between.retain(|d| !local.iter().any(|f| is_in(&f.path, d)));
        if finished || between.is_empty() {
            break;
        }
        for dir in &between {
            match finish_folder(place, &current, &removed, dir, &mut || look(&progress)) {
                Err(e) if trouble(&e) == Trouble::Stopped => return Err(End::Cut),
                done => done?,
            }
        }
        // What is there now is listed again.
        finished = true;
        there.clear();
        leftovers.clear();
    }
    let exact = place.keeps_times();
    let ignores_case = place.ignores_case();
    // (A file half written by a run that was cut short; or a whole one, the destination gone
    // just before it took its name, the old one moved away already or itself on the way to a
    // name in another case. That one is never removed: it may be the only copy.)
    for l in leftovers {
        let at = join(&current, &l.path);
        let taken = |path: &str| {
            let lower = path.to_lowercase();
            there.contains_key(path)
                || (ignores_case && there.keys().any(|p| p.to_lowercase() == lower))
        };
        let Some(path) = replaced_by(&l.path).filter(|p| !taken(p)) else {
            let _ = place.remove(&at);
            continue;
        };
        let wanted = exact
            && local
                .binary_search_by(|f| f.path.as_str().cmp(path))
                .is_ok_and(|n| {
                    local[n].size == l.size && l.modified.abs_diff(local[n].modified) <= 1
                });
        if !wanted {
            let _ = place.rename(&at, &join(&removed, path));
        } else if place.rename(&at, &join(&current, path)).is_ok() {
            there.insert(path.to_owned(), (l.size, l.modified));
        }
    }
    if look(&progress) {
        return Err(End::Cut);
    }
    // (What is here and can't be read now isn't gone.)
    there.retain(|p, _| !unread.iter().any(|(u, _)| p == u || is_in(p, u)));
    let time_of = |path: &str, modified: u64| {
        if exact {
            Some(modified)
        } else {
            sent.files.get(path).map(|(_, m)| *m)
        }
    };
    held_back(source, &local, &there, filter, hold_back, &time_of)?;
    // (A file whose name changed only in its letters' case is one with its copy, where the
    // place takes the two for one: else the copy just sent would be moved away as gone.)
    let folded: HashMap<String, String> = if ignores_case {
        let each = there.keys();
        each.map(|p| (p.to_lowercase(), p.clone())).collect()
    } else {
        HashMap::new()
    };
    // The folders there, and the files here the place would take for others here (one was
    // sent over the other, run after run).
    let (folders, clashes) = if ignores_case {
        let paths = local.iter().map(|f| f.path.as_str());
        (case::Folders::of(there.keys()), case::clashes(paths))
    } else {
        Default::default()
    };
    progress.clashes = case::told(&clashes);
    let local = local
        .iter()
        .filter(|f| !clashes.contains_key(f.path.as_str()));
    let local: Vec<&Entry> = local.collect();
    let here: HashSet<&str> = local.iter().map(|f| f.path.as_str()).collect();
    // What is to be sent, its name there meanwhile, and whether one there has it, to be
    // replaced.
    let mut todo: Vec<(&Entry, String, bool)> = Vec::new();
    // What is there under a name in another case: that name, and the one it is to have.
    let mut cased: Vec<(String, String)> = Vec::new();
    // The folders there named in another case, each with the name it is to have.
    let mut old_folders: BTreeMap<String, String> = BTreeMap::new();
    for &f in &local {
        // (Never one that is a file here itself.)
        let twin = folded
            .get(&f.path.to_lowercase())
            .filter(|p| !here.contains(p.as_str()));
        let at = twin.unwrap_or(&f.path);
        let had = there.remove(at);
        // Its name there until the folders are named anew.
        let mut name = at.clone();
        if had.is_none() && ignores_case {
            name = folders.placed(&f.path);
        } else if had.is_some() && twin.is_some() {
            sent.files.remove(at);
            // (In the folder as it is named there: a move of a file doesn't rename that.)
            name = format!("{}{}", folder_of(at), &f.path[folder_of(&f.path).len()..]);
            if name != *at {
                cased.push((at.clone(), name.clone()));
            }
        }
        case::renames(&name, &f.path, &mut old_folders);
        let same = had.is_some_and(|(size, modified)| {
            size == f.size
                && if exact {
                    modified.abs_diff(f.modified) <= 1
                } else {
                    match sent.files.get(&f.path) {
                        Some(s) => *s == (f.size, f.modified),
                        None => modified >= f.modified,
                    }
                }
        });
        if !same {
            let to = if had.is_some() { at.clone() } else { name };
            todo.push((f, to, had.is_some()));
        } else if !exact && !sent.files.contains_key(&f.path) {
            sent.put(&f.path, f.size, f.modified);
        }
    }
    // What a file to be sent may be copied from, in the store.
    let gone = copies.map(|copies| {
        let files = there.iter().filter(|(p, _)| !filter.excludes(p));
        let files = files.map(|(p, (size, _))| (p.as_str(), *size, sent.files.get(p).map(|s| s.1)));
        (copies, Gone::of(&current, files))
    });
    // Those the store copied, by their numbers.
    let by_store: Mutex<HashSet<usize>> = Mutex::default();
    let mut errors: Vec<String> = Vec::new();
    // What kind of trouble the first of them is: whether it is the place's.
    let mut first = Trouble::Other;
    let send = |n: usize, flights: &Flights| {
        let (f, to, had) = &todo[n];
        let mut flight = Flight {
            path: f.path.clone(),
            size: f.size,
            sent: 0,
            began: Instant::now(),
        };
        let mut moved = |so_far: u64, size: u64| {
            // (What the speed limit asks, waited in steps: a cut is never seen late.)
            let mut wait = limit.owe(so_far.saturating_sub(flight.sent));
            (flight.sent, flight.size) = (so_far, size);
            flights.sent.lock_ok().insert(n, flight.clone());
            while !flights.is_cut() {
                if wait.is_zero() {
                    return true;
                }
                let step = wait.min(CUT_STEP);
                std::thread::sleep(step);
                wait -= step;
            }
            false
        };
        let from = under(source, &f.path);
        let with = PutAs {
            modified: Some(f.modified),
            content_type: "application/octet-stream",
            // (What a restore from a store tells a file here from its copy by.)
            sum: true,
            ..Default::default()
        };
        let to = join(&current, to);
        let keep = had.then(|| join(&removed, &f.path));
        let brought = match &gone {
            Some((copies, gone)) => {
                let stop = || flights.is_cut();
                copies.bring(place, gone, f, &from, &to, keep.as_deref(), &stop)?
            }
            None => Brought::No,
        };
        match (brought, &keep) {
            (Brought::Whole, _) => {
                by_store.lock_ok().insert(n);
                Ok(())
            }
            (Brought::No, Some(keep)) => place.replace(&to, keep, &from, with, &mut moved),
            _ => place.put(&to, &from, with, &mut moved),
        }
    };
    let cut = at_once(
        place.at_once(),
        todo.len(),
        &mut progress,
        look,
        &send,
        &mut |n, put, progress| {
            let f = todo[n].0;
            match put {
                Ok(()) => {
                    if by_store.lock_ok().remove(&n) {
                        progress.copied += 1;
                        progress.copied_bytes += f.size;
                    } else {
                        progress.bytes += f.size;
                        progress.files += 1;
                    }
                    if !exact {
                        sent.put(&f.path, f.size, f.modified);
                    }
                    true
                }
                // (Deleted here since it was listed: nothing to send.)
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound && !under(source, &f.path).exists() =>
                {
                    // (Unless they all are: its disk went away. Taken for so many files
                    // deleted, the run ended well with nothing sent.)
                    let there = still_there(source, device);
                    if !there && errors.is_empty() {
                        errors.push(format!(
                            "{} went away while it was copied (is its disk there?)",
                            source.display()
                        ));
                    }
                    there
                }
                Err(e) => {
                    if errors.is_empty() {
                        first = trouble(&e);
                    }
                    errors.push(format!("{}: {e}", f.path));
                    // (The destination gone: the rest would fail the same way.)
                    place.reach("").is_ok()
                }
            }
        },
    );
    if cut {
        sent.save();
        return Err(End::Cut);
    }
    // The names that changed only in their letters' case.
    if errors.is_empty() && unread.is_empty() {
        let name_anew = |n: usize, flights: &Flights| {
            let (old, new) = (join(&current, &cased[n].0), join(&current, &cased[n].1));
            rename_case(place, &old, &new, &mut || flights.is_cut())
        };
        let cut = at_once(
            place.at_once(),
            cased.len(),
            &mut progress,
            look,
            &name_anew,
            &mut |n, named, _| match named {
                Ok(()) => true,
                Err(e) => {
                    if errors.is_empty() {
                        first = trouble(&e);
                    }
                    errors.push(format!("{}: {e}", cased[n].1));
                    place.reach("").is_ok()
                }
            },
        );
        if cut {
            sent.save();
            return Err(End::Cut);
        }
    }
    // What is no longer here, moved away: only when every file was looked at, and never
    // what the job leaves out.
    if errors.is_empty() && unread.is_empty() {
        let mut gone: Vec<&String> = there.keys().filter(|p| !filter.excludes(p)).collect();
        gone.sort();
        let move_away = |n: usize, flights: &Flights| {
            let (from, to) = (join(&current, gone[n]), join(&removed, gone[n]));
            // (A store copies a large file part by part, for minutes.)
            place.rename_unless(&from, &to, &mut || flights.is_cut())
        };
        let mut cut = at_once(
            place.at_once(),
            gone.len(),
            &mut progress,
            look,
            &move_away,
            &mut |n, moved, _| match moved {
                Ok(()) => {
                    sent.files.remove(gone[n]);
                    true
                }
                Err(e) => {
                    if errors.is_empty() {
                        first = trouble(&e);
                    }
                    errors.push(format!("{}: {e}", gone[n]));
                    place.reach("").is_ok()
                }
            },
        );
        if !cut && !gone.is_empty() && errors.is_empty() {
            // (Folders left empty are no harm: one that can't be removed is left.)
            cut = at_once(
                1,
                1,
                &mut progress,
                look,
                &|_, flights| place.tidy(&current, &mut || flights.is_cut()),
                &mut |_, _, _| true,
            );
        }
        if cut {
            sent.save();
            return Err(End::Cut);
        }
    }
    // The folders whose names changed only in their letters' case, one after the other: only
    // files that belong in them are left there, and none is on its way.
    if errors.is_empty() && unread.is_empty() && !old_folders.is_empty() {
        let (kept, able) = (Mutex::new(Vec::new()), place.renames_folders());
        let anew: Vec<(&String, &String)> = old_folders.iter().rev().collect();
        let name_anew = |n: usize, flights: &Flights| {
            let (old, new) = (join(&current, anew[n].0), join(&current, anew[n].1));
            if !able || !rename_folder_case(place, &old, &new, &mut || flights.is_cut())? {
                kept.lock_ok().push(format!("{}/", anew[n].0));
            }
            Ok(())
        };
        let cut = at_once(
            1,
            anew.len(),
            &mut progress,
            look,
            &name_anew,
            &mut |n, named, _| match named {
                Ok(()) => true,
                // (It may be between its two names: the next run gives it one.)
                Err(e) => {
                    first = trouble(&e);
                    errors.push(format!("{}/: {e}", anew[n].1));
                    false
                }
            },
        );
        progress.old_folders = std::mem::take(&mut *kept.lock_ok());
        if cut {
            sent.save();
            return Err(End::Cut);
        }
    }
    sent.save();
    let _ = look(&progress);
    let unread = unread.iter();
    errors.extend(unread.map(|(path, why)| format!("{path}: can't be read ({why})")));
    match errors.len() {
        0 => Ok(()),
        1 => Err(End::Failed(told(first, errors.remove(0)))),
        n => Err(End::Failed(told(
            first,
            format!("{} (and {} more files failed)", errors[0], n - 1),
        ))),
    }
}

/// Whether the folder `source`, on `device` when it was listed, is still that one and holds
/// something: its disk gone, it isn't there, or is the empty folder it was mounted on.
fn still_there(source: &Path, device: Option<u64>) -> bool {
    std::fs::metadata(source).is_ok_and(|m| device_of(&m) == device)
        && std::fs::read_dir(source).is_ok_and(|mut l| l.next().is_some_and(|e| e.is_ok()))
}

/// The folder `dir` of `current`, left between two names by a run that was cut short
/// ([`rename_folder_case`]), given the name it was on its way to. A file that is under that
/// name already stays; its other goes to `removed`: nothing is thrown away.
fn finish_folder(
    place: &dyn Place,
    current: &str,
    removed: &str,
    dir: &str,
    stop: &mut dyn FnMut() -> bool,
) -> io::Result<()> {
    let Some(name) = replaced_by(dir) else {
        return Ok(());
    };
    let from = join(current, dir);
    place.rename_folder(&from, &join(current, name), stop)?;
    place.rename_folder(&from, &join(removed, name), stop)
}

/// Whether the file `path` is in the folder `dir`, at any depth.
fn is_in(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir).is_some_and(|p| p.starts_with('/'))
}

/// The folder of `path` with its `/`; "" at the top.
fn folder_of(path: &str) -> &str {
    &path[..path.rfind('/').map_or(0, |n| n + 1)]
}

/// Whether a run must leave the copy as it is: the error saying so when `source` has no
/// files while its copy (`there`, each file's size and time) has some, or, with a copy of
/// [`HOLD_BACK_MIN_FILES`] or more, has none of those the copy has or has lost more than
/// `percent` in a hundred of them at once. That is far more often the wrong folder, or a
/// disk that isn't mounted (its mount point is an empty folder), than files someone
/// deleted; moving the copy away would be followed by sending all of it again. `percent`
/// 0, or a smaller copy (its few files may all be replaced under new names between two
/// runs): only a folder with no files at all is.
///
/// Not counted on either side: what lies in a hidden folder at the top (a program's own
/// notes on the folder, a library's index, are made again in an empty one at once), and
/// what the job leaves out. A file that is here under another name with the same size and
/// time (`time_of` its path and its time in the copy; `None` not known) is moved, not
/// lost: a folder put in another order is copied as ever.
///
/// Nor is a file lost that is gone on purpose, its bytes in the library's bucket alone
/// ([`Filter::in_bucket`]; also one moved before it went there). (A rule that archived more
/// than half of a library had its next copy refused.) The share is then of the files that
/// should be here; where these are fewer than [`HOLD_BACK_MIN_FILES`], of all the copy has. A
/// folder with no files left at all is held back unless every file its copy has is gone so:
/// the library's index, read from that very folder just before, says it, so the disk is there.
fn held_back(
    source: &Path,
    local: &[Entry],
    there: &HashMap<String, (u64, u64)>,
    filter: &Filter,
    percent: u32,
    time_of: &dyn Fn(&str, u64) -> Option<u64>,
) -> io::Result<()> {
    let own = |p: &str| !p.starts_with('.') || !p.contains('/');
    let here: HashSet<&str> = local.iter().map(|f| f.path.as_str()).collect();
    let in_bucket = filter.in_bucket();
    let on_purpose: HashSet<&str> = in_bucket.iter().map(|f| f.path.as_str()).collect();
    let (mut held, mut lost) = (0usize, Vec::new());
    // Those gone on purpose.
    let mut meant = 0usize;
    for (path, (size, modified)) in there {
        if own(path) && !filter.excludes(path) {
            held += 1;
            if here.contains(path.as_str()) {
                continue;
            }
            if on_purpose.contains(path.as_str()) {
                meant += 1;
            } else {
                lost.push((path, *size, *modified));
            }
        }
    }
    // Takes from `lost` those that are among `files` under a name the copy doesn't have, by
    // size and time.
    let found = |lost: &mut Vec<(&String, u64, u64)>, files: &[Entry]| {
        let mut new: HashMap<(u64, u64), usize> = HashMap::new();
        for f in files.iter().filter(|f| !there.contains_key(&f.path)) {
            *new.entry((f.size, f.modified)).or_default() += 1;
        }
        lost.retain(|(path, size, modified)| {
            let Some(t) = time_of(path, *modified) else {
                return true;
            };
            // (A destination may round a time.)
            for t in [t, t.saturating_add(1), t.saturating_sub(1)] {
                if let Some(n) = new.get_mut(&(*size, t)).filter(|n| **n > 0) {
                    *n -= 1;
                    return false;
                }
            }
            true
        });
    };
    if !in_bucket.is_empty() {
        let before = lost.len();
        found(&mut lost, in_bucket);
        meant += before - lost.len();
    }
    // The files of the copy that should be here.
    let rest = held - meant;
    if rest == 0 {
        return Ok(());
    }
    let apart = if meant == 0 {
        String::new()
    } else {
        format!(" ({meant} more are in the library's bucket alone and not counted as gone)")
    };
    if !local.iter().any(|f| own(&f.path)) {
        let also = if held < HOLD_BACK_MIN_FILES {
            ""
        } else {
            " and set hold_back_percent to 0 for one run"
        };
        return Err(io::Error::other(format!(
            "{} has no files while its copy has {rest}{apart}: nothing was moved away (is its \
             disk there? If it is meant to be empty, put a file in it{also})",
            source.display(),
        )));
    }
    if percent == 0 || held < HOLD_BACK_MIN_FILES || lost.is_empty() {
        return Ok(());
    }
    found(&mut lost, local);
    let gone = lost.len();
    // (Of a few files left here all may be replaced between two runs, as in a small copy.)
    let of = if rest < HOLD_BACK_MIN_FILES {
        held
    } else {
        rest
    };
    if gone == of || gone as u64 * 100 > of as u64 * u64::from(percent) {
        return Err(io::Error::other(format!(
            "{gone} of the {of} files its copy has are gone from {}{apart}: nothing was copied \
             and nothing moved away (is its disk there? If they were deleted on purpose, raise \
             hold_back_percent, {percent} now, or set it to 0 for one run)",
            source.display(),
        )));
    }
    Ok(())
}

/// `removed` days of `base` that are `keep_days` old by `ages` deleted, one found for the first
/// time noted there; ended early when `stopped` says so, asked within a day too where the place
/// can: what is left of that day goes the next time, as does what can't be listed or deleted,
/// which is logged.
pub(crate) fn prune(
    place: &dyn Place,
    base: &str,
    ages: &mut Ages,
    keep_days: u32,
    stopped: &dyn Fn() -> bool,
) {
    let removed = join(base, "removed");
    // (Looked for first: `removed` is made only when a run first moves something there, and
    // rclone logs a list of a folder that isn't there as an error.)
    let days = place.folders(base).and_then(|l| {
        if l.iter().any(|n| n == "removed") {
            place.folders(&removed)
        } else {
            Ok(Vec::new())
        }
    });
    if stopped() {
        return;
    }
    let days = match days {
        Ok(d) => d,
        Err(e) => {
            idn_open_protocol::log::log(&format!("backup: {removed}: {e}"));
            return;
        }
    };
    // (Nothing else that lies there is a run's.)
    let days: Vec<String> = days
        .into_iter()
        .filter(|d| crate::backup::days_since_1970(d).is_some())
        .collect();
    for name in ages.old(&days, keep_days) {
        if stopped() {
            return;
        }
        match place.remove_all_unless(&join(&removed, &name), stopped) {
            Ok(()) => ages.deleted(&name),
            Err(e) if trouble(&e) == Trouble::Stopped || stopped() => return,
            Err(e) => idn_open_protocol::log::log(&format!("backup: {removed}/{name}: {e}")),
        }
    }
}

/// What runs that were cut short left half sent in the copies under `folder` ("" the top) of
/// the destination, removed where nothing came to it since `before` (Unix seconds): in the
/// `current` and `removed` of each machine's folder found there, and of `own` (this
/// machine's, which a store doesn't list before a first file is whole). A file another machine
/// is finishing just now isn't old, whatever time it carries ([`Place::clear_unfinished`]).
/// Nothing else under `folder` is looked at. `others`: not in `own` either, whose next runs
/// clear them, and only in `current`, for a place where each look costs a listing through
/// rclone (which sends nothing half into `removed`). Ended early when `stopped` says so. How
/// many went; the first folder that couldn't be cleared is the error, after the others.
pub(crate) fn clear_leftovers(
    place: &dyn Place,
    folder: &str,
    own: &[String],
    others: bool,
    before: u64,
    stopped: &dyn Fn() -> bool,
) -> io::Result<usize> {
    let mut bases: BTreeSet<String> = own.iter().cloned().collect();
    let parts: &[&str] = if others {
        &["current"]
    } else {
        &["current", "removed"]
    };
    for job in place.folders(folder)? {
        if stopped() {
            return Ok(0);
        }
        let job = join(folder, &job);
        bases.extend(place.folders(&job)?.iter().map(|m| join(&job, m)));
    }
    if others {
        bases.retain(|b| !own.contains(b));
    }
    let (mut cleared, mut failed) = (0, None);
    for base in &bases {
        for part in parts {
            if stopped() {
                return Ok(cleared);
            }
            match place.clear_unfinished(&join(base, part), before, stopped) {
                Ok(n) => cleared += n,
                Err(e) if trouble(&e) == Trouble::Stopped => return Ok(cleared),
                Err(e) => failed = failed.or(Some(e)),
            }
        }
    }
    match failed {
        Some(e) => Err(e),
        None => Ok(cleared),
    }
}

/// What a folder to be copied holds ([`files_here`]).
struct Here {
    /// Its files, sorted by path.
    files: Vec<Entry>,
    /// Those a copy can't hold because of their names ([`Found::Odd`]), as they can be shown;
    /// a folder with such a name whole, ending in `/`.
    skipped: Vec<String>,
    /// Those whose details can't be read ([`Found::Unread`]), each with why.
    unread: Vec<(String, String)>,
}

/// Every file of `source` that `filter` doesn't leave out. A folder the filter leaves out
/// whole isn't looked into.
fn files_here(source: &Path, filter: &Filter) -> io::Result<Here> {
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    let mut unread = Vec::new();
    walk(source, &|dir| !filter.excludes_folder(dir), &mut |f| {
        match f {
            Found::File(e) if !filter.excludes(&e.path) => out.push(e),
            Found::Odd(p) if p.ends_with('/') || !filter.excludes(&p) => skipped.push(p),
            Found::Unread(p, why) if !filter.excludes(&p) && !filter.excludes_folder(&p) => {
                unread.push((p, why));
            }
            _ => {}
        }
        Ok(())
    })?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    skipped.sort();
    unread.sort();
    Ok(Here {
        files: out,
        skipped,
        unread,
    })
}

#[cfg(test)]
mod tests;
