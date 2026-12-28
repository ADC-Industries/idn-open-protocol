//! An item's new bytes, and a set's entry made or changed with its file
//! (idn-extensions.md §E.12.11.7).
//!
//! `replace {"id", "rev"?, "size", "overwrite"?}` → `{"token", "file_id"}`, then the file
//! pushed as an upload's; or `{"id", "rev"?, "content": BASE64, "overwrite"?}` (at most
//! [`MAX_INLINE_BYTES`]) → the item. The item keeps its id, name, place, title, tags,
//! kind, sets, entries and programs' data; its size and SHA-256 change and its `rev` goes
//! up (feed `changed {"what": "file"}`). `rev` is checked when asked and again when the
//! bytes are in (pushed bytes of a refused change are dropped). The bytes it had are kept
//! as a version ([`Replaced::file`]) for the trash's days, in the trash under the
//! version's id: `replaced` lists them (`"file": true`, `"size"`), `replaced_restore`
//! gives them back as a replace. The same bytes as it has: nothing changes. Not for a
//! recording, nor in an indexed folder whose write switch is off.
//!
//! `set_entry_make` and `set_entry_change` take `"content": {"name", "folder"?, "base64"}`
//! (the file and the entry written together, one record) or `{"name", "folder"?, "size"}`
//! (`{"token", "file_id"}`; the entry made or changed only once the pushed file is in,
//! with it; `upload_state` then answers `"entry"`). A change of an entry whose item is
//! here replaces that item's bytes (the entry's `rev` the check); otherwise a new item is
//! made of the file, in `folder` under `name`. `set_entry_delete {"with_items": true}`
//! also puts into the trash each content item no entry and no set holds then.

use crate::copies::ToCopy;
use crate::index::late::Late;
use crate::index::reach::why_at;
use crate::index::{self, Entry, Index, MAX_INLINE_BYTES, Replaced};
use crate::merge::{Rev, check_rev};
use crate::server::{Caller, LibraryServer, entry_item};
use crate::{Item, Library, SetEntry, kinds};
use idn_common::code::{LIBRARY_CLOSING, LIBRARY_VIEWER};
use idn_common::sync::LockOk as _;
use idn_open_protocol::channel::{FileInfo, Peer};
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::Duration;

/// How long a request carrying a file's bytes inline may take to reach the library and be
/// written.
const INLINE_WAIT: Duration = Duration::from_secs(60);
/// The refusals for a recording, and for a push from no machine.
const RECORDING: &str = "not for a recording (its files are its own)";
const NO_PUSH: &str =
    "size: a file pushed comes from a machine of the site (here: send its bytes as base64)";
/// An id no item has, standing for the item a file will be while an entry is tried.
const STAND_IN: &str = "0000000000000000";

/// What an upload is for beyond a new item ([`LibraryServer::offer`]).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Then {
    /// Item `id`'s new bytes, sent against `seen` by `by`.
    Replace { id: String, seen: Rev, by: String },
    /// An entry made (`make`) or changed by request `v` (without its `content`) of `who`,
    /// the file its content.
    Entry { who: Caller, make: bool, v: Value },
}

/// One of these requests, `None` when `kind` isn't one: `replace`, and `set_entry_make`,
/// `set_entry_change` with `content` and `set_entry_delete` with `with_items` (the others
/// are the sets' own). `from`: the machine that asks (`None`: a program on the library's
/// machine, which can't push).
pub(crate) fn request(
    lib: &LibraryServer,
    from: Option<&Peer>,
    who: &Caller,
    kind: &str,
    v: &Value,
) -> Option<Result<Value, String>> {
    Some(match kind {
        kinds::REPLACE => lib.replace_request(from, who, v),
        kinds::SET_ENTRY_MAKE | kinds::SET_ENTRY_CHANGE if !v["content"].is_null() => {
            lib.entry_content_request(from, who, kind == kinds::SET_ENTRY_MAKE, v)
        }
        kinds::SET_ENTRY_DELETE if v["with_items"] == true => lib.entry_delete_with_items(who, v),
        _ => return None,
    })
}

/// The bytes base64 text `b64` (field `field` of a request) holds: at most
/// [`MAX_INLINE_BYTES`].
fn inline_bytes(b64: &Value, field: &str) -> Result<Vec<u8>, String> {
    let too_big = || {
        format!(
            "{field}: at most {} MB inline (a bigger file: give its size, then push it)",
            MAX_INLINE_BYTES >> 20
        )
    };
    let s = b64
        .as_str()
        .ok_or_else(|| format!("{field}: the file's bytes as base64"))?;
    // (Its length looked at before it is read: line breaks and spaces allowed.)
    if s.len() > MAX_INLINE_BYTES.div_ceil(3) * 8 {
        return Err(too_big());
    }
    let b = idn_common::text::unbase64(s).ok_or_else(|| format!("{field}: not base64"))?;
    if b.len() > MAX_INLINE_BYTES {
        return Err(too_big());
    }
    Ok(b)
}

/// An entry's `content`: the file's name and folder, and its bytes (`base64`) or its size
/// (pushed).
struct Content {
    name: String,
    folder: String,
    bytes: Option<Vec<u8>>,
    size: u64,
}

fn content_of(v: &Value) -> Result<Content, String> {
    let c = &v["content"];
    if !c.is_object() {
        return Err(
            "content: {\"name\", \"folder\"?, \"base64\"} or {\"name\", \"folder\"?, \"size\"}"
                .into(),
        );
    }
    let name = crate::safe_file_name(c["name"].as_str().unwrap_or(""))
        .filter(|n| crate::filekinds::upload_name_ok(n))
        .ok_or("content.name: a file name the library takes (not hidden, not a temp file)")?;
    let folder = c["folder"].as_str().unwrap_or("").to_owned();
    let (bytes, size) = match (&c["base64"], c["size"].as_u64()) {
        (b, None) if !b.is_null() => {
            let b = inline_bytes(b, "content.base64")?;
            let n = b.len() as u64;
            (Some(b), n)
        }
        (Value::Null, Some(n)) => (None, n),
        _ => return Err("content: base64 (the file's bytes) or size (then pushed)".into()),
    };
    Ok(Content {
        name,
        folder,
        bytes,
        size,
    })
}

/// Who did it, as a version or the trash says it.
fn by_of(who: &Caller) -> String {
    let l = who.label();
    if l.is_empty() { "?".to_owned() } else { l }
}

