//! What is asked of the archive: the site's requests, a program's calls, and the opens of
//! archived items.

use super::jobs::Job;
use super::{ARCHIVED, BUCKET_UNREACHABLE, RESTORING, archived_refusal, bucket_bytes};
use crate::index::{self, Entry};
use crate::listened::{ListenedPage, ListenedPick};
use crate::server::{Caller, LibraryServer, refuse_unknown_fields};
use crate::{Item, Library, kinds};
use idn_common::code::LIBRARY_VIEWER;
use idn_common::sync::LockOk as _;
use idn_open_protocol::channel::Peer;
use serde_json::{Value, json};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

/// The archive's requests, `None` when `kind` isn't one:
/// - `archive` / `archive_restore` `{"id"} | {"folder"}` → `{"queued", "skipped"}`;
/// - `archive_stop` `{}` → `{"stopped", "dropped"}`;
/// - `archive_status` `{}` → the archive's state;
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
        kinds::ARCHIVE | kinds::ARCHIVE_RESTORE => {
            refuse_unknown_fields(kind, v, &["id", "folder"]).and_then(|()| {
                if !changes {
                    return Err(LIBRARY_VIEWER.into());
                }
                if kind == kinds::ARCHIVE {
                    lib.archive(id(), v["folder"].as_str())
                } else {
                    lib.archive_restore(id(), v["folder"].as_str())
                }
            })
        }
        kinds::ARCHIVE_STOP => refuse_unknown_fields(kind, v, &[]).and_then(|()| {
            if !changes {
                return Err(LIBRARY_VIEWER.into());
            }
            Ok(lib.archive_stop())
        }),
        kinds::ARCHIVE_STATUS => Ok(lib.archive_status()),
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
            // have the same name.)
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

