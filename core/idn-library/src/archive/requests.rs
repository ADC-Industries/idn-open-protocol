//! What is asked of the archive: the site's requests, a program's calls, and the opens of
//! archived items.

use super::jobs::{Ask, Job, What};
use super::{ARCHIVED, BUCKET_UNREACHABLE, RESTORING, archived_refusal, bucket_bytes};
use crate::index::{self, Archived, ArchivedFile, Entry};
use crate::listened::{ListenedPage, ListenedPick};
use crate::server::{Caller, LibraryServer, refuse_unknown_fields};
use crate::{Item, Library, kinds};
use idn_common::code::{Code, LIBRARY_NO_ITEM, LIBRARY_UNSAVED, LIBRARY_VIEWER, Refusal};
use idn_common::sync::LockOk as _;
use idn_open_protocol::channel::Peer;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

/// The archive's requests, `None` when `kind` isn't one:
/// - `archive` / `archive_copy` / `archive_restore` (`"keep"?`) `{"id"} | {"folder"}` →
///   `{"queued", "skipped"}`;
/// - `archive_forget_copy` `{"id"} | {"folder"}` → `{"forgotten", "skipped"}`;
/// - `archive_order` `{"ids"}` → `{"order"}`;
/// - `archive_cancel` `{"id"} | {"folder"}` and `archive_stop` `{}` → `{"stopped", "dropped"}`;
/// - `archive_hold_uploads` `{"on"}` → `{"uploads_held"}`;
/// - `archive_take_over` `{}` → `{"taken"}` (administrators only);
/// - `archive_status` `{}` → the archive's state;
/// - `hold` `{"id", "why"?}` → `{"hold", "path"}`, `release` `{"hold"}` → `{"released"}`;
/// - `pin` / `unpin` / `protect` / `unprotect` `{"id"}` → the item;
/// - `listened` `{"id"?, "user"?, "from"?, "to"?, "after"?, "limit"?}` → `{"on", "entries", "next"}`
///   (administrators only).
///
/// A viewer's token changes nothing; a protection is taken off by an administrator or by
/// whoever put it on.
pub(crate) fn request(
    lib: &LibraryServer,
    who: &Caller,
    kind: &str,
    v: &Value,
) -> Option<Result<Value, String>> {
    let id = || v["id"].as_str();
    let item = |r: Result<Item, String>| r.map(|i| i.to_json());
    let changes = who.role != "viewer";
    Some(match kind {
        kinds::ARCHIVE | kinds::ARCHIVE_COPY | kinds::ARCHIVE_FORGET_COPY => {
            refuse_unknown_fields(kind, v, &["id", "folder"]).and_then(|()| {
                if !changes {
                    return Err(LIBRARY_VIEWER.into());
                }
                let folder = v["folder"].as_str();
                match kind {
                    kinds::ARCHIVE => lib.archive(id(), folder),
                    kinds::ARCHIVE_COPY => lib.archive_copy(id(), folder),
                    _ => lib.archive_forget_copy(id(), folder),
                }
            })
        }
        kinds::ARCHIVE_RESTORE => refuse_unknown_fields(kind, v, &["id", "folder", "keep"])
            .and_then(|()| {
                if !changes {
                    return Err(LIBRARY_VIEWER.into());
                }
                let keep = match &v["keep"] {
                    Value::Null => None,
                    Value::Bool(b) => Some(*b),
                    _ => return Err("keep: true or false".into()),
                };
                lib.archive_restore(id(), v["folder"].as_str(), keep)
            }),
        kinds::ARCHIVE_ORDER => refuse_unknown_fields(kind, v, &["ids"]).and_then(|()| {
            if !changes {
                return Err(LIBRARY_VIEWER.into());
            }
            let ids = v["ids"].as_array().ok_or("ids: a list of ids")?;
            let ids: Option<Vec<String>> =
                ids.iter().map(|i| i.as_str().map(str::to_owned)).collect();
            Ok(lib.archive_order(&ids.ok_or("ids: a list of ids")?))
        }),
        kinds::ARCHIVE_CANCEL => refuse_unknown_fields(kind, v, &["id", "folder"]).and_then(|()| {
            if !changes {
                return Err(LIBRARY_VIEWER.into());
            }
            lib.archive_cancel(id(), v["folder"].as_str())
        }),
        kinds::ARCHIVE_HOLD_UPLOADS => refuse_unknown_fields(kind, v, &["on"]).and_then(|()| {
            if !changes {
                return Err(LIBRARY_VIEWER.into());
            }
            lib.archive_hold_uploads(v["on"].as_bool().ok_or("on: true or false")?)
        }),
        kinds::ARCHIVE_TAKE_OVER => refuse_unknown_fields(kind, v, &[]).and_then(|()| {
            if !who.admin() {
                return Err("only an administrator takes over the objects of a copy".into());
            }
            let taken = lib.archive_take_over(&who.label())?;
            Ok(json!({ "taken": taken }))
        }),
        kinds::ARCHIVE_STOP => refuse_unknown_fields(kind, v, &[]).and_then(|()| {
            if !changes {
                return Err(LIBRARY_VIEWER.into());
            }
            Ok(lib.archive_stop())
        }),
        kinds::ARCHIVE_STATUS => Ok(lib.archive_status()),
        // (A viewer's too: it plays, and changes nothing.)
        kinds::HOLD | kinds::RELEASE => lib.hold_request(who, kind, v),
        kinds::PIN | kinds::UNPIN => refuse_unknown_fields(kind, v, &["id"]).and_then(|()| {
            if !changes {
                return Err(LIBRARY_VIEWER.into());
            }
            item(lib.pin(id().unwrap_or(""), kind == kinds::PIN))
        }),
        kinds::PROTECT => refuse_unknown_fields(kind, v, &["id"]).and_then(|()| {
            if !changes {
                return Err(LIBRARY_VIEWER.into());
            }
            item(lib.protect_by(id().unwrap_or(""), who))
        }),
        kinds::UNPROTECT => refuse_unknown_fields(kind, v, &["id"]).and_then(|()| {
            // (By the machine's key and the user, not by the name shown: two machines may
            // have the same name. With no key kept, nobody's: an administrator's to take off.)
            let own = lib
                .index
                .lock_ok()
                .get(id().unwrap_or(""))
                .and_then(|e| e.protected.as_ref()?.who.clone())
                .is_some_and(|(key, user)| key == who.fingerprint && user == who.user);
            if !(who.admin() || (changes && own)) {
                return Err(
                    "only an administrator, or who protected it, unprotects an item".into(),
                );
            }
            item(lib.protect(id().unwrap_or(""), false, &who.label()))
        }),
        kinds::LISTENED => {
            let known = ["id", "user", "from", "to", "after", "limit"];
            refuse_unknown_fields(kind, v, &known).and_then(|()| {
                if !who.admin() {
                    return Err("only the site's administrators read who listened".into());
                }
                let pick: ListenedPick = if v.is_object() {
                    serde_json::from_value(v.clone()).map_err(|e| format!("listened: {e}"))?
                } else {
                    ListenedPick::default()
                };
                Ok(json!(lib.listened(&pick)))
            })
        }
        _ => return None,
    })
}