/// Request `v` (an entry made, `make`, or changed; `content`: its item's bytes change with
/// it) tried on a copy of its set and the sets above it, `item` (when given) the item the
/// entry will name: refused as it would be, nothing changed here.
fn trial(
    ix: &Index,
    who: &Caller,
    make: bool,
    v: &Value,
    item: Option<&str>,
    content: bool,
) -> Result<(), String> {
    let mut t = Index::default();
    let mut at = v["set"].as_str().map(str::to_owned);
    while let Some(s) = at.as_deref().and_then(|i| ix.sets.get(i)) {
        if t.sets.contains_key(&s.id) {
            break;
        }
        at = s.parent.clone();
        t.sets.insert(s.id.clone(), s.clone());
    }
    let mut v = v.clone();
    if let Some(i) = item {
        t.items.insert(
            i.to_owned(),
            Entry {
                id: i.to_owned(),
                ..Default::default()
            },
        );
        v["item"] = json!(i);
    }
    if make {
        t.set_entry_make(who, &v).map(drop)
    } else {
        t.set_entry_change_with(who, &v, content).map(drop)
    }
}

/// An upload for `then` in whole as `file` (its SHA-256 `sha`; offered as `name` into
/// `folder`): taken in as that, or refused and `file` dropped. The item, and the entry
/// made or changed with it.
pub(crate) fn arrived(
    lib: &LibraryServer,
    then: &Then,
    name: &str,
    folder: &str,
    file: &Path,
    sha: &str,
) -> Result<(String, Option<Value>), String> {
    match then {
        Then::Replace { id, seen, by } => lib
            .replace_in(id, file, sha, *seen, by)
            .map(|i| (i["id"].as_str().unwrap_or(id).to_owned(), None)),
        Then::Entry { who, make, v } => lib
            .entry_content_in(who, *make, v, name, folder, file, sha)
            .map(|(item, entry)| (item, Some(entry))),
    }
}

/// Whether any set holds item `id` (an alias of it too): in its items or as an entry's
/// content.
fn held_by_sets(ix: &Index, id: &str) -> bool {
    ix.sets.values().any(|s| {
        s.items.iter().any(|x| ix.resolve(x) == id)
            || s.entries
                .values()
                .any(|e| e.item.as_deref().is_some_and(|x| ix.resolve(x) == id))
    })
}

impl Index {
    /// The feed's place and how many versions are kept ([`LibraryServer::saved_if_kept`]).
    pub(crate) fn kept_now(&self) -> (u64, usize) {
        (self.seq(), self.replaced.len())
    }

    /// Whether item `e`'s bytes may be replaced: not a recording's, nor in an indexed folder
    /// read-only to the library.
    pub(crate) fn may_replace(&self, e: &Entry) -> Result<(), String> {
        if e.kind == crate::recording::KIND {
            return Err(RECORDING.into());
        }
        self.not_growing(e)?;
        index::protected_refusal(e)?;
        if e.archived.is_some() {
            return Err(crate::archive::archived_refusal());
        }
        if !self.may_write(&e.path) {
            return Err(index::READ_ONLY_SHARE.to_owned() + ": its bytes can't be replaced there");
        }
        self.share_here(&e.path)
    }

    /// Item `id`'s file replaced by the file at `new` (on the library's machine), whose
    /// SHA-256 is `sha`: `new` is moved into the item's place, the item keeping its id,
    /// name, place, title, tags, kind, sets and data; its size, time and SHA-256 are the
    /// new file's, its `rev` goes up, and the feed says `changed {"what": "file"}`. The
    /// bytes it had are kept (by `by`) as a version for the trash's days, in the trash under
    /// the version's id ([`Replaced::file`]): the version's id. `None`: the same bytes as it
    /// has (nothing changes, `new` is removed), or none of its bytes here to keep (its
    /// file not there: the new bytes come in, no version).
    ///
    /// Not for a recording, nor in an indexed folder whose write switch is off. Nothing is
    /// written. On an error nothing changed, but for one case: the bytes it had, set aside
    /// already, couldn't be put back (its share gone meanwhile). The item is in the trash with
    /// them then (or, when even that can't be, they stay kept as the version), and the error
    /// says so: the index is to be written then too ([`LibraryServer::saved_if_kept`]).
    pub fn replace_file(
        &mut self,
        id: &str,
        new: &Path,
        sha: &str,
        by: &str,
    ) -> Result<Option<String>, String> {
        self.replace_with(id, new, sha, by, None)
    }

