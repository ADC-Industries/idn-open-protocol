//! Sets (idn-extensions.md §E.12.11): named, ordered lists of items in a tree (one parent
//! each), kept in the library's index ([`crate::index::Set`]). No file is copied or moved
//! by being in a set; an item may be in any number. Requests: `sets`, `set_make`,
//! `set_change`, `set_items`, `set_delete`, and for what a set holds beside media items
//! `set_entries`, `set_entry_make`, `set_entry_change`, `set_entry_delete`,
//! `set_folder_make`, `set_folder_change`, `set_folder_delete`, `set_layout`
//! ([`crate::kinds`]); changes on the feed as `set_changed`.
//!
//! Entries and folders (idn-extensions.md §E.12.11.6): a set also holds a program's own
//! entries ([`SetEntry`]: a presentation, a playlist; its content an item of the library)
//! and folders of its own ([`SetFolder`]), all in its `layout`: one ordered list per
//! folder and one for its top, which every entry, folder and media item is in once. Its
//! `items` stay the media items, in layout order ([`Set::settle`] keeps all of that true
//! after every change).
//!
//! A set is answered with its items as they are now: each id through its aliases (the item
//! it was merged into), once; items in the trash and items attached to another left out
//! (kept in the set, so a restored item is back in its sets).
//!
//! Who may do what: a top-level set's `rights` (`see`, `edit`: roles or user names) hold
//! for it and every set under it; without rights everyone sees it and everyone but a
//! `viewer` changes it. An administrator always may. A set the caller may not see answers
//! as "no such set". A set with an owner holder is changed only by a request giving that
//! holder, or by an administrator.
//!
//! Every change raises the set's `rev` and is told on the feed as `set_changed` with
//! `{"what", "rev", …}`: `what` one of `made`, `renamed`, `moved`, `items`, `order`,
//! `rights`, `holder`, `restored`, `deleted`, `entries` (`added`, `removed`, `changed`,
//! and `conflicts` when some are), `layout` (and `replaced` when it replaced a newer
//! layout than its maker saw). A set whose child sets changed (one made,
//! moved in or out, reordered, deleted) is told as `order` with its `children`; a set
//! whose items only changed order as `order` with the items' `order`; `items` carries the
//! ids `added` and `removed`; `restored`: given back what a version had
//! ([`crate::merge`]). A change carrying an older `rev` is refused as changed elsewhere
//! (with the set as it is now), unless sent with `"overwrite": true`: the set as it was is
//! kept as a version then.

use crate::index::{
    self, Index, MAX_SET_DEPTH, MAX_SET_ENTRY_KIND, MAX_SET_ENTRY_NAME, MAX_SET_FOLDER_DEPTH,
    MAX_SET_FOLDERS, MAX_SET_ITEMS, MAX_SETS, Replaced, Rights, Set, SetEntry, SetFolder,
};
use crate::merge::Rev;
use crate::server::{Caller, LibraryServer};
use crate::{Library, kinds};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;

/// A set's name: at most this many characters (after trimming).
pub const MAX_SET_NAME: usize = 200;
/// At most this many names in a set's `see` or `edit` list…
pub const MAX_RIGHTS_NAMES: usize = 256;
/// …each at most this many characters.
pub const MAX_RIGHTS_NAME: usize = 128;

/// The answer for a set that isn't there, or that the caller may not see.
const NO_SUCH_SET: &str = "no such set";
/// The refusal for rights on a set under another.
const RIGHTS_TOP: &str = "rights: only on a top-level set (the sets under it follow it)";

/// One of the sets' requests, `None` when `kind` isn't one.
pub(crate) fn request(
    lib: &LibraryServer,
    who: &Caller,
    kind: &str,
    v: &Value,
) -> Option<Result<Value, String>> {
    if !matches!(
        kind,
        kinds::SETS
            | kinds::SET_MAKE
            | kinds::SET_CHANGE
            | kinds::SET_ITEMS
            | kinds::SET_DELETE
            | kinds::SET_ENTRIES
            | kinds::SET_ENTRY_MAKE
            | kinds::SET_ENTRY_CHANGE
            | kinds::SET_ENTRY_DELETE
            | kinds::SET_FOLDER_MAKE
            | kinds::SET_FOLDER_CHANGE
            | kinds::SET_FOLDER_DELETE
            | kinds::SET_LAYOUT
    ) {
        return None;
    }
    let mut ix = lib.index.lock_ok();
    let r = match kind {
        kinds::SETS => return Some(ix.sets_answer(who, v)),
        kinds::SET_ENTRIES => return Some(ix.set_entries_answer(who, v)),
        kinds::SET_MAKE => ix.set_make(who, v),
        kinds::SET_ENTRY_MAKE => ix.set_entry_make(who, v),
        kinds::SET_ENTRY_CHANGE => {
            // (As for a set: an overwrite keeps the set as it was.)
            let kept = ix.keep_entry_overwritten(v, &who.label());
            let r = ix.set_entry_change(who, v);
            ix.settle_kept(kept);
            r
        }
        kinds::SET_ENTRY_DELETE => ix.set_entry_delete(who, v),
        kinds::SET_FOLDER_MAKE => ix.set_folder_make(who, v),
        kinds::SET_FOLDER_CHANGE => ix.set_folder_change(who, v),
        kinds::SET_FOLDER_DELETE => ix.set_folder_delete(who, v),
        kinds::SET_LAYOUT => ix.set_layout(who, v),
        kinds::SET_CHANGE | kinds::SET_ITEMS => {
            // (An overwrite keeps the set as it was: a version, let go of again when
            // nothing changed.)
            let kept = ix.keep_set_overwritten(v, &who.label());
            let r = if kind == kinds::SET_CHANGE {
                ix.set_change(who, v)
            } else {
                ix.set_items(who, v)
            };
            ix.settle_kept(kept);
            r
        }
        _ => ix.set_delete(who, v),
    };
    if r.is_ok() {
        lib.saved(&ix);
    }
    Some(r)
}

/// The callers' roles ([`Caller::role`]): in a set's rights such a name is always the
/// role, never a user of that name.
const ROLES: [&str; 3] = ["admin", "operator", "viewer"];

/// Whether `who` is named in `list`, by role or user name.
fn listed(list: &[String], who: &Caller) -> bool {
    list.iter().any(|n| {
        if ROLES.contains(&n.as_str()) {
            *n == who.role
        } else {
            !who.user.is_empty() && *n == who.user
        }
    })
}

/// Whether request `v` has field `k` (`null` included).
fn has(v: &Value, k: &str) -> bool {
    v.as_object().is_some_and(|o| o.contains_key(k))
}

/// A new set id, not taken.
fn new_set_id(ix: &Index) -> String {
    loop {
        let id = idn_common::hex::hex(&idn_open_protocol::random::secure_random::<8>());
        if !ix.sets.contains_key(&id) {
            return id;
        }
    }
}

/// The set's name request `v` gives, trimmed: 1 to [`MAX_SET_NAME`] characters.
fn name_of(v: &Value) -> Result<String, String> {
    let n = v["name"].as_str().unwrap_or("").trim();
    let len = n.chars().count();
    if len == 0 || len > MAX_SET_NAME {
        return Err(format!("name: 1 to {MAX_SET_NAME} characters"));
    }
    Ok(n.to_owned())
}

/// The holder named by field `k` of request `v` (`null` or "": none).
fn holder_of(v: &Value, k: &str) -> Result<Option<String>, String> {
    match &v[k] {
        Value::Null => Ok(None),
        Value::String(h) => {
            let h = h.trim();
            if h.is_empty() {
                Ok(None)
            } else if h.len() > index::MAX_HOLDER_NAME {
                Err(format!(
                    "{k}: a name of up to {} characters",
                    index::MAX_HOLDER_NAME
                ))
            } else {
                Ok(Some(h.to_owned()))
            }
        }
        _ => Err(format!("{k}: a holder's name")),
    }
}

/// The parent set request `v` names (`null` or "": the top level).
fn parent_of(v: &Value) -> Result<Option<String>, String> {
    match &v["parent"] {
        Value::Null => Ok(None),
        Value::String(p) if p.is_empty() => Ok(None),
        Value::String(p) => Ok(Some(p.clone())),
        _ => Err("parent: a set's id, or null for the top level".into()),
    }
}

/// The rights request `v` gives (`null`: none). Someone other than an administrator must
/// name themselves in `edit` (their role or user name), or they would lock themselves out.
fn rights_of(v: &Value, who: &Caller) -> Result<Option<Rights>, String> {
    let r = &v["rights"];
    if r.is_null() {
        return Ok(None);
    }
    if !r.is_object() {
        return Err("rights: {\"see\": [..], \"edit\": [..]} with roles or user names".into());
    }
    let names = |k: &str| -> Result<Vec<String>, String> {
        let x = &r[k];
        if x.is_null() {
            return Ok(Vec::new());
        }
        let a = x
            .as_array()
            .ok_or_else(|| format!("rights.{k}: a list of roles or user names"))?;
        let mut out: Vec<String> = Vec::new();
        for n in a {
            let n = n
                .as_str()
                .map(str::trim)
                .filter(|n| !n.is_empty() && n.chars().count() <= MAX_RIGHTS_NAME)
                .ok_or_else(|| format!("rights.{k}: names of 1 to {MAX_RIGHTS_NAME} characters"))?;
            if !out.iter().any(|o| o == n) {
                out.push(n.to_owned());
            }
        }
        if out.len() > MAX_RIGHTS_NAMES {
            return Err(format!("rights.{k}: at most {MAX_RIGHTS_NAMES} names"));
        }
        Ok(out)
    };
    let rights = Rights {
        see: names("see")?,
        edit: names("edit")?,
    };
    if !who.admin() && !listed(&rights.edit, who) {
        return Err(
            "rights: name yourself (your role or user name) in edit, or you could no longer change it"
                .into(),
        );
    }
    Ok(Some(rights))
}

/// Set `s` may be changed by `who` as request `v` says: not owned, an administrator, or
/// the request gives its owner holder.
fn owner_ok(s: &Set, who: &Caller, v: &Value) -> Result<(), String> {
    match &s.holder {
        Some(h) if !who.admin() && v["holder"].as_str().map(str::trim) != Some(h.as_str()) => {
            Err(format!(
                "set {:?} is owned by {h}: only a request giving that holder, or an administrator, changes it",
                s.name
            ))
        }
        _ => Ok(()),
    }
}

/// Where in `list` to put what is asked for at place `at` of the list as the caller sees
/// it (only the entries `shown`): before the entry shown at that place, else at the end.
fn place(list: &[String], at: Option<u64>, shown: impl Fn(&str) -> bool) -> usize {
    let Some(at) = at else {
        return list.len();
    };
    list.iter()
        .enumerate()
        .filter(|(_, x)| shown(x))
        .nth(usize::try_from(at).unwrap_or(usize::MAX))
        .map_or(list.len(), |(i, _)| i)
}

/// `now` (a whole new list of items given) with the ids of `was` not shown (in the trash,
/// attached) and not in `now` kept, each after the shown id it followed.
fn keep_hidden(was: &[String], now: Vec<String>, shown: impl Fn(&str) -> bool) -> Vec<String> {
    let in_now: HashSet<&String> = now.iter().collect();
    let mut after: HashMap<Option<&String>, Vec<String>> = HashMap::new();
    let mut prev: Option<&String> = None;
    for x in was {
        if in_now.contains(x) {
            if shown(x) {
                prev = Some(x);
            }
        } else if !shown(x) {
            after.entry(prev).or_default().push(x.clone());
        }
    }
    if after.is_empty() {
        return now;
    }
    let mut out = after.remove(&None).unwrap_or_default();
    for n in &now {
        out.push(n.clone());
        if let Some(h) = after.remove(&Some(n)) {
            out.extend(h);
        }
    }
    // (Hidden ids after a shown one no longer listed: at the end.)
    let mut left: Vec<String> = after.into_values().flatten().collect();
    left.sort();
    out.extend(left);
    out
}

/// The refusal for a set that would hold too much.
fn too_many_in_set() -> String {
    format!("at most {MAX_SET_ITEMS} items and entries in a set")
}

/// The kinds request `v` asks for (`"kinds": [..]`; `None`: all).
fn kinds_asked(v: &Value) -> Option<Vec<String>> {
    v["kinds"].as_array().map(|a| {
        a.iter()
            .filter_map(|k| k.as_str().map(str::to_owned))
            .collect()
    })
}

/// The entry's kind request `v` gives: 1 to [`MAX_SET_ENTRY_KIND`] of `a-z`, `0-9` and
/// `-`.
fn entry_kind_of(v: &Value) -> Result<String, String> {
    let k = v["kind"].as_str().unwrap_or("");
    let ok = !k.is_empty()
        && k.len() <= MAX_SET_ENTRY_KIND
        && k.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(k.to_owned())
    } else {
        Err(format!(
            "kind: 1 to {MAX_SET_ENTRY_KIND} of a-z, 0-9 and - (\"presentation\")"
        ))
    }
}

/// The entry's or folder's name request `v` gives, trimmed: 1 to [`MAX_SET_ENTRY_NAME`]
/// characters.
fn part_name_of(v: &Value) -> Result<String, String> {
    let n = v["name"].as_str().unwrap_or("").trim();
    let len = n.chars().count();
    if len == 0 || len > MAX_SET_ENTRY_NAME {
        return Err(format!("name: 1 to {MAX_SET_ENTRY_NAME} characters"));
    }
    Ok(n.to_owned())
}

/// The entry's data request `v` gives (`null` or none: none), held to the limits of
/// programs' data on an item.
fn entry_data_of(v: &Value) -> Result<Option<Value>, String> {
    match v.get("data") {
        None | Some(Value::Null) => Ok(None),
        Some(d) => {
            crate::filekinds::data_check(d)?;
            Ok(Some(d.clone()))
        }
    }
}

/// The folder of set `s` that field `k` of request `v` names ("" or `null`: the set's
/// top, "").
fn folder_in(s: &Set, v: &Value, k: &str) -> Result<String, String> {
    match &v[k] {
        Value::Null => Ok(String::new()),
        Value::String(f) if f.is_empty() || s.folders.contains_key(f) => Ok(f.clone()),
        Value::String(f) => Err(format!("{k}: no such folder in the set ({f})")),
        _ => Err(format!("{k}: a folder's id, or \"\" for the set's top")),
    }
}

/// A new id for an entry or a folder of set `s`, not one of its own ids.
fn new_part_id(s: &Set) -> String {
    loop {
        let id = index::new_id();
        if id != s.id
            && !s.entries.contains_key(&id)
            && !s.folders.contains_key(&id)
            && !s.items.contains(&id)
        {
            return id;
        }
    }
}

/// Who changes a set's layout with request `v`: `{"holder"?, "user"?}` (`None`: neither
/// known).
fn layout_by(who: &Caller, v: &Value) -> Option<Value> {
    let mut b = serde_json::Map::new();
    if let Some(h) = v["holder"]
        .as_str()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        b.insert("holder".into(), json!(h));
    }
    if !who.user.is_empty() {
        b.insert("user".into(), json!(who.user));
    }
    (!b.is_empty()).then_some(Value::Object(b))
}

/// Set `s`'s layout changed now by `who` with request `v`: its `layout_at` (always later
/// than the one before) and `layout_by`.
fn stamp_layout(s: &mut Set, who: &Caller, v: &Value) {
    s.layout_at = idn_common::epoch::millis().max(s.layout_at + 1);
    s.layout_by = layout_by(who, v);
}

