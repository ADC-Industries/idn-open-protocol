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
//! item's is merged into that one). Its trash entry keeps what it had (`merged`), for an
//! unmerge. No `removed` is told for it: `merged` says its file went.

use crate::index::{self, Entry, Index, MAX_MARKS, MAX_SET_ITEMS, MAX_TAGS, Replaced, Trashed};
use crate::kinds;
use crate::server::{Caller, LibraryServer, entry_item};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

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
    Some(match kind {
        kinds::DUPLICATES => {
            let only = v["kinds"].as_array().map(|_| strings(&v["kinds"]));
            Ok(lib.duplicates(v["prefer_holder"].as_str(), only.as_deref()))
        }
        kinds::MERGE => {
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
        }
        // (A program on the library's machine: the site's own request is answered before
        // it comes here.)
        kinds::RESTORE => lib
            .restore_as(v["id"].as_str().unwrap_or(""), v["as"].as_str())
            .map(|e| json!({"id": e.id, "path": e.path})),
        kinds::REPLACED => Ok(lib.replaced(who, v["of"].as_str())),
        kinds::REPLACED_RESTORE => lib.replaced_restore(
            who,
            v["id"].as_str().unwrap_or(""),
            Rev::of(v),
            v["holder"].as_str(),
        ),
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
fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn new_id() -> String {
    idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>())
}

/// Moves the file `from` to `to`: renamed, or (another disk: an indexed share) copied with
/// its time kept and the original removed then. A folder (a recording) the same, whole.
pub(crate) fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    if std::fs::symlink_metadata(from)?.is_dir() {
        if let Err(e) = copy_dir(from, to) {
            let _ = std::fs::remove_dir_all(to);
            return Err(e);
        }
        return std::fs::remove_dir_all(from);
    }
    let m = std::fs::metadata(from)?;
    std::fs::copy(from, to)?;
    if let Ok(t) = m.modified()
        && let Ok(f) = std::fs::File::options().write(true).open(to)
    {
        let _ = f.set_modified(t);
    }
    if let Err(e) = std::fs::remove_file(from) {
        let _ = std::fs::remove_file(to);
        return Err(e);
    }
    Ok(())
}

