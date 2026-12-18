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

use crate::index::{self, Entry, Index, MAX_INLINE_BYTES, Replaced};
use crate::merge::{Rev, check_rev};
use crate::server::{Caller, INCOMING_DIR, LibraryServer, entry_item};
use crate::{Item, Library, META_DIR, SetEntry, kinds};
use idn_common::sync::LockOk as _;
use idn_open_protocol::channel::Peer;
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a request carrying a file's bytes inline may take to reach the library and be
/// written.
const INLINE_WAIT: Duration = Duration::from_secs(60);
/// The refusals to a viewer, for a recording, and for a push from no machine.
const VIEWER: &str = "a viewer can't change items";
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
    /// Whether item `e`'s bytes may be replaced: not a recording's, nor in an indexed folder
    /// read-only to the library.
    pub(crate) fn may_replace(&self, e: &Entry) -> Result<(), String> {
        if e.kind == crate::recording::KIND {
            return Err(RECORDING.into());
        }
        if !self.may_write(&e.path) {
            return Err(index::READ_ONLY_SHARE.to_owned() + ": its bytes can't be replaced there");
        }
        Ok(())
    }

    /// Item `id`'s file replaced by the file at `new` (on the library's machine), whose
    /// SHA-256 is `sha`: `new` is moved into the item's place, the item keeping its id,
    /// name, place, title, tags, kind, sets and data; its size, time and SHA-256 are the
    /// new file's, its `rev` goes up, and the feed says `changed {"what": "file"}`. The
    /// bytes it had are kept (by `by`) as a version for the trash's days, in the trash under
    /// the version's id ([`Replaced::file`]): the version's id. `None`: the same bytes as it
    /// has (nothing changes, `new` is removed), or none of its bytes here to keep (an item
    /// whose file isn't here: the new bytes come in, no version).
    ///
    /// For a change made elsewhere too (another campus's new bytes): call it with the
    /// item's SHA-256 still the one of the bytes here, so that they are kept. Not for a
    /// recording, nor in an indexed folder whose write switch is off. Nothing is written;
    /// on an error nothing changed.
    pub fn replace_file(
        &mut self,
        id: &str,
        new: &Path,
        sha: &str,
        by: &str,
    ) -> Result<Option<String>, String> {
        let id = self.resolve(id).to_owned();
        let e = self.items.get(&id).cloned().ok_or("no such item")?;
        self.may_replace(&e)?;
        let sha = sha.to_ascii_lowercase();
        if !index::is_sha(&sha) {
            return Err("not a SHA-256".into());
        }
        if !e.away && e.sha256.as_deref() == Some(sha.as_str()) {
            let _ = std::fs::remove_file(new);
            return Ok(None);
        }
        let to = self
            .full(&e.path)
            .ok_or("its folder is no longer indexed")?;
        let name = e.path.rsplit('/').next().unwrap_or(&e.path).to_owned();
        // The bytes it has, kept aside first (none when its file isn't here).
        let keep = !e.away && to.is_file();
        let version = keep.then(|| {
            let mut was = e.to_json();
            was["file"] = json!(true);
            self.keep_replaced("item", &id, was, by)
        });
        let kept = version.as_ref().map(|v| self.trash_dir_of(&e.path).join(v));
        let undo = |ix: &mut Index| {
            if let (Some(v), Some(d)) = (&version, &kept) {
                ix.replaced.remove(v);
                let _ = std::fs::remove_dir_all(d);
            }
        };
        if let Some(d) = &kept {
            let moved = std::fs::create_dir_all(d)
                .and_then(|()| crate::merge::move_file(&to, &d.join(&name)));
            if let Err(x) = moved {
                undo(self);
                return Err(format!("{}: {x}", to.display()));
            }
        } else if let Some(d) = to.parent() {
            std::fs::create_dir_all(d).map_err(|x| x.to_string())?;
        }
        let m = crate::merge::move_file(new, &to).and_then(|()| std::fs::metadata(&to));
        let m = match m {
            Ok(m) => m,
            Err(x) => {
                // (The bytes it had put back.)
                if let Some(d) = &kept {
                    let _ = crate::merge::move_file(&d.join(&name), &to);
                }
                undo(self);
                return Err(format!("{}: {x}", to.display()));
            }
        };
        let mut n = e;
        (n.size, n.mtime, n.sha256, n.away) = (m.len(), index::mtime_of(&m), Some(sha), false);
        if n.kind == "font" {
            n.font = crate::filekinds::names_if_font(&n.kind, &to);
        }
        self.put(n);
        self.note_with("changed", &id, Some(json!({"what": "file"})));
        Ok(version)
    }

    /// Item `id` given back the bytes version `r` kept ([`Replaced::file`]), as a replace:
    /// the bytes of now kept as a version in turn (by `by`); `r` no longer kept.
    pub(crate) fn file_put_back(&mut self, id: &str, r: &Replaced, by: &str) -> Result<(), String> {
        let path = r.was["path"].as_str().unwrap_or("");
        let name = path.rsplit('/').next().unwrap_or(path);
        let file = self.trashed_at(path, &r.id).join(name);
        if name.is_empty() || !file.is_file() {
            return Err("the version's bytes are no longer kept".into());
        }
        let sha = match r.was["sha256"].as_str().filter(|s| index::is_sha(s)) {
            Some(s) => s.to_owned(),
            None => index::sha256_of(&file, 0).map_err(|e| e.to_string())?,
        };
        self.replace_file(id, &file, &sha, by)?;
        self.drop_version_file(&r.id);
        self.replaced.remove(&r.id);
        Ok(())
    }

    /// The bytes version `id` kept ([`Replaced::file`]) removed from the trash (the
    /// version itself stays listed until taken out).
    pub(crate) fn drop_version_file(&mut self, id: &str) {
        if let Some(r) = self.replaced.get(id).filter(|r| r.file()) {
            let dir = self.trashed_at(r.was["path"].as_str().unwrap_or(""), &r.id);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl LibraryServer {
    /// Written as one record ([`Index::save_as_one`]), and told to those waiting.
    fn saved_as_one(&self, ix: &Index) {
        if let Err(e) = ix.save_as_one() {
            idn_open_protocol::log::log(&format!("library: saving its index: {e}"));
        }
        self.saved(ix);
    }

    /// `bytes` as a file in the incoming folder, and its SHA-256.
    fn inline_file(&self, bytes: &[u8]) -> Result<(PathBuf, String), String> {
        use sha2::{Digest, Sha256};
        let dir = self.dir.join(META_DIR).join(INCOMING_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let f = dir.join(format!(
            "inline-{}",
            idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>())
        ));
        std::fs::write(&f, bytes).map_err(|e| e.to_string())?;
        Ok((f, idn_common::hex::hex(&Sha256::digest(bytes))))
    }

    /// Item `id`'s bytes replaced by the file at `path` on the library's machine (copied
    /// in; the file stays where it is), made against `seen` (the item's `rev` as last seen,
    /// refused with [`index::changed_elsewhere`] when it changed since, unless it
    /// overwrites) by `by`: the item now. For a program hosting the library.
    pub fn replace_from(&self, id: &str, path: &Path, seen: Rev, by: &str) -> Result<Item, String> {
        let dir = self.dir.join(META_DIR).join(INCOMING_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!(
            "replace-{}",
            idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>())
        ));
        let sha = std::fs::copy(path, &tmp)
            .and_then(|_| index::sha256_of(&tmp, 0))
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                e.to_string()
            })?;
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
            return Err(VIEWER.into());
        }
        let id = v["id"].as_str().unwrap_or("");
        let seen = Rev::of(v);
        let by = by_of(who);
        match (&v["content"], v["size"].as_u64()) {
            (Value::Null, Some(size)) => {
                let from = from.ok_or(NO_PUSH)?;
                let (id, name) = {
                    let meta = self.meta();
                    let facts = self.facts.lock_ok();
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
        let meta = self.meta();
        let facts = self.facts.lock_ok();
        let mut ix = self.index.lock_ok();
        // (What came before written on its own: the record holds this change alone.)
        if let Err(e) = ix.save() {
            idn_open_protocol::log::log(&format!("library: saving its index: {e}"));
        }
        let done = check_rev(&ix, id, seen, &meta, &facts)
            .and_then(|()| ix.replace_file(id, file, sha, by));
        if let Err(e) = done {
            let _ = std::fs::remove_file(file);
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
            return Err(VIEWER.into());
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
            return Err(VIEWER.into());
        }
        if v.get("item").is_some() {
            return Err("item or the file, not both".into());
        }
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
        let dir = self.dir.join(META_DIR).join(INCOMING_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let tmp = dir.join(format!(
            "entry-{}",
            idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>())
        ));
        let sha = std::fs::copy(path, &tmp)
            .and_then(|_| index::sha256_of(&tmp, 0))
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!("{}: {e}", path.display())
            })?;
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
        let mut ix = self.index.lock_ok();
        if let Err(e) = ix.save() {
            idn_open_protocol::log::log(&format!("library: saving its index: {e}"));
        }
        let r = self.entry_content_with(&mut ix, who, make, v, name, folder, file, sha);
        match &r {
            Ok(_) => self.saved_as_one(&ix),
            Err(_) => {
                let _ = std::fs::remove_file(file);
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
            let content = e.sha256.as_deref() != Some(sha);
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
        std::fs::create_dir_all(&into).map_err(|e| e.to_string())?;
        let to = index::free_place(&into, name);
        crate::merge::move_file(file, &to).map_err(|e| e.to_string())?;
        let font = crate::filekinds::names_if_font(&index::kind_for(name), &to);
        let rel = index::in_folder(&folder, &to);
        let item = match ix.add(&rel, sha.to_owned(), font) {
            Ok(e) => e.id,
            Err(e) => {
                let _ = std::fs::remove_file(&to);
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
            return Err(VIEWER.into());
        }
        let mut ix = self.index.lock_ok();
        // (Their items, before they go.)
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
        let mut req = v.clone();
        if let Some(o) = req.as_object_mut() {
            o.remove("with_items");
        }
        let mut answer = ix.set_entry_delete(who, &req)?;
        let by = by_of(who);
        let (mut trashed, mut kept) = (Vec::new(), Vec::new());
        for i in items {
            if !ix.items.contains_key(&i) || held_by_sets(&ix, &i) {
                continue;
            }
            match ix.delete(&i, &by) {
                Ok(()) => trashed.push(i),
                Err(e) => kept.push(json!({"id": i, "why": e})),
            }
        }
        // (Who deleted the entries and items, and whether for every campus: told to the
        // sync with the index still held.)
        let gone: Vec<String> = answer["deleted"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .chain(trashed.iter().cloned())
            .collect();
        self.sync.deleted_by(&gone, &by, v["everywhere"] == true);
        answer["trashed"] = json!(trashed);
        if !kept.is_empty() {
            answer["kept"] = json!(kept);
        }
        self.saved(&ix);
        Ok(answer)
    }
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
mod tests {
    use super::*;
    use crate::index::JOURNAL_FILE;
    use idn_common::testing::TempDir;
    use idn_common::text::base64;
    use idn_open_protocol::channel::{FileInfo, Reply};
    use std::sync::Arc;
    use std::time::Instant;

    fn peer() -> Peer {
        Peer {
            fingerprint: "f".into(),
            name: "Booth".into(),
            kind: "app".into(),
        }
    }

    fn sha_of(b: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        idn_common::hex::hex(&Sha256::digest(b))
    }

    /// A library with media files `a`, `b` and `c` (their SHA-256s worked out): the server
    /// and their ids in that order.
    fn library(base: &TempDir) -> (Arc<LibraryServer>, Vec<String>) {
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["a", "b", "c"] {
            std::fs::write(dir.join(format!("{n}.mp4")), format!("the bytes of {n}")).unwrap();
        }
        let lib = LibraryServer::open(&dir, "Replace").unwrap();
        lib.rescan();
        let ids = {
            let mut ix = lib.index.lock_ok();
            for (id, path) in ix.unhashed() {
                let f = ix.full(&path).unwrap();
                let m = std::fs::metadata(&f).unwrap();
                let sha = index::sha256_of(&f, 0).unwrap();
                ix.set_sha(&id, (m.len(), index::mtime_of(&m)), sha);
            }
            ["a", "b", "c"]
                .iter()
                .map(|n| ix.by_path(&format!("{n}.mp4")).unwrap().id.clone())
                .collect()
        };
        lib.saved(&lib.index.lock_ok());
        (lib, ids)
    }

    /// A request from a machine of the site (an operator).
    fn ask(lib: &LibraryServer, kind: &str, v: Value) -> Result<Value, String> {
        match lib.request(&peer(), kind, v.to_string().as_bytes()) {
            Some(Reply::Ok(b)) => Ok(serde_json::from_slice(&b).unwrap()),
            Some(Reply::Error(e)) => Err(e),
            _ => panic!("{kind}: not answered"),
        }
    }

    fn state(lib: &LibraryServer, offer: &Value) -> Value {
        ask(lib, kinds::UPLOAD_STATE, json!({"token": offer["token"]})).unwrap()
    }

    /// `bytes` pushed for the upload `offer` gave, after what the library holds of them:
    /// all of them, or (`whole` false) cut after the first half.
    fn push(lib: &LibraryServer, offer: &Value, bytes: &[u8], whole: bool) {
        let info = FileInfo {
            id: offer["file_id"].as_str().unwrap().into(),
            name: "file".into(),
            size: bytes.len() as u64,
            version: sha_of(bytes),
        };
        let mut sink = lib.on_push(&peer(), &info).expect("the push taken");
        let from = sink.held().unwrap().map_or(0, |(n, _)| n as usize);
        sink.begin(&info).unwrap();
        if whole {
            sink.write(&bytes[from..]).unwrap();
            sink.finish(&info).unwrap();
            drop(sink);
            lib.on_received(&info, Ok(()));
        } else {
            sink.write(&bytes[from..bytes.len() / 2]).unwrap();
            drop(sink);
            lib.on_received(&info, Err(io::Error::from(io::ErrorKind::ConnectionReset)));
        }
    }

    /// The journal's records, in order.
    fn records(lib: &LibraryServer) -> Vec<Value> {
        let b = std::fs::read(lib.dir.join(META_DIR).join(JOURNAL_FILE)).unwrap_or_default();
        let mut out = Vec::new();
        let mut at = 8;
        while at + 8 <= b.len() {
            let n = u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
            out.push(crate::index::cbor::decode(&b[at + 8..at + 8 + n]).unwrap());
            at += 8 + n;
        }
        out
    }

    /// The versions kept of item `id`.
    fn versions(lib: &LibraryServer, id: &str) -> Vec<Value> {
        let v = lib.replaced(&Caller::local(&json!({})), Some(id));
        v["versions"].as_array().cloned().unwrap_or_default()
    }

    fn bytes_of(lib: &LibraryServer, id: &str) -> Vec<u8> {
        std::fs::read(lib.path_of(id).unwrap()).unwrap()
    }

    /// New bytes sent in the request: the item keeps its id, title and place, its size,
    /// SHA-256 and rev change, the feed says so, the bytes it had are kept as a version, and
    /// it is written as one record. A stale rev, a viewer, a recording-less refusal and the
    /// same bytes again change nothing; another item's bytes are allowed.
    #[test]
    fn new_bytes_in_the_request_keep_the_item() {
        let base = TempDir::new("lib-replace-content");
        let (lib, ids) = library(&base);
        let (a, b) = (&ids[0], &ids[1]);
        lib.set_info(a, "Welcome", &["intro".into()]).unwrap();
        let before = lib.item(a).unwrap();
        let new = b"the new bytes of a, a little longer".to_vec();
        let got = ask(
            &lib,
            kinds::REPLACE,
            json!({"id": a, "rev": before.rev, "content": base64(&new)}),
        )
        .unwrap();
        assert_eq!(got["id"], json!(a));
        assert_eq!(got["path"], "a.mp4");
        assert_eq!(got["title"], "Welcome");
        assert_eq!(got["size"], json!(new.len()));
        assert_eq!(got["sha256"], json!(sha_of(&new)));
        assert!(got["rev"].as_u64().unwrap() > before.rev);
        assert_eq!(bytes_of(&lib, a), new);
        let (feed, _, _) = lib.changes(0, Duration::ZERO);
        assert!(feed.iter().any(|c| c.kind == "changed"
            && c.id == *a
            && c.detail.as_ref().is_some_and(|d| d["what"] == "file")));
        // One record: the item and its version.
        let last = records(&lib).pop().unwrap();
        assert_eq!(last["item"]["id"], json!(a));
        assert_eq!(last["replaced"]["of"], json!(a));
        let vs = versions(&lib, a);
        assert_eq!(vs.len(), 1);
        assert_eq!(vs[0]["file"], true);
        assert_eq!(vs[0]["size"], json!("the bytes of a".len()));

        // Made against the rev before: refused, nothing changed.
        let e = ask(
            &lib,
            kinds::REPLACE,
            json!({"id": a, "rev": before.rev, "content": base64(b"other")}),
        )
        .unwrap_err();
        assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
        assert_eq!(bytes_of(&lib, a), new);
        // The same bytes again: nothing changes, no version.
        let now = lib.item(a).unwrap().rev;
        let same = ask(
            &lib,
            kinds::REPLACE,
            json!({"id": a, "content": base64(&new)}),
        )
        .unwrap();
        assert_eq!(same["rev"], json!(now));
        assert_eq!(versions(&lib, a).len(), 1);
        // A viewer may not; nor more than the inline limit; nor neither way.
        let viewer = lib.local(&json!({"op": "replace", "as": {"role": "viewer"}, "id": a,
            "content": base64(b"x")}));
        assert_eq!(viewer.unwrap_err(), VIEWER);
        let big = vec![0u8; MAX_INLINE_BYTES + 1];
        assert!(
            ask(
                &lib,
                kinds::REPLACE,
                json!({"id": a, "content": base64(&big)})
            )
            .unwrap_err()
            .contains("at most")
        );
        assert!(ask(&lib, kinds::REPLACE, json!({"id": a})).is_err());
        // Pushed bytes need a machine of the site.
        assert_eq!(
            lib.local(&json!({"op": "replace", "id": a, "size": 5}))
                .unwrap_err(),
            NO_PUSH
        );
        // Another item's bytes: allowed, both stay.
        ask(
            &lib,
            kinds::REPLACE,
            json!({"id": a, "content": base64(b"the bytes of b")}),
        )
        .unwrap();
        assert_eq!(lib.item(a).unwrap().sha256, lib.item(b).unwrap().sha256);
        assert!(lib.item(b).is_some());
        drop(lib);
    }

    /// The bytes an item had: listed with their size, counted as room taken, given back as
    /// a replace (the bytes of then kept in turn), and gone with their days.
    #[test]
    fn old_bytes_are_listed_given_back_and_let_go_of() {
        let base = TempDir::new("lib-replace-versions");
        let (lib, ids) = library(&base);
        let a = &ids[0];
        let room = lib.index.lock_ok().bytes();
        let new = b"twenty-six bytes, as new..".to_vec();
        ask(
            &lib,
            kinds::REPLACE,
            json!({"id": a, "content": base64(&new)}),
        )
        .unwrap();
        let old = "the bytes of a".len() as u64;
        assert_eq!(
            lib.index.lock_ok().bytes(),
            room - old + new.len() as u64 + old
        );
        let v1 = versions(&lib, a)[0]["id"].as_str().unwrap().to_owned();

        let back = lib
            .local(&json!({"op": "replaced_restore", "id": v1}))
            .unwrap();
        assert_eq!(back["id"], json!(a));
        assert_eq!(bytes_of(&lib, a), b"the bytes of a");
        let vs = versions(&lib, a);
        assert_eq!(vs.len(), 1, "{vs:?}");
        assert_ne!(vs[0]["id"], json!(v1));
        assert_eq!(vs[0]["size"], json!(new.len()));
        let v2 = vs[0]["id"].as_str().unwrap().to_owned();
        let kept_at = {
            let ix = lib.index.lock_ok();
            ix.trashed_at("a.mp4", &v2)
        };
        assert!(kept_at.join("a.mp4").is_file());
        assert!(!lib.index.lock_ok().trashed_at("a.mp4", &v1).exists());

        // Past the trash's days: gone, its bytes with it.
        {
            let mut ix = lib.index.lock_ok();
            ix.replaced.get_mut(&v2).unwrap().at = 0;
            ix.purge_trash();
        }
        assert!(versions(&lib, a).is_empty());
        assert!(!kept_at.exists());
        assert_eq!(lib.index.lock_ok().bytes(), room);
        drop(lib);
    }

    /// New bytes pushed: the rev is checked when asked and again once the bytes are in
    /// (then dropped); in, the item has them and the old ones are a version.
    #[test]
    fn pushed_bytes_are_checked_again_once_in() {
        let base = TempDir::new("lib-replace-push");
        let (lib, ids) = library(&base);
        let a = &ids[0];
        let new = vec![7u8; 1000];
        let rev = lib.item(a).unwrap().rev;
        let offer = ask(
            &lib,
            kinds::REPLACE,
            json!({"id": a, "rev": rev, "size": new.len()}),
        )
        .unwrap();
        assert!(offer["file_id"].as_str().unwrap().starts_with("upload:"));
        // Changed meanwhile: the bytes, once in, are refused and dropped.
        lib.set_info(a, "Changed", &[]).unwrap();
        push(&lib, &offer, &new, true);
        let s = state(&lib, &offer);
        assert_eq!(s["state"], "failed");
        assert!(
            s["error"]
                .as_str()
                .unwrap()
                .starts_with(index::CHANGED_ELSEWHERE),
            "{s}"
        );
        assert_eq!(bytes_of(&lib, a), b"the bytes of a");
        let incoming = lib.dir.join(META_DIR).join(INCOMING_DIR);
        assert!(!incoming.join(offer["token"].as_str().unwrap()).exists());
        assert!(versions(&lib, a).is_empty());
        // Asked with a rev already old: refused at once.
        let stale = ask(
            &lib,
            kinds::REPLACE,
            json!({"id": a, "rev": rev, "size": new.len()}),
        );
        assert!(stale.unwrap_err().starts_with(index::CHANGED_ELSEWHERE));

        // With the rev of now, cut once on the way: in.
        let rev = lib.item(a).unwrap().rev;
        let offer = ask(
            &lib,
            kinds::REPLACE,
            json!({"id": a, "rev": rev, "size": new.len()}),
        )
        .unwrap();
        push(&lib, &offer, &new, false);
        assert_eq!(state(&lib, &offer)["state"], "cut");
        push(&lib, &offer, &new, true);
        let s = state(&lib, &offer);
        assert_eq!(s["state"], "done", "{s}");
        assert_eq!(s["item"], json!(a));
        assert_eq!(bytes_of(&lib, a), new);
        let item = lib.item(a).unwrap();
        assert_eq!(item.title, "Changed");
        assert!(item.rev > rev);
        assert_eq!(versions(&lib, a).len(), 1);
        drop(lib);
    }

    fn make_set(lib: &LibraryServer) -> String {
        let s = ask(lib, kinds::SET_MAKE, json!({"name": "Sunday"})).unwrap();
        s["id"].as_str().unwrap().to_owned()
    }

    fn entries(lib: &LibraryServer, set: &str) -> Vec<Value> {
        let s = ask(lib, kinds::SETS, json!({ "id": set })).unwrap();
        s["entries"].as_array().cloned().unwrap_or_default()
    }

    /// An entry made with its file in the request: an item made of the file where it says,
    /// and the entry naming it, written as one record. One refused leaves no file and no
    /// item.
    #[test]
    fn an_entry_made_with_its_file_is_one_record() {
        let base = TempDir::new("lib-replace-entry-make");
        let (lib, _) = library(&base);
        let set = make_set(&lib);
        let bytes = b"a presentation".to_vec();
        let entry = ask(
            &lib,
            kinds::SET_ENTRY_MAKE,
            json!({"set": set, "kind": "presentation", "name": "Welcome",
                "content": {"name": "Welcome.pptx", "folder": "Shows", "base64": base64(&bytes)}}),
        )
        .unwrap();
        let item = entry["item"].as_str().unwrap().to_owned();
        assert_eq!(entry["name"], "Welcome");
        assert_eq!(lib.rel_path(&item).unwrap(), "Shows/Welcome.pptx");
        assert_eq!(bytes_of(&lib, &item), bytes);
        assert_eq!(lib.item(&item).unwrap().sha256.unwrap(), sha_of(&bytes));
        let last = records(&lib).pop().unwrap();
        assert_eq!(last["item"]["id"], json!(item));
        // (The set as the parts that changed: the new entry, its list, its head.)
        assert_eq!(last["set_parts"]["id"], json!(set));
        assert_eq!(last["set_parts"]["entries"][0]["name"], "Welcome");
        assert_eq!(entries(&lib, &set).len(), 1);

        // Refused (a kind that isn't one; both an item and content; a viewer): nothing.
        let items = lib.catalog().items.len();
        let bad = json!({"set": set, "kind": "Not A Kind", "name": "x",
            "content": {"name": "Other.pptx", "folder": "Shows", "base64": base64(b"x")}});
        assert!(ask(&lib, kinds::SET_ENTRY_MAKE, bad).is_err());
        let both = json!({"set": set, "kind": "presentation", "name": "x", "item": item,
            "content": {"name": "Other.pptx", "base64": base64(b"x")}});
        assert!(ask(&lib, kinds::SET_ENTRY_MAKE, both).is_err());
        let viewer = lib.local(&json!({"op": "set_entry_make", "as": {"role": "viewer"},
            "set": set, "kind": "presentation", "name": "x",
            "content": {"name": "Other.pptx", "base64": base64(b"x")}}));
        assert_eq!(viewer.unwrap_err(), VIEWER);
        assert_eq!(lib.catalog().items.len(), items);
        assert!(!lib.dir.join("Shows/Other.pptx").exists());
        assert_eq!(entries(&lib, &set).len(), 1);
        drop(lib);
    }

    /// The host's program makes and changes an entry with a file from a path, of any
    /// size, in one call: the item made of a copy (the file stays), under the file's own
    /// name unless one is given, one record; a change replaces the item's bytes and keeps
    /// the old ones. One refused leaves no file and no item.
    #[test]
    fn the_host_makes_an_entry_with_a_file_from_a_path() {
        let base = TempDir::new("lib-replace-entry-from");
        let (lib, _) = library(&base);
        let set = make_set(&lib);
        let outside = base.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let big = vec![7u8; MAX_INLINE_BYTES + 10];
        let path = outside.join("Welcome.pptx");
        std::fs::write(&path, &big).unwrap();
        let entry = lib
            .set_entry_make_from(
                &json!({"set": set, "kind": "presentation", "name": "Welcome",
                    "content": {"folder": "Shows"}}),
                &path,
            )
            .unwrap();
        let item = entry["item"].as_str().unwrap().to_owned();
        assert_eq!(lib.rel_path(&item).unwrap(), "Shows/Welcome.pptx");
        assert_eq!(bytes_of(&lib, &item), big);
        assert!(path.is_file(), "the file given stays");
        let last = records(&lib).pop().unwrap();
        assert_eq!(last["item"]["id"], json!(item));
        assert_eq!(last["set_parts"]["entries"][0]["name"], "Welcome");
        // Changed with another file: the same item, new bytes, the old kept.
        let next = outside.join("next.bin");
        std::fs::write(&next, b"second").unwrap();
        let changed = lib
            .set_entry_change_from(
                &json!({"set": set, "id": entry["id"], "rev": entry["rev"]}),
                &next,
            )
            .unwrap();
        assert_eq!(changed["item"], json!(item));
        assert_eq!(bytes_of(&lib, &item), b"second");
        assert_eq!(lib.rel_path(&item).unwrap(), "Shows/Welcome.pptx");
        assert_eq!(versions(&lib, &item).len(), 1);
        // Refused: a viewer, an item named too, a kind that isn't one, no such file.
        let items = lib.catalog().items.len();
        let ask = |v: Value, p: &Path| lib.set_entry_make_from(&v, p);
        let viewer = json!({"set": set, "kind": "presentation", "name": "x",
            "as": {"role": "viewer"}});
        assert_eq!(ask(viewer, &next).unwrap_err(), VIEWER);
        let both = json!({"set": set, "kind": "presentation", "name": "x", "item": item});
        assert!(ask(both, &next).is_err());
        let bad = json!({"set": set, "kind": "Not A Kind", "name": "x"});
        assert!(ask(bad, &next).is_err());
        let ok = json!({"set": set, "kind": "presentation", "name": "x"});
        assert!(ask(ok, &outside.join("none.bin")).is_err());
        assert_eq!(lib.catalog().items.len(), items);
        assert_eq!(entries(&lib, &set).len(), 1);
        let incoming = lib.dir.join(META_DIR).join(INCOMING_DIR);
        assert_eq!(std::fs::read_dir(incoming).map_or(0, |d| d.count()), 0);
        drop(lib);
    }

    /// An entry made with a pushed file: nothing of it shows until the file is in, then
    /// both, `upload_state` answering the entry. A push never finished leaves nothing.
    #[test]
    fn an_entry_made_with_a_pushed_file_shows_once_it_is_in() {
        let base = TempDir::new("lib-replace-entry-push");
        let (lib, _) = library(&base);
        let set = make_set(&lib);
        let bytes = vec![3u8; 2000];
        let ask_make = |name: &str| {
            ask(
                &lib,
                kinds::SET_ENTRY_MAKE,
                json!({"set": set, "kind": "playlist", "name": name,
                    "content": {"name": format!("{name}.json"), "folder": "Lists", "size": bytes.len()}}),
            )
            .unwrap()
        };
        let items = lib.catalog().items.len();
        let offer = ask_make("Songs");
        assert!(offer["token"].is_string());
        push(&lib, &offer, &bytes, false);
        assert!(entries(&lib, &set).is_empty());
        assert_eq!(lib.catalog().items.len(), items);
        push(&lib, &offer, &bytes, true);
        let s = state(&lib, &offer);
        assert_eq!(s["state"], "done", "{s}");
        let entry = &s["entry"];
        assert_eq!(entry["name"], "Songs");
        let item = entry["item"].as_str().unwrap();
        assert_eq!(s["item"], json!(item));
        assert_eq!(lib.rel_path(item).unwrap(), "Lists/Songs.json");
        assert_eq!(entries(&lib, &set).len(), 1);
        let last = records(&lib).pop().unwrap();
        assert!(
            last["item"].is_object() && last["set_parts"].is_object(),
            "{last}"
        );

        // Offered, half pushed, then given up: nothing of it, its bytes gone.
        let offer = ask_make("Hymns");
        push(&lib, &offer, &bytes, false);
        // (The first look sees what came since the last one; the next, nothing more.)
        lib.end_old_uploads(Instant::now() + Duration::from_secs(2 * 24 * 3600));
        lib.end_old_uploads(Instant::now() + Duration::from_secs(4 * 24 * 3600));
        assert!(ask(&lib, kinds::UPLOAD_STATE, json!({"token": offer["token"]})).is_err());
        assert_eq!(entries(&lib, &set).len(), 1);
        assert_eq!(lib.catalog().items.len(), items + 1);
        let incoming = lib.dir.join(META_DIR).join(INCOMING_DIR);
        let left: Vec<_> = std::fs::read_dir(&incoming)
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        assert!(left.is_empty(), "{left:?}");
        drop(lib);
    }

    /// An entry changed with content: its item gets the bytes as a replace (the entry's rev
    /// the check, the entry's rev up); an entry without an item gets a new one.
    #[test]
    fn an_entry_changed_with_content_replaces_its_items_bytes() {
        let base = TempDir::new("lib-replace-entry-change");
        let (lib, _) = library(&base);
        let set = make_set(&lib);
        let content = |b: &[u8]| json!({"name": "Welcome.pptx", "base64": base64(b)});
        let made = ask(
            &lib,
            kinds::SET_ENTRY_MAKE,
            json!({"set": set, "kind": "presentation", "name": "Welcome",
                "content": content(b"first")}),
        )
        .unwrap();
        let (id, item) = (
            made["id"].as_str().unwrap().to_owned(),
            made["item"].as_str().unwrap().to_owned(),
        );
        let item_rev = lib.item(&item).unwrap().rev;
        let changed = ask(
            &lib,
            kinds::SET_ENTRY_CHANGE,
            json!({"set": set, "id": id, "rev": made["rev"], "content": content(b"second")}),
        )
        .unwrap();
        assert_eq!(changed["item"], json!(item));
        assert!(changed["rev"].as_u64() > made["rev"].as_u64());
        assert_eq!(bytes_of(&lib, &item), b"second");
        assert!(lib.item(&item).unwrap().rev > item_rev);
        assert_eq!(versions(&lib, &item).len(), 1);
        let last = records(&lib).pop().unwrap();
        assert!(
            last["item"].is_object()
                && last["replaced"].is_object()
                && last["set_parts"].is_object(),
            "{last}"
        );
        // The entry's rev seen before: refused, the bytes as they are.
        let stale = ask(
            &lib,
            kinds::SET_ENTRY_CHANGE,
            json!({"set": set, "id": id, "rev": made["rev"], "content": content(b"third")}),
        );
        assert!(stale.unwrap_err().starts_with(index::CHANGED_ELSEWHERE));
        assert_eq!(bytes_of(&lib, &item), b"second");

        // An entry with no item: a new item of the file.
        let bare = ask(
            &lib,
            kinds::SET_ENTRY_MAKE,
            json!({"set": set, "kind": "playlist", "name": "Songs"}),
        )
        .unwrap();
        let got = ask(
            &lib,
            kinds::SET_ENTRY_CHANGE,
            json!({"set": set, "id": bare["id"], "name": "Hymns",
                "content": {"name": "Hymns.json", "folder": "Lists", "base64": base64(b"[]")}}),
        )
        .unwrap();
        assert_eq!(got["name"], "Hymns");
        let new = got["item"].as_str().unwrap();
        assert_eq!(lib.rel_path(new).unwrap(), "Lists/Hymns.json");
        drop(lib);
    }

    /// Entries deleted with their items: an item no entry and no set holds then goes into
    /// the trash; one another entry or a set still holds stays.
    #[test]
    fn deleting_entries_with_their_items_keeps_those_still_held() {
        let base = TempDir::new("lib-replace-entry-delete");
        let (lib, ids) = library(&base);
        let (x, y, z) = (&ids[0], &ids[1], &ids[2]);
        let set = make_set(&lib);
        let entry = |name: &str, item: &str| -> String {
            let e = ask(
                &lib,
                kinds::SET_ENTRY_MAKE,
                json!({"set": set, "kind": "presentation", "name": name, "item": item}),
            )
            .unwrap();
            e["id"].as_str().unwrap().to_owned()
        };
        let (e1, e2, e3, e4) = (entry("1", x), entry("2", y), entry("3", y), entry("4", z));
        ask(
            &lib,
            kinds::SET_ITEMS,
            json!({"id": set, "how": "add", "ids": [z]}),
        )
        .unwrap();
        let got = ask(
            &lib,
            kinds::SET_ENTRY_DELETE,
            json!({"set": set, "ids": [e1, e2, e4], "with_items": true}),
        )
        .unwrap();
        assert_eq!(got["deleted"], json!([e1, e2, e4]));
        assert_eq!(got["trashed"], json!([x]));
        assert!(lib.item(x).is_none());
        assert!(
            lib.trash()["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["id"] == json!(x))
        );
        assert!(lib.item(y).is_some() && lib.item(z).is_some());
        assert_eq!(entries(&lib, &set).len(), 1);
        assert_eq!(entries(&lib, &set)[0]["id"], json!(e3));
        // Without `with_items`: the items stay.
        let got = ask(
            &lib,
            kinds::SET_ENTRY_DELETE,
            json!({"set": set, "ids": [e3]}),
        )
        .unwrap();
        assert!(got.get("trashed").is_none());
        assert!(lib.item(y).is_some());
        drop(lib);
    }
}
