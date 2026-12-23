//! Copies to a folder or an S3 store by this crate's own code, with no rclone program:
//! what [`crate::backup`] does for a [`Remote::Folder`] and a [`Remote::S3`]
//! ([`Place`], [`sync`], [`prune`]). The other kinds of destination go through rclone; what
//! is asked before its copy ([`hold_back`]) and what is tidied after it ([`prune`]) is the
//! same code.
//!
//! What is left in the destination is what rclone's copy left there, so one made by
//! either is carried on by the other: `…/current/…` the files under their real names,
//! `…/removed/YYYY-MM-DD/HHMMSS/…` what a run replaced or deleted.
//!
//! - A file is sent when the destination has none of its name, or one of another size
//!   or time. A folder keeps each file's time; an S3 store doesn't, so what was sent is
//!   remembered here ([`Sent`]) and, for a file not remembered, the store's copy counts
//!   as the same when it has the size and was put there no earlier than the file was
//!   last changed.
//! - What is replaced or deleted here is moved to the run's `removed` folder first
//!   (inside the destination: a rename in a folder, a copy made by the store itself).
//! - Links and special files aren't copied; what the job leaves out ([`Filter`]) is
//!   neither sent nor, when the destination has it, removed.
//! - A file whose name a copy can't keep (not UTF-8, or with a `\` in it) is passed over
//!   and named ([`Progress::skipped`]); the others are copied.
//! - A folder that lost all, or more than a share, of the files its copy has is taken for
//!   a disk that isn't there, not for a cleaned-out folder: the run fails, and the copy
//!   stays as it was ([`held_back`]).

pub(crate) mod filter;
pub(crate) mod limit;