/// The folder `from` copied to `to` (made), its files' times kept; links not followed.
fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    std::fs::create_dir(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let t = e.file_type()?;
        if t.is_dir() {
            copy_dir(&src, &dst)?;
        } else if t.is_file() {
            std::fs::copy(&src, &dst)?;
            if let Ok(at) = e.metadata().and_then(|m| m.modified())
                && let Ok(f) = std::fs::File::options().write(true).open(&dst)
            {
                let _ = f.set_modified(at);
            }
        }
    }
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
        let mut ix = self.index.lock_ok();
        let (merged, refused) = ix.merge(who, keep, drop, by, holder, confirm)?;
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
    /// "was"}]}`. A set's, or a set's entry's, only when `who` may see the set (a set no
    /// longer there: only an administrator).
    pub fn replaced(&self, who: &Caller, of: Option<&str>) -> Value {
        let ix = self.index.lock_ok();
        let versions: Vec<Value> = ix
            .replaced(None)
            .into_iter()
            .filter(|r| of.is_none_or(|o| r.of == o || ix.resolve(&r.of) == ix.resolve(o)))
            .filter(|r| match r.what.as_str() {
                "set" => ix.version_seen(who, &r.of),
                "entry" => ix.version_seen(who, r.was["set"].as_str().unwrap_or("")),
                _ => true,
            })
            .map(Replaced::to_json)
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
    pub fn replaced_restore(
        &self,
        who: &Caller,
        id: &str,
        seen: Rev,
        holder: Option<&str>,
    ) -> Result<Value, String> {
        // (The facts locked before the index, as everywhere.)
        let meta = self.meta();
        let facts = self.facts.lock_ok();
        let mut ix = self.index.lock_ok();
        let r = ix.replaced.get(id).cloned().ok_or(NO_SUCH_VERSION)?;
        let by = who.label();
        let now = if r.what == "set" {
            if !ix.version_seen(who, &r.of) {
                return Err(NO_SUCH_VERSION.into());
            }
            ix.set_put_back(who, &r, seen, holder, &by)?
        } else if r.what == "entry" {
            // (An entry of a set: given back over the entry, as a change of it.)
            if !ix.version_seen(who, r.was["set"].as_str().unwrap_or("")) {
                return Err(NO_SUCH_VERSION.into());
            }
            ix.entry_put_back(who, &r, seen, holder, &by)?
        } else {
            if who.role == "viewer" {
                return Err("a viewer can't change items".into());
            }
            let of = ix.resolve(&r.of).to_owned();
            if !ix.items.contains_key(&of) {
                return Err(if ix.trash.contains_key(&of) {
                    "the item is in the trash: put it back first".into()
                } else {
                    "the item is no longer in the library".into()
                });
            }
            check_rev(&ix, &of, seen, &meta, &facts)?;
            // (An item's bytes as they were: given back as new bytes are, those of now
            // kept as a version in turn.)
            if r.file() {
                ix.file_put_back(&of, &r, &by)?;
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
            // One that may travel first (none is merged into one that stays here), then
            // held by the preferred holder, then in most sets, then the oldest.
            let suggest = items
                .iter()
                .min_by_key(|e| {
                    (
                        e.local_only(),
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
    fn merge_refusal(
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
        // (Merged into one that stays here, a synced item would be gone at the other
        // campuses: kept the other way round, nothing is lost.)
        if k.local_only() && !d.local_only() {
            return Some("the item kept stays on this campus (an export): keep the other".into());
        }
        let (Some(a), Some(b)) = (&k.sha256, &d.sha256) else {
            return Some("its SHA-256 isn't worked out yet: try again shortly".into());
        };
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
                refused.push((d.clone(), "a viewer may not merge".into()));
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
        let into = self.trash_dir_of(&d.path).join(drop);
        std::fs::create_dir_all(&into).map_err(|x| x.to_string())?;
        if let Err(e) = move_file(&from, &into.join(file_name(&d.path))) {
            let _ = std::fs::remove_dir(&into);
            return Err(e.to_string());
        }
        // Told first: a program's map never shows it missing in between.
        self.note_with("merged", drop, Some(json!({"into": keep})));
        // Its id answers as the kept item from here on (and the ids merged into it).
        let followers = self.aliases_of(drop);
        self.take(drop);
        self.put_alias(drop, keep);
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
        // Tags added (the kept item's title stays); programs' data where it has none; its
        // last use, if later.
        if let Some(k) = self.items.get_mut(keep) {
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
        // Its attachments: to the kept item, or merged into one of the kept item's with
        // the same role and SHA-256.
        let mut repointed = Vec::new();
        for (aid, role) in self.attachments_of(drop) {
            let same = self
                .items
                .get(&aid)
                .and_then(|a| a.sha256.clone())
                .and_then(|sha| {
                    self.attachments_of(keep)
                        .into_iter()
                        .find(|(kid, krole)| {
                            *krole == role
                                && self.items.get(kid).and_then(|k| k.sha256.as_ref()) == Some(&sha)
                        })
                        .map(|(kid, _)| kid)
                });
            if let Some(kid) = same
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
                entry: d,
                at: idn_common::epoch::secs(),
                by: by.to_owned(),
                merged: Some(had),
            },
        );
        Ok(())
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

    /// Trashed item `t`'s file put back where it was ("NAME (2)" beside one of its name):
    /// its library path now. On an indexed share only while the library may write there
    /// (refused while its write switch is off); one no longer indexed: into the library's
    /// own folder.
    pub(crate) fn put_back(&self, t: &Trashed) -> Result<String, String> {
        let path = &t.entry.path;
        let name = file_name(path);
        let folder = path.rsplit_once('/').map_or("", |(f, _)| f);
        let from = self.trashed_at(path, &t.entry.id).join(name);
        let (base, prefix, folder) = match folder.strip_prefix('@') {
            Some(rest) => {
                let (n, f) = rest.split_once('/').unwrap_or((rest, ""));
                // (Its folder still indexed but read-only now: refused, not put into the
                // library's own folder behind the person's back. Its folder no longer
                // indexed: the library's own folder is the one place left.)
                match self.roots.get(n) {
                    Some(r) if r.write => (r.path.clone(), format!("@{n}/"), f),
                    Some(_) => {
                        return Err(index::READ_ONLY_SHARE.to_owned()
                            + ": turn it on to put the item back there");
                    }
                    None => (self.dir.clone(), String::new(), f),
                }
            }
            None => (self.dir.clone(), String::new(), folder),
        };
        let at = base.join(folder);
        std::fs::create_dir_all(&at).map_err(|x| x.to_string())?;
        let to = index::free_place(&at, name);
        move_file(&from, &to).map_err(|x| x.to_string())?;
        let _ = std::fs::remove_dir(from.parent().unwrap_or(&from));
        let rel = index::rel(&base, &to).ok_or("put back outside the library")?;
        Ok(format!("{prefix}{rel}"))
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
        let path = self.put_back(t)?;
        let mut id = new_id();
        while self.known(&id) {
            id = new_id();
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
        let from = had["into"].as_str().unwrap_or("").to_owned();
        let path = self.put_back(t)?;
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
mod tests {
    use super::*;
    use crate::META_DIR;
    use crate::index::Set;
    use crate::index::TRASH_DIR;
    use std::time::Duration;

    /// Every item's SHA-256 worked out now (not waiting for the background).
    fn hash_all(s: &LibraryServer) {
        let mut ix = s.index.lock_ok();
        for (id, path) in ix.unhashed() {
            let f = ix.full(&path).unwrap();
            let m = std::fs::metadata(&f).unwrap();
            let sha = index::sha256_of(&f, 0).unwrap();
            ix.set_sha(&id, (m.len(), index::mtime_of(&m)), sha);
        }
    }

    fn admin() -> Caller {
        Caller::local(&json!({}))
    }

    fn ask(s: &LibraryServer, who: &Caller, kind: &str, v: Value) -> Result<Value, String> {
        request(s, who, kind, &v).expect("a merging request")
    }

    /// A set put in the index as the sets' requests would.
    fn put_set(s: &LibraryServer, id: &str, items: &[&str]) {
        let mut ix = s.index.lock_ok();
        ix.sets.insert(
            id.to_owned(),
            Set {
                id: id.to_owned(),
                name: id.to_owned(),
                items: items.iter().map(|i| (*i).to_owned()).collect(),
                ..Default::default()
            },
        );
        ix.top_sets.push(id.to_owned());
    }

    fn set_items(s: &LibraryServer, id: &str) -> (Vec<String>, u64) {
        let ix = s.index.lock_ok();
        let set = &ix.sets[id];
        (set.items.clone(), set.rev)
    }

    fn ids(v: &Value) -> Vec<String> {
        strings(v)
    }

    /// Two copies of one file and one other: found as copies, the suggestion following
    /// the preferred holder, then sets; a merge refused for another file and for a copy
    /// held without confirm; merged, every step as said (alias, sets, marks, tags, data,
    /// the trash, the feed with no `removed`); kept through a reopen; restored only as
    /// one chooses, as an unmerge (its places back) and as a new item.
    #[test]
    fn copies_are_found_merged_and_restored() {
        let base = idn_common::testing::TempDir::new("lib-merge-copies");
        let dir = base.join("library");
        std::fs::create_dir_all(dir.join("Sunday")).unwrap();
        std::fs::write(dir.join("a.mp4"), b"the same bytes").unwrap();
        std::fs::write(dir.join("Sunday/b.mp4"), b"the same bytes").unwrap();
        std::fs::write(dir.join("c.mp4"), b"other bytes").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        hash_all(&s);
        let a = s.id_of("a.mp4").unwrap();
        let b = s.id_of("Sunday/b.mp4").unwrap();
        let c = s.id_of("c.mp4").unwrap();
        put_set(&s, "5e70000000000001", &[&b, &c]);
        put_set(&s, "5e70000000000002", &[&a, &b]);
        s.marks("show", "add", std::slice::from_ref(&b)).unwrap();
        s.marks("planner", "add", std::slice::from_ref(&a)).unwrap();
        s.set_info(&a, "Welcome", &["sunday".into()]).unwrap();
        s.set_info(&b, "", &["intro".into(), "Sunday".into()])
            .unwrap();
        s.index
            .lock_ok()
            .items
            .get_mut(&b)
            .unwrap()
            .data
            .insert("show-app".into(), r#"{"cue":3}"#.into());

        // Found: one group of the two copies; in most sets first, then the preferred
        // holder's.
        let d = ask(&s, &admin(), kinds::DUPLICATES, json!({})).unwrap();
        assert_eq!(d["unhashed"], 0);
        let groups = d["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 1);
        let g = &groups[0];
        assert_eq!(g["suggest"], json!(b));
        let mut found: Vec<String> = g["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_owned())
            .collect();
        found.sort();
        let mut want = vec![a.clone(), b.clone()];
        want.sort();
        assert_eq!(found, want);
        let gb = g["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == json!(b))
            .unwrap();
        assert_eq!(ids(&gb["sets"]), ["5e70000000000001", "5e70000000000002"]);
        assert_eq!(ids(&gb["holders"]), ["show"]);
        assert_eq!(gb["writable"], true);
        assert_eq!(gb["kind"], "video");
        let d = ask(
            &s,
            &admin(),
            kinds::DUPLICATES,
            json!({"prefer_holder": "planner"}),
        )
        .unwrap();
        assert_eq!(d["groups"][0]["suggest"], json!(a));
        let d = ask(&s, &admin(), kinds::DUPLICATES, json!({"kinds": ["sound"]})).unwrap();
        assert!(d["groups"].as_array().unwrap().is_empty());

        // Refused: held by another holder without confirm, another file, no item, the
        // item kept; a viewer. Nothing changed.
        let r = ask(
            &s,
            &admin(),
            kinds::MERGE,
            json!({"keep": a, "drop": [b, c, "0123456789abcdef", a], "by": "Ann"}),
        )
        .unwrap();
        assert!(ids(&r["merged"]).is_empty());
        let why: Vec<(String, String)> = r["refused"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| {
                (
                    x["id"].as_str().unwrap().to_owned(),
                    x["why"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(why.len(), 4);
        assert!(why[0].1.contains("show"), "{why:?}");
        assert!(why[1].1.contains("SHA-256"), "{why:?}");
        assert!(why[2].1.contains("no such item"), "{why:?}");
        assert!(why[3].1.contains("kept"), "{why:?}");
        let viewer = Caller {
            role: "viewer".into(),
            ..Default::default()
        };
        let r = ask(
            &s,
            &viewer,
            kinds::MERGE,
            json!({"keep": a, "drop": [b], "by": "Ann", "confirm": true}),
        )
        .unwrap();
        assert!(ids(&r["merged"]).is_empty());
        assert!(s.item(&b).unwrap().id == b && dir.join("Sunday/b.mp4").is_file());

        // Merged (its holder's own request).
        let seq = s.index.lock_ok().seq();
        let r = ask(
            &s,
            &admin(),
            kinds::MERGE,
            json!({"keep": a, "drop": [b], "by": "Ann", "holder": "show"}),
        )
        .unwrap();
        assert_eq!(ids(&r["merged"]), std::slice::from_ref(&b));
        assert!(r["refused"].as_array().unwrap().is_empty());
        // A lookup by the dropped id answers the kept item, its file too.
        let it = s.item(&b).unwrap();
        assert_eq!(it.id, a);
        assert_eq!(it.aliases, std::slice::from_ref(&b));
        assert_eq!(s.path_of(&b).unwrap(), dir.join("a.mp4"));
        // Tags added, the title kept; the data kept.
        assert_eq!(it.title, "Welcome");
        assert_eq!(it.tags, ["sunday", "intro"]);
        assert_eq!(it.data["show-app"], json!({"cue": 3}));
        // Sets: replaced, or taken out where the kept item was already; revs raised.
        assert_eq!(
            set_items(&s, "5e70000000000001"),
            (vec![a.clone(), c.clone()], 1)
        );
        assert_eq!(set_items(&s, "5e70000000000002"), (vec![a.clone()], 1));
        // Marks moved, once a holder.
        assert_eq!(s.marked("show"), std::slice::from_ref(&a));
        assert_eq!(s.marked("planner"), std::slice::from_ref(&a));
        // Its file in the trash under its id, with what it had.
        assert!(!dir.join("Sunday/b.mp4").exists());
        assert!(
            dir.join(META_DIR)
                .join(TRASH_DIR)
                .join(&b)
                .join("b.mp4")
                .is_file()
        );
        {
            let ix = s.index.lock_ok();
            let m = ix.trash[&b].merged.clone().unwrap();
            assert_eq!(m["into"], json!(a));
            assert_eq!(
                m["sets"],
                json!([["5e70000000000001", 0], ["5e70000000000002", 1]])
            );
            assert_eq!(ids(&m["holders"]), ["show"]);
        }
        // The feed: `merged` first, the sets, the kept item changed; no `removed`.
        let (ch, _, _) = s.changes(seq, Duration::ZERO);
        assert_eq!(ch[0].kind, "merged");
        assert_eq!(ch[0].id, b);
        assert_eq!(ch[0].detail, Some(json!({"into": a})));
        let sets: Vec<&index::Change> = ch.iter().filter(|c| c.kind == "set_changed").collect();
        assert_eq!(sets.len(), 2);
        assert_eq!(
            sets[0].detail,
            Some(json!({"what": "items", "rev": 1, "added": [a], "removed": [b]}))
        );
        assert_eq!(
            sets[1].detail,
            Some(json!({"what": "items", "rev": 1, "added": [], "removed": [b]}))
        );
        assert!(ch.iter().all(|c| c.kind != "removed"));
        let last = ch.last().unwrap();
        assert_eq!((last.kind, last.id.as_str()), ("changed", a.as_str()));
        // Merged already: refused.
        let r = ask(
            &s,
            &admin(),
            kinds::MERGE,
            json!({"keep": a, "drop": [b], "by": "Ann"}),
        )
        .unwrap();
        assert!(r["refused"][0]["why"].as_str().unwrap().contains("already"));
        // Looked at again and opened again: the same.
        s.rescan();
        assert_eq!(s.item(&b).unwrap().id, a);
        s.close().unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        assert_eq!(s.item(&b).unwrap().id, a);
        assert!(s.index.lock_ok().trash[&b].merged.is_some());

        // Restored: only as one chooses.
        let e = s.restore(&b).unwrap_err();
        assert!(e.contains("new") && e.contains("unmerge"), "{e}");
        assert!(s.restore_as(&b, Some("other")).is_err());
        // As an unmerge: its id, places and marks back; the kept item keeps its own.
        let seq = s.index.lock_ok().seq();
        let back = s.restore_as(&b, Some("unmerge")).unwrap();
        assert_eq!(
            (back.id.as_str(), back.path.as_str()),
            (b.as_str(), "Sunday/b.mp4")
        );
        assert!(dir.join("Sunday/b.mp4").is_file());
        assert_eq!(s.item(&b).unwrap().id, b);
        assert!(s.item(&a).unwrap().aliases.is_empty());
        assert_eq!(
            set_items(&s, "5e70000000000001").0,
            [b.clone(), a.clone(), c.clone()]
        );
        assert_eq!(set_items(&s, "5e70000000000002").0, [a.clone(), b.clone()]);
        let mut show = vec![a.clone(), b.clone()];
        show.sort();
        assert_eq!(s.marked("show"), show);
        assert_eq!(s.marked("planner"), std::slice::from_ref(&a));
        let (ch, _, _) = s.changes(seq, Duration::ZERO);
        assert_eq!(ch[0].kind, "unmerged");
        assert_eq!(ch[0].detail, Some(json!({"from": a})));
        assert_eq!((ch[1].kind, ch[1].id.as_str()), ("added", b.as_str()));
        // Merged again (held: confirmed), then back as a new item: the old id stays an
        // alias of the kept item.
        let r = ask(
            &s,
            &admin(),
            kinds::MERGE,
            json!({"keep": a, "drop": [b], "by": "Ann", "confirm": true}),
        )
        .unwrap();
        assert_eq!(ids(&r["merged"]), std::slice::from_ref(&b));
        let r = ask(&s, &admin(), kinds::RESTORE, json!({"id": b, "as": "new"})).unwrap();
        let new = r["id"].as_str().unwrap().to_owned();
        assert_ne!(new, b);
        assert_eq!(r["path"], "Sunday/b.mp4");
        assert_eq!(s.item(&new).unwrap().id, new);
        assert_eq!(s.item(&b).unwrap().id, a);
        assert!(s.index.lock_ok().trash.is_empty());
        drop(s);
    }

    /// A copy that may travel is never merged into one in the library's exports (which
    /// stays on this campus: the other campuses would lose it), and is the one suggested
    /// to keep; the other way round, it merges.
    #[test]
    fn nothing_that_may_travel_is_merged_into_an_export() {
        let base = idn_common::testing::TempDir::new("lib-merge-exports");
        let dir = base.join("library");
        std::fs::create_dir_all(dir.join("Exports/Sunday")).unwrap();
        std::fs::write(dir.join("Exports/Sunday/main.wav"), b"the same bytes").unwrap();
        std::fs::write(dir.join("main.wav"), b"the same bytes").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        hash_all(&s);
        let e = s.id_of("Exports/Sunday/main.wav").unwrap();
        let m = s.id_of("main.wav").unwrap();
        let d = ask(&s, &admin(), kinds::DUPLICATES, json!({})).unwrap();
        assert_eq!(d["groups"][0]["suggest"], json!(m));
        let r = ask(
            &s,
            &admin(),
            kinds::MERGE,
            json!({"keep": e, "drop": [m], "by": "Ann"}),
        )
        .unwrap();
        assert!(ids(&r["merged"]).is_empty());
        let why = r["refused"][0]["why"].as_str().unwrap();
        assert!(why.contains("stays on this campus"), "{why}");
        let r = ask(
            &s,
            &admin(),
            kinds::MERGE,
            json!({"keep": m, "drop": [e], "by": "Ann"}),
        )
        .unwrap();
        assert_eq!(ids(&r["merged"]), [e]);
        drop(s);
    }

    /// A merged copy's attachments: one with the same role and SHA-256 as one of the kept
    /// item's merged into that one; another moved to the kept item (and back with an
    /// unmerge).
    #[test]
    fn attachments_follow_a_merge() {
        let base = idn_common::testing::TempDir::new("lib-merge-attached");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        for (f, bytes) in [
            ("a.mp4", "video"),
            ("b.mp4", "video"),
            ("a-sub.mp3", "subtitle"),
            ("b-sub.mp3", "subtitle"),
            ("b-lyrics.mp3", "lyrics"),
        ] {
            std::fs::write(dir.join(f), bytes).unwrap();
        }
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        hash_all(&s);
        let id = |p: &str| s.id_of(p).unwrap();
        let (a, b) = (id("a.mp4"), id("b.mp4"));
        let (a_sub, b_sub, b_lyr) = (id("a-sub.mp3"), id("b-sub.mp3"), id("b-lyrics.mp3"));
        {
            let mut ix = s.index.lock_ok();
            for (x, to, role) in [
                (&a_sub, &a, "subtitle"),
                (&b_sub, &b, "subtitle"),
                (&b_lyr, &b, "lyric-timing"),
            ] {
                let mut e = ix.take(x).unwrap();
                e.attached_to = Some(to.clone());
                e.role = role.into();
                ix.put(e);
            }
        }
        let r = s
            .merge(&admin(), &a, std::slice::from_ref(&b), "Ann", None, false)
            .unwrap();
        assert_eq!(ids(&r["merged"]), std::slice::from_ref(&b));
        let mut atts: Vec<(String, String)> = s
            .item(&a)
            .unwrap()
            .attachments
            .iter()
            .map(|x| (x.id.clone(), x.role.clone()))
            .collect();
        atts.sort();
        let mut want = vec![
            (a_sub.clone(), "subtitle".to_owned()),
            (b_lyr.clone(), "lyric-timing".to_owned()),
        ];
        want.sort();
        assert_eq!(atts, want);
        // The same subtitle: merged into the kept item's.
        assert_eq!(s.item(&b_sub).unwrap().id, a_sub);
        assert!(!dir.join("b-sub.mp3").exists());
        // Unmerged: the lyrics back on it.
        s.restore_as(&b, Some("unmerge")).unwrap();
        assert_eq!(
            s.item(&b_lyr).unwrap().attached_to.as_deref(),
            Some(b.as_str())
        );
        drop(s);
    }

    /// A change sent with an older revision of the item is refused with the item as it is
    /// now; the same revision, or an overwrite, goes ahead. The same for a move and a
    /// delete, and from a program on the library's machine.
    #[test]
    fn a_change_made_against_an_older_rev_is_refused() {
        let base = idn_common::testing::TempDir::new("lib-merge-rev");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        hash_all(&s);
        let a = s.id_of("a.mp4").unwrap();
        // (Added and hashed: at least 2.)
        let rev = s.item(&a).unwrap().rev;
        assert!(rev >= 1);
        let old = Rev::seen(rev - 1);
        let e = s.set_info_rev(&a, "Title", &[], old).unwrap_err();
        let now = e
            .strip_prefix(index::CHANGED_ELSEWHERE)
            .and_then(|r| r.strip_prefix(' '))
            .unwrap_or_else(|| panic!("{e}"));
        let now: Value = serde_json::from_str(now).unwrap();
        assert_eq!(
            (now["id"].as_str(), now["rev"].as_u64()),
            (Some(a.as_str()), Some(rev))
        );
        assert_eq!(s.item(&a).unwrap().title, "a");
        // The same revision: done (and raised).
        let it = s.set_info_rev(&a, "Title", &[], Rev::seen(rev)).unwrap();
        assert_eq!(it.title, "Title");
        assert!(it.rev > rev);
        // The older one again, overwriting: done.
        let over = Rev {
            rev: Some(rev),
            overwrite: true,
        };
        assert_eq!(
            s.set_info_rev(&a, "Other", &[], over).unwrap().title,
            "Other"
        );
        // A move and a delete, from a program on the library's machine.
        let e = s
            .local(&json!({"op": "move", "id": a, "folder": "Sunday", "rev": rev}))
            .unwrap_err();
        assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
        let e = s
            .local(&json!({"op": "delete", "id": a, "by": "Ann", "rev": rev}))
            .unwrap_err();
        assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
        let e = s
            .local(&json!({"op": "set", "id": a, "title": "x", "rev": rev}))
            .unwrap_err();
        assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
        assert!(dir.join("a.mp4").is_file());
        let now = s.item(&a).unwrap().rev;
        let moved = s
            .local(&json!({"op": "move", "id": a, "folder": "Sunday", "rev": now}))
            .unwrap();
        assert_eq!(moved["path"], "Sunday/a.mp4");
        // Without a rev: the latest wins, as before.
        s.local(&json!({"op": "delete", "id": a, "by": "Ann"}))
            .unwrap();
        assert!(s.item(&a).is_none());
        drop(s);
    }

    /// A request from a program on the library's machine.
    fn op(s: &LibraryServer, v: Value) -> Result<Value, String> {
        s.local(&v)
    }

    /// The versions kept (of `of` when given), as an administrator sees them.
    fn versions(s: &LibraryServer, of: Option<&str>) -> Vec<Value> {
        s.replaced(&admin(), of)["versions"]
            .as_array()
            .unwrap()
            .clone()
    }

    /// The id of the version whose `was` has `field` `is`.
    fn version_where(s: &LibraryServer, field: &str, is: &str) -> Option<String> {
        versions(s, None)
            .iter()
            .find(|r| r["was"][field] == is)
            .map(|r| r["id"].as_str().unwrap().to_owned())
    }

    /// An overwrite of a newer revision keeps the item as it was, as a version (a title, a
    /// kind, programs' data, a move); one over the revision it saw, one refused and one
    /// that changes nothing keep none. The versions survive a close and an open. One given
    /// back puts back the title, tags, kind and data (not the place), keeps what it
    /// replaced in turn, and is refused to a viewer, over a newer revision, and once the
    /// item is in the trash.
    #[test]
    fn an_overwrite_keeps_what_it_replaced_and_it_comes_back() {
        let base = idn_common::testing::TempDir::new("lib-merge-replaced");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.mp4"), b"aaaa").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        hash_all(&s);
        let a = s.id_of("a.mp4").unwrap();
        op(
            &s,
            json!({"op": "set", "id": a, "title": "First", "tags": ["intro"]}),
        )
        .unwrap();
        op(
            &s,
            json!({"op": "item_data", "id": a, "holder": "show-app", "data": {"cue": 1}}),
        )
        .unwrap();
        let r1 = s.item(&a).unwrap().rev;
        // Over the revision it saw, or without one: nothing kept.
        op(
            &s,
            json!({"op": "set", "id": a, "title": "Second", "tags": ["intro"], "rev": r1,
                "overwrite": true}),
        )
        .unwrap();
        op(
            &s,
            json!({"op": "set", "id": a, "title": "Third", "tags": ["intro"]}),
        )
        .unwrap();
        assert!(versions(&s, None).is_empty());
        let r2 = s.item(&a).unwrap().rev;
        // Over a newer one without overwrite: refused, nothing kept.
        let e = op(&s, json!({"op": "set", "id": a, "title": "x", "rev": r1})).unwrap_err();
        assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
        assert!(versions(&s, None).is_empty());

        // Overwritten from a machine of the site: what it replaced kept, with who.
        let peer = idn_open_protocol::channel::Peer {
            fingerprint: "ab".repeat(32),
            name: "BOOTH".into(),
            kind: "app".into(),
        };
        let r = s.request(
            &peer,
            kinds::SET,
            json!({"id": a, "title": "Mine", "tags": [], "rev": r1, "overwrite": true})
                .to_string()
                .as_bytes(),
        );
        assert!(matches!(r, Some(idn_open_protocol::channel::Reply::Ok(_))));
        let v = versions(&s, Some(a.as_str()));
        assert_eq!(v.len(), 1);
        assert_eq!(
            (
                v[0]["what"].as_str(),
                v[0]["of"].as_str(),
                v[0]["by"].as_str()
            ),
            (Some("item"), Some(a.as_str()), Some("BOOTH"))
        );
        assert_eq!(v[0]["was"]["title"], "Third");
        assert_eq!(v[0]["was"]["tags"], json!(["intro"]));
        assert_eq!(v[0]["was"]["rev"], r2);

        // A kind, programs' data and a move, each over the old revision: each kept.
        let over = |mut v: Value| {
            v["rev"] = json!(r1);
            v["overwrite"] = json!(true);
            v
        };
        op(&s, over(json!({"op": "kind", "id": a, "kind": "other"}))).unwrap();
        // (The same kind again changes nothing: nothing kept.)
        op(&s, over(json!({"op": "kind", "id": a, "kind": "other"}))).unwrap();
        op(
            &s,
            over(json!({"op": "item_data", "id": a, "holder": "show-app", "data": {"cue": 2}})),
        )
        .unwrap();
        assert_eq!(versions(&s, Some(a.as_str())).len(), 3);
        // A move refused (held in use): nothing kept.
        s.marks("show", "add", std::slice::from_ref(&a)).unwrap();
        assert!(op(&s, over(json!({"op": "move", "id": a, "folder": "Sunday"}))).is_err());
        assert_eq!(versions(&s, Some(a.as_str())).len(), 3);
        s.marks("show", "remove", std::slice::from_ref(&a)).unwrap();
        let moved = op(&s, over(json!({"op": "move", "id": a, "folder": "Sunday"}))).unwrap();
        assert_eq!(moved["path"], "Sunday/a.mp4");
        assert_eq!(versions(&s, Some(a.as_str())).len(), 4);
        assert!(versions(&s, Some("0123456789abcdef")).is_empty());

        // Kept through a close and an open.
        let before = versions(&s, None);
        s.close().unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        assert_eq!(versions(&s, None), before);

        // Given back: refused to a viewer, over a newer revision, for no such version.
        let third = version_where(&s, "title", "Third").unwrap();
        let viewer = Caller {
            role: "viewer".into(),
            ..Default::default()
        };
        assert!(
            s.replaced_restore(&viewer, &third, Rev::default(), None)
                .is_err()
        );
        let e = s
            .replaced_restore(&admin(), &third, Rev::seen(r1), None)
            .unwrap_err();
        assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
        let e = s
            .replaced_restore(&admin(), "0123456789abcdef", Rev::default(), None)
            .unwrap_err();
        assert_eq!(e, NO_SUCH_VERSION);
        assert_eq!(versions(&s, None).len(), 4);
        // Its title, tags, kind and data back; not its place.
        let seq = s.index.lock_ok().seq();
        let it = op(&s, json!({"op": "replaced_restore", "id": third})).unwrap();
        assert_eq!(
            (
                it["title"].as_str(),
                it["kind"].as_str(),
                it["path"].as_str()
            ),
            (Some("Third"), Some("video"), Some("Sunday/a.mp4"))
        );
        assert_eq!(it["tags"], json!(["intro"]));
        assert_eq!(it["data"]["show-app"], json!({"cue": 1}));
        let (ch, _, _) = s.changes(seq, Duration::ZERO);
        assert!(
            ch.iter()
                .any(|c| (c.kind, c.id.as_str()) == ("changed", a.as_str()))
        );
        assert!(ch.iter().any(|c| c.kind == "data_changed"
            && c.id == a
            && c.detail == Some(json!({"holder": "show-app"}))));
        // What it replaced kept in turn; the version given back no longer kept.
        let v = versions(&s, None);
        assert_eq!(v.len(), 4);
        assert!(v.iter().all(|r| r["id"] != json!(third)));
        // That one given back too: the overwrite as it was.
        let undo = version_where(&s, "path", "Sunday/a.mp4").unwrap();
        let it = s
            .replaced_restore(&admin(), &undo, Rev::default(), None)
            .unwrap();
        assert_eq!(
            (it["title"].as_str(), it["kind"].as_str()),
            (Some("Mine"), Some("other"))
        );
        assert_eq!(it["data"]["show-app"], json!({"cue": 2}));
        // The item in the trash: refused.
        op(&s, json!({"op": "delete", "id": a, "by": "Ann"})).unwrap();
        let any = versions(&s, None)[0]["id"].as_str().unwrap().to_owned();
        let e = s
            .replaced_restore(&admin(), &any, Rev::default(), None)
            .unwrap_err();
        assert!(e.contains("trash"), "{e}");
        drop(s);
    }

    /// A fetch keeps when the item was last used, written at most hourly, without a
    /// change on the feed or a new revision; `duplicates` says it of each copy; kept
    /// through a close and an open.
    #[test]
    fn the_last_use_is_kept_to_the_hour() {
        let base = idn_common::testing::TempDir::new("lib-merge-used");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.mp4"), b"the same bytes").unwrap();
        std::fs::write(dir.join("b.mp4"), b"the same bytes").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        hash_all(&s);
        let (a, b) = (s.id_of("a.mp4").unwrap(), s.id_of("b.mp4").unwrap());
        let file = |id: &str| format!("{}{id}", crate::FILE_PREFIX);
        assert_eq!(s.item(&a).unwrap().used, 0);
        let (rev, seq) = (s.item(&a).unwrap().rev, s.index.lock_ok().seq());
        assert_eq!(s.file(&file(&a)), Some(dir.join("a.mp4")));
        let used = s.item(&a).unwrap().used;
        assert!(used > 0);
        assert_eq!(s.item(&a).unwrap().rev, rev);
        assert_eq!(s.index.lock_ok().seq(), seq);
        // Used again within the hour: not written again.
        s.index.lock_ok().items.get_mut(&a).unwrap().used = used - 1800;
        assert!(s.file(&file(&a)).is_some());
        assert_eq!(s.item(&a).unwrap().used, used - 1800);
        // Over an hour since: now.
        s.index.lock_ok().items.get_mut(&a).unwrap().used = used - 7200;
        s.note_used(&a);
        let now = s.item(&a).unwrap().used;
        assert!(now >= used);
        assert!(s.file(&file("0123456789abcdef")).is_none());
        // Each copy's last use among the copies (0: not known).
        let d = s.duplicates(None, None);
        let items = d["groups"][0]["items"].as_array().unwrap();
        let used_of =
            |id: &str| items.iter().find(|i| i["id"] == json!(id)).unwrap()["used"].clone();
        assert_eq!(used_of(&a), json!(now));
        assert_eq!(used_of(&b), json!(0));
        // Kept through a close and an open.
        s.close().unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        assert_eq!(s.item(&a).unwrap().used, now);
        drop(s);
    }

    /// An item that is a set entry's content: named in its `sets` among the copies; merged,
    /// the entry's item is the kept one and the dropped one's place in a folder of the set
    /// is the kept one's; unmerged, both come back (the entry's item and the folder).
    #[test]
    fn a_set_entrys_item_follows_a_merge_and_an_unmerge() {
        let base = idn_common::testing::TempDir::new("lib-merge-entries");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.mp4"), b"the same bytes").unwrap();
        std::fs::write(dir.join("b.mp4"), b"the same bytes").unwrap();
        let s = LibraryServer::open(&dir, "MyLibrary").unwrap();
        hash_all(&s);
        let a = s.id_of("a.mp4").unwrap();
        let b = s.id_of("b.mp4").unwrap();
        let sets = |kind: &str, v: Value| {
            crate::sets::request(&s, &admin(), kind, &v)
                .expect("a sets request")
                .unwrap()
        };
        let set = sets(kinds::SET_MAKE, json!({"name": "Service"}))["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let f = sets(kinds::SET_FOLDER_MAKE, json!({"set": set, "name": "Songs"}))["id"]
            .as_str()
            .unwrap()
            .to_owned();
        sets(
            kinds::SET_ITEMS,
            json!({"id": set, "how": "add", "ids": [b], "folder": f}),
        );
        let e = sets(
            kinds::SET_ENTRY_MAKE,
            json!({"set": set, "kind": "show", "name": "Welcome", "item": b, "folder": f}),
        )["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let other = sets(kinds::SET_MAKE, json!({"name": "Other"}))["id"]
            .as_str()
            .unwrap()
            .to_owned();
        sets(
            kinds::SET_ENTRY_MAKE,
            json!({"set": other, "kind": "show", "name": "Intro", "item": a}),
        );
        // Its sets: those it is in, and those where it is an entry's content.
        let d = ask(&s, &admin(), kinds::DUPLICATES, json!({})).unwrap();
        let sets_of = |id: &str| {
            d["groups"][0]["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["id"] == json!(id))
                .map(|i| ids(&i["sets"]))
                .unwrap()
        };
        assert_eq!(sets_of(&a), std::slice::from_ref(&other));
        assert_eq!(sets_of(&b), std::slice::from_ref(&set));

        let r = ask(
            &s,
            &admin(),
            kinds::MERGE,
            json!({"keep": a, "drop": [b], "by": "Ann"}),
        )
        .unwrap();
        assert_eq!(ids(&r["merged"]), std::slice::from_ref(&b));
        let now = sets(kinds::SETS, json!({ "id": set }));
        assert_eq!(now["entries"][0]["item"], json!(a));
        assert_eq!(now["layout"][f.as_str()], json!([a, e]));
        assert_eq!(ids(&now["items"]), std::slice::from_ref(&a));
        {
            let ix = s.index.lock_ok();
            let m = ix.trash[&b].merged.clone().unwrap();
            assert_eq!(m["sets"], json!([[set, 0, f]]));
            assert_eq!(m["entries"], json!([[set, e]]));
            assert_eq!(ix.sets[&set].entries[&e].item.as_deref(), Some(a.as_str()));
        }
        let told = |s: &LibraryServer| -> Vec<Value> {
            s.index
                .lock_ok()
                .changes(0)
                .0
                .iter()
                .filter(|c| c.kind == "set_changed" && c.id == set)
                .map(crate::server::event_json)
                .collect()
        };
        // (The entries an event says changed: `[{"id", "rev"}]`.)
        let changed = |v: &Value| -> Vec<String> {
            v["changed"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["id"].as_str().map(str::to_owned))
                .collect()
        };
        let last = told(&s).last().unwrap().clone();
        assert_eq!(
            (&last["what"], changed(&last)),
            (&json!("entries"), vec![e.clone()])
        );

        // Unmerged: its folder and its entry back.
        s.restore_as(&b, Some("unmerge")).unwrap();
        let now = sets(kinds::SETS, json!({ "id": set }));
        assert_eq!(now["entries"][0]["item"], json!(b));
        assert_eq!(now["layout"][f.as_str()], json!([b, e, a]));
        assert_eq!(ids(&now["items"]), [b.clone(), a.clone()]);
        let last = told(&s).last().unwrap().clone();
        assert_eq!(
            (&last["what"], changed(&last)),
            (&json!("entries"), vec![e.clone()])
        );
        drop(s);
    }
}