/// Item `id` left out of the queue for `why`, as the calls answer it.
fn left(id: &str, why: &Refusal) -> Value {
    json!({"id": id, "why": why.text, "code": why.code})
}

impl LibraryServer {
    /// Item `id`'s file in the library's folder (a recording's folder), for what needs the
    /// file itself (a desk playing it, an edit): refused with [`ARCHIVED`] while its bytes are
    /// in the bucket. Take a hold while you use the path ([`hold`](Self::hold) gives both):
    /// without one the file may be archived any time.
    pub fn local_path(&self, id: &str) -> Result<PathBuf, String> {
        let folder = {
            let ix = self.index.lock_ok();
            let e = ix.get(id).ok_or("no such item")?;
            if e.archived.is_some() {
                return Err(archived_refusal());
            }
            (e.kind == crate::recording::KIND)
                .then(|| ix.full(&e.path))
                .flatten()
        };
        // (Looked at with the index let go, as a file is.)
        match folder {
            Some(p) => p.is_dir().then_some(p),
            None => self.path_of(id),
        }
        .ok_or_else(|| "no such item".into())
    }

    /// What a read that needs archived item `id`'s bytes here is answered (a fetch over
    /// the file channel; a recording's track fetched, which opens the recording). With
    /// [`super::ArchiveSettings::restore_on_open`] its restore is queued ahead of the others and
    /// the answer is [`RESTORING`] with how far it is ([`BUCKET_UNREACHABLE`] while the
    /// bucket doesn't answer); refused with [`ARCHIVED`] when it is bigger than
    /// [`super::ArchiveSettings::restore_on_open_max_mb`] (the application asks the person, then
    /// restores it), when its restore failed lately (why), or with the setting off.
    pub(crate) fn opened_archived(&self, id: &str) -> String {
        let Some(set) = self.archive.set.lock_ok().clone() else {
            return format!("{BUCKET_UNREACHABLE}: the library has no bucket set");
        };
        if !set.restore_on_open {
            return archived_refusal();
        }
        let Some((real, size)) = self
            .index
            .lock_ok()
            .get(id)
            .filter(|e| e.archived.is_some())
            .map(|e| (e.id.clone(), bucket_bytes(e)))
        else {
            return "no such item".into();
        };
        let max = set.restore_on_open_max_mb.saturating_mul(1 << 20);
        if max > 0 && size > max {
            return format!(
                "{ARCHIVED}: {} MB in the library's bucket, more than is brought back by itself ({} MB): restore it first",
                size.div_ceil(1 << 20),
                set.restore_on_open_max_mb
            );
        }
        let mut j = self.archive.jobs.lock_ok();
        let lately = j
            .failed
            .get(&real)
            .filter(|f| f.what.restores() && f.at.elapsed() < set.retry_max);
        if let Some(f) = lately {
            return format!("{ARCHIVED}: bringing it back failed: {}", f.why);
        }
        // (Asked for already, its object to be kept or not: as that says.)
        let down = &j.down;
        let asked = down
            .running
            .iter()
            .chain(&down.queue)
            .find(|q| q.id == real);
        let job = Job {
            id: real.clone(),
            what: asked.map_or(What::Restore(None), |q| q.what),
        };
        if let Err(why) = j.put(job.clone(), true, set.queue_max) {
            return format!("{ARCHIVED}: its restore can't be queued now ({why})");
        }
        if j.waiting() {
            let last = j.last_error.clone().unwrap_or_default();
            let why = last
                .strip_prefix(BUCKET_UNREACHABLE)
                .map_or(last.as_str(), |w| w.trim_start_matches(':').trim());
            // (None: the location works again, and is asked in a moment.)
            let why = match why {
                "" => String::new(),
                why => format!(" ({why})"),
            };
            return format!("{BUCKET_UNREACHABLE}: its restore waits for the bucket{why}");
        }
        let (done, total) = match (j.down.running.as_ref() == Some(&job), j.down.progress) {
            (true, Some(p)) => p,
            _ => (0, size),
        };
        format!(
            "{RESTORING}: {done} of {total} bytes back from the library's bucket (ask again shortly)"
        )
    }