use crate::backup::HOLD_BACK_MIN_FILES;
pub(crate) use filter::Filter;
use idn_rclone::path::{join, under};
use idn_rclone::place::{Entry, PARTIAL, Place, PutAs, Trouble, trouble};
use idn_rclone::walk::{Found, walk};
pub(crate) use limit::Limiter;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// What a copy has done so far, told to its caller at every look ([`sync`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Progress {
    /// Bytes sent, of whole files and of the one on its way.
    pub bytes: u64,
    /// Files sent whole.
    pub files: u64,
    /// The file on its way: its path, its size and the speed it goes at (bytes a
    /// second).
    pub flight: Option<(String, u64, f64)>,
    /// Files (a folder, whole, ending in `/`) not copied because the copy can't keep
    /// their names, as they can be shown.
    pub skipped: Vec<String>,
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
        }
    }

    fn save(&mut self) {
        self.unsaved = 0;
        let v = json!({"files": self.files.iter()
            .map(|(k, (s, m))| (k.clone(), json!([s, m])))
            .collect::<serde_json::Map<String, Value>>()});
        if let Some(dir) = self.file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = self.file.with_extension("tmp");
        if std::fs::write(&tmp, v.to_string()).is_ok() {
            let _ = std::fs::rename(&tmp, &self.file);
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

/// How often, at most, a copy's caller is asked whether to go on while a file is on its
/// way.
const LOOK_EVERY: Duration = Duration::from_millis(500);

/// The folder `source` copied into `base/current` of `place`, leaving out what `filter`
/// names: new and changed files sent, what they replace and what is no longer in
/// `source` moved to `base/removed/STAMP` first. At most `limit` a second.
///
/// `look` is called between files and, while one is on its way, every half second at
/// most, with what was done so far: `true` from it ends the copy ([`End::Cut`]).
///
/// A file that can't be sent doesn't end the copy: the others are sent, and the copy
/// then fails with the first such error and how many there were. One that vanished
/// before it was read is not an error. One whose name the copy can't keep is passed over
/// ([`Progress::skipped`]). A `source` without too many of the files its copy has
/// ([`held_back`], `hold_back` its share in percent) fails the copy: nothing is sent and
/// nothing moved away.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sync(
    place: &dyn Place,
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
    let (local, skipped) = files_here(source, filter)?;
    progress.skipped = skipped;
    // What the destination has now.
    let mut there: HashMap<String, (u64, u64)> = HashMap::new();
    let mut leftovers: Vec<String> = Vec::new();
    place.files(&current, &mut |e| {
        if e.path.ends_with(PARTIAL) {
            leftovers.push(e.path);
        } else {
            there.insert(e.path, (e.size, e.modified));
        }
        Ok(())
    })?;
    // (A file half written by a run that was cut short.)
    for l in leftovers {
        let _ = place.remove(&join(&current, &l));
    }
    if look(&progress) {
        return Err(End::Cut);
    }
    let exact = place.keeps_times();
    let time_of = |path: &str, modified: u64| {
        if exact {
            Some(modified)
        } else {
            sent.files.get(path).map(|(_, m)| *m)
        }
    };
    held_back(source, &local, &there, filter, hold_back, &time_of)?;
    let mut errors: Vec<String> = Vec::new();
    let failed = |what: &str, e: &io::Error, errors: &mut Vec<String>| {
        errors.push(format!("{what}: {e}"));
    };
    let mut last_look = Instant::now();
    for f in &local {
        let had = there.remove(&f.path);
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
        if same {
            if !exact && !sent.files.contains_key(&f.path) {
                sent.put(&f.path, f.size, f.modified);
            }
            continue;
        }
        if look(&progress) {
            sent.save();
            return Err(End::Cut);
        }
        let to = join(&current, &f.path);
        if had.is_some()
            && let Err(e) = move_away(place, &to, &join(&removed, &f.path), &mut || {
                look(&progress)
            })
        {
            if trouble(&e) == Trouble::Stopped {
                sent.save();
                return Err(End::Cut);
            }
            failed(&f.path, &e, &mut errors);
            if place.reach("").is_err() {
                break;
            }
            continue;
        }
        let before = progress.bytes;
        let began = Instant::now();
        let mut cut = false;
        let mut counted = 0u64;
        let from = under(source, &f.path);
        let with = PutAs {
            modified: Some(f.modified),
            content_type: "application/octet-stream",
        };
        let put = place.put(&to, &from, with, &mut |so_far, size| {
            let mut wait = limit.owe(so_far.saturating_sub(counted));
            counted = so_far;
            progress.bytes = before + so_far;
            loop {
                if last_look.elapsed() >= LOOK_EVERY {
                    last_look = Instant::now();
                    let secs = began.elapsed().as_secs_f64().max(0.001);
                    progress.flight = Some((f.path.clone(), size, so_far as f64 / secs));
                    if look(&progress) {
                        cut = true;
                        return false;
                    }
                }
                // (What the speed limit asks, waited in steps: a look is never late.)
                if wait.is_zero() {
                    return true;
                }
                let step = wait.min(LOOK_EVERY);
                std::thread::sleep(step);
                wait -= step;
            }
        });
        progress.flight = None;
        match put {
            Ok(()) => {
                progress.bytes = before + f.size;
                progress.files += 1;
                if !exact {
                    sent.put(&f.path, f.size, f.modified);
                }
            }
            Err(_) if cut => {
                sent.save();
                return Err(End::Cut);
            }
            // (Deleted here since it was listed: nothing to send.)
            Err(e) if e.kind() == io::ErrorKind::NotFound && !from.exists() => {
                progress.bytes = before;
            }
            Err(e) => {
                progress.bytes = before;
                failed(&f.path, &e, &mut errors);
                // (The destination gone: the rest would fail the same way.)
                if place.reach("").is_err() {
                    break;
                }
            }
        }
    }
    // What is no longer here, moved away: only when every file was looked at, and never
    // what the job leaves out.
    if errors.is_empty() {
        let mut gone: Vec<&String> = there.keys().filter(|p| !filter.excludes(p)).collect();
        gone.sort();
        for p in gone {
            if look(&progress) {
                sent.save();
                return Err(End::Cut);
            }
            let moved = move_away(place, &join(&current, p), &join(&removed, p), &mut || {
                look(&progress)
            });
            if let Err(e) = moved {
                if trouble(&e) == Trouble::Stopped {
                    sent.save();
                    return Err(End::Cut);
                }
                failed(p, &e, &mut errors);
                if place.reach("").is_err() {
                    break;
                }
            } else {
                sent.files.remove(p);
            }
        }
    }
    sent.save();
    let _ = look(&progress);
    match errors.len() {
        0 => Ok(()),
        1 => Err(End::Failed(io::Error::other(errors.remove(0)))),
        n => Err(End::Failed(io::Error::other(format!(
            "{} (and {} more files failed)",
            errors[0],
            n - 1
        )))),
    }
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
    let (mut held, mut lost) = (0usize, Vec::new());
    for (path, (size, modified)) in there {
        if own(path) && !filter.excludes(path) {
            held += 1;
            if !here.contains(path.as_str()) {
                lost.push((path, *size, *modified));
            }
        }
    }
    if held == 0 {
        return Ok(());
    }
    if !local.iter().any(|f| own(&f.path)) {
        let also = if held < HOLD_BACK_MIN_FILES {
            ""
        } else {
            " and set hold_back_percent to 0 for one run"
        };
        return Err(io::Error::other(format!(
            "{} has no files while its copy has {held}: nothing was moved away (is its disk \
             there? If it is meant to be empty, put a file in it{also})",
            source.display(),
        )));
    }
    if percent == 0 || held < HOLD_BACK_MIN_FILES || lost.is_empty() {
        return Ok(());
    }
    // The files here the copy has under no such name, by size and time.
    let mut new: HashMap<(u64, u64), usize> = HashMap::new();
    for f in local.iter().filter(|f| !there.contains_key(&f.path)) {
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
    let gone = lost.len();
    if gone == held || gone as u64 * 100 > held as u64 * u64::from(percent) {
        return Err(io::Error::other(format!(
            "{gone} of the {held} files its copy has are gone from {}: nothing was copied and \
             nothing moved away (is its disk there? If they were deleted on purpose, raise \
             hold_back_percent, {percent} now, or set it to 0 for one run)",
            source.display(),
        )));
    }
    Ok(())
}

/// [`held_back`] asked before a copy another program makes (rclone's own sync) of
/// `source` into `base/current` of `place`.
pub(crate) fn hold_back(
    place: &dyn Place,
    source: &Path,
    filter: &Filter,
    base: &str,
    percent: u32,
) -> io::Result<()> {
    let mut there = HashMap::new();
    place.files(&join(base, "current"), &mut |e| {
        there.insert(e.path, (e.size, e.modified));
        Ok(())
    })?;
    if there.is_empty() {
        return Ok(());
    }
    let (local, _) = files_here(source, filter)?;
    let exact = place.keeps_times();
    held_back(source, &local, &there, filter, percent, &|_, t| {
        exact.then_some(t)
    })
}

/// A file of the copy moved away inside the place, given up at a `look` that says so (a
/// store copies a large file part by part, for minutes: asked every half second at most).
fn move_away(
    place: &dyn Place,
    from: &str,
    to: &str,
    look: &mut dyn FnMut() -> bool,
) -> io::Result<()> {
    let mut last = Instant::now();
    place.rename_unless(from, to, &mut || {
        if last.elapsed() < LOOK_EVERY {
            return false;
        }
        last = Instant::now();
        look()
    })
}

/// `removed` days of `base` older than `keep_days` deleted; ended early when `stopped`
/// says so. What can't be listed or deleted is logged and left for the next time.
pub(crate) fn prune(place: &dyn Place, base: &str, keep_days: u32, stopped: &dyn Fn() -> bool) {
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
    let keep = idn_common::epoch::secs().saturating_sub(u64::from(keep_days) * 86_400);
    for name in days {
        if stopped() {
            return;
        }
        if crate::backup::days_since_1970(&name).is_some_and(|day| day * 86_400 < keep)
            && let Err(e) = place.remove_all(&join(&removed, &name))
            && !stopped()
        {
            idn_open_protocol::log::log(&format!("backup: {removed}/{name}: {e}"));
        }
    }
}

/// Every file of `source` that `filter` doesn't leave out, sorted by path, and those a
/// copy can't hold because of their names ([`Found::Odd`]), as they can be shown; a folder
/// with such a name whole, ending in `/`. A folder the filter leaves out whole isn't
/// looked into.
fn files_here(source: &Path, filter: &Filter) -> io::Result<(Vec<Entry>, Vec<String>)> {
    let mut out = Vec::new();
    let mut skipped = Vec::new();
    walk(source, &|dir| !filter.excludes_folder(dir), &mut |f| {
        match f {
            Found::File(e) if !filter.excludes(&e.path) => out.push(e),
            Found::Odd(p) if p.ends_with('/') || !filter.excludes(&p) => skipped.push(p),
            _ => {}
        }
        Ok(())
    })?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    skipped.sort();
    Ok((out, skipped))
}

#[cfg(test)]
mod tests;
