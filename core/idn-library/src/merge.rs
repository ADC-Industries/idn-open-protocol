//! Duplicates and merging (idn-extensions.md §E.12.11): items with the same SHA-256 found,
//! one kept and the others merged into it, each dropped id an alias of the kept one for
//! ever. Requests: `duplicates`, `merge` ([`crate::kinds`]); on the feed `merged` and
//! `unmerged`. Also the revision a change to an item was made against ([`Rev`]), and a
//! merged copy put back from the trash ([`Index::restore_as`]).
//!
//! A change sent with `overwrite` over a newer revision than it saw (one that would have
//! been refused as changed elsewhere) keeps the item or set as it was, as a version
//! ([`crate::index::Replaced`]) for the trash's days: `replaced` lists them, and
//! `replaced_restore` gives the item or set back what a version had (keeping what that
//! replaces as a version in turn), so a wrong choice can be undone.
//!
//! A merge, for each dropped id in turn (all of it or none of it for one id; never
//! automatic): its file goes into the trash under its id (the one step that can fail:
//! nothing else is changed when it does); the feed says `merged {id, into}`; its id
//! becomes an alias of the kept item (a lookup by it answers the kept item from then on);
//! in every set it is replaced by the kept item (or just taken out where that is there
//! already); each holder's mark on it moves to the kept item; its tags are added to the
//! kept item's, and its programs' data where the kept item has none for that holder; its
//! attachments go to the kept item (one with the same role and SHA-256 as one of the kept
//! item's is merged into that one, unless it is protected: that one goes to the kept item as
//! it is). Its trash entry keeps what it had (`merged`), for an
//! unmerge. No `removed` is told for it: `merged` says its file went.

use crate::index::late::Late;
use crate::index::{self, Entry, Index, MAX_MARKS, MAX_SET_ITEMS, MAX_TAGS, Replaced, Trashed};
use crate::kinds;
use crate::server::{Caller, LibraryServer, entry_item};
use idn_common::code::{Code, LIBRARY_CLOSING, LIBRARY_VIEWER};
use idn_common::fsutil::{copied_instead, sync_folder_of};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

/// The revision of an item a change was made against: `rev` as the caller saw it (`None`:
/// not said, the latest wins), and whether the change overwrites a newer one on purpose.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rev {
    pub rev: Option<u64>,
    pub overwrite: bool,
}

impl Rev {
    /// As request `v` gives it (`"rev"`, `"overwrite"`).
    pub fn of(v: &Value) -> Rev {
        Rev {
            rev: v["rev"].as_u64(),
            overwrite: v["overwrite"] == true,
        }
    }

    /// Made against revision `rev`.
    pub fn seen(rev: u64) -> Rev {
        Rev {
            rev: Some(rev),
            overwrite: false,
        }
    }

    /// Whether a change carrying it is checked at all (a `rev` given, no overwrite).
    pub fn checks(&self) -> bool {
        self.rev.is_some() && !self.overwrite
    }

    /// Whether a change carrying it may go ahead on a thing at revision `now`
    /// ([`index::rev_ok`]).
    pub fn ok(&self, now: u64) -> bool {
        !self.checks() || self.rev == Some(now)
    }

    /// Whether a change carrying it overwrites a thing at revision `now` on purpose: a
    /// `rev` given that isn't `now`, and `overwrite` (refused without it). What it replaces
    /// is kept then ([`Index::keep_overwritten`]).
    pub fn overwrites(&self, now: u64) -> bool {
        self.overwrite && self.rev.is_some_and(|r| r != now)
    }
}

/// The answer for a version that isn't kept, or that the caller may not see.
const NO_SUCH_VERSION: &str = "no such version";

/// Whether a change to item `id` made against `seen` may go ahead: refused with
/// [`index::changed_elsewhere`] and the item as it is now when it changed since. An id
/// that isn't an item passes (the change itself says so). Called with the index held, the
/// same hold as the change.
pub(crate) fn check_rev(
    ix: &Index,
    id: &str,
    seen: Rev,
    meta: &BTreeMap<String, Value>,
    facts: &BTreeMap<String, (u64, u64, Value)>,
) -> Result<(), String> {
    let Some(e) = ix.get(id) else {
        return Ok(());
    };
    if seen.ok(e.rev) {
        return Ok(());
    }
    let now = entry_item(ix, e, meta, facts).map_or_else(|| e.to_json(), |i| i.to_json());
    Err(index::changed_elsewhere(&now))
}

/// One of the merging requests, `None` when `kind` isn't one.
pub(crate) fn request(
    lib: &LibraryServer,
    who: &Caller,
    kind: &str,
    v: &Value,
) -> Option<Result<Value, String>> {
    use crate::server::refuse_unknown_fields as check;
    Some(match kind {
        kinds::DUPLICATES => check(kind, v, &["prefer_holder", "kinds"]).map(|()| {
            let only = v["kinds"].as_array().map(|_| strings(&v["kinds"]));
            lib.duplicates(v["prefer_holder"].as_str(), only.as_deref())
        }),
        kinds::MERGE => {
            check(kind, v, &["keep", "drop", "by", "holder", "confirm"]).and_then(|()| {
                let by = v["by"]
                    .as_str()
                    .map(str::trim)
                    .filter(|b| !b.is_empty())
                    .map_or_else(
                        || {
                            if who.user.is_empty() {
                                "?".to_owned()
                            } else {
                                who.user.clone()
                            }
                        },
                        str::to_owned,
                    );
                // (Over the site: the machine it came from too, as a delete says.)
                let by = if who.machine.is_empty() {
                    by
                } else {
                    format!("{} ({by})", who.machine)
                };
                lib.merge(
                    who,
                    v["keep"].as_str().unwrap_or(""),
                    &strings(&v["drop"]),
                    &by,
                    v["holder"].as_str(),
                    v["confirm"] == true,
                )
            })
        }
        // (`how`, or `as`: how a copy merged into another comes back, `new` or `unmerge`. A
        // program on the library's machine says with `as` who it acts for: `how` then.)
        kinds::RESTORE => check(kind, v, &["id", "how"]).and_then(|()| {
            let how = v["how"].as_str().or(v["as"].as_str());
            lib.restore_as(v["id"].as_str().unwrap_or(""), how)
                .map(|e| json!({"id": e.id, "path": e.path}))
        }),
        kinds::REPLACED => check(kind, v, &["of"]).map(|()| lib.replaced(who, v["of"].as_str())),
        kinds::REPLACED_RESTORE => {
            check(kind, v, &["id", "rev", "overwrite", "holder"]).and_then(|()| {
                lib.replaced_restore(
                    who,
                    v["id"].as_str().unwrap_or(""),
                    Rev::of(v),
                    v["holder"].as_str(),
                )
            })
        }
        _ => return None,
    })
}

/// The strings of JSON array `v` (others left out).
fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str().map(str::to_owned))
        .collect()
}

/// The file name of library path `path`.
pub(crate) fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// How a copy under way is named beside its place: hidden, so no look takes it in, then
/// when it was begun (Unix seconds) and a random part.
const COPY_PREFIX: &str = ".idn-copy-";
/// A copy begun longer ago than this was left by a program that stopped.
const COPY_LEFT_S: u64 = 7 * 86_400;

