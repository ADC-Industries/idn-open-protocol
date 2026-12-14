//! Duplicates and merging (idn-extensions.md §E.12.11): items with the same SHA-256 found,
//! one kept and the others merged into it, each dropped id an alias of the kept one for
//! ever. Requests: `duplicates`, `merge` ([`crate::kinds`]); on the feed `merged` and
//! `unmerged`. Also the revision a change to an item was made against ([`Rev`]), and a
//! merged copy put back from the trash ([`Index::restore_as`]).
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

use crate::index::{self, Entry, Index, MAX_MARKS, MAX_SET_ITEMS, MAX_TAGS, TRASH_DIR, Trashed};
use crate::server::{Caller, LibraryServer, entry_item};
use crate::{META_DIR, kinds};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::BTreeMap;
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
}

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
/// its time kept and the original removed then.
pub(crate) fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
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

impl LibraryServer {
    /// Copies of the same file: live items grouped by SHA-256 (groups of two or more),
    /// only those of `kinds` when given. `{"groups": [{"sha256", "suggest", "items":
    /// [{"id", "path", "size", "added", "holders", "sets", "writable", "kind"}]}],
    /// "unhashed"}`: `suggest` the copy to keep (a hint only), `unhashed` how many items
    /// have no SHA-256 yet (so "no copies" isn't said too early).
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
}

impl Index {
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

    /// Each item's sets (by id, in the sets' order; an alias listed as its item).
    fn sets_by_item(&self) -> BTreeMap<String, Vec<String>> {
        let mut m: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for s in self.sets.values() {
            for i in &s.items {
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
        let wanted = |e: &Entry| kinds.is_none_or(|k| k.iter().any(|x| *x == e.kind));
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
                .filter(|e| wanted(*e))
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
                        "writable": self.may_write(&e.path), "kind": e.kind})
                })
                .collect();
            groups.push(json!({"sha256": sha, "suggest": suggest, "items": items}));
        }
        let unhashed = self
            .items
            .values()
            .filter(|e| e.sha256.is_none() && wanted(*e))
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
        let into = self.dir.join(META_DIR).join(TRASH_DIR).join(drop);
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
        // Its places in sets: the kept item there instead (once).
        let in_sets: Vec<String> = self
            .sets
            .values()
            .filter(|s| s.items.iter().any(|i| i == drop))
            .map(|s| s.id.clone())
            .collect();
        let mut places = Vec::new();
        for sid in in_sets {
            let Some(s) = self.sets.get_mut(&sid) else {
                continue;
            };
            let Some(pos) = s.items.iter().position(|i| i == drop) else {
                continue;
            };
            let had_keep = s.items.iter().any(|i| i == keep);
            if !had_keep {
                s.items[pos] = keep.to_owned();
            }
            s.items.retain(|i| i != drop);
            s.rev += 1;
            let rev = s.rev;
            let added: Vec<&str> = if had_keep { vec![] } else { vec![keep] };
            places.push(json!([sid, pos]));
            self.note_with(
                "set_changed",
                &sid,
                Some(json!({"what": "items", "rev": rev, "added": added, "removed": [drop]})),
            );
        }
        // Holders' marks: on the kept item (once a holder).
        let mut holders = Vec::new();
        for (h, ids) in self.marks.iter_mut() {
            if ids.remove(drop) {
                ids.insert(keep.to_owned());
                holders.push(h.clone());
            }
        }
        // Tags added (the kept item's title stays); programs' data where it has none.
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
    /// its library path now. On an indexed share only while the library may still write
    /// there; else into the library's own folder.
    pub(crate) fn put_back(&self, t: &Trashed) -> Result<String, String> {
        let path = &t.entry.path;
        let name = file_name(path);
        let folder = path.rsplit_once('/').map_or("", |(f, _)| f);
        let from = self
            .dir
            .join(META_DIR)
            .join(TRASH_DIR)
            .join(&t.entry.id)
            .join(name);
        let (base, prefix, folder) = match folder.strip_prefix('@') {
            Some(rest) => {
                let (n, f) = rest.split_once('/').unwrap_or((rest, ""));
                match self.roots.get(n).filter(|r| r.write) {
                    Some(r) => (r.path.clone(), format!("@{n}/"), f),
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
            if s.items.contains(&id) || s.items.len() >= MAX_SET_ITEMS {
                continue;
            }
            let at = usize::try_from(pos)
                .unwrap_or(usize::MAX)
                .min(s.items.len());
            s.items.insert(at, id.clone());
            s.rev += 1;
            let rev = s.rev;
            self.note_with(
                "set_changed",
                sid,
                Some(json!({"what": "items", "rev": rev, "added": [id], "removed": []})),
            );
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
    /// "writable", "kind"}]}], "unhashed"}`; only items of `only_kinds` when not empty.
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
    use crate::index::Set;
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
        put_set(&s, "set1", &[&b, &c]);
        put_set(&s, "set2", &[&a, &b]);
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
        assert_eq!(ids(&gb["sets"]), ["set1", "set2"]);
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
        assert_eq!(ids(&r["merged"]), [b.clone()]);
        assert!(r["refused"].as_array().unwrap().is_empty());
        // A lookup by the dropped id answers the kept item, its file too.
        let it = s.item(&b).unwrap();
        assert_eq!(it.id, a);
        assert_eq!(it.aliases, [b.clone()]);
        assert_eq!(s.path_of(&b).unwrap(), dir.join("a.mp4"));
        // Tags added, the title kept; the data kept.
        assert_eq!(it.title, "Welcome");
        assert_eq!(it.tags, ["sunday", "intro"]);
        assert_eq!(it.data["show-app"], json!({"cue": 3}));
        // Sets: replaced, or taken out where the kept item was already; revs raised.
        assert_eq!(set_items(&s, "set1"), (vec![a.clone(), c.clone()], 1));
        assert_eq!(set_items(&s, "set2"), (vec![a.clone()], 1));
        // Marks moved, once a holder.
        assert_eq!(s.marked("show"), [a.clone()]);
        assert_eq!(s.marked("planner"), [a.clone()]);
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
            assert_eq!(m["sets"], json!([["set1", 0], ["set2", 1]]));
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
        assert_eq!(set_items(&s, "set1").0, [b.clone(), a.clone(), c.clone()]);
        assert_eq!(set_items(&s, "set2").0, [a.clone(), b.clone()]);
        let mut show = vec![a.clone(), b.clone()];
        show.sort();
        assert_eq!(s.marked("show"), show);
        assert_eq!(s.marked("planner"), [a.clone()]);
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
        assert_eq!(ids(&r["merged"]), [b.clone()]);
        let r = ask(&s, &admin(), kinds::RESTORE, json!({"id": b, "as": "new"})).unwrap();
        let new = r["id"].as_str().unwrap().to_owned();
        assert_ne!(new, b);
        assert_eq!(r["path"], "Sunday/b.mp4");
        assert_eq!(s.item(&new).unwrap().id, new);
        assert_eq!(s.item(&b).unwrap().id, a);
        assert!(s.index.lock_ok().trash.is_empty());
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
        assert_eq!(ids(&r["merged"]), [b.clone()]);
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
}