/// Set `s`'s entries, folders and media items in layout order, each folder followed by
/// what it holds.
fn set_walk(s: &Set) -> Vec<&str> {
    fn walk<'a>(s: &'a Set, key: &str, seen: &mut HashSet<&'a str>, out: &mut Vec<&'a str>) {
        for id in s.layout.get(key).into_iter().flatten() {
            out.push(id);
            if s.folders.contains_key(id) && seen.insert(id) {
                walk(s, id, seen, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(s, "", &mut HashSet::new(), &mut out);
    out
}

/// Entries of set `s` whose `conflict_of` is one of `ids`: their pairing ended (a
/// change, their `rev` raised). Their ids.
fn end_conflicts(s: &mut Set, ids: &BTreeSet<String>) -> Vec<String> {
    let mut ended = Vec::new();
    for e in s.entries.values_mut() {
        if e.conflict_of.as_ref().is_some_and(|c| ids.contains(c)) {
            e.conflict_of = None;
            e.rev += 1;
            ended.push(e.id.clone());
        }
    }
    ended
}

impl Index {
    /// Set `id`'s top-level set (itself when at the top).
    fn set_top<'a>(&'a self, id: &'a str) -> &'a str {
        let mut at = id;
        for _ in 0..=self.sets.len() {
            match self.sets.get(at).and_then(|s| s.parent.as_deref()) {
                Some(p) if self.sets.contains_key(p) => at = p,
                _ => break,
            }
        }
        at
    }

    /// The rights that hold for set `id`: its top-level set's.
    fn set_rights(&self, id: &str) -> Option<&Rights> {
        self.sets.get(self.set_top(id))?.rights.as_ref()
    }

    /// Whether `who` may see set `id`.
    pub(crate) fn may_see_set(&self, who: &Caller, id: &str) -> bool {
        who.admin()
            || match self.set_rights(id) {
                None => true,
                Some(r) => listed(&r.see, who) || listed(&r.edit, who),
            }
    }

    /// Whether `who` may change set `id` (its owner aside).
    pub(crate) fn may_edit_set(&self, who: &Caller, id: &str) -> bool {
        who.admin()
            || match self.set_rights(id) {
                None => who.role != "viewer",
                Some(r) => listed(&r.edit, who),
            }
    }

    /// How deep set `id` is (a top-level set: 1).
    pub(crate) fn set_depth(&self, id: &str) -> usize {
        let (mut n, mut at) = (1, id);
        for _ in 0..=self.sets.len() {
            match self.sets.get(at).and_then(|s| s.parent.as_deref()) {
                Some(p) if self.sets.contains_key(p) => {
                    n += 1;
                    at = p;
                }
                _ => break,
            }
        }
        n
    }

    /// Set `id` and every set under it, parents before children, each with its level in
    /// the branch (`id`: 1).
    fn set_branch_levels(&self, id: &str) -> Vec<(String, usize)> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut todo = vec![(id.to_owned(), 1)];
        while let Some((s, level)) = todo.pop() {
            if !seen.insert(s.clone()) {
                continue;
            }
            if let Some(set) = self.sets.get(&s) {
                for c in set.children.iter().rev() {
                    todo.push((c.clone(), level + 1));
                }
            }
            out.push((s, level));
        }
        out
    }

    /// Set `id` and every set under it, parents before children.
    fn set_branch(&self, id: &str) -> Vec<String> {
        self.set_branch_levels(id)
            .into_iter()
            .map(|(s, _)| s)
            .collect()
    }

    /// How many levels the branch from set `id` holds (it alone: 1).
    fn set_height(&self, id: &str) -> usize {
        self.set_branch_levels(id)
            .iter()
            .map(|(_, l)| *l)
            .max()
            .unwrap_or(1)
    }

    /// Whether item `id` is listed in sets now: a live item not attached to another.
    fn set_shows(&self, id: &str) -> bool {
        self.items.get(id).is_some_and(|e| e.attached_to.is_none())
    }

    /// A set's items as answered now: each through its aliases, once, only items listed
    /// in sets now ([`set_shows`](Self::set_shows)).
    fn set_items_now(&self, items: &[String]) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for i in items {
            let id = self.resolve(i);
            if self.set_shows(id) && seen.insert(id.to_owned()) {
                out.push(id.to_owned());
            }
        }
        out
    }

    /// A set's items as kept: each through its aliases, once; ids that are no longer an
    /// item here or in the trash dropped.
    fn set_items_kept(&self, items: &[String]) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for i in items {
            let id = self.resolve(i);
            if (self.items.contains_key(id) || self.trash.contains_key(id))
                && seen.insert(id.to_owned())
            {
                out.push(id.to_owned());
            }
        }
        out
    }

    /// Set `s` as answered: its items as they are now; its entries and folders in layout
    /// order, each entry's item through its aliases (`"missing": true` when that item is
    /// in the trash or gone); its layout with its media items as they are now.
    pub(crate) fn set_json(&self, s: &Set) -> Value {
        let mut v = s.to_json();
        v["items"] = json!(self.set_items_now(&s.items));
        let walk = set_walk(s);
        v["entries"] = json!(
            walk.iter()
                .filter_map(|x| s.entries.get(*x))
                .map(|e| self.entry_json(e))
                .collect::<Vec<_>>()
        );
        v["folders"] = json!(
            walk.iter()
                .filter_map(|x| s.folders.get(*x))
                .map(SetFolder::to_json)
                .collect::<Vec<_>>()
        );
        v["layout"] = self.layout_now(s);
        v
    }

    /// Entry `e` as answered: its item through its aliases, `"missing": true` when that
    /// item isn't in the library now (in the trash, or gone).
    pub(crate) fn entry_json(&self, e: &SetEntry) -> Value {
        let mut v = e.to_json();
        if let Some(i) = &e.item {
            let now = self.resolve(i);
            v["item"] = json!(now);
            if !self.items.contains_key(now) {
                v["missing"] = json!(true);
            }
        }
        v
    }

    /// Set `s`'s layout as answered: entries and folders as they are, media items as
    /// [`set_items_now`](Self::set_items_now) answers them.
    fn layout_now(&self, s: &Set) -> Value {
        let mut seen = HashSet::new();
        let lists: serde_json::Map<String, Value> = s
            .layout
            .iter()
            .map(|(k, l)| {
                let ids: Vec<&str> = l
                    .iter()
                    .filter_map(|x| {
                        if s.entries.contains_key(x) || s.folders.contains_key(x) {
                            return Some(x.as_str());
                        }
                        let r = self.resolve(x);
                        (self.set_shows(r) && seen.insert(r.to_owned())).then_some(r)
                    })
                    .collect();
                (k.clone(), json!(ids))
            })
            .collect();
        Value::Object(lists)
    }

    /// Whether `x`, an id in set `s`'s layout, is answered: an entry, a folder, or a media
    /// item listed in sets now.
    fn layout_shows(&self, s: &Set, x: &str) -> bool {
        s.entries.contains_key(x) || s.folders.contains_key(x) || self.set_shows(self.resolve(x))
    }

    /// Set `s` as answered, with only the entries of `kinds` when given (and
    /// `"entries_all"`, how many it has).
    fn set_json_of(&self, s: &Set, kinds: Option<&[String]>) -> Value {
        let mut v = self.set_json(s);
        if let Some(k) = kinds {
            if let Some(a) = v["entries"].as_array_mut() {
                a.retain(|e| e["kind"].as_str().is_some_and(|x| k.iter().any(|w| w == x)));
            }
            v["entries_all"] = json!(s.entries.len());
        }
        v
    }

    /// `sets {}`: every set `who` may see, parents before children, and the top-level
    /// ones in order; `sets {"id"}`: that set. `"kinds"`: only entries of those kinds.
    fn sets_answer(&self, who: &Caller, v: &Value) -> Result<Value, String> {
        let kinds = kinds_asked(v);
        let kinds = kinds.as_deref();
        if let Some(id) = v["id"].as_str() {
            return self
                .sets
                .get(id)
                .filter(|_| self.may_see_set(who, id))
                .map(|s| self.set_json_of(s, kinds))
                .ok_or_else(|| NO_SUCH_SET.to_owned());
        }
        let mut seen = HashSet::new();
        let mut order = Vec::new();
        // (The tree from its top in order, then any set not reached from there.)
        let roots: Vec<String> = self
            .top_sets
            .iter()
            .cloned()
            .chain(self.sets.keys().map(|k| self.set_top(k).to_owned()))
            .collect();
        for r in roots {
            for s in self.set_branch(&r) {
                if self.sets.contains_key(&s) && seen.insert(s.clone()) {
                    order.push(s);
                }
            }
        }
        let sets: Vec<Value> = order
            .iter()
            .filter(|s| self.may_see_set(who, s))
            .filter_map(|s| self.sets.get(s))
            .map(|s| self.set_json_of(s, kinds))
            .collect();
        let top: Vec<&String> = self
            .top_sets
            .iter()
            .filter(|s| self.sets.contains_key(*s) && self.may_see_set(who, s))
            .collect();
        Ok(json!({"sets": sets, "top": top}))
    }

    /// Set `id`, which `who` changes with request `v`: refused when not there or not seen
    /// ("no such set"), not theirs to change, owned by another holder, or changed since
    /// the `rev` the request gives.
    fn set_to_change(&self, who: &Caller, v: &Value, id: &str) -> Result<&Set, String> {
        let s = self.set_to_edit(who, v, id)?;
        if !index::rev_ok(v, s.rev) {
            return Err(index::changed_elsewhere(&self.set_json(s)));
        }
        Ok(s)
    }

    /// Set `id`, which `who` changes with request `v` (its `rev` not looked at): refused
    /// when not there or not seen ("no such set"), not theirs to change, or owned by
    /// another holder.
    fn set_to_edit(&self, who: &Caller, v: &Value, id: &str) -> Result<&Set, String> {
        let s = self
            .sets
            .get(id)
            .filter(|_| self.may_see_set(who, id))
            .ok_or(NO_SUCH_SET)?;
        if !self.may_edit_set(who, id) {
            return Err(format!("not allowed to change set {:?}", s.name));
        }
        owner_ok(s, who, v)?;
        Ok(s)
    }

    /// Whether `who` may put a set into (or take one out of) set `id` with request `v`.
    fn set_to_hold(&self, who: &Caller, v: &Value, id: &str) -> Result<(), String> {
        let s = self
            .sets
            .get(id)
            .filter(|_| self.may_see_set(who, id))
            .ok_or_else(|| format!("{NO_SUCH_SET} (parent {id})"))?;
        if !self.may_edit_set(who, id) {
            return Err(format!("not allowed to change set {:?}", s.name));
        }
        owner_ok(s, who, v)
    }

    /// The list of sets under `parent` (`None`: the top-level ones).
    fn set_siblings(&mut self, parent: Option<&str>) -> Option<&mut Vec<String>> {
        match parent {
            None => Some(&mut self.top_sets),
            Some(p) => self.sets.get_mut(p).map(|s| &mut s.children),
        }
    }

    /// Where among the sets under `parent` place `at` (as `who` sees them) is.
    fn set_place(&self, who: &Caller, parent: Option<&str>, at: Option<u64>) -> usize {
        match parent {
            None => place(&self.top_sets, at, |x| self.may_see_set(who, x)),
            Some(p) => self
                .sets
                .get(p)
                .map_or(0, |s| place(&s.children, at, |_| true)),
        }
    }

    /// Set `id`'s `rev` raised by one: the new one (0: no such set).
    fn set_raise(&mut self, id: &str) -> u64 {
        self.sets.get_mut(id).map_or(0, |s| {
            s.rev += 1;
            s.rev
        })
    }

    /// Tells set `id`'s change `what` (at revision `rev`) on the feed, with `more`'s
    /// fields.
    fn set_tell(&mut self, id: &str, rev: u64, what: &str, more: Value) {
        let mut d = json!({"what": what, "rev": rev});
        if let Value::Object(m) = more {
            for (k, x) in m {
                d[k.as_str()] = x;
            }
        }
        self.note_with("set_changed", id, Some(d));
    }

    /// Set `id`'s child sets changed: its `rev` raised, told as `order`.
    fn set_children_changed(&mut self, id: &str) {
        let rev = self.set_raise(id);
        if rev == 0 {
            return;
        }
        let children = self.sets[id].children.clone();
        self.set_tell(id, rev, "order", json!({ "children": children }));
    }

    /// `set_make {name, parent?, holder?, rights?, at?}` → the set.
    fn set_make(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let name = name_of(v)?;
        if self.sets.len() >= MAX_SETS {
            return Err(format!("at most {MAX_SETS} sets"));
        }
        let parent = parent_of(v)?;
        let holder = holder_of(v, "holder")?;
        match &parent {
            Some(p) => {
                self.set_to_hold(who, v, p)?;
                if self.set_depth(p) + 1 > MAX_SET_DEPTH {
                    return Err(format!("sets at most {MAX_SET_DEPTH} levels deep"));
                }
            }
            None if who.role == "viewer" => {
                return Err("a viewer may not make sets".into());
            }
            None => {}
        }
        let rights = if v["rights"].is_null() {
            None
        } else if parent.is_some() {
            return Err(RIGHTS_TOP.into());
        } else {
            rights_of(v, who)?
        };
        let id = new_set_id(self);
        let at = self.set_place(who, parent.as_deref(), v["at"].as_u64());
        let mut made = Set {
            id: id.clone(),
            name,
            parent: parent.clone(),
            holder,
            rights,
            rev: 1,
            ..Default::default()
        };
        made.settle();
        self.sets.insert(id.clone(), made);
        if let Some(list) = self.set_siblings(parent.as_deref()) {
            let n = list.len();
            list.insert(at.min(n), id.clone());
        }
        self.set_tell(&id, 1, "made", json!({ "parent": parent }));
        if let Some(p) = &parent {
            self.set_children_changed(p);
        }
        Ok(self.set_json(&self.sets[&id]))
    }

    /// `set_change {id, holder?, rev?, name?, parent?, at?, rights?, new_holder?}` → the
    /// set. Everything asked is checked before anything changes; one request raises the
    /// set's `rev` once, each kind of change told on its own.
    fn set_change(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let id = v["id"].as_str().unwrap_or("").to_owned();
        let s = self.set_to_change(who, v, &id)?.clone();
        let name = if v["name"].is_null() {
            None
        } else {
            Some(name_of(v)?).filter(|n| *n != s.name)
        };
        // A move: to another parent (`Some(None)`: the top level).
        let parent: Option<Option<String>> = if has(v, "parent") {
            Some(parent_of(v)?).filter(|p| *p != s.parent)
        } else {
            None
        };
        let at = v["at"].as_u64();
        if let Some(to) = &parent {
            // (Taken out of its parent: that set changes too.)
            if let Some(old) = &s.parent
                && let Some(o) = self.sets.get(old)
            {
                owner_ok(o, who, v)?;
            }
            match to {
                Some(p) => {
                    self.set_to_hold(who, v, p)?;
                    if self.set_branch(&id).iter().any(|b| b == p) {
                        return Err("a set can't go inside itself or its own sets".into());
                    }
                    if self.set_depth(p) + self.set_height(&id) > MAX_SET_DEPTH {
                        return Err(format!("sets at most {MAX_SET_DEPTH} levels deep"));
                    }
                }
                None if who.role == "viewer" && !who.admin() => {
                    return Err("a viewer may not make top-level sets".into());
                }
                None => {}
            }
        }
        let parent_then: Option<&str> = match &parent {
            Some(to) => to.as_deref(),
            None => s.parent.as_deref(),
        };
        let rights: Option<Option<Rights>> = if has(v, "rights") {
            if parent_then.is_some() {
                return Err(RIGHTS_TOP.into());
            }
            Some(rights_of(v, who)?)
        } else if parent.is_some() {
            // Moved to the top level it keeps who could see and change it where it was;
            // under another set it follows that set's.
            match parent_then {
                None => Some(self.set_rights(&id).cloned()),
                Some(_) => Some(None),
            }
        } else {
            None
        };
        let rights = rights.filter(|r| *r != s.rights);
        let new_holder = if has(v, "new_holder") {
            Some(holder_of(v, "new_holder")?).filter(|h| *h != s.holder)
        } else {
            None
        };

        let mut told: Vec<(&str, Value)> = Vec::new();
        let mut parents_changed: Vec<String> = Vec::new();
        if let Some(n) = name {
            if let Some(x) = self.sets.get_mut(&id) {
                x.name = n;
            }
            told.push(("renamed", json!({})));
        }
        if let Some(h) = new_holder {
            if let Some(x) = self.sets.get_mut(&id) {
                x.holder = h.clone();
            }
            told.push(("holder", json!({ "holder": h })));
        }
        if parent.is_some() || at.is_some() {
            let old = s.parent.clone();
            let new = parent.clone().unwrap_or_else(|| old.clone());
            let before = self
                .set_siblings(new.as_deref())
                .cloned()
                .unwrap_or_default();
            if let Some(list) = self.set_siblings(old.as_deref()) {
                list.retain(|x| *x != id);
            }
            let pos = self.set_place(who, new.as_deref(), at);
            if let Some(list) = self.set_siblings(new.as_deref()) {
                let n = list.len();
                list.insert(pos.min(n), id.clone());
            }
            let after = self
                .set_siblings(new.as_deref())
                .cloned()
                .unwrap_or_default();
            if old != new || before != after {
                if let Some(x) = self.sets.get_mut(&id) {
                    x.parent = new.clone();
                }
                told.push(("moved", json!({ "parent": new })));
                if let Some(o) = &old {
                    parents_changed.push(o.clone());
                }
                if let Some(n) = &new
                    && old.as_ref() != Some(n)
                {
                    parents_changed.push(n.clone());
                }
            }
        }
        if let Some(r) = rights {
            if let Some(x) = self.sets.get_mut(&id) {
                x.rights = r;
            }
            told.push(("rights", json!({})));
        }
        if !told.is_empty() {
            let rev = self.set_raise(&id);
            for (what, more) in told {
                self.set_tell(&id, rev, what, more);
            }
        }
        for p in parents_changed {
            self.set_children_changed(&p);
        }
        Ok(self.set_json(&self.sets[&id]))
    }

    /// `set_items {id, holder?, rev?, how, ids, at?, folder?}` → the set. The media items
    /// keep their folders; inside each folder they take the order asked for; new ones go
    /// to the set's top, or (`add`) to `folder`.
    fn set_items(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let id = v["id"].as_str().unwrap_or("").to_owned();
        let s = self.set_to_change(who, v, &id)?;
        let (stored, n_entries) = (s.items.clone(), s.entries.len());
        let how = v["how"].as_str().unwrap_or("");
        if !matches!(how, "set" | "add" | "remove" | "move") {
            return Err("how: set, add, remove or move".into());
        }
        let folder = if how == "add" {
            folder_in(s, v, "folder")?
        } else {
            String::new()
        };
        let Some(given) = v["ids"].as_array() else {
            return Err("ids: a list of item ids".into());
        };
        // The ids asked for, through their aliases, once each.
        let mut asked: Vec<String> = Vec::new();
        let mut asked_set: HashSet<String> = HashSet::new();
        let (mut unknown, mut attached) = (Vec::new(), Vec::new());
        for x in given {
            let Some(x) = x.as_str() else {
                unknown.push(x.to_string());
                continue;
            };
            let r = self.resolve(x).to_owned();
            if how != "remove" {
                let e = self
                    .items
                    .get(&r)
                    .or_else(|| self.trash.get(&r).map(|t| &t.entry));
                match e {
                    None => {
                        unknown.push(x.to_owned());
                        continue;
                    }
                    Some(e) if e.attached_to.is_some() => {
                        attached.push(x.to_owned());
                        continue;
                    }
                    Some(_) => {}
                }
            }
            if asked_set.insert(r.clone()) {
                asked.push(r);
            }
        }
        if !unknown.is_empty() {
            return Err(format!("no such item: {}", unknown.join(", ")));
        }
        if !attached.is_empty() {
            return Err(format!(
                "attached to another item (they go with it, not in sets on their own): {}",
                attached.join(", ")
            ));
        }
        let was = self.set_items_kept(&stored);
        let at = v["at"].as_u64();
        let shown = |x: &str| self.set_shows(x);
        let now: Vec<String> = match how {
            "set" => keep_hidden(&was, asked, shown),
            "add" => {
                let have: HashSet<&String> = was.iter().collect();
                let new: Vec<String> = asked.into_iter().filter(|x| !have.contains(x)).collect();
                let pos = place(&was, at, shown);
                let mut l = was.clone();
                let tail = l.split_off(pos);
                l.extend(new);
                l.extend(tail);
                l
            }
            "remove" => was
                .iter()
                .filter(|x| !asked_set.contains(*x))
                .cloned()
                .collect(),
            _ => {
                let have: HashSet<&String> = was.iter().collect();
                let missing: Vec<&str> = asked
                    .iter()
                    .filter(|x| !have.contains(x))
                    .map(String::as_str)
                    .collect();
                if !missing.is_empty() {
                    return Err(format!("not in the set: {}", missing.join(", ")));
                }
                // (In the order they have in the set.)
                let moved: Vec<String> = was
                    .iter()
                    .filter(|x| asked_set.contains(*x))
                    .cloned()
                    .collect();
                let mut rest: Vec<String> = was
                    .iter()
                    .filter(|x| !asked_set.contains(*x))
                    .cloned()
                    .collect();
                let pos = place(&rest, at, shown);
                let tail = rest.split_off(pos);
                rest.extend(moved);
                rest.extend(tail);
                rest
            }
        };
        if now.len() + n_entries > MAX_SET_ITEMS {
            return Err(too_many_in_set());
        }
        if now == was {
            // (Nothing asked changed it; ids no longer known dropped, quietly.)
            if now != stored {
                self.set_items_put(&id, now, "", &[]);
            }
            return Ok(self.set_json(&self.sets[&id]));
        }
        let (added, removed, reordered) = {
            let before: HashSet<&String> = was.iter().collect();
            let after: HashSet<&String> = now.iter().collect();
            let added: Vec<String> = now
                .iter()
                .filter(|x| !before.contains(x))
                .cloned()
                .collect();
            let removed: Vec<String> = was.iter().filter(|x| !after.contains(x)).cloned().collect();
            // (The order of those it had before changed: a change of its layout.)
            let reordered = was
                .iter()
                .filter(|x| after.contains(x))
                .ne(now.iter().filter(|x| before.contains(x)));
            (added, removed, reordered)
        };
        self.set_items_put(&id, now, &folder, &added);
        if reordered && let Some(x) = self.sets.get_mut(&id) {
            stamp_layout(x, who, v);
        }
        let rev = self.set_raise(&id);
        if added.is_empty() && removed.is_empty() {
            let order = self.set_items_now(&self.sets[&id].items);
            self.set_tell(&id, rev, "order", json!({ "order": order }));
        } else {
            self.set_tell(
                &id,
                rev,
                "items",
                json!({"added": added, "removed": removed}),
            );
        }
        Ok(self.set_json(&self.sets[&id]))
    }

    /// Set `id`'s media items now `now` (as kept): ids in its layout merged into another
    /// as that one, `added` put at the end of `folder` (one of its folders; "": the top),
    /// then [`Set::settle`].
    fn set_items_put(&mut self, id: &str, now: Vec<String>, folder: &str, added: &[String]) {
        let aliases = &self.aliases;
        let Some(x) = self.sets.get_mut(id) else {
            return;
        };
        x.items = now;
        for list in x.layout.values_mut() {
            for i in list.iter_mut() {
                if let Some(to) = aliases.get(i.as_str()) {
                    *i = to.clone();
                }
            }
        }
        if !folder.is_empty() && x.folders.contains_key(folder) {
            x.layout
                .entry(folder.to_owned())
                .or_default()
                .extend(added.iter().cloned());
        }
        x.settle();
    }

    /// Tells set `id`'s entries changed (at revision `rev`) on the feed: `{"what":
    /// "entries", "rev", "added", "removed", "changed"}`, and `"conflicts"`: those added or
    /// changed that are the second of two entries changed at once (their `conflict_of`),
    /// when there are any.
    pub(crate) fn set_tell_entries(
        &mut self,
        id: &str,
        rev: u64,
        added: &[String],
        removed: &[String],
        changed: &[String],
    ) {
        let conflicts: Vec<&String> = self.sets.get(id).map_or_else(Vec::new, |s| {
            added
                .iter()
                .chain(changed)
                .filter(|e| s.entries.get(*e).is_some_and(|e| e.conflict_of.is_some()))
                .collect()
        });
        let mut more = json!({"added": added, "removed": removed, "changed": changed});
        if !conflicts.is_empty() {
            more["conflicts"] = json!(conflicts);
        }
        self.set_tell(id, rev, "entries", more);
    }

    /// Tells set `id`'s layout changed (at revision `rev`) on the feed: `{"what":
    /// "layout", "rev"}`, and `"replaced": {"at", "by"}` when a newer layout than the one
    /// its maker saw was replaced (that layout's time, and whose it was).
    pub(crate) fn set_tell_layout(&mut self, id: &str, rev: u64, replaced: Option<Value>) {
        let more = match replaced {
            Some(r) => json!({ "replaced": r }),
            None => json!({}),
        };
        self.set_tell(id, rev, "layout", more);
    }

    /// The item request `v`'s `item` names, as it is now (`null`: none): one in the
    /// library now.
    fn entry_item_of(&self, v: &Value) -> Result<Option<String>, String> {
        match &v["item"] {
            Value::Null => Ok(None),
            Value::String(i) => {
                let r = self.resolve(i);
                if self.items.contains_key(r) {
                    Ok(Some(r.to_owned()))
                } else {
                    Err(format!("item: no such item ({i})"))
                }
            }
            _ => Err("item: an item's id, or null".into()),
        }
    }

    /// `set_entries {set, kinds?, folder?}` → `{"entries"}`: set `set`'s entries in layout
    /// order (of `kinds` only, when given; `folder`: only those directly in it, "" the
    /// top).
    fn set_entries_answer(&self, who: &Caller, v: &Value) -> Result<Value, String> {
        let id = v["set"].as_str().unwrap_or("");
        let s = self
            .sets
            .get(id)
            .filter(|_| self.may_see_set(who, id))
            .ok_or(NO_SUCH_SET)?;
        let ids: Vec<&str> = if v["folder"].is_null() {
            set_walk(s)
        } else {
            let f = folder_in(s, v, "folder")?;
            s.layout
                .get(&f)
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect()
        };
        let kinds = kinds_asked(v);
        let entries: Vec<Value> = ids
            .iter()
            .filter_map(|x| s.entries.get(*x))
            .filter(|e| kinds.as_ref().is_none_or(|k| k.contains(&e.kind)))
            .map(|e| self.entry_json(e))
            .collect();
        Ok(json!({ "entries": entries }))
    }

    /// `set_entry_make {set, holder?, kind, name, item?, data?, folder?, at?}` → the entry:
    /// at place `at` in `folder` (as the caller sees it), else at its end.
    fn set_entry_make(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        let s = self.set_to_edit(who, v, &sid)?;
        let kind = entry_kind_of(v)?;
        let name = part_name_of(v)?;
        let item = self.entry_item_of(v)?;
        let data = entry_data_of(v)?;
        let folder = folder_in(s, v, "folder")?;
        if s.entries.len() + s.items.len() >= MAX_SET_ITEMS {
            return Err(too_many_in_set());
        }
        let id = new_part_id(s);
        let list = s.layout.get(&folder).map_or(&[][..], Vec::as_slice);
        let at = place(list, v["at"].as_u64(), |x| self.layout_shows(s, x));
        let x = self.sets.get_mut(&sid).ok_or(NO_SUCH_SET)?;
        let e = SetEntry {
            id: id.clone(),
            kind,
            name,
            item,
            data,
            rev: 1,
            conflict_of: None,
        };
        x.entries.insert(id.clone(), e);
        let l = x.layout.entry(folder).or_default();
        l.insert(at.min(l.len()), id.clone());
        x.settle();
        let rev = self.set_raise(&sid);
        self.set_tell_entries(&sid, rev, std::slice::from_ref(&id), &[], &[]);
        Ok(self.entry_json(&self.sets[&sid].entries[&id]))
    }

    /// `set_entry_change {set, holder?, id, rev?, overwrite?, name?, kind?, item?, data?}`
    /// → the entry (`item` or `data` `null`: taken away). Refused as changed elsewhere,
    /// with the entry as it is now, when it changed since `rev` (unless `overwrite`). A
    /// change ends a pairing of two entries changed at once, on both.
    fn set_entry_change(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        let s = self.set_to_edit(who, v, &sid)?;
        let id = v["id"].as_str().unwrap_or("").to_owned();
        let e = s
            .entries
            .get(&id)
            .ok_or_else(|| format!("no such entry in the set ({id})"))?;
        if !index::rev_ok(v, e.rev) {
            return Err(index::changed_elsewhere(&self.entry_json(e)));
        }
        let mut n = e.clone();
        if !v["name"].is_null() {
            n.name = part_name_of(v)?;
        }
        if !v["kind"].is_null() {
            n.kind = entry_kind_of(v)?;
        }
        if has(v, "item") {
            n.item = self.entry_item_of(v)?;
        }
        if has(v, "data") {
            n.data = entry_data_of(v)?;
        }
        n.conflict_of = None;
        let paired = s
            .entries
            .values()
            .any(|o| o.conflict_of.as_deref() == Some(id.as_str()));
        if n == *e && !paired {
            return Ok(self.entry_json(e));
        }
        n.rev = e.rev + 1;
        let x = self.sets.get_mut(&sid).ok_or(NO_SUCH_SET)?;
        x.entries.insert(id.clone(), n);
        let mut changed = vec![id.clone()];
        changed.extend(end_conflicts(x, &BTreeSet::from([id.clone()])));
        let rev = self.set_raise(&sid);
        self.set_tell_entries(&sid, rev, &[], &[], &changed);
        Ok(self.entry_json(&self.sets[&sid].entries[&id]))
    }

    /// `set_entry_delete {set, holder?, ids}` → `{"deleted": [ids]}`. Their items stay in
    /// the library. Refused, nothing deleted, when one isn't an entry of the set.
    fn set_entry_delete(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        let s = self.set_to_edit(who, v, &sid)?;
        let Some(given) = v["ids"].as_array() else {
            return Err("ids: a list of the set's entries' ids".into());
        };
        let mut ids: Vec<String> = Vec::new();
        let mut unknown = Vec::new();
        for x in given {
            match x.as_str().filter(|x| s.entries.contains_key(*x)) {
                Some(x) if !ids.iter().any(|i| i == x) => ids.push(x.to_owned()),
                Some(_) => {}
                None => unknown.push(x.as_str().map_or_else(|| x.to_string(), str::to_owned)),
            }
        }
        if !unknown.is_empty() {
            return Err(format!("no such entry in the set: {}", unknown.join(", ")));
        }
        if ids.is_empty() {
            return Ok(json!({ "deleted": ids }));
        }
        let x = self.sets.get_mut(&sid).ok_or(NO_SUCH_SET)?;
        for i in &ids {
            x.entries.remove(i);
        }
        let changed = end_conflicts(x, &ids.iter().cloned().collect());
        x.settle();
        let rev = self.set_raise(&sid);
        self.set_tell_entries(&sid, rev, &[], &ids, &changed);
        Ok(json!({ "deleted": ids }))
    }

    /// `set_folder_make {set, holder?, name, parent?, at?}` → the folder: in folder
    /// `parent` ("" or none: the set's top), at place `at` there, else at its end.
    fn set_folder_make(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        let s = self.set_to_edit(who, v, &sid)?;
        let name = part_name_of(v)?;
        let parent = folder_in(s, v, "parent")?;
        if s.folders.len() >= MAX_SET_FOLDERS {
            return Err(format!("at most {MAX_SET_FOLDERS} folders in a set"));
        }
        if s.folder_depth(&parent) + 1 > MAX_SET_FOLDER_DEPTH {
            return Err(format!(
                "folders in a set at most {MAX_SET_FOLDER_DEPTH} levels deep"
            ));
        }
        let id = new_part_id(s);
        let list = s.layout.get(&parent).map_or(&[][..], Vec::as_slice);
        let at = place(list, v["at"].as_u64(), |x| self.layout_shows(s, x));
        let x = self.sets.get_mut(&sid).ok_or(NO_SUCH_SET)?;
        x.folders.insert(
            id.clone(),
            SetFolder {
                id: id.clone(),
                name,
                parent: (!parent.is_empty()).then(|| parent.clone()),
            },
        );
        let l = x.layout.entry(parent).or_default();
        l.insert(at.min(l.len()), id.clone());
        x.layout.insert(id.clone(), Vec::new());
        x.settle();
        stamp_layout(x, who, v);
        let rev = self.set_raise(&sid);
        self.set_tell_layout(&sid, rev, None);
        Ok(self.sets[&sid].folders[&id].to_json())
    }

    /// `set_folder_change {set, holder?, id, name}` → the folder, renamed.
    fn set_folder_change(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        let s = self.set_to_edit(who, v, &sid)?;
        let id = v["id"].as_str().unwrap_or("").to_owned();
        let f = s
            .folders
            .get(&id)
            .ok_or_else(|| format!("no such folder in the set ({id})"))?;
        let name = part_name_of(v)?;
        if f.name == name {
            return Ok(f.to_json());
        }
        let x = self.sets.get_mut(&sid).ok_or(NO_SUCH_SET)?;
        if let Some(f) = x.folders.get_mut(&id) {
            f.name = name;
        }
        stamp_layout(x, who, v);
        let rev = self.set_raise(&sid);
        self.set_tell_layout(&sid, rev, None);
        Ok(self.sets[&sid].folders[&id].to_json())
    }

    /// `set_folder_delete {set, holder?, id, with_contents?}` → `{"deleted": [ids],
    /// "removed": [ids]}`. By default what is in it moves up a level, in its place;
    /// `with_contents` deletes the folders and entries in it (`deleted`, with it) and
    /// takes its media items out of the set (`removed`; they stay in the library).
    fn set_folder_delete(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        let s = self.set_to_edit(who, v, &sid)?;
        let id = v["id"].as_str().unwrap_or("").to_owned();
        if !s.folders.contains_key(&id) {
            return Err(format!("no such folder in the set ({id})"));
        }
        let with_contents = v["with_contents"] == true;
        let mut x = s.clone();
        let into = x.list_of(&id).unwrap_or("").to_owned();
        let mut deleted = vec![id.clone()];
        let (mut gone_entries, mut gone_items) = (Vec::new(), Vec::new());
        let branch: Vec<String> = x.folder_branch(&id).into_iter().map(|(f, _)| f).collect();
        let up = if with_contents {
            for f in &branch {
                for i in x.layout.remove(f).unwrap_or_default() {
                    if x.entries.remove(&i).is_some() {
                        gone_entries.push(i);
                    } else if !x.folders.contains_key(&i) {
                        gone_items.push(i);
                    }
                }
                if *f != id {
                    deleted.push(f.clone());
                }
                x.folders.remove(f);
            }
            Vec::new()
        } else {
            x.folders.remove(&id);
            x.layout.remove(&id).unwrap_or_default()
        };
        if let Some(l) = x.layout.get_mut(&into) {
            let pos = l.iter().position(|i| *i == id).unwrap_or(l.len());
            l.retain(|i| *i != id);
            let tail = l.split_off(pos.min(l.len()));
            l.extend(up);
            l.extend(tail);
        }
        let gone: HashSet<&str> = gone_items.iter().map(String::as_str).collect();
        x.items.retain(|i| !gone.contains(i.as_str()));
        let changed = end_conflicts(&mut x, &gone_entries.iter().cloned().collect());
        x.items_follow_layout();
        x.settle();
        stamp_layout(&mut x, who, v);
        let removed: Vec<String> = self.set_items_kept(&gone_items);
        self.sets.insert(sid.clone(), x);
        let rev = self.set_raise(&sid);
        self.set_tell_layout(&sid, rev, None);
        if !gone_entries.is_empty() || !changed.is_empty() {
            self.set_tell_entries(&sid, rev, &[], &gone_entries, &changed);
        }
        if !removed.is_empty() {
            self.set_tell(&sid, rev, "items", json!({"added": [], "removed": removed}));
        }
        deleted.extend(gone_entries);
        Ok(json!({"deleted": deleted, "removed": removed}))
    }

    /// `set_layout {set, holder?, layout_at?, move: [ids], to, at?}` moves entries, folders
    /// and media items of the set into folder `to` ("" the top), at place `at` there (else
    /// at its end), in the order given; `set_layout {set, holder?, layout_at?, folder,
    /// order: [ids]}` gives one list whole (every id it shows, once). → the set. No `rev`:
    /// the last to arrive holds; one sent with a `layout_at` older than the set's (a
    /// layout made since its maker last looked) answers, and is told with, `"replaced":
    /// {"at", "by"}`: the layout it replaced.
    fn set_layout(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let sid = v["set"].as_str().unwrap_or("").to_owned();
        let s = self.set_to_edit(who, v, &sid)?;
        // A media item as the caller names it (as it is now) → as the set keeps it.
        let media: HashMap<&str, &String> = s.items.iter().map(|i| (self.resolve(i), i)).collect();
        let own = |x: &str| -> Option<String> {
            if s.entries.contains_key(x) || s.folders.contains_key(x) {
                Some(x.to_owned())
            } else {
                media.get(self.resolve(x)).map(|i| (*i).clone())
            }
        };
        let ids_of = |k: &str| -> Result<Vec<String>, String> {
            let a = v[k]
                .as_array()
                .ok_or_else(|| format!("{k}: a list of the set's ids"))?;
            let (mut out, mut unknown) = (Vec::new(), Vec::new());
            for x in a {
                match x.as_str().and_then(own) {
                    Some(i) if !out.contains(&i) => out.push(i),
                    Some(_) => {}
                    None => unknown.push(x.as_str().map_or_else(|| x.to_string(), str::to_owned)),
                }
            }
            if unknown.is_empty() {
                Ok(out)
            } else {
                Err(format!("not in the set: {}", unknown.join(", ")))
            }
        };
        let shows = |x: &str| self.layout_shows(s, x);
        let mut n = s.clone();
        if has(v, "move") {
            let moved = ids_of("move")?;
            let to = folder_in(s, v, "to")?;
            for f in moved.iter().filter(|m| s.folders.contains_key(*m)) {
                // (Never into itself or a folder in it.)
                let mut at = Some(to.as_str()).filter(|t| !t.is_empty());
                for _ in 0..=s.folders.len() {
                    let Some(a) = at else { break };
                    if a == f {
                        return Err("a folder can't go into itself or a folder in it".into());
                    }
                    at = s.folders.get(a).and_then(|x| x.parent.as_deref());
                }
                let height = s
                    .folder_branch(f)
                    .iter()
                    .map(|(_, l)| *l)
                    .max()
                    .unwrap_or(1);
                if s.folder_depth(&to) + height > MAX_SET_FOLDER_DEPTH {
                    return Err(format!(
                        "folders in a set at most {MAX_SET_FOLDER_DEPTH} levels deep"
                    ));
                }
            }
            let gone: HashSet<&str> = moved.iter().map(String::as_str).collect();
            for l in n.layout.values_mut() {
                l.retain(|i| !gone.contains(i.as_str()));
            }
            let l = n.layout.entry(to).or_default();
            let at = place(l, v["at"].as_u64(), shows).min(l.len());
            let tail = l.split_off(at);
            l.extend(moved);
            l.extend(tail);
        } else if has(v, "order") {
            let order = ids_of("order")?;
            let f = folder_in(s, v, "folder")?;
            let was = s.layout.get(&f).cloned().unwrap_or_default();
            let shown: BTreeSet<&String> = was.iter().filter(|x| shows(x)).collect();
            if order.len() != shown.len() || !order.iter().all(|x| shown.contains(x)) {
                return Err(
                    "order: every id in that list, once, and only those (see the set's layout)"
                        .into(),
                );
            }
            n.layout.insert(f, keep_hidden(&was, order, shows));
        } else {
            return Err(
                "set_layout: {\"move\": [ids], \"to\", \"at\"?} or {\"folder\", \"order\": [ids]}"
                    .into(),
            );
        }
        n.items_follow_layout();
        n.settle();
        if n.layout == s.layout && n.items == s.items && n.folders == s.folders {
            return Ok(self.set_json(s));
        }
        let replaced = v["layout_at"]
            .as_u64()
            .is_some_and(|seen| seen < s.layout_at)
            .then(|| json!({"at": s.layout_at, "by": s.layout_by.clone().unwrap_or(json!({}))}));
        stamp_layout(&mut n, who, v);
        self.sets.insert(sid.clone(), n);
        let rev = self.set_raise(&sid);
        self.set_tell_layout(&sid, rev, replaced.clone());
        let mut answer = self.set_json(&self.sets[&sid]);
        if let Some(r) = replaced {
            answer["replaced"] = r;
        }
        Ok(answer)
    }

    /// Set `v["set"]` as it is now kept (by `by`) as the version request `v` (a change of
    /// its entry `v["id"]`) replaces, when it overwrites a newer revision of that entry
    /// than it saw: the version's id.
    fn keep_entry_overwritten(&mut self, v: &Value, by: &str) -> Option<String> {
        let sid = v["set"].as_str()?;
        let s = self.sets.get(sid)?;
        let e = s.entries.get(v["id"].as_str()?)?;
        if !Rev::of(v).overwrites(e.rev) {
            return None;
        }
        let was = s.to_json();
        Some(self.keep_replaced("set", sid, was, by))
    }

    /// Set `v["id"]` as it is now kept (by `by`) as the version request `v` replaces, when
    /// it overwrites a newer revision than it saw ([`Rev::overwrites`]): the version's id.
    fn keep_set_overwritten(&mut self, v: &Value, by: &str) -> Option<String> {
        let id = v["id"].as_str()?;
        let s = self.sets.get(id)?;
        if !Rev::of(v).overwrites(s.rev) {
            return None;
        }
        let was = s.to_json();
        Some(self.keep_replaced("set", id, was, by))
    }

    /// Set `r.of` given back what version `r` (its [`Set::to_json`] as an overwrite
    /// replaced it) had: its name, items (those still here or in the trash), entries
    /// (one whose item is gone answers `missing`), folders and layout, holder, and rights
    /// while it is a top-level set; not its place in the tree. Refused as any change
    /// to it would be (`holder`: its owner; `seen`: the set's `rev` as last seen). What it
    /// had is kept first as a version by `by`. Told as `restored`. The set now.
    pub(crate) fn set_put_back(
        &mut self,
        who: &Caller,
        r: &Replaced,
        seen: Rev,
        holder: Option<&str>,
        by: &str,
    ) -> Result<Value, String> {
        if !self.sets.contains_key(&r.of) {
            return Err("the set is no longer in the library".into());
        }
        let ask = json!({"holder": holder, "rev": seen.rev, "overwrite": seen.overwrite});
        let now = self.set_to_change(who, &ask, &r.of)?.clone();
        let was = Set::from_json(&r.was).ok_or("the version can't be read")?;
        let items = self.set_items_kept(&was.items);
        if items.len() + was.entries.len() > MAX_SET_ITEMS {
            return Err(too_many_in_set());
        }
        self.keep_replaced("set", &r.of, now.to_json(), by);
        // (An entry given back over one that changed since: its `rev` past both.)
        let entries: BTreeMap<String, SetEntry> = was
            .entries
            .into_iter()
            .map(|(id, mut e)| {
                match now.entries.get(&id) {
                    Some(n)
                        if SetEntry {
                            rev: n.rev,
                            ..e.clone()
                        } == *n =>
                    {
                        e.rev = n.rev
                    }
                    n => e.rev = e.rev.max(n.map_or(0, |n| n.rev)) + 1,
                }
                (id, e)
            })
            .collect();
        if let Some(x) = self.sets.get_mut(&r.of) {
            if !was.name.is_empty() {
                x.name = was.name;
            }
            x.items = items;
            x.holder = was.holder;
            if now.parent.is_none() {
                x.rights = was.rights;
            }
            x.entries = entries;
            x.folders = was.folders;
            x.layout = was.layout;
            x.settle();
            stamp_layout(x, who, &json!({ "holder": holder }));
        }
        let rev = self.set_raise(&r.of);
        self.set_tell(&r.of, rev, "restored", json!({}));
        Ok(self.set_json(&self.sets[&r.of]))
    }

    /// `set_delete {id, holder?, with_children?}` → `{"deleted": [ids]}`. Its items stay;
    /// the sets under it move up into its place (`with_children`: deleted with it).
    fn set_delete(&mut self, who: &Caller, v: &Value) -> Result<Value, String> {
        let id = v["id"].as_str().unwrap_or("").to_owned();
        let s = self.set_to_change(who, v, &id)?.clone();
        let with_children = v["with_children"] == true;
        if let Some(p) = &s.parent
            && let Some(ps) = self.sets.get(p)
        {
            owner_ok(ps, who, v)?;
        }
        let branch = if with_children {
            self.set_branch(&id)
        } else {
            vec![id.clone()]
        };
        for b in branch.iter().skip(1) {
            if let Some(bs) = self.sets.get(b) {
                owner_ok(bs, who, v)?;
            }
        }
        // (Its parent, if that is still there; else the top level.)
        let into = s.parent.clone().filter(|p| self.sets.contains_key(p));
        let rights = self.set_rights(&id).cloned();
        let moved_up: Vec<String> = if with_children {
            Vec::new()
        } else {
            s.children
                .iter()
                .filter(|c| self.sets.contains_key(*c))
                .cloned()
                .collect()
        };
        if let Some(list) = self.set_siblings(into.as_deref()) {
            let pos = list.iter().position(|x| *x == id);
            list.retain(|x| *x != id);
            let pos = pos.unwrap_or(list.len()).min(list.len());
            let tail = list.split_off(pos);
            list.extend(moved_up.iter().cloned());
            list.extend(tail);
        }
        if into.is_some() {
            // (A parent missing: it may still have been listed at the top.)
            self.top_sets.retain(|x| *x != id);
        }
        let mut deleted = Vec::new();
        for b in &branch {
            if let Some(gone) = self.sets.remove(b) {
                self.top_sets.retain(|x| x != b);
                deleted.push((b.clone(), gone.rev + 1));
            }
        }
        for (d, rev) in &deleted {
            self.set_tell(d, *rev, "deleted", json!({}));
        }
        for c in &moved_up {
            if let Some(x) = self.sets.get_mut(c) {
                x.parent = into.clone();
                if into.is_none() {
                    // (Now at the top level: who could see and change it stays.)
                    x.rights = rights.clone();
                }
            }
            let rev = self.set_raise(c);
            self.set_tell(c, rev, "moved", json!({ "parent": into }));
        }
        if let Some(p) = &into {
            self.set_children_changed(p);
        }
        let deleted: Vec<String> = deleted.into_iter().map(|(d, _)| d).collect();
        Ok(json!({ "deleted": deleted }))
    }
}