    /// [`replace_file`](Self::replace_file); `given`: `new` is the file version `given` keeps in
    /// the trash. That one is never under another name than its own there or the item's: it goes
    /// straight to its place, or is copied, and goes once the copy is there. (Renamed beside its
    /// place first, as other bytes are, it was left under a name that is cleared away after a
    /// week when the program stopped then, or the share hung: with the version's only bytes.)
    fn replace_with(
        &mut self,
        id: &str,
        new: &Path,
        sha: &str,
        by: &str,
        given: Option<&str>,
    ) -> Result<Option<String>, String> {
        let id = self.resolve(id).to_owned();
        let e = self.items.get(&id).cloned().ok_or("no such item")?;
        self.may_replace(&e)?;
        let sha = sha.to_ascii_lowercase();
        if !index::is_sha(&sha) {
            return Err("not a SHA-256".into());
        }
        // (One just moved: the SHA-256 it had may not be its file's.)
        if e.sha256.as_deref() == Some(sha.as_str()) && !e.unsettled {
            self.remove_file(new);
            return Ok(None);
        }
        let to = self
            .full(&e.path)
            .ok_or("its folder is no longer indexed")?;
        let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
        if let Some(d) = to.parent() {
            self.stays_in(d).map_err(|e| e.to_string())?;
        }
        // The bytes it has, kept aside first (none when its file isn't here).
        let there = self.seen(&to).map_err(|x| x.to_string())?;
        let keep = there.is_some_and(|m| m.is_file());
        let version = keep.then(|| {
            let mut was = e.to_json();
            was["file"] = json!(true);
            self.keep_replaced("item", &id, was, by)
        });
        let kept = version.as_ref().map(|v| self.trash_dir_of(&e.path).join(v));
        // (Only while its bytes are at their place: their folder in the trash is removed only
        // when empty.)
        let undo = |ix: &mut Index| {
            if let (Some(v), Some(d)) = (&version, &kept) {
                ix.replaced.remove(v);
                ix.remove_empty(d);
            }
        };
        if kept.is_none()
            && let Some(d) = to.parent()
        {
            let p = d.to_owned();
            self.reached(&[d], move || std::fs::create_dir_all(p))
                .map_err(|x| x.to_string())?;
        }
        // The new bytes whole beside their place before anything is moved from it: what can
        // take long or fail comes first.
        // (On another disk: copied there already with the index let go, as a rule.)
        let (copy, failed) = match self.copy_of(new) {
            Some(Ok(c)) => (Some(c.taken()), None),
            Some(Err(x)) => (None, Some(x)),
            None => (None, None),
        };
        let copied = copy.is_some();
        let staged = copy.unwrap_or_else(|| crate::merge::beside(&to));
        let mut renamed = false;
        let direct = given.is_some()
            && !copied
            && failed.is_none()
            && !self.other_disk(new, to.parent().unwrap_or(&to));
        if !copied && !direct {
            let may_rename = given.is_none();
            let (from, at, stop) = (new.to_owned(), staged.clone(), self.stop.clone());
            let put = self.reached(&[new, &staged], move || {
                if may_rename && std::fs::rename(&from, &at).is_ok() {
                    return Ok(true);
                }
                if let Some(x) = failed {
                    return Err(x);
                }
                let time = std::fs::metadata(&from).and_then(|m| m.modified()).ok();
                crate::merge::copy_whole(&from, &at, time, &stop).map(|()| false)
            });
            match put {
                Ok(r) => renamed = r,
                Err(x) => {
                    undo(self);
                    return Err(why_at(&to, &x));
                }
            }
        }
        let unstage = |ix: &Index| {
            // (Still where the version has it.)
            if direct {
                return;
            }
            if renamed {
                let (from, back) = (staged.clone(), new.to_owned());
                let _ = ix.reached(&[&staged, new], move || std::fs::rename(from, back));
            } else {
                ix.remove_file(&staged);
            }
        };
        if let Some(d) = &kept {
            let aside = self
                .make_folder(d)
                .and_then(|()| self.move_to_trash_dir(&to, &d.join(&name)));
            if let Err(x) = aside {
                self.note_late_version(&x, version.as_deref(), &e);
                unstage(self);
                undo(self);
                return Err(why_at(&to, &x));
            }
        }
        let source = if direct { new } else { staged.as_path() };
        let (from, at, stop) = (source.to_owned(), to.clone(), self.stop.clone());
        let m = self.reached(&[source, &to], move || {
            if direct {
                crate::merge::move_file_until(&from, &at, &stop)?;
            } else {
                crate::merge::put_in_place(&from, &at)?;
            }
            std::fs::metadata(&at)
        });
        let m = match m {
            Ok(m) => m,
            Err(x) => {
                if direct && let Some(v) = given {
                    let (version, to) = (v.to_owned(), e.path.clone());
                    self.note_late(&x, &e.path, Late::Given { version, to });
                }
                unstage(self);
                let why = why_at(&to, &x);
                let Some(d) = &kept else {
                    return Err(why);
                };
                // (The bytes it had put back. When they can't be, they are the only copy: they
                // were removed with the version, and the item left with no file at all.)
                let had = d.join(&name);
                let (from, at) = (had.clone(), to.clone());
                let back = self.reached(&[&had, &to], move || crate::merge::move_file(&from, &at));
                return Err(match back {
                    Ok(()) => {
                        undo(self);
                        why
                    }
                    Err(x) => {
                        self.note_late_version(&x, version.as_deref(), &e);
                        self.keep_what_it_had(&e, version.as_deref(), d, by, &why)
                    }
                });
            }
        };
        if !renamed && !direct {
            self.remove_file(new);
        }
        let mut n = e;
        // (The copy in the bucket goes while the version kept here has its bytes. A file changed
        // since it was sent isn't one that has: the copy is then a version of its own.)
        let kept_here = kept.as_ref().is_some_and(|d| {
            let copy = n.copy.as_ref();
            copy.is_some_and(|a| a.files.iter().all(|f| self.as_kept(&d.join(&name), f)))
        });
        if kept_here && let Some(a) = n.copy.take() {
            if let Some(was) = self.items.get_mut(&id) {
                was.copy = None;
            }
            self.let_go_of_copy(&a, &id);
        }
        (n.size, n.mtime, n.sha256) = (m.len(), index::mtime_of(&m), Some(sha));
        (n.unsettled, n.sha_here) = (false, true);
        if n.kind == "font" {
            n.font = self.font_at(&n.kind, &to);
        }
        self.put(n);
        self.note_with("changed", &id, Some(json!({"what": "file"})));
        Ok(version)
    }

    /// The move of the bytes item `e` has into the trash as version `version`, or back from there,
    /// failed with `x`: kept in mind when it was given up ([`Index::settle_late`]).
    fn note_late_version(&self, x: &io::Error, version: Option<&str>, e: &Entry) {
        if let Some(kept) = version.and_then(|v| self.replaced.get(v)).cloned() {
            let was = e.clone();
            self.note_late(x, &e.path, Late::Version { kept, was });
        }
    }

    /// Item `e`, whose file is only in `d` (its folder in the trash as version `version`) and
    /// can't be put back at its place, put into the trash by `by` with it: restorable from
    /// there. The refusal `why` with where the bytes are.
    pub(crate) fn keep_what_it_had(
        &mut self,
        e: &Entry,
        version: Option<&str>,
        d: &Path,
        by: &str,
        why: &str,
    ) -> String {
        let to = d.with_file_name(&e.id);
        let (from, at) = (d.to_owned(), to.clone());
        let kept = self.reached(&[d, &to], move || std::fs::rename(from, at));
        if kept.is_err() {
            return format!("{why}. The bytes it had are kept as a version");
        }
        if let Some(v) = version {
            self.replaced.remove(v);
        }
        self.take(&e.id);
        self.trash.insert(
            e.id.clone(),
            index::Trashed {
                entry: e.clone(),
                at: idn_common::epoch::secs(),
                by: by.to_owned(),
                merged: None,
            },
        );
        self.note("removed", &e.id);
        format!("{why}. The item is in the trash with the bytes it had: put it back from there")
    }