/// A hidden name in the folder of `to` for what is to be put there once it is whole.
pub(crate) fn beside(to: &Path) -> PathBuf {
    to.with_file_name(format!(
        "{COPY_PREFIX}{}-{}.part",
        idn_common::epoch::secs(),
        index::new_id()
    ))
}

/// The hidden name the folder `from` gets while it is removed: as a [`beside`] begun long ago,
/// so what can't be removed goes at the next look at its folder ([`left_copy`]).
fn leaving(from: &Path) -> PathBuf {
    from.with_file_name(format!("{COPY_PREFIX}0-{}.part", index::new_id()))
}

/// Whether the file or folder named `name` is a copy a program that stopped left part way
/// ([`beside`]), or what is left of a folder being removed ([`leaving`]).
pub(crate) fn left_copy(name: &str) -> bool {
    begun_at(name).is_some_and(|at| at.saturating_add(COPY_LEFT_S) < idn_common::epoch::secs())
}

/// When the copy under way named `name` was begun (Unix seconds); `None`: not one's name.
fn begun_at(name: &str) -> Option<u64> {
    name.strip_prefix(COPY_PREFIX)?
        .strip_suffix(".part")?
        .split_once('-')?
        .0
        .parse()
        .ok()
}

/// How long after a look for halves left in a folder ([`clear_left_soon`]) the next one is.
const LEFT_LOOK_EVERY: Duration = Duration::from_secs(600);

/// The files copies left part way in the folder of `to`, which is about to be written to,
/// removed on a thread of their own ([`clear_left`]; the copy isn't held up): at most every
/// [`LEFT_LOOK_EVERY`] for one folder.
fn clear_left_soon(to: &Path) {
    static LOOKED: Mutex<BTreeMap<PathBuf, Instant>> = Mutex::new(BTreeMap::new());
    let Some(dir) = to.parent().map(Path::to_path_buf) else {
        return;
    };
    {
        let mut looked = LOOKED.lock_ok();
        looked.retain(|_, at| at.elapsed() < LEFT_LOOK_EVERY);
        if looked.contains_key(&dir) {
            return;
        }
        looked.insert(dir.clone(), Instant::now());
    }
    let _ = std::thread::Builder::new()
        .name("idn-left-copies".into())
        .spawn(move || clear_left(&dir, idn_common::fsutil::stale_temp_age()));
}

/// Removes from the folder `dir` itself the files a program that stopped left part way
/// ([`beside`]): begun, by their name, and last written to more than `older_than` ago, so
/// never one a slow copy still writes. A folder left part way stays for a look at the library
/// ([`left_copy`]): its own time doesn't tell whether a file in it is being written.
fn clear_left(dir: &Path, older_than: Duration) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let before = idn_common::epoch::secs().saturating_sub(older_than.as_secs());
    for e in rd.flatten() {
        if begun_at(&e.file_name().to_string_lossy()).is_none_or(|at| at >= before) {
            continue;
        }
        let path = e.path();
        // (Of the entry itself: a link is no file here.)
        let old = std::fs::symlink_metadata(&path)
            .is_ok_and(|m| m.is_file() && last_written(&m).is_some_and(|at| at < before));
        if old && let Err(e) = std::fs::remove_file(&path) {
            idn_open_protocol::log::log(&format!(
                "library: {}, left by a copy that was cut short, can't be removed: {e}",
                path.display()
            ));
        }
    }
}

/// When the file of `m` was last written to (Unix seconds). On Unix the later of its time and
/// of its last change of any kind: a copy just done has the time of what it was copied from.
fn last_written(m: &std::fs::Metadata) -> Option<u64> {
    let at = m.modified().ok()?;
    // (One from before 1970: old.)
    let at = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    #[cfg(unix)]
    let at = at.max(u64::try_from(std::os::unix::fs::MetadataExt::ctime(m)).unwrap_or(0));
    Some(at)
}

/// Moves the file `from` to `to`: renamed, or (another disk: an indexed share) copied with
/// its time kept and the original removed then. A folder (a recording) the same, whole.
/// A rename refused on one disk is the answer, with nothing changed.
/// Refused when something is at `to` already. Its new place is on the disk when this returns:
/// another copy of it may be deleted then. (An item back from the archive, its object deleted,
/// could be left where it was fetched to by a power cut, with an index that said it was here.)
pub(crate) fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    move_file_until(from, to, &AtomicBool::new(false))
}

/// [`move_file`], a copy to another disk given up once `stop` is set (the library
/// closes): the original stays, nothing is left at `to`.
pub(crate) fn move_file_until(from: &Path, to: &Path, stop: &AtomicBool) -> io::Result<()> {
    free_yet(to)?;
    clear_left_soon(to);
    match std::fs::rename(from, to) {
        Ok(()) => {
            sync_folder_of(to);
            return Ok(());
        }
        Err(e) if !copied_instead(&e, from, to) => return Err(e),
        Err(_) => {}
    }
    if std::fs::symlink_metadata(from)?.is_dir() {
        let tmp = beside(to);
        if let Err(e) = copy_dir(from, &tmp, stop).and_then(|()| put_in_place(&tmp, to)) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(e);
        }
        return remove_moved(from, to);
    }
    let at = std::fs::metadata(from)?.modified().ok();
    copy_whole(from, to, at, stop)?;
    remove_moved(from, to)
}

/// The original `from` of what was copied to `to` removed (gone already: as well). One that
/// can't be stays whole, and its copy is removed again. A folder goes out of sight at once
/// (one rename), then file by file; what can't be removed then goes at a later look. (Removed
/// in its place, a recording with a file open lost the files before that one, and the copy
/// stood in the way of every later try.)
pub(crate) fn remove_moved(from: &Path, to: &Path) -> io::Result<()> {
    if from.is_dir() {
        let gone = leaving(from);
        if let Err(e) = std::fs::rename(from, &gone) {
            if e.kind() == io::ErrorKind::NotFound {
                return Ok(());
            }
            let _ = std::fs::remove_dir_all(to);
            return Err(e);
        }
        if let Err(e) = std::fs::remove_dir_all(&gone) {
            idn_open_protocol::log::log(&format!(
                "library: {} was moved, but not all of its old folder could be removed (tried \
                 again later; it is in {}): {e}",
                from.display(),
                gone.display()
            ));
        }
        return Ok(());
    }
    if let Err(e) = std::fs::remove_file(from)
        && e.kind() != io::ErrorKind::NotFound
    {
        let _ = std::fs::remove_file(to);
        return Err(e);
    }
    Ok(())
}

/// [`move_file_until`] into the trash at `to`, on the library's own disk for most items: a
/// copy from another disk is refused when it would leave less than
/// [`KEEP_FREE`](crate::server::KEEP_FREE) free there. (Deleting a share's big files filled
/// the library's own disk.)
pub(crate) fn move_to_trash_dir(from: &Path, to: &Path, stop: &AtomicBool) -> io::Result<()> {
    free_yet(to)?;
    match std::fs::rename(from, to) {
        Ok(()) => return Ok(()),
        Err(e) if !copied_instead(&e, from, to) => return Err(e),
        Err(_) => {}
    }
    room_in_trash(from, to)?;
    move_file_until(from, to, stop)
}