/// A request's optional fields (`more`, an object; anything else: none) as its payload.
fn payload(more: Value) -> Value {
    if more.is_object() { more } else { json!({}) }
}

fn to_set(v: Value) -> io::Result<Set> {
    Set::from_json(&v).ok_or_else(|| io::Error::other("the library's set isn't readable"))
}

fn to_entry(v: Value) -> io::Result<SetEntry> {
    SetEntry::from_json(&v).ok_or_else(|| io::Error::other("the library's entry isn't readable"))
}

fn to_folder(v: Value) -> io::Result<SetFolder> {
    SetFolder::from_json(&v).ok_or_else(|| io::Error::other("the library's folder isn't readable"))
}

/// The ids of answer `v`'s field `k`.
fn answer_ids(v: &Value, k: &str) -> Vec<String> {
    v[k].as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| x.as_str().map(str::to_owned))
        .collect()
}

impl Library {
    /// A sets request, with the administrator's token when there is one
    /// ([`set_admin_token`](Self::set_admin_token)): the library then acts for an
    /// administrator.
    fn ask_sets(&self, kind: &str, mut payload: Value) -> io::Result<Value> {
        if let Some(t) = self.admin_token.lock_ok().as_deref() {
            payload["token"] = json!(t);
        }
        self.ask_json(kind, payload.to_string().as_bytes())
    }