    /// The items of `id` (one) or `folder` (each item in it, at any depth; "" the whole
    /// library), by id.
    fn ids_of(
        ix: &index::Index,
        id: Option<&str>,
        folder: Option<&str>,
    ) -> Result<Vec<String>, String> {
        match (id, folder) {
            (Some(id), None) => Ok(vec![ix.get(id).ok_or(LIBRARY_NO_ITEM)?.id.clone()]),
            (None, Some(f)) => {
                let f = f.trim_matches('/');
                Ok(ix
                    .items()
                    .filter(|e| f.is_empty() || e.path.starts_with(&format!("{f}/")))
                    .map(|e| e.id.clone())
                    .collect())
            }
            _ => Err("id or folder (one of them)".into()),
        }
    }

    /// Queues `what` for `ids`: those queued, and those left with why.
    pub(super) fn enqueue(
        &self,
        ids: Vec<(String, Option<Refusal>)>,
        what: What,
    ) -> Result<Value, String> {
        let max = self
            .archive
            .set
            .lock_ok()
            .as_ref()
            .map(|s| s.queue_max)
            .ok_or("the library has no bucket set")?;
        let mut j = self.archive.jobs.lock_ok();
        let (mut queued, mut skipped) = (Vec::new(), Vec::new());
        for (id, why) in ids {
            if let Some(why) = why {
                skipped.push(left(&id, &why));
                continue;
            }
            let job = Job {
                id: id.clone(),
                what,
            };
            match j.put(job, false, max) {
                Ok(()) => {
                    // (Asked for again: how it failed before is no longer said.)
                    j.failed.remove(&id);
                    queued.push(id);
                }
                Err(why) => skipped.push(left(&id, &why)),
            }
        }
        Ok(json!({"queued": queued, "skipped": skipped}))
    }

    /// Queues item `id`, or every item in `folder` ("" the whole library), to be
    /// archived: `{"queued": [ids], "skipped": [{"id", "why", "code"}]}`. Not an item of an
    /// indexed folder, one archived already, one whose SHA-256 isn't known yet, one whose
    /// new bytes are coming in, one pinned, one in use: held by a program
    /// ([`hold`](Self::hold)), read through the library lately
    /// ([`super::ArchiveSettings::drop_idle`]), or a recording being made or fetched, with an
    /// edit list of it open, or read lately ([`super::ArchiveSettings::recording_idle`]). A
    /// protected item is archived when asked. One in both places is not sent again: its file is
    /// compared with what was sent, its object looked at, and the file removed.
    pub fn archive(&self, id: Option<&str>, folder: Option<&str>) -> Result<Value, String> {
        self.ask_for(id, folder, Ask::Archive, What::Archive)
    }

    /// Queues item `id`, or every item in `folder`, to have a copy sent to the bucket, its file
    /// kept: as [`archive`](Self::archive) answers. Also one pinned, or in use by its readers;
    /// not one whose new bytes are coming in, nor a recording still being made.
    pub fn archive_copy(&self, id: Option<&str>, folder: Option<&str>) -> Result<Value, String> {
        self.ask_for(id, folder, Ask::Copy, What::Copy)
    }