/// Refused when a copy of the file or folder `from` at `to`, on the trash's disk, would leave
/// less than [`KEEP_FREE`](crate::server::KEEP_FREE) free there.
pub(crate) fn room_in_trash(from: &Path, to: &Path) -> io::Result<()> {
    use crate::server::KEEP_FREE;
    let m = std::fs::metadata(from)?;
    let size: u64 = if m.is_dir() {
        crate::recording::files(from).iter().map(|(_, n)| n).sum()
    } else {
        m.len()
    };
    if let Some(free) = to
        .parent()
        .and_then(|d| idn_open_protocol::diag::short_of_room(d, size, KEEP_FREE))
    {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!(
                "no room in the trash: {} MB free on its disk, {} MB needed (and {} GB kept free)",
                free / 1_000_000,
                size / 1_000_000,
                KEEP_FREE / 1_000_000_000
            ),
        ));
    }
    Ok(())
}

/// The file `from` copied to `to` with its permissions, given up once `stop` is set, with
/// [`LIBRARY_CLOSING`]. Whole and on the disk before it is at `to`: on any error nothing is
/// there. (Half a file stayed under its name when a disk filled up.) Refused when something
/// is at `to` already.
pub(crate) fn copy_until(from: &Path, to: &Path, stop: &AtomicBool) -> io::Result<()> {
    copy_whole(from, to, None, stop)
}

/// [`copy_until`], the copy given the time `at`.
pub(crate) fn copy_whole(
    from: &Path,
    to: &Path,
    at: Option<SystemTime>,
    stop: &AtomicBool,
) -> io::Result<()> {
    clear_left_soon(to);
    let tmp = beside(to);
    let done = copy_bytes(from, &tmp, at, stop).and_then(|()| put_in_place(&tmp, to));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

pub(crate) fn copy_bytes(
    from: &Path,
    to: &Path,
    at: Option<SystemTime>,
    stop: &AtomicBool,
) -> io::Result<()> {
    /// Copied between two looks at `stop`.
    const PIECE: u64 = 8 << 20;
    let mut r = std::fs::File::open(from)?;
    let m = r.metadata()?;
    let mut w = std::fs::File::create_new(to)?;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(Code::NotRunning.io(LIBRARY_CLOSING));
        }
        if io::copy(&mut (&mut r).take(PIECE), &mut w)? == 0 {
            break;
        }
        crate::index::reach::tick();
    }
    // (Not every share takes them.)
    let _ = w.set_permissions(m.permissions());
    w.sync_all()?;
    // (Last: the flush of a large file may take minutes, and one with an old time would look
    // left behind meanwhile.)
    if let Some(at) = at {
        let _ = w.set_modified(at);
        w.sync_all()?;
    }
    Ok(())
}