impl LibraryServer {
    /// Item `id`'s file in the library's folder, for what needs the file itself (a desk
    /// playing it, an edit): refused with [`ARCHIVED`] while its bytes are in the bucket.
    pub fn local_path(&self, id: &str) -> Result<PathBuf, String> {
        if self
            .index
            .lock_ok()
            .get(id)
            .is_some_and(|e| e.archived.is_some())
        {
            return Err(archived_refusal());
        }
        self.path_of(id).ok_or_else(|| "no such item".into())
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
        j.restore_failed
            .retain(|_, (at, _)| at.elapsed() < set.retry_max);
        if let Some((_, why)) = j.restore_failed.get(&real) {
            return format!("{ARCHIVED}: bringing it back failed: {why}");
        }
        let job = Job {
            id: real.clone(),
            restore: true,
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
        let (done, total) = match (j.running.as_ref() == Some(&job), j.progress) {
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
            (Some(id), None) => Ok(vec![ix.get(id).ok_or("no such item")?.id.clone()]),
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

    /// Queues `ids` (archives, or `restore`s): those queued, and those left with why.
    pub(super) fn enqueue(
        &self,
        ids: Vec<(String, Option<String>)>,
        restore: bool,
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
                skipped.push(json!({"id": id, "why": why}));
                continue;
            }
            let job = Job {
                id: id.clone(),
                restore,
            };
            match j.put(job, false, max) {
                Ok(()) => {
                    // (Asked for again: an open no longer answers why it failed before.)
                    j.restore_failed.remove(&id);
                    queued.push(id);
                }
                Err(why) => skipped.push(json!({"id": id, "why": why})),
            }
        }
        Ok(json!({"queued": queued, "skipped": skipped}))
    }

    /// Queues item `id`, or every item in `folder` ("" the whole library), to be
    /// archived: `{"queued": [ids], "skipped": [{"id", "why"}]}`. Not an item of an
    /// indexed folder, one archived already, one whose SHA-256 isn't known yet, one whose
    /// new bytes are coming in, or a recording in use (being made or fetched, an edit list
    /// of it open, its files read lately: [`super::ArchiveSettings::recording_idle`]). A pinned
    /// or protected item is archived when asked (only the rule leaves a pinned one).
    pub fn archive(&self, id: Option<&str>, folder: Option<&str>) -> Result<Value, String> {
        self.may_change()?;
        let busy = self.busy();
        let ids = {
            let ix = self.index.lock_ok();
            Self::ids_of(&ix, id, folder)?
                .into_iter()
                .map(|i| {
                    // (Each one's file looked at: a whole library's take a while.)
                    self.go_on()?;
                    let why = ix
                        .get(&i)
                        .and_then(|e| self.archive_refusal(&ix, e, &busy, None));
                    Ok::<_, String>((i, why))
                })
                .collect::<Result<Vec<_>, String>>()?
        };
        // (A folder's items archived already are not listed as skipped.)
        let ids = ids
            .into_iter()
            .filter(|(_, why)| id.is_some() || why.as_deref() != Some("archived already"))
            .collect();
        self.enqueue(ids, false)
    }

    /// Queues archived item `id`, or every archived item in `folder`, to be brought back
    /// into the library's folder: as [`archive`](Self::archive) answers.
    pub fn archive_restore(&self, id: Option<&str>, folder: Option<&str>) -> Result<Value, String> {
        self.may_change()?;
        let ids = {
            let ix = self.index.lock_ok();
            Self::ids_of(&ix, id, folder)?
                .into_iter()
                .filter_map(|i| {
                    let archived = ix.get(&i).is_some_and(|e| e.archived.is_some());
                    match (archived, id.is_some()) {
                        (true, _) => Some((i, None)),
                        (false, true) => Some((i, Some("not archived".to_owned()))),
                        (false, false) => None,
                    }
                })
                .collect::<Vec<_>>()
        };
        self.enqueue(ids, true)
    }

    /// The job under way stopped (what it sent or fetched is let go of; it is tried again
    /// only when asked again) and the waiting ones dropped: `{"stopped", "dropped"}`.
    pub fn archive_stop(&self) -> Value {
        let mut j = self.archive.jobs.lock_ok();
        j.stop_running.store(true, Ordering::Relaxed);
        let dropped = std::mem::take(&mut j.queue);
        // (Those that waited for the bucket won't go on: their keys let go of.)
        for q in &dropped {
            j.sending.remove(&q.id);
        }
        json!({"stopped": j.running.as_ref().map(|r| r.id.clone()), "dropped": dropped.len()})
    }

    /// Item `id` pinned (`on`: never archived by the rule) or not: the item now.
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

    /// Item `id` protected by `who`, who may unprotect it again. The item now.
    fn protect_by(&self, id: &str, who: &Caller) -> Result<Item, String> {
        self.set_protected(
            id,
            Some(index::Protected {
                by: who.label(),
                at: idn_common::epoch::secs(),
                who: Some((who.fingerprint.clone(), who.user.clone())),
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
                self.archive.note_read(&self.real_id(item));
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
    /// fetches from there): `{"queued": [ids], "skipped": [{"id", "why"}]}`.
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

    /// Brings every archived item in `folder` back, as [`archive_restore`](Self::archive_restore).
    pub fn archive_restore_folder(&self, folder: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::ARCHIVE_RESTORE,
            json!({ "folder": folder }).to_string().as_bytes(),
        )
    }

    /// Stops the archive job under way and drops those waiting: `{"stopped", "dropped"}`.
    pub fn archive_stop(&self) -> io::Result<Value> {
        self.ask_json(kinds::ARCHIVE_STOP, b"{}")
    }

    /// The archive's state: `{"location", "folder", "location_state",
    /// "archived_items", "archived_bytes", "queued", "running", "waiting_s", "last_error", "delete_failed",
    /// "delete_waiting"}` ([`LibraryServer::archive_status`]).
    pub fn archive_status(&self) -> io::Result<Value> {
        self.ask_json(kinds::ARCHIVE_STATUS, b"{}")
    }

    /// Item `id` pinned: never archived by the library's rule. The item now.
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