    /// Queues `what` for the items of `id` or `folder` that `ask` allows.
    fn ask_for(
        &self,
        id: Option<&str>,
        folder: Option<&str>,
        ask: Ask<'_>,
        what: What,
    ) -> Result<Value, String> {
        self.may_change()?;
        let busy = self.busy();
        let ids = {
            let ix = self.index.lock_ok();
            Self::ids_of(&ix, id, folder)?
                .into_iter()
                // (A folder's items that are so already are not listed as skipped.)
                .filter(|i| {
                    let so = ix.get(i).is_some_and(|e| {
                        e.archived.is_some() || (what == What::Copy && e.copy.is_some())
                    });
                    id.is_some() || !so
                })
                .map(|i| {
                    // (Each one's file looked at: a whole library's take a while.)
                    self.go_on()?;
                    let why = ix
                        .get(&i)
                        .and_then(|e| self.archive_refusal(&ix, e, &busy, ask));
                    Ok::<_, String>((i, why))
                })
                .collect::<Result<Vec<_>, String>>()?
        };
        self.enqueue(ids, what)
    }

    /// The copies in the bucket of item `id`, or of every item in `folder`, let go of: the
    /// items in both places are only here again, their objects deleted shortly
    /// (`{"forgotten": [ids], "skipped": [{"id", "why", "code"}]}`). The object of an item from
    /// a copy of a library is only known no more.
    ///
    /// Each item's files are read first, whole: a copy goes only while the file here has the
    /// size and SHA-256 that were sent, and is left (in `skipped`) while the file isn't here
    /// ([`Code::Cloud`]), has other bytes ([`Code::CopyDiffers`]), or its disk is away or it
    /// changes meanwhile ([`Code::Busy`]).
    pub fn archive_forget_copy(
        &self,
        id: Option<&str>,
        folder: Option<&str>,
    ) -> Result<Value, String> {
        self.may_change()?;
        let ids: Vec<String> = {
            let ix = self.index.lock_ok();
            let has_copy = |i: &str| ix.get(i).is_some_and(|e| e.copy.is_some());
            Self::ids_of(&ix, id, folder)?
                .into_iter()
                .filter(|i| id.is_some() || has_copy(i))
                .collect()
        };
        let (mut forgotten, mut skipped) = (Vec::new(), Vec::new());
        for i in ids {
            let done = self.forget_copy_of(&i);
            // (A read ends with the library: not the file's fault.)
            self.go_on()?;
            match done {
                Ok(()) => forgotten.push(i),
                Err(why) => skipped.push(left(&i, &why)),
            }
        }
        // (The objects deleted at the archive's next turn.)
        self.archive.jobs.lock_ok().tidy_at = None;
        Ok(json!({"forgotten": forgotten, "skipped": skipped}))
    }

    /// Item `id`'s copy let go of, its files here read just now and found to be what was sent.
    fn forget_copy_of(&self, id: &str) -> Result<(), Refusal> {
        let (e, copy, root) = {
            let ix = self.index.lock_ok();
            let (e, copy) = ix
                .get(id)
                .and_then(|e| Some((e.clone(), e.copy.clone()?)))
                .ok_or_else(|| Code::Failed.why("it isn't both here and in the bucket"))?;
            ix.copys_disk_is_there(&e)?;
            let root = ix
                .full(&e.path)
                .ok_or_else(|| Code::Failed.why("no such folder"))?;
            (e, copy, root)
        };
        // (Read with the index let go.)
        let seen = self.as_the_copy(&copy, &root)?;
        let mut ix = self.index.lock_ok();
        let same = ix.get(id).is_some_and(|now| {
            now.path == e.path && now.copy.as_ref().is_some_and(|c| c.key == copy.key)
        });
        if !same || !seen.iter().all(|(at, f)| ix.as_kept(at, f)) {
            return Err(Code::Busy.why("it changed as its file was read: its copy stays"));
        }
        ix.copys_disk_is_there(&e)?;
        ix.forget_copy_asked(id);
        if let Some(e) = ix.items.get_mut(id) {
            e.rev += 1;
        }
        ix.tell("copy_forgotten", id, None);
        self.saved(&ix);
        Ok(())
    }