    /// Item `id` given back the bytes version `r` kept ([`Replaced::file`]), as a replace:
    /// the bytes of now kept as a version in turn (by `by`); `r` no longer kept.
    pub(crate) fn file_put_back(&mut self, id: &str, r: &Replaced, by: &str) -> Result<(), String> {
        let file = self
            .version_file(r)
            .map_err(|e| e.to_string())?
            .ok_or("the version's bytes are no longer kept")?;
        let checked = r.was["unsettled"] != true;
        let sha = match r.was["sha256"]
            .as_str()
            .filter(|s| checked && index::is_sha(s))
        {
            Some(s) => s.to_owned(),
            None => {
                let (f, stop) = (file.clone(), self.stop.clone());
                self.reached(&[&file], move || index::sha256_of_until(&f, 0, &stop))
                    .map_err(|e| {
                        if self.stop.load(Ordering::Relaxed) {
                            LIBRARY_CLOSING.to_owned()
                        } else {
                            e.to_string()
                        }
                    })?
            }
        };
        self.replace_with(id, &file, &sha, by, Some(&r.id))?;
        self.drop_version_file(&r.id);
        self.replaced.remove(&r.id);
        Ok(())
    }

    /// The bytes version `r` kept ([`Replaced::file`]), if they are still there. An error: the
    /// indexed folder they are in doesn't answer.
    pub(crate) fn version_file(&self, r: &Replaced) -> io::Result<Option<PathBuf>> {
        let path = r.was["path"].as_str().unwrap_or("");
        let name = path.rsplit('/').next().unwrap_or(path);
        let file = self.trashed_at(path, &r.id).join(name);
        if name.is_empty() {
            return Ok(None);
        }
        let there = self.seen(&file)?.is_some_and(|m| m.is_file());
        Ok(there.then_some(file))
    }

    /// What giving back version `id`'s bytes, made against `seen`, would copy to another disk.
    pub(crate) fn to_put_file_back(&self, id: &str, seen: Rev) -> Vec<ToCopy> {
        let r = self.replaced.get(id).filter(|r| r.file());
        r.and_then(|r| Some((r, self.version_file(r).ok()??)))
            .map_or_else(Vec::new, |(r, f)| {
                self.to_replace(&r.of, &f, r.was["sha256"].as_str(), seen)
            })
    }

    /// The bytes version `id` kept ([`Replaced::file`]) removed from the trash (the
    /// version itself stays listed until taken out). Whether they are gone.
    pub(crate) fn drop_version_file(&self, id: &str) -> bool {
        self.replaced.get(id).filter(|r| r.file()).is_none_or(|r| {
            let path = r.was["path"].as_str().unwrap_or("");
            !self.path_out(path) && self.removed_for_good(&self.trashed_at(path, &r.id))
        })
    }
}

/// Why bytes kept in the bucket can't be given back now.
const NO_BUCKET: &str = "the library has no bucket set";
const OTHER_PLACE: &str =
    "its bytes are where the archive was kept before: set the archive to that location again first";
const NO_OBJECT: &str = "its bytes aren't in the bucket any more";

impl Index {
    /// Item `of` given back the bytes version `r` kept in the bucket ([`Replaced::in_store`]):
    /// the file it has now is kept as a version in turn (by `by`), and the item is one whose
    /// bytes are only in the bucket, its object the version's, to be brought back from there as
    /// any such item. The version is kept no more. A recording, whose files aren't replaced:
    /// the version is a recording of its own beside it ("NAME (2)"). The id of the item to be
    /// brought back.
    ///
    /// Nothing is written: in one record, please ([`Index::save_as_one`]).
    pub(crate) fn stored_put_back(
        &mut self,
        of: &str,
        r: &Replaced,
        by: &str,
    ) -> Result<String, String> {
        let (mut a, place) = r.stored().ok_or("the version can't be read")?;
        if place.is_some() && place != self.archive_place {
            return Err(OTHER_PLACE.into());
        }
        let now = idn_common::epoch::secs();
        a.at = now;
        a.disk = None;
        let mut was = Entry::from_json(&r.was).ok_or("the version can't be read")?;
        let told = json!({"key": a.key, "at": now});
        if was.kind == crate::recording::KIND {
            if !a.small.iter().any(|f| f.file == crate::recording::SESSION) {
                return Err("its manifest isn't in the bucket: it can't be put together".into());
            }
            let free = self
                .free_place_asked(&was.path)
                .map_err(|x| x.to_string())?;
            was.path = free.ok_or("no such folder")?;
            was.id = index::new_id();
            was.attached_to = None;
            was.archived = Some(a);
            let id = was.id.clone();
            self.replaced.remove(&r.id);
            self.put(was);
            self.note("added", &id);
            self.tell("archived", &id, Some(told));
            return Ok(id);
        }
        let mut e = self.items.get(of).cloned().ok_or("no such item")?;
        self.may_replace(&e)?;
        let [own] = &a.files[..] else {
            return Err("the version can't be read".into());
        };
        let own = own.clone();
        let from = self
            .full(&e.path)
            .ok_or("its folder is no longer indexed")?;
        let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
        let there = self.seen(&from).map_err(|x| x.to_string())?;
        if there.is_some_and(|m| m.is_file()) {
            let mut kept = e.to_json();
            kept["file"] = json!(true);
            let v = self.keep_replaced("item", of, kept, by);
            let d = self.trash_dir_of(&e.path).join(&v);
            let aside = self
                .make_folder(&d)
                .and_then(|()| self.move_to_trash_dir(&from, &d.join(&name)));
            if let Err(x) = aside {
                self.note_late_version(&x, Some(&v), &e);
                self.replaced.remove(&v);
                self.remove_empty(&d);
                return Err(why_at(&from, &x));
            }
            // (Its copy, of the bytes just set aside: they are kept here.)
            if let Some(c) = &e.copy {
                let same = c.files.iter().all(|f| self.as_kept(&d.join(&name), f));
                if same {
                    if let Some(x) = self.items.get_mut(of) {
                        x.copy = None;
                    }
                    self.let_go_of_copy(c, of);
                    e.copy = None;
                }
            }
        }
        if e.copy.take().is_some() {
            self.copy_of_before(of);
        }
        // (An item's own file is said by its entry.)
        a.files.clear();
        self.replaced.remove(&r.id);
        (e.size, e.mtime, e.sha256) = (own.size, own.mtime, Some(own.sha256));
        (e.unsettled, e.sha_here, e.ends) = (false, false, None);
        e.archived = Some(a);
        self.put(e);
        self.note_with("changed", of, Some(json!({"what": "file"})));
        self.tell("archived", of, Some(told));
        Ok(of.to_owned())
    }
}