/// Refused when something is at `to`, or when that can't be told (a rename would replace what
/// is there).
fn free_yet(to: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(to) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{}: something is there already", to.display()),
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// What is whole at `tmp` ([`beside`]) put at `to`, and the folder synced: what it was copied
/// from may be removed then.
pub(crate) fn put_in_place(tmp: &Path, to: &Path) -> io::Result<()> {
    free_yet(to)?;
    std::fs::rename(tmp, to)?;
    sync_folder_of(to);
    Ok(())
}

/// The folder `from` copied to `to` (made), its files' times kept, each synced; links not
/// followed.
pub(crate) fn copy_dir(from: &Path, to: &Path, stop: &AtomicBool) -> io::Result<()> {
    std::fs::create_dir(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let t = e.file_type()?;
        if t.is_dir() {
            copy_dir(&src, &dst, stop)?;
        } else if t.is_file() {
            let at = e.metadata().and_then(|m| m.modified()).ok();
            copy_bytes(&src, &dst, at, stop)?;
        }
        crate::index::reach::tick();
    }
    let _ = idn_common::fsutil::sync_dir(to);
    Ok(())
}

impl LibraryServer {
    /// Copies of the same file: live items grouped by SHA-256 (groups of two or more),
    /// only those of `kinds` when given. `{"groups": [{"sha256", "suggest", "items":
    /// [{"id", "path", "size", "added", "holders", "sets", "writable", "kind", "used"}]}],
    /// "unhashed"}`: `suggest` the copy to keep (a hint only), `used` when the copy was
    /// last fetched or played (0 not known), `unhashed` how many items have no SHA-256
    /// yet (so "no copies" isn't said too early).
    pub fn duplicates(&self, prefer_holder: Option<&str>, kinds: Option<&[String]>) -> Value {
        self.index.lock_ok().duplicates(prefer_holder, kinds)
    }

    /// Merges each of `drop` into item `keep` (by `by`, for the trash), each all or nothing:
    /// `{"merged": [ids], "refused": [{"id", "why"}]}`. One held in use by a holder other
    /// than `holder` only with `confirm`. Who may delete may merge (not a viewer).
    pub fn merge(
        &self,
        who: &Caller,
        keep: &str,
        drop: &[String],
        by: &str,
        holder: Option<&str>,
        confirm: bool,
    ) -> Result<Value, String> {
        self.may_change()?;
        // (Those merged into it are each refused on their own.)
        self.items_there(&[keep])?;
        let copies = match who.role.as_str() {
            "viewer" => Vec::new(),
            _ => self.copied(|ix| ix.to_merge(keep, drop, holder, confirm)),
        };
        let mut ix = self.index.lock_ok();
        let (merged, refused) =
            ix.with_copies(copies, |ix| ix.merge(who, keep, drop, by, holder, confirm))?;
        if !merged.is_empty() {
            self.saved(&ix);
        }
        Ok(json!({
            "merged": merged,
            "refused": refused
                .iter()
                .map(|(id, why)| json!({"id": id, "why": why}))
                .collect::<Vec<_>>(),
        }))
    }

    /// The versions overwrites replaced, of item or set `of` only when given (an item
    /// through its aliases), newest first: `{"versions": [{"id", "what", "of", "at", "by",
    /// "was"}]}`, and `"deleted": true` for a set, entries or a folder of one that were
    /// deleted. A set's, or what was in a set, only when `who` may see the set (a set no longer
    /// there: only an administrator; a deleted set itself: who could see it).
    pub fn replaced(&self, who: &Caller, of: Option<&str>) -> Value {
        let ix = self.index.lock_ok();
        let versions: Vec<Value> = ix
            .replaced(None)
            .into_iter()
            .filter(|r| of.is_none_or(|o| r.of == o || ix.resolve(&r.of) == ix.resolve(o)))
            .filter(|r| ix.version_shown(who, r))
            .map(|r| {
                let mut v = r.to_json();
                if let Some(o) = v.as_object_mut() {
                    // (The count its days go by says nothing to others.)
                    o.remove("since");
                }
                v
            })
            .collect();
        json!({ "versions": versions })
    }

    /// Gives the item or set version `id` is of back what the version had: an item its
    /// title, tags, kind and programs' data (not its place or file); a set its name,
    /// items, entries, folders, layout, rights (while it is a top-level set) and holder
    /// (not its place in the tree); a set's entry its kind, name, item and data. Refused
    /// when it is no longer there, or `who` may not change it as for any change to it (a
    /// viewer never; an owned set only with its `holder`, or by an
    /// administrator), or it changed since `seen`. What it replaces is kept as a version in
    /// turn; the version given back is no longer kept. The item or set now; on the feed
    /// `changed` (an item), `set_changed {what: "restored"}` (a set).
    ///
    /// A deleted set, and entries or a folder deleted from one ([`Replaced::deleted`]), come back
    /// where they were: `seen` says nothing then.
    ///
    /// The bytes an item had that are only in the bucket ([`Replaced::in_store`]) are fetched
    /// from there after the answer, as [`archive_restore`](Self::archive_restore) does: the item
    /// is `cloud` until `restored` is told. The file it has now is kept as a version. A
    /// recording's come back as a recording of its own beside it.
    pub fn replaced_restore(
        &self,
        who: &Caller,
        id: &str,
        seen: Rev,
        holder: Option<&str>,
    ) -> Result<Value, String> {
        self.may_change()?;
        let of = {
            let ix = self.index.lock_ok();
            ix.replaced.get(id).map(|r| r.of.clone())
        };
        if let Some(of) = of {
            self.items_there(&[&of])?;
        }
        if who.role != "viewer" {
            self.stored_there(id)?;
        }
        let copies = match who.role.as_str() {
            "viewer" => Vec::new(),
            _ => self.copied(|ix| ix.to_put_file_back(id, seen)),
        };
        // (The facts locked before the index, as everywhere.)
        let meta = self.meta();
        let facts = self.known.facts.lock_ok();
        let mut ix = self.index.lock_ok();
        let r = ix.replaced.get(id).cloned().ok_or(NO_SUCH_VERSION)?;
        let by = who.label();
        if !ix.version_shown(who, &r) {
            return Err(NO_SUCH_VERSION.into());
        }
        let now = if r.deleted() {
            ix.deleted_put_back(who, &r, holder)?
        } else if r.what == "set" {
            ix.set_put_back(who, &r, seen, holder, &by)?
        } else if r.what == "entry" {
            // (An entry of a set: given back over the entry, as a change of it.)
            ix.entry_put_back(who, &r, seen, holder, &by)?
        } else {
            if who.role == "viewer" {
                return Err(LIBRARY_VIEWER.into());
            }
            let of = ix.resolve(&r.of).to_owned();
            // (A recording kept in the bucket comes back beside the one it was: that one needn't
            // be here.)
            let beside = r.in_store() && r.was["kind"] == crate::recording::KIND;
            if !beside && !ix.items.contains_key(&of) {
                return Err(if ix.trash.contains_key(&of) {
                    "the item is in the trash: put it back first".into()
                } else {
                    "the item is no longer in the library".into()
                });
            }
            if !beside {
                check_rev(&ix, &of, seen, &meta, &facts)?;
            }
            if r.in_store() {
                // (What was there before written first: the change alone is in its record.)
                self.saved(&ix);
                let back = ix.stored_put_back(&of, &r, &by)?;
                self.saved_as_one(&ix);
                let e = ix.items.get(&back).ok_or("no such item")?;
                let now = entry_item(&ix, e, &meta, &facts).map_or(Value::Null, |i| i.to_json());
                drop(ix);
                drop(facts);
                // (Not queued, a full queue: the item is in the bucket, to be brought back as any.)
                let _ = self.archive_restore(Some(&back), None, None);
                return Ok(now);
            }
            // (An item's bytes as they were: given back as new bytes are, those of now
            // kept as a version in turn.)
            if r.file() {
                let before = ix.kept_now();
                if let Err(e) = ix.with_copies(copies, |ix| ix.file_put_back(&of, &r, &by)) {
                    self.saved_if_kept(&ix, before);
                    return Err(e);
                }
            } else {
                ix.item_put_back(&of, &r.was, &by)?;
            }
            let e = ix.items.get(&of).ok_or("no such item")?;
            entry_item(&ix, e, &meta, &facts).map_or(Value::Null, |i| i.to_json())
        };
        ix.replaced.remove(id);
        self.saved(&ix);
        Ok(now)
    }
}

/// Where an item was referred to before [`Index::move_refs`].
pub(crate) struct Refs {
    /// Each set it was in: `[set, its place, its folder]` (no folder: the set's top).
    pub(crate) places: Vec<Value>,
    /// Each set's entry whose content it was: `[set, entry]`.
    pub(crate) entry_places: Vec<Value>,
    /// Who held it in use.
    pub(crate) holders: Vec<String>,
}

/// Item `k` given what `d` has beside it: its tags added (`k`'s title stays), programs'
/// data where `k` has none, its last use if later.
pub(crate) fn add_info(k: &mut Entry, d: &Entry) {
    for t in &d.tags {
        if k.tags.len() >= MAX_TAGS {
            break;
        }
        if !k.tags.iter().any(|x| x.to_lowercase() == t.to_lowercase()) {
            k.tags.push(t.clone());
        }
    }
    for (h, data) in &d.data {
        k.data.entry(h.clone()).or_insert_with(|| data.clone());
    }
    k.used = k.used.max(d.used);
}

impl Index {
    /// Item `id` as it is now kept (by `by`) as the version a change carrying `seen`
    /// replaces, when `seen` overwrites a newer revision ([`Rev::overwrites`]): the
    /// version's id. [`settle_kept`](Self::settle_kept) once the change is done.
    pub(crate) fn keep_overwritten(&mut self, id: &str, seen: Rev, by: &str) -> Option<String> {
        let id = self.resolve(id).to_owned();
        let e = self.items.get(&id)?;
        if !seen.overwrites(e.rev) {
            return None;
        }
        let was = e.to_json();
        Some(self.keep_replaced("item", &id, was, by))
    }

    /// Version `kept` ([`keep_overwritten`](Self::keep_overwritten)) let go of again when
    /// the change it was kept for changed nothing (refused, or the same as before: the
    /// item's or set's `rev` is still the version's).
    pub(crate) fn settle_kept(&mut self, kept: Option<String>) {
        let Some(k) = kept else {
            return;
        };
        let changed = self.replaced.get(&k).is_some_and(|r| {
            let now = if r.what == "set" {
                self.sets.get(&r.of).map(|s| s.rev)
            } else {
                self.items.get(&r.of).map(|e| e.rev)
            };
            now.is_some() && now != r.was["rev"].as_u64()
        });
        if !changed {
            self.replaced.remove(&k);
        }
    }

    /// Whether `who` sees version `r`: a set's, or of what was in one, as they see the set.
    fn version_shown(&self, who: &Caller, r: &Replaced) -> bool {
        match r.what.as_str() {
            "set" if r.deleted() => self.deleted_set_seen(who, r),
            "set" | "entries" | "folder" => self.version_seen(who, &r.of),
            "entry" => self.version_seen(who, r.was["set"].as_str().unwrap_or("")),
            _ => true,
        }
    }

    /// Whether `who` sees the versions of set `set`: one it may see; one no longer there
    /// only an administrator.
    fn version_seen(&self, who: &Caller, set: &str) -> bool {
        if self.sets.contains_key(set) {
            self.may_see_set(who, set)
        } else {
            who.admin()
        }
    }

    /// Item `id` given back what version `was` (its [`Entry`] JSON as kept) had: its
    /// title, tags, kind (a font's names with it) and programs' data; not its place or
    /// file. What it had is kept first as a version by `by` (so this can be undone too).
    /// Told `changed`, and `data_changed` for each holder whose data it changes.
    fn item_put_back(&mut self, id: &str, was: &Value, by: &str) -> Result<(), String> {
        let was = Entry::from_json(was).ok_or("the version can't be read")?;
        let now = self.items.get(id).cloned().ok_or("no such item")?;
        let data_changed: BTreeSet<String> = now
            .data
            .keys()
            .chain(was.data.keys())
            .filter(|h| now.data.get(*h) != was.data.get(*h))
            .cloned()
            .collect();
        self.keep_replaced("item", id, now.to_json(), by);
        let e = self.items.get_mut(id).ok_or("no such item")?;
        e.font = if was.kind == "font" {
            was.font.or(now.font)
        } else {
            None
        };
        e.title = was.title;
        e.tags = was.tags;
        e.kind = was.kind;
        e.data = was.data;
        self.note("changed", id);
        for h in data_changed {
            self.note_with("data_changed", id, Some(json!({ "holder": h })));
        }
        Ok(())
    }

    /// Whether the library may change the file at library path `path`: in its own folder,
    /// or on an indexed share with writing on.
    pub(crate) fn may_write(&self, path: &str) -> bool {
        match path.strip_prefix('@') {
            None => true,
            Some(rest) => rest
                .split_once('/')
                .and_then(|(n, _)| self.roots.get(n))
                .is_some_and(|r| r.write),
        }
    }

    /// Each item's sets (by id, in the sets' order; an alias listed as its item): those it
    /// is in, and those where it is an entry's content.
    fn sets_by_item(&self) -> BTreeMap<String, Vec<String>> {
        let mut m: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for s in self.sets.values() {
            for i in s
                .items
                .iter()
                .chain(s.entries.values().filter_map(|e| e.item.as_ref()))
            {
                let v = m.entry(self.resolve(i).to_owned()).or_default();
                if !v.contains(&s.id) {
                    v.push(s.id.clone());
                }
            }
        }
        m
    }

    /// [`LibraryServer::duplicates`].
    pub(crate) fn duplicates(
        &self,
        prefer_holder: Option<&str>,
        kinds: Option<&[String]>,
    ) -> Value {
        let wanted = |e: &Entry| kinds.is_none_or(|k| k.contains(&e.kind));
        let in_sets = self.sets_by_item();
        let sets_of = |id: &str| in_sets.get(id).cloned().unwrap_or_default();
        let preferred = |id: &str| {
            prefer_holder.is_some_and(|h| self.marks.get(h).is_some_and(|m| m.contains(id)))
        };
        let mut shas: Vec<&String> = self.shas.keys().collect();
        shas.sort();
        let mut groups = Vec::new();
        for sha in shas {
            let items: Vec<&Entry> = self.shas[sha]
                .iter()
                .filter_map(|id| self.items.get(id))
                .filter(|e| wanted(e))
                .collect();
            if items.len() < 2 {
                continue;
            }
            // Held by the preferred holder first, then in most sets, then the oldest.
            let suggest = items
                .iter()
                .min_by_key(|e| {
                    (
                        !preferred(e.id.as_str()),
                        std::cmp::Reverse(sets_of(e.id.as_str()).len()),
                        e.added,
                        e.id.clone(),
                    )
                })
                .map(|e| e.id.clone());
            let items: Vec<Value> = items
                .iter()
                .map(|e| {
                    json!({"id": e.id, "path": e.path, "size": e.size, "added": e.added,
                        "holders": self.holders(&e.id), "sets": sets_of(e.id.as_str()),
                        "writable": self.may_write(&e.path), "kind": e.kind, "used": e.used})
                })
                .collect();
            groups.push(json!({"sha256": sha, "suggest": suggest, "items": items}));
        }
        let unhashed = self
            .items
            .values()
            .filter(|e| e.sha256.is_none() && e.kind != crate::recording::KIND && wanted(e))
            .count();
        json!({"groups": groups, "unhashed": unhashed})
    }

    /// Why item `drop` can't be merged into item `keep` now; `None`: it can.
    pub(crate) fn merge_refusal(
        &self,
        keep: &str,
        drop: &str,
        holder: Option<&str>,
        confirm: bool,
    ) -> Option<String> {
        let Some(d) = self.items.get(drop) else {
            return Some(match self.aliases.get(drop) {
                Some(to) => format!("already merged into {to}"),
                None if self.trash.contains_key(drop) => "in the trash".into(),
                None => "no such item".into(),
            });
        };
        let Some(k) = self.items.get(keep) else {
            return Some("the item kept is no longer an item".into());
        };
        if d.id == k.id {
            return Some("the item kept".into());
        }
        if d.kind == crate::recording::KIND || k.kind == crate::recording::KIND {
            return Some("a recording isn't merged".into());
        }
        if let Err(why) = index::protected_refusal(d) {
            return Some(why);
        }
        if d.archived.is_some() {
            return Some(crate::archive::archived_refusal());
        }
        let (Some(a), Some(b)) = (&k.sha256, &d.sha256) else {
            return Some("its SHA-256 isn't worked out yet: try again shortly".into());
        };
        // (Just moved: the SHA-256 it had may not be its file's.)
        if k.unsettled || d.unsettled {
            return Some("its SHA-256 is being checked: try again shortly".into());
        }
        if a != b {
            return Some("not the same file (another SHA-256)".into());
        }
        if !self.may_write(&d.path) {
            return Some("on an indexed share the library may not write to".into());
        }
        if k.attached_to.as_deref() == Some(drop) || d.attached_to.as_deref() == Some(keep) {
            return Some("attached to the item kept".into());
        }
        // (Its attachments would go to the item kept, itself attached: attachments of an
        // attachment aren't kept.)
        if k.attached_to.is_some() && !self.attachments_of(drop).is_empty() {
            return Some("it has attached files, and the item kept is itself attached".into());
        }
        let others: Vec<String> = self
            .holders(drop)
            .into_iter()
            .filter(|h| Some(h.as_str()) != holder)
            .collect();
        if !others.is_empty() && !confirm {
            return Some(format!(
                "in use by {} (merging it anyway needs \"confirm\": true)",
                others.join(", ")
            ));
        }
        None
    }

    /// Merges each of `drop` into item `keep` ([`LibraryServer::merge`]): the ids merged,
    /// and those refused with why. An error only when `keep` isn't an item.
    #[allow(clippy::type_complexity)]
    pub(crate) fn merge(
        &mut self,
        who: &Caller,
        keep: &str,
        drop: &[String],
        by: &str,
        holder: Option<&str>,
        confirm: bool,
    ) -> Result<(Vec<String>, Vec<(String, String)>), String> {
        let keep = self.resolve(keep).to_owned();
        if !self.items.contains_key(&keep) {
            return Err("keep: no such item".into());
        }
        let (mut merged, mut refused) = (Vec::new(), Vec::new());
        for d in drop {
            if who.role == "viewer" {
                refused.push((d.clone(), LIBRARY_VIEWER.into()));
                continue;
            }
            if let Some(why) = self.merge_refusal(&keep, d, holder, confirm) {
                refused.push((d.clone(), why));
                continue;
            }
            match self.merge_into(&keep, d, by) {
                Ok(()) => merged.push(d.clone()),
                Err(why) => refused.push((d.clone(), why)),
            }
        }
        if !merged.is_empty() {
            self.note("changed", &keep);
        }
        Ok((merged, refused))
    }

    /// Merges item `drop` into item `keep` (both items, checked already), by `by`. Its
    /// file goes into the trash first, the one step that can fail: nothing else is changed
    /// when it does.
    fn merge_into(&mut self, keep: &str, drop: &str, by: &str) -> Result<(), String> {
        let d = self.items.get(drop).cloned().ok_or("no such item")?;
        let from = self
            .full(&d.path)
            .ok_or("its indexed share is no longer indexed")?;
        self.share_here(&d.path)?;
        let into = self.trash_dir_of(&d.path).join(drop);
        self.make_folder(&into).map_err(|x| x.to_string())?;
        if let Err(e) = self.move_to_trash_dir(&from, &into.join(file_name(&d.path))) {
            let late = Late::Merged {
                keep: keep.to_owned(),
                drop: d.clone(),
                by: by.to_owned(),
            };
            self.note_late(&e, &d.path, late);
            self.remove_empty(&into);
            return Err(e.to_string());
        }
        self.merged_into(keep, &d, by);
        Ok(())
    }

    /// Item `d`, whose file is in the trash's folder of its id, merged into item `keep` by `by`
    /// ([`merge_into`](Self::merge_into)).
    pub(crate) fn merged_into(&mut self, keep: &str, d: &Entry, by: &str) {
        let drop = d.id.as_str();
        // Told first: a program's map never shows it missing in between.
        self.note_with("merged", drop, Some(json!({"into": keep})));
        // Its id answers as the kept item from here on (and the ids merged into it).
        let followers = self.aliases_of(drop);
        self.take(drop);
        self.put_alias(drop, keep);
        let Refs {
            places,
            entry_places,
            holders,
        } = self.move_refs(drop, keep);
        if let Some(k) = self.items.get_mut(keep) {
            add_info(k, d);
        }
        // Its attachments: to the kept item, or merged into one of the kept item's with
        // the same role and SHA-256 (never a protected one).
        let mut repointed = Vec::new();
        for (aid, role) in self.attachments_of(drop) {
            if let Some(kid) = self.twin_attachment(keep, &aid, &role)
                && self
                    .items
                    .get(&aid)
                    .is_some_and(|a| self.may_write(&a.path))
                && self.merge_into(&kid, &aid, by).is_ok()
            {
                self.note("changed", &kid);
                continue;
            }
            if let Some(mut a) = self.take(&aid) {
                a.attached_to = Some(keep.to_owned());
                self.put(a);
                self.note("changed", &aid);
                repointed.push(aid);
            }
        }
        // Into the trash under its id, with what it had (what an unmerge puts back).
        let mut had = json!({"into": keep, "sets": places, "holders": holders});
        if !entry_places.is_empty() {
            had["entries"] = json!(entry_places);
        }
        if !repointed.is_empty() {
            had["attachments"] = json!(repointed);
        }
        if !followers.is_empty() {
            had["aliases"] = json!(followers);
        }
        self.trash.insert(
            drop.to_owned(),
            Trashed {
                entry: d.clone(),
                at: idn_common::epoch::secs(),
                by: by.to_owned(),
                merged: Some(had),
            },
        );
    }

    /// The attachment of item `keep` with role `role` and the same SHA-256 as item `aid`,
    /// which `aid` is merged into as its item is into `keep`. `None` for a protected `aid`: it
    /// isn't merged away, with its item either.
    pub(crate) fn twin_attachment(&self, keep: &str, aid: &str, role: &str) -> Option<String> {
        let sha = |id: &str| {
            let e = self.items.get(id).filter(|e| !e.unsettled)?;
            e.sha256.clone()
        };
        index::protected_refusal(self.items.get(aid)?).ok()?;
        let want = sha(aid)?;
        self.attachments_of(keep)
            .into_iter()
            .find(|(kid, krole)| krole == role && sha(kid).as_ref() == Some(&want))
            .map(|(kid, _)| kid)
    }

    /// What refers to item `drop` refers to item `keep` from now on: its places in sets,
    /// the sets' entries whose content it is, and its holders' marks. The sets' changes
    /// are told on the feed.
    pub(crate) fn move_refs(&mut self, drop: &str, keep: &str) -> Refs {
        // Its places in sets: the kept item there instead (once), in the same folder; the
        // entries whose content it is: the kept item theirs.
        let in_sets: Vec<String> = self
            .sets
            .values()
            .filter(|s| {
                s.items.iter().any(|i| i == drop)
                    || s.entries.values().any(|e| e.item.as_deref() == Some(drop))
            })
            .map(|s| s.id.clone())
            .collect();
        let (mut places, mut entry_places) = (Vec::new(), Vec::new());
        for sid in in_sets {
            let Some(s) = self.sets.get_mut(&sid) else {
                continue;
            };
            let mut items_told = None;
            if let Some(pos) = s.items.iter().position(|i| i == drop) {
                let had_keep = s.items.iter().any(|i| i == keep);
                let folder = s.list_of(drop).unwrap_or("").to_owned();
                if !had_keep {
                    s.items[pos] = keep.to_owned();
                    for i in s.layout.values_mut().flatten() {
                        if *i == drop {
                            *i = keep.to_owned();
                        }
                    }
                }
                s.items.retain(|i| i != drop);
                // (Where it was: its place among the set's items, and its folder.)
                let mut place = vec![json!(sid), json!(pos)];
                if !folder.is_empty() {
                    place.push(json!(folder));
                }
                places.push(Value::Array(place));
                items_told = Some(if had_keep { vec![] } else { vec![keep] });
            }
            let mut moved = Vec::new();
            for e in s.entries.values_mut() {
                if e.item.as_deref() == Some(drop) {
                    e.item = Some(keep.to_owned());
                    e.rev += 1;
                    moved.push(e.id.clone());
                    entry_places.push(json!([sid, e.id]));
                }
            }
            s.settle();
            s.rev += 1;
            let rev = s.rev;
            if let Some(added) = items_told {
                self.note_with(
                    "set_changed",
                    &sid,
                    Some(json!({"what": "items", "rev": rev, "added": added, "removed": [drop]})),
                );
            }
            if !moved.is_empty() {
                self.set_tell_entries(&sid, rev, &[], &[], &moved);
            }
        }
        // Holders' marks: on the kept item (once a holder).
        let mut holders = Vec::new();
        for (h, ids) in self.marks.iter_mut() {
            if ids.remove(drop) {
                ids.insert(keep.to_owned());
                holders.push(h.clone());
            }
        }
        Refs {
            places,
            entry_places,
            holders,
        }
    }

    /// Puts item `id` back from the trash ([`LibraryServer::restore_as`]): an ordinary
    /// one as [`Index::restore`] does (`how` not needed); a merged copy as `how` says,
    /// `"new"` or `"unmerge"`, refused without one.
    pub(crate) fn restore_as(&mut self, id: &str, how: Option<&str>) -> Result<Entry, String> {
        let t = self.trash.get(id).cloned().ok_or("not in the trash")?;
        if !matches!(how, None | Some("new") | Some("unmerge")) {
            return Err("as: \"new\" or \"unmerge\"".into());
        }
        let Some(had) = t.merged.clone() else {
            return self.restore(id);
        };
        match how {
            Some("new") => self.restore_new(&t),
            Some(_) => self.unmerge(&t, &had),
            None => Err(format!(
                "merged into {}: restore it with \"as\": \"new\" (a new item with a new id; its \
                 old id stays the kept item's) or \"unmerge\" (its old id back, with its sets \
                 and marks)",
                had["into"].as_str().unwrap_or("another item")
            )),
        }
    }

    /// Trashed item `t`'s file put back where it was ("NAME (2)" beside one of its name, or
    /// beside an archived item that has its place): its library path now. On an indexed share
    /// only while the library may write there (refused while its write switch is off); one no
    /// longer indexed: into the library's own folder. `how`: what is asked for
    /// ([`Late::Back`]).
    pub(crate) fn put_back(&self, t: &Trashed, how: &'static str) -> Result<String, String> {
        let name = file_name(&t.entry.path);
        let from = self.trashed_at(&t.entry.path, &t.entry.id).join(name);
        let (at, folder) = self.back_to(t)?;
        self.make_folder(&at).map_err(|x| x.to_string())?;
        let to = self
            .free_path(&folder, &at, name)
            .map_err(|x| x.to_string())?;
        if let Err(x) = self.move_file(&from, &at.join(file_name(&to))) {
            let (t, back) = (t.clone(), to.clone());
            self.note_late(&x, &to, Late::Back { t, how, to: back });
            return Err(x.to_string());
        }
        self.remove_empty(from.parent().unwrap_or(&from));
        Ok(to)
    }

    /// The folder trashed item `t`'s file goes back into ([`put_back`](Self::put_back)): on
    /// disk, and in the library.
    pub(crate) fn back_to(&self, t: &Trashed) -> Result<(PathBuf, String), String> {
        let path = &t.entry.path;
        let folder = path.rsplit_once('/').map_or("", |(f, _)| f);
        let (base, prefix, folder) = match folder.strip_prefix('@') {
            Some(rest) => {
                let (n, f) = rest.split_once('/').unwrap_or((rest, ""));
                // (Its folder still indexed but read-only now: refused, not put into the
                // library's own folder behind the person's back. Its folder no longer
                // indexed: the library's own folder is the one place left.)
                match self.roots.get(n) {
                    Some(r) if r.write => {
                        self.share_here(path)?;
                        (r.path.clone(), format!("@{n}/"), f)
                    }
                    Some(_) => {
                        return Err(index::READ_ONLY_SHARE.to_owned()
                            + ": turn it on to put the item back there");
                    }
                    None => (self.dir.clone(), String::new(), f),
                }
            }
            None => (self.dir.clone(), String::new(), folder),
        };
        let lib = format!("{prefix}{folder}");
        let at = base.join(folder);
        self.stays_in(&at).map_err(|e| e.to_string())?;
        Ok((at, lib.trim_end_matches('/').to_owned()))
    }

    /// Entry `e` put back: attached to the item it was attached to, if that is still an
    /// item (an alias: the item it answers as now); else its own.
    fn still_attached(&self, e: &mut Entry) {
        let to = e
            .attached_to
            .as_deref()
            .map(|a| self.resolve(a).to_owned())
            .filter(|a| self.items.contains_key(a));
        if to.is_none() {
            e.role.clear();
        }
        e.attached_to = to;
    }

    /// Merged copy `t` back as a new item with a new id (its old id stays an alias).
    fn restore_new(&mut self, t: &Trashed) -> Result<Entry, String> {
        let path = self.put_back(t, "new")?;
        self.back_as_new(t, path)
    }

    /// [`restore_new`](Self::restore_new), its file at library path `path` already.
    pub(crate) fn back_as_new(&mut self, t: &Trashed, path: String) -> Result<Entry, String> {
        let mut id = index::new_id();
        while self.known(&id) {
            id = index::new_id();
        }
        let mut e = t.entry.clone();
        e.id = id.clone();
        e.path = path;
        e.rev = 0;
        e.added = idn_common::epoch::secs();
        self.still_attached(&mut e);
        self.trash.remove(&t.entry.id);
        self.put(e);
        self.note("added", &id);
        self.items
            .get(&id)
            .cloned()
            .ok_or_else(|| "no such item".into())
    }

    /// Merged copy `t` back with its own id: the alias removed, its places in sets and its
    /// holders' marks put back where those sets and holders still are (the kept item keeps
    /// what it has), its attachments back from the kept item where still there.
    fn unmerge(&mut self, t: &Trashed, had: &Value) -> Result<Entry, String> {
        let id = t.entry.id.clone();
        if self.items.contains_key(&id) {
            return Err("an item with its id is in the library".into());
        }
        let path = self.put_back(t, "unmerge")?;
        self.unmerged(t, had, path)
    }

    /// [`unmerge`](Self::unmerge), its file at library path `path` already.
    pub(crate) fn unmerged(
        &mut self,
        t: &Trashed,
        had: &Value,
        path: String,
    ) -> Result<Entry, String> {
        let id = t.entry.id.clone();
        let from = had["into"].as_str().unwrap_or("").to_owned();
        self.remove_alias(&id);
        // The ids that were merged into it (and still answer as the item it went into).
        for f in strings(&had["aliases"]) {
            if self.aliases.get(&f).map(String::as_str) == Some(self.resolve(&from)) {
                self.put_alias(&f, &id);
            }
        }
        let mut e = t.entry.clone();
        e.path = path;
        self.still_attached(&mut e);
        self.trash.remove(&id);
        self.put(e);
        self.note_with("unmerged", &id, Some(json!({"from": from})));
        self.note("added", &id);
        for p in had["sets"].as_array().into_iter().flatten() {
            let (Some(sid), Some(pos)) = (p[0].as_str(), p[1].as_u64()) else {
                continue;
            };
            let Some(s) = self.sets.get_mut(sid) else {
                continue;
            };
            if s.items.contains(&id) || s.items.len() + s.entries.len() >= MAX_SET_ITEMS {
                continue;
            }
            let at = usize::try_from(pos)
                .unwrap_or(usize::MAX)
                .min(s.items.len());
            s.items.insert(at, id.clone());
            // (Back in its folder while that is still there; else at the set's top.)
            if let Some(f) = p[2].as_str().filter(|f| s.folders.contains_key(*f)) {
                s.layout.entry(f.to_owned()).or_default().push(id.clone());
            }
            s.settle();
            s.rev += 1;
            let rev = s.rev;
            self.note_with(
                "set_changed",
                sid,
                Some(json!({"what": "items", "rev": rev, "added": [id], "removed": []})),
            );
        }
        // The entries whose content it was, while still the item it went into.
        let mut entries: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for p in had["entries"].as_array().into_iter().flatten() {
            if let (Some(sid), Some(eid)) = (p[0].as_str(), p[1].as_str()) {
                entries
                    .entry(sid.to_owned())
                    .or_default()
                    .push(eid.to_owned());
            }
        }
        let into_now = self.resolve(&from).to_owned();
        for (sid, eids) in entries {
            let Some(s) = self.sets.get_mut(&sid) else {
                continue;
            };
            let mut back = Vec::new();
            for eid in eids {
                if let Some(e) = s.entries.get_mut(&eid)
                    && e.item
                        .as_deref()
                        .is_some_and(|i| i == from || i == into_now)
                {
                    e.item = Some(id.clone());
                    e.rev += 1;
                    back.push(eid);
                }
            }
            if back.is_empty() {
                continue;
            }
            s.rev += 1;
            let rev = s.rev;
            self.set_tell_entries(&sid, rev, &[], &[], &back);
        }
        for h in strings(&had["holders"]) {
            if let Some(ids) = self.marks.get_mut(&h)
                && ids.len() < MAX_MARKS
            {
                ids.insert(id.clone());
            }
        }
        for a in strings(&had["attachments"]) {
            if self
                .items
                .get(&a)
                .is_some_and(|x| x.attached_to.as_deref() == Some(from.as_str()))
                && let Some(mut x) = self.take(&a)
            {
                x.attached_to = Some(id.clone());
                self.put(x);
                self.note("changed", &a);
            }
        }
        self.items
            .get(&id)
            .cloned()
            .ok_or_else(|| "no such item".into())
    }
}

/// The library's client side of merging.
impl crate::Library {
    /// Copies of the same file in the library ([`LibraryServer::duplicates`]): `{"groups":
    /// [{"sha256", "suggest", "items": [{"id", "path", "size", "added", "holders", "sets",
    /// "writable", "kind", "used"}]}], "unhashed"}`; only items of `only_kinds` when not
    /// empty.
    pub fn duplicates(
        &self,
        prefer_holder: Option<&str>,
        only_kinds: &[&str],
    ) -> io::Result<Value> {
        let mut v = json!({ "prefer_holder": prefer_holder });
        if !only_kinds.is_empty() {
            v["kinds"] = json!(only_kinds);
        }
        self.ask_json(kinds::DUPLICATES, v.to_string().as_bytes())
    }

    /// Merges each of `drop` into item `keep` (`by`: who, for the trash): those merged,
    /// and those refused with why. One held in use by a holder other than `holder` only
    /// with `confirm`.
    #[allow(clippy::type_complexity)]
    pub fn merge(
        &self,
        keep: &str,
        drop: &[String],
        by: &str,
        holder: Option<&str>,
        confirm: bool,
    ) -> io::Result<(Vec<String>, Vec<(String, String)>)> {
        let v = self.ask_json(
            kinds::MERGE,
            json!({"keep": keep, "drop": drop, "by": by, "holder": holder, "confirm": confirm})
                .to_string()
                .as_bytes(),
        )?;
        let refused = v["refused"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| {
                (
                    r["id"].as_str().unwrap_or("").to_owned(),
                    r["why"].as_str().unwrap_or("").to_owned(),
                )
            })
            .collect();
        Ok((strings(&v["merged"]), refused))
    }

    /// Puts item `id` back from the trash; a copy merged into another as `how` says
    /// (`"new"`: a new id; `"unmerge"`: its own id back). Its id and path now.
    pub fn restore_as(&self, id: &str, how: &str) -> io::Result<(String, String)> {
        let v = self.ask_json(
            kinds::RESTORE,
            json!({"id": id, "as": how}).to_string().as_bytes(),
        )?;
        Ok((
            v["id"].as_str().unwrap_or("").to_owned(),
            v["path"].as_str().unwrap_or("").to_owned(),
        ))
    }

    /// The versions overwrites replaced ([`LibraryServer::replaced`]), of item or set `of`
    /// only when given, newest first.
    pub fn replaced(&self, of: Option<&str>) -> io::Result<Vec<Replaced>> {
        let v = self.ask_json(kinds::REPLACED, json!({ "of": of }).to_string().as_bytes())?;
        Ok(v["versions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Replaced::from_json)
            .collect())
    }

    /// Gives the item or set that version `id` ([`replaced`](Self::replaced)) is of back
    /// what the version had ([`LibraryServer::replaced_restore`]): the item or set now, as
    /// the library answers it ([`crate::Item::from_json`] or [`crate::Set::from_json`]
    /// reads it, by the version's `what`).
    pub fn replaced_restore(&self, id: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::REPLACED_RESTORE,
            json!({ "id": id }).to_string().as_bytes(),
        )
    }

    /// [`set_info`](crate::Library::set_info) made against revision `seen` of the item:
    /// refused with [`index::changed_elsewhere`]'s text when it changed since.
    pub fn set_info_rev(
        &self,
        id: &str,
        title: &str,
        tags: &[String],
        seen: Rev,
    ) -> io::Result<crate::Item> {
        let v = self.ask_json(
            kinds::SET,
            json!({"id": id, "title": title, "tags": tags, "rev": seen.rev,
                "overwrite": seen.overwrite})
            .to_string()
            .as_bytes(),
        )?;
        crate::Item::from_json(&v)
            .ok_or_else(|| io::Error::other("the library's item isn't readable"))
    }

    /// [`move_item`](crate::Library::move_item) made against revision `seen` of the item.
    /// Its path now.
    pub fn move_item_rev(
        &self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
        seen: Rev,
    ) -> io::Result<String> {
        let v = self.ask_json(
            kinds::MOVE,
            json!({"id": id, "folder": folder, "confirm": confirm, "rev": seen.rev,
                "overwrite": seen.overwrite})
            .to_string()
            .as_bytes(),
        )?;
        Ok(v["path"].as_str().unwrap_or("").to_owned())
    }

    /// Deletes item `id` into the trash as made against revision `seen` of it; held in
    /// use only with `confirm` (its name or id typed back, `reason` for the log). The
    /// holders overridden.
    pub fn delete_rev(
        &self,
        id: &str,
        by: &str,
        confirm: Option<&str>,
        reason: &str,
        seen: Rev,
    ) -> io::Result<Vec<String>> {
        let v = self.ask_json(
            kinds::DELETE,
            json!({"id": id, "by": by, "confirm": confirm, "reason": reason,
                "rev": seen.rev, "overwrite": seen.overwrite})
            .to_string()
            .as_bytes(),
        )?;
        Ok(strings(&v["overridden"]))
    }
}

#[cfg(test)]
mod tests;