    /// Every set this caller may see (parents before children, items as they are now),
    /// and the top-level sets' ids in order.
    pub fn sets(&self) -> io::Result<(Vec<Set>, Vec<String>)> {
        let v = self.ask_sets(kinds::SETS, json!({}))?;
        let sets = v["sets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Set::from_json)
            .collect();
        let top = v["top"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect();
        Ok((sets, top))
    }

    /// Set `id`.
    pub fn set(&self, id: &str) -> io::Result<Set> {
        to_set(self.ask_sets(kinds::SETS, json!({ "id": id }))?)
    }

    /// Makes a set named `name`; `more`: `{"parent", "holder", "rights": {"see", "edit"},
    /// "at"}`, each optional.
    pub fn set_make(&self, name: &str, more: Value) -> io::Result<Set> {
        let mut p = payload(more);
        p["name"] = json!(name);
        to_set(self.ask_sets(kinds::SET_MAKE, p)?)
    }

    /// Changes set `id`: `change` holds `{"name", "parent", "at", "rights", "new_holder"}`
    /// as wanted, and `"holder"` (its owner), `"rev"` (the one seen) and `"overwrite"` as
    /// needed. A change since `rev` is refused with
    /// [`CHANGED_ELSEWHERE`](crate::index::CHANGED_ELSEWHERE) and the set as it is now.
    pub fn set_change(&self, id: &str, change: Value) -> io::Result<Set> {
        let mut p = payload(change);
        p["id"] = json!(id);
        to_set(self.ask_sets(kinds::SET_CHANGE, p)?)
    }

    /// Changes set `id`'s items: `how` `set` (the whole list), `add`, `remove` or `move`;
    /// `more`: `{"at", "holder", "rev", "overwrite", "folder"}`, each optional (`folder`:
    /// where `add` puts new ones, else the set's top).
    pub fn set_items(&self, id: &str, how: &str, ids: &[String], more: Value) -> io::Result<Set> {
        let mut p = payload(more);
        p["id"] = json!(id);
        p["how"] = json!(how);
        p["ids"] = json!(ids);
        to_set(self.ask_sets(kinds::SET_ITEMS, p)?)
    }

    /// Deletes set `id` (its items stay): the sets under it move up into its place, or
    /// (`with_children`) go with it. `holder`: its owner, when it has one. The sets deleted.
    pub fn set_delete(
        &self,
        id: &str,
        with_children: bool,
        holder: Option<&str>,
    ) -> io::Result<Vec<String>> {
        let v = self.ask_sets(
            kinds::SET_DELETE,
            json!({"id": id, "with_children": with_children, "holder": holder}),
        )?;
        Ok(answer_ids(&v, "deleted"))
    }

    /// Set `set`'s entries in layout order: of `of_kinds` only (none: all), and only those
    /// directly in `folder` when given ("" the set's top).
    pub fn set_entries(
        &self,
        set: &str,
        of_kinds: &[&str],
        folder: Option<&str>,
    ) -> io::Result<Vec<SetEntry>> {
        let mut p = json!({ "set": set, "folder": folder });
        if !of_kinds.is_empty() {
            p["kinds"] = json!(of_kinds);
        }
        let v = self.ask_sets(kinds::SET_ENTRIES, p)?;
        Ok(v["entries"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(SetEntry::from_json)
            .collect())
    }

    /// Makes an entry in set `set`: `kind` (the program's word, `presentation`) and
    /// `name`; `more`: `{"item", "data", "folder", "at", "holder"}`, each optional.
    pub fn set_entry_make(
        &self,
        set: &str,
        kind: &str,
        name: &str,
        more: Value,
    ) -> io::Result<SetEntry> {
        let mut p = payload(more);
        p["set"] = json!(set);
        p["kind"] = json!(kind);
        p["name"] = json!(name);
        to_entry(self.ask_sets(kinds::SET_ENTRY_MAKE, p)?)
    }

    /// Changes entry `id` of set `set`: `change` holds `{"name", "kind", "item", "data"}`
    /// as wanted (`item` or `data` `null`: taken away), and `"holder"`, `"rev"` (the
    /// entry's, as seen) and `"overwrite"` as needed. A change since `rev` is refused with
    /// [`CHANGED_ELSEWHERE`](crate::index::CHANGED_ELSEWHERE) and the entry as it is now.
    pub fn set_entry_change(&self, set: &str, id: &str, change: Value) -> io::Result<SetEntry> {
        let mut p = payload(change);
        p["set"] = json!(set);
        p["id"] = json!(id);
        to_entry(self.ask_sets(kinds::SET_ENTRY_CHANGE, p)?)
    }

    /// Deletes entries `ids` of set `set` (their items stay in the library). The entries
    /// deleted.
    pub fn set_entry_delete(
        &self,
        set: &str,
        ids: &[String],
        holder: Option<&str>,
    ) -> io::Result<Vec<String>> {
        let v = self.ask_sets(
            kinds::SET_ENTRY_DELETE,
            json!({"set": set, "ids": ids, "holder": holder}),
        )?;
        Ok(answer_ids(&v, "deleted"))
    }

    /// Makes a folder named `name` in set `set`; `more`: `{"parent", "at", "holder"}`,
    /// each optional.
    pub fn set_folder_make(&self, set: &str, name: &str, more: Value) -> io::Result<SetFolder> {
        let mut p = payload(more);
        p["set"] = json!(set);
        p["name"] = json!(name);
        to_folder(self.ask_sets(kinds::SET_FOLDER_MAKE, p)?)
    }

    /// Renames folder `id` of set `set`.
    pub fn set_folder_change(
        &self,
        set: &str,
        id: &str,
        name: &str,
        holder: Option<&str>,
    ) -> io::Result<SetFolder> {
        to_folder(self.ask_sets(
            kinds::SET_FOLDER_CHANGE,
            json!({"set": set, "id": id, "name": name, "holder": holder}),
        )?)
    }

    /// Deletes folder `id` of set `set`: what is in it moves up a level, in its place, or
    /// (`with_contents`) goes with it, its media items taken out of the set. The folders
    /// and entries deleted, and the media items taken out.
    pub fn set_folder_delete(
        &self,
        set: &str,
        id: &str,
        with_contents: bool,
        holder: Option<&str>,
    ) -> io::Result<(Vec<String>, Vec<String>)> {
        let v = self.ask_sets(
            kinds::SET_FOLDER_DELETE,
            json!({"set": set, "id": id, "with_contents": with_contents, "holder": holder}),
        )?;
        Ok((answer_ids(&v, "deleted"), answer_ids(&v, "removed")))
    }

    /// Changes set `set`'s layout: `how` is `{"move": [ids], "to": FOLDER or "", "at"?}`
    /// or `{"folder": FOLDER or "", "order": [ids]}`, with `"holder"` as needed and
    /// `"layout_at"` (the set's as last seen). The set now, and `{"at", "by"}` when the
    /// change replaced a layout made since `layout_at` (the person may want to know).
    pub fn set_layout(&self, set: &str, how: Value) -> io::Result<(Set, Option<Value>)> {
        let mut p = payload(how);
        p["set"] = json!(set);
        let mut v = self.ask_sets(kinds::SET_LAYOUT, p)?;
        let replaced = v.as_object_mut().and_then(|o| o.remove("replaced"));
        Ok((to_set(v)?, replaced))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn who(role: &str, user: &str) -> Caller {
        Caller {
            machine: String::new(),
            user: user.into(),
            role: role.into(),
        }
    }

    /// A role's name in a set's rights is the role only: a user of that name with another
    /// role isn't named by it.
    #[test]
    fn a_role_in_rights_is_never_a_user_of_that_name() {
        let list = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(listed(&list(&["admin"]), &who("admin", "")));
        assert!(!listed(&list(&["admin"]), &who("viewer", "admin")));
        assert!(!listed(&list(&["operator"]), &who("viewer", "operator")));
        assert!(listed(&list(&["alice"]), &who("viewer", "alice")));
        assert!(!listed(&list(&["alice"]), &who("alice", "")));
    }

    /// A library with four small media files `a` to `d`: the server, their ids in that
    /// order, and its folder.
    fn library(base: &idn_common::testing::TempDir) -> (Arc<LibraryServer>, Vec<String>, PathBuf) {
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        for n in ["a", "b", "c", "d"] {
            std::fs::write(dir.join(format!("{n}.mp4")), format!("the bytes of {n}")).unwrap();
        }
        let lib = LibraryServer::open(&dir, "Sets").unwrap();
        lib.rescan();
        let ids = {
            let ix = lib.index.lock_ok();
            ["a", "b", "c", "d"]
                .iter()
                .map(|n| ix.by_path(&format!("{n}.mp4")).unwrap().id.clone())
                .collect()
        };
        (lib, ids, dir)
    }

    fn ask(lib: &LibraryServer, w: &Caller, kind: &str, v: Value) -> Result<Value, String> {
        request(lib, w, kind, &v).expect("a sets request")
    }

    fn make(lib: &LibraryServer, w: &Caller, v: Value) -> String {
        ask(lib, w, kinds::SET_MAKE, v).unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn one(lib: &LibraryServer, w: &Caller, id: &str) -> Value {
        ask(lib, w, kinds::SETS, json!({ "id": id })).unwrap()
    }

    fn strs(v: &Value) -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect()
    }

    /// The `set_changed` events for set `id` so far, as the feed says them.
    fn told(lib: &LibraryServer, id: &str) -> Vec<Value> {
        let ix = lib.index.lock_ok();
        ix.changes(0)
            .0
            .iter()
            .filter(|c| c.kind == "set_changed" && c.id == id)
            .map(crate::server::event_json)
            .collect()
    }

    #[test]
    fn sets_are_made_nested_listed_moved_and_never_inside_themselves() {
        let base = idn_common::testing::TempDir::new("lib-sets-tree");
        let (lib, _, _) = library(&base);
        let op = who("operator", "ann");
        let sunday = make(&lib, &op, json!({"name": "  Sunday "}));
        assert_eq!(one(&lib, &op, &sunday)["name"], "Sunday");
        assert_eq!(one(&lib, &op, &sunday)["rev"], 1);
        let songs = make(&lib, &op, json!({"name": "Songs", "parent": sunday}));
        let intro = make(&lib, &op, json!({"name": "Intro", "parent": songs}));
        let monday = make(&lib, &op, json!({"name": "Monday", "at": 0}));
        let all = ask(&lib, &op, kinds::SETS, json!({})).unwrap();
        assert_eq!(strs(&all["top"]), vec![monday.clone(), sunday.clone()]);
        assert_eq!(all["sets"].as_array().unwrap().len(), 4);
        assert_eq!(
            strs(&one(&lib, &op, &sunday)["children"]),
            vec![songs.clone()]
        );
        assert_eq!(one(&lib, &op, &sunday)["rev"], 2, "a child made changes it");
        // Never into itself or its own sets.
        for p in [&sunday, &songs, &intro] {
            let e = ask(
                &lib,
                &op,
                kinds::SET_CHANGE,
                json!({"id": sunday, "parent": p}),
            );
            assert!(e.unwrap_err().contains("inside itself"));
        }
        // Moved to the top, between the others; then reordered to the end.
        let v = ask(
            &lib,
            &op,
            kinds::SET_CHANGE,
            json!({"id": intro, "parent": null, "at": 1}),
        )
        .unwrap();
        assert_eq!(v["parent"], Value::Null);
        let top =
            |lib: &LibraryServer| strs(&ask(lib, &op, kinds::SETS, json!({})).unwrap()["top"]);
        assert_eq!(
            top(&lib),
            vec![monday.clone(), intro.clone(), sunday.clone()]
        );
        assert!(strs(&one(&lib, &op, &songs)["children"]).is_empty());
        ask(
            &lib,
            &op,
            kinds::SET_CHANGE,
            json!({"id": monday, "at": 99}),
        )
        .unwrap();
        assert_eq!(
            top(&lib),
            vec![intro.clone(), sunday.clone(), monday.clone()]
        );
        // Renamed; names checked.
        let v = ask(
            &lib,
            &op,
            kinds::SET_CHANGE,
            json!({"id": sunday, "name": "Sunday AM"}),
        )
        .unwrap();
        assert_eq!(v["name"], "Sunday AM");
        assert!(ask(&lib, &op, kinds::SET_MAKE, json!({"name": "  "})).is_err());
        assert!(ask(&lib, &op, kinds::SET_MAKE, json!({"name": "x".repeat(201)})).is_err());
        assert!(
            ask(
                &lib,
                &op,
                kinds::SET_MAKE,
                json!({"name": "x", "parent": "nope"})
            )
            .is_err()
        );
        // At most MAX_SET_DEPTH levels, a moved branch counted whole.
        let mut chain = vec![make(&lib, &op, json!({"name": "level 1"}))];
        for n in 2..=MAX_SET_DEPTH {
            let p = chain.last().unwrap().clone();
            chain.push(make(
                &lib,
                &op,
                json!({"name": format!("level {n}"), "parent": p}),
            ));
        }
        let deepest = chain.last().unwrap().clone();
        let e = ask(
            &lib,
            &op,
            kinds::SET_MAKE,
            json!({"name": "too deep", "parent": deepest}),
        );
        assert!(e.unwrap_err().contains("levels deep"));
        let e = ask(
            &lib,
            &op,
            kinds::SET_CHANGE,
            json!({"id": sunday, "parent": chain[MAX_SET_DEPTH - 2]}),
        );
        assert!(e.unwrap_err().contains("levels deep"), "Sunday has a child");
        ask(
            &lib,
            &op,
            kinds::SET_CHANGE,
            json!({"id": monday, "parent": chain[MAX_SET_DEPTH - 2]}),
        )
        .unwrap();
        // A viewer makes none.
        assert!(
            ask(
                &lib,
                &who("viewer", ""),
                kinds::SET_MAKE,
                json!({"name": "v"})
            )
            .is_err()
        );
        lib.close().unwrap();
    }

    #[test]
    fn owned_sets_and_rights() {
        let base = idn_common::testing::TempDir::new("lib-sets-rights");
        let (lib, _, _) = library(&base);
        let (admin, ann, bob, viewer) = (
            who("admin", ""),
            who("operator", "ann"),
            who("operator", "bob"),
            who("viewer", "val"),
        );
        // Owned: only with its holder, or by an administrator.
        let owned = make(&lib, &ann, json!({"name": "Owned", "holder": "show-app"}));
        let e = ask(
            &lib,
            &ann,
            kinds::SET_CHANGE,
            json!({"id": owned, "name": "Mine"}),
        );
        assert!(e.unwrap_err().contains("owned by show-app"));
        let e = ask(
            &lib,
            &ann,
            kinds::SET_MAKE,
            json!({"name": "In it", "parent": owned}),
        );
        assert!(e.unwrap_err().contains("owned by show-app"));
        ask(
            &lib,
            &ann,
            kinds::SET_CHANGE,
            json!({"id": owned, "holder": "show-app", "name": "Owned 2"}),
        )
        .unwrap();
        ask(
            &lib,
            &admin,
            kinds::SET_CHANGE,
            json!({"id": owned, "name": "Owned 3"}),
        )
        .unwrap();
        let e = ask(&lib, &bob, kinds::SET_DELETE, json!({"id": owned}));
        assert!(e.unwrap_err().contains("owned by"));
        // Handed to another holder: the first no longer changes it.
        let v = ask(
            &lib,
            &ann,
            kinds::SET_CHANGE,
            json!({"id": owned, "holder": "show-app", "new_holder": "other"}),
        )
        .unwrap();
        assert_eq!(v["holder"], "other");
        assert!(
            ask(
                &lib,
                &ann,
                kinds::SET_CHANGE,
                json!({"id": owned, "holder": "show-app", "name": "x"})
            )
            .is_err()
        );
        ask(
            &lib,
            &ann,
            kinds::SET_CHANGE,
            json!({"id": owned, "holder": "other", "name": "x"}),
        )
        .unwrap();

        // Rights on a top-level set hold for the sets under it.
        let staff = make(
            &lib,
            &admin,
            json!({"name": "Staff", "rights": {"see": ["operator"], "edit": ["ann"]}}),
        );
        let private = make(&lib, &admin, json!({"name": "Private", "parent": staff}));
        let seen = |w: &Caller| -> Vec<String> {
            ask(&lib, w, kinds::SETS, json!({})).unwrap()["sets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["id"].as_str().unwrap().to_owned())
                .collect()
        };
        for s in [&staff, &private] {
            assert!(!seen(&viewer).contains(s));
            assert!(seen(&bob).contains(s));
            assert_eq!(
                ask(&lib, &viewer, kinds::SETS, json!({"id": s})).unwrap_err(),
                NO_SUCH_SET
            );
            let e = ask(
                &lib,
                &viewer,
                kinds::SET_CHANGE,
                json!({"id": s, "name": "v"}),
            );
            assert_eq!(e.unwrap_err(), NO_SUCH_SET);
        }
        assert!(
            !strs(&ask(&lib, &viewer, kinds::SETS, json!({})).unwrap()["top"]).contains(&staff)
        );
        let e = ask(
            &lib,
            &bob,
            kinds::SET_CHANGE,
            json!({"id": private, "name": "Bob's"}),
        );
        assert!(e.unwrap_err().contains("not allowed"));
        ask(
            &lib,
            &ann,
            kinds::SET_CHANGE,
            json!({"id": private, "name": "Ann's"}),
        )
        .unwrap();
        let e = ask(
            &lib,
            &admin,
            kinds::SET_CHANGE,
            json!({"id": private, "rights": {"see": [], "edit": []}}),
        );
        assert!(e.unwrap_err().contains("top-level"));
        let e = ask(
            &lib,
            &ann,
            kinds::SET_CHANGE,
            json!({"id": staff, "rights": {"see": [], "edit": ["bob"]}}),
        );
        assert!(e.unwrap_err().contains("name yourself"));
        // Without rights: everyone sees, everyone but a viewer changes.
        let open = make(&lib, &bob, json!({"name": "Open"}));
        assert!(seen(&viewer).contains(&open));
        assert!(
            ask(
                &lib,
                &viewer,
                kinds::SET_CHANGE,
                json!({"id": open, "name": "v"})
            )
            .is_err()
        );
        // Moved out to the top level, a set keeps who could see it.
        let v = ask(
            &lib,
            &ann,
            kinds::SET_CHANGE,
            json!({"id": private, "parent": null}),
        )
        .unwrap();
        assert_eq!(v["rights"]["edit"], json!(["ann"]));
        assert!(!seen(&viewer).contains(&private));
        lib.close().unwrap();
    }

    #[test]
    fn items_are_added_moved_removed_and_answered_as_they_are_now() {
        let base = idn_common::testing::TempDir::new("lib-sets-items");
        let (lib, ids, _) = library(&base);
        let (a, b, c, d) = (&ids[0], &ids[1], &ids[2], &ids[3]);
        let op = who("operator", "");
        let s = make(&lib, &op, json!({"name": "Service"}));
        let items = |v: &Value| strs(&v["items"]);
        let it = |v: Value| ask(&lib, &op, kinds::SET_ITEMS, v);
        let v = it(json!({"id": s, "how": "add", "ids": [a, b]})).unwrap();
        assert_eq!(items(&v), vec![a.clone(), b.clone()]);
        let v = it(json!({"id": s, "how": "add", "ids": [c], "at": 0})).unwrap();
        assert_eq!(items(&v), vec![c.clone(), a.clone(), b.clone()]);
        let rev = v["rev"].as_u64().unwrap();
        let v = it(json!({"id": s, "how": "add", "ids": [a]})).unwrap();
        assert_eq!(
            (items(&v).len() as u64, v["rev"].as_u64().unwrap()),
            (3, rev),
            "not twice, no change"
        );
        // Moved together, in the order they have in the set.
        let v = it(json!({"id": s, "how": "move", "ids": [b, c], "at": 0})).unwrap();
        assert_eq!(items(&v), vec![c.clone(), b.clone(), a.clone()]);
        assert!(
            it(json!({"id": s, "how": "move", "ids": [d]}))
                .unwrap_err()
                .contains(d.as_str())
        );
        let v = it(json!({"id": s, "how": "remove", "ids": [b]})).unwrap();
        assert_eq!(items(&v), vec![c.clone(), a.clone()]);
        let v = it(json!({"id": s, "how": "set", "ids": [d, a, b]})).unwrap();
        assert_eq!(items(&v), vec![d.clone(), a.clone(), b.clone()]);
        let e = it(json!({"id": s, "how": "add", "ids": ["00000000000000aa"]})).unwrap_err();
        assert!(e.contains("00000000000000aa"));
        assert!(it(json!({"id": s, "how": "sort", "ids": []})).is_err());

        // An attached item isn't listed on its own, nor added.
        {
            let mut ix = lib.index.lock_ok();
            let mut e = ix.get(b).cloned().unwrap();
            e.attached_to = Some(a.clone());
            e.role = "subtitle".into();
            ix.put(e);
        }
        assert_eq!(items(&one(&lib, &op, &s)), vec![d.clone(), a.clone()]);
        assert!(
            it(json!({"id": s, "how": "add", "ids": [b]}))
                .unwrap_err()
                .contains("attached")
        );

        // Deleted to the trash: gone from the answer, kept; restored: back in its place.
        lib.delete(d, "test", None).unwrap();
        assert_eq!(items(&one(&lib, &op, &s)), vec![a.clone()]);
        assert!(lib.index.lock_ok().sets[&s].items.contains(d));
        // (A whole new list keeps what is hidden.)
        it(json!({"id": s, "how": "set", "ids": [a]})).unwrap();
        lib.restore(d).unwrap();
        assert_eq!(items(&one(&lib, &op, &s)), vec![d.clone(), a.clone()]);

        // An id merged into another answers as the item kept, once.
        it(json!({"id": s, "how": "add", "ids": [c]})).unwrap();
        {
            let mut ix = lib.index.lock_ok();
            ix.take(c);
            ix.put_alias(c, a);
        }
        assert_eq!(items(&one(&lib, &op, &s)), vec![d.clone(), a.clone()]);
        let v = it(json!({"id": s, "how": "set", "ids": [c, d]})).unwrap();
        assert_eq!(items(&v), vec![a.clone(), d.clone()]);
        assert!(
            !lib.index.lock_ok().sets[&s].items.contains(c),
            "kept as the item it is now"
        );

        // A change against an older rev: refused with the set as it is now.
        let now = one(&lib, &op, &s);
        let e = it(json!({"id": s, "how": "remove", "ids": [a], "rev": 1})).unwrap_err();
        let (head, body) = e.split_once(' ').unwrap();
        assert_eq!(head, index::CHANGED_ELSEWHERE);
        assert_eq!(serde_json::from_str::<Value>(body).unwrap(), now);
        let v =
            it(json!({"id": s, "how": "remove", "ids": [a], "rev": 1, "overwrite": true})).unwrap();
        assert_eq!(items(&v), vec![d.clone()]);
        it(json!({"id": s, "how": "add", "ids": [a], "rev": v["rev"]})).unwrap();

        // The feed.
        let t = told(&lib, &s);
        assert_eq!(
            (t[0]["what"].as_str(), t[0]["rev"].as_u64()),
            (Some("made"), Some(1))
        );
        assert_eq!(t[1]["what"], "items");
        assert_eq!(t[1]["rev"], 2);
        assert_eq!(strs(&t[1]["added"]), vec![a.clone(), b.clone()]);
        assert_eq!(strs(&t[2]["added"]), vec![c.clone()]);
        assert_eq!(t[3]["what"], "order");
        assert_eq!(strs(&t[3]["order"]), vec![c.clone(), b.clone(), a.clone()]);
        assert_eq!(strs(&t[4]["removed"]), vec![b.clone()]);
        for (n, e) in t.iter().enumerate() {
            assert_eq!(e["rev"], n as u64 + 1, "each change raises rev by one: {e}");
        }
        lib.close().unwrap();
    }

    #[test]
    fn deleting_a_set_moves_its_sets_up_or_takes_them_along() {
        let base = idn_common::testing::TempDir::new("lib-sets-delete");
        let (lib, ids, _) = library(&base);
        let op = who("operator", "");
        let top = make(&lib, &op, json!({"name": "Top"}));
        let mid = make(&lib, &op, json!({"name": "Mid", "parent": top}));
        let low = make(&lib, &op, json!({"name": "Low", "parent": mid}));
        let side = make(&lib, &op, json!({"name": "Side", "parent": top}));
        ask(
            &lib,
            &op,
            kinds::SET_ITEMS,
            json!({"id": mid, "how": "add", "ids": [ids[0]]}),
        )
        .unwrap();
        let v = ask(&lib, &op, kinds::SET_DELETE, json!({"id": mid})).unwrap();
        assert_eq!(strs(&v["deleted"]), vec![mid.clone()]);
        assert_eq!(
            strs(&one(&lib, &op, &top)["children"]),
            vec![low.clone(), side.clone()]
        );
        assert_eq!(one(&lib, &op, &low)["parent"], json!(top));
        assert!(lib.index.lock_ok().get(&ids[0]).is_some(), "items stay");
        let t = told(&lib, &mid);
        assert_eq!(t.last().unwrap()["what"], "deleted");
        assert_eq!(told(&lib, &low).last().unwrap()["what"], "moved");
        assert_eq!(told(&lib, &top).last().unwrap()["what"], "order");
        // A top-level set's sets go to the top level, in its place.
        let first = make(&lib, &op, json!({"name": "First", "at": 0}));
        ask(&lib, &op, kinds::SET_DELETE, json!({"id": top})).unwrap();
        let all = ask(&lib, &op, kinds::SETS, json!({})).unwrap();
        assert_eq!(
            strs(&all["top"]),
            vec![first.clone(), low.clone(), side.clone()]
        );
        // With its sets: the whole branch, unless one is another's.
        let x = make(&lib, &op, json!({"name": "X"}));
        let y = make(&lib, &op, json!({"name": "Y", "parent": x}));
        let z = make(
            &lib,
            &op,
            json!({"name": "Z", "parent": y, "holder": "show-app"}),
        );
        let e = ask(
            &lib,
            &op,
            kinds::SET_DELETE,
            json!({"id": x, "with_children": true}),
        );
        assert!(e.unwrap_err().contains("owned by"));
        let v = ask(
            &lib,
            &op,
            kinds::SET_DELETE,
            json!({"id": x, "with_children": true, "holder": "show-app"}),
        )
        .unwrap();
        assert_eq!(strs(&v["deleted"]), vec![x.clone(), y.clone(), z.clone()]);
        let all = ask(&lib, &op, kinds::SETS, json!({})).unwrap();
        assert_eq!(all["sets"].as_array().unwrap().len(), 3);
        assert_eq!(strs(&all["top"]), vec![first, low, side]);
        lib.close().unwrap();
    }

    #[test]
    fn sets_survive_a_close_and_open() {
        let base = idn_common::testing::TempDir::new("lib-sets-reopen");
        let (lib, ids, dir) = library(&base);
        let op = who("operator", "ann");
        let s = make(&lib, &op, json!({"name": "Kept", "holder": "show-app"}));
        let r = make(
            &lib,
            &who("admin", ""),
            json!({"name": "Ruled", "rights": {"see": ["viewer"], "edit": ["ann"]}, "at": 0}),
        );
        make(
            &lib,
            &op,
            json!({"name": "Child", "parent": s, "holder": "show-app"}),
        );
        ask(
            &lib,
            &op,
            kinds::SET_ITEMS,
            json!({"id": s, "holder": "show-app", "how": "set", "ids": [ids[2], ids[0]]}),
        )
        .unwrap();
        let before = ask(&lib, &op, kinds::SETS, json!({})).unwrap();
        lib.close().unwrap();
        let lib = LibraryServer::open(&dir, "Sets").unwrap();
        let after = ask(&lib, &op, kinds::SETS, json!({})).unwrap();
        assert_eq!(after, before);
        assert_eq!(strs(&after["top"])[0], r);
        assert_eq!(
            strs(&one(&lib, &op, &s)["items"]),
            vec![ids[2].clone(), ids[0].clone()]
        );
        lib.close().unwrap();
    }

    /// An overwrite of a newer revision keeps the set as it was, as a version (seen only by
    /// those who may see the set); one over the revision it saw, or that changes nothing,
    /// keeps none. Given back (by its owner holder or an administrator, never a viewer),
    /// its name, items and rights return, what it replaced kept in turn. The versions
    /// survive a close and an open; once the set is gone, giving one back is refused.
    #[test]
    fn an_overwritten_set_comes_back_from_its_version() {
        let base = idn_common::testing::TempDir::new("lib-sets-replaced");
        let (lib, ids, dir) = library(&base);
        let (a, b, c) = (&ids[0], &ids[1], &ids[2]);
        let (admin, ann, bob, viewer) = (
            who("admin", ""),
            who("operator", "ann"),
            who("operator", "bob"),
            who("viewer", "val"),
        );
        let s = make(
            &lib,
            &admin,
            json!({"name": "Service", "holder": "show-app",
                "rights": {"see": ["operator"], "edit": ["ann", "bob"]}}),
        );
        ask(
            &lib,
            &ann,
            kinds::SET_ITEMS,
            json!({"id": s, "holder": "show-app", "how": "add", "ids": [a, b]}),
        )
        .unwrap();
        let seen = one(&lib, &ann, &s)["rev"].as_u64().unwrap();
        let versions = |lib: &LibraryServer, w: &Caller| -> Vec<Value> {
            lib.replaced(w, Some(s.as_str()))["versions"]
                .as_array()
                .unwrap()
                .clone()
        };
        // Over the revision it saw: nothing kept.
        ask(
            &lib,
            &ann,
            kinds::SET_CHANGE,
            json!({"id": s, "holder": "show-app", "name": "Service 2", "rev": seen,
                "overwrite": true}),
        )
        .unwrap();
        assert!(versions(&lib, &admin).is_empty());
        // Over a newer one: kept, for a rename and for its items.
        ask(
            &lib,
            &bob,
            kinds::SET_CHANGE,
            json!({"id": s, "holder": "show-app", "name": "Changed", "rev": seen,
                "overwrite": true}),
        )
        .unwrap();
        ask(
            &lib,
            &bob,
            kinds::SET_ITEMS,
            json!({"id": s, "holder": "show-app", "how": "set", "ids": [c], "rev": seen,
                "overwrite": true}),
        )
        .unwrap();
        // (One that changes nothing keeps nothing.)
        ask(
            &lib,
            &bob,
            kinds::SET_ITEMS,
            json!({"id": s, "holder": "show-app", "how": "add", "ids": [c], "rev": seen,
                "overwrite": true}),
        )
        .unwrap();
        let v = versions(&lib, &ann);
        assert_eq!(v.len(), 2);
        assert!(
            v.iter()
                .all(|r| r["what"] == "set" && r["of"] == json!(s) && r["by"] == "bob")
        );
        // A set the caller may not see: none of its versions.
        assert!(versions(&lib, &viewer).is_empty());

        // Given back: only with its holder (or by an administrator); never by a viewer;
        // not over a newer revision.
        let first = v.iter().find(|r| r["was"]["name"] == "Service 2").unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let e = lib
            .replaced_restore(&bob, &first, Rev::default(), None)
            .unwrap_err();
        assert!(e.contains("owned by"), "{e}");
        assert!(
            lib.replaced_restore(&viewer, &first, Rev::default(), Some("show-app"))
                .is_err()
        );
        let e = lib
            .replaced_restore(&bob, &first, Rev::seen(seen), Some("show-app"))
            .unwrap_err();
        assert!(e.starts_with(index::CHANGED_ELSEWHERE), "{e}");
        let now = lib
            .replaced_restore(&bob, &first, Rev::default(), Some("show-app"))
            .unwrap();
        assert_eq!(now["name"], "Service 2");
        assert_eq!(strs(&now["items"]), vec![a.clone(), b.clone()]);
        assert_eq!(now["rights"]["edit"], json!(["ann", "bob"]));
        assert_eq!(now["holder"], "show-app");
        assert_eq!(told(&lib, &s).last().unwrap()["what"], "restored");
        // What it replaced kept in turn; the version given back no longer kept.
        let v = versions(&lib, &ann);
        assert_eq!(v.len(), 2);
        assert!(v.iter().all(|r| r["id"] != json!(first)));
        assert!(
            v.iter()
                .any(|r| r["was"]["name"] == "Changed" && strs(&r["was"]["items"]) == [c.clone()])
        );

        // Kept through a close and an open.
        let before = versions(&lib, &admin);
        lib.close().unwrap();
        let lib = LibraryServer::open(&dir, "Sets").unwrap();
        assert_eq!(versions(&lib, &admin), before);
        // The set gone: its versions shown only to an administrator, and none given back.
        ask(&lib, &admin, kinds::SET_DELETE, json!({"id": s})).unwrap();
        assert!(versions(&lib, &ann).is_empty());
        assert_eq!(versions(&lib, &admin).len(), 2);
        let left = before[0]["id"].as_str().unwrap().to_owned();
        let e = lib
            .replaced_restore(&admin, &left, Rev::default(), None)
            .unwrap_err();
        assert!(e.contains("no longer"), "{e}");
        lib.close().unwrap();
    }

    fn id_of(v: &Value) -> String {
        v["id"].as_str().unwrap().to_owned()
    }

    /// The ids in list `k` of set answer `v`'s layout.
    fn list(v: &Value, k: &str) -> Vec<String> {
        strs(&v["layout"][k])
    }

    fn folder(lib: &LibraryServer, w: &Caller, set: &str, name: &str, parent: &str) -> String {
        id_of(
            &ask(
                lib,
                w,
                kinds::SET_FOLDER_MAKE,
                json!({"set": set, "name": name, "parent": parent}),
            )
            .unwrap(),
        )
    }

    fn entry(lib: &LibraryServer, w: &Caller, v: Value) -> String {
        id_of(&ask(lib, w, kinds::SET_ENTRY_MAKE, v).unwrap())
    }

    /// Set `s` as `w` sees it, checked whole: each id of its entries, folders and media
    /// items in exactly one list of its layout, nothing else there, a list for each
    /// folder, and its items the layout's media items walked in order.
    fn whole(lib: &LibraryServer, w: &Caller, s: &str) -> Value {
        let v = one(lib, w, s);
        let ids = |k: &str| -> Vec<String> {
            v[k].as_array()
                .unwrap()
                .iter()
                .map(|x| x["id"].as_str().unwrap().to_owned())
                .collect()
        };
        let (entries, folders, items) = (ids("entries"), ids("folders"), strs(&v["items"]));
        let mut all: Vec<String> = v["layout"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(strs)
            .collect();
        let n = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), n, "each id once: {v}");
        let mut want: Vec<String> = entries
            .iter()
            .chain(&folders)
            .chain(&items)
            .cloned()
            .collect();
        want.sort();
        assert_eq!(all, want, "{v}");
        for f in &folders {
            assert!(v["layout"][f.as_str()].is_array(), "a list for {f}: {v}");
        }
        let mut walked = Vec::new();
        let mut todo = vec![list(&v, "")];
        while let Some(l) = todo.last_mut() {
            if l.is_empty() {
                todo.pop();
                continue;
            }
            let x = l.remove(0);
            if folders.contains(&x) {
                todo.push(list(&v, &x));
            } else if items.contains(&x) {
                walked.push(x);
            }
        }
        assert_eq!(walked, items, "items in layout order: {v}");
        v
    }

    /// Entries: made (at a place, in a folder), answered in layout order, changed (a stale
    /// `rev` refused with the entry as it is now; overwritten, the set as it was kept as a
    /// version; one that changes nothing raises nothing), deleted (their items stay); the
    /// refusals (kind, name, data, item, folder, rights, owner); the feed; `set_entries`
    /// and `sets` by kind.
    #[test]
    fn entries_are_made_changed_and_deleted() {
        let base = idn_common::testing::TempDir::new("lib-sets-entries");
        let (lib, ids, _) = library(&base);
        let (a, b) = (&ids[0], &ids[1]);
        let (op, viewer) = (who("operator", "ann"), who("viewer", "val"));
        let s = make(&lib, &op, json!({"name": "Sunday"}));
        let v = ask(
            &lib,
            &op,
            kinds::SET_ENTRY_MAKE,
            json!({"set": s, "kind": "presentation", "name": " Welcome ", "item": a,
                "data": {"slides": 12}}),
        )
        .unwrap();
        assert_eq!(
            (&v["name"], &v["kind"], &v["item"], &v["data"], &v["rev"]),
            (
                &json!("Welcome"),
                &json!("presentation"),
                &json!(a),
                &json!({"slides": 12}),
                &json!(1)
            )
        );
        assert!(v.get("missing").is_none());
        let p1 = id_of(&v);
        assert!(index::is_id(&p1));
        let p2 = entry(
            &lib,
            &op,
            json!({"set": s, "kind": "playlist", "name": "Songs", "at": 0}),
        );
        let music = folder(&lib, &op, &s, "Music", "");
        let p3 = entry(
            &lib,
            &op,
            json!({"set": s, "kind": "playlist", "name": "Hymns", "folder": music}),
        );
        let set = whole(&lib, &op, &s);
        assert_eq!(list(&set, ""), [p2.clone(), p1.clone(), music.clone()]);
        assert_eq!(list(&set, &music), std::slice::from_ref(&p3));
        assert!(
            strs(&set["items"]).is_empty(),
            "an entry's item isn't one of the set's items"
        );
        let order: Vec<String> = set["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(id_of)
            .collect();
        assert_eq!(order, [p2.clone(), p1.clone(), p3.clone()]);

        // Refused.
        let mut deep = json!(1);
        for _ in 0..=index::MAX_DATA_DEPTH {
            deep = json!([deep]);
        }
        for (bad, why) in [
            (json!({"set": s, "kind": "Show", "name": "x"}), "kind"),
            (json!({"set": s, "kind": "", "name": "x"}), "kind"),
            (
                json!({"set": s, "kind": "k".repeat(33), "name": "x"}),
                "kind",
            ),
            (json!({"set": s, "kind": "show", "name": "  "}), "name"),
            (
                json!({"set": s, "kind": "show", "name": "x".repeat(201)}),
                "name",
            ),
            (
                json!({"set": s, "kind": "show", "name": "x", "data": "x".repeat(index::MAX_DATA)}),
                "data",
            ),
            (
                json!({"set": s, "kind": "show", "name": "x", "data": deep}),
                "data",
            ),
            (
                json!({"set": s, "kind": "show", "name": "x", "item": "00000000000000aa"}),
                "no such item",
            ),
            (
                json!({"set": s, "kind": "show", "name": "x", "folder": "00000000000000aa"}),
                "no such folder",
            ),
            (
                json!({"set": "00000000000000aa", "kind": "show", "name": "x"}),
                NO_SUCH_SET,
            ),
        ] {
            let e = ask(&lib, &op, kinds::SET_ENTRY_MAKE, bad.clone()).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
        let e = ask(
            &lib,
            &viewer,
            kinds::SET_ENTRY_MAKE,
            json!({"set": s, "kind": "show", "name": "x"}),
        )
        .unwrap_err();
        assert!(e.contains("not allowed"), "{e}");
        let owned = make(&lib, &op, json!({"name": "Owned", "holder": "show-app"}));
        let e = ask(
            &lib,
            &op,
            kinds::SET_ENTRY_MAKE,
            json!({"set": owned, "kind": "show", "name": "x"}),
        )
        .unwrap_err();
        assert!(e.contains("owned by show-app"), "{e}");
        entry(
            &lib,
            &op,
            json!({"set": owned, "holder": "show-app", "kind": "show", "name": "x"}),
        );

        // Changed.
        let change = |v: Value| ask(&lib, &op, kinds::SET_ENTRY_CHANGE, v);
        let v = change(json!({"set": s, "id": p1, "rev": 1, "name": "Welcome 2", "data": null}))
            .unwrap();
        assert_eq!((&v["name"], &v["rev"]), (&json!("Welcome 2"), &json!(2)));
        assert!(v.get("data").is_none() && v["item"] == json!(a));
        let v = change(json!({"set": s, "id": p1, "item": b, "kind": "deck"})).unwrap();
        assert_eq!(
            (&v["item"], &v["kind"], &v["rev"]),
            (&json!(b), &json!("deck"), &json!(3))
        );
        let now = v.clone();
        // (Against an older rev: refused with the entry as it is now.)
        let e = change(json!({"set": s, "id": p1, "rev": 1, "name": "Old"})).unwrap_err();
        let (head, body) = e.split_once(' ').unwrap();
        assert_eq!(head, index::CHANGED_ELSEWHERE);
        assert_eq!(serde_json::from_str::<Value>(body).unwrap(), now);
        assert!(
            lib.replaced(&op, Some(s.as_str()))["versions"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        // (Overwritten: the set as it was kept as a version.)
        let v = change(
            json!({"set": s, "id": p1, "rev": 1, "overwrite": true, "name": "Old",
            "item": null}),
        )
        .unwrap();
        assert_eq!((&v["name"], &v["rev"]), (&json!("Old"), &json!(4)));
        assert!(v.get("item").is_none());
        let kept = lib.replaced(&op, Some(s.as_str()))["versions"].clone();
        assert_eq!(kept.as_array().unwrap().len(), 1);
        assert!(
            kept[0]["was"]["entries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|e| e["name"] == "Welcome 2")
        );
        // (Nothing changed: nothing raised.)
        let rev = one(&lib, &op, &s)["rev"].clone();
        let v = change(json!({"set": s, "id": p1, "name": "Old"})).unwrap();
        assert_eq!(v["rev"], 4);
        assert_eq!(one(&lib, &op, &s)["rev"], rev);
        for (bad, why) in [
            (json!({"set": s, "id": p1, "kind": "Bad"}), "kind"),
            (json!({"set": s, "id": p1, "name": ""}), "name"),
            (
                json!({"set": s, "id": p1, "item": "00000000000000aa"}),
                "no such item",
            ),
            (
                json!({"set": s, "id": "00000000000000aa", "name": "x"}),
                "no such entry",
            ),
        ] {
            let e = change(bad.clone()).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }

        // By kind.
        let only = ask(
            &lib,
            &op,
            kinds::SET_ENTRIES,
            json!({"set": s, "kinds": ["playlist"]}),
        )
        .unwrap();
        let got: Vec<String> = only["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(id_of)
            .collect();
        assert_eq!(got, [p2.clone(), p3.clone()]);
        let top = ask(
            &lib,
            &viewer,
            kinds::SET_ENTRIES,
            json!({"set": s, "folder": ""}),
        )
        .unwrap();
        let got: Vec<String> = top["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(id_of)
            .collect();
        assert_eq!(got, [p2.clone(), p1.clone()]);
        let inside = ask(
            &lib,
            &op,
            kinds::SET_ENTRIES,
            json!({"set": s, "folder": music}),
        )
        .unwrap();
        assert_eq!(inside["entries"][0]["id"], json!(p3));
        assert!(
            ask(
                &lib,
                &op,
                kinds::SET_ENTRIES,
                json!({"set": s, "folder": "00000000000000aa"})
            )
            .is_err()
        );
        let v = ask(&lib, &op, kinds::SETS, json!({"id": s, "kinds": ["deck"]})).unwrap();
        assert_eq!(
            (v["entries"].as_array().unwrap().len(), &v["entries_all"]),
            (1, &json!(3))
        );
        assert_eq!(v["entries"][0]["id"], json!(p1));

        // Deleted: all or nothing; their items stay.
        let del = |v: Value| ask(&lib, &op, kinds::SET_ENTRY_DELETE, v);
        let e = del(json!({"set": s, "ids": [p2, "00000000000000aa"]})).unwrap_err();
        assert!(e.contains("00000000000000aa"), "{e}");
        assert_eq!(one(&lib, &op, &s)["entries"].as_array().unwrap().len(), 3);
        let v = del(json!({"set": s, "ids": [p2, p3, p2]})).unwrap();
        assert_eq!(strs(&v["deleted"]), [p2.clone(), p3.clone()]);
        let set = whole(&lib, &op, &s);
        assert_eq!(list(&set, ""), [p1.clone(), music.clone()]);
        assert!(list(&set, &music).is_empty());
        assert!(lib.index.lock_ok().get(a).is_some());

        // The feed: entries added, changed, removed; each change its own rev.
        let t: Vec<Value> = told(&lib, &s)
            .into_iter()
            .filter(|e| e["what"] == "entries")
            .collect();
        assert_eq!(strs(&t[0]["added"]), std::slice::from_ref(&p1));
        assert!(strs(&t[0]["removed"]).is_empty() && strs(&t[0]["changed"]).is_empty());
        assert!(t.iter().all(|e| e.get("conflicts").is_none()));
        let last = t.last().unwrap();
        assert_eq!(strs(&last["removed"]), [p2.clone(), p3.clone()]);
        let all = told(&lib, &s);
        for (n, e) in all.iter().enumerate() {
            assert_eq!(e["rev"], n as u64 + 1, "each change raises rev by one: {e}");
        }
        lib.close().unwrap();
    }

    /// Two entries changed at once (the sync makes the second, `conflict_of` the first):
    /// told as `conflicts`; changing either ends it, on both; so does deleting one.
    #[test]
    fn a_pair_of_entries_ends_with_a_change_or_a_delete() {
        let base = idn_common::testing::TempDir::new("lib-sets-conflicts");
        let (lib, _, _) = library(&base);
        let op = who("operator", "");
        let s = make(&lib, &op, json!({"name": "Sunday"}));
        let mk = |n: &str| entry(&lib, &op, json!({"set": s, "kind": "show", "name": n}));
        let (p1, p2, p3) = (mk("one"), mk("two"), mk("three"));
        let pair = |second: &str, first: &str| {
            let mut ix = lib.index.lock_ok();
            let x = ix.sets.get_mut(&s).unwrap();
            x.entries.get_mut(second).unwrap().conflict_of = Some(first.to_owned());
            let rev = ix.set_raise(&s);
            ix.set_tell_entries(&s, rev, &[second.to_owned()], &[], &[]);
        };
        let conflict_of = |e: &str| lib.index.lock_ok().sets[&s].entries[e].conflict_of.clone();
        let last = || told(&lib, &s).last().unwrap().clone();
        pair(&p2, &p1);
        assert_eq!(strs(&last()["conflicts"]), std::slice::from_ref(&p2));
        assert_eq!(one(&lib, &op, &s)["entries"][1]["conflict_of"], json!(p1));
        // The first changed: the second's pairing ends too.
        let rev2 = lib.index.lock_ok().sets[&s].entries[&p2].rev;
        ask(
            &lib,
            &op,
            kinds::SET_ENTRY_CHANGE,
            json!({"set": s, "id": p1, "name": "one!"}),
        )
        .unwrap();
        assert_eq!(conflict_of(&p2), None);
        assert_eq!(lib.index.lock_ok().sets[&s].entries[&p2].rev, rev2 + 1);
        assert_eq!(strs(&last()["changed"]), [p1.clone(), p2.clone()]);
        // The second changed, even to nothing new: it ends.
        pair(&p3, &p1);
        let v = ask(
            &lib,
            &op,
            kinds::SET_ENTRY_CHANGE,
            json!({"set": s, "id": p3}),
        )
        .unwrap();
        assert!(v.get("conflict_of").is_none());
        assert_eq!(conflict_of(&p3), None);
        // One deleted: the other's ends.
        pair(&p3, &p1);
        ask(
            &lib,
            &op,
            kinds::SET_ENTRY_DELETE,
            json!({"set": s, "ids": [p1]}),
        )
        .unwrap();
        assert_eq!(conflict_of(&p3), None);
        let l = last();
        assert_eq!(
            (strs(&l["removed"]), strs(&l["changed"])),
            (vec![p1.clone()], vec![p3.clone()])
        );
        lib.close().unwrap();
    }

    /// The layout holds every entry, folder and media item once through every change of
    /// the set's items: new ones at the top's end (or in the folder `add` names), the
    /// order asked for kept inside each folder, removed ones gone; `items` the layout's
    /// walk. A set with no entries and no folders: its layout is its items.
    #[test]
    fn set_items_keep_the_layout_whole() {
        let base = idn_common::testing::TempDir::new("lib-sets-layout-items");
        let (lib, ids, _) = library(&base);
        let (a, b, c, d) = (&ids[0], &ids[1], &ids[2], &ids[3]);
        let op = who("operator", "");
        let plain = make(&lib, &op, json!({"name": "Plain"}));
        let v = ask(
            &lib,
            &op,
            kinds::SET_ITEMS,
            json!({"id": plain, "how": "set", "ids": [c, a]}),
        )
        .unwrap();
        assert_eq!(v["layout"], json!({"": [c, a]}));
        assert!(v["entries"].as_array().unwrap().is_empty());
        assert!(v["folders"].as_array().unwrap().is_empty());

        let s = make(&lib, &op, json!({"name": "Service"}));
        let e = entry(
            &lib,
            &op,
            json!({"set": s, "kind": "show", "name": "Welcome"}),
        );
        let f = folder(&lib, &op, &s, "Songs", "");
        let it = |v: Value| ask(&lib, &op, kinds::SET_ITEMS, v).unwrap();
        it(json!({"id": s, "how": "add", "ids": [a, b]}));
        let v = whole(&lib, &op, &s);
        assert_eq!(list(&v, ""), [e.clone(), f.clone(), a.clone(), b.clone()]);
        // Into a folder: walked where the folder stands.
        it(json!({"id": s, "how": "add", "ids": [c], "folder": f}));
        let v = whole(&lib, &op, &s);
        assert_eq!(list(&v, &f), std::slice::from_ref(c));
        assert_eq!(strs(&v["items"]), [c.clone(), a.clone(), b.clone()]);
        let at = v["layout_at"].as_u64().unwrap();
        // Moved inside the folder.
        ask(
            &lib,
            &op,
            kinds::SET_LAYOUT,
            json!({"set": s, "move": [a], "to": f}),
        )
        .unwrap();
        it(json!({"id": s, "how": "move", "ids": [c], "at": 1}));
        let v = whole(&lib, &op, &s);
        assert_eq!(list(&v, &f), [a.clone(), c.clone()]);
        it(json!({"id": s, "how": "move", "ids": [c], "at": 0}));
        let v = whole(&lib, &op, &s);
        assert_eq!(list(&v, &f), [c.clone(), a.clone()]);
        assert_eq!(list(&v, ""), [e.clone(), f.clone(), b.clone()]);
        assert!(v["layout_at"].as_u64().unwrap() > at, "an order changed");
        // Removed: gone from the layout.
        it(json!({"id": s, "how": "remove", "ids": [a]}));
        let v = whole(&lib, &op, &s);
        assert_eq!(list(&v, &f), std::slice::from_ref(c));
        // A whole new list: each stays in its folder, a new one at the top.
        it(json!({"id": s, "how": "set", "ids": [d, b, c]}));
        let v = whole(&lib, &op, &s);
        assert_eq!(list(&v, ""), [e.clone(), f.clone(), d.clone(), b.clone()]);
        assert_eq!(list(&v, &f), std::slice::from_ref(c));
        assert_eq!(strs(&v["items"]), [c.clone(), d.clone(), b.clone()]);
        // A trashed item: out of the answer, kept in its place.
        lib.delete(d, "test", None).unwrap();
        let v = whole(&lib, &op, &s);
        assert_eq!(list(&v, ""), [e.clone(), f.clone(), b.clone()]);
        lib.restore(d).unwrap();
        let v = whole(&lib, &op, &s);
        assert_eq!(list(&v, ""), [e.clone(), f.clone(), d.clone(), b.clone()]);
        // Refused: a folder that isn't one; too many with the entries counted.
        let r = ask(
            &lib,
            &op,
            kinds::SET_ITEMS,
            json!({"id": s, "how": "add", "ids": [a], "folder": "00000000000000aa"}),
        );
        assert!(r.unwrap_err().contains("no such folder"));
        {
            let mut ix = lib.index.lock_ok();
            let x = ix.sets.get_mut(&s).unwrap();
            for n in 0..MAX_SET_ITEMS - 4 {
                let id = format!("{n:016x}");
                x.entries.insert(
                    id.clone(),
                    SetEntry {
                        id,
                        kind: "show".into(),
                        name: "x".into(),
                        ..Default::default()
                    },
                );
            }
            x.settle();
        }
        let r = ask(
            &lib,
            &op,
            kinds::SET_ITEMS,
            json!({"id": s, "how": "add", "ids": [a]}),
        );
        assert!(r.unwrap_err().contains("at most"));
        let r = ask(
            &lib,
            &op,
            kinds::SET_ENTRY_MAKE,
            json!({"set": s, "kind": "show", "name": "one too many"}),
        );
        assert!(r.unwrap_err().contains("at most"));
        lib.close().unwrap();
    }

    /// Folders: made, renamed, nested at most `MAX_SET_FOLDER_DEPTH` deep and
    /// `MAX_SET_FOLDERS` in a set; deleted with what they hold moving up in their place,
    /// or with it (entries and folders deleted, media items out of the set).
    #[test]
    fn folders_are_made_renamed_and_deleted_both_ways() {
        let base = idn_common::testing::TempDir::new("lib-sets-folders");
        let (lib, ids, _) = library(&base);
        let (a, b, c) = (&ids[0], &ids[1], &ids[2]);
        let (op, viewer) = (who("operator", "ann"), who("viewer", ""));
        let s = make(&lib, &op, json!({"name": "Service"}));
        let f = folder(&lib, &op, &s, "Songs", "");
        let g = folder(&lib, &op, &s, "Slow", &f);
        let e1 = entry(
            &lib,
            &op,
            json!({"set": s, "kind": "show", "name": "One", "folder": f}),
        );
        let e2 = entry(
            &lib,
            &op,
            json!({"set": s, "kind": "show", "name": "Two", "folder": g}),
        );
        let it = |v: Value| ask(&lib, &op, kinds::SET_ITEMS, v).unwrap();
        it(json!({"id": s, "how": "add", "ids": [a]}));
        it(json!({"id": s, "how": "add", "ids": [b], "folder": f}));
        it(json!({"id": s, "how": "add", "ids": [c], "folder": g}));
        let v = whole(&lib, &op, &s);
        assert_eq!(list(&v, ""), [f.clone(), a.clone()]);
        assert_eq!(list(&v, &f), [g.clone(), e1.clone(), b.clone()]);
        assert_eq!(list(&v, &g), [e2.clone(), c.clone()]);
        let fs = v["folders"].as_array().unwrap();
        assert_eq!(fs[1]["parent"], json!(f));
        assert!(fs[0].get("parent").is_none());

        // Renamed; refused.
        let r = ask(
            &lib,
            &op,
            kinds::SET_FOLDER_CHANGE,
            json!({"set": s, "id": g, "name": "Quiet"}),
        )
        .unwrap();
        assert_eq!(r["name"], "Quiet");
        assert_eq!(told(&lib, &s).last().unwrap()["what"], "layout");
        for (kind, bad, why) in [
            (
                kinds::SET_FOLDER_CHANGE,
                json!({"set": s, "id": g, "name": " "}),
                "name",
            ),
            (
                kinds::SET_FOLDER_CHANGE,
                json!({"set": s, "id": "00000000000000aa", "name": "x"}),
                "no such folder",
            ),
            (
                kinds::SET_FOLDER_MAKE,
                json!({"set": s, "name": "x", "parent": "00000000000000aa"}),
                "no such folder",
            ),
            (
                kinds::SET_FOLDER_MAKE,
                json!({"set": s, "name": "x".repeat(201)}),
                "name",
            ),
            (
                kinds::SET_FOLDER_DELETE,
                json!({"set": s, "id": "00000000000000aa"}),
                "no such folder",
            ),
        ] {
            let e = ask(&lib, &op, kind, bad.clone()).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
        let e = ask(
            &lib,
            &viewer,
            kinds::SET_FOLDER_MAKE,
            json!({"set": s, "name": "x"}),
        )
        .unwrap_err();
        assert!(e.contains("not allowed"), "{e}");

        // At most so deep.
        let mut chain = vec![folder(&lib, &op, &s, "level 1", "")];
        for n in 2..=MAX_SET_FOLDER_DEPTH {
            let p = chain.last().unwrap().clone();
            chain.push(folder(&lib, &op, &s, &format!("level {n}"), &p));
        }
        let e = ask(
            &lib,
            &op,
            kinds::SET_FOLDER_MAKE,
            json!({"set": s, "name": "too deep", "parent": chain.last().unwrap()}),
        )
        .unwrap_err();
        assert!(e.contains("levels deep"), "{e}");
        whole(&lib, &op, &s);

        // Deleted: what it holds moves up, in its place.
        let v = ask(
            &lib,
            &op,
            kinds::SET_FOLDER_DELETE,
            json!({"set": s, "id": g}),
        )
        .unwrap();
        assert_eq!(strs(&v["deleted"]), std::slice::from_ref(&g));
        assert!(strs(&v["removed"]).is_empty());
        let v = whole(&lib, &op, &s);
        assert_eq!(list(&v, &f), [e2.clone(), c.clone(), e1.clone(), b.clone()]);
        assert!(v["layout"].get(g.as_str()).is_none());
        // With what it holds: its entries and folders deleted, its media items out of the
        // set (still in the library).
        let h = folder(&lib, &op, &s, "Inner", &f);
        ask(
            &lib,
            &op,
            kinds::SET_LAYOUT,
            json!({"set": s, "move": [e2, c], "to": h}),
        )
        .unwrap();
        let seq = lib.index.lock_ok().seq();
        let v = ask(
            &lib,
            &op,
            kinds::SET_FOLDER_DELETE,
            json!({"set": s, "id": f, "with_contents": true}),
        )
        .unwrap();
        let mut deleted = strs(&v["deleted"]);
        deleted.sort();
        let mut want = vec![f.clone(), h.clone(), e1.clone(), e2.clone()];
        want.sort();
        assert_eq!(deleted, want);
        let mut removed = strs(&v["removed"]);
        removed.sort();
        let mut want = vec![b.clone(), c.clone()];
        want.sort();
        assert_eq!(removed, want);
        let v = whole(&lib, &op, &s);
        assert_eq!(strs(&v["items"]), std::slice::from_ref(a));
        assert!(v["entries"].as_array().unwrap().is_empty());
        assert!(lib.index.lock_ok().get(b).is_some() && lib.index.lock_ok().get(c).is_some());
        let whats: Vec<Value> = told(&lib, &s)
            .into_iter()
            .filter(|e| e["seq"].as_u64().unwrap() > seq)
            .map(|e| e["what"].clone())
            .collect();
        assert_eq!(whats, [json!("layout"), json!("entries"), json!("items")]);

        // At most so many.
        {
            let mut ix = lib.index.lock_ok();
            let x = ix.sets.get_mut(&s).unwrap();
            for n in x.folders.len()..MAX_SET_FOLDERS {
                let id = format!("{:016x}", 0xf000_0000u64 + n as u64);
                x.folders.insert(
                    id.clone(),
                    SetFolder {
                        id,
                        name: "x".into(),
                        parent: None,
                    },
                );
            }
            x.settle();
        }
        let e = ask(
            &lib,
            &op,
            kinds::SET_FOLDER_MAKE,
            json!({"set": s, "name": "one too many"}),
        )
        .unwrap_err();
        assert!(e.contains("at most"), "{e}");
        lib.close().unwrap();
    }

    /// `set_layout`: moves (a folder never into itself or a folder in it, nor deeper than
    /// allowed) and a list given whole (all it shows, nothing else); the change stamped
    /// with when and by whom; one sent having seen an older layout still holds, and says
    /// which layout it replaced, in its answer and on the feed.
    #[test]
    fn set_layout_moves_orders_and_says_what_it_replaced() {
        let base = idn_common::testing::TempDir::new("lib-sets-layout");
        let (lib, ids, _) = library(&base);
        let (a, b, c) = (&ids[0], &ids[1], &ids[2]);
        let (ann, bob) = (who("operator", "ann"), who("operator", "bob"));
        let s = make(&lib, &ann, json!({"name": "Service"}));
        let f = folder(&lib, &ann, &s, "Songs", "");
        let g = folder(&lib, &ann, &s, "Slow", &f);
        let e = entry(
            &lib,
            &ann,
            json!({"set": s, "kind": "show", "name": "Welcome"}),
        );
        ask(
            &lib,
            &ann,
            kinds::SET_ITEMS,
            json!({"id": s, "how": "add", "ids": [a, b, c]}),
        )
        .unwrap();
        let lay = |w: &Caller, v: Value| ask(&lib, w, kinds::SET_LAYOUT, v);

        // Never into itself or a folder in it; unknown ids and folders refused.
        for to in [&f, &g] {
            let r = lay(&ann, json!({"set": s, "move": [f], "to": to}));
            assert!(r.unwrap_err().contains("itself"));
        }
        let r = lay(
            &ann,
            json!({"set": s, "move": ["00000000000000aa"], "to": ""}),
        );
        assert!(r.unwrap_err().contains("00000000000000aa"));
        let r = lay(
            &ann,
            json!({"set": s, "move": [a], "to": "00000000000000aa"}),
        );
        assert!(r.unwrap_err().contains("no such folder"));
        assert!(lay(&ann, json!({"set": s})).is_err());
        // Not deeper than allowed, the moved branch counted whole.
        let mut chain = vec![folder(&lib, &ann, &s, "level 1", "")];
        for n in 2..MAX_SET_FOLDER_DEPTH {
            let p = chain.last().unwrap().clone();
            chain.push(folder(&lib, &ann, &s, &format!("level {n}"), &p));
        }
        let r = lay(
            &ann,
            json!({"set": s, "move": [f], "to": chain.last().unwrap()}),
        );
        assert!(r.unwrap_err().contains("levels deep"));

        // Moved, in the order given, at a place.
        let v = lay(&ann, json!({"set": s, "move": [c, e], "to": g})).unwrap();
        assert_eq!(list(&v, &g), [c.clone(), e.clone()]);
        let v = lay(&ann, json!({"set": s, "move": [b], "to": g, "at": 1})).unwrap();
        assert_eq!(list(&v, &g), [c.clone(), b.clone(), e.clone()]);
        assert_eq!(strs(&v["items"]), [c.clone(), b.clone(), a.clone()]);
        assert_eq!(v["layout_by"], json!({"user": "ann"}));
        let v = whole(&lib, &ann, &s);
        // A list given whole.
        let r = lay(&ann, json!({"set": s, "folder": g, "order": [e, c]}));
        assert!(r.unwrap_err().contains("every id"));
        let r = lay(&ann, json!({"set": s, "folder": g, "order": [e, c, b, a]}));
        assert!(r.unwrap_err().contains("every id"));
        let v2 = lay(
            &ann,
            json!({"set": s, "folder": g, "order": [e, c, b], "holder": "show-app"}),
        )
        .unwrap();
        assert_eq!(list(&v2, &g), [e.clone(), c.clone(), b.clone()]);
        assert_eq!(
            v2["layout_by"],
            json!({"holder": "show-app", "user": "ann"})
        );
        assert!(v2["layout_at"].as_u64() > v["layout_at"].as_u64());
        assert!(v2.get("replaced").is_none());
        // (A trashed item in that list: kept in its place, not named.)
        lib.delete(c, "test", None).unwrap();
        lay(&ann, json!({"set": s, "folder": g, "order": [b, e]})).unwrap();
        lib.restore(c).unwrap();
        let v = whole(&lib, &ann, &s);
        assert_eq!(list(&v, &g), [b.clone(), e.clone(), c.clone()]);
        // (Nothing changed: nothing told.)
        let rev = v["rev"].clone();
        let n = told(&lib, &s).len();
        lay(&ann, json!({"set": s, "move": [a], "to": "", "at": 1})).unwrap();
        assert_eq!(one(&lib, &ann, &s)["rev"], rev);
        assert_eq!(told(&lib, &s).len(), n);

        // Ann saw this layout; Bob changes it; Ann's change still holds, and says Bob's
        // was replaced.
        let seen = v["layout_at"].as_u64().unwrap();
        let bobs = lay(
            &bob,
            json!({"set": s, "move": [e], "to": "", "at": 0, "layout_at": seen}),
        )
        .unwrap();
        assert!(bobs.get("replaced").is_none());
        let bob_at = bobs["layout_at"].as_u64().unwrap();
        let v = lay(
            &ann,
            json!({"set": s, "move": [a], "to": g, "layout_at": seen}),
        )
        .unwrap();
        assert_eq!(v["replaced"], json!({"at": bob_at, "by": {"user": "bob"}}));
        assert_eq!(list(&v, &g), [b.clone(), c.clone(), a.clone()]);
        assert_eq!(list(&v, "")[0], e);
        let last = told(&lib, &s).last().unwrap().clone();
        assert_eq!(last["what"], "layout");
        assert_eq!(last["replaced"], v["replaced"]);
        whole(&lib, &ann, &s);
        lib.close().unwrap();
    }

    /// A set's entries, folders and layout are kept by an overwrite's version and given
    /// back with it; an entry whose item went to the trash meanwhile comes back
    /// `missing`, whole again once its item is restored.
    #[test]
    fn a_kept_version_gives_back_entries_folders_and_layout() {
        let base = idn_common::testing::TempDir::new("lib-sets-replaced-parts");
        let (lib, ids, _) = library(&base);
        let (a, b) = (&ids[0], &ids[1]);
        let (ann, bob) = (who("operator", "ann"), who("operator", "bob"));
        let s = make(&lib, &ann, json!({"name": "Service"}));
        let f = folder(&lib, &ann, &s, "Songs", "");
        let e = entry(
            &lib,
            &ann,
            json!({"set": s, "kind": "show", "name": "Welcome", "item": a, "folder": f}),
        );
        ask(
            &lib,
            &ann,
            kinds::SET_ITEMS,
            json!({"id": s, "how": "add", "ids": [b]}),
        )
        .unwrap();
        let before = one(&lib, &ann, &s);
        let seen = before["rev"].as_u64().unwrap();
        // Bob renames it; Ann, who saw it before, overwrites with her name: the set as Bob
        // left it is kept.
        ask(
            &lib,
            &bob,
            kinds::SET_CHANGE,
            json!({"id": s, "name": "Bob's"}),
        )
        .unwrap();
        ask(
            &lib,
            &ann,
            kinds::SET_CHANGE,
            json!({"id": s, "name": "Ann's", "rev": seen, "overwrite": true}),
        )
        .unwrap();
        let versions = lib.replaced(&ann, Some(s.as_str()))["versions"].clone();
        let version = versions[0].clone();
        assert_eq!(version["was"]["name"], "Bob's");
        assert_eq!(version["was"]["layout"], before["layout"]);
        // Then its entry and folder go, and the entry's item is deleted.
        ask(
            &lib,
            &ann,
            kinds::SET_FOLDER_DELETE,
            json!({"set": s, "id": f, "with_contents": true}),
        )
        .unwrap();
        lib.delete(a, "test", None).unwrap();
        assert!(
            one(&lib, &ann, &s)["entries"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        // Given back.
        let now = lib
            .replaced_restore(&ann, version["id"].as_str().unwrap(), Rev::default(), None)
            .unwrap();
        assert_eq!(now["name"], "Bob's");
        assert_eq!(now["layout"], before["layout"]);
        assert_eq!(now["folders"], before["folders"]);
        assert_eq!(now["entries"][0]["id"], json!(e));
        assert_eq!(now["entries"][0]["missing"], true);
        assert!(now["layout_at"].as_u64() > before["layout_at"].as_u64());
        whole(&lib, &ann, &s);
        lib.restore(a).unwrap();
        let v = one(&lib, &ann, &s);
        assert!(v["entries"][0].get("missing").is_none());
        assert_eq!(v["entries"][0]["item"], json!(a));
        lib.close().unwrap();
    }

    /// Entries, folders and layout through a close and an open.
    #[test]
    fn entries_and_folders_survive_a_close_and_open() {
        let base = idn_common::testing::TempDir::new("lib-sets-parts-reopen");
        let (lib, ids, dir) = library(&base);
        let op = who("operator", "ann");
        let s = make(&lib, &op, json!({"name": "Kept"}));
        let f = folder(&lib, &op, &s, "Songs", "");
        entry(
            &lib,
            &op,
            json!({"set": s, "kind": "show", "name": "One", "item": ids[0], "folder": f,
                "data": {"cue": [1, 2]}}),
        );
        ask(
            &lib,
            &op,
            kinds::SET_ITEMS,
            json!({"id": s, "how": "add", "ids": [ids[1]], "folder": f}),
        )
        .unwrap();
        let before = whole(&lib, &op, &s);
        lib.close().unwrap();
        let lib = LibraryServer::open(&dir, "Sets").unwrap();
        assert_eq!(whole(&lib, &op, &s), before);
        lib.close().unwrap();
    }
}