impl LibraryServer {
    /// Refused unless the bytes version `id` kept in the bucket ([`Replaced::in_store`]) are
    /// there now, each object of its size. (Asked with the index let go: a store may take a
    /// while to answer. Any other version: `Ok`.)
    pub(crate) fn stored_there(&self, id: &str) -> Result<(), String> {
        let (r, here) = {
            let ix = self.index.lock_ok();
            (ix.replaced.get(id).cloned(), ix.archive_place.clone())
        };
        let Some((a, place)) = r.and_then(|r| r.stored()) else {
            return Ok(());
        };
        let bucket = self.archive.reader.bucket().ok_or(NO_BUCKET)?;
        if place.is_some() && place != here {
            return Err(OTHER_PLACE.into());
        }
        for f in &a.files {
            let key = index::object_key(&a.key, &f.file);
            match bucket.size(&key) {
                Ok(Some(n)) if n == f.size => {}
                Ok(_) => return Err(NO_OBJECT.into()),
                Err(e) => return Err(format!("the bucket can't be asked now: {e}")),
            }
        }
        Ok(())
    }

    /// Written as one record ([`Index::save_as_one`]), and told to those waiting.
    pub(crate) fn saved_as_one(&self, ix: &Index) {
        if let Err(e) = ix.save_as_one() {
            idn_open_protocol::log::log(&format!("library: saving its index: {e}"));
        }
        self.saved(ix);
    }

    /// After a replace that was refused: the index written when it kept something new all the
    /// same ([`Index::replace_file`]; `before`: [`Index::kept_now`] before it). (Unwritten, the
    /// next start knew nothing of the old bytes.)
    pub(crate) fn saved_if_kept(&self, ix: &Index, before: (u64, usize)) {
        if ix.kept_now() != before {
            self.saved(ix);
        }
    }