    /// The files of an item, its file or folder at `root`, read now and each found to have the
    /// size and SHA-256 `copy` was sent with: where each is, with the time it has.
    fn as_the_copy(
        &self,
        copy: &Archived,
        root: &Path,
    ) -> Result<Vec<(PathBuf, ArchivedFile)>, Refusal> {
        let gone = || Code::Cloud.why("its file isn't here now: its copy may be all there is");
        let other = || Code::CopyDiffers.why("its file has other bytes than its copy: both stay");
        let at = |f: &ArchivedFile| match f.file.as_str() {
            "" => root.to_owned(),
            file => root.join(file),
        };
        let look = |at: &Path| {
            std::fs::metadata(at).map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => gone(),
                _ => Code::Failed.why(format_args!("its file can't be read: {e}")),
            })
        };
        if copy.files.is_empty() {
            return Err(Code::Failed.why("what was sent of it isn't known"));
        }
        // (A recording's small files change after they were sent, and are sent again: that each
        // is here is enough. Those of a copy of another library stay in the bucket.)
        for f in copy.small.iter().filter(|_| !copy.from_copy) {
            look(&at(f))?;
        }
        let mut seen = Vec::new();
        for f in &copy.files {
            let at = at(f);
            let m = look(&at)?;
            if !m.is_file() || m.len() != f.size {
                return Err(other());
            }
            let sha256 = index::sha256_of_until(&at, 0, &self.work.stop)
                .map_err(|e| Code::Failed.why(format_args!("its file can't be read: {e}")))?;
            if !sha256.eq_ignore_ascii_case(&f.sha256) {
                return Err(other());
            }
            let mtime = index::mtime_of(&m);
            seen.push((at, ArchivedFile { mtime, ..f.clone() }));
        }
        Ok(seen)
    }

    /// Queues archived item `id`, or every archived item in `folder`, to be brought back
    /// into the library's folder: as [`archive`](Self::archive) answers. `keep`: its object kept,
    /// the item in both places then, or deleted (`None`: as the settings say,
    /// [`super::ArchiveSettings::keep_copy_on_restore`]).
    pub fn archive_restore(
        &self,
        id: Option<&str>,
        folder: Option<&str>,
        keep: Option<bool>,
    ) -> Result<Value, String> {
        self.may_change()?;
        let ids = {
            let ix = self.index.lock_ok();
            Self::ids_of(&ix, id, folder)?
                .into_iter()
                .filter_map(|i| {
                    let archived = ix.get(&i).is_some_and(|e| e.archived.is_some());
                    match (archived, id.is_some()) {
                        (true, _) => Some((i, None)),
                        (false, true) => Some((i, Some(Code::Failed.why("not archived")))),
                        (false, false) => None,
                    }
                })
                .collect::<Vec<_>>()
        };
        self.enqueue(ids, What::Restore(keep))
    }

    /// The archived items to be brought back in the order `ids` gives, the others after them
    /// as they were: `{"order": [ids]}`, the next first. The one under way makes way for one
    /// ahead of it, and goes on at its turn from what it has; one that doesn't wait is passed
    /// over.
    pub fn archive_order(&self, ids: &[String]) -> Value {
        let ids: Vec<String> = ids.iter().map(|i| self.real_id(i)).collect();
        json!({"order": self.archive.jobs.lock_ok().order(&ids)})
    }

    /// The jobs of item `id`, or of every item in `folder`, given up: one under way stopped
    /// (what it sent or fetched is let go of; `archive_failed` with the code `cancelled`), one
    /// waiting taken out: `{"stopped": [ids], "dropped": [ids]}`. The items stay where they
    /// are.
    pub fn archive_cancel(&self, id: Option<&str>, folder: Option<&str>) -> Result<Value, String> {
        let ids = Self::ids_of(&self.index.lock_ok(), id, folder)?;
        Ok(self.cancel_jobs(Some(&ids.into_iter().collect())))
    }

    /// Every job given up, as [`archive_cancel`](Self::archive_cancel).
    pub fn archive_stop(&self) -> Value {
        self.cancel_jobs(None)
    }

    /// The jobs of the items `ids` (`None`: every one) given up.
    fn cancel_jobs(&self, ids: Option<&HashSet<String>>) -> Value {
        let (stopped, dropped) = {
            let mut j = self.archive.jobs.lock_ok();
            let r = j.cancel(ids);
            // (What was sent of them deleted at the archive's next turn.)
            j.tidy_at = None;
            r
        };
        for id in &dropped {
            self.forget_fetched(id);
        }
        json!({"stopped": stopped, "dropped": dropped})
    }

    /// Nothing sent to the bucket from now on (`on`), or uploads let go on: kept with the
    /// library until it is asked for again. The one under way rests, and goes on later from
    /// where it was; restores go on, and so do removals of files whose bytes are in the bucket
    /// already. `{"uploads_held"}`.
    pub fn archive_hold_uploads(&self, on: bool) -> Result<Value, String> {
        self.may_change()?;
        let mut ix = self.index.lock_ok();
        if ix.uploads_held != on {
            ix.uploads_held = on;
            if !self.saved_whether(&ix) {
                ix.uploads_held = !on;
                return Err(LIBRARY_UNSAVED.into());
            }
        }
        let mut j = self.archive.jobs.lock_ok();
        j.uploads_held = on;
        if on {
            j.rest_upload();
        }
        Ok(json!({ "uploads_held": on }))
    }

    /// The objects of every item taken from a copy of a library
    /// ([`index::Archived::from_copy`]) are this library's own from now on: deleted once it
    /// needs them no more, as those it sent itself. How many items that changed; who did it
    /// (`by`) is said in the log.
    ///
    /// Only for when the library that copy was made of is gone for good (its PC died): one
    /// still there has its items at the same objects, and would lose them as this one deletes
    /// its own. There is no undo.
    pub fn archive_take_over(&self, by: &str) -> Result<usize, String> {
        self.may_change()?;
        let mut ix = self.index.lock_ok();
        let n = ix.take_over();
        if n > 0 && !self.saved_whether(&ix) {
            // (Written with the next write that works. Said, for whoever asked to see to it.)
            self.touched(&ix);
            return Err(LIBRARY_UNSAVED.into());
        }
        drop(ix);
        let by = if by.is_empty() {
            "a program on the library's machine"
        } else {
            by
        };
        idn_open_protocol::log::log(&format!(
            "library: audit: {by} took over the archived objects of the library this one was \
             restored from: {n} items' objects are this library's own now, and deleted with them"
        ));
        Ok(n)
    }

    /// Item `id` pinned (`on`: never archived, by the rule or asked) or not: the item now.
    pub fn pin(&self, id: &str, on: bool) -> Result<Item, String> {
        self.flag(id, |e| {
            if e.pinned == on {
                return false;
            }
            e.pinned = on;
            true
        })
    }

    /// Item `id` protected by `by` (`on`) or not: a protected item can't be deleted,
    /// replaced, merged away or removed by a rule until unprotected (archiving it is still
    /// allowed: a move, not a removal). Over the site only an administrator unprotects one
    /// protected here. The item now.
    pub fn protect(&self, id: &str, on: bool, by: &str) -> Result<Item, String> {
        self.set_protected(
            id,
            on.then(|| index::Protected {
                by: by.to_owned(),
                at: idn_common::epoch::secs(),
                who: None,
            }),
        )
    }

    /// Item `id` protected by `who`, who may unprotect it again when they have a key (a
    /// program on the library's machine has none, and is told apart by nothing: its
    /// administrators may). The item now.
    fn protect_by(&self, id: &str, who: &Caller) -> Result<Item, String> {
        self.set_protected(
            id,
            Some(index::Protected {
                by: who.label(),
                at: idn_common::epoch::secs(),
                who: (!who.fingerprint.is_empty())
                    .then(|| (who.fingerprint.clone(), who.user.clone())),
            }),
        )
    }

    /// Item `id`'s protection as `to` says; one protected already stays its first
    /// protector's.
    fn set_protected(&self, id: &str, to: Option<index::Protected>) -> Result<Item, String> {
        self.flag(id, move |e| {
            if e.protected.is_some() == to.is_some() {
                return false;
            }
            e.protected = to;
            true
        })
    }

    /// Item `id`'s entry changed by `change` (`true`: it changed; told on the feed).
    fn flag(&self, id: &str, change: impl FnOnce(&mut Entry) -> bool) -> Result<Item, String> {
        self.may_change()?;
        self.items_there(&[id])?;
        {
            let mut ix = self.index.lock_ok();
            let id = ix.get(id).ok_or("no such item")?.id.clone();
            let changed = ix.items.get_mut(&id).is_some_and(change);
            if changed {
                ix.note("changed", &id);
                self.saved(&ix);
            }
        }
        self.item(id).ok_or_else(|| "no such item".into())
    }
}

