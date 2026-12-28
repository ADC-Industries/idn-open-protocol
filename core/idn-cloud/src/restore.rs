//! A restore from a copy ([`crate::backup`]): the files of one job of one machine brought
//! back from the remote into a folder here.
//!
//! - **What is brought back** ([`plan::state_at`]): the copy as it is now (`current`), or as it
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
//! destination that goes away meanwhile is waited for ([`work::Patience`]), then the restore
//! ends, saying so, instead of failing each file left.

use crate::own::{Filter, Limiter};
use crate::{Location, Storage};
use idn_common::code::{Code, Refusal};
use idn_rclone::path::under;
use idn_rclone::place::{
    Place, Trouble, no_link_out, stopped as cut, told, trouble, wait_unless_stopped,
};
use idn_rclone::walk::modified_of;
use serde_json::Value;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

mod known;
mod library;
mod owed;
mod plan;
mod work;

pub use known::{Known, Sums};
pub use library::{LibraryHost, library_skips};
pub(crate) use owed::{owed_before, owed_file_now, owed_warning};
pub use owed::{owed_file, owed_rules};
pub use plan::Preview;
use plan::look_through;
pub(crate) use plan::{INDEX_MOST, copy_as_of, days, list_files, read_index, sha256_here};
pub use work::Done;
pub(crate) use work::{Beyond, beside, copy_there, fetch};
use work::{OUTAGE, restore_with};
#[cfg(test)]
use work::{SAY_EVERY, restore};

/// What a file's name ends in while it is fetched: an ending a library never takes for
/// an item, and a backup never copies.
pub(crate) const FETCHING: &str = ".part";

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

/// The room a restore leaves free on the disk of its folder, unless told otherwise.
pub const KEEP_FREE: u64 = idn_open_protocol::diag::KEEP_FREE;

/// The space free on the disk `target` is on, or will be made on (bytes); `None`: not
/// known.
pub fn free_for(target: &Path) -> Option<u64> {
    let at = target.ancestors().find(|p| p.exists())?;
    idn_open_protocol::diag::free_room(at)
}