    /// `bytes` as a file in the incoming folder, and its SHA-256.
    fn inline_file(&self, bytes: &[u8]) -> Result<(PathBuf, String), String> {
        use sha2::{Digest, Sha256};
        let dir = self.incoming_dir().map_err(|e| e.to_string())?;
        let f = dir.join(format!(
            "inline-{}",
            idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>())
        ));
        // (On the disk before it takes the place of the item's bytes.)
        let wrote = std::fs::write(&f, bytes).and_then(|()| idn_common::fsutil::sync_file(&f));
        if let Err(e) = wrote {
            let _ = std::fs::remove_file(&f);
            return Err(e.to_string());
        }
        Ok((f, idn_common::hex::hex(&Sha256::digest(bytes))))
    }

    /// The file at `path` copied to `tmp`: its SHA-256. Given up when the library closes;
    /// `tmp` is gone then, as on any error.
    fn copied_in(&self, path: &Path, tmp: &Path) -> io::Result<String> {
        crate::merge::copy_until(path, tmp, &self.work.stop)
            .and_then(|()| index::sha256_of_until(tmp, 0, &self.work.stop))
            .map_err(|e| {
                let _ = std::fs::remove_file(tmp);
                self.or_closing(e)
            })
    }

    /// Item `id`'s bytes replaced by the file at `path` on the library's machine (copied
    /// in; the file stays where it is), made against `seen` (the item's `rev` as last seen,
    /// refused with [`index::changed_elsewhere`] when it changed since, unless it
    /// overwrites) by `by`: the item now. For a program hosting the library.
    pub fn replace_from(&self, id: &str, path: &Path, seen: Rev, by: &str) -> Result<Item, String> {
        self.may_change()?;
        let dir = self.incoming_dir().map_err(|e| e.to_string())?;
        let tmp = dir.join(format!(
            "replace-{}",
            idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>())
        ));
        let sha = self.copied_in(path, &tmp).map_err(|e| e.to_string())?;
        let v = self.replace_in(id, &tmp, &sha, seen, by)?;
        Item::from_json(&v).ok_or_else(|| "no such item".into())
    }

    /// `replace` (module docs).
    fn replace_request(
        &self,
        from: Option<&Peer>,
        who: &Caller,
        v: &Value,
    ) -> Result<Value, String> {
        if who.role == "viewer" {
            return Err(LIBRARY_VIEWER.into());
        }
        let id = v["id"].as_str().unwrap_or("");
        let seen = Rev::of(v);
        let by = by_of(who);
        match (&v["content"], v["size"].as_u64()) {
            (Value::Null, Some(size)) => {
                let from = from.ok_or(NO_PUSH)?;
                let (id, name) = {
                    let meta = self.meta();
                    let facts = self.known.facts.lock_ok();
                    let ix = self.index.lock_ok();
                    let e = ix.get(id).ok_or("no such item")?;
                    ix.may_replace(e)?;
                    check_rev(&ix, &e.id, seen, &meta, &facts)?;
                    let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
                    (e.id.clone(), name)
                };
                self.offer(
                    from,
                    name,
                    String::new(),
                    size,
                    Some(Then::Replace { id, seen, by }),
                )
            }
            (c, None) if !c.is_null() => {
                let bytes = inline_bytes(c, "content")?;
                let (tmp, sha) = self.inline_file(&bytes)?;
                self.replace_in(id, &tmp, &sha, seen, &by)
            }
            _ => Err("content (the file's bytes as base64) or size (then pushed)".into()),
        }
    }

    /// The item at library path `path` that a machine of the site wants to push a file over,
    /// by its name alone: its id, or why its bytes can't be replaced now (protected, growing,
    /// a recording, archived, on a read-only share, the library away). `None`: no item there.
    pub fn pushed_over(&self, path: &str) -> Option<Result<String, String>> {
        let id = self.id_at(path)?;
        Some(self.may_change().and_then(|()| {
            let ix = self.index.lock_ok();
            ix.may_replace(ix.get(&id).ok_or("no such item")?)?;
            Ok(id)
        }))
    }

    /// Where the file `offer` of machine `from` that replaces an item comes in: the same
    /// place for the same offer, so that one cut goes on.
    pub fn pushed_place(&self, from: &Peer, offer: &FileInfo) -> io::Result<PathBuf> {
        let name = idn_open_protocol::hash::sha256_hex(
            format!("{}\n{}", from.fingerprint, offer.id).as_bytes(),
        );
        Ok(self.incoming_dir()?.join(format!("push-{}", &name[..24])))
    }

    /// Item `id`'s bytes replaced by the pushed `file` (whole, its SHA-256 `sha`), by `by`: as
    /// [`replace`](crate::Library::replace) does, checked again now, the bytes it had kept as
    /// a version. `file` is removed when refused.
    pub fn replace_pushed(&self, id: &str, file: &Path, sha: &str, by: &str) -> Result<(), String> {
        if let Err(e) = self.may_change() {
            let _ = std::fs::remove_file(file);
            return Err(e);
        }
        self.replace_in(id, file, sha, Rev::default(), by).map(drop)
    }

    /// Item `id`'s bytes replaced by `file` (its SHA-256 `sha`), checked against `seen`
    /// now, written as one record: the item now. `file` is removed when refused.
    fn replace_in(
        &self,
        id: &str,
        file: &Path,
        sha: &str,
        seen: Rev,
        by: &str,
    ) -> Result<Value, String> {
        let copies = self.copied(|ix| ix.to_replace(id, file, Some(sha), seen));
        let meta = self.meta();
        let facts = self.known.facts.lock_ok();
        let mut ix = self.index.lock_ok();
        // (What came before written on its own: the record holds this change alone.)
        if let Err(e) = ix.save() {
            idn_open_protocol::log::log(&format!("library: saving its index: {e}"));
        }
        let before = ix.kept_now();
        let done = check_rev(&ix, id, seen, &meta, &facts)
            .and_then(|()| ix.with_copies(copies, |ix| ix.replace_file(id, file, sha, by)));
        if let Err(e) = done {
            let _ = std::fs::remove_file(file);
            self.saved_if_kept(&ix, before);
            return Err(e);
        }
        self.saved_as_one(&ix);
        let e = ix.get(id).ok_or("no such item")?;
        entry_item(&ix, e, &meta, &facts)
            .map(|i| i.to_json())
            .ok_or_else(|| "no such item".into())
    }

    /// `set_entry_make` or (`make` false) `set_entry_change` with `content` (module docs).
    fn entry_content_request(
        &self,
        from: Option<&Peer>,
        who: &Caller,
        make: bool,
        v: &Value,
    ) -> Result<Value, String> {
        if who.role == "viewer" {
            return Err(LIBRARY_VIEWER.into());
        }
        if v.get("item").is_some() {
            return Err("item or content, not both".into());
        }
        let c = content_of(v)?;
        let mut req = v.clone();
        if let Some(o) = req.as_object_mut() {
            o.remove("content");
        }
        let folder = self.entry_content_tried(who, make, &req, &c.folder)?;
        match c.bytes {
            Some(b) => {
                let (tmp, sha) = self.inline_file(&b)?;
                self.entry_content_in(who, make, &req, &c.name, &folder, &tmp, &sha)
                    .map(|(_, entry)| entry)
            }
            None => {
                let from = from.ok_or(NO_PUSH)?;
                let then = Then::Entry {
                    who: who.clone(),
                    make,
                    v: req,
                };
                self.offer(from, c.name, folder, c.size, Some(then))
            }
        }
    }

    /// Request `req` (an entry made or changed with a file, its `content` taken out)
    /// tried now, so one that can't go through is refused before its file comes (tried
    /// again, for real, once it is in). The library folder `folder` names, as kept.
    fn entry_content_tried(
        &self,
        who: &Caller,
        make: bool,
        req: &Value,
        folder: &str,
    ) -> Result<String, String> {
        let ix = self.index.lock_ok();
        let (_, folder) = ix.folder_place(folder)?;
        let item = if make {
            None
        } else {
            entry_item_now(&ix, who, req)?
        };
        match item {
            Some(i) => {
                ix.may_replace(&ix.items[&i])?;
                trial(&ix, who, false, req, None, true)?;
            }
            None => trial(&ix, who, make, req, Some(STAND_IN), false)?,
        }
        Ok(folder)
    }

    /// An entry made with the file at `path` on the library's machine as its content,
    /// both at once (copied in; the file stays where it is), whatever its size: `v` as
    /// `set_entry_make`'s request without `item` (`{"set", "kind", "name", "data"?,
    /// "folder"?, "at"?, "holder"?}`), with `"content": {"name"?, "folder"?}` for the
    /// item's file name (none: the file's own) and its library folder ("" the top), and
    /// `"as": {"role", "user"}` for who it is made for ([`Caller::local`]). The entry.
    /// For a program hosting the library.
    pub fn set_entry_make_from(&self, v: &Value, path: &Path) -> Result<Value, String> {
        self.entry_from(true, v, path)
    }

    /// An entry changed with the file at `path` as its content, as
    /// [`set_entry_make_from`](Self::set_entry_make_from): `v` as `set_entry_change`'s
    /// request without `item` (`{"set", "id", "rev"?, …}`). An entry whose item is in the
    /// library has that item's bytes replaced (the old ones kept as a version, the item's
    /// file keeping its name and place); otherwise a new item is made of the file. The
    /// entry.
    pub fn set_entry_change_from(&self, v: &Value, path: &Path) -> Result<Value, String> {
        self.entry_from(false, v, path)
    }

    fn entry_from(&self, make: bool, v: &Value, path: &Path) -> Result<Value, String> {
        let who = Caller::local(v);
        if who.role == "viewer" {
            return Err(LIBRARY_VIEWER.into());
        }
        if v.get("item").is_some() {
            return Err("item or the file, not both".into());
        }
        self.may_change()?;
        let c = &v["content"];
        if !(c.is_null() || c.is_object()) {
            return Err("content: {\"name\"?, \"folder\"?}".into());
        }
        let name = match c["name"].as_str() {
            Some(n) => n.to_owned(),
            None => path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        let name = crate::safe_file_name(&name)
            .filter(|n| crate::filekinds::upload_name_ok(n))
            .ok_or("content.name: a file name the library takes (not hidden, not a temp file)")?;
        let mut req = v.clone();
        if let Some(o) = req.as_object_mut() {
            o.remove("content");
            o.remove("as");
        }
        let folder =
            self.entry_content_tried(&who, make, &req, c["folder"].as_str().unwrap_or(""))?;
        let dir = self.incoming_dir().map_err(|e| e.to_string())?;
        let tmp = dir.join(format!(
            "entry-{}",
            idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>())
        ));
        let sha = self
            .copied_in(path, &tmp)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        self.entry_content_in(&who, make, &req, &name, &folder, &tmp, &sha)
            .map(|(_, entry)| entry)
    }

    /// The entry of request `v` made or changed with `file` (its SHA-256 `sha`) as its
    /// content, written as one record: the item and the entry. `file` is removed when
    /// refused.
    #[allow(clippy::too_many_arguments)]
    fn entry_content_in(
        &self,
        who: &Caller,
        make: bool,
        v: &Value,
        name: &str,
        folder: &str,
        file: &Path,
        sha: &str,
    ) -> Result<(String, Value), String> {
        let copies = self.copied(|ix| {
            let item = if make {
                Ok(None)
            } else {
                entry_item_now(ix, who, v)
            };
            match item {
                Ok(Some(i)) => ix.to_replace(&i, file, Some(sha), Rev::default()),
                Ok(None) => ix.to_add(file, folder),
                Err(_) => Vec::new(),
            }
        });
        let mut ix = self.index.lock_ok();
        if let Err(e) = ix.save() {
            idn_open_protocol::log::log(&format!("library: saving its index: {e}"));
        }
        let before = ix.kept_now();
        let r = ix.with_copies(copies, |ix| {
            self.entry_content_with(ix, who, make, v, name, folder, file, sha)
        });
        match &r {
            Ok(_) => self.saved_as_one(&ix),
            Err(_) => {
                let _ = std::fs::remove_file(file);
                self.saved_if_kept(&ix, before);
            }
        }
        r
    }

    #[allow(clippy::too_many_arguments)]
    fn entry_content_with(
        &self,
        ix: &mut Index,
        who: &Caller,
        make: bool,
        v: &Value,
        name: &str,
        folder: &str,
        file: &Path,
        sha: &str,
    ) -> Result<(String, Value), String> {
        let by = by_of(who);
        let target = if make {
            None
        } else {
            entry_item_now(ix, who, v)?
        };
        // The entry's item gets the bytes, as a replace.
        if let Some(item) = target {
            let e = &ix.items[&item];
            ix.may_replace(e)?;
            let content = e.unsettled || e.sha256.as_deref() != Some(sha);
            trial(ix, who, false, v, None, content)?;
            let kept = ix.keep_entry_overwritten(v, &by);
            if let Err(e) = ix.replace_file(&item, file, sha, &by) {
                ix.settle_kept(kept);
                return Err(e);
            }
            let entry = ix.set_entry_change_with(who, v, content);
            ix.settle_kept(kept);
            return Ok((item, entry?));
        }
        // A new item of the file, in `folder` as `name`, and the entry naming it.
        trial(ix, who, make, v, Some(STAND_IN), false)?;
        let (into, folder) = ix.folder_place(folder)?;
        ix.make_folder(&into).map_err(|e| e.to_string())?;
        let to = ix.free_place_in(&into, name).map_err(|e| e.to_string())?;
        ix.move_file(file, &to).map_err(|e| e.to_string())?;
        let font = ix.font_at(&index::kind_for(name), &to);
        let rel = index::in_folder(&folder, &to);
        let item = match ix.add(&rel, sha.to_owned(), font) {
            Ok(e) => e.id,
            Err(e) => {
                ix.remove_file(&to);
                return Err(e.to_string());
            }
        };
        let mut v = v.clone();
        v["item"] = json!(item);
        let kept = if make {
            None
        } else {
            ix.keep_entry_overwritten(&v, &by)
        };
        let entry = if make {
            ix.set_entry_make(who, &v)
        } else {
            ix.set_entry_change_with(who, &v, false)
        };
        ix.settle_kept(kept);
        Ok((item, entry?))
    }

    /// `set_entry_delete {"with_items": true}` (module docs): `{"deleted", "trashed"}`, and
    /// `"kept": [{"id", "why"}]` for items the trash refused (held in use, in a read-only
    /// folder).
    fn entry_delete_with_items(&self, who: &Caller, v: &Value) -> Result<Value, String> {
        if who.role == "viewer" {
            return Err(LIBRARY_VIEWER.into());
        }
        let copies = self.copied(|ix| {
            if ix
                .set_to_edit(who, v, v["set"].as_str().unwrap_or(""))
                .is_err()
            {
                return Vec::new();
            }
            let of = |i: &String| ix.to_delete(i, None, Rev::default());
            items_of_entries(ix, v).iter().flat_map(of).collect()
        });
        let mut ix = self.index.lock_ok();
        // (Their items, before they go.)
        let items = items_of_entries(&ix, v);
        let mut req = v.clone();
        if let Some(o) = req.as_object_mut() {
            o.remove("with_items");
        }
        let mut answer = ix.set_entry_delete(who, &req)?;
        let by = by_of(who);
        let (mut trashed, mut kept) = (Vec::new(), Vec::new());
        ix.with_copies(copies, |ix| {
            for i in items {
                if !ix.items.contains_key(&i) || held_by_sets(ix, &i) {
                    continue;
                }
                match ix.delete(&i, &by) {
                    Ok(()) => trashed.push(i),
                    Err(e) => kept.push(json!({"id": i, "why": e})),
                }
            }
        });
        answer["trashed"] = json!(trashed);
        if !kept.is_empty() {
            answer["kept"] = json!(kept);
        }
        self.saved(&ix);
        Ok(answer)
    }
}