impl LibraryServer {
    /// A play link made, or a fetch begun, for item `id` by machine `from` (`how`:
    /// `link`, `fetch`): its last use kept ([`note_used`](Self::note_used)) and, with the
    /// listened-to log on ([`set_listened`](Self::set_listened)), written there with the
    /// user the site token in the request `ask` names (its JSON; `null`: a request that
    /// carries none). A token that isn't good names no one: playing needs none, so it
    /// isn't refused for one.
    pub fn note_played(&self, from: &Peer, ask: &Value, id: &str, how: &str) {
        self.note_used(id);
        if self.archive.listened.on() {
            let who = self
                .caller(from, ask)
                .unwrap_or_else(|_| crate::server::Caller::over(from));
            let id = self
                .index
                .lock_ok()
                .get(id)
                .map_or_else(|| id.to_owned(), |e| e.id.clone());
            self.archive.listened.record(&self.dir, &who, &id, how);
        }
    }

    /// The listened-to log on (`on`; off by default) or off, each entry kept `keep_days`
    /// (1 to 3650; default 365).
    pub fn set_listened(&self, on: bool, keep_days: u32) -> Result<(), String> {
        if !(1..=3650).contains(&keep_days) {
            return Err("listened: keep_days, 1 to 3650".into());
        }
        self.archive.listened.set(on, keep_days);
        Ok(())
    }

    /// The page of the listened-to log `pick` asks for ([`idn_common::listened`]): `{"on",
    /// "entries": [{"seq", "at", "id", "user", "machine", "how"}], "next"}` (`next`: `null`
    /// once there is no more).
    pub fn listened(&self, pick: &ListenedPick) -> ListenedPage {
        let mut pick = pick.clone();
        pick.id = pick.id.map(|id| self.real_id(&id));
        self.archive.listened.read(&self.dir, &pick)
    }