/// Whether `need` bytes more fit on the disk of `target`, `keep` left free: why not.
pub fn room_for(target: &Path, need: u64, keep: u64) -> Result<(), Refusal> {
    let at = target.ancestors().find(|p| need > 0 && p.exists());
    match at.and_then(|at| idn_open_protocol::diag::short_of_room(at, need, keep)) {
        Some(free) => Err(Code::NoRoom.why(format!(
            "no room: the restore needs {} MB, and {} MB are free on the disk of {} (of which \
             {} MB are kept free)",
            need.div_ceil(1_000_000),
            free / 1_000_000,
            target.display(),
            keep / 1_000_000
        ))),
        None => Ok(()),
    }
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

    /// Told once, before the first file is put aside (replacing only).
    fn putting_aside(&self) {}

    /// [`Host::aside`] for each of `files` (its path, `coming`), in this order: what came of
    /// each. (A library writes its index once for them all.) Whatever ends the program
    /// meanwhile, each file is at its path or where it is put aside.
    fn aside_all(&self, files: &[(&str, bool)]) -> Vec<io::Result<()>> {
        files
            .iter()
            .map(|(p, coming)| self.aside(p, *coming))
            .collect()
    }

    /// Why the file `path` of the folder isn't to be put aside now, asked just before it would
    /// be: something may still write it. It stays where it is, named in [`Done::failed`].
    fn in_use(&self, _path: &str) -> Option<String> {
        None
    }

    /// The place the copy's file comes in at when `path` is taken by another one here
    /// (merging), `path` itself when it isn't: [`beside`], or a library's own rule, which
    /// also knows the places of items whose files aren't in the folder.
    fn free(&self, path: &str) -> String;

    /// Whether `need` bytes more may come into the folder: asked before anything is
    /// changed; an error ends the restore there.
    fn room(&self, _need: u64) -> io::Result<()> {
        Ok(())
    }

    /// Told, after [`Host::expect`], each file about to come (its path here, its bytes): a
    /// library lists their items from then on, before their files are here. An error ends the
    /// restore there, nothing fetched.
    fn coming(&self, _files: &[(String, u64)]) -> io::Result<()> {
        Ok(())
    }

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
    /// had, so the file comes back as that item. An error ends the restore there, nothing
    /// fetched.
    fn expect(
        &self,
        _index: Option<&Value>,
        _files: &[(String, String)],
        _mode: Mode,
    ) -> io::Result<HashMap<String, u64>> {
        Ok(HashMap::new())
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
    /// [`Host::side_file`] said yes to: those to fetch now, each with its path here. An
    /// error: none now, all still owed.
    fn side_files(&self, _index: &Value, _there: &[String]) -> io::Result<Vec<(String, String)>> {
        Ok(Vec::new())
    }

    /// The side files asked for are in place (those that could be fetched).
    fn side_files_done(&self) -> io::Result<()> {
        Ok(())
    }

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
    /// When the restore was asked for (Unix seconds, [`Plain::asked_at`]).
    asked: Option<u64>,
}

/// A file here that changed this many seconds ago or less may still be being written: many a
/// program says so in no other way.
const LATELY_S: u64 = 120;

/// The folder in a restored folder that what a restore replaced is moved into
/// ([`Plain`]); never copied or restored itself.
pub const REPLACED_DIR: &str = ".replaced";

impl Plain {
    /// For the folder `target`, in a restore begun now.
    pub fn new(target: &Path) -> Plain {
        let t = idn_open_protocol::localtime::now();
        Plain {
            target: target.to_owned(),
            stamp: format!("{}-{:02}{:02}{:02}", t.date(), t.hour, t.minute, t.second),
            keep_free: None,
            asked: None,
        }
    }

    /// Asked for at `asked` (Unix seconds): what changed since then, or within the last
    /// [`LATELY_S`], is not put aside ([`Host::in_use`]). (The restore may have waited for a
    /// copy's end, and listed a large copy, since.)
    pub fn asked_at(mut self, asked: u64) -> Plain {
        self.asked = Some(asked);
        self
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
        let from = under(&self.target, path);
        // (Neither moved out of the folder nor from outside it by a link in it.)
        let no_link = |at: Option<&Path>| at.map_or(Ok(()), |d| no_link_out(&self.target, d));
        no_link(from.parent())?;
        if let Some(dir) = to.parent() {
            no_link(Some(dir))?;
            std::fs::create_dir_all(dir)?;
            no_link(Some(dir))?;
        }
        std::fs::rename(from, to)
    }

    /// A recording being made, by its growing mark (its desk goes on writing into the files
    /// moved, and makes its next ones at the old place), and what is newer than the restore
    /// or changed a moment ago ([`Plain::asked_at`]).
    fn in_use(&self, path: &str) -> Option<String> {
        use idn_library::recording;
        let at = under(&self.target, path);
        let mut folders = path.match_indices('/').map(|(end, _)| &path[..end]);
        if folders.any(|f| recording::growing(&under(&self.target, f)))
            || recording::file_growing(&at)
        {
            return Some(recording::GROWING.to_owned());
        }
        let now = idn_common::epoch::secs();
        let since = self.asked?.min(now.saturating_sub(LATELY_S));
        let changed = modified_of(&std::fs::metadata(&at).ok()?);
        // (A time well ahead of the clock says nothing of when it was written.)
        (since..=now.saturating_add(LATELY_S))
            .contains(&changed)
            .then(|| {
                "changed since the restore was asked for, or just before: left as it is, run the \
                 restore again to replace it"
                    .to_owned()
            })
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

/// Which copy is restored, where to, and how.
#[derive(Debug, Clone)]
pub struct Ask {
    /// The storage location the copy is in: what is fetched keeps to its limit.
    pub location: Location,
    /// The copy's folder in it, from its top: `FOLDER/JOB/MACHINE`
    /// ([`crate::Plan::job_path`]).
    pub base: String,
    /// This machine's own copy of the folder in that location, as `base` is written: `base`
    /// itself, unless another machine's copy is restored; `None`: it is in another location, or
    /// not known.
    pub own: Option<String>,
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
    /// How the files here are told by their content.
    pub known: Known,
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
/// told how that went: by the error, or by the one `lost` finds in what was done, for work that
/// ends with a part of it done when the place goes away. (Told only that it had ended, the
/// health said such a place was well.)
pub(crate) fn with_place<T>(
    storage: &Arc<Storage>,
    location: &Location,
    stop: &Arc<AtomicBool>,
    lost: impl FnOnce(&T) -> Option<io::Error>,
    f: impl FnOnce(&dyn Place, &Limiter) -> io::Result<T>,
) -> io::Result<T> {
    let opened = location
        .remote
        .mounted()
        .and_then(|()| storage.open_location(location, "", stop.clone()));
    let place = opened.inspect_err(|e| {
        // (Not what fails once stopped, as below.)
        if !stop.load(Ordering::Relaxed) {
            storage.report_failed(&location.id, e);
        }
    })?;
    let _busy = place.fetching();
    let done = f(&*place, place.limiter_down());
    match &done {
        Ok(d) => match lost(d) {
            Some(e) if place_failed(&e) => {
                storage.report_failed(&location.id, &e);
            }
            // (The copy is gone: that isn't the place's failing, nor its working.)
            Some(_) => {}
            None => {
                storage.report_ok(&location.id);
            }
        },
        // (Nor what fails once stopped: it may come long after, when the place was found well
        // by another.)
        Err(e) if place_failed(e) && !stop.load(Ordering::Relaxed) => {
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
    ask.known.forget_old();
    with_place(
        storage,
        &ask.location,
        stop,
        |_| None,
        |place, _| {
            let p = look_through(
                place,
                &ask.base,
                &ask.target,
                &ask.filter(),
                ask.as_of.as_deref(),
                &ask.known,
                &stopped,
            )?;
            Ok((p, days(place, &ask.base)?))
        },
    )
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
    let lost = |d: &Done| d.gone.clone().map(|(kind, text)| told(kind, text));
    let done = with_place(storage, &ask.location, stop, lost, |place, limit| {
        let mut at = Progress::default();
        restore_with(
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
            OUTAGE,
            ask.own.as_deref(),
            &ask.known,
        )
    });
    host.end();
    done
}

#[cfg(test)]
mod tests;