/// The items the entries `v["ids"]` of set `v["set"]` name, each once.
fn items_of_entries(ix: &Index, v: &Value) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    if let Some(s) = ix.sets.get(v["set"].as_str().unwrap_or("")) {
        for i in v["ids"].as_array().into_iter().flatten() {
            let item = i
                .as_str()
                .and_then(|i| s.entries.get(i))
                .and_then(|e| e.item.as_deref());
            if let Some(item) = item.map(|x| ix.resolve(x).to_owned())
                && !items.contains(&item)
            {
                items.push(item);
            }
        }
    }
    items
}

/// The item entry `v["id"]` of set `v["set"]` has now, when it is in the library (an alias
/// as its item); refused as a change of the entry would be (no such set or entry, not
/// `who`'s to change, changed since the request's `rev`).
fn entry_item_now(ix: &Index, who: &Caller, v: &Value) -> Result<Option<String>, String> {
    let s = ix.set_to_edit(who, v, v["set"].as_str().unwrap_or(""))?;
    let id = v["id"].as_str().unwrap_or("");
    let e = s
        .entries
        .get(id)
        .ok_or_else(|| format!("no such entry in the set ({id})"))?;
    if !index::rev_ok(v, e.rev) {
        return Err(index::changed_elsewhere(&ix.entry_json(e)));
    }
    Ok(e.item
        .as_deref()
        .map(|i| ix.resolve(i).to_owned())
        .filter(|i| ix.items.contains_key(i)))
}