    /// The file behind a channel file id for machine `from` ([`file`](Self::file)); a
    /// fetch of an item written in the listened-to log, with the user of the site token
    /// `token` (as [`note_played`](Self::note_played) names it). `Ok(None)`: no such file here
    /// (answered so). An archived item's, or an archived recording's track (which opens
    /// the recording), is brought back by itself and refused meanwhile with
    /// [`RESTORING`] and how far it is ([`opened_archived`](Self::opened_archived):
    /// [`ARCHIVED`] when it isn't brought back by itself, [`BUCKET_UNREACHABLE`] while the
    /// bucket doesn't answer); with [`super::ArchiveSettings::restore_on_open`] off it is fetched
    /// from the bucket first and served from there (a slower start).
    pub fn file_for(
        &self,
        from: &Peer,
        id: &str,
        token: Option<&str>,
    ) -> Result<Option<PathBuf>, String> {
        let Some(rest) = id.strip_prefix(crate::FILE_PREFIX) else {
            return Ok(self.file(id));
        };
        let (item, file) = match rest.split_once('/') {
            Some((i, f)) => (i, Some(f)),
            None => (rest, None),
        };
        let ask = token.map_or(Value::Null, |t| json!({ "token": t }));
        // (A recording's small files stay in its folder: served from there as any.)
        let in_bucket = match file {
            Some(f) => self.archived_file(item, f),
            None => self.is_archived(item),
        };
        if in_bucket {
            let open = self
                .archive
                .set
                .lock_ok()
                .as_ref()
                .is_none_or(|s| s.restore_on_open);
            if open {
                return Err(self.opened_archived(item));
            }
            let p = self.staged(item, file)?;
            if file.is_none() {
                self.note_played(from, &ask, item, "fetch");
            } else {
                self.note_item_read(item);
            }
            return Ok(Some(p));
        }
        if file.is_none() {
            let Some(p) = self.file(id) else {
                return Ok(None);
            };
            if self.archive.listened.on() {
                self.note_played(from, &ask, item, "fetch");
            }
            return Ok(Some(p));
        }
        Ok(self.file(id))
    }

    /// Item `id`'s own id (an alias: the item it answers as now).
    pub(crate) fn real_id(&self, id: &str) -> String {
        self.index
            .lock_ok()
            .get(id)
            .map_or_else(|| id.to_owned(), |e| e.id.clone())
    }
}

impl Library {
    /// Archives item `id` (its bytes moved into the library's bucket; it still plays and
    /// fetches from there): `{"queued": [ids], "skipped": [{"id", "why", "code"}]}`. One with a
    /// copy there already is not sent again.
    pub fn archive(&self, id: &str) -> io::Result<Value> {
        self.ask_json(kinds::ARCHIVE, json!({ "id": id }).to_string().as_bytes())
    }

