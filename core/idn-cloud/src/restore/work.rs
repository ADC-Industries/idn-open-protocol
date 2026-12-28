//! A restore's work: what is here put aside, the copy's files fetched each to its place,
//! as the plan says ([`todo`]).

use super::known::Known;
use super::owed::{keep_owed, keep_owed_now, owed_before};
use super::plan::{Compared, Here, Preview, Version, archived_of, list_files, read_json, todo};
use super::{FETCHING, Host, Mode};
use crate::own::Filter;
use idn_common::backoff::Backoff;
use idn_common::fsutil::{free_name, numbered_name};
use idn_rclone::path::{self, join, under};
use idn_rclone::place::{Place, Trouble, clear_parts, no_link_out, trouble, write_whole};
use idn_rclone::walk::{device_of, modified_of};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How many files are put aside at a time ([`Host::aside_all`]): a stop is seen between
/// them, and a library writes its index once for each.
const ASIDE_AT_ONCE: usize = 500;

/// `rel` itself, else the first "NAME (n).EXT" for it (from 2), that no file here has.
pub(crate) fn beside(target: &Path, rel: &str) -> String {
    free_name(rel, |c| under(target, c).exists())
}

/// Whether the copy's file `v` for `rel` already came in beside the one here in an
/// earlier merge: one of its "NAME (n).EXT" is that file ([`Compared::same`]).
fn came_beside(compared: &Compared, target: &Path, rel: &str, v: &Version) -> io::Result<bool> {
    for n in 2..100u32 {
        let at = under(target, &numbered_name(rel, n));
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

/// How often the room here is asked for, for what comes beyond the size a listing gave.
const ROOM_EVERY: u64 = 64 << 20;

/// The room asked for as a file comes that is larger than the copy's listing said (`size`; 0
/// also where a place doesn't say it): [`ROOM_EVERY`] bytes at a time, before they come. The
/// room was asked for the size listed only: a place that said a byte, or nothing, and sent
/// without end filled the disk.
pub(crate) struct Beyond {
    held: u64,
}

impl Beyond {
    pub(crate) fn new(size: u64) -> Beyond {
        Beyond { held: size }
    }

    /// `here` bytes of the file are here: `room` asked for more when they are beyond what it
    /// was asked for. Its error is one of a full disk.
    pub(crate) fn came(
        &mut self,
        here: u64,
        room: &dyn Fn(u64) -> io::Result<()>,
    ) -> io::Result<()> {
        if here <= self.held {
            return Ok(());
        }
        room(ROOM_EVERY).map_err(|e| io::Error::new(io::ErrorKind::StorageFull, e))?;
        self.held = here.saturating_add(ROOM_EVERY);
        Ok(())
    }
}

/// The file at `from` of `place` fetched to `to`, in the folder `target` (no link in it is
/// followed out of it): under a temporary name, flushed, given
/// the time `modified`, renamed when whole ([`write_whole`]). Nothing is at its place when a
/// restore begins a fetch: one there by its end was made here meanwhile, and is not written
/// over; a later run deals with it. What came is held to `size`, the copy's listing's: a
/// file cut short is an error as a line that broke is, one that goes on after it is an error
/// there, and nothing is left of either. `moved`
/// is told the bytes of each piece; an error from it ends the fetch.
pub(crate) fn fetch(
    place: &dyn Place,
    from: &str,
    target: &Path,
    to: &Path,
    size: u64,
    modified: u64,
    moved: &mut dyn FnMut(usize) -> io::Result<()>,
) -> io::Result<()> {
    fetch_while(place, from, target, to, size, modified, moved, &|| Ok(()))
}

/// [`fetch`] while `there` says the place the file goes to is still the one it was: asked
/// before the file is begun (each time it is: its folder that isn't there is made anew) and
/// again when it has come, before it is put in its place. (A disk that went while a file
/// came: the file's part went with it, its folder was made anew by its path, on the disk
/// under the mount point, and the file fetched whole into it.)
#[allow(clippy::too_many_arguments)]
pub(super) fn fetch_while(
    place: &dyn Place,
    from: &str,
    target: &Path,
    to: &Path,
    size: u64,
    modified: u64,
    moved: &mut dyn FnMut(usize) -> io::Result<()>,
    there: &dyn Fn() -> io::Result<()>,
) -> io::Result<()> {
    let temp = idn_rclone::place::beside(to, FETCHING)?;
    let mut came = 0u64;
    write_whole(
        to,
        &temp,
        Some(modified),
        false,
        Some(target),
        &mut |part| {
            there()?;
            came = 0;
            let got = place.read_into(from, part, &mut |n| {
                came += n as u64;
                // (By the file here: what a place says came may count a try made again.)
                if size > 0 && came > size && std::fs::metadata(part).is_ok_and(|m| m.len() > size)
                {
                    return Err(idn_common::err::invalid_data(format!(
                        "{from}: more came than the copy's file has ({size} bytes)"
                    )));
                }
                moved(n)
            });
            // (Whatever the fetch says: a file that is gone with its disk reads as "not
            // found", which is begun again.)
            there()?;
            match got? {
                Some(_) => whole(from, part, size),
                None => Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{from}: not in the copy any more"),
                )),
            }
        },
    )
}