/// A set entry as an answer gives it.
fn to_entry(v: Value) -> io::Result<SetEntry> {
    SetEntry::from_json(&v).ok_or_else(|| io::Error::other("the library's entry isn't readable"))
}

impl Library {
    /// Item `id`'s bytes replaced by the file at `path`: the item keeps its id, name,
    /// place, title, tags, kind, sets and data; the bytes it had are kept as a version for
    /// the trash's days ([`replaced`](Self::replaced)). `rev`: the item's as last seen
    /// (`None`: not checked; a change since is refused with
    /// [`CHANGED_ELSEWHERE`](crate::index::CHANGED_ELSEWHERE) and the item as it is now,
    /// unless `overwrite`). A file of at most [`MAX_INLINE_BYTES`] goes in the request;
    /// a bigger one is pushed as [`upload`](Self::upload) pushes, `progress` getting
    /// (bytes, total). The item now.
    pub fn replace(
        &self,
        id: &str,
        path: &Path,
        rev: Option<u64>,
        overwrite: bool,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<Item> {
        let size = std::fs::metadata(path)?.len();
        if size <= MAX_INLINE_BYTES as u64 {
            let item = self.replace_bytes(id, &std::fs::read(path)?, rev, overwrite)?;
            progress(size, size);
            return Ok(item);
        }
        let ask = json!({"id": id, "rev": rev, "overwrite": overwrite, "size": size});
        let offer = self.ask_json(kinds::REPLACE, ask.to_string().as_bytes())?;
        let done = self.push_offered(path, size, &offer, progress)?;
        self.item(done["item"].as_str().unwrap_or(id))
    }

    /// Item `id`'s bytes replaced by `bytes` (at most [`MAX_INLINE_BYTES`]), in one
    /// request, as [`replace`](Self::replace). The item now.
    pub fn replace_bytes(
        &self,
        id: &str,
        bytes: &[u8],
        rev: Option<u64>,
        overwrite: bool,
    ) -> io::Result<Item> {
        let ask = json!({"id": id, "rev": rev, "overwrite": overwrite,
            "content": idn_common::text::base64(bytes)});
        let v = self.ask_long(kinds::REPLACE, ask, INLINE_WAIT)?;
        Item::from_json(&v).ok_or_else(|| io::Error::other("the library's item isn't readable"))
    }

    /// An entry made (`kind` "set_entry_make") or changed with the file at `path` as its
    /// content: inline when small, else pushed.
    fn entry_with_file(
        &self,
        kind: &str,
        mut ask: Value,
        path: &Path,
        folder: &str,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<SetEntry> {
        let size = std::fs::metadata(path)?.len();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let mut c = json!({"name": name, "folder": folder});
        if size <= MAX_INLINE_BYTES as u64 {
            c["base64"] = json!(idn_common::text::base64(std::fs::read(path)?));
            ask["content"] = c;
            let v = self.ask_long(kind, ask, INLINE_WAIT)?;
            progress(size, size);
            return to_entry(v);
        }
        c["size"] = json!(size);
        ask["content"] = c;
        let offer = self.ask_json(kind, ask.to_string().as_bytes())?;
        let done = self.push_offered(path, size, &offer, progress)?;
        to_entry(done["entry"].clone())
    }

    /// Makes an entry in set `set` (`kind`, `name`) with the file at `path` as its content,
    /// both at once: an item made of the file in the library's `folder` ("" the top) under
    /// the file's name, and the entry naming it; a crash on the way leaves both or
    /// neither. `more`: `{"data", "folder", "at", "holder"}` as
    /// [`set_entry_make`](Self::set_entry_make)'s (`folder` there: the set's folder). A
    /// file of at most [`MAX_INLINE_BYTES`] goes in the request; a bigger one is pushed,
    /// `progress` getting (bytes, total), and the entry is made once it is in.
    #[allow(clippy::too_many_arguments)]
    pub fn set_entry_make_with_file(
        &self,
        set: &str,
        kind: &str,
        name: &str,
        path: &Path,
        folder: &str,
        more: Value,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<SetEntry> {
        let mut ask = if more.is_object() { more } else { json!({}) };
        ask["set"] = json!(set);
        ask["kind"] = json!(kind);
        ask["name"] = json!(name);
        self.entry_with_file(kinds::SET_ENTRY_MAKE, ask, path, folder, progress)
    }

    /// Changes entry `id` of set `set` with the file at `path` as its content, as
    /// [`set_entry_make_with_file`](Self::set_entry_make_with_file): an entry whose item is
    /// in the library has that item's bytes replaced (the old ones kept as a version);
    /// otherwise a new item is made of the file in `folder`. `change` as
    /// [`set_entry_change`](Self::set_entry_change)'s but for `item` (its `rev`, the
    /// entry's, is the check).
    pub fn set_entry_change_with_file(
        &self,
        set: &str,
        id: &str,
        path: &Path,
        folder: &str,
        change: Value,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<SetEntry> {
        let mut ask = if change.is_object() {
            change
        } else {
            json!({})
        };
        ask["set"] = json!(set);
        ask["id"] = json!(id);
        self.entry_with_file(kinds::SET_ENTRY_CHANGE, ask, path, folder, progress)
    }

    /// Deletes entries `ids` of set `set`, and puts into the trash each of their items
    /// that no entry and no set holds then: the entries deleted, and the items put into the
    /// trash (one held in use or in a read-only folder stays).
    pub fn set_entry_delete_with_items(
        &self,
        set: &str,
        ids: &[String],
        holder: Option<&str>,
    ) -> io::Result<(Vec<String>, Vec<String>)> {
        let ask = json!({"set": set, "ids": ids, "holder": holder, "with_items": true});
        let v = self.ask_json(kinds::SET_ENTRY_DELETE, ask.to_string().as_bytes())?;
        let ids = |k: &str| -> Vec<String> {
            v[k].as_array()
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        };
        Ok((ids("deleted"), ids("trashed")))
    }
}

#[cfg(test)]
mod tests;