    /// Archives every item in `folder` ("" the whole library), as [`archive`](Self::archive).
    pub fn archive_folder(&self, folder: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE,
            json!({ "folder": folder }).to_string().as_bytes(),
        )
    }

    /// Brings archived item `id` back into the library's folder (what an edit, a replace
    /// or a desk playing it needs): as [`archive`](Self::archive) answers. The item says
    /// `archived: false` once it is back (a `restored` event).
    pub fn archive_restore(&self, id: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_RESTORE,
            json!({ "id": id }).to_string().as_bytes(),
        )
    }

    /// [`archive_restore`](Self::archive_restore) with the item's copy in the bucket kept
    /// (`keep`), or deleted; without, the library's settings say.
    pub fn archive_restore_keeping(&self, id: &str, keep: bool) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_RESTORE,
            json!({ "id": id, "keep": keep }).to_string().as_bytes(),
        )
    }

    /// Sends a copy of item `id` to the library's bucket, its file kept: as
    /// [`archive`](Self::archive) answers (a `copied` event once it is there).
    pub fn archive_copy(&self, id: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_COPY,
            json!({ "id": id }).to_string().as_bytes(),
        )
    }

    /// Sends a copy of every item in `folder`, as [`archive_copy`](Self::archive_copy).
    pub fn archive_copy_folder(&self, folder: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_COPY,
            json!({ "folder": folder }).to_string().as_bytes(),
        )
    }

    /// Deletes the copy in the bucket of item `id`, which is in both places; its file stays:
    /// `{"forgotten": [ids], "skipped": [{"id", "why", "code"}]}`. The library reads the file
    /// first, and leaves the copy unless it is here with the bytes that were sent: the answer to
    /// one of many gigabytes takes its time, waited for up to 5 minutes.
    pub fn archive_forget_copy(&self, id: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_FORGET_COPY,
            json!({ "id": id }).to_string().as_bytes(),
        )
    }

    /// Deletes the copies of every item in `folder`, as
    /// [`archive_forget_copy`](Self::archive_forget_copy).
    pub fn archive_forget_copy_folder(&self, folder: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_FORGET_COPY,
            json!({ "folder": folder }).to_string().as_bytes(),
        )
    }

    /// Brings every archived item in `folder` back, as [`archive_restore`](Self::archive_restore).
    pub fn archive_restore_folder(&self, folder: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_RESTORE,
            json!({ "folder": folder }).to_string().as_bytes(),
        )
    }

    /// Brings the archived items asked for back in this order, the others after them:
    /// `{"order": [ids]}`.
    pub fn archive_order(&self, ids: &[String]) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_ORDER,
            json!({ "ids": ids }).to_string().as_bytes(),
        )
    }

    /// Gives up the archive's jobs of item `id`: `{"stopped": [ids], "dropped": [ids]}`.
    pub fn archive_cancel(&self, id: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_CANCEL,
            json!({ "id": id }).to_string().as_bytes(),
        )
    }

    /// Gives up the archive's jobs of every item in `folder`, as
    /// [`archive_cancel`](Self::archive_cancel).
    pub fn archive_cancel_folder(&self, folder: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_CANCEL,
            json!({ "folder": folder }).to_string().as_bytes(),
        )
    }

    /// Nothing sent to the library's bucket from now on (`on`), until it is asked for again.
    pub fn archive_hold_uploads(&self, on: bool) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_HOLD_UPLOADS,
            json!({ "on": on }).to_string().as_bytes(),
        )
    }

    /// The objects of the items the library took from a copy of another are its own from now
    /// on: how many items ([`LibraryServer::archive_take_over`]: only when that other library
    /// is gone for good; there is no undo). Needs an administrator's token.
    pub fn archive_take_over(&self) -> io::Result<u64> {
        let v = self.ask_json(kinds::ARCHIVE_TAKE_OVER, b"{}")?;
        Ok(v["taken"].as_u64().unwrap_or(0))
    }

    /// Stops the archive's jobs under way and drops those waiting: `{"stopped": [ids],
    /// "dropped": [ids]}`.
    pub fn archive_stop(&self) -> io::Result<Value> {
        self.ask_json(kinds::ARCHIVE_STOP, b"{}")
    }

    /// The archive's state: `{"location", "folder", "location_state", "archived_items",
    /// "archived_bytes", "totals", "queued", "running", "up", "down", "uploads_held", "waiting_s",
    /// "last_error", "delete_failed", "delete_waiting", "problems"}`
    /// ([`LibraryServer::archive_status`]).
    pub fn archive_status(&self) -> io::Result<Value> {
        self.ask_json(kinds::ARCHIVE_STATUS, b"{}")
    }

    /// Item `id`'s file held in its place for `why`, while a program on the library's machine
    /// uses it from its path: `{"hold", "path"}` ([`LibraryServer::hold`]). Released by
    /// [`release`](Self::release), or once the library hasn't heard from this machine for
    /// [`super::HOLD_KEPT`].
    pub fn hold(&self, id: &str, why: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::HOLD,
            json!({ "id": id, "why": why }).to_string().as_bytes(),
        )
    }

    /// The hold `hold` released: `{"released"}`.
    pub fn release(&self, hold: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::RELEASE,
            json!({ "hold": hold }).to_string().as_bytes(),
        )
    }

    /// Item `id` pinned: never archived, by the library's rule or asked. The item now.
    pub fn pin(&self, id: &str) -> io::Result<Item> {
        self.item_call(kinds::PIN, id)
    }

    /// Item `id` no longer pinned. The item now.
    pub fn unpin(&self, id: &str) -> io::Result<Item> {
        self.item_call(kinds::UNPIN, id)
    }

    /// Item `id` protected: it can't be deleted, replaced, merged away or removed by a
    /// rule until unprotected (archiving it is still allowed). The item now.
    pub fn protect(&self, id: &str) -> io::Result<Item> {
        self.item_call(kinds::PROTECT, id)
    }

    /// Item `id` no longer protected (an administrator, or who protected it). The item
    /// now.
    pub fn unprotect(&self, id: &str) -> io::Result<Item> {
        self.item_call(kinds::UNPROTECT, id)
    }

    fn item_call(&self, kind: &str, id: &str) -> io::Result<Item> {
        let v = self.ask_json(kind, json!({ "id": id }).to_string().as_bytes())?;
        Item::from_json(&v).ok_or_else(|| io::Error::other("the library's item isn't readable"))
    }

    /// Who listened: the page of the listened-to log `pick` asks for (by item, by user, by
    /// time; `after`: the page before's `next`), as [`LibraryServer::listened`] answers.
    /// Needs an administrator's token.
    pub fn listened(&self, pick: &ListenedPick) -> io::Result<ListenedPage> {
        let v = self.ask_json(kinds::LISTENED, json!(pick).to_string().as_bytes())?;
        serde_json::from_value(v).map_err(io::Error::other)
    }
}