/// Whether the file `part`, just fetched from `from`, has the bytes the copy's listing
/// gave (`size`; 0 also where a place doesn't say a file's size: any will do then). By the
/// file here, not by what the place says it sent. (A short answer was kept as the whole
/// file.)
fn whole(from: &str, part: &Path, size: u64) -> io::Result<()> {
    let came = std::fs::metadata(part)?.len();
    if size == 0 || came == size {
        return Ok(());
    }
    // (As a line that broke: tried again.)
    Err(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        format!("{from}: {came} bytes came, and the copy's file has {size}"),
    ))
}

/// How long a restore waits for a destination that went away under it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Patience {
    /// How long before it first asks again; each wait after it is twice as long.
    pub(super) first: Duration,
    /// The longest one wait gets.
    pub(super) most: Duration,
    /// How long in all before the restore ends.
    pub(super) total: Duration,
}

/// A router started again, a share mounted again: the restore goes on after those.
pub(super) const OUTAGE: Patience = Patience {
    first: Duration::from_secs(1),
    most: Duration::from_secs(15),
    total: Duration::from_secs(5 * 60),
};

/// How often one file is tried when its fetch is cut.
pub(super) const FETCH_TRIES: u32 = 3;

/// Whether the copy at `base` of `place` can be listed and is there. (Never
/// [`Place::reach`], which makes a folder set to be made: a drive taken out is gone.)
pub(crate) fn copy_there(place: &dyn Place, base: &str) -> io::Result<()> {
    if place.folders(base)?.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no copy at {base} now"),
        ));
    }
    Ok(())
}

/// `d` waited, in steps: `false` as soon as `stopped()`.
pub(super) fn pause(d: Duration, stopped: &dyn Fn() -> bool) -> bool {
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
pub(super) enum Miss {
    /// This file alone: the others go on.
    File(io::Error),
    /// The disk here is full: no other file would fit either, or only by taking what room
    /// others need.
    Full(io::Error),
    /// The restore was stopped.
    Stopped,
    /// The copy went away and didn't come back in time: no other file would come either.
    Gone(io::Error),
}

/// [`fetch`] from the copy at `base`, tried again when it was cut; a copy that went away is
/// waited for as `patience` says. `moved` is told how many bytes of the file are here and how
/// many of them came now: none of either before its first, and when it was cut (it is
/// fetched from its beginning again). An error from it is a stop.
/// Not tried (again) once the disk it goes to is gone.
#[allow(clippy::too_many_arguments)]
pub(super) fn fetch_patiently(
    place: &dyn Place,
    base: &str,
    from: &str,
    disk: &Disk<'_>,
    to: &Path,
    size: u64,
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
        // (Asked before each try: after a disk that went, the file's folders were made anew
        // by their path and the file came whole onto the disk under it.)
        if !disk.is_there() {
            return Err(Miss::File(io::Error::other(disk.gone_text())));
        }
        let mut here = 0u64;
        let there = || match disk.is_there() {
            true => Ok(()),
            false => Err(io::Error::other(disk.gone_text())),
        };
        let got = fetch_while(
            place,
            from,
            disk.target,
            to,
            size,
            modified,
            &mut |n| {
                here += n as u64;
                moved(here, n)
            },
            &there,
        );
        let e = match got {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(Miss::Stopped),
            // (Of this machine or this file, whatever the destination does.)
            Err(e) if e.kind() == io::ErrorKind::StorageFull => return Err(Miss::Full(e)),
            Err(e)
                if e.kind() == io::ErrorKind::AlreadyExists || trouble(&e) == Trouble::BadPath =>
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
    let mut waits = Backoff::new(patience.first, patience.most);
    while let Err(gone) = copy_there(place, base) {
        cut_off = true;
        if began.elapsed() >= patience.total {
            return Err(Miss::Gone(gone));
        }
        if !pause(waits.next(), stopped) {
            return Err(Miss::Stopped);
        }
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

/// What `failed` says when there is no room here for the rest.
fn full_text(e: &io::Error) -> String {
    format!("{e}: nothing more was fetched, run the restore again when there is room")
}

/// The disk the folder of a restore is on: gone, what is at the folder's path is the disk
/// under it, where nothing is to be put.
pub(super) struct Disk<'a> {
    target: &'a Path,
    device: Option<u64>,
}

impl<'a> Disk<'a> {
    /// That of `target` as it is now (of the folder it will be made in, when it isn't there).
    pub(super) fn of(target: &'a Path) -> Disk<'a> {
        Disk {
            target,
            device: Disk::device(target),
        }
    }

    /// One whose disk went since.
    #[cfg(test)]
    pub(super) fn gone(target: &'a Path) -> Disk<'a> {
        Disk {
            target,
            device: Some(u64::MAX),
        }
    }

    fn device(target: &Path) -> Option<u64> {
        let m = target.ancestors().find_map(|p| std::fs::metadata(p).ok())?;
        device_of(&m)
    }

    fn is_there(&self) -> bool {
        Disk::device(self.target) == self.device
    }

    /// What `failed` says once it isn't.
    fn gone_text(&self) -> String {
        format!(
            "the disk {} is on went away: nothing more was fetched, run the restore again when \
             it is back",
            self.target.display()
        )
    }
}

/// Those of `same` (here as in the copy when the restore began) that are here no more, taken
/// out of it: they went with something put aside.
fn went_along(target: &Path, same: &mut Vec<(String, Version)>) -> Vec<(String, Version)> {
    let went = |p: &str| {
        under(target, p)
            .symlink_metadata()
            .is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
    };
    let (gone, left): (Vec<_>, Vec<_>) =
        std::mem::take(same).into_iter().partition(|(p, _)| went(p));
    *same = left;
    gone
}

/// Of `kept`, what an earlier restore still owed, those still owed after a merge that didn't
/// deal with them: not here, and in this machine's own copy (at `own` of `place`), where the
/// next copy would take them for deleted. All that aren't here when that can't be told.
fn still_owed(
    place: &dyn Place,
    own: Option<&str>,
    target: &Path,
    mut kept: BTreeSet<String>,
    stopped: &dyn Fn() -> bool,
) -> BTreeSet<String> {
    kept.retain(|p| !under(target, p).exists());
    if !kept.is_empty()
        && let Some(own) = own
        && let Ok(files) = list_files(place, &join(own, "current"), stopped)
    {
        let there: HashSet<String> = files.into_iter().map(|e| e.path).collect();
        kept.retain(|p| there.contains(p));
    }
    kept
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
    /// Files of the copy it meant to fetch and didn't (stopped, or failed), and those an
    /// earlier one still owes: how many.
    pub owed: u64,
    /// The copy went away under it and stayed away: what kind of trouble, and its text (also
    /// in `failed`).
    pub gone: Option<(Trouble, String)>,
    /// It was refused before anything was changed or fetched (the library's disk is away): why
    /// (also in `failed`).
    pub refused: Option<String>,
}

impl Done {
    /// The copy went away for good, with `e`.
    fn lost(&mut self, e: &io::Error) {
        let text = gone_text(e);
        self.failed.push(text.clone());
        self.gone = Some((trouble(e), text));
    }

    /// The program it is made for takes none of the files ([`Host::expect`],
    /// [`Host::coming`]), with `e`: all `owed` still are.
    fn not_taken(&mut self, e: &io::Error, owed: usize) {
        let text = e.to_string();
        self.failed.push(text.clone());
        self.owed = owed as u64;
        // (After some were put aside it did work.)
        if self.aside == 0 {
            self.refused = Some(text);
        }
    }

    /// Why it ended as a whole, where it did: the copy went away, or it was refused at its
    /// start. (Files that couldn't be done are only in `failed`.)
    pub(crate) fn error(&self) -> Option<&str> {
        let gone = self.gone.as_ref().map(|(_, why)| why);
        gone.or(self.refused.as_ref()).map(String::as_str)
    }
}

/// The place the copy's file at `path` comes in at beside the one here ([`Host::free`]),
/// that no other file of this restore takes (`taken`): "NAME (2).EXT" onward.
pub(super) fn free_among(host: &dyn Host, path: &str, taken: &HashSet<String>) -> String {
    let first = host.free(path);
    if !taken.contains(&first) {
        return first;
    }
    free_name(path, |c| taken.contains(c) || host.free(c) != c)
}

/// How often at most a [`Host`] is told how much of a file is here ([`Host::arriving`]).
pub(super) const SAY_EVERY: Duration = Duration::from_millis(500);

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

/// [`restore_with`] of this machine's own copy, waiting as [`OUTAGE`] says.
#[cfg(test)]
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
        place,
        base,
        target,
        filter,
        mode,
        as_of,
        host,
        moved,
        stopped,
        owed_file,
        OUTAGE,
        Some(base),
        &Known::default(),
    )
}

/// The copy at `base` of `place` restored into `target` ([`Mode`]), as of the end of the
/// day `as_of` (`None`: as the copy is now), for `host`.
///
/// `moved` is told each piece fetched (a caller waits there to hold a speed), and when a file
/// begins and ends ([`Step`]); an error from it stops the restore (`stopped`), as does
/// `stopped()` between files. A file that can't be fetched or put aside is named in
/// `failed` and the others go on. A destination that goes away is waited for as `patience`
/// says; one that stays away ends the restore, said once in `failed`, what wasn't fetched still
/// owed; so does the disk of `target` when it goes away or is full.
///
/// `own`: where this machine's own copy of the folder is in `place` (`base`, unless another's
/// is restored). What `owed_file` says an earlier restore still owes stays owed after a merge
/// that doesn't bring it, as long as that copy has it (`None`, that copy is elsewhere: as long
/// as it isn't here). (Replaced by the later one's list, it was taken for deleted by the next
/// copy.)
#[allow(clippy::too_many_arguments)]
pub(super) fn restore_with(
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
    own: Option<&str>,
    content: &Known,
) -> io::Result<Done> {
    let disk = Disk::of(target);
    let content = &content.for_mode(Some(mode));
    let mut t = todo(place, base, target, filter, as_of, content, stopped)?;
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
    // What an earlier one owes and this one doesn't bring. (A replace is told to leave
    // nothing but the copy's.)
    let mut kept: BTreeSet<String> = match owed_file {
        Some(f) if mode == Mode::Merge => owed_before(f)?.into_iter().flatten().collect(),
        _ => BTreeSet::new(),
    };
    kept.retain(|p| !owed.contains(p));
    let mut done = Done {
        preview: t.preview.clone(),
        owed: (owed.len() + kept.len()) as u64,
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
        Some(v) => read_json(place, &join(base, &v.at), stopped)?,
    };
    done.preview.archived = index.as_ref().map_or(0, archived_of);
    // (Nor begun when it can't all come.)
    host.room(t.preview.need())?;
    // (Nor when what it owes can't be kept: ended half-way, the next copy would take the files
    // not yet here for deleted.)
    if let Some(f) = owed_file {
        keep_owed(f, &(&owed | &kept))?;
    }
    let compared = Compared {
        place,
        base,
        day_end: None,
        known: content,
        stopped,
    };
    // (What was here as in the copy and went with something put aside comes back too.)
    let mut went: Vec<(String, Version)> = Vec::new();
    // Put aside first, so a name the copy has in another case or as a folder is free.
    if mode == Mode::Replace {
        let differing = t.differing.iter().map(|(p, _)| (p.as_str(), true));
        let only_here = t.only_here.iter().map(|p| (p.as_str(), false));
        let files: Vec<(&str, bool)> = only_here.chain(differing).collect();
        if !files.is_empty() && !stopped() {
            host.putting_aside();
        }
        for some in files.chunks(ASIDE_AT_ONCE) {
            if stopped() {
                done.stopped = true;
                return Ok(done);
            }
            if !disk.is_there() {
                done.failed.push(disk.gone_text());
                return Ok(done);
            }
            // (Looked at now, not when the restore was asked for or its files were listed: a
            // recording begun since was moved away under its desk.)
            let mut free: Vec<(&str, bool)> = Vec::with_capacity(some.len());
            for &(path, coming) in some {
                match host.in_use(path) {
                    Some(why) => done.failed.push(format!("{path}: {why}")),
                    None => free.push((path, coming)),
                }
            }
            if free.is_empty() {
                continue;
            }
            for ((path, _), put) in free.iter().zip(host.aside_all(&free)) {
                match put {
                    Ok(()) if !under(target, path).exists() => done.aside += 1,
                    Ok(()) => done
                        .failed
                        .push(format!("{path}: still there after it was put aside")),
                    Err(e) => done.failed.push(format!("{path}: {e}")),
                }
            }
            // (Owed at once: a restore ended here left them for the next copy to take for
            // deleted. Only something the copy doesn't have takes others with it.)
            if some.iter().any(|(_, coming)| !coming) && disk.is_there() {
                let more = went_along(target, &mut t.same);
                if !more.is_empty() {
                    owed.extend(more.iter().map(|(p, _)| p.clone()));
                    went.extend(more);
                    done.owed = (owed.len() + kept.len()) as u64;
                    if let Some(f) = owed_file {
                        keep_owed_now(f, &(&owed | &kept));
                    }
                }
            }
        }
    }
    // Each file to fetch: (its path in the copy, its path here, where it is).
    let mut jobs: Vec<(String, String, Version)> = Vec::new();
    // (The places this restore's own files take: none is given twice.)
    let mut taken: HashSet<String> = HashSet::new();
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
                    done.lost(&e);
                    return Ok(done);
                }
                Err(Miss::File(e) | Miss::Full(e)) => done.failed.push(format!("{path}: {e}")),
            },
        }
    }
    let pairs: Vec<(String, String)> = jobs
        .iter()
        .map(|(path, name, _)| (path.clone(), name.clone()))
        .collect();
    // (Refused, as while the library's disk is away: nothing is fetched into what is there in
    // its place, and all is still owed.)
    let known = match host.expect(index.as_ref(), &pairs, mode) {
        Ok(known) => known,
        Err(e) => {
            done.not_taken(&e, owed.len() + kept.len());
            return Ok(done);
        }
    };
    done.left = host.left();
    jobs.sort_by_cached_key(|(_, name, _)| host.order(name));
    let files: Vec<(String, u64)> = jobs.iter().map(|(_, n, v)| (n.clone(), v.size)).collect();
    if let Err(e) = host.coming(&files) {
        done.not_taken(&e, owed.len() + kept.len());
        return Ok(done);
    }
    drop(files);
    // (What a program that was ended left half fetched where this one writes.)
    let folders: BTreeSet<PathBuf> = jobs
        .iter()
        .filter_map(|(_, name, _)| Some(under(target, name).parent()?.to_owned()))
        .collect();
    for dir in &folders {
        if stopped() {
            break;
        }
        if no_link_out(target, dir).is_ok() {
            clear_parts(dir);
        }
    }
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
        // (Asked before each: a disk filled up by others meanwhile was filled again by every
        // file left, and one that was gone had them put on the disk under it.)
        if !disk.is_there() {
            done.failed.push(disk.gone_text());
            gone = true;
            break;
        }
        if let Err(e) = host.room(v.size) {
            done.failed.push(full_text(&e));
            gone = true;
            break;
        }
        let from = join(base, &v.at);
        let to = under(target, &name);
        // (Its own time when known; else the copy's, which on a remote that keeps none
        // is when it got the file: a later look then takes it for the same file.)
        let at = known.get(&name).copied().unwrap_or(v.modified);
        let mut said_at: Option<Instant> = None;
        let mut beyond = Beyond::new(v.size);
        let got = fetch_patiently(
            place,
            base,
            &from,
            &disk,
            &to,
            v.size,
            at,
            &mut |here, came| {
                beyond.came(here, &|more| host.room(more))?;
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
            Ok(()) | Err(Miss::File(_) | Miss::Full(_)) if !disk.is_there() => {
                done.failed.push(disk.gone_text());
                gone = true;
                break;
            }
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
                done.lost(&e);
                gone = true;
                break;
            }
            Err(Miss::Full(e)) => {
                done.failed.push(full_text(&e));
                gone = true;
                break;
            }
            Err(Miss::File(e)) => done.failed.push(format!("{path}: {e}")),
        }
    }
    match &index {
        Some(index) if !done.stopped && !gone && !side.is_empty() => fetch_side(
            place, base, &disk, host, index, &side, &mut owed, &mut done, moved, stopped, patience,
        ),
        // (Stopped, or the copy gone: all still owed.)
        Some(_) => {}
        None => owed.retain(|p| !side.contains_key(p)),
    }
    if !kept.is_empty() && !done.stopped && !gone && disk.is_there() {
        kept = still_owed(place, own, target, kept, stopped);
    }
    owed.append(&mut kept);
    done.owed = owed.len() as u64;
    if let Some(f) = owed_file {
        keep_owed_now(f, &owed);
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
    disk: &Disk<'_>,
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
    let wanted = match host.side_files(index, &there) {
        Ok(wanted) => wanted,
        Err(e) => {
            done.failed.push(e.to_string());
            return;
        }
    };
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
        if !disk.is_there() {
            done.failed.push(disk.gone_text());
            break;
        }
        if let Err(e) = host.room(v.size) {
            done.failed.push(full_text(&e));
            break;
        }
        let mut beyond = Beyond::new(v.size);
        let got = path::local(disk.target, name)
            .map_err(Miss::File)
            .and_then(|to| {
                fetch_patiently(
                    place,
                    base,
                    &join(base, &v.at),
                    disk,
                    &to,
                    v.size,
                    v.modified,
                    &mut |here, came| {
                        beyond.came(here, &|more| host.room(more))?;
                        moved(&Step::on_its_way(name, came, here, v.size))
                    },
                    stopped,
                    patience,
                )
            });
        let _ = moved(&Step::over(name));
        match got {
            Ok(()) | Err(Miss::File(_) | Miss::Full(_)) if !disk.is_there() => {
                done.failed.push(disk.gone_text());
                break;
            }
            Ok(()) => {
                owed.remove(path);
                done.side_files += 1;
            }
            Err(Miss::Stopped) => {
                done.stopped = true;
                break;
            }
            Err(Miss::Gone(e)) => {
                done.lost(&e);
                break;
            }
            Err(Miss::Full(e)) => {
                done.failed.push(full_text(&e));
                break;
            }
            Err(Miss::File(e)) => done.failed.push(format!("{path}: {e}")),
        }
    }
    if let Err(e) = host.side_files_done() {
        done.failed.push(e.to_string());
    }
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
